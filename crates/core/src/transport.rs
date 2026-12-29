//! 可扩展传输选路层（Transport Abstraction / Racing）。
//!
//! 目标：业务模块（tunnel / assist / 未来插件）不再直接绑定某一种底层链路，
//! 而是通过 [`connect_best`] 发起连接；核心并发尝试多条可用路径，取最先成功的路径，
//! 并持续记录各路径 RTT / 失败率。当某一路径阻塞或明显变慢时，下一次连接会优先并发其它路径。
//!
//! 当前已实现：`quic_direct`（iroh QUIC 直连 IPv4/IPv6 地址）与 `quic_relay`（iroh QUIC 经 relay 兜底）。
//! 预留扩展位：`tcp` / `kcp` / `icmp` —— 以 [`TransportBackend`] 描述，后续实现后注册进 [`builtin_protocols`]，
//! 上层插件与配置无需改动。

use crate::config::NodeConfig;
use crate::state::Shared;
use iroh::endpoint::Connection;
use iroh::{EndpointAddr, EndpointId};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PathStat {
    pub attempts: u64,
    pub success: u64,
    pub fail: u64,
    pub last_ms: u64,
    pub ewma_ms: f64,
    pub last_ok_ms: u64,
    #[serde(default)]
    pub consecutive_fail: u64,
}

#[derive(Debug, Default)]
pub struct TransportState {
    pub stats: Mutex<BTreeMap<String, PathStat>>,
    /// 最近一次端口/协议探测结果（target -> result）。
    pub probes: Mutex<BTreeMap<String, Value>>,
}

/// 协议描述：`implemented=false` 表示当前版本只预留接口（状态面板明确标注 unavailable）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProtocolInfo {
    pub id: &'static str,
    pub transport: &'static str,
    pub implemented: bool,
    pub description: &'static str,
}

pub fn builtin_protocols() -> Vec<ProtocolInfo> {
    vec![
        ProtocolInfo { id: "quic_direct", transport: "udp/quic", implemented: true, description: "iroh QUIC 直连 IPv4/IPv6，延迟最低，优先" },
        ProtocolInfo { id: "quic_relay", transport: "udp/quic+relay", implemented: true, description: "iroh QUIC 经 relay 加密转发，NAT/防火墙兜底" },
        ProtocolInfo { id: "tcp", transport: "tcp", implemented: true, description: "TCP 认证帧数据承载：双向挑战握手 + 每帧 keyed-BLAKE3 MAC 与流混淆（carrier 模块）" },
        ProtocolInfo { id: "wss", transport: "tcp/tls/websocket", implemented: true, description: "WebSocket/WSS 二进制帧数据承载（Rustls TLS + RFC6455 掩码帧，carrier 模块）" },
        ProtocolInfo { id: "kcp", transport: "udp/kcp", implemented: true, description: "KCP 风格可靠 UDP：会话/seq/ACK/超时重传（carrier 模块）" },
        ProtocolInfo { id: "icmp", transport: "icmp", implemented: true, description: "ICMP Echo 载荷小报文（ping -p，1~16 字节，仅控制/唤醒）" },
        ProtocolInfo { id: "piece_swarm", transport: "quic-blob + gossip", implemented: true, description: "类 BitTorrent 分片并发拉取：按缺失分片向多个持有者并行请求（每请求≤16 片、最多 8 组并发）、定向回包、在途去重、失败轮换；用于文件同步块增量与多源整文件下载" },
    ]
}

impl TransportState {
    pub fn load(path: &Path) -> Self {
        let st = Self::default();
        if let Ok(txt) = std::fs::read_to_string(path) {
            if let Ok(map) = serde_json::from_str::<BTreeMap<String, PathStat>>(&txt) {
                *st.stats.lock().unwrap_or_else(|e| e.into_inner()) = map;
            }
        }
        st
    }

    pub fn persist(&self, path: &Path) {
        let map = self.stats.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Ok(txt) = serde_json::to_string_pretty(&map) {
            let _ = std::fs::write(path, txt);
        }
    }

    pub fn record(&self, kind: &str, ok: bool, ms: u64) {
        let mut map = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let e = map.entry(kind.to_string()).or_default();
        e.attempts += 1;
        e.last_ms = ms;
        if ok {
            e.success += 1;
            e.consecutive_fail = 0;
            e.ewma_ms = if e.ewma_ms <= 0.0 { ms as f64 } else { e.ewma_ms * 0.7 + ms as f64 * 0.3 };
            e.last_ok_ms = crate::util::now_ms();
        } else {
            e.fail += 1;
            e.consecutive_fail = e.consecutive_fail.saturating_add(1);
        }
    }

    /// 慢/连续失败路径降权：连续失败 >=3 次，或 EWMA 超过阈值（且有成功样本）。
    pub fn is_slow(&self, kind: &str, slow_ms: u64) -> bool {
        let map = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(kind) {
            Some(s) => s.consecutive_fail >= 3 || (s.success > 0 && s.ewma_ms > slow_ms as f64),
            None => false,
        }
    }

    pub fn view(&self) -> Value {
        let stats = self.stats.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let slow_ms = NodeConfig::load(&crate::config::Paths::new(crate::config::Paths::default_root()).config()).transport.slow_threshold_ms;
        let protos: Vec<Value> = builtin_protocols()
            .into_iter()
            .map(|p| {
                let st = stats.get(p.id).cloned().unwrap_or_default();
                let deprioritized = st.consecutive_fail >= 3 || (st.success > 0 && st.ewma_ms > slow_ms as f64);
                json!({
                    "id": p.id, "transport": p.transport, "implemented": p.implemented,
                    "available": p.implemented, "description": p.description,
                    "attempts": st.attempts, "success": st.success, "fail": st.fail,
                    "last_ms": st.last_ms, "ewma_ms": (st.ewma_ms * 10.0).round() / 10.0,
                    "consecutive_fail": st.consecutive_fail,
                    "priority": if deprioritized { "deprioritized" } else { "normal" },
                })
            })
            .collect();
        let probes = self.probes.lock().unwrap_or_else(|e| e.into_inner()).clone();
        json!({"protocols": protos, "strategy": "race_direct_relay_first_success+auto_deprioritize", "slow_threshold_ms": slow_ms, "probes": probes})
    }
}

fn record_persist(shared: &Shared, kind: &str, ok: bool, ms: u64) {
    shared.transport.record(kind, ok, ms);
    shared.transport.persist(&shared.paths.root.join("transport.json"));
}

fn has_direct(addr: &EndpointAddr) -> bool {
    addr.addrs.iter().any(|a| a.is_ip())
}
fn has_relay(addr: &EndpointAddr) -> bool {
    addr.addrs.iter().any(|a| a.is_relay())
}

fn direct_only_addr(addr: &EndpointAddr) -> Option<EndpointAddr> {
    let addrs: std::collections::BTreeSet<_> = addr.addrs.iter().filter(|a| a.is_ip()).cloned().collect();
    if addrs.is_empty() {
        return None;
    }
    Some(EndpointAddr { id: addr.id, addrs })
}

/// 并发尝试候选路径，取最先成功的连接；记录 RTT 供诊断与后续路由策略使用。
pub async fn connect_best(shared: &Shared, peer: &str, timeout: Duration) -> Result<(Connection, &'static str), String> {
    let peer_id: EndpointId = peer.parse().map_err(|_| format!("非法节点 ID: {peer}"))?;
    let addr = shared.peer_addr(peer).unwrap_or_else(|| EndpointAddr::from(peer_id));
    let cfg = NodeConfig::load(&shared.paths.config());
    let race_ms = cfg.transport.race_timeout_ms.max(300).min(30_000);
    let direct = direct_only_addr(&addr);
    let can_race = cfg.transport.race_direct_relay && has_direct(&addr) && has_relay(&addr);

    if can_race && direct.is_some() {
        let direct_addr = direct.unwrap();
        let started = Instant::now();
        let slow_ms = cfg.transport.slow_threshold_ms;
        let direct_slow = shared.transport.is_slow("quic_direct", slow_ms);
        let ep = shared.endpoint.clone();
        let alpn = shared.app_alpn().to_vec();
        let mut direct_fut = Box::pin(async move {
            // 直连路径已被判定慢/连续失败：让 relay 先行 600ms，再并发直连（自动降权）
            if direct_slow {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            ep.connect(direct_addr, &alpn).await
        });
        let mut relay_fut = Box::pin(shared.endpoint.connect(addr.clone(), shared.app_alpn()));
        let mut direct_done = false;
        let mut relay_done = false;
        let deadline = started + Duration::from_millis(race_ms);
        loop {
            if direct_done && relay_done {
                break;
            }
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                break;
            }
            let res: Option<(bool, Result<Connection, iroh::endpoint::ConnectError>)> = if !direct_done && !relay_done {
                tokio::select! {
                    r = &mut direct_fut => Some((true, r)),
                    r = &mut relay_fut => Some((false, r)),
                    _ = tokio::time::sleep(remain) => None,
                }
            } else if !direct_done {
                tokio::select! {
                    r = &mut direct_fut => Some((true, r)),
                    _ = tokio::time::sleep(remain) => None,
                }
            } else {
                tokio::select! {
                    r = &mut relay_fut => Some((false, r)),
                    _ = tokio::time::sleep(remain) => None,
                }
            };
            match res {
                Some((true, Ok(conn))) => {
                    let ms = started.elapsed().as_millis() as u64;
                    record_persist(shared, "quic_direct", true, ms);
                    return Ok((conn, "quic_direct"));
                }
                Some((false, Ok(conn))) => {
                    let ms = started.elapsed().as_millis() as u64;
                    record_persist(shared, "quic_relay", true, ms);
                    return Ok((conn, "quic_relay"));
                }
                Some((true, Err(_))) => direct_done = true,
                Some((false, Err(_))) => relay_done = true,
                None => break,
            }
        }
        // 两条路径都在窗口内失败：记录失败并走完整地址做最终尝试
        record_persist(shared, "quic_direct", false, started.elapsed().as_millis() as u64);
        record_persist(shared, "quic_relay", false, started.elapsed().as_millis() as u64);
    }

    let kind = if has_relay(&addr) && !has_direct(&addr) { "quic_relay" } else { "quic_direct" };
    let started = Instant::now();
    match tokio::time::timeout(timeout, shared.endpoint.connect(addr, shared.app_alpn())).await {
        Ok(Ok(conn)) => {
            record_persist(shared, kind, true, started.elapsed().as_millis() as u64);
            Ok((conn, kind))
        }
        Ok(Err(e)) => {
            record_persist(shared, kind, false, started.elapsed().as_millis() as u64);
            Err(format!("连接对端失败: {e}"))
        }
        Err(_) => {
            record_persist(shared, kind, false, started.elapsed().as_millis() as u64);
            Err("连接对端超时".to_string())
        }
    }
}

// ---------------------------------------------------------------------------
// 端口 / 协议探测（TCP / TLS / WS / WSS / ICMP）
// ---------------------------------------------------------------------------

fn parse_target(target: &str) -> Result<(String, u16, String, String), String> {
    let t = target.trim();
    let (scheme, rest) = t.split_once("://").ok_or_else(|| format!("探测目标需带协议前缀: tcp:// tls:// ws:// wss:// icmp:// ({target})"))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme == "icmp" {
        let host = rest.trim_end_matches('/').to_string();
        if host.is_empty() {
            return Err("icmp:// 缺少主机名".into());
        }
        return Ok((scheme, 0, host, "/".into()));
    }
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = hostport.rsplit_once(':').ok_or_else(|| format!("缺少端口: {target}"))?;
    let port: u16 = port.parse().map_err(|_| format!("非法端口: {target}"))?;
    if host.is_empty() {
        return Err(format!("缺少主机: {target}"));
    }
    Ok((scheme, port, host.to_string(), path.to_string()))
}

async fn probe_ws_handshake<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(stream: &mut S, host: &str, path: &str) -> Result<String, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, crate::util::random_hex(16).as_bytes());
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n");
    stream.write_all(req.as_bytes()).await.map_err(|e| format!("发送 WebSocket Upgrade 失败: {e}"))?;
    let mut buf = [0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await.map_err(|_| "等待 WebSocket 响应超时".to_string())?.map_err(|e| format!("读取响应失败: {e}"))?;
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    if head.starts_with("HTTP/1.1 101") || head.starts_with("HTTP/1.0 101") {
        Ok("101 Switching Protocols".into())
    } else {
        Err(format!("非 101 响应: {}", head.lines().next().unwrap_or("").chars().take(80).collect::<String>()))
    }
}

pub async fn probe_target(target: &str) -> Value {
    let started = Instant::now();
    let parsed = parse_target(target);
    let (scheme, port, host, path) = match parsed {
        Ok(v) => v,
        Err(e) => return json!({"target": target, "ok": false, "kind": "invalid", "error": e, "ms": 0}),
    };
    match scheme.as_str() {
        "tcp" => {
            match tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect((host.as_str(), port))).await {
                Ok(Ok(_)) => json!({"target": target, "ok": true, "kind": "tcp", "ms": started.elapsed().as_millis() as u64}),
                Ok(Err(e)) => json!({"target": target, "ok": false, "kind": "tcp", "error": e.to_string(), "ms": started.elapsed().as_millis() as u64}),
                Err(_) => json!({"target": target, "ok": false, "kind": "tcp", "error": "连接超时", "ms": started.elapsed().as_millis() as u64}),
            }
        }
        "tls" | "wss" => {
            let tcp = match tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect((host.as_str(), port))).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => return json!({"target": target, "ok": false, "kind": scheme, "error": e.to_string(), "ms": started.elapsed().as_millis() as u64}),
                Err(_) => return json!({"target": target, "ok": false, "kind": scheme, "error": "TCP 连接超时", "ms": started.elapsed().as_millis() as u64}),
            };
            let _ = rustls::crypto::ring::default_provider().install_default();
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let cfg = match rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth() {
                c => c,
            };
            let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(cfg));
            let server_name = match rustls::pki_types::ServerName::try_from(host.clone()) {
                Ok(n) => n,
                Err(e) => return json!({"target": target, "ok": false, "kind": scheme, "error": format!("非法 TLS 主机名: {e}"), "ms": started.elapsed().as_millis() as u64}),
            };
            let mut tls = match tokio::time::timeout(Duration::from_secs(5), connector.connect(server_name, tcp)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => return json!({"target": target, "ok": false, "kind": scheme, "error": format!("TLS 握手失败: {e}"), "ms": started.elapsed().as_millis() as u64}),
                Err(_) => return json!({"target": target, "ok": false, "kind": scheme, "error": "TLS 握手超时", "ms": started.elapsed().as_millis() as u64}),
            };
            if scheme == "wss" {
                match probe_ws_handshake(&mut tls, &host, &path).await {
                    Ok(detail) => json!({"target": target, "ok": true, "kind": "wss", "detail": detail, "ms": started.elapsed().as_millis() as u64}),
                    Err(e) => json!({"target": target, "ok": false, "kind": "wss", "error": e, "ms": started.elapsed().as_millis() as u64}),
                }
            } else {
                json!({"target": target, "ok": true, "kind": "tls", "detail": "TLS handshake ok", "ms": started.elapsed().as_millis() as u64})
            }
        }
        "ws" => {
            let mut tcp = match tokio::time::timeout(Duration::from_secs(3), tokio::net::TcpStream::connect((host.as_str(), port))).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => return json!({"target": target, "ok": false, "kind": "ws", "error": e.to_string(), "ms": started.elapsed().as_millis() as u64}),
                Err(_) => return json!({"target": target, "ok": false, "kind": "ws", "error": "TCP 连接超时", "ms": started.elapsed().as_millis() as u64}),
            };
            match probe_ws_handshake(&mut tcp, &host, &path).await {
                Ok(detail) => json!({"target": target, "ok": true, "kind": "ws", "detail": detail, "ms": started.elapsed().as_millis() as u64}),
                Err(e) => json!({"target": target, "ok": false, "kind": "ws", "error": e, "ms": started.elapsed().as_millis() as u64}),
            }
        }
        "icmp" => {
            #[cfg(target_os = "windows")]
            let mut cmd = { let mut c = tokio::process::Command::new("ping"); c.args(["-n", "1", "-w", "1500", &host]); c };
            #[cfg(not(target_os = "windows"))]
            let mut cmd = { let mut c = tokio::process::Command::new("ping"); c.args(["-c", "1", &host]); c };
            match tokio::time::timeout(Duration::from_secs(3), cmd.output()).await {
                Ok(Ok(out)) if out.status.success() => json!({"target": target, "ok": true, "kind": "icmp", "detail": String::from_utf8_lossy(&out.stdout).lines().find(|l| l.contains("time") || l.contains("TTL")).unwrap_or("reply ok").trim(), "ms": started.elapsed().as_millis() as u64}),
                Ok(Ok(out)) => json!({"target": target, "ok": false, "kind": "icmp", "error": format!("ping 失败（exit {}）", out.status.code().unwrap_or(-1)), "ms": started.elapsed().as_millis() as u64}),
                Ok(Err(e)) => json!({"target": target, "ok": false, "kind": "icmp", "error": format!("无法执行 ping: {e}"), "ms": started.elapsed().as_millis() as u64}),
                Err(_) => json!({"target": target, "ok": false, "kind": "icmp", "error": "ping 超时", "ms": started.elapsed().as_millis() as u64}),
            }
        }
        other => json!({"target": target, "ok": false, "kind": other, "error": "不支持的探测协议（支持 tcp:// tls:// ws:// wss:// icmp://）", "ms": 0}),
    }
}

/// 并发探测多个目标并写回 Shared.transport.probes。
pub async fn run_probes(shared: &Arc<Shared>, targets: &[String]) -> Vec<Value> {
    let mut handles = Vec::new();
    for t in targets {
        let t = t.trim().to_string();
        if t.is_empty() { continue; }
        handles.push(tokio::spawn(async move { (t.clone(), probe_target(&t).await) }));
    }
    let mut out = Vec::new();
    for h in handles {
        if let Ok((t, v)) = h.await {
            shared.transport.probes.lock().unwrap_or_else(|e| e.into_inner()).insert(t, v.clone());
            out.push(v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::TransportAddr;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::str::FromStr;

    fn addr_with(ip: bool, relay: bool) -> EndpointAddr {
        let mut addrs = std::collections::BTreeSet::new();
        if ip {
            addrs.insert(TransportAddr::Ip(std::net::SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 4433))));
        }
        if relay {
            addrs.insert(TransportAddr::Relay(iroh::RelayUrl::from_str("https://relay.example.com").unwrap()));
        }
        EndpointAddr { id: iroh::SecretKey::generate().public(), addrs }
    }

    #[test]
    fn protocol_matrix_is_explicit() {
        let ps = builtin_protocols();
        assert!(ps.iter().any(|p| p.id == "quic_direct" && p.implemented));
        assert!(ps.iter().any(|p| p.id == "quic_relay" && p.implemented));
        assert!(ps.iter().any(|p| p.id == "tcp" && p.implemented));
        assert!(ps.iter().any(|p| p.id == "kcp" && p.implemented));
        assert!(ps.iter().any(|p| p.id == "wss" && p.implemented));
        assert!(ps.iter().any(|p| p.id == "icmp" && p.implemented));
    }

    #[test]
    fn direct_only_strips_relay() {
        let a = addr_with(true, true);
        let d = direct_only_addr(&a).expect("direct");
        assert!(d.addrs.iter().all(|x| x.is_ip()));
        assert!(!d.addrs.iter().any(|x| x.is_relay()));
        assert!(direct_only_addr(&addr_with(false, true)).is_none());
    }

    #[test]
    fn parse_probe_targets() {
        assert_eq!(parse_target("tcp://127.0.0.1:80").unwrap(), ("tcp".into(), 80, "127.0.0.1".into(), "/".into()));
        assert_eq!(parse_target("wss://example.com:443/ws").unwrap(), ("wss".into(), 443, "example.com".into(), "/ws".into()));
        assert_eq!(parse_target("icmp://127.0.0.1").unwrap().0, "icmp");
        assert!(parse_target("127.0.0.1:80").is_err());
    }

    #[test]
    fn slow_path_deprioritized() {
        let st = TransportState::default();
        for _ in 0..3 { st.record("quic_direct", false, 100); }
        assert!(st.is_slow("quic_direct", 800));
        st.record("quic_direct", true, 50);
        assert!(!st.is_slow("quic_direct", 800));
        for _ in 0..2 { st.record("quic_direct", true, 2000); }
        assert!(st.is_slow("quic_direct", 500));
    }

    #[test]
    fn stats_track_success_and_failure() {
        let st = TransportState::default();
        st.record("quic_direct", true, 20);
        st.record("quic_direct", false, 100);
        let v = st.view();
        let d = v["protocols"].as_array().unwrap().iter().find(|p| p["id"] == "quic_direct").unwrap();
        assert_eq!(d["attempts"], 2);
        assert_eq!(d["success"], 1);
        assert_eq!(d["fail"], 1);
    }
}
