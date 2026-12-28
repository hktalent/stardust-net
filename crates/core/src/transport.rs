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
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PathStat {
    pub attempts: u64,
    pub success: u64,
    pub fail: u64,
    pub last_ms: u64,
    pub ewma_ms: f64,
    pub last_ok_ms: u64,
}

#[derive(Debug, Default)]
pub struct TransportState {
    pub stats: Mutex<BTreeMap<String, PathStat>>,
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
        ProtocolInfo { id: "tcp", transport: "tcp", implemented: false, description: "预留：QUIC/UDP 被阻断时的 TCP 直连/中继回退" },
        ProtocolInfo { id: "kcp", transport: "udp/kcp", implemented: false, description: "预留：弱网高丢包下的 KCP 低延迟重传" },
        ProtocolInfo { id: "icmp", transport: "icmp", implemented: false, description: "预留：仅允许 ICMP 的极端受限网络回退" },
    ]
}

impl TransportState {
    pub fn record(&self, kind: &str, ok: bool, ms: u64) {
        let mut map = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let e = map.entry(kind.to_string()).or_default();
        e.attempts += 1;
        e.last_ms = ms;
        if ok {
            e.success += 1;
            e.ewma_ms = if e.ewma_ms <= 0.0 { ms as f64 } else { e.ewma_ms * 0.7 + ms as f64 * 0.3 };
            e.last_ok_ms = crate::util::now_ms();
        } else {
            e.fail += 1;
        }
    }

    pub fn view(&self) -> Value {
        let stats = self.stats.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let protos: Vec<Value> = builtin_protocols()
            .into_iter()
            .map(|p| {
                let st = stats.get(p.id).cloned().unwrap_or_default();
                json!({
                    "id": p.id, "transport": p.transport, "implemented": p.implemented,
                    "available": p.implemented, "description": p.description,
                    "attempts": st.attempts, "success": st.success, "fail": st.fail,
                    "last_ms": st.last_ms, "ewma_ms": (st.ewma_ms * 10.0).round() / 10.0,
                })
            })
            .collect();
        json!({"protocols": protos, "strategy": "race_direct_relay_first_success"})
    }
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
        let mut direct_fut = Box::pin(shared.endpoint.connect(direct_addr, shared.app_alpn()));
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
                    shared.transport.record("quic_direct", true, ms);
                    return Ok((conn, "quic_direct"));
                }
                Some((false, Ok(conn))) => {
                    let ms = started.elapsed().as_millis() as u64;
                    shared.transport.record("quic_relay", true, ms);
                    return Ok((conn, "quic_relay"));
                }
                Some((true, Err(_))) => direct_done = true,
                Some((false, Err(_))) => relay_done = true,
                None => break,
            }
        }
        // 两条路径都在窗口内失败：记录失败并走完整地址做最终尝试
        shared.transport.record("quic_direct", false, started.elapsed().as_millis() as u64);
        shared.transport.record("quic_relay", false, started.elapsed().as_millis() as u64);
    }

    let kind = if has_relay(&addr) && !has_direct(&addr) { "quic_relay" } else { "quic_direct" };
    let started = Instant::now();
    match tokio::time::timeout(timeout, shared.endpoint.connect(addr, shared.app_alpn())).await {
        Ok(Ok(conn)) => {
            shared.transport.record(kind, true, started.elapsed().as_millis() as u64);
            Ok((conn, kind))
        }
        Ok(Err(e)) => {
            shared.transport.record(kind, false, started.elapsed().as_millis() as u64);
            Err(format!("连接对端失败: {e}"))
        }
        Err(_) => {
            shared.transport.record(kind, false, started.elapsed().as_millis() as u64);
            Err("连接对端超时".to_string())
        }
    }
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
        assert!(ps.iter().any(|p| p.id == "tcp" && !p.implemented));
        assert!(ps.iter().any(|p| p.id == "kcp" && !p.implemented));
        assert!(ps.iter().any(|p| p.id == "icmp" && !p.implemented));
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
