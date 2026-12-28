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
    let listener: TcpListener = shared
        .rt
        .block_on(async { TcpListener::bind(&bind_addr).await })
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

/// 访问方一侧：经对端 TCP carrier 地址建立回退链路并发送 tunnel 请求头。
pub async fn open_carrier_tunnel(
    shared: Arc<Shared>,
    tcp: TcpStream,
    peer: &str,
    plugin: &str,
    proto: &str,
    meta: &Value,
) -> Result<(), String> {
    let addr = shared
        .peer_carrier_addr(peer)
        .ok_or_else(|| format!("尚未通过地址交换获得节点 {peer} 的 carrier 地址"))?;
    let seed = shared.identity.secret.to_bytes();
    let mut io = TcpFrameIo::connect_node(&addr, &seed, peer)
        .await
        .map_err(|e| format!("连接对端 TCP carrier {addr} 失败: {e}"))?;
    let req = serde_json::to_vec(&json!({"plugin": plugin, "proto": proto, "meta": meta})).map_err(|e| e.to_string())?;
    io.send(&req).await.map_err(|e| format!("发送 carrier 请求失败: {e}"))?;
    shared.bridge_conns.fetch_add(1, Ordering::Relaxed);
    pipe_carrier_tcp(shared.clone(), io, tcp).await;
    Ok(())
}