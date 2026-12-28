//! 多端同步：同一用户的多台设备（各自独立身份）通过 8 位配对码建立同步组，
//! 之后聊天消息写入本地消息库的同时，经 gossip 同步主题实时推送给组内其他设备；
//! 新设备加入时自动补齐历史消息（离线队列由消息库持久化保证）。
//!
//! 协议（全部走已签名的 gossip 信封，`open_envelope` 已校验 `from` 为真实节点身份）：
//! - 配对主题 `derive_topic("stardust.device.pair.v1", [code])`
//!   - `{"t":"join","from":..,"name":..}`：加入方 → 发起方
//!   - `{"t":"welcome","to":..,"group_key":..,"devices":[..]}`：发起方 → 加入方
//! - 同步主题 `derive_topic("stardust.device.sync.v1", [group_key])`
//!   - `{"t":"dmsg","ch":..,"msg":{..},"n":nonce}`：实时消息
//!   - `{"t":"req","since_ts":0}`：新设备/手动同步请求补齐
//!   - `{"t":"data","to":..,"items":[{"ch":..,"msg":{..}}],"done":bool}`：历史补发分片

use crate::gossip_hub::GossipHub;
use crate::state::Shared;
use crate::util::{now_ms, random_hex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Arc;

pub const PAIR_CODE_LEN: usize = 8;
pub const PAIR_TTL_MS: u64 = 10 * 60 * 1000;
/// 单条 `data` 分片序列化后的目标大小上限（字节）。
pub const DATA_CHUNK_BYTES: usize = 12_000;
/// 待发送队列上限。
pub const OUTBOX_CAP: usize = 2000;
/// nonce 去重窗口。
const SEEN_CAP: usize = 4096;
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Device {
    pub node_id: String,
    pub name: String,
    pub added_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingPair {
    pub code: String,
    pub topic: String,
    pub expires_ms: u64,
}

/// 加入方重试状态：gossip 邻居建立前首条 join 可能丢失，需要周期重发直到收到 welcome。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingJoin {
    pub code: String,
    pub topic: String,
    pub expires_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DevSyncState {
    #[serde(default)]
    pub devices: Vec<Device>,
    #[serde(default)]
    pub group_key: Option<String>,
    #[serde(default)]
    pub pending_pair: Option<PendingPair>,
    /// 本机显示名（配对时告知对端）。
    #[serde(default)]
    pub my_name: String,
    /// 加入方：尚未收到 welcome 时周期重发 join（gossip 邻居建立前的首包可能丢失）。
    #[serde(default)]
    pub pending_join: Option<PendingJoin>,
    /// 加入方：收到 welcome 后、历史补齐完成前周期重发 req。
    #[serde(default)]
    pub pending_req_until: Option<u64>,
    #[serde(skip)]
    pub sync_topic: Option<String>,
    #[serde(skip)]
    pub pair_topic: Option<String>,
    #[serde(skip)]
    pub outbox: VecDeque<Value>,
    #[serde(skip)]
    pub seen: VecDeque<String>,
}

fn state_file(shared: &Shared) -> std::path::PathBuf {
    shared.paths.root.join("devices.json")
}

/// 从磁盘读取设备同步状态（忽略临时字段）。
pub fn load(shared: &Shared) -> DevSyncState {
    let st: DevSyncState = std::fs::read_to_string(state_file(shared))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    st
}

pub fn save(shared: &Shared, st: &DevSyncState) {
    let _ = crate::config::save_json(&state_file(shared), st);
}

/// 生成 8 位配对码（去除易混淆字符 0/O/1/I）。
pub fn new_pair_code() -> String {
    let mut buf = [0u8; PAIR_CODE_LEN];
    let _ = getrandom::fill(&mut buf);
    buf.iter().map(|b| CODE_ALPHABET[(*b as usize) % CODE_ALPHABET.len()] as char).collect()
}

/// 校验并规范化配对码（大写、去空格与连字符）。
pub fn normalize_code(input: &str) -> Option<String> {
    let s: String = input.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase();
    if s.len() != PAIR_CODE_LEN || !s.chars().all(|c| CODE_ALPHABET.contains(&(c as u8))) {
        return None;
    }
    Some(s)
}

pub fn pair_topic(code: &str) -> String {
    Shared::derive_topic("stardust.device.pair.v1", &[code])
}

pub fn sync_topic(group_key: &str) -> String {
    Shared::derive_topic("stardust.device.sync.v1", &[group_key])
}

fn hub_of(shared: &Shared) -> Option<Arc<GossipHub>> {
    shared.hub.get().cloned()
}

fn is_device(st: &DevSyncState, node_id: &str) -> bool {
    st.devices.iter().any(|d| d.node_id == node_id)
}

fn add_device(st: &mut DevSyncState, node_id: &str, name: &str) {
    if node_id.is_empty() || node_id == "self" {
        return;
    }
    if let Some(d) = st.devices.iter_mut().find(|d| d.node_id == node_id) {
        if !name.is_empty() {
            d.name = name.chars().take(48).collect();
        }
        return;
    }
    st.devices.push(Device { node_id: node_id.to_string(), name: name.chars().take(48).collect(), added_ms: now_ms() });
}

fn remember_nonce(st: &mut DevSyncState, n: &str) -> bool {
    if n.is_empty() {
        return false;
    }
    if st.seen.iter().any(|x| x == n) {
        return false;
    }
    st.seen.push_back(n.to_string());
    while st.seen.len() > SEEN_CAP {
        st.seen.pop_front();
    }
    true
}

/// 发起配对（主设备）：生成配对码并加入配对主题，等待其他设备输入该码加入。
pub async fn pair_start(shared: &Arc<Shared>, my_name: Option<&str>) -> Result<Value, String> {
    let hub = hub_of(shared).ok_or("守护进程未就绪")?;
    let code = new_pair_code();
    let topic = pair_topic(&code);
    hub.join("", &topic).await.map_err(|e| format!("加入配对主题失败: {e}"))?;
    let expires_ms = now_ms() + PAIR_TTL_MS;
    let mut st = load(shared);
    if let Some(n) = my_name {
        if !n.trim().is_empty() {
            st.my_name = n.trim().chars().take(48).collect();
        }
    }
    st.pending_pair = Some(PendingPair { code: code.clone(), topic: topic.clone(), expires_ms });
    st.pair_topic = Some(topic);
    save(shared, &st);
    crate::audit::log(&shared.paths.root, "core", "device_pair_start", &code, true, json!({}));
    Ok(json!({"code": code, "expires_ms": expires_ms, "ttl_s": PAIR_TTL_MS / 1000}))
}

/// 加入配对（新设备）：输入主设备显示的配对码，向配对主题广播 join。
pub async fn join(shared: &Arc<Shared>, raw_code: &str, my_name: Option<&str>) -> Result<Value, String> {
    let hub = hub_of(shared).ok_or("守护进程未就绪")?;
    let code = normalize_code(raw_code).ok_or("配对码应为 8 位字母数字（不含 0/O/1/I）")?;
    let topic = pair_topic(&code);
    hub.join("", &topic).await.map_err(|e| format!("加入配对主题失败: {e}"))?;
    let mut st = load(shared);
    if let Some(n) = my_name {
        if !n.trim().is_empty() {
            st.my_name = n.trim().chars().take(48).collect();
        }
    }
    st.pair_topic = Some(topic.clone());
    st.pending_join = Some(PendingJoin { code: code.clone(), topic: topic.clone(), expires_ms: now_ms() + 5 * 60 * 1000 });
    save(shared, &st);
    crate::audit::log(&shared.paths.root, "core", "device_join_request", &code, true, json!({}));
    let my_name = if st.my_name.is_empty() { "设备".to_string() } else { st.my_name.clone() };
    hub.send(&topic, &json!({"t": "join", "from": shared.node_id(), "name": my_name}))
        .await
        .map_err(|e| format!("发送配对请求失败: {e}"))?;
    Ok(json!({"joined": true, "code": code, "waiting": true}))
}

/// 设备列表与配对状态（供控制台与插件展示）。
pub fn list(shared: &Shared) -> Value {
    let st = load(shared);
    let pending = st.pending_pair.as_ref().filter(|p| p.expires_ms > now_ms()).map(|p| json!({
        "code": p.code, "expires_ms": p.expires_ms, "ttl_s": p.expires_ms.saturating_sub(now_ms()) / 1000
    }));
    json!({
        "devices": st.devices,
        "paired": st.group_key.is_some(),
        "group_members": if st.group_key.is_some() { st.devices.len() + 1 } else { 1 },
        "pending_pair": pending,
        "my_name": st.my_name,
        "my_device": shared.node_id(),
    })
}

/// 移除一台已配对设备。
pub fn remove(shared: &Shared, node_id: &str) -> Value {
    let mut st = load(shared);
    let before = st.devices.len();
    st.devices.retain(|d| d.node_id != node_id);
    let removed = st.devices.len() != before;
    save(shared, &st);
    if removed {
        crate::audit::log(&shared.paths.root, "core", "device_remove", node_id, true, json!({}));
    }
    json!({"removed": removed, "devices": st.devices})
}

/// 解除全部配对（保留设备列表，清空同步组密钥；之后不再实时同步）。
pub fn unlink_all(shared: &Shared) -> Value {
    let mut st = load(shared);
    let n = st.devices.len();
    st.devices.clear();
    st.group_key = None;
    st.sync_topic = None;
    save(shared, &st);
    crate::audit::log(&shared.paths.root, "core", "device_unlink_all", "", true, json!({"removed": n}));
    json!({"removed": n})
}

/// 本地产生新消息时入队，由 [`tick`] 周期广播给同组其他设备。
pub fn enqueue_local(shared: &Shared, channel: &str, msg: &Value) {
    let mut cur = shared.devsync.lock().unwrap_or_else(|e| e.into_inner());
    // 内存态待发队列挂在 Shared 的 devsync 状态上（磁盘态不保存队列，进程重启后由下次补发兜底）
    if cur.group_key.is_none() {
        let disk = load(shared);
        cur.group_key = disk.group_key.clone();
        cur.devices = disk.devices.clone();
    }
    if cur.group_key.is_none() || cur.devices.is_empty() {
        return;
    }
    if cur.outbox.len() >= OUTBOX_CAP {
        cur.outbox.pop_front();
    }
    cur.outbox.push_back(json!({"ch": channel, "msg": msg}));
}

/// 保证已加入同步 / 配对待用主题（启动或密钥恢复后调用）。
pub async fn ensure_joined(shared: &Arc<Shared>) {
    let Some(hub) = hub_of(shared) else { return };
    let st = {
        let mut cur = shared.devsync.lock().unwrap_or_else(|e| e.into_inner());
        let disk = load(shared);
        if cur.group_key.is_none() {
            cur.group_key = disk.group_key.clone();
            cur.devices = disk.devices.clone();
        }
        cur.clone()
    };
    if let Some(gk) = st.group_key.as_deref() {
        let topic = sync_topic(gk);
        let _ = hub.join("", &topic).await;
    }
    if let Some(p) = st.pending_pair.as_ref() {
        if p.expires_ms > now_ms() {
            let _ = hub.join("", &p.topic).await;
        }
    }
}

/// 心跳周期调用：把本地待发消息广播到同步主题。返回本轮发送条数。
pub async fn tick(shared: &Arc<Shared>) -> usize {
    let Some(hub) = hub_of(shared) else { return 0 };
    let (group_key, items): (Option<String>, Vec<Value>) = {
        let mut cur = shared.devsync.lock().unwrap_or_else(|e| e.into_inner());
        if cur.group_key.is_none() {
            let disk = load(shared);
            cur.group_key = disk.group_key.clone();
            cur.devices = disk.devices.clone();
        }
        let items: Vec<Value> = cur.outbox.drain(..).collect();
        (cur.group_key.clone(), items)
    };
    // 配对重试：gossip 邻居尚未建立时 join 可能丢失，每秒重发直到收到 welcome 或过期
    let disk = load(shared);
    let my_name = if disk.my_name.is_empty() { "设备".to_string() } else { disk.my_name.clone() };
    if let Some(pj) = disk.pending_join.as_ref() {
        if pj.expires_ms > now_ms() {
            let _ = hub.join("", &pj.topic).await;
            let _ = hub.send(&pj.topic, &json!({"t": "join", "from": shared.node_id(), "name": my_name})).await;
        } else {
            let mut st2 = disk.clone();
            st2.pending_join = None;
            save(shared, &st2);
        }
    }
    // 历史补齐重试：收到 welcome 后在窗口期内周期重发 req，直到收到包含 done 的 data 分片
    if let Some(until) = disk.pending_req_until {
        if until > now_ms() {
            if let Some(gk) = disk.group_key.as_deref() {
                let t = sync_topic(gk);
                let _ = hub.join("", &t).await;
                let _ = hub.send(&t, &json!({"t": "req", "since_ts": 0, "from": shared.node_id()})).await;
            }
        } else {
            let mut st2 = disk.clone();
            st2.pending_req_until = None;
            save(shared, &st2);
        }
    }
    let Some(gk) = group_key else { return 0 };
    if items.is_empty() {
        return 0;
    }
    let topic = sync_topic(&gk);
    let _ = hub.join("", &topic).await;
    let mut sent = 0usize;
    for it in items {
        let body = json!({"t": "dmsg", "ch": it["ch"], "msg": it["msg"], "n": random_hex(8)});
        if hub.send(&topic, &body).await.is_ok() {
            sent += 1;
        }
    }
    sent
}

/// 手动"立即同步"：向同步组广播补齐请求。
pub async fn sync_now(shared: &Arc<Shared>) -> Result<Value, String> {
    let hub = hub_of(shared).ok_or("守护进程未就绪")?;
    let st = load(shared);
    let gk = st.group_key.ok_or("尚未与其他设备配对")?;
    let topic = sync_topic(&gk);
    hub.join("", &topic).await.map_err(|e| format!("加入同步主题失败: {e}"))?;
    hub.send(&topic, &json!({"t": "req", "since_ts": 0, "from": shared.node_id()}))
        .await
        .map_err(|e| format!("发送同步请求失败: {e}"))?;
    Ok(json!({"requested": true, "devices": st.devices.len()}))
}

/// 判断一条 gossip 是否属于设备同步/配对协议（供运行时事件循环分流）。
pub fn accepts_topic(shared: &Shared, topic: &str, body: &Value) -> bool {
    let t = body.get("t").and_then(Value::as_str).unwrap_or("");
    let st = load(shared);
    match t {
        "join" | "welcome" => {
            st.pair_topic.as_deref() == Some(topic)
                || st.pending_pair.as_ref().map(|p| p.topic == topic).unwrap_or(false)
                || st.pending_join.as_ref().map(|p| p.topic == topic).unwrap_or(false)
        }
        "dmsg" | "req" | "data" => st.group_key.as_deref().map(|gk| sync_topic(gk) == topic).unwrap_or(false),
        _ => false,
    }
}

/// 历史消息打包成不超过 [`DATA_CHUNK_BYTES`] 的分片。
pub fn chunk_items(items: &[Value]) -> Vec<Vec<Value>> {
    let mut out: Vec<Vec<Value>> = Vec::new();
    let mut cur: Vec<Value> = Vec::new();
    let mut cur_len = 0usize;
    for it in items {
        let l = serde_json::to_string(it).map(|s| s.len()).unwrap_or(0) + 1;
        if !cur.is_empty() && cur_len + l > DATA_CHUNK_BYTES {
            out.push(std::mem::take(&mut cur));
            cur_len = 0;
        }
        cur.push(it.clone());
        cur_len += l;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 处理配对主题 / 同步主题上的 gossip 消息。返回需要投递给子程序的 `(plugin, event)` 列表。
pub async fn handle_gossip(shared: &Arc<Shared>, hub: &Arc<GossipHub>, topic: &str, from: &str, body: &Value) -> Vec<(String, Value)> {
    let mut events: Vec<(String, Value)> = Vec::new();
    let t = body.get("t").and_then(Value::as_str).unwrap_or("");
    let my_id = shared.node_id();

    // ---- 配对主题 ----
    let is_pair_topic = matches!(t, "join" | "welcome")
        || load(shared).pending_pair.as_ref().map(|p| p.topic == topic).unwrap_or(false);
    if is_pair_topic {
        match t {
            "join" => {
                let mut st = load(shared);
                // 已配对设备重发 join（上次 welcome 可能丢失）：重发 welcome
                if st.pending_pair.is_none() && st.group_key.is_some() && is_device(&st, from) {
                    let gk = st.group_key.clone().unwrap_or_default();
                    let my_name = if st.my_name.is_empty() { "设备".to_string() } else { st.my_name.clone() };
                    let _ = hub.join("", &sync_topic(&gk)).await;
                    let _ = hub.send(topic, &json!({"t": "welcome", "to": from, "group_key": gk, "devices": st.devices, "name": my_name})).await;
                    return events;
                }
                let Some(p) = st.pending_pair.clone() else { return events };
                if p.topic != topic || p.expires_ms <= now_ms() {
                    return events;
                }
                let name = body.get("name").and_then(Value::as_str).unwrap_or("设备");
                add_device(&mut st, from, name);
                let gk = st.group_key.clone().unwrap_or_else(|| random_hex(16));
                st.group_key = Some(gk.clone());
                st.pending_pair = None; // 一次性配对码，使用后立即失效
                save(shared, &st);
                {
                    let mut cur = shared.devsync.lock().unwrap_or_else(|e| e.into_inner());
                    cur.group_key = Some(gk.clone());
                    cur.devices = st.devices.clone();
                    cur.pending_pair = None;
                }
                let topic_sync = sync_topic(&gk);
                let _ = hub.join("", &topic_sync).await;
                let my_name = if st.my_name.is_empty() { "设备".to_string() } else { st.my_name.clone() };
                let welcome = json!({"t": "welcome", "to": from, "group_key": gk, "devices": st.devices, "name": my_name});
                let _ = hub.send(topic, &welcome).await;
                crate::audit::log(&shared.paths.root, "core", "device_paired", from, true, json!({"devices": st.devices.len()}));
                let _ = shared.events_tx.send(("devices".into(), json!({"type": "devices_changed", "action": "paired", "peer": from})));
            }
            "welcome" => {
                if body.get("to").and_then(Value::as_str) != Some(my_id.as_str()) {
                    return events;
                }
                let Some(gk) = body.get("group_key").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return events };
                let mut st = load(shared);
                st.group_key = Some(gk.to_string());
                st.pending_pair = None;
                st.pending_join = None;
                st.pending_req_until = Some(now_ms() + 60_000);
                let my_name = if st.my_name.is_empty() { "设备".to_string() } else { st.my_name.clone() };
                add_device(&mut st, from, body.get("name").and_then(Value::as_str).unwrap_or("设备"));
                if let Some(arr) = body.get("devices").and_then(Value::as_array) {
                    for d in arr {
                        if let (Some(id), Some(n)) = (d.get("node_id").and_then(Value::as_str), d.get("name").and_then(Value::as_str)) {
                            if id != my_id {
                                add_device(&mut st, id, n);
                            }
                        }
                    }
                }
                save(shared, &st);
                {
                    let mut cur = shared.devsync.lock().unwrap_or_else(|e| e.into_inner());
                    cur.group_key = Some(gk.to_string());
                    cur.devices = st.devices.clone();
                    cur.pending_pair = None;
                }
                let topic_sync = sync_topic(gk);
                let _ = hub.join("", &topic_sync).await;
                // 请求历史补齐（新设备加入后自动补齐频道历史）
                let _ = hub.send(&topic_sync, &json!({"t": "req", "since_ts": 0, "from": my_id})).await;
                let _ = shared
                    .events_tx
                    .send(("devices".into(), json!({"type": "devices_changed", "action": "joined", "peer": from, "name": my_name})));
            }
            _ => {}
        }
        return events;
    }

    // ---- 同步主题 ----
    let st = load(shared);
    let Some(gk) = st.group_key.clone() else { return events };
    if topic != sync_topic(&gk) {
        return events;
    }
    match t {
        "dmsg" => {
            if !is_device(&st, from) {
                return events;
            }
            let nonce = body.get("n").and_then(Value::as_str).unwrap_or("");
            {
                let mut cur = shared.devsync.lock().unwrap_or_else(|e| e.into_inner());
                if !remember_nonce(&mut cur, nonce) {
                    return events;
                }
            }
            let (Some(ch), Some(msg)) = (body.get("ch").and_then(Value::as_str), body.get("msg")) else { return events };
            // 应用远端消息：直接写消息库，不再重新入队（避免回环广播）
            if shared.msgstore.append(ch, msg) {
                shared.msgstore.touch_channel(ch);
                let ev = json!({"type": "msgstore_synced", "channel": ch, "msg": msg, "from": from});
                events.push(("social".to_string(), ev.clone()));
                let _ = shared.events_tx.send(("social".into(), ev));
            }
        }
        "req" => {
            if !is_device(&st, from) {
                return events;
            }
            let since_ts = body.get("since_ts").and_then(Value::as_u64).unwrap_or(0);
            let items = shared.msgstore.since(since_ts, 2000);
            let chunks = chunk_items(&items);
            if chunks.is_empty() {
                let _ = hub.send(topic, &json!({"t": "data", "to": from, "items": [], "done": true})).await;
            } else {
                let total = chunks.len();
                for (i, c) in chunks.into_iter().enumerate() {
                    let _ = hub.send(topic, &json!({"t": "data", "to": from, "items": c, "seq": i + 1, "total": total, "done": i + 1 == total})).await;
                }
            }
        }
        "data" => {
            if !is_device(&st, from) {
                return events;
            }
            if let Some(to) = body.get("to").and_then(Value::as_str) {
                if to != my_id {
                    return events;
                }
            }
            let mut applied = 0usize;
            if let Some(items) = body.get("items").and_then(Value::as_array) {
                for it in items {
                    let (Some(ch), Some(msg)) = (it.get("ch").and_then(Value::as_str), it.get("msg")) else { continue };
                    if shared.msgstore.append(ch, msg) {
                        shared.msgstore.touch_channel(ch);
                        applied += 1;
                        let ev = json!({"type": "msgstore_synced", "channel": ch, "msg": msg, "from": from});
                        events.push(("social".to_string(), ev.clone()));
                        let _ = shared.events_tx.send(("social".into(), ev));
                    }
                }
            }
            if body.get("done").and_then(Value::as_bool) == Some(true) {
                let mut st2 = load(shared);
                if st2.pending_req_until.take().is_some() {
                    save(shared, &st2);
                }
            }
            if applied > 0 || body.get("done").and_then(Value::as_bool) == Some(true) {
                let _ = shared.events_tx.send(("devices".into(), json!({"type": "sync_progress", "applied": applied, "done": body.get("done").cloned().unwrap_or(json!(false))})));
            }
        }
        _ => {}
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_code_format_and_normalize() {
        let c = new_pair_code();
        assert_eq!(c.len(), PAIR_CODE_LEN);
        assert!(c.chars().all(|x| CODE_ALPHABET.contains(&(x as u8))));
        assert_eq!(normalize_code(&format!(" {} ", c.to_lowercase())), Some(c.clone()));
        assert!(normalize_code("O0I1").is_none());
        assert!(normalize_code("").is_none());
        assert!(normalize_code("ABCDEFGH").is_some());
    }

    #[test]
    fn topics_deterministic_and_domain_separated() {
        assert_eq!(pair_topic("ABCDEFGH"), pair_topic("ABCDEFGH"));
        assert_ne!(pair_topic("ABCDEFGH"), pair_topic("ABCDEFGH".to_lowercase().as_str()));
        assert_eq!(sync_topic("k1").len(), 64);
        assert_ne!(pair_topic("k1"), sync_topic("k1"));
    }

    #[test]
    fn chunk_items_respects_size_limit() {
        let items: Vec<Value> = (0..200).map(|i| json!({"ch": "大厅", "msg": {"id": i.to_string(), "text": "x".repeat(200)}})).collect();
        let chunks = chunk_items(&items);
        assert!(chunks.len() > 1);
        for c in &chunks {
            let l = serde_json::to_string(c).unwrap().len();
            assert!(l <= DATA_CHUNK_BYTES + 400, "chunk too big: {l}");
        }
        let total: usize = chunks.iter().map(|c| c.len()).sum();
        assert_eq!(total, items.len());
    }

    #[test]
    fn nonce_dedupe_and_device_auth() {
        let mut st = DevSyncState::default();
        add_device(&mut st, "peerA", "手机");
        assert!(is_device(&st, "peerA"));
        assert!(!is_device(&st, "peerB"));
        add_device(&mut st, "peerA", "手机2");
        assert_eq!(st.devices.len(), 1);
        assert_eq!(st.devices[0].name, "手机2");
        assert!(remember_nonce(&mut st, "n1"));
        assert!(!remember_nonce(&mut st, "n1"));
        assert!(remember_nonce(&mut st, "n2"));
    }
}