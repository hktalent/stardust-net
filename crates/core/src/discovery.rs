//! 局域网多播发现（签名信标）+ 发现诊断。
//!
//! 设计目标：在同一个广播域/支持组播的局域网内，终端无需手工交换票据即可互相发现；
//! 跨三层网段时组播通常不可达，此时依赖 `bootstrap_peers` 里的站点种子 + 优质节点目录交换。
//!
//! 安全：信标只包含 `node_id / ticket / ts / sig`，由节点 Ed25519 私钥签名；
//! 接收方必须验证签名、票据内节点 ID 与 `node_id` 一致、时间戳在 ±120 秒内，防止票据投毒与重放。

use crate::config::NodeConfig;
use crate::gossip_hub::GossipHub;
use crate::identity::{hex_decode, verify_hex};
use crate::runtime::{addr_to_ticket, parse_node_ticket};
use crate::state::Shared;
use crate::util::now_ms;
use serde_json::{json, Value};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

pub const LAN_SIG_PREFIX: &str = "stardust/lan/v1\n";

/// 信标签名原文（hex 票据作为字符串）。
pub fn lan_sign_payload(node_id: &str, ticket: &str, ts: u64) -> String {
    format!("{LAN_SIG_PREFIX}{node_id}\n{ticket}\n{ts}")
}

/// 构造一个已签名的局域网信标 JSON。
pub fn build_beacon(shared: &Arc<Shared>) -> Value {
    let ticket = addr_to_ticket(&shared.endpoint.addr());
    let node_id = shared.node_id();
    let ts = now_ms();
    let sig = shared.identity.sign_hex(lan_sign_payload(&node_id, &ticket, ts).as_bytes());
    json!({"v": 1, "node_id": node_id, "ticket": ticket, "ts": ts, "sig": sig})
}

/// 校验收到的信标；成功返回 `(node_id, ticket, EndpointAddr)`。
pub fn verify_beacon(v: &Value) -> Result<(String, String, iroh::EndpointAddr), String> {
    if v.get("v").and_then(Value::as_u64) != Some(1) {
        return Err("版本不支持".into());
    }
    let node_id = v.get("node_id").and_then(Value::as_str).unwrap_or("").trim();
    let ticket = v.get("ticket").and_then(Value::as_str).unwrap_or("").trim();
    let ts = v.get("ts").and_then(Value::as_u64).unwrap_or(0);
    let sig = v.get("sig").and_then(Value::as_str).unwrap_or("");
    if node_id.is_empty() || ticket.is_empty() || sig.is_empty() {
        return Err("字段缺失".into());
    }
    let now = now_ms();
    if now.abs_diff(ts) > 120_000 {
        return Err("时间戳超出窗口".into());
    }
    let Some(pk_vec) = hex_decode(node_id) else { return Err("node_id 非法".into()) };
    let Ok(pk_bytes) = <[u8; 32]>::try_from(pk_vec.as_slice()) else { return Err("node_id 长度非法".into()) };
    let Ok(pk) = iroh::PublicKey::from_bytes(&pk_bytes) else { return Err("node_id 不是合法公钥".into()) };
    if !verify_hex(&pk, lan_sign_payload(node_id, ticket, ts).as_bytes(), sig) {
        return Err("签名校验失败".into());
    }
    let addr = parse_node_ticket(ticket)?;
    if addr.id.to_string() != node_id {
        return Err("票据节点 ID 与信标不一致".into());
    }
    Ok((node_id.to_string(), ticket.to_string(), addr))
}

/// 解析组播地址（只接受 IPv4 组播 224.0.0.0/4）。
pub fn parse_multicast(s: &str) -> Result<SocketAddrV4, String> {
    let addr: SocketAddrV4 = s.trim().parse().map_err(|_| format!("组播地址非法: {s}（示例 239.255.42.99:47420）"))?;
    if !addr.ip().is_multicast() {
        return Err(format!("不是 IPv4 组播地址: {}", addr.ip()));
    }
    Ok(addr)
}

/// 本机所有可用于局域网发现的广播目的地：
/// - 受限广播 255.255.255.255（同广播域）
/// - 每块启用 IFF_BROADCAST 的 IPv4 网卡的子网定向广播地址（例如 192.168.1.255，跨网段 VLAN 内也有效）
/// 组播组地址由调用方单独发送，这里不重复包含。
pub fn broadcast_targets(port: u16) -> Vec<SocketAddrV4> {
    let mut out: Vec<SocketAddrV4> = Vec::new();
    out.push(SocketAddrV4::new(Ipv4Addr::BROADCAST, port));
    #[cfg(unix)]
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) == 0 && !ifap.is_null() {
            let mut cur = ifap;
            while !cur.is_null() {
                let ifa = &*cur;
                #[cfg(target_os = "macos")]
                let bcast = ifa.ifa_dstaddr;
                // Linux/musl: libc exposes `ifa_ifu` as a raw `*mut sockaddr` (C's `ifu_broadaddr` is a macro
                // that dereferences this pointer), unlike macOS which exposes `ifa_dstaddr` directly.
                #[cfg(all(unix, not(target_os = "macos")))]
                let bcast = ifa.ifa_ifu;
                if !ifa.ifa_addr.is_null() && !bcast.is_null() {
                    let fam = (*ifa.ifa_addr).sa_family as i32;
                    if fam == libc::AF_INET && (ifa.ifa_flags & libc::IFF_BROADCAST as u32) != 0 {
                        let sin = &*(bcast as *const libc::sockaddr_in);
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                        if !ip.is_unspecified() && !ip.is_multicast() {
                            let a = SocketAddrV4::new(ip, port);
                            if !out.contains(&a) { out.push(a); }
                        }
                    }
                }
                cur = ifa.ifa_next;
            }
            libc::freeifaddrs(ifap);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = port;
    }
    out
}

/// 启动局域网发现线程（阻塞 UDP 收发放在独立 OS 线程，不占用 tokio worker）。
/// `use_loopback=true` 时也接收本机回环信标，便于同机多数据目录测试。
pub fn spawn_lan_discovery(shared: Arc<Shared>, hub: Arc<GossipHub>, cfg: NodeConfig) {
    if !cfg.lan_discovery {
        crate::runtime::log_line("info", "局域网发现已关闭（lan_discovery=false）");
        return;
    }
    let group = match parse_multicast(&cfg.lan_multicast) {
        Ok(g) => g,
        Err(e) => {
            *shared.lan_error.lock().unwrap() = Some(e.clone());
            crate::runtime::log_line("warn", &format!("局域网发现未启动: {e}"));
            return;
        }
    };
    let interval = Duration::from_secs(cfg.lan_interval_s.clamp(1, 60));
    let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, group.port());
    // 在 bind 之前设置复用，允许同机多实例（不同数据目录/测试）同时监听同一组播端口。
    let socket = match (|| -> std::io::Result<UdpSocket> {
        let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
        sock.set_reuse_address(true)?;
        #[cfg(unix)]
        let _ = sock.set_reuse_port(true);
        sock.bind(&socket2::SockAddr::from(bind_addr))?;
        Ok(sock.into())
    })() {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("绑定局域网发现端口 {} 失败: {e}", group.port());
            *shared.lan_error.lock().unwrap() = Some(msg.clone());
            crate::runtime::log_line("warn", &msg);
            return;
        }
    };
    // 允许向 255.255.255.255 / 各网卡子网广播地址发送信标（同网段免配置互相发现）
    if let Err(e) = socket.set_broadcast(true) {
        crate::runtime::log_line("warn", &format!("启用 UDP 广播发送失败: {e}"));
    }
    // 组播 TTL=4：在交换机/路由允许 IGMP 代理或跨网段组播的内网中可跨三层网段发现
    if let Err(e) = socket.set_multicast_ttl_v4(4) {
        crate::runtime::log_line("warn", &format!("设置组播 TTL 失败: {e}"));
    }
    if let Err(e) = socket.join_multicast_v4(group.ip(), &Ipv4Addr::UNSPECIFIED) {
        let msg = format!("加入组播组 {} 失败: {e}（仍将继续发送信标）", group.ip());
        *shared.lan_error.lock().unwrap() = Some(msg.clone());
        crate::runtime::log_line("warn", &msg);
    }
    let _ = socket.set_multicast_loop_v4(true);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(500)));
    crate::runtime::log_line("info", &format!("局域网发现已启动：组播 {group}，间隔 {}s", interval.as_secs()));
    let _ = std::thread::Builder::new().name("stardust-lan".into()).spawn(move || {
        let mut last_send = std::time::Instant::now() - interval;
        let mut buf = [0u8; 8192];
        loop {
            if last_send.elapsed() >= interval {
                let b = build_beacon(&shared);
                if let Ok(bytes) = serde_json::to_vec(&b) {
                    // 1) 组播（TTL=4，支持组播路由时可跨网段）
                    match socket.send_to(&bytes, group) {
                        Ok(_) => { shared.lan_sent.fetch_add(1, Ordering::Relaxed); }
                        Err(e) => { *shared.lan_error.lock().unwrap() = Some(format!("发送组播信标失败: {e}")); }
                    }
                    // 2) 受限广播 + 每个网卡的子网定向广播（同一内网/同网段零配置发现）
                    for dst in broadcast_targets(group.port()) {
                        if let Ok(n) = socket.send_to(&bytes, dst) {
                            let _ = n;
                            shared.lan_sent.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                last_send = std::time::Instant::now();
            }
            match socket.recv_from(&mut buf) {
                Ok((n, _src)) => {
                    let Ok(v) = serde_json::from_slice::<Value>(&buf[..n]) else { continue };
                    match verify_beacon(&v) {
                        Ok((node_id, ticket, addr)) => {
                            if node_id == shared.node_id() {
                                continue;
                            }
                            shared.lan_recv.fetch_add(1, Ordering::Relaxed);
                            shared.lan_peers.lock().unwrap().insert(node_id.clone(), now_ms());
                            shared.memory_lookup.set_endpoint_info(addr.clone());
                            let is_new = shared.touch_peer(&node_id, Some(ticket));
                            let hub2 = hub.clone();
                            let id = addr.id;
                            shared.rt.spawn(async move {
                                hub2.join_peer_everywhere(id).await;
                            });
                            if is_new {
                                crate::runtime::log_line("info", &format!("局域网发现新节点 {}", crate::util::short(&node_id, 16)));
                                let payload = json!({"node_id": node_id, "via": "lan-multicast"});
                                let _ = shared.events_tx.send(("net/lan".into(), payload));
                            }
                        }
                        Err(e) => {
                            // 只记录错误类型，避免被伪造包刷屏；不更新 lan_error 之外的状态。
                            let mut slot = shared.lan_error.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(format!("忽略非法局域网信标: {e}"));
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => {
                    *shared.lan_error.lock().unwrap() = Some(format!("接收组播失败: {e}"));
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    });
}

/// `net doctor` 诊断输出（供 CLI / 控制台展示）。
pub fn doctor_view(shared: &Arc<Shared>, cfg: &NodeConfig) -> Value {
    let peers = shared.peers_snapshot();
    let online = peers.iter().filter(|p| p.get("online").and_then(Value::as_bool) == Some(true)).count();
    let lan_peers: Vec<Value> = {
        let now = now_ms();
        let map = shared.lan_peers.lock().unwrap();
        map.iter()
            .map(|(id, ts)| json!({"node_id": id, "age_ms": now.saturating_sub(*ts)}))
            .collect()
    };
    let mut advice: Vec<String> = Vec::new();
    if !cfg.lan_discovery {
        advice.push("局域网自动发现已关闭：同网段节点需手工 peer add 或在 bootstrap_peers 配置".into());
    } else if lan_peers.is_empty() {
        advice.push("尚未收到局域网组播信标：请确认同网段有其它节点、系统/防火墙允许 UDP 组播 224.0.0.0/4，以及交换机未禁用 IGMP".into());
    }
    if cfg.bootstrap_peers.is_empty() && !cfg.use_relay && lan_peers.is_empty() && online == 0 {
        advice.push("当前为纯直连模式且没有引导节点：跨网段场景请把站点种子票据加入 bootstrap_peers（stardust peer add <ticket>）".into());
    }
    if cfg.use_relay && online == 0 {
        advice.push("公共 relay 模式下仍无在线节点：检查网络是否允许 UDP 出站/QUIC，或配置站点种子".into());
    }
    if cfg.site_seed {
        advice.push("本节点为站点种子/信标模式：保持常在线；跨网段终端应把本节点票据配置为 bootstrap_peers".into());
    }
    if advice.is_empty() {
        advice.push("网络诊断未发现明显问题".into());
    }
    json!({
        "node_id": shared.node_id(),
        "version": shared.version,
        "use_relay": shared.use_relay,
        "site_seed": cfg.site_seed,
        "lan_discovery": {
            "enabled": cfg.lan_discovery,
            "multicast": cfg.lan_multicast,
            "interval_s": cfg.lan_interval_s,
            "sent": shared.lan_sent.load(Ordering::Relaxed),
            "recv": shared.lan_recv.load(Ordering::Relaxed),
            "peers": lan_peers,
            "last_error": shared.lan_error.lock().unwrap().clone(),
        },
        "bootstrap_peers": cfg.bootstrap_peers.len(),
        "known_peers": peers.len(),
        "online_peers": online,
        "transport": shared.transport.view(),
        "peers": peers,
        "advice": advice,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_multicast() {
        assert!(parse_multicast("192.168.1.5:47420").is_err());
        assert!(parse_multicast("239.255.42.99:47420").is_ok());
    }

    #[test]
    fn beacon_roundtrip_rejects_tamper() {
        // 仅测试签名函数与校验逻辑：构造真实节点身份与票据。
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::new(dir.path());
        let id = crate::identity::Identity::load_or_create(&paths).unwrap();
        let node_id = id.node_id();
        let ticket = "ticket-value";
        let ts = now_ms();
        let sig = id.sign_hex(lan_sign_payload(&node_id, ticket, ts).as_bytes());
        let mut v = json!({"v": 1, "node_id": node_id, "ticket": ticket, "ts": ts, "sig": sig});
        // 合法签名但票据非法：应报票据错误而非签名错误
        let err = verify_beacon(&v).unwrap_err();
        assert!(err.contains("票据") || err.contains("ticket"), "unexpected: {err}");
        v["sig"] = json!("00".repeat(64));
        let err2 = verify_beacon(&v).unwrap_err();
        assert!(err2.contains("签名") || err2.contains("票据"), "unexpected: {err2}");
    }
}
