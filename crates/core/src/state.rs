//! 运行时共享状态与宿主能力调用（子程序通过 `HostApi::call` 同步调用这里）。

use crate::config::{save_json, Paths};
use crate::identity::{hex_decode, hex_encode, verify_hex, Identity};
use crate::policy::{Action, Limits, PolicyEngine};
use crate::util::{now_ms, random_hex};
use iroh::address_lookup::memory::MemoryLookup;
use iroh::{Endpoint, EndpointId, SecretKey};
use iroh_blobs::api::downloader::Downloader;
use iroh_blobs::store::fs::FsStore;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// 已知对等节点。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PeerInfo {
    /// `EndpointAddr` 的 JSON（node id + relay/直连地址），用作"节点票据"。
    pub ticket: Option<String>,
    pub last_seen_ms: u64,
    #[serde(skip)]
    pub online: bool,
}

#[derive(Debug, Clone)]
pub struct BridgeEntry {
    pub addr: String,
    pub abort: tokio::task::AbortHandle,
}

/// 共享状态：所有组件通过 `Arc<Shared>` 访问。
pub struct Shared {
    pub paths: Paths,
    pub identity: Identity,
    pub policy: Arc<PolicyEngine>,
    pub endpoint: Endpoint,
    pub memory_lookup: MemoryLookup,
    pub store: FsStore,
    pub downloader: Downloader,
    pub peers: Mutex<HashMap<String, PeerInfo>>,
    pub kv: Mutex<HashMap<String, Value>>,
    pub bridges: Mutex<HashMap<String, BridgeEntry>>,
    pub handles: Mutex<HashMap<u64, crate::effects::StreamHandle>>,
    pub next_handle: AtomicU64,
    pub rt: tokio::runtime::Handle,
    pub app_alpn: Vec<u8>,
    /// 供 IPC 订阅者接收的推送广播（topic, payload）。
    pub events_tx: tokio::sync::broadcast::Sender<(String, Value)>,
    pub started_ms: u64,
    pub use_relay: bool,
    /// 主程序版本（`CARGO_PKG_VERSION`），用于质量公告与版本推送。
    pub version: String,
    /// 最近实测下载吞吐（kbps EWMA），0 表示未知。
    pub bw_kbps: AtomicU64,
    /// 优质节点评分、节点目录、最新版本缓存。
    pub quality: Mutex<crate::quality::QualityState>,
    /// 当前已加载的子程序名（供质量公告展示）。
    pub loaded_plugins: Mutex<Vec<String>>,
    /// 局域网发现统计：最近收到信标的节点 -> 时间、发送/接收计数、最近错误。
    pub lan_peers: Mutex<HashMap<String, u64>>,
    pub lan_sent: AtomicU64,
    pub lan_recv: AtomicU64,
    pub lan_error: Mutex<Option<String>>,
    /// 可扩展传输选路统计（quic_direct / quic_relay / 预留 tcp/kcp/icmp）。
    pub transport: crate::transport::TransportState,
    /// 应用流转发流量统计：本地上行（TCP → P2P）与下行（P2P → TCP）字节数。
    pub bridge_bytes_up: AtomicU64,
    pub bridge_bytes_down: AtomicU64,
    /// 累计建立的 P2P 应用流连接数。
    pub bridge_conns: AtomicU64,
    /// 本节点 TCP carrier 对外通告地址（`ip:port`），启动监听后写入。
    pub carrier_addr: Mutex<Option<String>>,
    /// 通过 discovery hello 交换得到的对端 carrier 地址：节点 ID -> `ip:port`。
    pub carrier_addrs: Mutex<HashMap<String, String>>,
    /// 本节点 UDP carrier / NAT 打洞对外通告地址（`ip:port`）。
    pub udp_addr: Mutex<Option<String>>,
    /// 通过 discovery hello 交换得到的对端 UDP 地址：节点 ID -> `ip:port`。
    pub peer_udp_addrs: Mutex<HashMap<String, String>>,
    /// 本节点 WSS carrier 对外 URL 与自签证书 SHA-256 指纹（hex）。
    pub wss_url: Mutex<Option<String>>,
    pub wss_fp: Mutex<Option<String>>,
    /// 对端 WSS URL 与证书指纹：节点 ID -> (url, fp)。
    pub peer_wss: Mutex<HashMap<String, (String, String)>>,
    /// UDP carrier 共享监听套接字（NAT 打洞与 KCP 会话复用）。
    pub carrier_udp: Mutex<Option<std::sync::Arc<tokio::net::UdpSocket>>>,
    /// 优质节点角色：缓存转发给其他节点的加密信箱信封（密文，无法读取内容）。
    pub mailbox_relay: Mutex<crate::mailbox::MailboxStore>,
    /// 本节点收件箱（密文，只有本节点私钥可解密）。
    pub mailbox_inbox: Mutex<crate::mailbox::MailboxStore>,
    /// 待推送/已推送待 ACK 的本节点发件箱信封（持久化到 mailbox_outgoing.json）。
    pub mailbox_outgoing: Mutex<Vec<crate::mailbox::MailboxEnvelope>>,
    /// 已读待通知优质节点清理的信封（`mbox_del` 消息）。
    pub mailbox_del: Mutex<Vec<Value>>,
    /// Gossip 中心句柄（运行时装配完成后写入；供核心消息库 / 设备同步主动收发）。
    pub hub: std::sync::OnceLock<Arc<crate::gossip_hub::GossipHub>>,
    /// 持久化消息库（JSONL + 内存索引）。
    pub msgstore: crate::msgstore::MsgStore,
    /// 多端同步状态（设备列表、同步组密钥、待发队列、nonce 去重窗口）。
    pub devsync: Mutex<crate::devsync::DevSyncState>,
    /// Gossip 事件发送端（供核心匿名投递把解开的匿名消息注入事件循环）。
    pub hub_evt: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<crate::gossip_hub::HubEvent>>,
    /// 匿名收件箱（解开后的匿名消息，最多保留 200 条；不落盘）。
    pub anon_inbox: Mutex<Vec<Value>>,
    /// 匿名中继统计：本节点替他人转发过的电路消息数 / 本节点收到的匿名消息数。
    pub anon_forwarded: AtomicU64,
    pub anon_received: AtomicU64,
    /// 匿名中继熔断表：节点 ID -> 冷却截止时间 ms（失败过的中继在冷却期内不被选路，避免反复选到旧版本/离线节点）
    pub anon_failed_relays: Mutex<HashMap<String, u64>>,
    /// 当前正在处理的并发匿名中继电路数（上限 MAX_CONCURRENT_RELAYS）。
    pub anon_relay_active: AtomicU64,
    /// 匿名投递幂等缓存：E2E 信封 BLAKE3 -> (上次回复 JSON, 时间 ms)；防重放 + 重试不重复投递。
    pub anon_deliver_cache: Mutex<HashMap<String, (Value, u64)>>,
    /// 重放/重试命中幂等缓存次数。
    pub anon_replay_hits: AtomicU64,
    /// 中继在传输层看到的调用方节点 ID 列表（最多 64 个，v21 起应为每电路临时 ID）。
    pub anon_relay_peers: Mutex<Vec<String>>,
    /// 本地中继信誉：节点 ID -> (本机成功转发次数, 失败次数)，用于抗女巫加权选路。
    pub relay_reputation: Mutex<HashMap<String, (u32, u32)>>,
}

impl Shared {
    pub fn node_id(&self) -> String {
        self.identity.node_id()
    }

    pub fn app_alpn(&self) -> &[u8] {
        &self.app_alpn
    }

    /// 域分离的 BLAKE3 topic 派生（hex 64）。
    pub fn derive_topic(domain: &str, parts: &[&str]) -> String {
        let mut h = blake3::Hasher::new();
        h.update(b"stardust/topic/v1\0");
        h.update(domain.as_bytes());
        for p in parts {
            h.update(b"\0");
            h.update(p.as_bytes());
        }
        h.finalize().to_hex().to_string()
    }

    pub fn topic_bytes(hex: &str) -> Option<[u8; 32]> {
        let v = hex_decode(hex)?;
        if v.len() != 32 {
            return None;
        }
        let mut a = [0u8; 32];
        a.copy_from_slice(&v);
        Some(a)
    }

    /// 设置本节点 carrier 通告地址。
    pub fn set_carrier_addr(&self, addr: Option<String>) {
        *self.carrier_addr.lock().unwrap() = addr;
    }
    pub fn carrier_addr(&self) -> Option<String> {
        self.carrier_addr.lock().unwrap().clone()
    }
    pub fn set_peer_carrier_addr(&self, node_id: &str, addr: &str) {
        self.carrier_addrs.lock().unwrap().insert(node_id.to_string(), addr.to_string());
    }
    pub fn peer_carrier_addr(&self, node_id: &str) -> Option<String> {
        self.carrier_addrs.lock().unwrap().get(node_id).cloned()
    }
    pub fn set_udp_addr(&self, addr: Option<String>) { *self.udp_addr.lock().unwrap() = addr; }
    pub fn udp_addr(&self) -> Option<String> { self.udp_addr.lock().unwrap().clone() }
    pub fn set_peer_udp_addr(&self, node_id: &str, addr: &str) { self.peer_udp_addrs.lock().unwrap().insert(node_id.to_string(), addr.to_string()); }
    pub fn peer_udp_addr(&self, node_id: &str) -> Option<String> { self.peer_udp_addrs.lock().unwrap().get(node_id).cloned() }
    pub fn set_wss(&self, url: Option<String>, fp: Option<String>) { *self.wss_url.lock().unwrap() = url; *self.wss_fp.lock().unwrap() = fp; }
    pub fn wss(&self) -> (Option<String>, Option<String>) { (self.wss_url.lock().unwrap().clone(), self.wss_fp.lock().unwrap().clone()) }
    pub fn set_peer_wss(&self, node_id: &str, url: &str, fp: &str) { self.peer_wss.lock().unwrap().insert(node_id.to_string(), (url.to_string(), fp.to_string())); }
    pub fn peer_wss(&self, node_id: &str) -> Option<(String, String)> { self.peer_wss.lock().unwrap().get(node_id).cloned() }

    pub fn peers_snapshot(&self) -> Vec<Value> {
        let now = now_ms();
        let map = self.peers.lock().unwrap();
        map.iter()
            .map(|(id, p)| {
                json!({
                    "node_id": id,
                    "online": now.saturating_sub(p.last_seen_ms) < 20_000,
                    "last_seen_ms": p.last_seen_ms,
                    "ticket": p.ticket,
                })
            })
            .collect()
    }

    pub fn peers_file(&self) -> std::path::PathBuf {
        self.paths.root.join("peers.json")
    }

    pub fn save_peers(&self) {
        let map = self.peers.lock().unwrap().clone();
        let _ = save_json(&self.peers_file(), &map);
    }

    /// 记录/刷新一个对等节点，返回是否为新节点。
    pub fn touch_peer(&self, node_id: &str, ticket: Option<String>) -> bool {
        let mut map = self.peers.lock().unwrap();
        let now = now_ms();
        match map.get_mut(node_id) {
            Some(p) => {
                p.last_seen_ms = now;
                if ticket.is_some() {
                    p.ticket = ticket;
                }
                false
            }
            None => {
                map.insert(node_id.to_string(), PeerInfo { ticket, last_seen_ms: now, online: true });
                true
            }
        }
    }

    /// 解析节点的 `EndpointAddr`（优先用已保存的票据，否则仅用 node id + 默认地址发现）。
    pub fn peer_addr(&self, node_id: &str) -> Option<iroh::EndpointAddr> {
        let map = self.peers.lock().unwrap();
        if let Some(t) = map.get(node_id).and_then(|p| p.ticket.as_ref()) {
            if let Ok(tk) = t.parse::<iroh_tickets::endpoint::EndpointTicket>() {
                return Some(tk.endpoint_addr().clone());
            }
            // 兼容旧版保存的 EndpointAddr JSON
            if let Ok(a) = serde_json::from_str::<iroh::EndpointAddr>(t) {
                return Some(a);
            }
            if let Ok(id) = t.trim().parse::<EndpointId>() {
                return Some(iroh::EndpointAddr::from(id));
            }
        }
        drop(map);
        node_id.parse::<EndpointId>().ok().map(iroh::EndpointAddr::from)
    }

    /// 在线（近 120 秒内见过）的对等节点 ID，用作 gossip bootstrap 与 blob 提供方。
    /// 路由顺序：优质节点（按质量分从高到低）优先，其余按最近活跃时间排序。
    pub fn known_peer_ids(&self) -> Vec<EndpointId> {
        let now = now_ms();
        let scores: HashMap<String, (bool, u32)> = {
            let q = self.quality.lock().unwrap();
            q.peers.iter().map(|(id, p)| (id.clone(), (p.quality, p.score))).collect()
        };
        let map = self.peers.lock().unwrap();
        let mut list: Vec<(String, bool, u32, u64)> = map
            .iter()
            .filter(|(_, p)| now.saturating_sub(p.last_seen_ms) < 120_000)
            .map(|(id, p)| {
                let (q, sc) = scores.get(id).copied().unwrap_or((false, 0));
                (id.clone(), q, sc, p.last_seen_ms)
            })
            .collect();
        drop(map);
        list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)).then_with(|| b.3.cmp(&a.3)));
        list.into_iter().filter_map(|(id, _, _, _)| id.parse::<EndpointId>().ok()).collect()
    }

    /// 记录一次实测下载吞吐（kbps），EWMA 平滑后用于质量自述。
    pub fn record_bw_kbps(&self, kbps: u64) {
        if kbps == 0 {
            return;
        }
        let prev = self.bw_kbps.load(Ordering::Relaxed);
        let next = if prev == 0 { kbps } else { (prev * 3 + kbps) / 4 };
        self.bw_kbps.store(next, Ordering::Relaxed);
    }

    pub fn loaded_plugin_names(&self) -> Vec<String> {
        self.loaded_plugins.lock().unwrap().clone()
    }

    pub fn kv_get(&self, plugin: &str, key: &str) -> Value {
        let mut kv = self.kv.lock().unwrap();
        let entry = kv.entry(plugin.to_string()).or_insert_with(|| load_plugin_kv(&self.paths, plugin));
        entry.get(key).cloned().unwrap_or(Value::Null)
    }

    pub fn kv_set(&self, plugin: &str, key: &str, value: &Value) {
        let mut kv = self.kv.lock().unwrap();
        let entry = kv.entry(plugin.to_string()).or_insert_with(|| load_plugin_kv(&self.paths, plugin));
        entry[key] = value.clone();
        let path = self.paths.kv_dir().join(format!("{plugin}.json"));
        let _ = save_json(&path, &*entry);
    }
}

fn load_plugin_kv(paths: &Paths, plugin: &str) -> Value {
    let path = paths.kv_dir().join(format!("{plugin}.json"));
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}))
}

// ---------------------------------------------------------------------------
// 签名信封（gossip 消息的发送者认证）
// ---------------------------------------------------------------------------

pub const ENVELOPE_PREFIX: &str = "stardust/envelope/v1";

fn envelope_signing_input(from: &str, ts: u64, nonce: &str, body: &Value) -> Vec<u8> {
    let body_str = serde_json::to_string(body).unwrap_or_default();
    format!("{ENVELOPE_PREFIX}\n{from}\n{ts}\n{nonce}\n{body_str}").into_bytes()
}

/// 生成带签名的 gossip 信封 JSON 字节。
pub fn seal_envelope(secret: &SecretKey, body: &Value) -> Vec<u8> {
    let from = secret.public().to_string();
    let ts = now_ms();
    let nonce = random_hex(8);
    let input = envelope_signing_input(&from, ts, &nonce, body);
    let sig = hex_encode(&secret.sign(&input).to_bytes());
    let env = json!({"v": 1, "from": from, "ts": ts, "nonce": nonce, "body": body, "sig": sig});
    serde_json::to_vec(&env).unwrap_or_default()
}

/// 验证 gossip 信封，返回 (发送者 node_id, body)。
pub fn open_envelope(bytes: &[u8]) -> Result<(String, Value), String> {
    let env: Value = serde_json::from_slice(bytes).map_err(|e| format!("信封不是合法 JSON: {e}"))?;
    let from = env.get("from").and_then(Value::as_str).ok_or("信封缺少 from")?;
    let ts = env.get("ts").and_then(Value::as_u64).ok_or("信封缺少 ts")?;
    let nonce = env.get("nonce").and_then(Value::as_str).ok_or("信封缺少 nonce")?;
    let sig = env.get("sig").and_then(Value::as_str).ok_or("信封缺少 sig")?;
    let body = env.get("body").ok_or("信封缺少 body")?;
    let now = now_ms();
    let skew = now.abs_diff(ts);
    if skew > 600_000 {
        return Err(format!("信封时间戳偏差过大（{} 秒）", skew / 1000));
    }
    let pk: iroh::PublicKey = from.parse().map_err(|_| "信封 from 不是合法节点 ID")?;
    let input = envelope_signing_input(from, ts, nonce, body);
    if !verify_hex(&pk, &input, sig) {
        return Err("信封签名校验失败".into());
    }
    Ok((from.to_string(), body.clone()))
}

// ---------------------------------------------------------------------------
// 宿主能力调用：子程序 -> 主程序（同步）
// ---------------------------------------------------------------------------

/// 子程序宿主的运行环境：完整运行时（守护进程）或本地离线模式（如 dedup 不需要网络）。
pub enum HostEnv {
    Runtime(Arc<Shared>),
    Local(Arc<LocalEnv>),
}

/// 离线模式环境：只有本地能力（KV / 哈希 / 策略 / topic 派生）。
pub struct LocalEnv {
    pub paths: Paths,
    pub policy: Arc<PolicyEngine>,
    pub node_id: String,
    pub plugin: String,
}

/// 插件线程可安全持有的宿主上下文指针目标。
pub struct HostCtx {
    pub plugin: String,
    pub env: HostEnv,
}

impl HostCtx {
    pub fn runtime(shared: Arc<Shared>, plugin: impl Into<String>) -> Self {
        HostCtx { plugin: plugin.into(), env: HostEnv::Runtime(shared) }
    }
    pub fn local(local: Arc<LocalEnv>, plugin: impl Into<String>) -> Self {
        HostCtx { plugin: plugin.into(), env: HostEnv::Local(local) }
    }
    fn shared(&self) -> Option<&Arc<Shared>> {
        match &self.env {
            HostEnv::Runtime(s) => Some(s),
            HostEnv::Local(_) => None,
        }
    }
    fn local_env(&self) -> Option<&Arc<LocalEnv>> {
        match &self.env {
            HostEnv::Local(l) => Some(l),
            HostEnv::Runtime(_) => None,
        }
    }
    fn paths(&self) -> &Paths {
        match &self.env {
            HostEnv::Runtime(s) => &s.paths,
            HostEnv::Local(l) => &l.paths,
        }
    }
    fn policy(&self) -> &PolicyEngine {
        match &self.env {
            HostEnv::Runtime(s) => &s.policy,
            HostEnv::Local(l) => &l.policy,
        }
    }
}

pub extern "C" fn host_free_ffi(ptr: *mut std::ffi::c_char) {
    if !ptr.is_null() {
        unsafe {
            drop(std::ffi::CString::from_raw(ptr));
        }
    }
}

pub extern "C" fn host_call_ffi(ctx: *mut std::ffi::c_void, req: *const std::ffi::c_char) -> *mut std::ffi::c_char {
    let reply = if ctx.is_null() || req.is_null() {
        json!({"ok": false, "error": "null ctx/req"})
    } else {
        let ctx = unsafe { &*(ctx as *const HostCtx) };
        let req_str = unsafe { std::ffi::CStr::from_ptr(req) }.to_string_lossy();
        match serde_json::from_str::<Value>(&req_str) {
            Ok(req) => host_call(ctx, &req),
            Err(e) => json!({"ok": false, "error": format!("bad request json: {e}")}),
        }
    };
    std::ffi::CString::new(reply.to_string()).map(|c| c.into_raw()).unwrap_or(std::ptr::null_mut())
}

fn ok(data: Value) -> Value {
    json!({"ok": true, "data": data})
}
fn err(msg: impl Into<String>) -> Value {
    json!({"ok": false, "error": msg.into()})
}

fn kv_get_file(paths: &Paths, plugin: &str, key: &str) -> Value {
    load_plugin_kv(paths, plugin).get(key).cloned().unwrap_or(Value::Null)
}

fn kv_set_file(paths: &Paths, plugin: &str, key: &str, value: &Value) {
    let mut v = load_plugin_kv(paths, plugin);
    v[key] = value.clone();
    let _ = save_json(&paths.kv_dir().join(format!("{plugin}.json")), &v);
}

/// 处理子程序发来的同步能力调用。
pub fn host_call(ctx: &HostCtx, req: &Value) -> Value {
    let plugin = &ctx.plugin;
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        // ---- 本地通用能力（离线模式也可用） ----
        "log" => {
            let level = req.get("level").and_then(Value::as_str).unwrap_or("info");
            let msg = req.get("msg").and_then(Value::as_str).unwrap_or("");
            crate::log_line(level, &format!("[{plugin}] {msg}"));
            ok(Value::Null)
        }
        "node_info" => {
            let node_id = match &ctx.env {
                HostEnv::Runtime(s) => s.node_id(),
                HostEnv::Local(l) => l.node_id.clone(),
            };
            ok(json!({
                "node_id": node_id,
                "data_dir": ctx.paths().root.to_string_lossy(),
                "plugin_dir": ctx.paths().plugins_dir().to_string_lossy(),
                "offline": ctx.shared().is_none(),
            }))
        }
        "now" => ok(json!(now_ms())),
        "topic" => {
            let domain = req.get("domain").and_then(Value::as_str).unwrap_or("");
            let parts: Vec<String> = req
                .get("parts")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).collect())
                .unwrap_or_default();
            let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            ok(json!(Shared::derive_topic(domain, &refs)))
        }
        "kv_get" => {
            let key = req.get("key").and_then(Value::as_str).unwrap_or("");
            match ctx.shared() {
                Some(s) => ok(s.kv_get(plugin, key)),
                None => ok(kv_get_file(ctx.paths(), plugin, key)),
            }
        }
        "kv_set" => {
            let key = req.get("key").and_then(Value::as_str).unwrap_or("");
            let value = req.get("value").cloned().unwrap_or(Value::Null);
            match ctx.shared() {
                Some(s) => s.kv_set(plugin, key, &value),
                None => kv_set_file(ctx.paths(), plugin, key, &value),
            }
            ok(Value::Null)
        }
        "storage_dir" => {
            let d = ctx.paths().plugin_data_dir(plugin);
            let _ = std::fs::create_dir_all(&d);
            ok(json!(d.to_string_lossy()))
        }
        "random_hex" => ok(json!(random_hex(req.get("n").and_then(Value::as_u64).unwrap_or(16) as usize))),
        "hash_file" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            match hash_file(path) {
                Ok((hash, size)) => ok(json!({"hash": hash, "size": size})),
                Err(e) => err(e),
            }
        }
        "limits" => ok(json!(ctx.policy().limits())),
        "policy_check" => {
            let action = req.get("action").and_then(Value::as_str).unwrap_or("");
            let peer = req.get("peer").and_then(Value::as_str).unwrap_or("");
            let act = match action {
                "blob_serve" => Action::BlobServe,
                "stream" => Action::Stream,
                "gossip" => Action::Gossip,
                "plugin_install" => Action::PluginInstall,
                "plugin_load" => Action::PluginLoad,
                _ => return ok(json!({"allowed": true, "reason": "unknown action default allow"})),
            };
            let d = ctx.policy().check(act, peer);
            ok(json!({"allowed": d.allowed, "reason": d.reason}))
        }
        "trust_report" => {
            let peer = req.get("peer").and_then(Value::as_str).unwrap_or("");
            let delta = req.get("delta").and_then(Value::as_i64).unwrap_or(0) as i32;
            let reason = req.get("reason").and_then(Value::as_str).unwrap_or("");
            if peer.is_empty() || delta == 0 {
                return err("trust_report 需要 peer 与非零 delta");
            }
            let score = ctx.policy().report_trust(peer, delta, reason);
            crate::log_line("info", &format!("[{plugin}] 信任分调整 {peer} {delta:+} -> {score}（{reason}）"));
            ok(json!({"score": score}))
        }
        "peers" => match ctx.shared() {
            Some(s) => ok(json!(s.peers_snapshot())),
            None => ok(json!([])),
        },
        "resolve_peer" => match ctx.shared() {
            Some(s) => {
                let peer = req.get("peer").and_then(Value::as_str).unwrap_or("");
                let snap = s.peers_snapshot();
                let found = snap.into_iter().find(|p| p.get("node_id").and_then(Value::as_str) == Some(peer));
                ok(json!({"found": found.is_some(), "peer": found}))
            }
            None => ok(json!({"found": false, "peer": null})),
        },
        "quality_self" => {
            let Some(s) = ctx.shared() else {
                return ok(json!({"enabled": false, "is_quality": false, "score": 0, "min_score": 0}));
            };
            let cfg = crate::config::NodeConfig::load(&s.paths.config());
            let q = crate::quality::self_quote(s, s.loaded_plugin_names());
            let trust = crate::quality::trust_of(s, &s.node_id());
            let score = crate::quality::score_quote(&q, None, trust);
            ok(json!({
                "enabled": cfg.quality.enabled,
                "is_quality": crate::quality::is_quality_with_trust(score, trust, q.uptime_s, &cfg.quality),
                "score": score,
                "min_score": cfg.quality.min_score,
                "min_uptime_s": cfg.quality.min_uptime_s,
            }))
        }
        "quality_peers" => match ctx.shared() {
            Some(s) => ok(json!(crate::quality::directory_entries(s, 64))),
            None => ok(json!([])),
        },
        "sha256" | "blake3" => {
            let data = req.get("data").and_then(Value::as_str).unwrap_or("");
            ok(json!(blake3::hash(data.as_bytes()).to_hex().to_string()))
        }
        // ---- 需要守护进程的能力 ----
        "bridge_listen" => {
            let Some(shared) = ctx.shared() else {
                return err("bridge_listen 需要守护进程运行（离线模式不支持）");
            };
            let req_id = req.get("req_id").and_then(Value::as_str).unwrap_or("").to_string();
            let bind = req.get("bind").and_then(Value::as_str).unwrap_or("127.0.0.1:0").to_string();
            let peer = req.get("peer").and_then(Value::as_str).unwrap_or("").to_string();
            let proto = req.get("proto").and_then(Value::as_str).unwrap_or("").to_string();
            let meta = req.get("meta").cloned().unwrap_or(json!({}));
            if req_id.is_empty() || peer.is_empty() {
                return err("bridge_listen 需要 req_id 与 peer");
            }
            match crate::effects::start_bridge(shared.clone(), req_id.clone(), bind, peer, plugin.clone(), proto, meta) {
                Ok(addr) => ok(json!({"req_id": req_id, "addr": addr})),
                Err(e) => err(e),
            }
        }
        "bridge_close" => {
            let Some(shared) = ctx.shared() else {
                return err("bridge_close 需要守护进程运行");
            };
            let req_id = req.get("req_id").and_then(Value::as_str).unwrap_or("");
            let removed = shared.bridges.lock().unwrap().remove(req_id);
            match removed {
                Some(b) => {
                    b.abort.abort();
                    ok(json!({"closed": req_id}))
                }
                None => err(format!("未找到转发监听 {req_id}")),
            }
        }
        // ---- 企业审计日志 ----
        "audit_log" => {
            let Some(shared) = ctx.shared() else {
                return ok(json!({"logged": false}));
            };
            let action = req.get("action").and_then(Value::as_str).unwrap_or("");
            let target = req.get("target").and_then(Value::as_str).unwrap_or("");
            let ok_flag = req.get("ok").and_then(Value::as_bool).unwrap_or(true);
            let detail = req.get("detail").cloned().unwrap_or(json!({}));
            if action.is_empty() {
                return err("audit_log 需要 action");
            }
            crate::audit::log(&shared.paths.root, plugin, action, target, ok_flag, detail);
            ok(json!({"logged": true}))
        }
        "audit_list" => {
            let Some(shared) = ctx.shared() else {
                return ok(json!([]));
            };
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            let prefix = req.get("action").and_then(Value::as_str);
            ok(json!(crate::audit::list(&shared.paths.root, limit, prefix)))
        }
        // ---- 消息库（持久化 JSONL + 内存索引） ----
        "msg_append" => {
            let Some(shared) = ctx.shared() else {
                return err("msg_append 需要守护进程运行");
            };
            let channel = req.get("channel").and_then(Value::as_str).unwrap_or("");
            let Some(msg) = req.get("msg") else { return err("msg_append 需要 msg") };
            if channel.is_empty() {
                return err("msg_append 需要 channel");
            }
            let added = shared.msgstore.append(channel, msg);
            if added {
                shared.msgstore.touch_channel(channel);
                crate::devsync::enqueue_local(shared, channel, msg);
            }
            ok(json!({"added": added}))
        }
        "msg_query" => {
            let Some(shared) = ctx.shared() else {
                return ok(json!([]));
            };
            let channel = req.get("channel").and_then(Value::as_str).unwrap_or("");
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
            let before_ts = req.get("before_ts").and_then(Value::as_u64);
            let q = req.get("q").and_then(Value::as_str);
            ok(json!(shared.msgstore.query(channel, limit, before_ts, q)))
        }
        "msg_search" => {
            let Some(shared) = ctx.shared() else {
                return ok(json!([]));
            };
            let q = req.get("q").and_then(Value::as_str).unwrap_or("");
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
            ok(json!(shared.msgstore.search(q, limit)))
        }
        "msg_clear" => {
            let Some(shared) = ctx.shared() else {
                return err("msg_clear 需要守护进程运行");
            };
            let channel = req.get("channel").and_then(Value::as_str).unwrap_or("");
            ok(json!({"cleared": shared.msgstore.clear(channel)}))
        }
        "msg_delete" => {
            let Some(shared) = ctx.shared() else {
                return err("msg_delete 需要守护进程运行");
            };
            let channel = req.get("channel").and_then(Value::as_str).unwrap_or("");
            let key = req.get("key").and_then(Value::as_str).or_else(|| req.get("id").and_then(Value::as_str)).unwrap_or("");
            ok(json!({"deleted": shared.msgstore.delete(channel, key)}))
        }
        "msg_stats" => {
            let Some(shared) = ctx.shared() else {
                return ok(json!({"channels": 0, "messages": 0}));
            };
            ok(shared.msgstore.stats())
        }
        "msg_channels" => {
            let Some(shared) = ctx.shared() else {
                return ok(json!([]));
            };
            ok(json!(shared.msgstore.channels()))
        }
        "msg_since" => {
            let Some(shared) = ctx.shared() else {
                return ok(json!([]));
            };
            let since_ts = req.get("since_ts").and_then(Value::as_u64).unwrap_or(0);
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
            ok(json!(shared.msgstore.since(since_ts, limit)))
        }
        // ---- 优质节点加密信箱（离线队列 / 存储转发） ----
        "mailbox_send" => {
            let Some(shared) = ctx.shared() else {
                return err("mailbox_send 需要守护进程运行");
            };
            let to = req.get("to").and_then(Value::as_str).unwrap_or("");
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                return err("mailbox_send 需要非空 text");
            }
            match crate::mailbox::queue_send(shared, to, text) {
                Ok(env) => ok(json!({"id": env.id, "to": env.to, "created_ms": env.created_ms})),
                Err(e) => err(e),
            }
        }
        "mailbox_recv" => {
            let Some(shared) = ctx.shared() else {
                return ok(json!([]));
            };
            let limit = req.get("limit").and_then(Value::as_u64).unwrap_or(50).clamp(1, 200) as usize;
            let items = crate::mailbox::drain_inbox(shared, limit);
            ok(json!(items))
        }
        "mailbox_stats" => {
            let Some(shared) = ctx.shared() else {
                return ok(json!({"outgoing_pending": 0, "inbox_unread": 0, "relay_cached": 0}));
            };
            ok(crate::mailbox::stats(shared))
        }
        // ---- 多端同步 ----
        "device_pair" => {
            let Some(shared) = ctx.shared().cloned() else {
                return err("device_pair 需要守护进程运行");
            };
            let name = req.get("name").and_then(Value::as_str);
            match crate::util::block_on_rt(&shared.rt, crate::devsync::pair_start(&shared, name)) {
                Ok(v) => ok(v),
                Err(e) => err(e),
            }
        }
        "device_join" => {
            let Some(shared) = ctx.shared().cloned() else {
                return err("device_join 需要守护进程运行");
            };
            let code = req.get("code").and_then(Value::as_str).unwrap_or("");
            let name = req.get("name").and_then(Value::as_str);
            match crate::util::block_on_rt(&shared.rt, crate::devsync::join(&shared, code, name)) {
                Ok(v) => ok(v),
                Err(e) => err(e),
            }
        }
        "device_list" => {
            let Some(shared) = ctx.shared() else {
                return ok(json!({"devices": [], "paired": false}));
            };
            ok(crate::devsync::list(shared))
        }
        "device_remove" => {
            let Some(shared) = ctx.shared() else {
                return err("device_remove 需要守护进程运行");
            };
            let id = req.get("node_id").and_then(Value::as_str).unwrap_or("");
            ok(crate::devsync::remove(shared, id))
        }
        "device_sync_now" => {
            let Some(shared) = ctx.shared().cloned() else {
                return err("device_sync_now 需要守护进程运行");
            };
            match crate::util::block_on_rt(&shared.rt, crate::devsync::sync_now(&shared)) {
                Ok(v) => ok(v),
                Err(e) => err(e),
            }
        }
        other => err(format!("未知宿主能力: {other}")),
    }
}

/// 流式计算文件 BLAKE3 哈希，返回 (hex, size)。
pub fn hash_file(path: &str) -> Result<(String, u64), String> {
    let f = std::fs::File::open(path).map_err(|e| format!("打开文件失败 {path}: {e}"))?;
    let mut hasher = blake3::Hasher::new();
    let mut reader = std::io::BufReader::new(f);
    let size = std::io::copy(&mut reader, &mut hasher).map_err(|e| format!("读取失败 {path}: {e}"))?;
    Ok((hasher.finalize().to_hex().to_string(), size))
}

pub fn limits_snapshot(policy: &PolicyEngine) -> Limits {
    policy.limits()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_derivation_is_deterministic_and_domain_separated() {
        let a = Shared::derive_topic("social.channel.v1", &["大厅"]);
        let b = Shared::derive_topic("social.channel.v1", &["大厅"]);
        let c = Shared::derive_topic("social.channel.v1", &["其他"]);
        let d = Shared::derive_topic("tunnel.services.v1", &["大厅"]);
        assert_eq!(a.len(), 64);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert!(Shared::topic_bytes(&a).is_some());
        assert!(Shared::topic_bytes("zz").is_none());
    }

    #[test]
    fn envelope_sign_verify_and_tamper() {
        let sk = SecretKey::generate();
        let body = json!({"t": "msg", "text": "你好 星尘"});
        let sealed = seal_envelope(&sk, &body);
        let (from, got) = open_envelope(&sealed).unwrap();
        assert_eq!(from, sk.public().to_string());
        assert_eq!(got, body);

        let mut v: Value = serde_json::from_slice(&sealed).unwrap();
        v["body"]["text"] = json!("被篡改");
        assert!(open_envelope(&serde_json::to_vec(&v).unwrap()).is_err());

        // 伪造发送者
        let mut v2: Value = serde_json::from_slice(&sealed).unwrap();
        let other = SecretKey::generate();
        v2["from"] = json!(other.public().to_string());
        assert!(open_envelope(&serde_json::to_vec(&v2).unwrap()).is_err());
    }

    #[test]
    fn envelope_rejects_stale_timestamp() {
        let sk = SecretKey::generate();
        let from = sk.public().to_string();
        let ts = now_ms() - 3_600_000;
        let nonce = "00";
        let body = json!({});
        let input = envelope_signing_input(&from, ts, nonce, &body);
        let sig = hex_encode(&sk.sign(&input).to_bytes());
        let env = json!({"v":1,"from":from,"ts":ts,"nonce":nonce,"body":body,"sig":sig});
        assert!(open_envelope(&serde_json::to_vec(&env).unwrap()).is_err());
    }
}