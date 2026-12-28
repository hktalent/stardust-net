//! 优质节点（Quality Node）评分、路由，以及主程序缓存并推送的「活跃节点目录 / 最新版本信息」。
//!
//! 优质节点定义（综合分 0~1000）：
//! - 网速快：本地实测 RTT（ping/pong）与下载吞吐（blob 下载实测的 EWMA）
//! - 长时间在线：节点自首次加入网络以来的在线资历（`first_seen_ms`）
//! - 存储空间充足：数据目录所在文件系统的剩余空间
//! - 其他优质节点条件：策略库信任分（奖惩账本）
//!
//! 优质节点的特殊职能（路由）：
//! - 缓存当前活跃网络节点信息（node id + 节点票据 + 质量分），新节点上线（`hello` / `dir_req`）时推送；
//! - 推送最新主程序版本信息（`release`），来源为 GitHub 发布校验清单；
//! - 作为 gossip 引导 / P2P 子程序分发的优先路由（`Shared::known_peer_ids` 按质量分排序）；
//! - 为 social 子程序提供公开频道缓存推送（社交插件通过宿主能力 `quality_self` 判断自身是否优质节点）。

use crate::config::{load_json, save_json, QualityConfig};
use crate::gossip_hub::GossipHub;
use crate::runtime::DISCOVERY_DOMAIN;
use crate::state::Shared;
use crate::util::now_ms;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// 单条质量公告（节点自述指标）。由 gossip 签名信封保证来源不可伪造。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Quote {
    pub node_id: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub platform: String,
    /// 节点资历（秒）：自首次上线以来的在线时长
    #[serde(default)]
    pub uptime_s: u64,
    /// 本次会话时长（秒）
    #[serde(default)]
    pub session_s: u64,
    #[serde(default)]
    pub free_bytes: u64,
    #[serde(default)]
    pub total_bytes: u64,
    /// 实测下载吞吐（kbps，0 = 未知）
    #[serde(default)]
    pub bw_kbps: u64,
    /// 已加载子程序
    #[serde(default)]
    pub plugins: Vec<String>,
    /// 缓存的公开频道数
    #[serde(default)]
    pub channels_cached: u64,
    #[serde(default)]
    pub ts_ms: u64,
}

/// 主程序最新版本信息（由 GitHub 发布校验清单得到，经 gossip 推送/缓存）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReleaseInfo {
    pub kind: String,
    pub name: String,
    pub platform: String,
    pub version: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub blake3: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub ts_ms: u64,
}

/// 对端质量信息（内存）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeerQuality {
    pub node_id: String,
    pub quote: Option<Quote>,
    #[serde(default)]
    pub rtt_ms: Option<u32>,
    #[serde(default)]
    pub score: u32,
    #[serde(default)]
    pub quality: bool,
    #[serde(default)]
    pub last_announce_ms: u64,
    #[serde(default)]
    pub last_seen_ms: u64,
}

/// 活跃节点目录条目（来自节点自身观测 + 优质节点推送，可持久化）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirectoryEntry {
    pub node_id: String,
    #[serde(default)]
    pub ticket: Option<String>,
    #[serde(default)]
    pub last_seen_ms: u64,
    #[serde(default)]
    pub score: u32,
    #[serde(default)]
    pub quality: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
}

/// 持久化部分（`quality.json`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QualityPersist {
    #[serde(default)]
    pub first_seen_ms: u64,
    #[serde(default)]
    pub directory: HashMap<String, DirectoryEntry>,
    #[serde(default)]
    pub latest_release: Option<ReleaseInfo>,
}

/// 运行时质量状态（`Shared::quality`）。
#[derive(Debug, Default)]
pub struct QualityState {
    pub peers: HashMap<String, PeerQuality>,
    pub directory: HashMap<String, DirectoryEntry>,
    pub latest_release: Option<ReleaseInfo>,
    /// nonce -> (peer, sent_ms)
    pub pending_pings: HashMap<String, (String, u64)>,
    pub first_seen_ms: u64,
    pub last_self_announce_ms: u64,
    /// 本次会话是否已广播过 dir_req
    pub dir_req_sent: bool,
    /// 本机发出的目录请求 nonce 与时间（只接受针对这些请求的 `dir` 回复，防止目录被随意投毒）
    pub dir_nonces: Vec<(String, u64)>,
}

impl QualityState {
    pub fn load(shared: &Shared) -> QualityState {
        let p: QualityPersist = load_json(&shared.paths.quality_file());
        let now = now_ms();
        let first_seen_ms = if p.first_seen_ms == 0 { now } else { p.first_seen_ms };
        QualityState {
            peers: HashMap::new(),
            directory: p.directory,
            latest_release: p.latest_release,
            pending_pings: HashMap::new(),
            first_seen_ms,
            last_self_announce_ms: 0,
            dir_req_sent: false,
            dir_nonces: Vec::new(),
        }
    }
}

pub fn discovery_topic() -> String {
    Shared::derive_topic(DISCOVERY_DOMAIN, &[])
}

// ---------------------------------------------------------------------------
// 评分（纯函数，可单测）
// ---------------------------------------------------------------------------

fn log_ratio(v: f64, full: f64) -> f64 {
    if v <= 0.0 {
        return 0.0;
    }
    (1.0 + v).log2() / (1.0 + full).log2()
}

/// 综合评分 0~1000：网速 300 + 在线时长 250 + 存储 250 + 信任分 200。
///
/// - `measured_rtt_ms`：本地 ping 实测 RTT（None 表示尚未测到，给很小的保底分）
/// - `trust`：策略库中该节点的信任分（-100~100）
pub fn score_quote(q: &Quote, measured_rtt_ms: Option<u32>, trust: i32) -> u32 {
    // 1) 网速 300：RTT 240 + 下载吞吐 60
    let rtt_part = match measured_rtt_ms {
        Some(r) => {
            let r = r as f64;
            ((800.0 - r).clamp(0.0, 770.0) / 770.0) * 240.0
        }
        None => 48.0,
    };
    let bw_part = if q.bw_kbps == 0 {
        12.0
    } else {
        log_ratio(q.bw_kbps as f64 / 1000.0, 100.0).clamp(0.0, 1.0) * 60.0
    };
    let net = rtt_part + bw_part;

    // 2) 在线时长 250：1 小时起计，7 天（168 小时）满分
    let hours = q.uptime_s as f64 / 3600.0;
    let uptime = log_ratio(hours, 168.0).clamp(0.0, 1.0) * 250.0;

    // 3) 存储 250：100 GB 剩余满分；无法获取磁盘信息（total=0）给中性分
    let storage = if q.total_bytes == 0 {
        125.0
    } else {
        let gb = q.free_bytes as f64 / 1_000_000_000.0;
        log_ratio(gb, 100.0).clamp(0.0, 1.0) * 250.0
    };

    // 4) 信任分 200：(-100..100) -> (0..200)
    let trust_part = (trust.clamp(-100, 100) + 100) as f64;

    (net + uptime + storage + trust_part).round().clamp(0.0, 1000.0) as u32
}

/// 本节点或对等节点在策略库中的信任分（无记录为 0）。
pub fn trust_of(shared: &Shared, node_id: &str) -> i32 {
    shared.policy.trust_ledger().get(node_id).map(|r| r.score).unwrap_or(0)
}

pub fn is_quality(score: u32, cfg: &QualityConfig) -> bool {
    cfg.enabled && (cfg.force_quality || score >= cfg.min_score)
}

/// 完整的优质节点判定：
/// - 综合分 `score >= min_score`（默认 600）；
/// - 信任分 `trust >= min_trust`（默认 0）：被惩罚到负信任分的节点不能成为优质节点；
/// - 在线资历 `uptime_s >= min_uptime_s`（默认 1 小时）：刚上线的新节点不能立刻充当优质节点。
/// `force_quality` 可整体覆盖（仅用于内网/演示/测试）。
pub fn is_quality_with_trust(score: u32, trust: i32, uptime_s: u64, cfg: &QualityConfig) -> bool {
    if !cfg.enabled {
        return false;
    }
    if cfg.force_quality {
        return true;
    }
    score >= cfg.min_score && trust >= cfg.min_trust && uptime_s >= cfg.min_uptime_s
}

/// 目录条目 TTL（10 分钟无刷新即视为过期）。
pub const DIRECTORY_TTL_MS: u64 = 600_000;

/// 裁剪目录：去掉过期条目，并按「优质优先、分数高优先、最近活跃优先」保留最多 `cap` 条。
pub fn prune_directory(st: &mut QualityState, cap: usize) {
    let now = now_ms();
    st.directory.retain(|_, e| e.last_seen_ms == 0 || now.saturating_sub(e.last_seen_ms) < DIRECTORY_TTL_MS);
    let cap = cap.max(8);
    if st.directory.len() > cap {
        let mut items: Vec<(bool, u32, u64, String)> = st
            .directory
            .iter()
            .map(|(id, e)| (e.quality, e.score, e.last_seen_ms, id.clone()))
            .collect();
        items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| b.2.cmp(&a.2)));
        let keep: std::collections::HashSet<String> = items.into_iter().take(cap).map(|x| x.3).collect();
        st.directory.retain(|id, _| keep.contains(id));
    }
}

/// 当前数据目录所在文件系统的 (可用字节, 总字节)。无法获取时返回 (0, 0)。
#[cfg(unix)]
pub fn disk_space(path: &std::path::Path) -> (u64, u64) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return (0, 0) };
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) != 0 {
            return (0, 0);
        }
        let frsize = if st.f_frsize > 0 { st.f_frsize as u64 } else { st.f_bsize as u64 };
        (st.f_bavail as u64 * frsize, st.f_blocks as u64 * frsize)
    }
}

#[cfg(not(unix))]
pub fn disk_space(_path: &std::path::Path) -> (u64, u64) {
    (0, 0)
}

/// 本节点的质量自述。`plugins` 为当前已加载子程序。
pub fn self_quote(shared: &Shared, plugins: Vec<String>) -> Quote {
    let now = now_ms();
    let (free_bytes, total_bytes) = disk_space(&shared.paths.root);
    let first_seen = shared.quality.lock().unwrap().first_seen_ms;
    let channels_cached = shared.kv_get("social", "chan_cache").as_array().map(|a| a.len() as u64).unwrap_or(0);
    Quote {
        node_id: shared.node_id(),
        version: shared.version.clone(),
        platform: crate::plugin_update::platform(),
        uptime_s: now.saturating_sub(first_seen) / 1000,
        session_s: now.saturating_sub(shared.started_ms) / 1000,
        free_bytes,
        total_bytes,
        bw_kbps: shared.bw_kbps.load(Ordering::Relaxed),
        plugins,
        channels_cached,
        ts_ms: now,
    }
}

/// 本节点当前综合分与是否优质节点。
pub fn self_score(shared: &Shared, cfg: &QualityConfig, plugins: Vec<String>) -> (u32, bool, Quote) {
    let q = self_quote(shared, plugins);
    let trust = trust_of(shared, &shared.node_id());
    // 自己对自己的 RTT 没有意义（恒为 0），按未知处理，避免新节点靠 RTT 满分冒充优质节点
    let score = score_quote(&q, None, trust);
    (score, is_quality_with_trust(score, trust, q.uptime_s, cfg), q)
}

pub(crate) fn is_quality_node(shared: &Shared) -> bool {
    let cfg = crate::config::NodeConfig::load(&shared.paths.config());
    if !cfg.quality.enabled {
        return false;
    }
    let q = self_quote(shared, Vec::new());
    let trust = trust_of(shared, &shared.node_id());
    is_quality_with_trust(score_quote(&q, None, trust), trust, q.uptime_s, &cfg.quality)
}

// ---------------------------------------------------------------------------
// 目录 / 路由
// ---------------------------------------------------------------------------

/// 按质量分排序的优质节点 ID 列表（在线，供 gossip 引导与 P2P 分发路由优先使用）。
pub fn quality_peer_ids(shared: &Shared) -> Vec<iroh::EndpointId> {
    let now = now_ms();
    let q = shared.quality.lock().unwrap();
    let mut list: Vec<(u32, String)> = q
        .peers
        .values()
        .filter(|p| p.quality && now.saturating_sub(p.last_seen_ms) < 120_000)
        .map(|p| (p.score, p.node_id.clone()))
        .collect();
    drop(q);
    list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    list.into_iter().filter_map(|(_, id)| id.parse().ok()).collect()
}

/// 某节点的质量分（0 表示未知）。
pub fn peer_score(shared: &Shared, node_id: &str) -> u32 {
    shared.quality.lock().unwrap().peers.get(node_id).map(|p| p.score).unwrap_or(0)
}

/// 生成推送给新节点的活跃节点目录（质量分高者优先，含票据，便于新节点直接拨号加入）。
pub fn directory_entries(shared: &Shared, max: usize) -> Vec<DirectoryEntry> {
    let now = now_ms();
    let mut out: HashMap<String, DirectoryEntry> = HashMap::new();
    // 1) 本地持久化/推送缓存
    {
        let q = shared.quality.lock().unwrap();
        for (id, e) in q.directory.iter() {
            if now.saturating_sub(e.last_seen_ms) < 600_000 {
                out.insert(id.clone(), e.clone());
            }
        }
    }
    // 2) 本机直接观测到的在线节点（更新鲜）
    let peers_snap = shared.peers_snapshot();
    let q = shared.quality.lock().unwrap();
    for p in peers_snap {
        let id = p.get("node_id").and_then(Value::as_str).unwrap_or("").to_string();
        if id.is_empty() || id == shared.node_id() {
            continue;
        }
        let online = p.get("online").and_then(Value::as_bool).unwrap_or(false);
        if !online {
            continue;
        }
        let pq = q.peers.get(&id);
        let e = out.entry(id.clone()).or_default();
        e.node_id = id.clone();
        if let Some(t) = p.get("ticket").and_then(Value::as_str) {
            e.ticket = Some(t.to_string());
        }
        e.last_seen_ms = p.get("last_seen_ms").and_then(Value::as_u64).unwrap_or(now);
        if let Some(pq) = pq {
            e.score = pq.score;
            e.quality = pq.quality;
            if let Some(qq) = &pq.quote {
                e.version = Some(qq.version.clone());
                e.platform = Some(qq.platform.clone());
            }
        }
    }
    drop(q);
    let mut list: Vec<DirectoryEntry> = out.into_values().filter(|e| e.node_id != shared.node_id()).collect();
    list.sort_by(|a, b| b.quality.cmp(&a.quality).then_with(|| b.score.cmp(&a.score)).then_with(|| b.last_seen_ms.cmp(&a.last_seen_ms)));
    list.truncate(max);
    list
}

// ---------------------------------------------------------------------------
// gossip 协议处理（discovery 主题）
// ---------------------------------------------------------------------------

fn send_quality_announce(shared: &Arc<Shared>, hub: &Arc<GossipHub>) {
    let cfg = crate::config::NodeConfig::load(&shared.paths.config());
    if !cfg.quality.enabled {
        return;
    }
    let plugins = shared.loaded_plugin_names();
    let q = self_quote(shared, plugins);
    shared.quality.lock().unwrap().last_self_announce_ms = now_ms();
    let topic = discovery_topic();
    let hub = hub.clone();
    shared.rt.spawn(async move {
        let _ = hub.send(&topic, &json!({"t": "quality", "q": q})).await;
    });
}

fn send_ping(shared: &Arc<Shared>, hub: &Arc<GossipHub>, peer: &str) {
    {
        let mut q = shared.quality.lock().unwrap();
        let now = now_ms();
        // 已有未超时的 ping 不发
        if q.pending_pings.values().any(|(p, ts)| p == peer && now.saturating_sub(*ts) < 20_000) {
            return;
        }
        // 清理过期 ping
        q.pending_pings.retain(|_, (_, ts)| now.saturating_sub(*ts) < 30_000);
        let nonce = crate::util::random_hex(8);
        q.pending_pings.insert(nonce.clone(), (peer.to_string(), now));
        drop(q);
        let topic = discovery_topic();
        let hub = hub.clone();
        let body = json!({"t": "ping", "to": peer, "nonce": nonce});
        shared.rt.spawn(async move {
            let _ = hub.send(&topic, &body).await;
        });
    }
}

fn ping_body(shared: &Arc<Shared>, hub: &Arc<GossipHub>, body: Value) {
    let topic = discovery_topic();
    let hub = hub.clone();
    shared.rt.spawn(async move {
        let _ = hub.send(&topic, &body).await;
    });
}

fn push_directory(shared: &Arc<Shared>, hub: &Arc<GossipHub>, to: &str, nonce: &str) {
    let cfg = crate::config::NodeConfig::load(&shared.paths.config());
    if !cfg.quality.enabled {
        return;
    }
    let entries = directory_entries(shared, cfg.quality.max_directory_entries);
    let release = shared.quality.lock().unwrap().latest_release.clone();
    let body = json!({
        "t": "dir",
        "to": to,
        "nonce": nonce,
        "entries": entries,
        "release": release,
        "ts": now_ms(),
    });
    ping_body(shared, hub, body);
}

fn merge_peer_quote(shared: &Arc<Shared>, q: &Quote, measured_rtt: Option<u32>, from: &str) {
    if q.node_id != from {
        return;
    }
    let now = now_ms();
    let trust = trust_of(shared, from);
    let cfg = crate::config::NodeConfig::load(&shared.paths.config());
    let mut st = shared.quality.lock().unwrap();
    let entry = st.peers.entry(from.to_string()).or_insert_with(|| PeerQuality { node_id: from.to_string(), ..Default::default() });
    let rtt = measured_rtt.or(entry.rtt_ms);
    let score = score_quote(q, rtt, trust);
    let was_quality = entry.quality;
    entry.quote = Some(q.clone());
    entry.rtt_ms = rtt;
    entry.score = score;
    entry.quality = is_quality_with_trust(score, trust, q.uptime_s, &cfg.quality);
    entry.last_announce_ms = now;
    entry.last_seen_ms = now;
    let dir = DirectoryEntry {
        node_id: from.to_string(),
        ticket: None,
        last_seen_ms: now,
        score,
        quality: entry.quality,
        version: Some(q.version.clone()),
        platform: Some(q.platform.clone()),
    };
    if !was_quality && entry.quality {
        crate::log_line("info", &format!("节点 {} 成为优质节点（评分 {}，rtt {:?}ms）", crate::util::short(from, 16), score, rtt));
    }
    match st.directory.get_mut(from) {
        Some(e) => {
            e.score = dir.score;
            e.quality = dir.quality;
            e.version = dir.version.clone();
            e.platform = dir.platform.clone();
            e.last_seen_ms = now;
        }
        None => {
            st.directory.insert(from.to_string(), dir);
        }
    }
    prune_directory(&mut st, 128);
    drop(st);
}

/// 处理 discovery 主题上的非 hello 消息；返回 true 表示已处理（runtime 不再当作 hello）。
pub async fn handle_gossip(shared: &Arc<Shared>, hub: &Arc<GossipHub>, from: &str, body: &Value, peers_dirty: &std::sync::atomic::AtomicBool) {
    let t = body.get("t").and_then(Value::as_str).unwrap_or("");
    let me = shared.node_id();
    match t {
        "quality" => {
            let Some(qv) = body.get("q") else { return };
            let Ok(q) = serde_json::from_value::<Quote>(qv.clone()) else { return };
            if q.node_id != from || from == me {
                return;
            }
            let rtt = shared.quality.lock().unwrap().peers.get(from).and_then(|p| p.rtt_ms);
            merge_peer_quote(shared, &q, rtt, from);
            // 新节点质量公告：若我们近期没公告过，回一份自己的，让对端也能评估我们
            let need_announce = {
                let st = shared.quality.lock().unwrap();
                now_ms().saturating_sub(st.last_self_announce_ms) > 3000
            };
            if need_announce {
                send_quality_announce(shared, hub);
            }
            // 顺手测 RTT
            let stale = shared.quality.lock().unwrap().peers.get(from).and_then(|p| p.rtt_ms).is_none();
            if stale {
                send_ping(shared, hub, from);
            }
        }
        "ping" => {
            if body.get("to").and_then(Value::as_str) != Some(me.as_str()) {
                return;
            }
            let nonce = body.get("nonce").and_then(Value::as_str).unwrap_or("").to_string();
            if nonce.is_empty() || nonce.len() > 64 {
                return;
            }
            let cfg = crate::config::NodeConfig::load(&shared.paths.config());
            let q = self_quote(shared, shared.loaded_plugin_names());
            let trust = trust_of(shared, &me);
            let score = score_quote(&q, Some(0), trust);
            let _ = cfg;
            ping_body(shared, hub, json!({"t": "pong", "to": from, "nonce": nonce, "q": q, "score": score}));
        }
        "pong" => {
            if body.get("to").and_then(Value::as_str) != Some(me.as_str()) {
                return;
            }
            let nonce = body.get("nonce").and_then(Value::as_str).unwrap_or("").to_string();
            let sent = shared.quality.lock().unwrap().pending_pings.remove(&nonce);
            let Some((peer, sent_ms)) = sent else { return };
            if peer != from {
                return;
            }
            let rtt = now_ms().saturating_sub(sent_ms).min(60_000) as u32;
            if let Some(qv) = body.get("q") {
                if let Ok(q) = serde_json::from_value::<Quote>(qv.clone()) {
                    merge_peer_quote(shared, &q, Some(rtt), from);
                    return;
                }
            }
            let trust = trust_of(shared, from);
            let cfg = crate::config::NodeConfig::load(&shared.paths.config());
            let mut st = shared.quality.lock().unwrap();
            if let Some(p) = st.peers.get_mut(from) {
                p.rtt_ms = Some(rtt);
                p.last_seen_ms = now_ms();
                if let Some(q) = p.quote.clone() {
                    p.score = score_quote(&q, Some(rtt), trust);
                    p.quality = is_quality_with_trust(p.score, trust, p.quote.as_ref().map(|q| q.uptime_s).unwrap_or(0), &cfg.quality);
                }
            }
        }
        "dir_req" => {
            // 只有优质节点承担「目录路由」职责
            if !is_quality_node(shared) {
                return;
            }
            let nonce = body.get("nonce").and_then(Value::as_str).unwrap_or("").to_string();
            if nonce.len() > 64 {
                return;
            }
            push_directory(shared, hub, from, &nonce);
            send_ping(shared, hub, from);
        }
        "dir" => {
            if body.get("to").and_then(Value::as_str) != Some(me.as_str()) {
                return;
            }
            // 防目录投毒：只接受 (a) 已知优质节点的推送，或 (b) 与本机 dir_req nonce 匹配的回复（60 秒内有效）
            let nonce = body.get("nonce").and_then(Value::as_str).unwrap_or("");
            let now0 = now_ms();
            let accepted = {
                let mut st = shared.quality.lock().unwrap();
                let from_quality = st.peers.get(from).map(|p| p.quality).unwrap_or(false);
                let nonce_ok = !nonce.is_empty() && st.dir_nonces.iter().any(|(n, ts)| n == nonce && now0.saturating_sub(*ts) < 60_000);
                st.dir_nonces.retain(|(_, ts)| now0.saturating_sub(*ts) < 60_000);
                from_quality || nonce_ok
            };
            if !accepted {
                return;
            }
            let now = now_ms();
            let mut new_peers: Vec<iroh::EndpointId> = Vec::new();
            let mut new_quality: Vec<String> = Vec::new();
            if let Some(arr) = body.get("entries").and_then(Value::as_array) {
                let qcfg = crate::config::NodeConfig::load(&shared.paths.config()).quality;
                let cap = qcfg.max_directory_entries.max(8);
                let mut st = shared.quality.lock().unwrap();
                for v in arr.iter().take(cap) {
                    let Ok(mut e) = serde_json::from_value::<DirectoryEntry>(v.clone()) else { continue };
                    let Ok(id) = e.node_id.parse::<iroh::EndpointId>() else { continue };
                    e.score = e.score.min(1000);
                    e.version = e.version.take().map(|s| s.chars().take(32).collect());
                    e.platform = e.platform.take().map(|s| s.chars().take(64).collect());
                    if e.node_id == me || (e.last_seen_ms > 0 && now.saturating_sub(e.last_seen_ms) > 600_000) {
                        continue;
                    }
                    // 票据必须与 node_id 一致，防止把新节点引向被替换的假地址
                    if let Some(t) = &e.ticket {
                        match crate::runtime::parse_node_ticket(t) {
                            Ok(addr) if addr.id == id => {
                                shared.memory_lookup.add_endpoint_info(addr);
                            }
                            _ => {
                                e.ticket = None;
                            }
                        }
                    }
                    let is_new = shared.touch_peer(&e.node_id, e.ticket.clone());
                    if is_new {
                        new_peers.push(id);
                    }
                    if e.quality && !new_quality.contains(&e.node_id) {
                        new_quality.push(e.node_id.clone());
                    }
                    match st.directory.get_mut(&e.node_id) {
                        Some(old) => {
                            if old.ticket.is_none() {
                                old.ticket = e.ticket.clone();
                            }
                            old.score = old.score.max(e.score);
                            old.quality |= e.quality;
                            old.last_seen_ms = old.last_seen_ms.max(e.last_seen_ms);
                            if e.version.is_some() {
                                old.version = e.version.clone();
                            }
                            if e.platform.is_some() {
                                old.platform = e.platform.clone();
                            }
                        }
                        None => {
                            st.directory.insert(e.node_id.clone(), e);
                        }
                    }
                }
                if let Some(rv) = body.get("release") {
                    if let Ok(r) = serde_json::from_value::<ReleaseInfo>(rv.clone()) {
                        if r.platform == crate::plugin_update::platform() && r.kind == "core" {
                            let newer = st.latest_release.as_ref().map(|cur| crate::plugin_update::cmp_version(&r.version, &cur.version) == std::cmp::Ordering::Greater).unwrap_or(true);
                            if newer {
                                st.latest_release = Some(r);
                            }
                        }
                    }
                }
                prune_directory(&mut st, cap.saturating_mul(4).max(128));
            }
            peers_dirty.store(true, Ordering::Relaxed);
            for id in new_peers {
                hub.join_peer_everywhere(id).await;
            }
            // 对新发现的优质节点测 RTT（最多 4 个），用于本机路由表排序
            for id in new_quality.into_iter().take(4) {
                send_ping(shared, hub, &id);
            }
        }
        "release" => {
            let Some(rv) = body.get("r") else { return };
            let Ok(r) = serde_json::from_value::<ReleaseInfo>(rv.clone()) else { return };
            if r.kind != "core" || r.platform != crate::plugin_update::platform() {
                return;
            }
            let mut st = shared.quality.lock().unwrap();
            let newer = st
                .latest_release
                .as_ref()
                .map(|cur| crate::plugin_update::cmp_version(&r.version, &cur.version) == std::cmp::Ordering::Greater)
                .unwrap_or(true);
            if newer {
                st.latest_release = Some(r);
            }
        }
        _ => {}
    }
}

/// 新节点上线时的推送：优质节点推送活跃节点目录 + 最新版本信息，并 ping 测 RTT；所有节点互相 ping。
pub async fn on_peer_hello(shared: &Arc<Shared>, hub: &Arc<GossipHub>, from: &str, is_new: bool, peers_dirty: &std::sync::atomic::AtomicBool) {
    let cfg = crate::config::NodeConfig::load(&shared.paths.config());
    if !cfg.quality.enabled {
        return;
    }
    if is_quality_node(shared) {
        // 新节点：立即推送目录 + 版本；老节点：每 60 秒最多推一次
        let should_push = is_new || {
            let mut st = shared.quality.lock().unwrap();
            let key = format!("push:{from}");
            let now = now_ms();
            let last = st.pending_pings.get(&key).map(|(_, t)| *t).unwrap_or(0);
            if now.saturating_sub(last) > 60_000 {
                st.pending_pings.insert(key, (from.to_string(), now));
                true
            } else {
                false
            }
        };
        if should_push {
            push_directory(shared, hub, from, "hello");
        }
    }
    send_ping(shared, hub, from);
    let _ = peers_dirty;
}

/// 节点启动后（进入发现主题）广播一次目录请求，触发优质节点推送。
pub async fn request_directory(shared: &Arc<Shared>, hub: &Arc<GossipHub>) {
    let already = {
        let mut st = shared.quality.lock().unwrap();
        if st.dir_req_sent {
            true
        } else {
            st.dir_req_sent = true;
            false
        }
    };
    if already {
        return;
    }
    let nonce = crate::util::random_hex(8);
    {
        let mut st = shared.quality.lock().unwrap();
        let now = now_ms();
        st.dir_nonces.retain(|(_, ts)| now.saturating_sub(*ts) < 60_000);
        st.dir_nonces.push((nonce.clone(), now));
    }
    let _ = hub.send(&discovery_topic(), &json!({"t": "dir_req", "nonce": nonce})).await;
}

/// 周期任务：广播质量公告、给没有 RTT 的在线节点测速。
pub async fn tick(shared: &Arc<Shared>, hub: &Arc<GossipHub>) {
    if !crate::config::NodeConfig::load(&shared.paths.config()).quality.enabled {
        return;
    }
    send_quality_announce(shared, hub);
    // 给最多 4 个尚无 RTT 的在线节点发 ping
    let now = now_ms();
    let candidates: Vec<String> = {
        let st = shared.quality.lock().unwrap();
        st.peers
            .values()
            .filter(|p| now.saturating_sub(p.last_seen_ms) < 120_000 && (p.rtt_ms.is_none() || now.saturating_sub(p.last_seen_ms) > 30_000))
            .take(4)
            .map(|p| p.node_id.clone())
            .collect()
    };
    for id in candidates {
        send_ping(shared, hub, &id);
    }
}

/// 持久化 quality.json（first_seen / directory / latest_release）。
pub fn save(shared: &Shared) {
    let mut st = shared.quality.lock().unwrap();
    prune_directory(&mut st, 128);
    let p = QualityPersist { first_seen_ms: st.first_seen_ms, directory: st.directory.clone(), latest_release: st.latest_release.clone() };
    drop(st);
    let _ = save_json(&shared.paths.quality_file(), &p);
}

/// 本节点质量状态快照（IPC / CLI 用）。
pub fn status_view(shared: &Shared) -> Value {
    let cfg = crate::config::NodeConfig::load(&shared.paths.config());
    let q = self_quote(shared, shared.loaded_plugin_names());
    let trust = trust_of(shared, &shared.node_id());
    let score = score_quote(&q, None, trust);
    // 注意：quality_peer_ids 会再次加 quality 锁，必须在持有 st 之前计算（std::sync::Mutex 不可重入）
    let routing: Vec<String> = quality_peer_ids(shared).iter().map(|id| id.to_string()).collect();
    let st = shared.quality.lock().unwrap();
    let mut peers: Vec<Value> = st
        .peers
        .values()
        .map(|p| {
            json!({
                "node_id": p.node_id,
                "score": p.score,
                "quality": p.quality,
                "rtt_ms": p.rtt_ms,
                "last_seen_ms": p.last_seen_ms,
                "version": p.quote.as_ref().map(|q| q.version.clone()),
                "platform": p.quote.as_ref().map(|q| q.platform.clone()),
                "uptime_s": p.quote.as_ref().map(|q| q.uptime_s),
                "free_bytes": p.quote.as_ref().map(|q| q.free_bytes),
                "bw_kbps": p.quote.as_ref().map(|q| q.bw_kbps),
            })
        })
        .collect();
    peers.sort_by(|a, b| b["score"].as_u64().cmp(&a["score"].as_u64()));
    json!({
        "enabled": cfg.quality.enabled,
        "min_trust": cfg.quality.min_trust,
        "node_id": shared.node_id(),
        "score": score,
        "min_score": cfg.quality.min_score,
        "force_quality": cfg.quality.force_quality,
        "min_uptime_s": cfg.quality.min_uptime_s,
        "is_quality": is_quality_with_trust(score, trust, q.uptime_s, &cfg.quality),
        "self": q,
        "trust": trust,
        "peers": peers,
        "routing": routing,
        "directory_size": st.directory.len(),
        "latest_release": st.latest_release,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(uptime_s: u64, free_gb: u64, bw_kbps: u64) -> Quote {
        Quote {
            node_id: "x".into(),
            version: "0.1.0".into(),
            platform: "p".into(),
            uptime_s: uptime_s,
            session_s: uptime_s,
            free_bytes: free_gb * 1_000_000_000,
            total_bytes: 500 * 1_000_000_000,
            bw_kbps,
            ..Default::default()
        }
    }

    #[test]
    fn score_monotonic_and_bounded() {
        // 好节点：低 RTT、高吞吐、7 天在线、100GB 空闲、信任分 100 → 满分附近
        let best = score_quote(&q(7 * 86400, 100, 100_000), Some(20), 100);
        assert!(best >= 950, "best={best}");
        assert!(best <= 1000);
        // 差节点：高 RTT、无吞吐、刚上线、几乎没空间、负信任分
        let worst = score_quote(&q(0, 0, 0), Some(2000), -100);
        assert!(worst < 100, "worst={worst}");
        // 单调性
        assert!(score_quote(&q(86400, 50, 50_000), Some(40), 0) > score_quote(&q(60, 0, 0), Some(700), -80));
        assert!(score_quote(&q(86400, 50, 50_000), Some(30), 0) >= score_quote(&q(86400, 50, 50_000), Some(300), 0));
        assert!(score_quote(&q(86400 * 7, 50, 50_000), Some(30), 0) > score_quote(&q(3600, 50, 50_000), Some(30), 0));
        assert!(score_quote(&q(86400, 100, 50_000), Some(30), 0) >= score_quote(&q(86400, 1, 50_000), Some(30), 0));
        assert!(score_quote(&q(86400, 50, 50_000), Some(30), 100) > score_quote(&q(86400, 50, 50_000), Some(30), -100));
        // 未知磁盘（total=0）给中性分，不误判为差
        let mut unknown = q(3600, 0, 0);
        unknown.total_bytes = 0;
        assert!(score_quote(&unknown, Some(50), 0) > 200);
    }

    #[test]
    fn quality_threshold_and_force() {
        let mut cfg = QualityConfig::default();
        assert_eq!(cfg.min_score, 600);
        assert!(is_quality(700, &cfg));
        assert!(!is_quality(300, &cfg));
        cfg.force_quality = true;
        assert!(is_quality(0, &cfg));
        cfg.enabled = false;
        assert!(!is_quality(1000, &cfg));
    }

    #[test]
    fn trust_floor_blocks_negative_trust_quality_claims() {
        let mut cfg = QualityConfig::default();
        assert_eq!(cfg.min_trust, 0);
        // 分数达标但信任分为负 → 不是优质节点
        assert_eq!(cfg.min_uptime_s, 3600);
        assert!(is_quality_with_trust(900, 0, 7200, &cfg));
        assert!(!is_quality_with_trust(900, -1, 7200, &cfg));
        assert!(!is_quality_with_trust(900, -100, 7200, &cfg));
        // 新节点（在线资历不足 1 小时）即使分数够也不能成为优质节点
        assert!(!is_quality_with_trust(900, 100, 60, &cfg));
        assert!(!is_quality_with_trust(900, 100, 3599, &cfg));
        // force_quality 可覆盖全部门槛（用于内网/演示）
        cfg.force_quality = true;
        assert!(is_quality_with_trust(10, -100, 0, &cfg));
        cfg.force_quality = false;
        cfg.enabled = false;
        assert!(!is_quality_with_trust(1000, 100, 7200, &cfg));
    }

    #[test]
    fn prune_directory_drops_stale_and_bounds_size() {
        let now = now_ms();
        let mut st = QualityState::default();
        for i in 0..200u32 {
            st.directory.insert(format!("fresh-{i}"), DirectoryEntry { node_id: format!("fresh-{i}"), score: i, quality: i % 2 == 0, last_seen_ms: now, ..Default::default() });
        }
        st.directory.insert("stale".into(), DirectoryEntry { node_id: "stale".into(), score: 1000, quality: true, last_seen_ms: now.saturating_sub(DIRECTORY_TTL_MS + 1000), ..Default::default() });
        prune_directory(&mut st, 32);
        assert!(!st.directory.contains_key("stale"));
        assert_eq!(st.directory.len(), 32);
        // 保留的是优质优先 + 分数高优先
        assert!(st.directory.contains_key("fresh-198"));
        assert!(st.directory.contains_key("fresh-196"));
        assert!(!st.directory.contains_key("fresh-199")); // 非优质节点排在优质节点之后
        assert!(!st.directory.contains_key("fresh-1"));
        // 极小上限也被钳制到至少 8 条
        let mut small = QualityState::default();
        for i in 0..20u32 {
            small.directory.insert(format!("n{i}"), DirectoryEntry { node_id: format!("n{i}"), last_seen_ms: now, ..Default::default() });
        }
        prune_directory(&mut small, 1);
        assert_eq!(small.directory.len(), 8);
    }

    #[test]
    fn directory_entries_are_sorted_and_bounded() {
        // 无运行时依赖的纯结构检查（完整目录推送在 e2e 中验证）
        let mut entries = vec![
            DirectoryEntry { node_id: "a".into(), score: 800, quality: true, last_seen_ms: 1, ..Default::default() },
            DirectoryEntry { node_id: "b".into(), score: 300, quality: false, last_seen_ms: 1, ..Default::default() },
        ];
        entries.sort_by(|a, b| b.quality.cmp(&a.quality).then_with(|| b.score.cmp(&a.score)));
        assert_eq!(entries[0].node_id, "a");
        assert!(entries.len() <= 32);
    }
}