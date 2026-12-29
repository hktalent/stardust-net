//! 优质节点加密信箱：发送方用接收方 Ed25519 公钥（节点 ID）派生 X25519 共享密钥，
//! 以 AES-256-GCM 加密消息信封；优质节点只保存密文，无法读取内容。
//!
//! 信封字段：`to`（接收方节点 ID）、`from`、`created_ms`、`epk`（临时 X25519 公钥）、
//! `nonce`（96-bit）、`ct`（AES-GCM 密文+标签，base64）。接收方用自身 Ed25519 种子推导
//! 对应 X25519 私钥解开。节点 ID 即 Ed25519 公钥字节的 hex（与 iroh 身份一致）。

use base64::Engine;
use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailboxEnvelope {
    pub id: String,
    pub to: String,
    pub from: String,
    pub created_ms: u64,
    /// 临时 X25519 公钥（hex，32 字节）
    pub epk: String,
    /// AES-GCM nonce（hex，12 字节）
    pub nonce: String,
    /// 密文+标签（base64）
    pub ct: String,
}

fn hex_encode(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }
fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 { return Err("hex 长度非法".into()); }
    (0..s.len()/2).map(|i| u8::from_str_radix(&s[i*2..i*2+2], 16).map_err(|_| "hex 非法".to_string())).collect()
}

/// Ed25519 32 字节种子 -> X25519 私钥字节（SHA-512 前 32 字节）。
pub(crate) fn ed_seed_to_x25519(seed: &[u8; 32]) -> [u8; 32] {
    let digest = Sha512::digest(seed);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest[..32]);
    out
}

/// 节点 ID（Ed25519 公钥 hex）-> X25519 公钥。
pub fn node_id_to_x25519(node_id: &str) -> Result<[u8; 32], String> {
    let raw = hex_decode(node_id)?;
    if raw.len() != 32 { return Err("节点 ID 长度非法".into()); }
    let arr: [u8; 32] = raw.try_into().unwrap();
    let vk = VerifyingKey::from_bytes(&arr).map_err(|e| format!("非法 Ed25519 公钥: {e}"))?;
    Ok(vk.to_montgomery().to_bytes())
}

pub(crate) fn x25519_shared(their_pub: &[u8; 32], my_priv_seed: &[u8; 32]) -> [u8; 32] {
    let their = curve25519_dalek::montgomery::MontgomeryPoint(*their_pub);
    let scalar_bytes = ed_seed_to_x25519(my_priv_seed);
    let shared = their.mul_clamped(scalar_bytes);
    shared.to_bytes()
}

/// 两节点之间的 X25519 共享密钥（用于 carrier 双向身份认证，无需公开秘密）。
/// 只有持有对应 Ed25519 私钥的节点才能得到同一密钥。
pub fn pair_key(my_seed: &[u8; 32], peer_node_id: &str) -> Result<[u8; 32], String> {
    let peer_pub = node_id_to_x25519(peer_node_id)?;
    Ok(x25519_shared(&peer_pub, my_seed))
}

fn derive_aead_key(shared: &[u8; 32], epk: &[u8; 32], to_id: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"stardust-mailbox-v1");
    h.update(shared);
    h.update(epk);
    h.update(to_id.as_bytes());
    *h.finalize().as_bytes()
}

/// 用接收方节点 ID 加密信封。`sender_seed` 为本节点 Ed25519 种子（仅用于派生 X25519，不会外泄）。
pub fn seal_envelope(sender_seed: &[u8; 32], sender_node_id: &str, recipient_node_id: &str, plaintext: &[u8], now_ms: u64) -> Result<MailboxEnvelope, String> {
    use aes_gcm::{aead::{Aead, KeyInit}, Aes256Gcm, Nonce};
    let recipient_pub = node_id_to_x25519(recipient_node_id)?;
    let mut eph_seed = [0u8; 32];
    getrandom::fill(&mut eph_seed).map_err(|e| e.to_string())?;
    let eph_scalar = ed_seed_to_x25519(&eph_seed);
    let epk = curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(eph_scalar).to_bytes();
    let shared = x25519_shared(&recipient_pub, &eph_seed);
    let key_bytes = derive_aead_key(&shared, &epk, recipient_node_id);
    let cipher = Aes256Gcm::new_from_slice(&key_bytes).map_err(|e| e.to_string())?;
    let mut nonce_bytes = [0u8; 12];
    getrandom::fill(&mut nonce_bytes).map_err(|e| e.to_string())?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ct = cipher.encrypt(nonce, plaintext).map_err(|_| "信封加密失败".to_string())?;
    let mut idb = [0u8; 8];
    getrandom::fill(&mut idb).map_err(|e| e.to_string())?;
    Ok(MailboxEnvelope {
        id: hex_encode(&idb),
        to: recipient_node_id.to_string(),
        from: sender_node_id.to_string(),
        created_ms: now_ms,
        epk: hex_encode(&epk),
        nonce: hex_encode(&nonce_bytes),
        ct: base64::engine::general_purpose::STANDARD.encode(ct),
    })
}

/// 用接收方 Ed25519 种子解封；节点 ID 不匹配、密文被篡改或不是发给自己的都会失败。
pub fn open_envelope(recipient_seed: &[u8; 32], recipient_node_id: &str, env: &MailboxEnvelope) -> Result<Vec<u8>, String> {
    use aes_gcm::{aead::{Aead, KeyInit}, Aes256Gcm, Nonce};
    if env.to != recipient_node_id {
        return Err("信封不是发给当前节点".into());
    }
    let epk_raw = hex_decode(&env.epk)?;
    if epk_raw.len() != 32 { return Err("epk 长度非法".into()); }
    let epk: [u8; 32] = epk_raw.try_into().unwrap();
    let shared = x25519_shared(&epk, recipient_seed);
    let key_bytes = derive_aead_key(&shared, &epk, recipient_node_id);
    let cipher = Aes256Gcm::new_from_slice(&key_bytes).map_err(|e| e.to_string())?;
    let nonce_raw = hex_decode(&env.nonce)?;
    if nonce_raw.len() != 12 { return Err("nonce 长度非法".into()); }
    let nonce = Nonce::from_slice(&nonce_raw);
    let ct = base64::engine::general_purpose::STANDARD.decode(&env.ct).map_err(|e| e.to_string())?;
    cipher.decrypt(nonce, ct.as_ref()).map_err(|_| "解密失败：密文被篡改或密钥不匹配".to_string())
}

/// 简易本地信箱存储（JSON 文件）：优质节点/本机离线收件箱。
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct MailboxStore {
    pub envelopes: Vec<MailboxEnvelope>,
}

impl MailboxStore {
    pub fn load(path: &std::path::Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }
    pub fn save(&self, path: &std::path::Path) {
        if let Some(p) = path.parent() { let _ = std::fs::create_dir_all(p); }
        if let Ok(t) = serde_json::to_string_pretty(self) { let _ = std::fs::write(path, t); }
    }
    pub fn put(&mut self, env: MailboxEnvelope, max_per_recipient: usize) {
        if self.envelopes.iter().any(|e| e.id == env.id) { return; }
        let to = env.to.clone();
        self.envelopes.push(env);
        // 每个收件人只保留最新的 N 封，防止无限占用质量节点磁盘
        let mut idxs: Vec<usize> = self.envelopes.iter().enumerate().filter(|(_, e)| e.to == to).map(|(i, _)| i).collect();
        if idxs.len() > max_per_recipient {
            idxs.sort_by_key(|i| self.envelopes[*i].created_ms);
            let drop_n = idxs.len() - max_per_recipient;
            let drop_set: std::collections::BTreeSet<usize> = idxs.into_iter().take(drop_n).collect();
            let mut i = 0usize;
            self.envelopes.retain(|_| { let keep = !drop_set.contains(&i); i += 1; keep });
        }
    }
    pub fn take_for(&mut self, recipient: &str, limit: usize) -> Vec<MailboxEnvelope> {
        let mut out = Vec::new();
        let mut rest = Vec::new();
        for e in self.envelopes.drain(..) {
            if e.to == recipient && out.len() < limit { out.push(e); } else { rest.push(e); }
        }
        self.envelopes = rest;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node_id_from_seed(seed: &[u8; 32]) -> String {
        let sk = ed25519_dalek::SigningKey::from_bytes(seed);
        hex_encode(sk.verifying_key().as_bytes())
    }

    #[test]
    fn mailbox_seal_open_roundtrip_and_tamper() {
        let mut a = [0u8; 32]; let mut b = [0u8; 32];
        for (i, x) in a.iter_mut().enumerate() { *x = (i * 7 + 1) as u8; }
        for (i, x) in b.iter_mut().enumerate() { *x = (i * 13 + 3) as u8; }
        let a_id = node_id_from_seed(&a);
        let b_id = node_id_from_seed(&b);
        let env = seal_envelope(&a, &a_id, &b_id, b"secret mailbox message", 1234).unwrap();
        assert_ne!(env.ct, "secret mailbox message");
        let got = open_envelope(&b, &b_id, &env).unwrap();
        assert_eq!(got, b"secret mailbox message");
        // 非收件人解不开
        assert!(open_envelope(&a, &a_id, &env).is_err());
        // 密文篡改必须被 GCM 拒绝
        let mut bad = env.clone();
        let mut ct = base64::engine::general_purpose::STANDARD.decode(&bad.ct).unwrap();
        ct[0] ^= 0xff;
        bad.ct = base64::engine::general_purpose::STANDARD.encode(ct);
        assert!(open_envelope(&b, &b_id, &bad).is_err());
        // 存储去重与配额
        let mut store = MailboxStore::default();
        for i in 0..5 {
            let mut e = env.clone(); e.id = format!("m{i}"); e.created_ms = i;
            store.put(e, 3);
        }
        assert_eq!(store.envelopes.len(), 3);
        assert_eq!(store.take_for(&b_id, 2).len(), 2);
        assert_eq!(store.envelopes.len(), 1);
    }
}

// ---------------------------------------------------------------------------
// Gossip 复制：加密信箱自动推送到优质节点
// ---------------------------------------------------------------------------

use crate::gossip_hub::GossipHub;
use crate::state::Shared;
use crate::util::now_ms;
use std::sync::Arc;

/// 加密信箱 Gossip 主题（65 字符 hex，由领域分离哈希派生，符合 GossipHub 主题格式）。
/// 信封本身是 X25519+AES-256-GCM 密文，中继节点只能存储/转发。
pub fn mailbox_topic() -> String {
    Shared::derive_topic("stardust-mailbox-v1", &[])
}
const RELAY_QUOTA_PER_RECIPIENT: usize = 200;
const INBOX_QUOTA: usize = 1000;

/// 发件箱持久化路径（重启不丢，保证离线队列 SLA）。
fn outgoing_path(shared: &Shared) -> std::path::PathBuf {
    shared.paths.root.join("mailbox_outgoing.json")
}

/// 从磁盘恢复未确认的发件箱信封。
pub fn load_outgoing(path: &std::path::Path) -> Vec<MailboxEnvelope> {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// 持久化发件箱（原子写临时文件再 rename）。
pub fn save_outgoing(shared: &Shared) {
    let list = shared.mailbox_outgoing.lock().unwrap().clone();
    if let Ok(text) = serde_json::to_string(&list) {
        let p = outgoing_path(shared);
        let tmp = p.with_extension(format!("json.tmp-{}", now_ms()));
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// 发件箱信封保留时长（7 天）：超时仍未确认则丢弃并记录，避免无限堆积。
pub const OUTBOX_TTL_MS: u64 = 7 * 24 * 3600 * 1000;

/// 本节点发送一封加密信箱消息：加密后进入发件箱（持久化），由 `tick` 通过 Gossip 自动推送给优质节点。
pub fn queue_send(shared: &Shared, to: &str, text: &str) -> Result<MailboxEnvelope, String> {
    if !valid_node_id(to) {
        return Err("收件人节点 ID 非法（需 64 位 hex Ed25519 公钥）".into());
    }
    if text.len() > 256 * 1024 {
        return Err("信箱单封明文超过 256KB 上限（附件请通过 blob 传输）".into());
    }
    let seed = shared.identity.secret.to_bytes();
    let env = seal_envelope(&seed, &shared.node_id(), to, text.as_bytes(), now_ms())?;
    {
        let mut q = shared.mailbox_outgoing.lock().unwrap();
        q.push(env.clone());
        if q.len() > 2000 {
            let drop_n = q.len() - 2000;
            q.drain(0..drop_n);
        }
    }
    save_outgoing(shared);
    Ok(env)
}

fn valid_node_id(s: &str) -> bool {
    crate::identity::hex_decode(s).map(|b| b.len() == 32).unwrap_or(false)
}

/// 每 10 秒调用：把发件箱推送到 Gossip 主题（优质节点会缓存并 ACK，未 ACK 自动重试），
/// 拉取寄给自己的信封，并通知优质节点清理已读信封。
pub async fn tick(shared: &Arc<Shared>, hub: &GossipHub, send_pull: bool) {
    let now = now_ms();
    // 过期清理（超过 TTL）
    let mut expired = 0usize;
    {
        let mut q = shared.mailbox_outgoing.lock().unwrap();
        let before = q.len();
        q.retain(|e| now.saturating_sub(e.created_ms) < OUTBOX_TTL_MS);
        expired = before - q.len();
    }
    if expired > 0 {
        save_outgoing(shared);
        crate::log_line("warn", &format!("[mailbox] {expired} 封发件箱信封超过 7 天 TTL 未确认，已丢弃"));
    }
    let pending: Vec<MailboxEnvelope> = shared.mailbox_outgoing.lock().unwrap().clone();
    if !pending.is_empty() {
        // 每轮最多推 20 封；优先推最旧的（保证 FIFO）
        let batch: Vec<MailboxEnvelope> = pending.into_iter().take(20).collect();
        let _ = hub.send(&mailbox_topic(), &serde_json::json!({"t": "mbox_put", "envelopes": batch})).await;
    }
    // 已读清理：告诉优质节点删除已投递信封
    let dels: Vec<serde_json::Value> = shared.mailbox_del.lock().unwrap().drain(..).take(50).collect();
    for d in dels {
        let _ = hub.send(&mailbox_topic(), &d).await;
    }
    if send_pull {
        let _ = hub.send(&mailbox_topic(), &serde_json::json!({"t": "mbox_pull", "to": shared.node_id()})).await;
    }
}

/// 处理 `MAILBOX_TOPIC` 上的 Gossip 消息。
/// 角色：
/// - 优质节点：`mbox_put` 验明发送者与 `from` 一致后缓存密文并 ACK；`mbox_pull` 返回目标收件人的密文。
/// - 任意节点：`mbox_items` 只接受 `to == 本节点 ID` 的信封并写入本机收件箱；`mbox_ack` 清理发件箱。
pub async fn handle_gossip(shared: &Arc<Shared>, hub: &GossipHub, from: &str, body: &serde_json::Value) {
    let t = body.get("t").and_then(serde_json::Value::as_str).unwrap_or("");
    match t {
        "mbox_put" => {
            if !crate::quality::is_quality_node(shared) { return; }
            let Some(arr) = body.get("envelopes").and_then(serde_json::Value::as_array) else { return };
            let mut accepted = Vec::new();
            {
                let mut relay = shared.mailbox_relay.lock().unwrap();
                for v in arr.iter().take(20) {
                    let Ok(env) = serde_json::from_value::<MailboxEnvelope>(v.clone()) else { continue };
                    if env.from != from || !valid_node_id(&env.to) || env.id.is_empty() || env.ct.len() > 256 * 1024 {
                        continue;
                    }
                    accepted.push(env.id.clone());
                    relay.put(env, RELAY_QUOTA_PER_RECIPIENT);
                }
                if !accepted.is_empty() {
                    relay.save(&shared.paths.root.join("mailbox_relay.json"));
                }
            }
            if !accepted.is_empty() {
                let _ = hub.send(&mailbox_topic(), &serde_json::json!({"t": "mbox_ack", "to": from, "ids": accepted})).await;
            }
        }
        "mbox_pull" => {
            if !crate::quality::is_quality_node(shared) { return; }
            let to = body.get("to").and_then(serde_json::Value::as_str).unwrap_or("");
            if !valid_node_id(to) { return; }
            let items: Vec<MailboxEnvelope> = {
                let relay = shared.mailbox_relay.lock().unwrap();
                relay.envelopes.iter().filter(|e| e.to == to).take(50).cloned().collect()
            };
            if !items.is_empty() {
                let _ = hub.send(&mailbox_topic(), &serde_json::json!({"t": "mbox_items", "to": to, "envelopes": items})).await;
            }
        }
        "mbox_items" => {
            let to = body.get("to").and_then(serde_json::Value::as_str).unwrap_or("");
            if to != shared.node_id() { return; }
            let Some(arr) = body.get("envelopes").and_then(serde_json::Value::as_array) else { return };
            let mut got = 0usize;
            {
                let mut inbox = shared.mailbox_inbox.lock().unwrap();
                for v in arr {
                    let Ok(env) = serde_json::from_value::<MailboxEnvelope>(v.clone()) else { continue };
                    // 只接受寄给本节点的信封；是否伪造由 AEAD 解密失败兜底
                    if env.to != to || !valid_node_id(&env.from) { continue; }
                    let before = inbox.envelopes.len();
                    inbox.put(env, INBOX_QUOTA);
                    if inbox.envelopes.len() != before { got += 1; }
                }
                if got > 0 {
                    inbox.save(&shared.paths.root.join("mailbox_inbox.json"));
                }
            }
            if got > 0 {
                crate::log_line("info", &format!("[mailbox] 通过优质节点中继收到 {got} 封加密信箱信封（待本机私钥解密）"));
                let _ = shared.events_tx.send(("mailbox/received".to_string(), serde_json::json!({"count": got})));
            }
        }
        "mbox_ack" => {
            let to = body.get("to").and_then(serde_json::Value::as_str).unwrap_or("");
            if to != shared.node_id() { return; }
            let Some(ids) = body.get("ids").and_then(serde_json::Value::as_array) else { return };
            let set: std::collections::HashSet<&str> = ids.iter().filter_map(|v| v.as_str()).collect();
            let removed = {
                let mut q = shared.mailbox_outgoing.lock().unwrap();
                let before = q.len();
                q.retain(|e| !set.contains(e.id.as_str()));
                before - q.len()
            };
            if removed > 0 {
                save_outgoing(shared);
            }
        }
        "mbox_del" => {
            // 收件人已读：优质节点删除对应密文，释放配额
            if !crate::quality::is_quality_node(shared) { return; }
            let to = body.get("to").and_then(serde_json::Value::as_str).unwrap_or("");
            let Some(ids) = body.get("ids").and_then(serde_json::Value::as_array) else { return };
            let set: std::collections::HashSet<&str> = ids.iter().filter_map(|v| v.as_str()).collect();
            let mut relay = shared.mailbox_relay.lock().unwrap();
            let before = relay.envelopes.len();
            relay.envelopes.retain(|e| !(e.to == to && set.contains(e.id.as_str())));
            if relay.envelopes.len() != before {
                relay.save(&shared.paths.root.join("mailbox_relay.json"));
            }
        }
        _ => {}
    }
}

/// 读取并解密本节点收件箱全部信封（只读，不清空）。
pub fn decrypt_inbox(shared: &Shared) -> Vec<(String, String)> {
    let seed = shared.identity.secret.to_bytes();
    let id = shared.node_id();
    let inbox = shared.mailbox_inbox.lock().unwrap();
    inbox
        .envelopes
        .iter()
        .filter_map(|env| open_envelope(&seed, &id, env).ok().map(|p| (env.from.clone(), String::from_utf8_lossy(&p).to_string())))
        .collect()
}

/// 取出并解密收件箱（最多 limit 封）：成功解密的移出收件箱并排队通知优质节点清理；
/// 解密失败（被篡改/非本机）也丢弃，避免毒化收件箱。返回 [{id, from, created_ms, text}]。
pub fn drain_inbox(shared: &Shared, limit: usize) -> Vec<serde_json::Value> {
    let seed = shared.identity.secret.to_bytes();
    let id = shared.node_id();
    let taken: Vec<MailboxEnvelope> = {
        let mut inbox = shared.mailbox_inbox.lock().unwrap();
        let mut take = Vec::new();
        let mut rest = Vec::new();
        for env in inbox.envelopes.drain(..) {
            if env.to == id && take.len() < limit { take.push(env); } else { rest.push(env); }
        }
        inbox.envelopes = rest;
        if !take.is_empty() {
            inbox.save(&shared.paths.root.join("mailbox_inbox.json"));
        }
        take
    };
    let mut out = Vec::new();
    let mut acked: Vec<serde_json::Value> = Vec::new();
    for env in taken {
        match open_envelope(&seed, &id, &env) {
            Ok(p) => {
                let text = String::from_utf8_lossy(&p).to_string();
                acked.push(serde_json::json!({"t": "mbox_del", "to": id, "ids": [env.id]}));
                out.push(serde_json::json!({
                    "id": env.id,
                    "from": env.from,
                    "created_ms": env.created_ms,
                    "text": text,
                }));
            }
            Err(e) => {
                crate::log_line("warn", &format!("[mailbox] 丢弃无法解密的信封 {}：{e}", env.id));
                acked.push(serde_json::json!({"t": "mbox_del", "to": id, "ids": [env.id]}));
            }
        }
    }
    if !acked.is_empty() {
        shared.mailbox_del.lock().unwrap().extend(acked);
    }
    out
}

/// 信箱统计：发件箱待确认、收件箱未读、优质节点中继缓存。
pub fn stats(shared: &Shared) -> serde_json::Value {
    serde_json::json!({
        "outgoing_pending": shared.mailbox_outgoing.lock().unwrap().len(),
        "inbox_unread": shared.mailbox_inbox.lock().unwrap().envelopes.len(),
        "relay_cached": shared.mailbox_relay.lock().unwrap().envelopes.len(),
        "outbox_ttl_ms": OUTBOX_TTL_MS,
    })
}
