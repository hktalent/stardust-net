//! TCP carrier 入站服务与双向桥接：当 QUIC 不可达/被阻断时，`tunnel` 的转发回退到
//! 本节点 TCP carrier（SDC2 身份认证握手 + 每帧 MAC/混淆），对端通过 discovery hello
//! 交换到的 `carrier` 地址直连这里，再经 `tunnel resolve` 做白名单/访问密钥校验后
//! 转发到本地目标服务。

use crate::carrier::TcpFrameIo;
use crate::plugins::PluginHost;
use crate::state::Shared;
use crate::util::now_ms;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 返回本机可用于局域网通告的 IP（不实际发送数据包）。
fn local_ipv4() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// 启动 TCP carrier 监听；成功返回对外通告地址 `ip:port` 并写入 `Shared::carrier_addr`。
pub fn start_carrier_listener(shared: Arc<Shared>, plugins: PluginHost, listen: &str) -> Result<String, String> {
    let bind_addr = listen.trim().to_string();
    let listener: TcpListener = crate::util::block_on_rt(&shared.rt, async { TcpListener::bind(&bind_addr).await })
        .map_err(|e| format!("绑定 carrier 监听 {bind_addr} 失败: {e}"))?;
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    let host = if local.ip().is_unspecified() { local_ipv4() } else { local.ip().to_string() };
    let advertised = format!("{host}:{}", local.port());
    shared.set_carrier_addr(Some(advertised.clone()));
    crate::log_line("info", &format!("TCP carrier 监听 {local}，对外通告 {advertised}"));
    let shared2 = shared.clone();
    shared.rt.spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, peer_sock)) => {
                    let shared3 = shared2.clone();
                    let plugins3 = plugins.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_inbound(shared3, plugins3, stream).await {
                            crate::log_line("warn", &format!("carrier 入站连接 {peer_sock} 失败: {e}"));
                        }
                    });
                }
                Err(e) => {
                    crate::log_line("warn", &format!("carrier accept 异常: {e}"));
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
    });
    Ok(advertised)
}

async fn handle_inbound(shared: Arc<Shared>, plugins: PluginHost, stream: TcpStream) -> Result<(), String> {
    let seed = shared.identity.secret.to_bytes();
    let (mut io, peer_id) = TcpFrameIo::accept_node(stream, &seed).await.map_err(|e| e.to_string())?;
    let req_raw = tokio::time::timeout(std::time::Duration::from_secs(8), io.recv())
        .await
        .map_err(|_| "等待 carrier 请求超时".to_string())?
        .map_err(|e| e.to_string())?;
    let req: Value = serde_json::from_slice(&req_raw).map_err(|e| format!("carrier 请求不是合法 JSON: {e}"))?;
    let plugin = req.get("plugin").and_then(Value::as_str).unwrap_or("");
    let proto = req.get("proto").and_then(Value::as_str).unwrap_or("");
    let meta = req.get("meta").cloned().unwrap_or(json!({}));
    if plugin != "tunnel" || proto != "tunnel" {
        return Err(format!("carrier 回退当前仅支持 tunnel 插件（收到 {plugin}/{proto}）"));
    }
    if !plugins.has("tunnel").await {
        return Err("目标子程序 tunnel 未加载".into());
    }
    let service = meta.get("service").and_then(Value::as_str).unwrap_or("").to_string();
    let key = meta.get("key").and_then(Value::as_str).unwrap_or("").to_string();
    let resp = plugins
        .call(
            "tunnel",
            json!({"op": "command", "cmd": "resolve", "args": [service, "--key", key, "--peer", peer_id]}),
        )
        .await;
    let target = resp
        .get("output")
        .and_then(|o| o.get("target"))
        .or_else(|| resp.get("target"))
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| {
            crate::log_line("warn", &format!("carrier 拒绝 {peer_id} 访问服务 {service}: {}", resp.get("error").and_then(Value::as_str).unwrap_or("未知原因")));
            resp.get("error").and_then(Value::as_str).unwrap_or("tunnel 拒绝访问").to_string()
        })?;
    let tcp = tokio::time::timeout(std::time::Duration::from_secs(10), TcpStream::connect(&target))
        .await
        .map_err(|_| "连接本地目标超时".to_string())?
        .map_err(|e| format!("连接本地目标失败: {e}"))?;
    let _ = tcp.set_nodelay(true);
    shared.bridge_conns.fetch_add(1, Ordering::Relaxed);
    crate::log_line(
        "info",
        &format!("carrier(tcp) 回退链路已接通 {peer_id} -> 服务 {service} ({target})，{}ms", now_ms()),
    );
    pipe_carrier_tcp(shared, io, tcp).await;
    Ok(())
}

/// 把一个已认证的 TCP carrier 帧通道与本地 TCP 连接双向管道化。
pub async fn pipe_carrier_tcp(shared: Arc<Shared>, io: TcpFrameIo, tcp: TcpStream) {
    let (mut reader, mut writer) = io.into_split();
    let (mut tr, mut tw) = tcp.into_split();
    let up_shared = shared.clone();
    let up = tokio::spawn(async move {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match tr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    up_shared.bridge_bytes_up.fetch_add(n as u64, Ordering::Relaxed);
                    if writer.send(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        writer.shutdown().await;
    });
    loop {
        match reader.recv().await {
            Ok(frame) => {
                shared.bridge_bytes_down.fetch_add(frame.len() as u64, Ordering::Relaxed);
                if tw.write_all(&frame).await.is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = tw.shutdown().await;
    let _ = up.await;
}

/// 访问方一侧：只建立 TCP carrier 连接并发送 tunnel 请求头，不消费本地 TCP（便于失败后继续回退）。
pub async fn connect_tcp_carrier(
    shared: &Shared,
    peer: &str,
    plugin: &str,
    proto: &str,
    meta: &Value,
) -> Result<TcpFrameIo, String> {
    let addr = shared
        .peer_carrier_addr(peer)
        .ok_or_else(|| format!("尚未通过地址交换获得节点 {peer} 的 carrier 地址"))?;
    let seed = shared.identity.secret.to_bytes();
    let mut io = TcpFrameIo::connect_node(&addr, &seed, peer)
        .await
        .map_err(|e| format!("连接对端 TCP carrier {addr} 失败: {e}"))?;
    let req = serde_json::to_vec(&json!({"plugin": plugin, "proto": proto, "meta": meta})).map_err(|e| e.to_string())?;
    io.send(&req).await.map_err(|e| format!("发送 carrier 请求失败: {e}"))?;
    Ok(io)
}

/// 统一回退入口：按 TCP carrier → UDP 打洞 + KCP 的顺序尝试，任一成功即接管本地 TCP。
/// 所有阶段均失败时返回聚合错误。
pub async fn try_carrier_fallbacks(
    shared: Arc<Shared>,
    tcp: TcpStream,
    peer: &str,
    plugin: &str,
    proto: &str,
    meta: &Value,
) -> Result<&'static str, String> {
    let mut errs: Vec<String> = Vec::new();
    if shared.peer_carrier_addr(peer).is_some() {
        match connect_tcp_carrier(&shared, peer, plugin, proto, meta).await {
            Ok(io) => {
                shared.bridge_conns.fetch_add(1, Ordering::Relaxed);
                crate::log_line("info", &format!("TCP carrier 回退链路已建立 -> {peer} ({plugin}/{proto})"));
                pipe_carrier_tcp(shared, io, tcp).await;
                return Ok("tcp");
            }
            Err(e) => {
                crate::log_line("warn", &format!("TCP carrier 回退失败（{e}），尝试下一协议"));
                errs.push(format!("TCP: {e}"));
            }
        }
    }
    if shared.peer_wss(peer).is_some() {
        // 先只做 WSS 连接 + 发送请求头（不消费本地 TCP），失败时本地 TCP 仍可交给 KCP 回退。
        match open_wss_tunnel_probe(shared.clone(), peer, plugin, proto, meta).await {
            Ok(mut io) => {
                shared.bridge_conns.fetch_add(1, Ordering::Relaxed);
                crate::log_line("info", &format!("WSS carrier 回退链路已建立 -> {peer} ({plugin}/{proto})"));
                pipe_ws_tcp(shared, io, tcp).await;
                return Ok("wss");
            }
            Err(e) => {
                crate::log_line("warn", &format!("WSS carrier 回退失败（{e}），尝试下一协议"));
                errs.push(format!("WSS: {e}"));
            }
        }
    }
    if shared.peer_udp_addr(peer).is_some() {
        match open_kcp_tunnel(shared.clone(), tcp, peer, plugin, proto, meta).await {
            Ok(()) => return Ok("kcp"),
            Err(e) => {
                crate::log_line("warn", &format!("UDP 打洞 + KCP 回退失败（{e}）"));
                errs.push(format!("KCP: {e}"));
            }
        }
    }
    Err(if errs.is_empty() { format!("节点 {peer} 未提供任何 carrier 回退通道（无 TCP/UDP 地址）") } else { errs.join("; ") })
}

// ---------------------------------------------------------------------------
// WSS carrier：自签 TLS 服务端（证书指纹经 Gossip 交换并由客户端固定）
// ---------------------------------------------------------------------------

pub fn start_wss_carrier(shared: Arc<Shared>, plugins: PluginHost, listen: &str) -> Result<(), String> {
    use sha2::Digest;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let listener: TcpListener = crate::util::block_on_rt(&shared.rt, async { TcpListener::bind(listen).await }).map_err(|e| format!("绑定 WSS carrier {listen} 失败: {e}"))?;
    let local = listener.local_addr().map_err(|e| e.to_string())?;
    let host = if local.ip().is_unspecified() { local_ipv4() } else { local.ip().to_string() };
    // 自签证书：身份认证不依赖 CA，而由 SDC2 节点身份握手 + hello 交换的证书 SHA-256 指纹固定共同保证
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string(), host.clone(), "127.0.0.1".to_string()]).map_err(|e| format!("生成 WSS 自签证书失败: {e}"))?;
    let cert_der = ck.cert.der().clone();
    let key_der = rustls::pki_types::PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der());
    let fp_bytes = sha2::Sha256::digest(cert_der.as_ref());
    let fp_hex = crate::identity::hex_encode(&fp_bytes);
    let tls_cfg = rustls::ServerConfig::builder().with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der.into()).map_err(|e| format!("WSS TLS 配置失败: {e}"))?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_cfg));
    let url = format!("wss://{host}:{}/carrier", local.port());
    shared.set_wss(Some(url.clone()), Some(fp_hex.clone()));
    crate::log_line("info", &format!("WSS carrier 监听 {local}，对外通告 {url}，证书指纹 {}", &fp_hex[..16]));
    let rt = shared.rt.clone();
    rt.spawn(async move {
        loop {
            match listener.accept().await {
                Ok((tcp, sock_peer)) => {
                    let acceptor = acceptor.clone();
                    let sh = shared.clone();
                    let pl = plugins.clone();
                    tokio::spawn(async move {
                        let tls = match tokio::time::timeout(std::time::Duration::from_secs(6), acceptor.accept(tcp)).await {
                            Ok(Ok(s)) => s,
                            _ => return,
                        };
                        if let Err(e) = handle_wss_inbound(sh, pl, tls).await {
                            crate::log_line("warn", &format!("WSS carrier 入站连接 {sock_peer} 失败: {e}"));
                        }
                    });
                }
                Err(e) => {
                    crate::log_line("warn", &format!("WSS carrier accept 异常: {e}"));
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
    });
    Ok(())
}

async fn handle_wss_inbound(shared: Arc<Shared>, plugins: PluginHost, tls: tokio_rustls::server::TlsStream<TcpStream>) -> Result<(), String> {
    let seed = shared.identity.secret.to_bytes();
    let (mut io, peer_id) = crate::carrier::WsCarrierIo::accept_tls(tls, &seed).await?;
    let req_raw = tokio::time::timeout(std::time::Duration::from_secs(8), io.recv())
        .await.map_err(|_| "等待 WSS carrier 请求超时".to_string())?
        .map_err(|e| e.to_string())?;
    let req: Value = serde_json::from_slice(&req_raw).map_err(|e| format!("WSS carrier 请求非 JSON: {e}"))?;
    let plugin = req.get("plugin").and_then(Value::as_str).unwrap_or("");
    let proto = req.get("proto").and_then(Value::as_str).unwrap_or("");
    let meta = req.get("meta").cloned().unwrap_or(json!({}));
    if plugin != "tunnel" || proto != "tunnel" { return Err(format!("WSS carrier 当前仅承载 tunnel（收到 {plugin}/{proto}）")); }
    if !plugins.has("tunnel").await { return Err("目标子程序 tunnel 未加载".into()); }
    let service = meta.get("service").and_then(Value::as_str).unwrap_or("").to_string();
    let key = meta.get("key").and_then(Value::as_str).unwrap_or("").to_string();
    let resp = plugins.call("tunnel", json!({"op": "command", "cmd": "resolve", "args": [service, "--key", key, "--peer", peer_id]})).await;
    let target = resp.get("output").and_then(|o| o.get("target")).or_else(|| resp.get("target")).and_then(Value::as_str).map(String::from)
        .ok_or_else(|| format!("tunnel 拒绝服务 {service}: {}", resp.get("error").and_then(Value::as_str).unwrap_or("未知原因")))?;
    let tcp = tokio::time::timeout(std::time::Duration::from_secs(10), TcpStream::connect(&target))
        .await.map_err(|_| "连接本地目标超时".to_string())?.map_err(|e| format!("连接本地目标失败: {e}"))?;
    let _ = tcp.set_nodelay(true);
    shared.bridge_conns.fetch_add(1, Ordering::Relaxed);
    crate::log_line("info", &format!("WSS carrier 回退链路已接通 {peer_id} -> 服务 {service} ({target})"));
    pipe_ws_tcp(shared, io, tcp).await;
    Ok(())
}

async fn pipe_ws_tcp(shared: Arc<Shared>, io: crate::carrier::WsCarrierIo, tcp: TcpStream) {
    let io = Arc::new(tokio::sync::Mutex::new(io));
    let (mut tr, mut tw) = tcp.into_split();
    let up_shared = shared.clone();
    let up_io = io.clone();
    let up = tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match tr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    up_shared.bridge_bytes_up.fetch_add(n as u64, Ordering::Relaxed);
                    let mut w = up_io.lock().await;
                    if w.send(&buf[..n]).await.is_err() { break; }
                }
            }
        }
    });
    loop {
        let got = {
            let mut w = io.lock().await;
            tokio::time::timeout(std::time::Duration::from_millis(300), w.recv()).await
        };
        match got {
            Ok(Ok(data)) => {
                shared.bridge_bytes_down.fetch_add(data.len() as u64, Ordering::Relaxed);
                if tw.write_all(&data).await.is_err() { break; }
            }
            Ok(Err(_)) => break,
            Err(_) => continue,
        }
    }
    let _ = tw.shutdown().await;
    let _ = up.await;
}

/// 只建立 WSS carrier 连接并发送请求头（不消费本地 TCP），便于失败后继续回退到 KCP。
async fn open_wss_tunnel_probe(shared: Arc<Shared>, peer: &str, plugin: &str, proto: &str, meta: &Value) -> Result<crate::carrier::WsCarrierIo, String> {
    let (url, fp_hex) = shared.peer_wss(peer).ok_or_else(|| format!("尚未通过地址交换获得节点 {peer} 的 WSS carrier 信息"))?;
    let fp_vec = crate::identity::hex_decode(&fp_hex).ok_or("对端 WSS 证书指纹不是合法 hex")?;
    let fp: [u8; 32] = fp_vec.as_slice().try_into().map_err(|_| "WSS 证书指纹长度不是 32 字节")?;
    let seed = shared.identity.secret.to_bytes();
    let mut io = crate::carrier::WsCarrierIo::connect_pinned(&url, &seed, peer, fp).await?;
    let req = serde_json::to_vec(&json!({"plugin": plugin, "proto": proto, "meta": meta})).map_err(|e| e.to_string())?;
    io.send(&req).await?;
    Ok(io)
}

/// 访问方：使用 Gossip 交换到的 WSS URL + 证书指纹建立 WSS carrier 并桥接。
pub async fn open_wss_tunnel(shared: Arc<Shared>, tcp: TcpStream, peer: &str, plugin: &str, proto: &str, meta: &Value) -> Result<(), String> {
    let (url, fp_hex) = shared.peer_wss(peer).ok_or_else(|| format!("尚未通过地址交换获得节点 {peer} 的 WSS carrier 信息"))?;
    let fp_vec = crate::identity::hex_decode(&fp_hex).ok_or("对端 WSS 证书指纹不是合法 hex")?;
    let fp: [u8; 32] = fp_vec.as_slice().try_into().map_err(|_| "WSS 证书指纹长度不是 32 字节")?;
    let seed = shared.identity.secret.to_bytes();
    let mut io = crate::carrier::WsCarrierIo::connect_pinned(&url, &seed, peer, fp).await?;
    let req = serde_json::to_vec(&json!({"plugin": plugin, "proto": proto, "meta": meta})).map_err(|e| e.to_string())?;
    io.send(&req).await?;
    shared.bridge_conns.fetch_add(1, Ordering::Relaxed);
    crate::log_line("info", &format!("WSS carrier 回退链路已建立 -> {peer} ({plugin}/{proto})"));
    pipe_ws_tcp(shared, io, tcp).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// UDP carrier：STUN 公网映射发现 + NAT 打洞 + KCP 回退隧道
// ---------------------------------------------------------------------------

/// 解析 STUN Binding Response，返回 XOR-MAPPED-ADDRESS / MAPPED-ADDRESS。
fn parse_stun_mapped(buf: &[u8]) -> Option<std::net::SocketAddr> {
    if buf.len() < 20 || u16::from_be_bytes([buf[0], buf[1]]) != 0x0101 { return None; }
    if &buf[4..8] != &[0x21, 0x12, 0xA4, 0x42] { return None; }
    let mut off = 20usize;
    while off + 4 <= buf.len() {
        let typ = u16::from_be_bytes([buf[off], buf[off + 1]]);
        let len = u16::from_be_bytes([buf[off + 2], buf[off + 3]]) as usize;
        let v = &buf[off + 4..(off + 4 + len).min(buf.len())];
        if (typ == 0x0020 || typ == 0x0001) && v.len() >= 8 && v[1] == 0x01 {
            let mut port = u16::from_be_bytes([v[2], v[3]]);
            let mut ip = [v[4], v[5], v[6], v[7]];
            if typ == 0x0020 {
                port ^= 0x2112;
                ip[0] ^= 0x21; ip[1] ^= 0x12; ip[2] ^= 0xA4; ip[3] ^= 0x42;
            }
            return Some(std::net::SocketAddr::from((ip, port)));
        }
        off += 4 + len + ((4 - (len % 4)) % 4);
    }
    None
}

/// 向 STUN 服务器发 Binding Request，获取本机 UDP 套接字的公网映射地址。
async fn stun_public_addr(sock: &tokio::net::UdpSocket, server: &str) -> Option<std::net::SocketAddr> {
    let (host, port) = server.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port)).await.ok()?.collect();
    let mut tid = [0u8; 12];
    getrandom::fill(&mut tid).ok()?;
    let mut req = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xA4, 0x42];
    req.extend_from_slice(&tid);
    for addr in addrs.into_iter().take(3) {
        let _ = sock.send_to(&req, addr).await;
        let mut buf = [0u8; 512];
        match tokio::time::timeout(std::time::Duration::from_millis(1200), sock.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) if from == addr => {
                if let Some(a) = parse_stun_mapped(&buf[..n]) { return Some(a); }
            }
            _ => continue,
        }
    }
    None
}

/// 启动 UDP carrier 监听：绑定套接字 → STUN 发现公网映射 → 写入 `udp_addr` → 处理打洞包与 KCP 隧道请求。
pub async fn start_udp_carrier(shared: Arc<Shared>, plugins: PluginHost, listen: &str, stun: Option<&str>) -> Result<String, String> {
    let sock = Arc::new(tokio::net::UdpSocket::bind(listen).await.map_err(|e| format!("绑定 UDP carrier {listen} 失败: {e}"))?);
    let local = sock.local_addr().map_err(|e| e.to_string())?;
    let host = if local.ip().is_unspecified() { local_ipv4() } else { local.ip().to_string() };
    let mut advertised = format!("{host}:{}", local.port());
    if let Some(stun) = stun {
        if !stun.trim().is_empty() {
            if let Some(pub_addr) = stun_public_addr(&sock, stun.trim()).await {
                advertised = pub_addr.to_string();
                crate::log_line("info", &format!("STUN 发现公网 UDP 映射 {advertised}（本地 {local}）"));
            } else {
                crate::log_line("warn", &format!("STUN {stun} 无响应，UDP carrier 仅通告本地地址 {advertised}"));
            }
        }
    }
    shared.set_udp_addr(Some(advertised.clone()));
    *shared.carrier_udp.lock().unwrap() = Some(sock.clone());
    crate::log_line("info", &format!("UDP carrier 监听 {local}，对外通告 {advertised}（KCP + NAT 打洞）"));
    let my_raw: [u8; 32] = *shared.identity.id.as_bytes();
    let active = Arc::new(tokio::sync::Mutex::new(false));
    let sock2 = sock.clone();
    let rt = shared.rt.clone();
    rt.spawn(async move {
        let mut buf = vec![0u8; 65535];
        loop {
            let Ok((n, from)) = sock2.recv_from(&mut buf).await else {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            };
            let pkt = &buf[..n];
            if crate::carrier::parse_punch(pkt).is_some() {
                // 收到打洞包：回一个 SDPU，保持双方 NAT 映射
                let _ = sock2.send_to(&crate::carrier::punch_packet(&my_raw), from).await;
                continue;
            }
            if let Some((session, seq, flags, payload)) = crate::carrier::kcp_parse(pkt) {
                if flags & 1 == 0 { continue; } // 只处理 DATA
                // 只有携带 kcp_req 的首包才启动新会话；后续数据由会话任务消费
                let Ok(v) = serde_json::from_slice::<Value>(payload) else { continue };
                if v.get("t").and_then(Value::as_str) != Some("kcp_req") { continue; }
                {
                    let mut busy = active.lock().await;
                    if *busy { continue; }
                    *busy = true;
                }
                let sh = shared.clone();
                let pl = plugins.clone();
                let sk = sock2.clone();
                let act = active.clone();
                let payload = payload.to_vec();
                tokio::spawn(async move {
                    if let Err(e) = handle_kcp_request(sh, pl, sk, from, session, seq, &payload).await {
                        crate::log_line("warn", &format!("KCP carrier 请求 {from} 失败: {e}"));
                    }
                    *act.lock().await = false;
                });
            }
        }
    });
    Ok(advertised)
}

async fn handle_kcp_request(
    shared: Arc<Shared>,
    plugins: PluginHost,
    sock: Arc<tokio::net::UdpSocket>,
    from: std::net::SocketAddr,
    session: u32,
    req_seq: u32,
    payload: &[u8],
) -> Result<(), String> {
    let req: Value = serde_json::from_slice(payload).map_err(|e| format!("kcp_req 非 JSON: {e}"))?;
    let from_id = req.get("from").and_then(Value::as_str).unwrap_or("");
    let plugin = req.get("plugin").and_then(Value::as_str).unwrap_or("");
    let proto = req.get("proto").and_then(Value::as_str).unwrap_or("");
    let meta = req.get("meta").cloned().unwrap_or(json!({}));
    let ts = req.get("ts").and_then(Value::as_u64).unwrap_or(0);
    let sig = req.get("sig").and_then(Value::as_str).unwrap_or("");
    if now_ms().abs_diff(ts) > 120_000 { return Err("时间戳过期（防重放窗口 120 秒）".into()); }
    let Some(id_raw) = crate::identity::hex_decode(from_id) else { return Err("from 节点 ID 非法".into()) };
    if id_raw.len() != 32 { return Err("from 长度非法".into()); }
    let id_arr: [u8; 32] = id_raw.as_slice().try_into().map_err(|_| "节点 ID 长度非法".to_string())?;
    let pk = iroh::PublicKey::from_bytes(&id_arr).map_err(|e| format!("非法公钥: {e}"))?;
    let meta_s = serde_json::to_string(&meta).unwrap_or_default();
    let signed = format!("kcp1|{plugin}|{proto}|{meta_s}|{ts}");
    if !crate::identity::verify_hex(&pk, signed.as_bytes(), sig) {
        return Err(format!("节点 {from_id} 的 KCP 请求签名无效"));
    }
    if plugin != "tunnel" || proto != "tunnel" { return Err("UDP/KCP carrier 当前仅承载 tunnel".into()); }
    if !plugins.has("tunnel").await { return Err("目标子程序 tunnel 未加载".into()); }
    let service = meta.get("service").and_then(Value::as_str).unwrap_or("").to_string();
    let key = meta.get("key").and_then(Value::as_str).unwrap_or("").to_string();
    let resp = plugins
        .call("tunnel", json!({"op": "command", "cmd": "resolve", "args": [service, "--key", key, "--peer", from_id]}))
        .await;
    let target = resp
        .get("output")
        .and_then(|o| o.get("target"))
        .or_else(|| resp.get("target"))
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| format!("tunnel 拒绝服务 {service}: {}", resp.get("error").and_then(Value::as_str).unwrap_or("未知原因")))?;
    // 确认首包，随后在本会话上发送 READY
    crate::carrier::send_kcp_ack(&sock, from, session, req_seq).await;
    let mut conn = crate::carrier::KcpConn::new(sock, from, session);
    conn.send_reliable(b"READY", 4, 400).await.map_err(|e| format!("发送 KCP READY 失败: {e}"))?;
    let tcp = tokio::time::timeout(std::time::Duration::from_secs(10), TcpStream::connect(&target))
        .await
        .map_err(|_| "连接本地目标超时".to_string())?
        .map_err(|e| format!("连接本地目标失败: {e}"))?;
    let _ = tcp.set_nodelay(true);
    shared.bridge_conns.fetch_add(1, Ordering::Relaxed);
    crate::log_line("info", &format!("KCP(UDP) carrier 回退链路已接通 {from_id} -> 服务 {service} ({target})"));
    pipe_kcp_tcp(shared, conn, tcp).await;
    Ok(())
}

async fn pipe_kcp_tcp(shared: Arc<Shared>, conn: crate::carrier::KcpConn, tcp: TcpStream) {
    let conn = Arc::new(tokio::sync::Mutex::new(conn));
    let (mut tr, mut tw) = tcp.into_split();
    let up_shared = shared.clone();
    let up_conn = conn.clone();
    let up = tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match tr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    up_shared.bridge_bytes_up.fetch_add(n as u64, Ordering::Relaxed);
                    let mut c = up_conn.lock().await;
                    if c.send_reliable(&buf[..n], 2, 300).await.is_err() { break; }
                }
            }
        }
    });
    loop {
        let got = {
            let mut c = conn.lock().await;
            c.recv_reliable(300).await
        };
        match got {
            Ok((_, data)) => {
                shared.bridge_bytes_down.fetch_add(data.len() as u64, Ordering::Relaxed);
                if tw.write_all(&data).await.is_err() { break; }
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(_) => break,
        }
    }
    let _ = tw.shutdown().await;
    let _ = up.await;
}

/// 访问方：对已交换到的对端 UDP 地址打洞，打洞成功后用 KCP 发送带签名的 tunnel 请求并桥接。
pub async fn open_kcp_tunnel(shared: Arc<Shared>, tcp: TcpStream, peer: &str, plugin: &str, proto: &str, meta: &Value) -> Result<(), String> {
    let addr_s = shared.peer_udp_addr(peer).ok_or_else(|| format!("尚未通过地址交换获得节点 {peer} 的 UDP/打洞地址"))?;
    let remote: std::net::SocketAddr = addr_s.parse().map_err(|e| format!("对端 UDP 地址非法: {e}"))?;
    let sock = crate::carrier::KcpConn::bind("0.0.0.0:0").await.map_err(|e| format!("绑定本地 UDP 失败: {e}"))?;
    let my_raw: [u8; 32] = *shared.identity.id.as_bytes();
    let punched = crate::carrier::udp_punch(&sock, remote, &my_raw, 6, 250).await.map_err(|e| e.to_string())?;
    if !punched {
        return Err(format!("UDP 打洞失败（对端 {addr_s} 无响应；双方均为对称 NAT 时需中继/端口预测）"));
    }
    crate::log_line("info", &format!("UDP 打洞成功 -> {addr_s}，切换 KCP 隧道"));
    let mut rb = [0u8; 4];
    getrandom::fill(&mut rb).map_err(|e| e.to_string())?;
    let session = u32::from_be_bytes(rb).max(1);
    let ts = now_ms();
    let meta_s = serde_json::to_string(meta).unwrap_or_default();
    let signed = format!("kcp1|{plugin}|{proto}|{meta_s}|{ts}");
    let sig = shared.identity.sign_hex(signed.as_bytes());
    let req = serde_json::to_vec(&json!({"t": "kcp_req", "from": shared.node_id(), "plugin": plugin, "proto": proto, "meta": meta, "ts": ts, "sig": sig})).map_err(|e| e.to_string())?;
    let mut conn = crate::carrier::KcpConn::new(sock, remote, session);
    conn.send_reliable(&req, 4, 350).await.map_err(|e| format!("KCP 请求发送失败: {e}"))?;
    let (_, ready) = conn.recv_reliable(3000).await.map_err(|e| format!("等待 KCP READY 失败: {e}"))?;
    if ready != b"READY" { return Err("KCP 对端未就绪".into()); }
    shared.bridge_conns.fetch_add(1, Ordering::Relaxed);
    pipe_kcp_tcp(shared, conn, tcp).await;
    Ok(())
}
