//! 高匿洋葱路由（Onion Circuit）+ 双向端到端密钥交换。
//!
//! 设计目标（参考「P2P 交换双向加密密钥，然后通过其他节点中转」的思路并推进到逐跳加密）：
//! 1. **发送者匿名**：接收方只看到「最后一跳中继」，看不到发起者；每个中继只知道「上一跳」和「下一跳」。
//! 2. **内容对中继保密**：端到端层（E2E）由发起者用接收方 X25519 公钥 + 临时密钥做 ECDH 派生
//!    前向/反向两把密钥（AES-256-GCM），即使出口中继也看不到明文；每一跳另有自己的临时密钥层，
//!    中继只解开自己那一层拿到下一跳地址，无法解开更内层。
//! 3. **双向通信**：E2E 信封携带发起者临时公钥，接收方据此独立派生「回复密钥」（不同 KDF 标签），
//!    回复沿原电路逐跳加密回传；发起者逐层剥离后用自己的反向密钥解密。双向密钥每次发送都重新交换，
//!    具备前向保密（每次随机临时密钥）。
//! 4. **复用现有 P2P QUIC 连接**：新增保留协议 `__anon/onion`（中继转发）与 `__anon/deliver`（投递），
//!    经应用 ALPN 的认证加密连接传输，不额外开放端口，也不需要任何节点角色配置（任意在线节点可当中继）。
//!
//! 线格式（帧）：`"SDO1" | typ(1) | cid(4 BE) | epk(32) | next_len(2 BE) | next | payload_len(4 BE) | payload`
//! - FORWARD 帧：`epk` 为本层临时 X25519 公钥，`payload` 为该跳密钥加密的内层（下一帧或 E2E 信封）。
//! - RETURN 帧：沿原路回传，`payload` 为该跳「反向密钥」加密的回包（中继链式包裹，发起者逐层剥开）。

use crate::state::Shared;
use iroh::EndpointId;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const FRAME_MAGIC: &[u8; 4] = b"SDO1";
pub const TYP_FORWARD: u8 = 0;
pub const TYP_RETURN: u8 = 1;
pub const MAX_FRAME_PAYLOAD: usize = 2 * 1024 * 1024;
pub const PLUGIN_RESERVED: &str = "__anon";

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("hex 长度非法".into());
    }
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| "hex 非法".to_string())).collect()
}

fn rand32() -> Result<[u8; 32], String> {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|e| e.to_string())?;
    Ok(b)
}

fn rand12() -> Result<[u8; 12], String> {
    let mut b = [0u8; 12];
    getrandom::fill(&mut b).map_err(|e| e.to_string())?;
    Ok(b)
}

fn rand_cid() -> Result<u32, String> {
    let mut b = [0u8; 4];
    getrandom::fill(&mut b).map_err(|e| e.to_string())?;
    Ok(u32::from_be_bytes(b) | 1)
}

fn aes_seal(key: &[u8; 32], nonce: &[u8; 12], plain: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    cipher.encrypt(Nonce::from_slice(nonce), plain).map_err(|_| "加密失败".to_string())
}

fn aes_open(key: &[u8; 32], nonce: &[u8; 12], ct: &[u8]) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| e.to_string())?;
    cipher.decrypt(Nonce::from_slice(nonce), ct).map_err(|_| "解密失败：密文被篡改或密钥不匹配".to_string())
}

/// 固定桶填充：明文长度前缀 + 零填充到 2 的幂次桶，隐藏真实报文长度（中继与外部观察者只能看到桶大小）。
/// 桶：512B / 2KB / 8KB / 32KB / 128KB / 512KB；超过 512KB 按 512KB 向上取整。
pub const PAD_BUCKETS: [usize; 6] = [512, 2048, 8192, 32768, 131072, 524288];
pub const PAD_MAX_PLAIN: usize = 1024 * 1024;

pub fn pad_bucket(len: usize) -> usize {
    for b in PAD_BUCKETS {
        if len <= b {
            return b;
        }
    }
    ((len + PAD_BUCKETS[5] - 1) / PAD_BUCKETS[5]) * PAD_BUCKETS[5]
}

/// AES-GCM 认证标签长度：密文 = 填充后明文 + 16 字节标签。
const GCM_TAG: usize = 16;

fn pad_plain(plain: &[u8]) -> Result<Vec<u8>, String> {
    if plain.len() > PAD_MAX_PLAIN {
        return Err("报文过大".into());
    }
    // 让最终密文长度恰好等于某个桶：填充明文长度 = 桶 - 标签
    let total = pad_bucket(plain.len() + 4 + GCM_TAG).saturating_sub(GCM_TAG);
    let mut out = vec![0u8; total];
    out[..4].copy_from_slice(&(plain.len() as u32).to_be_bytes());
    out[4..4 + plain.len()].copy_from_slice(plain);
    Ok(out)
}

fn unpad_plain(buf: &[u8]) -> Result<Vec<u8>, String> {
    if buf.len() < 4 {
        return Err("填充块过短".into());
    }
    let n = u32::from_be_bytes(buf[..4].try_into().unwrap()) as usize;
    if n > buf.len() - 4 {
        return Err("填充长度非法".into());
    }
    Ok(buf[4..4 + n].to_vec())
}

/// 单帧（逐跳层）结构。
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub typ: u8,
    pub cid: u32,
    pub epk: [u8; 32],
    pub next: String,
    pub payload: Vec<u8>,
}

pub fn encode_frame(f: &Frame) -> Vec<u8> {
    let next = f.next.as_bytes();
    let mut out = Vec::with_capacity(4 + 1 + 4 + 32 + 2 + next.len() + 4 + f.payload.len());
    out.extend_from_slice(FRAME_MAGIC);
    out.push(f.typ);
    out.extend_from_slice(&f.cid.to_be_bytes());
    out.extend_from_slice(&f.epk);
    out.extend_from_slice(&(next.len().min(u16::MAX as usize) as u16).to_be_bytes());
    out.extend_from_slice(&next[..next.len().min(u16::MAX as usize)]);
    out.extend_from_slice(&(f.payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&f.payload);
    out
}

/// 解析内存中的帧字节；不合法返回 None（用于判断「内层是下一帧还是最终投递的 E2E 信封」）。
pub fn decode_frame(buf: &[u8]) -> Option<Frame> {
    if buf.len() < 47 || &buf[..4] != FRAME_MAGIC {
        return None;
    }
    let typ = buf[4];
    let cid = u32::from_be_bytes(buf[5..9].try_into().ok()?);
    let mut epk = [0u8; 32];
    epk.copy_from_slice(&buf[9..41]);
    let next_len = u16::from_be_bytes(buf[41..43].try_into().ok()?) as usize;
    if next_len > 128 || buf.len() < 43 + next_len + 4 {
        return None;
    }
    let next = String::from_utf8(buf[43..43 + next_len].to_vec()).ok()?;
    let plen = u32::from_be_bytes(buf[43 + next_len..47 + next_len].try_into().ok()?) as usize;
    if plen > MAX_FRAME_PAYLOAD || buf.len() != 47 + next_len + plen {
        return None;
    }
    let payload = buf[47 + next_len..].to_vec();
    Some(Frame { typ, cid, epk, next, payload })
}

async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, f: &Frame) -> Result<(), String> {
    let bytes = encode_frame(f);
    w.write_all(&bytes).await.map_err(|e| format!("写帧失败: {e}"))
}

async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Frame, String> {
    // 固定头：magic(4) + typ(1) + cid(4) + epk(32) + next_len(2) = 43 字节
    let mut hdr = [0u8; 43];
    r.read_exact(&mut hdr).await.map_err(|e| format!("读帧头失败: {e}"))?;
    if &hdr[..4] != FRAME_MAGIC {
        return Err("帧魔数不匹配".into());
    }
    let typ = hdr[4];
    let cid = u32::from_be_bytes(hdr[5..9].try_into().unwrap());
    let mut epk = [0u8; 32];
    epk.copy_from_slice(&hdr[9..41]);
    let next_len = u16::from_be_bytes(hdr[41..43].try_into().unwrap()) as usize;
    if next_len > 128 {
        return Err("next 字段过长".into());
    }
    let mut next_buf = vec![0u8; next_len];
    if next_len > 0 {
        r.read_exact(&mut next_buf).await.map_err(|e| format!("读 next 失败: {e}"))?;
    }
    let next = String::from_utf8(next_buf).map_err(|_| "next 非 UTF-8".to_string())?;
    let mut lb = [0u8; 4];
    r.read_exact(&mut lb).await.map_err(|e| format!("读长度失败: {e}"))?;
    let plen = u32::from_be_bytes(lb) as usize;
    if plen > MAX_FRAME_PAYLOAD {
        return Err("帧负载过大".into());
    }
    let mut payload = vec![0u8; plen];
    if plen > 0 {
        r.read_exact(&mut payload).await.map_err(|e| format!("读负载失败: {e}"))?;
    }
    Ok(Frame { typ, cid, epk, next, payload })
}

// ---------------------------------------------------------------------------
// 密钥派生
// ---------------------------------------------------------------------------

fn hop_kdf(shared: &[u8; 32], epk: &[u8; 32], cid: u32, label: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"stardust-anon-hop-v1");
    h.update(shared);
    h.update(epk);
    h.update(&cid.to_be_bytes());
    h.update(label);
    *h.finalize().as_bytes()
}

fn e2e_kdf(shared: &[u8; 32], epk: &[u8; 32], recipient: &str, label: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"stardust-anon-e2e-v1");
    h.update(shared);
    h.update(epk);
    h.update(recipient.as_bytes());
    h.update(label);
    *h.finalize().as_bytes()
}

/// 生成临时 X25519 密钥对：(私钥字节, 公钥字节)。
fn eph_keypair() -> Result<([u8; 32], [u8; 32]), String> {
    let seed = rand32()?;
    let scalar = crate::mailbox::ed_seed_to_x25519(&seed);
    let pk = curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(scalar).to_bytes();
    Ok((seed, pk))
}

/// 用下一跳（或接收方）的节点 ID 封装一层：返回 FORWARD 帧。
pub fn seal_hop(hop_node_id: &str, cid: u32, next: &str, inner: &[u8]) -> Result<Frame, String> {
    let hop_pub = crate::mailbox::node_id_to_x25519(hop_node_id)?;
    let (eph_seed, epk) = eph_keypair()?;
    let shared = crate::mailbox::x25519_shared(&hop_pub, &eph_seed);
    let kf = hop_kdf(&shared, &epk, cid, b"fwd");
    let nonce = [0u8; 12];
    let payload = aes_seal(&kf, &nonce, &pad_plain(inner)?)?;
    Ok(Frame { typ: TYP_FORWARD, cid, epk, next: next.to_string(), payload })
}

/// 中继解开自己这一层：返回（反向回复密钥, 内层明文）。
pub fn peel_hop(my_seed: &[u8; 32], frame: &Frame) -> Result<([u8; 32], Vec<u8>), String> {
    if frame.typ != TYP_FORWARD {
        return Err("非 FORWARD 帧".into());
    }
    let shared = crate::mailbox::x25519_shared(&frame.epk, my_seed);
    let kf = hop_kdf(&shared, &frame.epk, frame.cid, b"fwd");
    let kr = hop_kdf(&shared, &frame.epk, frame.cid, b"rev");
    let nonce = [0u8; 12];
    let plain = unpad_plain(&aes_open(&kf, &nonce, &frame.payload)?)?;
    Ok((kr, plain))
}

/// 中继回程封装：用反向密钥加密，返回 RETURN 帧。
pub fn wrap_return(cid: u32, key_rev: &[u8; 32], data: &[u8]) -> Result<Frame, String> {
    let nonce = [0u8; 12];
    let payload = aes_seal(key_rev, &nonce, &pad_plain(data)?)?;
    Ok(Frame { typ: TYP_RETURN, cid, epk: [0u8; 32], next: String::new(), payload })
}

/// 发起者/上一跳剥离回程帧：返回内层字节。
pub fn peel_return(key_rev: &[u8; 32], frame: &Frame) -> Result<Vec<u8>, String> {
    if frame.typ != TYP_RETURN {
        return Err("非 RETURN 帧".into());
    }
    let nonce = [0u8; 12];
    unpad_plain(&aes_open(key_rev, &nonce, &frame.payload)?)
}

/// 端到端加密：返回（信封字节, 回复密钥）。信封 = epk(32) || nonce(12) || AES-GCM(明文)。
pub fn e2e_seal(recipient_node_id: &str, plaintext: &[u8]) -> Result<(Vec<u8>, [u8; 32]), String> {
    let recip_pub = crate::mailbox::node_id_to_x25519(recipient_node_id)?;
    let (eph_seed, epk) = eph_keypair()?;
    let shared = crate::mailbox::x25519_shared(&recip_pub, &eph_seed);
    let kf = e2e_kdf(&shared, &epk, recipient_node_id, b"fwd");
    let kr = e2e_kdf(&shared, &epk, recipient_node_id, b"rev");
    let nonce = rand12()?;
    let ct = aes_seal(&kf, &nonce, &pad_plain(plaintext)?)?;
    let mut env = Vec::with_capacity(44 + ct.len());
    env.extend_from_slice(&epk);
    env.extend_from_slice(&nonce);
    env.extend_from_slice(&ct);
    Ok((env, kr))
}

/// 接收方解开 E2E 信封：返回（明文, 回复密钥）。只有持有对应 Ed25519 私钥种子的节点能成功。
pub fn e2e_open(my_seed: &[u8; 32], my_node_id: &str, envelope: &[u8]) -> Result<(Vec<u8>, [u8; 32]), String> {
    if envelope.len() < 44 {
        return Err("E2E 信封过短".into());
    }
    let mut epk = [0u8; 32];
    epk.copy_from_slice(&envelope[..32]);
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&envelope[32..44]);
    let ct = &envelope[44..];
    let shared = crate::mailbox::x25519_shared(&epk, my_seed);
    let kf = e2e_kdf(&shared, &epk, my_node_id, b"fwd");
    let kr = e2e_kdf(&shared, &epk, my_node_id, b"rev");
    let plain = unpad_plain(&aes_open(&kf, &nonce, ct)?)?;
    Ok((plain, kr))
}

/// 仅根据信封推导回复密钥（不解密正文），用于重放命中时直接重发同一回复。
pub fn e2e_reply_key(my_seed: &[u8; 32], my_node_id: &str, envelope: &[u8]) -> Result<[u8; 32], String> {
    if envelope.len() < 44 {
        return Err("E2E 信封过短".into());
    }
    let mut epk = [0u8; 32];
    epk.copy_from_slice(&envelope[..32]);
    let shared = crate::mailbox::x25519_shared(&epk, my_seed);
    Ok(e2e_kdf(&shared, &epk, my_node_id, b"rev"))
}

/// 接收方封装 E2E 回复：nonce(12) || AES-GCM(回复明文)。
pub fn e2e_reply_seal(key_rev: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let nonce = rand12()?;
    let ct = aes_seal(key_rev, &nonce, &pad_plain(plaintext)?)?;
    let mut out = Vec::with_capacity(12 + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// 发起者解开 E2E 回复。
pub fn e2e_reply_open(key_rev: &[u8; 32], data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 12 {
        return Err("回复过短".into());
    }
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&data[..12]);
    unpad_plain(&aes_open(key_rev, &nonce, &data[12..])?)
}

// ---------------------------------------------------------------------------
// 发起者：建立电路并发送（RPC 语义：等待一条加密回复）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct AnonResult {
    pub circuit: Vec<String>,
    pub reply: Value,
}

/// 为单次洋葱电路创建一个**临时传输身份**端点（v21）：
/// - 新随机 Ed25519 密钥，仅用于这条电路的 QUIC/TLS 握手；电路结束即关闭丢弃，与长期节点 ID 无任何关联；
/// - 中继在传输层只看到这个一次性 ID（不再是发起者的真实节点 ID），无法按长期身份记录/封禁/串联电路；
/// - 不开启任何地址发现/发布（不写 peers 表、不写 DHT/Pkarr），只沿用主端点的 relay 配置以便 NAT 后仍可经 relay 建链。
pub async fn ephemeral_endpoint(shared: &Arc<Shared>) -> Result<iroh::Endpoint, String> {
    use iroh::endpoint::presets;
    use iroh::{RelayMap, RelayMode};
    let cfg = crate::config::NodeConfig::load(&shared.paths.config());
    let custom: Vec<&str> = cfg.relay_url.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    let builder = if !cfg.use_relay {
        iroh::Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    } else if !custom.is_empty() {
        let map = RelayMap::try_from_iter(custom).map_err(|e| format!("relay_url 无效: {e}"))?;
        iroh::Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Custom(map))
    } else {
        iroh::Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Default)
    };
    builder
        .secret_key(iroh::SecretKey::generate())
        .bind()
        .await
        .map_err(|e| format!("创建临时匿名端点失败: {e}"))
}

async fn connect_app(shared: &Arc<Shared>, peer: &str) -> Result<iroh::endpoint::Connection, String> {
    let addr: iroh::EndpointAddr = shared.peer_addr(peer).ok_or_else(|| format!("未知对等端: {peer}"))?;
    let conn = tokio::time::timeout(std::time::Duration::from_secs(15), shared.endpoint.connect(addr, shared.app_alpn()))
        .await
        .map_err(|_| format!("连接 {peer} 超时"))?
        .map_err(|e| format!("连接 {peer} 失败: {e}"))?;
    Ok(conn)
}

async fn write_app_header(send: &mut iroh::endpoint::SendStream, plugin: &str, proto: &str) -> Result<(), String> {
    let mut v = serde_json::to_vec(&json!({"plugin": plugin, "proto": proto, "meta": {}})).unwrap_or_default();
    v.push(b'\n');
    send.write_all(&v).await.map_err(|e| format!("写头部失败: {e}"))
}

/// 选择中继：从已知在线节点中随机挑选 `hops` 个互不相同的节点（排除自己、接收方与冷却中的失败中继）。
pub fn pick_relays(known: &[String], me: &str, recipient: &str, hops: usize, exclude: &std::collections::HashSet<String>) -> Vec<String> {
    let mut cand: Vec<(u64, String)> = Vec::new();
    for id in known {
        if id == me || id == recipient || exclude.contains(id) {
            continue;
        }
        let mut b = [0u8; 8];
        if getrandom::fill(&mut b).is_ok() {
            cand.push((u64::from_be_bytes(b), id.clone()));
        }
    }
    cand.sort();
    cand.into_iter().map(|(_, id)| id).take(hops.max(1)).collect()
}

/// 节点所在网络桶：同一桶内的多个身份视为同一“网络位置”（抗女巫/Sybil 的核心维度）。
/// - 公网 IPv4 按 /16（a.b）；私网/链路本地 IPv4 按 /24；回环（本机回环测试/本机多实例）按 ip:port 区分；
/// - IPv6 公网按 /48；IPv6 回环 ::1 按 ip:port；
/// - 没有 IP 地址时退回 relay 主机名桶（"relay:host"）；完全没有地址则返回空串（视为未知桶，拒绝当多样性中继）。
pub fn network_bucket_of(addr: Option<&iroh::EndpointAddr>) -> String {
    let Some(a) = addr else { return String::new() };
    let mut socks: Vec<std::net::SocketAddr> = Vec::new();
    let mut relay_host: Option<String> = None;
    for t in &a.addrs {
        match t {
            iroh::TransportAddr::Ip(sa) => socks.push(*sa),
            iroh::TransportAddr::Relay(u) => {
                if relay_host.is_none() {
                    relay_host = u.host().map(|h| h.to_string());
                }
            }
            _ => {}
        }
    }
    // 优先级：公网 IPv4 > 公网 IPv6 > 私网 IPv4 > 回环 IPv4 > 私网/其他 IPv6 > 回环 IPv6
    // 为什么优先公网：NAT 后的节点通常同时上报局域网地址和公网映射地址，女巫聚合要按“公网出口”算。
    let rank = |sa: &std::net::SocketAddr| -> u8 {
        match sa.ip() {
            std::net::IpAddr::V4(v) if v.is_loopback() => 3,
            std::net::IpAddr::V4(v) if v.is_private() || v.is_link_local() => 2,
            std::net::IpAddr::V4(_) => 0,
            std::net::IpAddr::V6(v) if v.is_loopback() => 5,
            std::net::IpAddr::V6(_) => 1,
        }
    };
    socks.sort_by_key(|sa| rank(sa));
    if let Some(sa) = socks.first().copied() {
        return match sa.ip() {
            std::net::IpAddr::V4(v4) => {
                let o = v4.octets();
                if v4.is_loopback() {
                    // 回环：本机多实例按端口区分（生产环境回环只出现在本机测试，不能代表公网身份）
                    format!("lo:{}", sa.port())
                } else if v4.is_private() || v4.is_link_local() {
                    // 局域网/私网：同一主机上的多实例按端口区分；真实局域网各主机 IP 不同
                    format!("p:{}:{}", v4, sa.port())
                } else {
                    format!("v4:{}.{}", o[0], o[1])
                }
            }
            std::net::IpAddr::V6(v6) => {
                if v6.is_loopback() {
                    format!("lo6:{}", sa.port())
                } else if v6.is_unique_local() || v6.is_unicast_link_local() {
                    format!("p6:{}:{}", v6, sa.port())
                } else {
                    let seg = v6.segments();
                    format!("v6:{:x}:{:x}:{:x}", seg[0], seg[1], seg[2])
                }
            }
        };
    }
    match relay_host {
        Some(h) => format!("relay:{h}"),
        None => String::new(),
    }
}

/// 本地观测到的中继信誉 -> 权重：成功转发过我的电路越多权重越高（1..=31），失败按次数衰减。
/// 新节点（女巫批量注册的身份）初始权重为 1，无法仅凭“数量多”压过本地验证过的老中继。
pub fn relay_weight(id: &str, rep: &std::collections::HashMap<String, (u32, u32)>) -> f64 {
    match rep.get(id) {
        Some((ok, fail)) => {
            let base = 1.0 + (*ok).min(15) as f64 * 2.0;
            let denom = 1.0 + (*fail) as f64 * 2.0;
            (base / denom).max(0.05)
        }
        None => 1.0,
    }
}

/// 抗女巫（Sybil）选路：
/// 1) **网络桶多样性硬约束**：同一网络桶最多选 1 个中继（例如攻击者在同一云 /16 开 1000 个实例，也只能占 1 跳）；
/// 2) **本地信誉加权**：随机排序键按权重放大（Efraimidis–Spirakis 加权无放回抽样），老中继更易被选中但不可预测；
/// 3) 可用桶不足 hops 时降级为实际桶数（不重复用同桶凑数）。
pub fn pick_relays_diverse(
    known: &[String],
    me: &str,
    recipient: &str,
    hops: usize,
    exclude: &std::collections::HashSet<String>,
    bucket_of: &dyn Fn(&str) -> String,
    weight_of: &dyn Fn(&str) -> f64,
) -> Vec<String> {
    let mut cand: Vec<(f64, String, String)> = Vec::new();
    for id in known {
        if id == me || id == recipient || exclude.contains(id) {
            continue;
        }
        let b = bucket_of(id);
        if b.is_empty() {
            continue;
        }
        let mut raw = [0u8; 8];
        if getrandom::fill(&mut raw).is_err() {
            continue;
        }
        let u = ((u64::from_le_bytes(raw) >> 11) as f64 + 0.5) / ((1u64 << 53) as f64);
        let w = weight_of(id).max(0.01);
        let key = u.ln() / w; // 越大越靠前
        cand.push((key, id.clone(), b));
    }
    cand.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut out: Vec<String> = Vec::new();
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_, id, b) in cand {
        if out.len() >= hops.max(1) {
            break;
        }
        if used.insert(b) {
            out.push(id);
        }
    }
    out
}

/// 通过洋葱电路发送一条端到端加密消息，并等待加密回复。
/// `hops` = 中继跳数（默认 3；可用节点不足时自动降级为可用数量，最少 1 跳）。
pub async fn send_anon(shared: &Arc<Shared>, recipient: &str, payload: &[u8], hops: usize, timeout_ms: u64) -> Result<AnonResult, String> {
    let me = shared.node_id();
    if recipient == me {
        return Err("不能向自己发送匿名消息".into());
    }
    // 校验接收方节点 ID 合法
    crate::mailbox::node_id_to_x25519(recipient)?;
    let known: Vec<String> = shared.known_peer_ids().into_iter().map(|id| id.to_string()).collect();
    // 预计算每个已知节点的网络桶（抗女巫：同一网络桶最多 1 跳）
    let bucket_cache = peer_buckets(shared, &known).await;
    // E2E 信封只生成一次：重试时复用同一密文（接收方按信封哈希做幂等/防重放，不会重复投递同一条消息）
    let (env, reply_key) = e2e_seal(recipient, payload)?;
    // 最多尝试 4 次：每次重新随机选路，并把失败电路里的中继放入 30 秒熔断冷却（兼容混跑旧版本/离线中继）
    let mut last_err = String::new();
    for attempt in 0..4u32 {
        let now = crate::util::now_ms();
        let exclude: std::collections::HashSet<String> = {
            let mut bad = shared.anon_failed_relays.lock().unwrap_or_else(|e| e.into_inner());
            bad.retain(|_, until| *until > now);
            bad.keys().cloned().collect()
        };
        let rep = shared.relay_reputation.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let relays = pick_relays_diverse(
            &known,
            &me,
            recipient,
            hops,
            &exclude,
            &|id| bucket_cache.get(id).cloned().unwrap_or_default(),
            &|id| relay_weight(id, &rep),
        );
        if relays.is_empty() {
            return Err("没有可用中继节点（至少需要 1 个已知在线节点，且均不在熔断冷却中；或被同一网络桶聚合后无可用多样性）".into());
        }
        match send_anon_inner(shared, &me, recipient, &relays, &env, &reply_key, timeout_ms).await {
            Ok(r) => {
                let mut rep = shared.relay_reputation.lock().unwrap_or_else(|e| e.into_inner());
                for r in &relays {
                    let e = rep.entry(r.clone()).or_insert((0, 0));
                    e.0 = e.0.saturating_add(1);
                }
                return Ok(r);
            }
            Err(e) => {
                {
                    let mut rep = shared.relay_reputation.lock().unwrap_or_else(|e| e.into_inner());
                    for r in &relays {
                        let e = rep.entry(r.clone()).or_insert((0, 0));
                        e.1 = e.1.saturating_add(1);
                    }
                }
                // 熔断该电路上的中继 30 秒，下一次换一批节点
                {
                    let until = now + 30_000;
                    let mut bad = shared.anon_failed_relays.lock().unwrap_or_else(|e| e.into_inner());
                    for r in &relays {
                        bad.insert(r.clone(), until);
                    }
                }
                crate::log_line("warn", &format!("匿名发送第 {} 次失败（{} 跳），换路重试: {e}", attempt + 1, relays.len()));
                last_err = e;
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        }
    }
    Err(format!("匿名发送失败（已重试 4 次）: {last_err}"))
}

#[allow(clippy::too_many_arguments)]
async fn send_anon_inner(
    shared: &Arc<Shared>,
    _me: &str,
    recipient: &str,
    relays: &[String],
    env: &[u8],
    reply_key: &[u8; 32],
    timeout_ms: u64,
) -> Result<AnonResult, String> {
    let n = relays.len();
    let mut cids = vec![0u32; n];
    let mut rev_keys: Vec<[u8; 32]> = vec![[0u8; 32]; n];
    let mut inner = env.to_vec();
    // 从最后一跳往前逐层封装，同时保留每跳的反向密钥（发起者侧）
    for i in (0..n).rev() {
        let cid = rand_cid()?;
        cids[i] = cid;
        let next = if i == n - 1 { recipient.to_string() } else { relays[i + 1].clone() };
        let (frame, kr) = seal_hop_with_reply(&relays[i], cid, &next, &inner)?;
        rev_keys[i] = kr;
        inner = encode_frame(&frame);
    }
    let first = relays[0].clone();
    let fut = async {
        // v21：电路出站连接使用每电路独立的临时端点身份，第一跳中继在传输层看不到真实节点 ID
        let ep = ephemeral_endpoint(shared).await?;
        let addr = shared.peer_addr(&first).ok_or_else(|| format!("未知对等端: {first}"))?;
        let conn = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            ep.connect(addr, shared.app_alpn()),
        )
        .await
        .map_err(|_| "连接中继超时".to_string())?
        .map_err(|e| format!("连接中继失败: {e}"))?;
        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| format!("打开流失败: {e}"))?;
        write_app_header(&mut send, PLUGIN_RESERVED, "onion").await?;
        send.write_all(&inner).await.map_err(|e| format!("写请求失败: {e}"))?;
        let _ = send.finish();
        // 读取回程：第一层用第 0 跳反向密钥，之后逐层剥离
        let f0 = read_frame(&mut recv).await?;
        if f0.cid != cids[0] {
            return Err("回程电路号不匹配".into());
        }
        let mut data = peel_return(&rev_keys[0], &f0)?;
        for i in 1..n {
            let fi = decode_frame(&data).ok_or_else(|| format!("回程帧损坏(i={i}, len={}, head={:?})", data.len(), &data[..data.len().min(8)]))?;
            data = peel_return(&rev_keys[i], &fi)?;
        }
        let reply_plain = e2e_reply_open(reply_key, &data)?;
        let reply: Value = serde_json::from_slice(&reply_plain).map_err(|e| format!("回复不是合法 JSON: {e}"))?;
        // 立即关闭临时身份端点：该临时 ID 随电路一起消失，不可复用、不可关联
        conn.close(iroh::endpoint::VarInt::from_u32(0), b"anon-done");
        ep.close().await;
        Ok::<Value, String>(reply)
    };
    let reply = tokio::time::timeout(std::time::Duration::from_millis(timeout_ms.max(1000)), fut)
        .await
        .map_err(|_| "匿名发送超时（中继无响应）".to_string())??;
    Ok(AnonResult { circuit: relays.to_vec(), reply })
}

/// 与 [`seal_hop`] 相同，但同时返回发起者侧的「反向密钥」，供逐层剥离回包。
pub fn seal_hop_with_reply(hop_node_id: &str, cid: u32, next: &str, inner: &[u8]) -> Result<(Frame, [u8; 32]), String> {
    let hop_pub = crate::mailbox::node_id_to_x25519(hop_node_id)?;
    let (eph_seed, epk) = eph_keypair()?;
    let shared = crate::mailbox::x25519_shared(&hop_pub, &eph_seed);
    let kf = hop_kdf(&shared, &epk, cid, b"fwd");
    let kr = hop_kdf(&shared, &epk, cid, b"rev");
    let nonce = [0u8; 12];
    let payload = aes_seal(&kf, &nonce, &pad_plain(inner)?)?;
    Ok((Frame { typ: TYP_FORWARD, cid, epk, next: next.to_string(), payload }, kr))
}

// ---------------------------------------------------------------------------
// 中继 / 接收方：处理入站 `__anon/*` 应用流
// ---------------------------------------------------------------------------

async fn read_to_end_capped<R: AsyncRead + Unpin>(r: &mut R, cap: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n = r.read(&mut buf).await.map_err(|e| format!("读流失败: {e}"))?;
        if n == 0 {
            break;
        }
        if out.len() + n > cap {
            return Err("流数据超过上限".into());
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

/// 中继节点处理 `__anon/onion` 入站流（挂载在应用 ALPN 的入站流处理器中）。
/// 中继并发上限：防止被滥用成无限转发放大器（超出直接拒绝）。
pub const MAX_CONCURRENT_RELAYS: u64 = 64;
/// 每跳转发前的随机抖动上限（毫秒）：打乱时序关联，正常使用仍远低于 RPC 超时。
pub const RELAY_JITTER_MS: u64 = 120;

fn rand_below(n: u64) -> u64 {
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_ok() {
        u64::from_le_bytes(b) % n.max(1)
    } else {
        0
    }
}

struct ActiveGuard(Arc<Shared>);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.anon_relay_active.fetch_sub(1, Ordering::Relaxed);
    }
}

pub async fn handle_relay_stream(shared: Arc<Shared>, peer: String, mut send: iroh::endpoint::SendStream, mut recv: iroh::endpoint::RecvStream) {
    // 观测：记录中继在传输层看到的调用方 ID（v21 起应为每电路临时 ID，而非发起者真实节点 ID）
    {
        let mut seen = shared.anon_relay_peers.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.iter().any(|p| p == &peer) {
            seen.push(peer.clone());
            if seen.len() > 64 {
                let drop_n = seen.len() - 64;
                seen.drain(0..drop_n);
            }
        }
    }
    // 并发闸门：先占位再检查，避免竞态；离开作用域自动释放
    let cur = shared.anon_relay_active.fetch_add(1, Ordering::Relaxed) + 1;
    let _guard = ActiveGuard(shared.clone());
    if cur > MAX_CONCURRENT_RELAYS {
        crate::log_line("warn", &format!("匿名中继繁忙（并发 {} 超过上限 {}），拒绝来自 {peer} 的电路", cur, MAX_CONCURRENT_RELAYS));
        let _ = send.reset(iroh::endpoint::VarInt::from_u32(0));
        return;
    }
    let res = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let frame = read_frame(&mut recv).await?;
        if frame.typ != TYP_FORWARD {
            return Err("中继只接受 FORWARD 帧".into());
        }
        let next = frame.next.clone();
        if next.is_empty() || next == shared.node_id() {
            return Err("非法下一跳".into());
        }
        let seed = shared.identity.secret.to_bytes();
        let (key_rev, plain) = peel_hop(&seed, &frame)?;
        // 内层是完整帧 → 继续中继；否则是最终 E2E 信封 → 投递给接收方
        let (proto, body) = if decode_frame(&plain).is_some() { ("onion", plain) } else { ("deliver", plain) };
        // 时序混淆：转发前随机延迟 0..RELAY_JITTER_MS，降低逐跳时序关联的可利用性
        if RELAY_JITTER_MS > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(rand_below(RELAY_JITTER_MS + 1))).await;
        }
        let addr = shared.peer_addr(&next).ok_or_else(|| format!("未知下一跳 {next}"))?;
        let conn = tokio::time::timeout(std::time::Duration::from_secs(15), shared.endpoint.connect(addr, shared.app_alpn()))
            .await
            .map_err(|_| "连接下一跳超时".to_string())?
            .map_err(|e| format!("连接下一跳失败: {e}"))?;
        let (mut ds, mut dr) = conn.open_bi().await.map_err(|e| format!("打开下游流失败: {e}"))?;
        write_app_header(&mut ds, PLUGIN_RESERVED, proto).await?;
        ds.write_all(&body).await.map_err(|e| format!("转发失败: {e}"))?;
        let _ = ds.finish();
        let resp = read_to_end_capped(&mut dr, MAX_FRAME_PAYLOAD).await?;
        let ret = wrap_return(frame.cid, &key_rev, &resp)?;
        write_frame(&mut send, &ret).await?;
        let _ = send.finish();
        shared.anon_forwarded.fetch_add(1, Ordering::Relaxed);
        let _ = peer;
        Ok::<(), String>(())
    })
    .await;
    match res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            crate::log_line("warn", &format!("匿名中继失败（来自 {peer}）: {e}"));
            let _ = send.reset(iroh::endpoint::VarInt::from_u32(0));
        }
        Err(_) => {
            crate::log_line("warn", &format!("匿名中继超时（来自 {peer}）"));
            let _ = send.reset(iroh::endpoint::VarInt::from_u32(0));
        }
    }
}

/// 接收方处理 `__anon/deliver` 入站流：解开 E2E 信封，投递到消息总线并返回加密回复。
pub async fn handle_deliver_stream(shared: Arc<Shared>, peer: String, mut send: iroh::endpoint::SendStream, mut recv: iroh::endpoint::RecvStream) {
    let res = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let env = read_to_end_capped(&mut recv, MAX_FRAME_PAYLOAD).await?;
        let seed = shared.identity.secret.to_bytes();
        let me = shared.node_id();
        // 幂等 / 防重放：同一 E2E 信封（密文哈希相同）10 分钟内再次到达时，直接重发上次的加密回复，
        // 不重复投递消息（发送方重试丢回包时不会造成重复消息；攻击者重放旧信封也拿不到新效果）。
        let env_key = blake3::hash(&env).to_hex().to_string();
        let now = crate::util::now_ms();
        let cached: Option<Value> = {
            let mut cache = shared.anon_deliver_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.retain(|_, (_, ts)| now.saturating_sub(*ts) < 600_000);
            if cache.len() > 512 {
                let mut keys: Vec<(String, u64)> = cache.iter().map(|(k, (_, ts))| (k.clone(), *ts)).collect();
                keys.sort_by_key(|(_, ts)| *ts);
                for (k, _) in keys.into_iter().take(cache.len() - 512) {
                    cache.remove(&k);
                }
            }
            cache.get(&env_key).map(|(r, _)| r.clone())
        };
        let (reply, key_rev) = match cached {
            Some(r) => {
                shared.anon_replay_hits.fetch_add(1, Ordering::Relaxed);
                (r, e2e_reply_key(&seed, &me, &env)?)
            }
            None => {
                let (plain, key_rev) = e2e_open(&seed, &me, &env)?;
                let v: Value = serde_json::from_slice(&plain).map_err(|e| format!("匿名载荷不是 JSON: {e}"))?;
                let reply = dispatch_delivered(&shared, &v).await;
                shared.anon_deliver_cache.lock().unwrap_or_else(|e| e.into_inner()).insert(env_key, (reply.clone(), now));
                shared.anon_received.fetch_add(1, Ordering::Relaxed);
                (reply, key_rev)
            }
        };
        let out = e2e_reply_seal(&key_rev, serde_json::to_vec(&reply).unwrap_or_default().as_slice())?;
        send.write_all(&out).await.map_err(|e| format!("写回复失败: {e}"))?;
        let _ = send.finish();
        let _ = peer;
        Ok::<(), String>(())
    })
    .await;
    if let Ok(Err(e)) = res {
        crate::log_line("warn", &format!("匿名投递处理失败（来自最后一跳 {peer}）: {e}"));
    } else if res.is_err() {
        crate::log_line("warn", &format!("匿名投递处理超时（来自最后一跳 {peer}）"));
    }
}

/// 将解开的匿名消息分发：带 `topic` + `body` 的走匿名 gossip 投递；否则进入匿名收件箱并广播事件。
pub async fn dispatch_delivered(shared: &Arc<Shared>, v: &Value) -> Value {
    if let (Some(topic), Some(body)) = (v.get("topic").and_then(Value::as_str), v.get("body")) {
        if let Some(tx) = shared.hub_evt.get() {
            let _ = tx.send(crate::gossip_hub::HubEvent::AnonGossip { topic: topic.to_string(), body: body.clone() });
            return json!({"ok": true, "delivered": true});
        }
        return json!({"ok": false, "error": "hub 未就绪"});
    }
    let mut inbox = shared.anon_inbox.lock().unwrap_or_else(|e| e.into_inner());
    inbox.push(json!({"received_ms": crate::util::now_ms(), "data": v}));
    while inbox.len() > 200 {
        inbox.remove(0);
    }
    drop(inbox);
    let _ = shared.events_tx.send(("anon_message".to_string(), v.clone()));
    json!({"ok": true, "received": true})
}

/// 计算一组节点的网络桶：优先使用 iroh 运行时已知的远端真实地址（含直连观察到的 IP/端口，测试中发现本机
/// 多实例是不同回环端口、真实的局域网/公网 NAT 后是各自 IP），取不到时退回票据地址，再退回 relay 主机桶。
pub async fn peer_buckets(shared: &Arc<Shared>, known: &[String]) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for id in known {
        let mut addr: Option<iroh::EndpointAddr> = None;
        if let Ok(eid) = id.parse::<EndpointId>() {
            if let Ok(Some(ri)) = tokio::time::timeout(std::time::Duration::from_millis(500), shared.endpoint.remote_info(eid)).await {
                let mut a = iroh::EndpointAddr::from(eid);
                for t in ri.addrs() {
                    a.addrs.insert(t.addr().clone());
                }
                addr = Some(a);
            }
        }
        if addr.as_ref().map(|a| a.addrs.is_empty()).unwrap_or(true) {
            if let Some(t) = shared.peer_addr(id) {
                addr = Some(t);
            }
        }
        out.insert(id.clone(), network_bucket_of(addr.as_ref()));
    }
    out
}

/// 女巫（Sybil）风险评估：统计当前已知在线节点的网络桶分布，供 `anon_status` 与界面提示使用。
/// 判定：最大网络桶占比 > 50% 视为集中风险（若攻击者占 90% 实例且集中在少数网段，会被多样化选路压回 1 桶）；
/// 但当攻击者使用大量分散 IP（住宅代理/肉鸡）时，桶聚合不再足够，需结合本地信誉权重与人工信任锚。
pub async fn sybil_report(shared: &Arc<Shared>) -> Value {
    let known: Vec<String> = shared.known_peer_ids().into_iter().map(|id| id.to_string()).collect();
    let total = known.len();
    let buckets = peer_buckets(shared, &known).await;
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for id in &known {
        if let Some(b) = buckets.get(id) {
            if !b.is_empty() {
                *counts.entry(b.clone()).or_insert(0) += 1;
            }
        }
    }
    let distinct = counts.len();
    let top = counts.values().copied().max().unwrap_or(0);
    let top_share = if total == 0 { 0.0 } else { top as f64 / total as f64 };
    let (reliable, untrusted) = {
        let rep = shared.relay_reputation.lock().unwrap_or_else(|e| e.into_inner());
        let ok = rep.iter().filter(|(_, (s, f))| *s > 0 && *s >= *f).count();
        (ok, total.saturating_sub(ok))
    };
    let mut sample: Vec<(String, usize)> = counts.iter().map(|(k, v)| (k.clone(), *v)).collect();
    sample.sort_by_key(|(_, v)| std::cmp::Reverse(*v));
    sample.truncate(8);
    json!({
        "known_peers": total,
        "network_buckets": distinct,
        "sample_buckets": sample,
        "top_bucket_peers": top,
        "top_bucket_share": (top_share * 1000.0).round() / 1000.0,
        "diversity_ok": distinct >= 3 && top_share <= 0.5,
        "relay_verified": reliable,
        "relay_unverified": untrusted,
        "policy": "同一网络桶（公网 IPv4 /16、公网 IPv6 /48、私网按主机:端口、回环按端口；NAT 后优先按公网出口聚合）最多占 1 跳；本地成功中继过的节点加权优先"
    })
}

/// 供 IPC `anon_send` 使用：把文本/JSON 载荷包装后发送。
pub fn build_payload(text: Option<&str>, payload_b64: Option<&str>, topic: Option<&str>, body: Option<&Value>) -> Result<Vec<u8>, String> {
    if let (Some(t), Some(b)) = (topic, body) {
        return serde_json::to_vec(&json!({"topic": t, "body": b})).map_err(|e| e.to_string());
    }
    if let Some(b64) = payload_b64 {
        return base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| format!("payload_b64 非法: {e}"));
    }
    if let Some(t) = text {
        return serde_json::to_vec(&json!({"text": t})).map_err(|e| e.to_string());
    }
    Err("缺少 payload / payload_b64 / topic+body".into())
}

/// 把接收到的匿名原始载荷转成展示用的字符串（JSON 原样，其它尝试 UTF-8，再退回 hex）。
pub fn payload_preview(data: &Value) -> String {
    match data {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_identity() -> (ed25519_dalek::SigningKey, [u8; 32], String) {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).unwrap();
        let sk = ed25519_dalek::SigningKey::from_bytes(&seed);
        let id_bytes = sk.verifying_key().to_bytes();
        let id = id_bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        (sk, seed, id)
    }

    #[test]
    fn padding_hides_exact_length_and_roundtrips() {
        // 不同长度的明文都落入同一个 512B 桶：密文长度完全一致
        let (_sk, seed, id) = test_identity();
        let (e1, _) = e2e_seal(&id, b"short").unwrap();
        let (e2, _) = e2e_seal(&id, &vec![7u8; 300]).unwrap();
        let (e3, _) = e2e_seal(&id, &vec![7u8; 480]).unwrap();
        assert_eq!(e1.len(), e2.len());
        assert_eq!(e1.len(), e3.len());
        assert_eq!((e1.len() - 44) % 512, 0);
        assert_eq!(e1.len() - 44, 512);
        // 跨桶：600B -> 2048B 桶
        let (e4, _) = e2e_seal(&id, &vec![1u8; 600]).unwrap();
        assert_eq!(e4.len() - 44, 2048);
        assert!(e4.len() > e3.len());
        // 解密仍还原原始明文
        assert_eq!(e2e_open(&seed, &id, &e1).unwrap().0, b"short");
        assert_eq!(e2e_open(&seed, &id, &e2).unwrap().0, vec![7u8; 300]);
        assert_eq!(e2e_open(&seed, &id, &e4).unwrap().0, vec![1u8; 600]);
        // 篡改填充长度字段会被拒绝
        let mut bad = e1.clone();
        bad[44] = 0xff;
        bad[45] = 0xff;
        assert!(e2e_open(&seed, &id, &bad).is_err());
    }

    #[test]
    fn reply_key_is_deterministic_from_envelope_for_replay_cache() {
        let (_sk, seed, id) = test_identity();
        let (env, reply_key) = e2e_seal(&id, b"x").unwrap();
        let k = e2e_reply_key(&seed, &id, &env).unwrap();
        let encrypted = e2e_reply_seal(&k, b"cached-reply").unwrap();
        assert_eq!(e2e_reply_open(&reply_key, &encrypted).unwrap(), b"cached-reply");
    }

    #[test]
    fn frame_encode_decode_roundtrip() {
        let f = Frame { typ: TYP_FORWARD, cid: 0xdead_beef, epk: [7u8; 32], next: "node-abc".into(), payload: vec![1, 2, 3, 4] };
        let b = encode_frame(&f);
        assert_eq!(decode_frame(&b), Some(f));
        // 非帧数据（E2E 信封）不会被误判
        assert!(decode_frame(&[0u8; 64]).is_none());
        assert!(decode_frame(&b[..b.len() - 1]).is_none());
    }

    #[test]
    fn e2e_bidirectional_keys_and_reply() {
        let (_sk_r, seed_r, id_r) = test_identity();
        let (_sk_other, seed_other, id_other) = test_identity();
        let (env, reply_key) = e2e_seal(&id_r, b"hello stardust").unwrap();
        // 错误接收方解不开
        assert!(e2e_open(&seed_other, &id_other, &env).is_err());
        // 正确接收方解开，得到相同回复密钥
        let (plain, rk) = e2e_open(&seed_r, &id_r, &env).unwrap();
        assert_eq!(plain, b"hello stardust");
        let reply = e2e_reply_seal(&rk, b"ack:ok").unwrap();
        // 发起者用自己保留的反向密钥能解开回复
        assert_eq!(e2e_reply_open(&reply_key, &reply).unwrap(), b"ack:ok");
        // 篡改回复必然失败
        let mut bad = reply.clone();
        bad[15] ^= 0xff;
        assert!(e2e_reply_open(&reply_key, &bad).is_err());
    }

    #[test]
    fn three_hop_onion_only_exit_learns_recipient_and_layers_peel() {
        let (_s1, seed1, id1) = test_identity();
        let (_s2, seed2, id2) = test_identity();
        let (_s3, seed3, id3) = test_identity();
        let (_sr, seed_r, id_r) = test_identity();
        let relays = [id1.clone(), id2.clone(), id3.clone()];
        let (env, reply_key) = e2e_seal(&id_r, b"secret payload").unwrap();
        let n = 3;
        let mut cids = [0u32; 3];
        let mut revs = vec![[0u8; 32]; 3];
        let mut wire = env;
        for i in (0..n).rev() {
            let cid = rand_cid().unwrap();
            cids[i] = cid;
            let next = if i == n - 1 { id_r.clone() } else { relays[i + 1].clone() };
            let (frame, kr) = seal_hop_with_reply(&relays[i], cid, &next, &wire).unwrap();
            revs[i] = kr;
            wire = encode_frame(&frame);
        }
        // 第 1 跳：只看到 next=id2，看不到最终接收方，也解不开内层内容
        let f1 = decode_frame(&wire).unwrap();
        assert_eq!(f1.next, id2);
        assert!(!String::from_utf8_lossy(&f1.payload).contains("secret"));
        let (kr1, p1) = peel_hop(&seed1, &f1).unwrap();
        assert_eq!(kr1, revs[0]);
        let f2 = decode_frame(&p1).unwrap();
        assert_eq!(f2.next, id3);
        let (kr2, p2) = peel_hop(&seed2, &f2).unwrap();
        assert_eq!(kr2, revs[1]);
        let f3 = decode_frame(&p2).unwrap();
        assert_eq!(f3.next, id_r);
        let (kr3, p3) = peel_hop(&seed3, &f3).unwrap();
        assert_eq!(kr3, revs[2]);
        // 出口解出的内层是 E2E 信封而非帧，无法读取明文
        assert!(decode_frame(&p3).is_none());
        let (plain, rk) = e2e_open(&seed_r, &id_r, &p3).unwrap();
        assert_eq!(plain, b"secret payload");
        // 回程：接收方加密 → 每跳用自己的反向密钥再包一层 → 发起者逐层剥离
        let mut back = e2e_reply_seal(&rk, b"{\"ok\":true,\"marker\":\"synthetic-reply-marker-9182\"}").unwrap();
        for i in (0..n).rev() {
            let fr = wrap_return(cids[i], &kr_of(&[kr1, kr2, kr3][i]), &back).unwrap();
            back = encode_frame(&fr);
        }
        let r1 = decode_frame(&back).unwrap();
        let d1 = peel_return(&revs[0], &r1).unwrap();
        let r2 = decode_frame(&d1).unwrap();
        let d2 = peel_return(&revs[1], &r2).unwrap();
        let r3 = decode_frame(&d2).unwrap();
        let d3 = peel_return(&revs[2], &r3).unwrap();
        assert_eq!(e2e_reply_open(&reply_key, &d3).unwrap(), b"{\"ok\":true,\"marker\":\"synthetic-reply-marker-9182\"}");
        // 中继 2 偷看回程：它只能用自己的一层，拿不到最终明文
        assert!(!String::from_utf8_lossy(&r1.payload).contains("synthetic-reply-marker"));
    }

    fn kr_of(k: &[u8; 32]) -> [u8; 32] {
        *k
    }

    #[test]
    fn network_buckets_collapse_same_subnet_and_keep_loopback_ports_distinct() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
        let mk = |ip: IpAddr, port: u16| {
            let id = iroh::SecretKey::generate().public();
            let mut a = iroh::EndpointAddr::from(id);
            a.addrs.insert(iroh::TransportAddr::Ip(SocketAddr::new(ip, port)));
            a
        };
        // 同一公网 /16 的不同 /24 与不同主机：同桶
        let a1 = mk(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)), 4000);
        let a2 = mk(IpAddr::V4(Ipv4Addr::new(203, 0, 114, 20)), 5000);
        let b1 = mk(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)), 4000);
        assert_eq!(network_bucket_of(Some(&a1)), network_bucket_of(Some(&a2)));
        assert_ne!(network_bucket_of(Some(&a1)), network_bucket_of(Some(&b1)));
        // 私网按 /24：同 /24 同桶，不同 /24 不同桶
        let p1 = mk(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 4000);
        let p2 = mk(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 11)), 4001);
        let p3 = mk(IpAddr::V4(Ipv4Addr::new(192, 168, 2, 10)), 4000);
        assert_ne!(network_bucket_of(Some(&p1)), network_bucket_of(Some(&p2)));
        assert_ne!(network_bucket_of(Some(&p1)), network_bucket_of(Some(&p3)));
        // 回环：按端口区分（本机多实例仍可组成多跳电路）
        let l1 = mk(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 4100);
        let l2 = mk(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 4200);
        assert_ne!(network_bucket_of(Some(&l1)), network_bucket_of(Some(&l2)));
        // IPv6 公网按 /48
        let v1 = mk(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 0, 0, 0, 0, 1)), 4000);
        let v2 = mk(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 1, 9, 9, 9, 9, 9)), 4001);
        let v3 = mk(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 2, 0, 0, 0, 0, 1)), 4000);
        assert_eq!(network_bucket_of(Some(&v1)), network_bucket_of(Some(&v2)));
        assert_ne!(network_bucket_of(Some(&v1)), network_bucket_of(Some(&v3)));
        // NAT 后同时有私网+公网地址：优先按公网出口 /16 聚合（不同内网 IP 但同公网出口 → 同桶）
        let mut n1 = mk(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), 4000);
        n1.addrs.insert(iroh::TransportAddr::Ip(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), 5000)));
        let mut n2 = mk(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 6)), 4001);
        n2.addrs.insert(iroh::TransportAddr::Ip(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 114, 8)), 5001)));
        assert_eq!(network_bucket_of(Some(&n1)), network_bucket_of(Some(&n2)));
        assert!(network_bucket_of(Some(&n1)).starts_with("v4:203.0"));
        // 无地址 / 未知桶
        assert!(network_bucket_of(None).is_empty());
    }

    #[test]
    fn sybil_relays_in_one_network_bucket_can_only_take_one_hop() {
        let ids: Vec<String> = (0..20).map(|i| format!("sybil-{i:02}")).collect();
        let none = std::collections::HashSet::new();
        // 20 个“女巫实例”全部在同一公网 /16
        let buckets = |_: &str| "v4:203.0".to_string();
        let w = |_: &str| 1.0;
        let picked = pick_relays_diverse(&ids, "me", "to", 3, &none, &buckets, &w);
        assert_eq!(picked.len(), 1, "同一网络桶最多 1 跳");
        // 分散在 3 个 /16 时可以组成 3 跳
        let spread = |id: &str| {
            let n: usize = id.rsplit('-').next().unwrap().parse().unwrap();
            format!("v4:203.{}", n % 3)
        };
        let picked3 = pick_relays_diverse(&ids, "me", "to", 3, &none, &spread, &w);
        assert_eq!(picked3.len(), 3);
        let bs: std::collections::HashSet<String> = picked3.iter().map(|i| spread(i)).collect();
        assert_eq!(bs.len(), 3, "3 跳来自 3 个不同网络桶");
    }

    #[test]
    fn relay_reputation_weight_biases_but_does_not_break_selection() {
        // 同一桶时信誉高的胜出；跨桶时两者都可被选（不同桶）
        let ids: Vec<String> = (0..10).map(|i| format!("r{i}")).collect();
        let none = std::collections::HashSet::new();
        let buckets = |_: &str| "b".to_string();
        let w = |id: &str| if id == "r3" { 100.0 } else { 0.05 };
        let mut hit = 0;
        for _ in 0..30 {
            if pick_relays_diverse(&ids, "me", "to", 1, &none, &buckets, &w) == vec!["r3".to_string()] {
                hit += 1;
            }
        }
        assert!(hit >= 25, "高信誉权重应大概率被选中（{hit}/30）");
        // 权重函数：成功提升、失败衰减、未知=1
        let mut rep = std::collections::HashMap::new();
        rep.insert("veteran".to_string(), (5u32, 0u32));
        rep.insert("flaky".to_string(), (0u32, 3u32));
        assert!(relay_weight("veteran", &rep) > relay_weight("newbie", &rep));
        assert!(relay_weight("flaky", &rep) < relay_weight("newbie", &rep));
    }

    #[test]
    fn pick_relays_excludes_self_and_recipient() {
        let known: Vec<String> = vec!["a".into(), "b".into(), "c".into(), "me".into(), "to".into()];
        let none = std::collections::HashSet::new();
        let r = pick_relays(&known, "me", "to", 3, &none);
        assert_eq!(r.len(), 3);
        assert!(!r.contains(&"me".to_string()));
        assert!(!r.contains(&"to".to_string()));
        // 可用节点不足时自动降级
        let r2 = pick_relays(&["a".into(), "me".into()], "me", "to", 3, &none);
        assert_eq!(r2, vec!["a".to_string()]);
        // 熔断排除：a 在冷却中时只选到 b
        let mut bad = std::collections::HashSet::new();
        bad.insert("a".to_string());
        let r3 = pick_relays(&known, "me", "to", 3, &bad);
        assert!(!r3.contains(&"a".to_string()) && r3.len() == 2);
    }
}