//! 子程序 effect 的执行器：gossip、blob 文件传输、P2P 应用流、本地端口桥接。

use crate::gossip_hub::GossipHub;
use crate::identity::hex_decode;
use crate::plugins::PluginHost;
use crate::state::Shared;
use crate::util::{now_ms, random_hex};
use base64::Engine;
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt};
use iroh::{EndpointAddr, EndpointId};
use iroh_blobs::Hash;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const MAX_HEADER_BYTES: usize = 8192;

#[derive(Clone)]
pub struct EffectCtx {
    pub shared: Arc<Shared>,
    pub hub: Arc<GossipHub>,
    pub plugins: PluginHost,
}

// ---------------------------------------------------------------------------
// 流句柄表
// ---------------------------------------------------------------------------

pub enum WriterMsg {
    Data(Vec<u8>),
    Eof,
    Close,
}

pub struct StreamHandle {
    pub recv: Option<RecvStream>,
    pub writer_tx: mpsc::UnboundedSender<WriterMsg>,
    pub plugin: String,
    pub peer: String,
}

fn spawn_writer(mut send: SendStream) -> mpsc::UnboundedSender<WriterMsg> {
    let (tx, mut rx) = mpsc::unbounded_channel::<WriterMsg>();
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                WriterMsg::Data(d) => {
                    if send.write_all(&d).await.is_err() {
                        break;
                    }
                }
                WriterMsg::Eof => {
                    let _ = send.finish();
                    break;
                }
                WriterMsg::Close => {
                    let _ = send.reset(VarInt::from_u32(0));
                    break;
                }
            }
        }
    });
    tx
}

/// 把一个 P2P 双向流的发送半交给后台写任务，接收半存入句柄表，返回句柄号。
fn register_stream(shared: &Shared, send: SendStream, recv: RecvStream, peer: &str, plugin: &str) -> u64 {
    let writer_tx = spawn_writer(send);
    let handle = shared.next_handle.fetch_add(1, Ordering::SeqCst) + 1;
    shared.handles.lock().unwrap().insert(
        handle,
        StreamHandle { recv: Some(recv), writer_tx, plugin: plugin.to_string(), peer: peer.to_string() },
    );
    handle
}

async fn read_header_line(recv: &mut RecvStream) -> Result<Value, String> {
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(8), recv.read(&mut b)).await {
            Ok(Ok(Some(1))) => {
                if b[0] == b'\n' {
                    break;
                }
                buf.push(b[0]);
                if buf.len() > MAX_HEADER_BYTES {
                    return Err("流头部过长".into());
                }
            }
            Ok(Ok(_)) => return Err("流在对端发送头部前结束".into()),
            Ok(Err(e)) => return Err(format!("读取流头部失败: {e}")),
            Err(_) => return Err("读取流头部超时".into()),
        }
    }
    serde_json::from_slice::<Value>(&buf).map_err(|e| format!("流头部不是合法 JSON: {e}"))
}

fn header_bytes(plugin: &str, proto: &str, meta: &Value) -> Vec<u8> {
    let mut v = serde_json::to_vec(&json!({"plugin": plugin, "proto": proto, "meta": meta})).unwrap_or_default();
    v.push(b'\n');
    v
}

// ---------------------------------------------------------------------------
// TCP <-> P2P 流管道
// ---------------------------------------------------------------------------

async fn pipe_tcp_to_quic(shared: Arc<Shared>, tcp: TcpStream, mut send: SendStream, mut recv: RecvStream) {
    let (mut tr, mut tw) = tcp.into_split();
    let up_shared = shared.clone();
    let up = tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match tr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    up_shared.bridge_bytes_up.fetch_add(n as u64, Ordering::Relaxed);
                    if send.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = send.finish();
    });
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match recv.read(&mut buf).await {
            Ok(Some(n)) => {
                shared.bridge_bytes_down.fetch_add(n as u64, Ordering::Relaxed);
                if tw.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
    let _ = tw.shutdown().await;
    let _ = up.await;
}

async fn pipe_stream_to_tcp(shared: Arc<Shared>, mut recv: RecvStream, writer_tx: mpsc::UnboundedSender<WriterMsg>, tcp: TcpStream) {
    let (mut tr, mut tw) = tcp.into_split();
    let down_shared = shared.clone();
    let down = tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match recv.read(&mut buf).await {
                Ok(Some(n)) => {
                    down_shared.bridge_bytes_down.fetch_add(n as u64, Ordering::Relaxed);
                    if tw.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
        let _ = tw.shutdown().await;
    });
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match tr.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                shared.bridge_bytes_up.fetch_add(n as u64, Ordering::Relaxed);
                if writer_tx.send(WriterMsg::Data(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        }
    }
    let _ = writer_tx.send(WriterMsg::Eof);
    let _ = down.await;
}

// ---------------------------------------------------------------------------
// 入站应用流（P2P 反向代理的"提供方"一侧）
// ---------------------------------------------------------------------------

pub async fn handle_app_connection(shared: Arc<Shared>, plugins: PluginHost, conn: Connection, peer: String) {
    let res: Result<(), String> = async {
        let (send, mut recv) = conn.accept_bi().await.map_err(|e| format!("accept_bi: {e}"))?;
        let header = read_header_line(&mut recv).await?;
        let plugin = header.get("plugin").and_then(Value::as_str).unwrap_or("").to_string();
        let proto = header.get("proto").and_then(Value::as_str).unwrap_or("").to_string();
        let meta = header.get("meta").cloned().unwrap_or(json!({}));
        // 核心保留协议：匿名洋葱中继 / 匿名投递（无需任何插件加载）
        if plugin == crate::anonymity::PLUGIN_RESERVED {
            match proto.as_str() {
                "onion" => {
                    crate::anonymity::handle_relay_stream(shared.clone(), peer.clone(), send, recv).await;
                    // 保持连接 2 秒再释放，避免回程帧刚写入对端尚未读完连接就被关闭（丢帧/重置）
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                "deliver" => {
                    crate::anonymity::handle_deliver_stream(shared.clone(), peer.clone(), send, recv).await;
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                other => {
                    conn.close(VarInt::from_u32(1), b"bad anon proto");
                    return Err(format!("未知匿名协议 {other}"));
                }
            }
            return Ok(());
        }
        if plugin.is_empty() || !plugins.has(&plugin).await {
            return Err(format!("目标子程序 '{plugin}' 未加载"));
        }
        let handle = register_stream(&shared, send, recv, &peer, &plugin);
        crate::log_line("info", &format!("收到来自 {peer} 的入站应用流 #{handle}（{plugin}/{proto}）"));
        let ev = json!({"type": "stream_in", "handle": handle, "peer": peer, "proto": proto, "meta": meta});
        plugins.call(&plugin, json!({"op": "event", "event": ev})).await;
        // 子程序若没有接管该流（例如忽略了事件），15 秒后回收
        let shared2 = shared.clone();
        let plugins2 = plugins.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(15)).await;
            let entry = shared2.handles.lock().unwrap().remove(&handle);
            if let Some(e) = entry {
                let _ = e.writer_tx.send(WriterMsg::Close);
                let _ = plugins2.call(&e.plugin, json!({"op": "event", "event": {"type": "stream_timeout", "handle": handle}})).await;
            }
        });
        Ok(())
    }
    .await;
    if let Err(e) = res {
        crate::log_line("warn", &format!("处理入站应用流失败（来自 {peer}）: {e}"));
        conn.close(VarInt::from_u32(1), b"bad stream");
    }
}

// ---------------------------------------------------------------------------
// 本地端口桥接（P2P 转发"访问方"一侧）
// ---------------------------------------------------------------------------

/// 在 `bind` 上监听，把每个 TCP 连接转发到 `peer` 的 `plugin/proto` 应用流。
/// 同步返回实际监听地址（供子程序立刻展示给用户），接受循环在后台任务运行。
pub fn start_bridge(
    shared: Arc<Shared>,
    req_id: String,
    bind: String,
    peer: String,
    plugin: String,
    proto: String,
    meta: Value,
) -> Result<String, String> {
    let peer_id: EndpointId = peer.parse().map_err(|_| format!("非法节点 ID: {peer}"))?;
    let listener: TcpListener = crate::util::block_on_rt(&shared.rt, async { tokio::net::TcpListener::bind(&bind).await })
        .map_err(|e| format!("监听 {bind} 失败: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?.to_string();
    let addr_log = addr.clone();
    let shared2 = shared.clone();
    let req_id2 = req_id.clone();
    let handle = shared.rt.spawn(async move {
        crate::log_line("info", &format!("本地转发 {addr_log} -> 节点 {peer_id} ({plugin}/{proto})"));
        loop {
            match listener.accept().await {
                Ok((tcp, _)) => {
                    let shared3 = shared2.clone();
                    let plugin3 = plugin.clone();
                    let proto3 = proto.clone();
                    let meta3 = meta.clone();
                    let req_id3 = req_id2.clone();
                    tokio::spawn(async move {
                        if let Err(e) = bridge_one(shared3.clone(), tcp, peer_id, &plugin3, &proto3, &meta3).await {
                            crate::log_line("warn", &format!("转发连接失败（{req_id3}）: {e}"));
                        }
                    });
                }
                Err(e) => {
                    crate::log_line("warn", &format!("转发监听异常（{req_id2}）: {e}"));
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
    });
    shared
        .bridges
        .lock()
        .unwrap()
        .insert(req_id, crate::state::BridgeEntry { addr: addr.clone(), abort: handle.abort_handle() });
    Ok(addr)
}

async fn bridge_one(shared: Arc<Shared>, tcp: TcpStream, peer: EndpointId, plugin: &str, proto: &str, meta: &Value) -> Result<(), String> {
    let peer_s = peer.to_string();
    let (conn, path_kind) = match crate::transport::connect_best(&shared, &peer_s, std::time::Duration::from_secs(20)).await {
        Ok(v) => v,
        Err(e) => {
            // 自动回退：QUIC 直连/relay 均失败时，若已通过 Gossip 地址交换得到对端 TCP carrier 地址，
            // 改走 SDC2 身份认证 + 帧混淆的 TCP carrier 链路（tunnel 入站由 carrier_bridge 接管）。
            if shared.peer_carrier_addr(&peer_s).is_some() || shared.peer_udp_addr(&peer_s).is_some() {
                crate::log_line("warn", &format!("QUIC 链路失败（{e}），进入 carrier 自动回退链（TCP → UDP 打洞/KCP）-> {peer_s} ({plugin}/{proto})"));
                let kind = crate::carrier_bridge::try_carrier_fallbacks(shared.clone(), tcp, &peer_s, plugin, proto, meta).await?;
                crate::log_line("info", &format!("carrier 回退成功：{kind} -> {peer_s}"));
                return Ok(());
            }
            return Err(e);
        }
    };
    crate::log_line("info", &format!("P2P 链路选中 {path_kind} -> {peer} ({plugin}/{proto})"));
    let (mut send, recv) = conn.open_bi().await.map_err(|e| format!("打开双向流失败: {e}"))?;
    send.write_all(&header_bytes(plugin, proto, meta)).await.map_err(|e| format!("写流头部失败: {e}"))?;
    shared.bridge_conns.fetch_add(1, Ordering::Relaxed);
    pipe_tcp_to_quic(shared.clone(), tcp, send, recv).await;
    conn.close(VarInt::from_u32(0), b"done");
    Ok(())
}

// ---------------------------------------------------------------------------
// effect 分发
// ---------------------------------------------------------------------------

pub(crate) fn parse_hash(hex: &str) -> Result<Hash, String> {
    let bytes = hex_decode(hex).ok_or_else(|| format!("非法哈希 hex: {hex}"))?;
    if bytes.len() != 32 {
        return Err("哈希长度应为 32 字节".into());
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    Ok(Hash::from_bytes(arr))
}

async fn notify_plugin(plugins: &PluginHost, plugin: &str, event: Value) {
    plugins.call(plugin, json!({"op": "event", "event": event})).await;
}

/// 执行单个 effect（由 effect 执行器任务调用，每个 effect 独立 spawn 以避免阻塞队列）。
pub async fn handle_effect(ctx: EffectCtx, plugin: String, eff: Value) {
    let shared = ctx.shared.clone();
    let name = eff.get("effect").and_then(Value::as_str).unwrap_or("").to_string();
    match name.as_str() {
        "gossip_join" => {
            let topic = eff.get("topic").and_then(Value::as_str).unwrap_or("").to_string();
            if let Err(e) = ctx.hub.join(&plugin, &topic).await {
                crate::log_line("warn", &format!("[{plugin}] gossip_join 失败: {e}"));
            }
        }
        "gossip_leave" => {
            let topic = eff.get("topic").and_then(Value::as_str).unwrap_or("");
            ctx.hub.leave(&plugin, topic).await;
        }
        "gossip_send" => {
            let topic = eff.get("topic").and_then(Value::as_str).unwrap_or("").to_string();
            let data = eff.get("data").cloned().unwrap_or(Value::Null);
            if let Err(e) = ctx.hub.send(&topic, &data).await {
                crate::log_line("warn", &format!("[{plugin}] gossip_send 失败: {e}"));
            }
        }
        "anon_send" => {
            // 子程序经洋葱电路匿名发送（RPC：返回加密回复；不暴露真实节点 ID 给接收方）
            let req_id = eff.get("req_id").and_then(Value::as_str).unwrap_or("").to_string();
            let to = eff.get("to").and_then(Value::as_str).unwrap_or("").to_string();
            let hops = eff.get("hops").and_then(Value::as_u64).unwrap_or(3).clamp(1, 5) as usize;
            let timeout_ms = eff.get("timeout_ms").and_then(Value::as_u64).unwrap_or(20000);
            let payload = crate::anonymity::build_payload(
                eff.get("text").and_then(Value::as_str),
                eff.get("payload_b64").and_then(Value::as_str),
                eff.get("topic").and_then(Value::as_str),
                eff.get("body"),
            );
            let plugins = ctx.plugins.clone();
            let shared2 = shared.clone();
            tokio::spawn(async move {
                let ev = match payload {
                    Err(e) => json!({"type": "anon_sent", "req_id": req_id, "ok": false, "error": e}),
                    Ok(p) => match crate::anonymity::send_anon(&shared2, &to, &p, hops, timeout_ms).await {
                        Ok(r) => json!({"type": "anon_sent", "req_id": req_id, "ok": true, "hops": r.circuit.len(), "reply": r.reply}),
                        Err(e) => json!({"type": "anon_sent", "req_id": req_id, "ok": false, "error": e}),
                    },
                };
                notify_plugin(&plugins, &plugin, ev).await;
            });
        }
        "blob_add" => {
            let req_id = eff.get("req_id").and_then(Value::as_str).unwrap_or("").to_string();
            let path = eff.get("path").and_then(Value::as_str).unwrap_or("").to_string();
            let store = shared.store.clone();
            let tag_name = format!("sd:{}", random_hex(8));
            let res = store.blobs().add_path(std::path::Path::new(&path)).with_named_tag(tag_name.as_bytes()).await;
            let ev = match res {
                Ok(haf) => json!({"type": "blob_added", "req_id": req_id, "ok": true, "hash": haf.hash.to_hex().to_string(), "size": std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)}),
                Err(e) => json!({"type": "blob_added", "req_id": req_id, "ok": false, "error": e.to_string()}),
            };
            notify_plugin(&ctx.plugins, &plugin, ev).await;
        }
        "blob_download" => {
            let req_id = eff.get("req_id").and_then(Value::as_str).unwrap_or("").to_string();
            let hash_hex = eff.get("hash").and_then(Value::as_str).unwrap_or("").to_string();
            let dest = eff.get("dest").and_then(Value::as_str).unwrap_or("").to_string();
            let peers: Vec<EndpointId> = eff
                .get("peers")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().and_then(|s| s.parse().ok())).collect())
                .unwrap_or_default();
            let ev = download_to_file(&shared, &hash_hex, &dest, peers).await;
            let mut ev = ev;
            ev["req_id"] = json!(req_id);
            ev["hash"] = json!(hash_hex);
            notify_plugin(&ctx.plugins, &plugin, ev).await;
        }
        "blob_export" => {
            let req_id = eff.get("req_id").and_then(Value::as_str).unwrap_or("").to_string();
            let hash_hex = eff.get("hash").and_then(Value::as_str).unwrap_or("").to_string();
            let dest = eff.get("dest").and_then(Value::as_str).unwrap_or("").to_string();
            let ev = match export_from_store(&shared, &hash_hex, &dest).await {
                Ok(()) => json!({"type": "blob_exported", "req_id": req_id, "ok": true, "path": dest}),
                Err(e) => json!({"type": "blob_exported", "req_id": req_id, "ok": false, "error": e}),
            };
            notify_plugin(&ctx.plugins, &plugin, ev).await;
        }
        "stream_open" => {
            let req_id = eff.get("req_id").and_then(Value::as_str).unwrap_or("").to_string();
            let peer = eff.get("peer").and_then(Value::as_str).unwrap_or("").to_string();
            let target_plugin = eff.get("plugin").and_then(Value::as_str).unwrap_or("").to_string();
            let proto = eff.get("proto").and_then(Value::as_str).unwrap_or("").to_string();
            let meta = eff.get("meta").cloned().unwrap_or(json!({}));
            let plugins = ctx.plugins.clone();
            let shared2 = shared.clone();
            tokio::spawn(async move {
                match open_outbound_stream(&shared2, &plugins, &peer, &target_plugin, &proto, &meta).await {
                    Ok(handle) => {
                        notify_plugin(&plugins, &plugin, json!({"type": "stream_opened", "req_id": req_id, "ok": true, "handle": handle})).await;
                    }
                    Err(e) => {
                        notify_plugin(&plugins, &plugin, json!({"type": "stream_opened", "req_id": req_id, "ok": false, "error": e})).await;
                    }
                }
            });
        }
        "stream_write" => {
            let handle = eff.get("handle").and_then(Value::as_u64).unwrap_or(0);
            let data_b64 = eff.get("data_b64").and_then(Value::as_str).unwrap_or("");
            let data = base64::engine::general_purpose::STANDARD.decode(data_b64).unwrap_or_default();
            let tx = shared.handles.lock().unwrap().get(&handle).map(|e| e.writer_tx.clone());
            if let Some(tx) = tx {
                let _ = tx.send(WriterMsg::Data(data));
            }
        }
        "stream_eof" => {
            let handle = eff.get("handle").and_then(Value::as_u64).unwrap_or(0);
            let tx = shared.handles.lock().unwrap().get(&handle).map(|e| e.writer_tx.clone());
            if let Some(tx) = tx {
                let _ = tx.send(WriterMsg::Eof);
            }
        }
        "stream_close" => {
            let handle = eff.get("handle").and_then(Value::as_u64).unwrap_or(0);
            let entry = shared.handles.lock().unwrap().remove(&handle);
            if let Some(e) = entry {
                let _ = e.writer_tx.send(WriterMsg::Close);
            }
        }
        "stream_connect_tcp" => {
            let handle = eff.get("handle").and_then(Value::as_u64).unwrap_or(0);
            let target = eff.get("target").and_then(Value::as_str).unwrap_or("").to_string();
            let entry = shared.handles.lock().unwrap().remove(&handle);
            let Some(entry) = entry else {
                crate::log_line("warn", &format!("[{plugin}] stream_connect_tcp: 句柄 #{handle} 不存在"));
                return;
            };
            let Some(recv) = entry.recv else {
                crate::log_line("warn", &format!("[{plugin}] stream_connect_tcp: 句柄 #{handle} 已被接管"));
                return;
            };
            let plugins = ctx.plugins.clone();
            let peer = entry.peer.clone();
            tokio::spawn(async move {
                match tokio::time::timeout(std::time::Duration::from_secs(10), TcpStream::connect(&target)).await {
                    Ok(Ok(tcp)) => {
                        crate::log_line("info", &format!("P2P 流 #{handle}（{peer}）已接通本地目标 {target}"));
                        pipe_stream_to_tcp(shared.clone(), recv, entry.writer_tx, tcp).await;
                    }
                    Ok(Err(e)) => {
                        crate::log_line("warn", &format!("P2P 流 #{handle} 连接本地目标 {target} 失败: {e}"));
                        let _ = entry.writer_tx.send(WriterMsg::Close);
                    }
                    Err(_) => {
                        crate::log_line("warn", &format!("P2P 流 #{handle} 连接本地目标 {target} 超时"));
                        let _ = entry.writer_tx.send(WriterMsg::Close);
                    }
                }
                let _ = plugins.call(&plugin, json!({"op": "event", "event": {"type": "stream_done", "handle": handle}})).await;
            });
        }
        "notify" => {
            let topic = eff.get("topic").and_then(Value::as_str).unwrap_or("").to_string();
            let payload = eff.get("payload").cloned().unwrap_or(Value::Null);
            let _ = shared.events_tx.send((topic, payload));
        }
        "trust" => {
            let peer = eff.get("peer").and_then(Value::as_str).unwrap_or("");
            let delta = eff.get("delta").and_then(Value::as_i64).unwrap_or(0) as i32;
            let reason = eff.get("reason").and_then(Value::as_str).unwrap_or("");
            if !peer.is_empty() && delta != 0 {
                let score = shared.policy.report_trust(peer, delta, reason);
                crate::log_line("info", &format!("[{plugin}] 信任分调整 {peer} {delta:+} -> {score}（{reason}）"));
            }
        }
        other => {
            crate::log_line("warn", &format!("[{plugin}] 未知 effect: {other}"));
        }
    }
}

async fn open_outbound_stream(
    shared: &Arc<Shared>,
    plugins: &PluginHost,
    peer: &str,
    plugin: &str,
    proto: &str,
    meta: &Value,
) -> Result<u64, String> {
    let addr: EndpointAddr = shared.peer_addr(peer).ok_or_else(|| format!("未知对端或非法节点 ID: {peer}"))?;
    let conn = tokio::time::timeout(std::time::Duration::from_secs(20), shared.endpoint.connect(addr, shared.app_alpn()))
        .await
        .map_err(|_| "连接对端超时".to_string())?
        .map_err(|e| format!("连接对端失败: {e}"))?;
    let (mut send, recv) = conn.open_bi().await.map_err(|e| format!("打开双向流失败: {e}"))?;
    send.write_all(&header_bytes(plugin, proto, meta)).await.map_err(|e| format!("写流头部失败: {e}"))?;
    let handle = register_stream(shared, send, recv, peer, plugin);
    // 出站流为"数据模式"：接收半从句柄表取出，读到数据后以 stream_data 事件转给子程序，
    // 子程序用 stream_write / stream_eof / stream_close 回写。
    let recv_opt = shared.handles.lock().unwrap().get_mut(&handle).and_then(|e| e.recv.take());
    if let Some(mut recv) = recv_opt {
        let plugins = plugins.clone();
        let plugin = plugin.to_string();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 32 * 1024];
            let err_msg: Option<String> = loop {
                match recv.read(&mut buf).await {
                    Ok(Some(n)) => {
                        let data_b64 = base64::engine::general_purpose::STANDARD.encode(&buf[..n]);
                        plugins.call(&plugin, json!({"op": "event", "event": {"type": "stream_data", "handle": handle, "data_b64": data_b64}})).await;
                    }
                    Ok(None) => break None,
                    Err(e) => break Some(e.to_string()),
                }
            };
            plugins.call(&plugin, json!({"op": "event", "event": {"type": "stream_closed", "handle": handle, "error": err_msg}})).await;
        });
    }
    Ok(handle)
}

async fn export_from_store(shared: &Arc<Shared>, hash_hex: &str, dest: &str) -> Result<(), String> {
    let h = parse_hash(hash_hex)?;
    let dest_path = std::path::PathBuf::from(dest);
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dest_path.with_extension(format!("sdpart{}-{}-{}", std::process::id(), now_ms(), seq));
    let _ = std::fs::remove_file(&tmp);
    shared.store.blobs().export(h, &tmp).await.map_err(|e| format!("导出失败: {e}"))?;
    std::fs::rename(&tmp, &dest_path).map_err(|e| format!("落盘失败: {e}"))?;
    Ok(())
}

async fn download_to_file(shared: &Arc<Shared>, hash_hex: &str, dest: &str, peers: Vec<EndpointId>) -> Value {
    let started = now_ms();
    let h = match parse_hash(hash_hex) {
        Ok(h) => h,
        Err(e) => return json!({"type": "blob_downloaded", "ok": false, "error": e}),
    };
    let has = shared.store.blobs().has(h).await.unwrap_or(false);
    let mut net_bytes: u64 = 0;
    if !has {
        let providers: Vec<EndpointId> = if peers.is_empty() { shared.known_peer_ids() } else { peers };
        if providers.is_empty() {
            return json!({"type": "blob_downloaded", "ok": false, "error": "没有可用的提供方节点（对端全部离线？）"});
        }
        let limit = shared.policy.limits().max_attachment_bytes;
        let dl = shared.downloader.clone();
        match tokio::time::timeout(std::time::Duration::from_secs(600), dl.download(h, providers)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return json!({"type": "blob_downloaded", "ok": false, "error": format!("下载失败: {e}")}),
            Err(_) => return json!({"type": "blob_downloaded", "ok": false, "error": "下载超时"}),
        }
        let size = shared.store.blobs().status(h).await.ok().and_then(|s| match s {
            iroh_blobs::api::proto::BlobStatus::Complete { size, .. } => Some(size),
            _ => None,
        });
        if let Some(size) = size {
            if size > limit {
                return json!({"type": "blob_downloaded", "ok": false, "error": format!("文件超过策略上限 {limit} 字节")});
            }
        }
        net_bytes = size.unwrap_or(0);
    }
    // 实测下载吞吐（kbps）→ 优质节点评分里的「网速」指标
    if net_bytes > 0 {
        let elapsed = now_ms().saturating_sub(started).max(1);
        shared.record_bw_kbps(net_bytes.saturating_mul(8) / elapsed);
    }
    match export_from_store(shared, hash_hex, dest).await {
        Ok(()) => json!({"type": "blob_downloaded", "ok": true, "path": dest, "elapsed_ms": now_ms().saturating_sub(started)}),
        Err(e) => json!({"type": "blob_downloaded", "ok": false, "error": e}),
    }
}