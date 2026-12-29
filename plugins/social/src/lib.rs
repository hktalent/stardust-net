//! 星尘之网子程序：高匿名社交（一期）。
//!
//! 能力：
//! - 无需注册：随机昵称、可设性别、可配置头像（头像经 blob 存储在节点间按需同步）；
//! - 频道（聊天室）：可公开（频道名即 topic，可被检索发现）或匿名（频道名不广播，凭邀请令牌加入）；
//! - 聊天消息经 gossip 广播，带应用层 Ed25519 验签；图片 / 视频 / 一般文件走 iroh-blobs，按需下载；
//! - 可配置发现规则（人名 / 频道名关键词）与接收类型（图片 / 视频 / 文件）；
//! - 频道由创建者（群主）本机创建，只要创建者在线，即使没有任何其他成员加入也长期保留、持续广播；只有非本机创建的频道在其他成员全部下线超过宽限期后才自动清理，手工删除随时可用。
//!
//! 本子程序不链接任何网络库，所有网络/存储能力通过主程序宿主回调与 effect 完成。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use stardust_sdk::*;
use std::collections::BTreeMap;

pub const DOMAIN_CHANNEL: &str = "social.channel.v1";
pub const DOMAIN_CHANNEL_ANON: &str = "social.channel.anon.v1";
pub const DOMAIN_DISCOVER: &str = "social.discover.v1";
pub const DOMAIN_PSEUDONYM: &str = "social.pseudonym.v1";

/// 频道内成员心跳/公告间隔（秒，tick 数）。
const HI_INTERVAL_TICKS: u64 = 12;
/// 成员超过该时长无任何消息即视为下线。
const MEMBER_TTL_MS: u64 = 45_000;
/// 其他成员全部下线后，频道保留的宽限期；超过则自动删除频道。
const CHANNEL_GRACE_MS: u64 = 60_000;
/// 公开频道缓存的保留时长（15 分钟无刷新才过期；优质节点据此向新上线节点推送）。
const CHANNEL_CACHE_MS: u64 = 15 * 60_000;
/// 单次缓存推送/交换最多携带的频道数。
const CACHE_PUSH_MAX: usize = 32;
/// 本地最多缓存的公开频道数。
const MAX_CACHED_CHANNELS: usize = 200;
/// 同一节点两次缓存推送的最小间隔（毫秒）。
const CACHE_PUSH_THROTTLE_MS: u64 = 120_000;
/// 主动请求频道缓存的最小间隔（毫秒）。
const CACHE_REQ_THROTTLE_MS: u64 = 45_000;
/// 每个频道本地保留的消息条数。
const MAX_MESSAGES_PER_CHANNEL: usize = 500;

// ---------------------------------------------------------------------------
// 数据模型
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    /// 随机昵称（无需注册）；用户可改。
    pub nickname: String,
    /// 性别：m 男 / f 女 / o 其他 / n 保密
    pub gender: String,
    /// 头像本地文件路径（可选）
    #[serde(default)]
    pub avatar: Option<String>,
    /// 头像 BLAKE3 哈希（hex），用于在节点间按需拉取
    #[serde(default)]
    pub avatar_hash: Option<String>,
    /// 发现规则：匹配人名或频道名的若干关键词（为空表示不过滤）
    #[serde(default)]
    pub discover_rules: Vec<String>,
    /// 接收文件落盘目录（为空则使用 <storage_dir>/received）
    #[serde(default)]
    pub download_dir: Option<String>,
    /// 消息自动删除倒计时（秒，从本机收到消息开始计时）；0 表示关闭。默认 60 秒。
    #[serde(default = "default_auto_delete_secs")]
    pub auto_delete_secs: u64,
    #[serde(default)]
    pub updated_ms: u64,
}

/// 默认消息保留时长：60 秒。
pub fn default_auto_delete_secs() -> u64 {
    60
}

/// 解析 `--auto-delete` 的值：off/none/false/no/0/关闭 → 0（关闭）；否则 1~86400 秒。
pub fn parse_auto_delete(v: &str) -> Result<u64, String> {
    let s = v.trim().to_ascii_lowercase();
    if matches!(s.as_str(), "off" | "none" | "false" | "no" | "0" | "关闭") {
        return Ok(0);
    }
    let n: u64 = s.parse().map_err(|_| "--auto-delete 需要秒数（1~86400）或 off".to_string())?;
    if !(1..=86400).contains(&n) {
        return Err("自动删除秒数需在 1~86400 之间，或 off 关闭".into());
    }
    Ok(n)
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            nickname: String::new(),
            gender: "n".into(),
            avatar: None,
            avatar_hash: None,
            discover_rules: Vec::new(),
            download_dir: None,
            auto_delete_secs: default_auto_delete_secs(),
            updated_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReceiveFilter {
    pub image: bool,
    pub video: bool,
    pub file: bool,
    /// 语音/音频附件（旧版 profile 文件没有该字段时默认允许接收）
    #[serde(default = "default_true")]
    pub audio: bool,
}

fn default_true() -> bool {
    true
}

impl Default for ReceiveFilter {
    fn default() -> Self {
        ReceiveFilter { image: true, video: true, file: true, audio: true }
    }
}

impl ReceiveFilter {
    fn allows(&self, kind: &str) -> bool {
        match kind {
            "image" => self.image,
            "video" => self.video,
            "audio" => self.audio,
            _ => self.file,
        }
    }
    fn from_csv(s: &str) -> Result<ReceiveFilter, String> {
        let mut f = ReceiveFilter { image: false, video: false, file: false, audio: false };
        for part in s.split(',').map(|x| x.trim().to_ascii_lowercase()).filter(|x| !x.is_empty()) {
            match part.as_str() {
                "image" | "img" | "图片" => f.image = true,
                "video" | "视频" => f.video = true,
                "audio" | "voice" | "语音" | "音频" => f.audio = true,
                "file" | "files" | "文件" => f.file = true,
                "all" | "全部" => f = ReceiveFilter::default(),
                "none" | "无" => {}
                other => return Err(format!("未知接收类型: {other}（可用: image,video,audio,file,all,none）")),
            }
        }
        Ok(f)
    }
    fn to_vec(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.image {
            v.push("image");
        }
        if self.video {
            v.push("video");
        }
        if self.audio {
            v.push("audio");
        }
        if self.file {
            v.push("file");
        }
        v
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Channel {
    /// 本地标签（聊天室名；匿名频道不对外广播该名称）
    pub name: String,
    /// gossip topic（hex 64）
    pub topic: String,
    /// 是否公开频道（名称/topic 可被发现）
    pub public: bool,
    /// 是否匿名频道
    pub anon: bool,
    /// 是否本机创建
    #[serde(default)]
    pub creator: bool,
    /// 匿名频道邀请令牌（仅本地保存）
    #[serde(default)]
    pub token: Option<String>,
    /// 公开频道简介
    #[serde(default)]
    pub desc: String,
    /// 接收类型过滤
    #[serde(default)]
    pub receive: ReceiveFilter,
    pub joined_ms: u64,
    /// 在线成员（运行时内存态，不持久化）：node_id -> Member
    #[serde(skip)]
    pub members: BTreeMap<String, Member>,
    /// 观察到"其他成员全部下线"的起始时刻
    #[serde(skip)]
    pub alone_since_ms: u64,
    /// 频道日志游标（已同步到的最新消息 ts_ms / id）；用于增量历史同步，避免每次重复拉取旧消息。
    #[serde(default)]
    pub cursor_ts: u64,
    #[serde(default)]
    pub cursor_id: String,
    /// 群主设备号（创建者节点 ID）。空表示旧数据（开放频道）。
    #[serde(default)]
    pub owner_id: String,
    /// 企业模式：加入需要群主/管理员审批。
    #[serde(default)]
    pub approval: bool,
    /// 公告模式：仅群主/管理员可发言（只读频道）。
    #[serde(default)]
    pub readonly: bool,
    /// 持久化成员名册（含角色与审批状态）。
    #[serde(default)]
    pub roster: Vec<RosterEntry>,
    /// 黑名单（被移出的设备号，重新申请入群会被拒绝）。
    #[serde(default)]
    pub banned: Vec<String>,
    /// 本机为加入方时：已提交加入申请、等待群主/管理员审批（通过前不接收/不发言）。
    #[serde(default)]
    pub pending_join: bool,
}

/// 成员名册条目：角色 owner/admin/member，状态 approved/pending/rejected。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RosterEntry {
    pub node_id: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default = "default_status")]
    pub status: String,
    #[serde(default)]
    pub added_ms: u64,
    #[serde(default)]
    pub updated_ms: u64,
}
fn default_role() -> String { "member".to_string() }
fn default_status() -> String { "approved".to_string() }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Member {
    pub node_id: String,
    pub nickname: String,
    pub gender: String,
    #[serde(default)]
    pub avatar_hash: Option<String>,
    pub last_seen_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub hash: String,
    pub name: String,
    #[serde(default)]
    pub mime: String,
    #[serde(default)]
    pub size: u64,
    /// image / video / file
    pub kind: String,
    /// 收到并落盘后的本地路径
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    /// 全局唯一消息 ID（用于 ACK / 重试 / 去重 / 历史同步）；旧数据为空时按 legacy 规则生成。
    #[serde(default)]
    pub id: String,
    pub ts_ms: u64,
    pub from: String,
    pub nickname: String,
    #[serde(default)]
    pub mine: bool,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    /// 本机收到（或本机发出）该消息的时刻（毫秒）；自动删除倒计时从这里开始，0 表示旧数据（回退到 ts_ms）。
    #[serde(default)]
    pub received_ms: u64,
    /// 发出该消息的浏览器/客户端会话 id（仅本机发出时填写）。同一节点被多个浏览器共用（局域网/Demo 单实例多用户）时，
    /// 界面据此区分"本浏览器发出的"与"同一节点其他浏览器发出的"，从而正确左右分列。
    #[serde(default)]
    pub client_id: String,
}

/// 待确认消息（可靠消息层 outbox）：持久化保存，收到任一成员 ACK 后移除；超时/超过重试次数标记未送达。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxEntry {
    pub id: String,
    pub channel: String,
    pub topic: String,
    pub body: Value,
    pub created_ms: u64,
    pub last_send_ms: u64,
    pub attempts: u32,
    /// 状态机：pending（Gossip 重试中）→ mailbox（已转入优质节点加密信箱离线投递）→ 确认后移出；
    /// 无法投递时保留为 failed 供排查/重发。
    #[serde(default = "default_outbox_state")]
    pub state: String,
    #[serde(default)]
    pub acked_ms: u64,
    #[serde(default)]
    pub via: String,
    #[serde(default)]
    pub last_error: String,
}
fn default_outbox_state() -> String { "pending".to_string() }

/// 可靠消息层 SLA 统计（持久化到 kv `reliable_stats`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReliableStats {
    pub sent_total: u64,
    pub acked_total: u64,
    pub acked_gossip: u64,
    pub acked_mailbox: u64,
    pub failed_total: u64,
    pub mailbox_queued: u64,
    pub retries_total: u64,
    pub latency_sum_ms: u64,
    pub latency_max_ms: u64,
}

/// 历史同步单条消息（gossip JSON）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryItem {
    #[serde(default)]
    pub id: String,
    pub ts: u64,
    pub from: String,
    #[serde(default)]
    pub nick: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub att: Vec<Attachment>,
    /// 是否为历史补发（避免界面重复播放新消息提示音）。
    #[serde(default)]
    pub history: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredChannel {
    pub name: String,
    pub topic: String,
    pub owner_nick: String,
    #[serde(default)]
    pub desc: String,
    #[serde(default)]
    pub members: u64,
    pub last_seen_ms: u64,
    /// 公开频道公告的企业属性（加入需审批 / 公告只读），供加入前预判。
    #[serde(default)]
    pub approval: bool,
    #[serde(default)]
    pub readonly: bool,
}

// ---------------------------------------------------------------------------
// 纯函数助手（可单测）
// ---------------------------------------------------------------------------

/// 校验公开频道名：1~32 个字符，中文/字母/数字/`-`/`_`，不能以 `-` 开头。
pub fn valid_channel_name(name: &str) -> Result<(), String> {
    let n = name.chars().count();
    if n == 0 || n > 32 {
        return Err("频道名长度需为 1~32 个字符".into());
    }
    if name.starts_with('-') || name.starts_with('.') {
        return Err("频道名不能以 - 或 . 开头".into());
    }
    for c in name.chars() {
        let ok = c.is_alphanumeric() || c == '-' || c == '_' || ('\u{4e00}'..='\u{9fff}').contains(&c);
        if !ok || c.is_whitespace() {
            return Err(format!("频道名含非法字符: {c:?}（只允许中文、字母、数字、-、_）"));
        }
    }
    Ok(())
}

/// 匿名频道令牌校验：16~128 位 hex。
pub fn valid_token(tok: &str) -> bool {
    (16..=128).contains(&tok.len()) && tok.chars().all(|c| c.is_ascii_hexdigit())
}

/// 按扩展名判断附件类型：image / video / file。
pub fn kind_from_name(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "heic" | "heif" | "svg" | "avif" => "image",
        "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" | "flv" | "wmv" | "ts" => "video",
        "mp3" | "wav" | "m4a" | "aac" | "ogg" | "oga" | "opus" | "flac" | "weba" | "amr" | "aif" | "aiff" | "caf" => "audio",
        _ => "file",
    }
}

/// 附件 MIME 推测（仅用于展示）。
pub fn mime_from_name(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "weba" => "audio/webm",
        "flac" => "audio/flac",
        "aif" | "aiff" => "audio/aiff",
        "pdf" => "application/pdf",
        "txt" | "md" | "log" => "text/plain",
        "zip" => "application/zip",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

/// 清洗收到的文件名：去掉路径、控制字符，限制长度，杜绝路径穿越。
pub fn sanitize_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|' | '/' | '\\'))
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').trim();
    let mut out: String = trimmed.chars().take(120).collect();
    if out.is_empty() {
        out = "file.bin".into();
    }
    out
}

/// 匿名频道内使用的化名：由 topic 与 node_id 派生，不暴露真实昵称。
pub fn pseudonym(host: &Host, topic: &str, node_id: &str) -> String {
    let h = host.topic(DOMAIN_PSEUDONYM, &[topic, node_id]);
    format!("匿·{}", h.chars().take(8).collect::<String>())
}

/// 发现规则匹配：任一规则是频道名/昵称/简介的子串（忽略大小写）即命中；无规则时全部命中。
pub fn matches_rules(rules: &[String], name: &str, nick: &str, desc: &str) -> bool {
    if rules.is_empty() {
        return true;
    }
    let hay = format!("{}\n{}\n{}", name, nick, desc).to_lowercase();
    rules.iter().map(|r| r.trim().to_lowercase()).filter(|r| !r.is_empty()).any(|r| hay.contains(&r))
}

/// 判断同一频道里是否已有同一条消息（发送者 + 发送时间戳 + 文本）。
/// 用于 gossip 重传/多路径投递以及本机回环回显时去重，避免同一条消息被重复记账。
pub fn is_duplicate_message(list: &[Message], from: &str, ts_ms: u64, text: &str) -> bool {
    list.iter().any(|m| m.from == from && m.ts_ms == ts_ms && m.text == text)
}

/// 可靠去重：优先按消息 ID 判断；旧消息没有 ID 时退回 (from, ts, text) 三元组。
pub fn has_message(list: &[Message], id: &str, from: &str, ts_ms: u64, text: &str) -> bool {
    if !id.is_empty() && list.iter().any(|m| m.id == id) {
        return true;
    }
    is_duplicate_message(list, from, ts_ms, text)
}

/// 去重消息列表（保留首次出现的顺序），用于加载历史数据时清理旧的重复条目。
pub fn dedup_messages(list: &mut Vec<Message>) {
    let mut seen: std::collections::HashSet<(String, u64, String)> = std::collections::HashSet::new();
    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    list.retain(|m| {
        let id_ok = m.id.is_empty() || seen_ids.insert(m.id.clone());
        id_ok && seen.insert((m.from.clone(), m.ts_ms, m.text.clone()))
    });
}

/// 把消息列表裁剪到上限（保留最新）。
pub fn trim_messages(v: &mut Vec<Message>) {
    if v.len() > MAX_MESSAGES_PER_CHANNEL {
        let drop = v.len() - MAX_MESSAGES_PER_CHANNEL;
        v.drain(0..drop);
    }
}

// ---------------------------------------------------------------------------
// 插件
// ---------------------------------------------------------------------------

/// 匿名投递消息使用的占位来源标识（不对应任何真实节点）。
const ANON_FROM: &str = "anonymous";

struct SocialPlugin {
    host: Host,
    profile: Profile,
    channels: Vec<Channel>,
    messages: BTreeMap<String, Vec<Message>>,
    discovered: BTreeMap<String, DiscoveredChannel>,
    discovery_topic: String,
    tick: u64,
    /// 待上传的附件：req_id -> (channel, attachment 元数据, caption)
    pending_uploads: BTreeMap<String, (String, Attachment, String, String)>,
    /// 待下载（接收）的附件：req_id -> (channel, attachment, from)
    pending_downloads: BTreeMap<String, (String, Attachment, String)>,
    /// 头像下载中：req_id -> hash
    pending_avatars: BTreeMap<String, String>,
    /// 最近一次回复 hi 的时间：node_id -> ms（防止 hi 风暴）
    hi_replied: BTreeMap<String, u64>,
    /// 已向哪些节点推送过频道缓存：node_id -> ms（节流）
    cache_pushed_ms: BTreeMap<String, u64>,
    /// 最近一次主动请求频道缓存的时间
    cache_req_ms: u64,
    /// 已回复过的 cache 交换 nonce（防环，最多保留 256 条）
    cache_reply_nonces: Vec<String>,
    /// 可靠消息层：待 ACK 的消息队列（持久化在 kv `outbox`）。
    outbox: BTreeMap<String, OutboxEntry>,
    /// 历史同步回复节流：node_id -> 上次回复时间（ms）。
    hist_reply_ms: BTreeMap<String, u64>,
    /// 频道历史同步重试截止时间：channel name -> ms（新加入/重启后 20 秒内周期重发 hist_req，直到收到历史或见到成员）。
    hist_req_until: BTreeMap<String, u64>,
    /// 离线信箱：尚未加入的频道收到的离线消息，待加入频道后补投（持久化 kv `mailbox_deferred`）。
    mailbox_deferred: BTreeMap<String, Vec<Value>>,
    /// 可靠消息层 SLA 统计。
    rel_stats: ReliableStats,
    /// 上一次轮询加密信箱的时间。
    mailbox_poll_ms: u64,
}

impl SocialPlugin {
    fn node_id(&self) -> String {
        self.host.node_info().get("node_id").and_then(Value::as_str).unwrap_or("").to_string()
    }

    fn save_profile(&self) {
        self.host.kv_set("profile", &json!(self.profile));
    }

    fn save_channels(&self) {
        self.host.kv_set("channels", &json!(self.channels));
    }

    fn save_messages(&self) {
        self.host.kv_set("messages", &json!(self.messages));
    }

    fn set_download_dir(&self) -> String {
        match &self.profile.download_dir {
            Some(d) if !d.trim().is_empty() => d.clone(),
            _ => format!("{}/received", self.host.storage_dir()),
        }
    }

    fn find_channel(&self, name: &str) -> Option<&Channel> {
        self.channels.iter().find(|c| c.name == name)
    }

    fn find_channel_by_topic(&self, topic: &str) -> Option<&Channel> {
        self.channels.iter().find(|c| c.topic == topic)
    }

    fn channel_label_for(&self, ch: &str, anon: bool, token: Option<&str>) -> String {
        if !anon {
            return ch.to_string();
        }
        if !ch.is_empty() {
            return ch.to_string();
        }
        match token {
            Some(t) => format!("anon-{}", &t.chars().take(8).collect::<String>()),
            None => "anon".to_string(),
        }
    }

    fn topic_for(&self, name: &str, anon: bool, token: Option<&str>) -> String {
        if anon {
            let t = token.unwrap_or("");
            self.host.topic(DOMAIN_CHANNEL_ANON, &[t])
        } else {
            self.host.topic(DOMAIN_CHANNEL, &[name])
        }
    }

    fn display_nick(&self, ch: &Channel) -> String {
        if ch.anon {
            pseudonym(&self.host, &ch.topic, &self.node_id())
        } else {
            self.profile.nickname.clone()
        }
    }

    fn push_message(&mut self, channel: &str, mut msg: Message) {
        if msg.received_ms == 0 {
            msg.received_ms = self.host.now_ms();
        }
        // 幂等：消息 ID 相同，或同一 (from, ts_ms, text) 只保留一条（本机回显、gossip 重传、历史补发等都不会重复入列）
        if has_message(self.messages.get(channel).map(|v| v.as_slice()).unwrap_or(&[]), &msg.id, &msg.from, msg.ts_ms, &msg.text) {
            return;
        }
        let stored = msg.clone();
        let list = self.messages.entry(channel.to_string()).or_default();
        list.push(msg);
        trim_messages(list);
        // 写入核心消息库（JSONL 持久化 + 多端同步队列）
        let _ = self.host.call(json!({"op": "msg_append", "channel": channel, "msg": stored}));
        self.save_messages();
    }

    /// 本节点是否优质节点（由主程序 quality_self 判定）。
    fn is_quality(&self) -> bool {
        self.host.quality_self().get("is_quality").and_then(Value::as_bool).unwrap_or(false)
    }

    /// 持久化公开频道缓存（供重启后继续作为优质节点推送）。
    fn save_channel_cache(&self) {
        let list: Vec<&DiscoveredChannel> = self.discovered.values().collect();
        self.host.kv_set("chan_cache", &json!(list));
    }

    /// 取最近活跃的公开频道缓存（最多 `max` 条），转成 gossip 线上格式。
    fn cache_entries(&self, max: usize) -> Vec<Value> {
        let now = self.host.now_ms();
        let mut items: Vec<&DiscoveredChannel> = self.discovered.values().filter(|d| now.saturating_sub(d.last_seen_ms) < CHANNEL_CACHE_MS).collect();
        items.sort_by(|a, b| b.last_seen_ms.cmp(&a.last_seen_ms));
        items
            .into_iter()
            .take(max.min(CACHE_PUSH_MAX))
            .map(|d| json!({
                "name": d.name,
                "topic": d.topic,
                "nick": d.owner_nick,
                "desc": d.desc,
                "members": d.members,
                "approval": d.approval,
                "readonly": d.readonly,
                "ts": d.last_seen_ms,
            }))
            .collect()
    }

    /// 合并一条外部缓存频道（严格校验：频道名合法 + topic 必须等于公开频道派生规则）。
    /// 返回 true 表示新加入或信息更新。
    fn merge_cache_entry(&mut self, from: &str, v: &Value) -> bool {
        let (Some(name), Some(topic)) = (v.get("name").and_then(Value::as_str), v.get("topic").and_then(Value::as_str)) else { return false };
        if valid_channel_name(name).is_err() || topic.len() != 64 {
            return false;
        }
        if self.topic_for(name, false, None) != topic {
            return false;
        }
        let owner = v.get("nick").and_then(Value::as_str).unwrap_or("");
        let owner_nick = if owner.is_empty() { format!("节点 {}", &from.chars().take(8).collect::<String>()) } else { owner.to_string() };
        let desc = v.get("desc").and_then(Value::as_str).unwrap_or("").chars().take(200).collect::<String>();
        let members = v.get("members").and_then(Value::as_u64).unwrap_or(0);
        let approval = v.get("approval").and_then(Value::as_bool).unwrap_or(false);
        let readonly = v.get("readonly").and_then(Value::as_bool).unwrap_or(false);
        let now = self.host.now_ms();
        let prev = self.discovered.get(topic);
        let changed = match prev {
            Some(d) => d.desc != desc || d.members != members || d.owner_nick != owner_nick || d.approval != approval || d.readonly != readonly || now.saturating_sub(d.last_seen_ms) > 10_000,
            None => true,
        };
        if !changed {
            return false;
        }
        self.discovered.insert(
            topic.to_string(),
            DiscoveredChannel { name: name.to_string(), topic: topic.to_string(), owner_nick, desc, members, last_seen_ms: now, approval, readonly },
        );
        self.trim_channel_cache();
        true
    }

    fn trim_channel_cache(&mut self) {
        if self.discovered.len() <= MAX_CACHED_CHANNELS {
            return;
        }
        let now = self.host.now_ms();
        let mut keys: Vec<(u64, String)> = self.discovered.iter().map(|(k, d)| (d.last_seen_ms, k.clone())).collect();
        keys.sort_by(|a, b| a.0.cmp(&b.0));
        let drop_n = self.discovered.len() - MAX_CACHED_CHANNELS;
        for (_, k) in keys.into_iter().take(drop_n) {
            if now >= 0 {
                self.discovered.remove(&k);
            }
        }
    }

    /// 向指定节点推送本机缓存的公开频道（优质节点职责：新节点上线即推送）。
    fn push_channel_cache(&self, cx: &mut Ctx, to: &str, nonce: &str, no_reply: bool) {
        cx.effect(eff_gossip_send(
            &self.discovery_topic,
            json!({
                "t": "cache",
                "to": to,
                "nonce": nonce,
                "no_reply": no_reply,
                "chans": self.cache_entries(CACHE_PUSH_MAX),
                "ts": self.host.now_ms(),
            }),
        ));
    }

    /// 广播频道缓存请求（新上线节点向优质节点拉取缓存；也用于周期刷新）。
    fn request_channel_cache(&mut self, cx: &mut Ctx, force: bool) {
        let now = self.host.now_ms();
        if !force && now.saturating_sub(self.cache_req_ms) < CACHE_REQ_THROTTLE_MS {
            return;
        }
        self.cache_req_ms = now;
        let nonce = self.host.random_hex(8);
        cx.effect(eff_gossip_send(&self.discovery_topic, json!({"t": "cache_req", "nonce": nonce})));
    }

    fn announce_channel_discovery(&self, cx: &mut Ctx, ch: &Channel) {
        if !ch.public {
            return;
        }
        cx.effect(eff_gossip_send(
            &self.discovery_topic,
            json!({
                "t": "chan",
                "name": ch.name,
                "topic": ch.topic,
                "nick": self.profile.nickname,
                "desc": ch.desc,
                "members": ch.members.len() as u64 + 1,
                "approval": ch.approval,
                "readonly": ch.readonly,
                "owner": ch.owner_id,
                "ts": self.host.now_ms(),
            }),
        ));
    }

    /// 在当前频道广播自己的存在（昵称 / 性别 / 头像哈希）。匿名频道不暴露真实昵称。
    fn send_hi(&self, cx: &mut Ctx, ch: &Channel, reply: bool) {
        let mut body = json!({
            "t": "hi",
            "ch": if ch.anon { "" } else { ch.name.as_str() },
            "nick": self.display_nick(ch),
            "gender": if ch.anon { "n" } else { self.profile.gender.as_str() },
            "ts": self.host.now_ms(),
        });
        if !ch.anon {
            if let Some(h) = &self.profile.avatar_hash {
                body["avatar"] = json!(h);
            }
        }
        if reply {
            body["re"] = json!(1);
        }
        cx.effect(eff_gossip_send(&ch.topic, body));
    }

    // -----------------------------------------------------------------------
    // 企业级：角色 / 成员名册 / 审批辅助
    // -----------------------------------------------------------------------
    fn audit(&self, action: &str, target: &str, detail: Value, ok: bool) {
        let _ = self.host.call(json!({"op": "audit_log", "action": action, "target": target, "ok": ok, "detail": detail}));
    }

    /// 我在该频道的角色：owner / admin / member / guest（尚未通过审批）。
    fn my_role(&self, ch: &Channel) -> String {
        let me = self.node_id();
        if ch.creator || (!ch.owner_id.is_empty() && ch.owner_id == me) {
            return "owner".into();
        }
        if let Some(r) = ch.roster.iter().find(|r| r.node_id == me && r.status == "approved") {
            return if r.role == "admin" { "admin".into() } else { "member".into() };
        }
        if !ch.approval && !ch.readonly && ch.roster.is_empty() {
            return "member".into();
        }
        "guest".into()
    }

    fn is_manager(&self, ch: &Channel) -> bool {
        matches!(self.my_role(ch).as_str(), "owner" | "admin")
    }

    /// 频道是否处于企业托管模式（有群主 / 需审批 / 只读 / 非空名册）。
    fn managed(ch: &Channel) -> bool {
        ch.approval || ch.readonly || !ch.owner_id.is_empty() || !ch.roster.is_empty()
    }

    /// 某节点是否为频道管理者（群主或管理员）。
    fn sender_is_manager(ch: &Channel, from: &str) -> bool {
        if !ch.owner_id.is_empty() && ch.owner_id == from {
            return true;
        }
        ch.roster.iter().any(|r| r.node_id == from && r.status == "approved" && (r.role == "owner" || r.role == "admin"))
    }

    /// 某节点是否可参与频道（接收/请求历史/握手）：黑名单拒绝；需审批频道须在名册已批准；
    /// 未开启审批的频道（含只读公告频道）任何未被拉黑节点都可加入并阅读。
    fn can_participate(ch: &Channel, from: &str) -> bool {
        if ch.banned.iter().any(|b| b == from) {
            return false;
        }
        if !ch.approval {
            return true;
        }
        (!ch.owner_id.is_empty() && ch.owner_id == from)
            || ch.roster.iter().any(|r| r.node_id == from && r.status == "approved")
    }

    /// 校验某节点能否在当前频道发言（黑名单、审批、只读公告模式）。
    fn sender_allowed(ch: &Channel, from: &str) -> bool {
        if !Self::can_participate(ch, from) {
            return false;
        }
        if ch.readonly {
            return Self::sender_is_manager(ch, from);
        }
        true
    }

    fn roster_upsert(ch: &mut Channel, node_id: &str, nickname: &str, role: &str, status: &str, now: u64) {
        if let Some(r) = ch.roster.iter_mut().find(|r| r.node_id == node_id) {
            if !nickname.is_empty() {
                r.nickname = nickname.chars().take(48).collect();
            }
            r.role = role.to_string();
            r.status = status.to_string();
            r.updated_ms = now;
        } else {
            ch.roster.push(RosterEntry {
                node_id: node_id.to_string(),
                nickname: nickname.chars().take(48).collect(),
                role: role.to_string(),
                status: status.to_string(),
                added_ms: now,
                updated_ms: now,
            });
        }
    }

    fn roster_view(ch: &Channel, me: &str) -> Value {
        let items: Vec<Value> = ch
            .roster
            .iter()
            .map(|r| {
                json!({
                    "node_id": r.node_id,
                    "nickname": if r.node_id == me { format!("{}（我）", r.nickname) } else { r.nickname.clone() },
                    "role": r.role,
                    "status": r.status,
                    "online": r.node_id == me || ch.members.contains_key(&r.node_id),
                    "added_ms": r.added_ms,
                    "updated_ms": r.updated_ms,
                    "self": r.node_id == me,
                })
            })
            .collect();
        json!(items)
    }

    /// 广播当前名册（仅群主/管理员调用）。
    fn broadcast_roster(&self, cx: &mut Ctx, ch: &Channel) {
        cx.effect(eff_gossip_send(
            &ch.topic,
            json!({
                "t": "roster",
                "ch": Self::wire_ch(ch),
                "owner": ch.owner_id,
                "approval": ch.approval,
                "readonly": ch.readonly,
                "members": ch.roster,
                "banned": ch.banned,
                "ts": self.host.now_ms(),
            }),
        ));
    }

    fn send_join_request(&self, cx: &mut Ctx, ch: &Channel) {
        let mut body = json!({
            "t": "join_req",
            "ch": Self::wire_ch(ch),
            "nick": self.display_nick(ch),
            "gender": if ch.anon { "n" } else { self.profile.gender.as_str() },
            "ts": self.host.now_ms(),
        });
        if !ch.anon {
            if let Some(h) = &self.profile.avatar_hash {
                body["avatar"] = json!(h);
            }
        }
        cx.effect(eff_gossip_send(&ch.topic, body));
    }

    fn send_join_decision(&self, cx: &mut Ctx, ch: &Channel, to: &str, allow: bool, reason: &str) {
        cx.effect(eff_gossip_send(
            &ch.topic,
            json!({
                "t": "join_decision",
                "ch": Self::wire_ch(ch),
                "to": to,
                "allow": allow,
                "reason": reason,
                "ts": self.host.now_ms(),
            }),
        ));
    }

    fn members_view(ch: &Channel, me: &str) -> Value {
        let mut members: Vec<Value> = ch.members.values().map(|m| json!({"node_id": m.node_id, "nickname": m.nickname, "gender": m.gender, "last_seen_ms": m.last_seen_ms})).collect();
        members.push(json!({"node_id": me, "nickname": "(我)", "self": true}));
        json!(members)
    }

    // -----------------------------------------------------------------------
    // 命令实现
    // -----------------------------------------------------------------------

    fn cmd_whoami(&self) -> Value {
        let ni = self.host.node_info();
        json!({
            "node_id": ni.get("node_id").cloned().unwrap_or(Value::Null),
            "profile": self.profile,
            "download_dir": self.set_download_dir(),
            "channels": self.channels.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
            "note": "无需注册：节点身份即身份，随机昵称可随时修改。",
        })
    }

    fn cmd_profile(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        if args.is_empty() || args[0] == "show" {
            return Ok(json!({"profile": self.profile}));
        }
        if args[0] != "set" {
            return Err("用法: social profile show | social profile set [--nick 昵称] [--gender m|f|o|n] [--avatar 路径] [--rule 关键词]... [--clear-rules] [--download-dir 目录] [--auto-delete 秒数|off]".into());
        }
        let mut i = 1;
        let mut changed = Vec::new();
        while i < args.len() {
            let next = |i: &mut usize| -> Result<String, String> {
                *i += 1;
                args.get(*i).cloned().ok_or_else(|| format!("{} 缺少参数值", args[*i - 1]))
            };
            match args[i].as_str() {
                "--nick" | "--nickname" => {
                    let v = next(&mut i)?;
                    let n = v.chars().count();
                    if n == 0 || n > 24 {
                        return Err("昵称长度需为 1~24 个字符".into());
                    }
                    self.profile.nickname = v;
                    changed.push("nickname");
                }
                "--gender" => {
                    let v = next(&mut i)?;
                    let g = match v.to_ascii_lowercase().as_str() {
                        "m" | "male" | "男" => "m",
                        "f" | "female" | "女" => "f",
                        "o" | "other" | "其他" => "o",
                        "n" | "none" | "保密" => "n",
                        _ => return Err("性别只能是 m(男) / f(女) / o(其他) / n(保密)".into()),
                    };
                    self.profile.gender = g.to_string();
                    changed.push("gender");
                }
                "--avatar" => {
                    let v = next(&mut i)?;
                    let resp = self.host.call(json!({"op": "hash_file", "path": v}));
                    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
                        return Err(format!("无法读取头像文件 {v}: {}", resp.get("error").cloned().unwrap_or(Value::Null)));
                    }
                    let hash = resp.pointer("/data/hash").and_then(Value::as_str).unwrap_or("").to_string();
                    // 头像同步到 blob 存储，供其他成员按需拉取
                    let req_id = format!("avatar-{}", &self.host.random_hex(6));
                    self.pending_avatars.insert(req_id.clone(), hash.clone());
                    self.profile.avatar = Some(v.clone());
                    self.profile.avatar_hash = Some(hash);
                    cx.effect(eff_blob_add(&req_id, &v));
                    changed.push("avatar");
                }
                "--rule" => {
                    let v = next(&mut i)?;
                    let r = v.trim().to_string();
                    if !r.is_empty() && !self.profile.discover_rules.contains(&r) {
                        self.profile.discover_rules.push(r);
                    }
                    changed.push("discover_rules");
                }
                "--clear-rules" => {
                    self.profile.discover_rules.clear();
                    changed.push("discover_rules");
                }
                "--download-dir" => {
                    let v = next(&mut i)?;
                    self.profile.download_dir = if v.is_empty() || v == "-" { None } else { Some(v) };
                    changed.push("download_dir");
                }
                "--auto-delete" | "--ttl" => {
                    let v = next(&mut i)?;
                    self.profile.auto_delete_secs = parse_auto_delete(&v)?;
                    changed.push("auto_delete_secs");
                }
                other => return Err(format!("未知参数: {other}")),
            }
            i += 1;
        }
        self.profile.updated_ms = self.host.now_ms();
        self.save_profile();
        Ok(json!({"profile": self.profile, "changed": changed}))
    }

    fn cmd_channel(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let Some(sub) = args.first() else {
            return Err("用法: social channel create <名称> [--anon] [--token 令牌] [--desc 简介] [--receive image,video,audio,file] | join <名称> | join --token <令牌> [--name 标签] | leave <名称> | list".into());
        };
        let rest = &args[1..];
        match sub.as_str() {
            "create" => self.cmd_channel_create(rest, cx),
            "join" => self.cmd_channel_join(rest, cx),
            "leave" | "delete" | "remove" => {
                let name = rest.first().ok_or("用法: social channel leave <频道>")?;
                if self.find_channel(name).is_none() {
                    return Err(format!("未加入频道 {name}"));
                }
                let ch = self.channels.iter().find(|c| c.name == *name).cloned().unwrap();
                cx.effect(eff_gossip_send(&ch.topic, json!({"t": "bye", "nick": self.display_nick(&ch)})));
                cx.effect(eff_gossip_leave(&ch.topic));
                self.channels.retain(|c| c.name != *name);
                self.save_channels();
                cx.effect(eff_notify("social/channels", json!({"left": name})));
                Ok(json!({"left": name}))
            }
            "list" | "ls" => Ok(self.channels_view()),
            "approve" => {
                let (name, target) = two_args(rest, "用法: social channel approve <频道> <设备号>")?;
                self.cmd_channel_decision(name, target, true, cx)
            }
            "deny" | "reject" => {
                let (name, target) = two_args(rest, "用法: social channel deny <频道> <设备号>")?;
                self.cmd_channel_decision(name, target, false, cx)
            }
            "requests" | "pending" => {
                let name = rest.first().ok_or("用法: social channel requests <频道>")?;
                let ch = self.find_channel(name).ok_or_else(|| format!("未加入频道 {name}"))?;
                let items: Vec<Value> = ch
                    .roster
                    .iter()
                    .filter(|r| r.status == "pending")
                    .map(|r| json!({"node_id": r.node_id, "nickname": r.nickname, "ts_ms": r.updated_ms}))
                    .collect();
                Ok(json!({"channel": name, "pending": items, "count": items.len()}))
            }
            "members" | "roster" => {
                let name = rest.first().ok_or("用法: social channel members <频道>")?;
                let ch = self.find_channel(name).ok_or_else(|| format!("未加入频道 {name}"))?;
                Ok(json!({
                    "channel": name,
                    "my_role": self.my_role(ch),
                    "approval": ch.approval,
                    "readonly": ch.readonly,
                    "pending_join": ch.pending_join,
                    "roster": Self::roster_view(ch, &self.node_id()),
                    "online": Self::members_view(ch, &self.node_id()),
                    "banned": ch.banned,
                }))
            }
            "role" => {
                if rest.len() < 3 {
                    return Err("用法: social channel role <频道> <设备号> admin|member".into());
                }
                self.cmd_channel_role(&rest[0], &rest[1], &rest[2], cx)
            }
            "kick" | "remove-member" => {
                let (name, target) = two_args(rest, "用法: social channel kick <频道> <设备号>")?;
                self.cmd_channel_kick(name, target, cx)
            }
            "unban" => {
                let (name, target) = two_args(rest, "用法: social channel unban <频道> <设备号>")?;
                self.cmd_channel_unban(name, target, cx)
            }
            other => Err(format!("未知子命令: channel {other}（可用: create, join, leave, list, members, requests, approve, deny, role, kick, unban）")),
        }
    }

    /// 审批加入申请：`approve` 允许加入，`deny` 拒绝。
    fn cmd_channel_decision(&mut self, name: &str, target: &str, allow: bool, cx: &mut Ctx) -> Result<Value, String> {
        let now = self.host.now_ms();
        let ch = self.find_channel(name).cloned().ok_or_else(|| format!("未加入频道 {name}"))?;
        if !self.is_manager(&ch) {
            self.audit("channel_approve", &format!("{name}/{target}"), json!({"denied": "not_manager"}), false);
            return Err("只有群主或管理员可以审批加入申请".into());
        }
        if target == self.node_id() {
            return Err("不能审批自己".into());
        }
        let prev = ch.roster.iter().find(|r| r.node_id == target).cloned();
        if prev.is_none() && !allow {
            return Err("没有该设备的加入申请".into());
        }
        if allow && ch.banned.iter().any(|b| b == target) {
            return Err("该设备在频道黑名单中，请先执行 social channel unban 解除拉黑".into());
        }
        let nick = prev.as_ref().map(|r| r.nickname.clone()).unwrap_or_default();
        let role = match prev.as_ref().map(|r| r.role.as_str()) {
            Some("admin") => "admin",
            Some("owner") => "owner",
            _ => "member",
        };
        if let Some(c) = self.channels.iter_mut().find(|c| c.name == name) {
            if allow {
                Self::roster_upsert(c, target, &nick, role, "approved", now);
            } else {
                Self::roster_upsert(c, target, &nick, role, "rejected", now);
                c.members.remove(target);
            }
        }
        let c = self.find_channel(name).unwrap().clone();
        self.broadcast_roster(cx, &c);
        self.send_join_decision(cx, &c, target, allow, if allow { "群主/管理员已批准加入" } else { "群主/管理员拒绝了加入申请" });
        self.save_channels();
        self.audit(
            if allow { "channel_approve" } else { "channel_deny" },
            &format!("{name}/{target}"),
            json!({"by": self.node_id(), "allow": allow}),
            true,
        );
        cx.effect(eff_notify(
            "social/roster",
            json!({"channel": name, "approved": if allow { json!(target) } else { Value::Null }, "denied": if allow { Value::Null } else { json!(target) }}),
        ));
        Ok(json!({"channel": name, "node_id": target, "approved": allow, "my_role": self.my_role(&c), "roster": Self::roster_view(&c, &self.node_id())}))
    }

    /// 设置/取消管理员（仅群主）。
    fn cmd_channel_role(&mut self, name: &str, target: &str, role: &str, cx: &mut Ctx) -> Result<Value, String> {
        if role != "admin" && role != "member" {
            return Err("角色只能是 admin（管理员）或 member（普通成员）".into());
        }
        let now = self.host.now_ms();
        let ch = self.find_channel(name).cloned().ok_or_else(|| format!("未加入频道 {name}"))?;
        if self.my_role(&ch) != "owner" {
            return Err("只有群主可以设置管理员".into());
        }
        if target == self.node_id() || target == ch.owner_id {
            return Err("不能修改群主自己的角色".into());
        }
        let Some(r) = ch.roster.iter().find(|r| r.node_id == target && r.status == "approved").cloned() else {
            return Err("该设备不是已批准的频道成员".into());
        };
        if let Some(c) = self.channels.iter_mut().find(|c| c.name == name) {
            Self::roster_upsert(c, target, &r.nickname, role, "approved", now);
        }
        let c = self.find_channel(name).unwrap().clone();
        self.broadcast_roster(cx, &c);
        self.save_channels();
        self.audit("channel_role", &format!("{name}/{target}"), json!({"role": role}), true);
        cx.effect(eff_notify("social/roster", json!({"channel": name, "role_changed": target, "role": role})));
        Ok(json!({"channel": name, "node_id": target, "role": role, "roster": Self::roster_view(&c, &self.node_id())}))
    }

    /// 移出成员并拉黑（群主/管理员；管理员不能移出群主或其他管理员）。
    fn cmd_channel_kick(&mut self, name: &str, target: &str, cx: &mut Ctx) -> Result<Value, String> {
        let ch = self.find_channel(name).cloned().ok_or_else(|| format!("未加入频道 {name}"))?;
        let my = self.my_role(&ch);
        if my != "owner" && my != "admin" {
            return Err("只有群主或管理员可以移出成员".into());
        }
        if target == self.node_id() {
            return Err("不能移出自己，如需退出请用 social channel leave".into());
        }
        if target == ch.owner_id {
            return Err("不能移出群主".into());
        }
        if ch.roster.iter().any(|r| r.node_id == target && r.role == "admin") && my != "owner" {
            return Err("只有群主可以移出管理员".into());
        }
        if !ch.roster.iter().any(|r| r.node_id == target) && !ch.members.contains_key(target) {
            return Err("该设备不在频道成员中".into());
        }
        if let Some(c) = self.channels.iter_mut().find(|c| c.name == name) {
            c.roster.retain(|r| r.node_id != target);
            c.members.remove(target);
            if !c.banned.iter().any(|b| b == target) {
                c.banned.push(target.to_string());
            }
            if c.banned.len() > 2000 {
                let n = c.banned.len() - 2000;
                c.banned.drain(0..n);
            }
        }
        let c = self.find_channel(name).unwrap().clone();
        cx.effect(eff_gossip_send(
            &c.topic,
            json!({"t": "kick", "ch": Self::wire_ch(&c), "to": target, "by": self.node_id(), "ts": self.host.now_ms()}),
        ));
        self.broadcast_roster(cx, &c);
        self.save_channels();
        self.audit("channel_kick", &format!("{name}/{target}"), json!({"by": self.node_id()}), true);
        cx.effect(eff_notify("social/roster", json!({"channel": name, "kicked": target})));
        Ok(json!({"channel": name, "kicked": target, "banned": c.banned, "roster": Self::roster_view(&c, &self.node_id())}))
    }

    /// 解除拉黑（群主/管理员）。
    fn cmd_channel_unban(&mut self, name: &str, target: &str, cx: &mut Ctx) -> Result<Value, String> {
        let ch = self.find_channel(name).cloned().ok_or_else(|| format!("未加入频道 {name}"))?;
        if !self.is_manager(&ch) {
            return Err("只有群主或管理员可以解除拉黑".into());
        }
        if !ch.banned.iter().any(|b| b == target) {
            return Ok(json!({"channel": name, "node_id": target, "banned": false, "note": "该设备不在黑名单中"}));
        }
        if let Some(c) = self.channels.iter_mut().find(|c| c.name == name) {
            c.banned.retain(|b| b != target);
        }
        let c = self.find_channel(name).unwrap().clone();
        self.broadcast_roster(cx, &c);
        self.save_channels();
        self.audit("channel_unban", &format!("{name}/{target}"), json!({"by": self.node_id()}), true);
        Ok(json!({"channel": name, "node_id": target, "unbanned": true}))
    }

    /// 撤回消息：本人消息或群主/管理员可撤回（本地删除 + 核心消息库删除 + 广播 del 让对端同步删除）。
    fn cmd_recall(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let ch_name = args.first().ok_or("用法: social recall <频道> <消息id>")?;
        let id = args.get(1).ok_or("用法: social recall <频道> <消息id>")?;
        let ch = self.find_channel(ch_name).cloned().ok_or_else(|| format!("未加入频道 {ch_name}"))?;
        let list = self.messages.get(ch_name).cloned().unwrap_or_default();
        let Some(msg) = list.iter().find(|m| &m.id == id).cloned() else {
            return Err(format!("未找到消息 {id}（用 social recv {ch_name} 查看消息 id）"));
        };
        if !(msg.mine || self.is_manager(&ch)) {
            return Err("只能撤回自己的消息，或由群主/管理员撤回频道内任意消息".into());
        }
        if let Some(l) = self.messages.get_mut(ch_name) {
            l.retain(|m| m.id != *id);
        }
        self.save_messages();
        let _ = self.host.call(json!({"op": "msg_delete", "channel": ch_name, "key": id}));
        self.outbox.remove(id);
        self.save_outbox();
        cx.effect(eff_gossip_send(&ch.topic, json!({"t": "del", "ch": Self::wire_ch(&ch), "id": id, "by": self.node_id(), "ts": self.host.now_ms()})));
        self.audit("channel_recall", &format!("{ch_name}/{id}"), json!({"by": self.node_id(), "own": msg.mine}), true);
        cx.effect(eff_notify("social/recall", json!({"channel": ch_name, "id": id})));
        Ok(json!({"recalled": id, "channel": ch_name, "own": msg.mine}))
    }

    /// 导出频道记录（审计/归档）：`social export <频道> [--format md|json] [--out 路径]`。
    fn cmd_export(&mut self, args: &[String]) -> Result<Value, String> {
        let ch_name = args.first().ok_or("用法: social export <频道> [--format md|json] [--out 路径]")?;
        let ch = self.find_channel(ch_name).cloned().ok_or_else(|| format!("未加入频道 {ch_name}"))?;
        let mut fmt = "md".to_string();
        let mut out: Option<String> = None;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--format" | "-f" => {
                    i += 1;
                    fmt = args.get(i).cloned().ok_or("--format 缺少参数值")?;
                }
                "--out" | "-o" => {
                    i += 1;
                    out = Some(args.get(i).cloned().ok_or("--out 缺少参数值")?);
                }
                a => return Err(format!("未知参数: {a}")),
            }
            i += 1;
        }
        let list = self.messages.get(ch_name).cloned().unwrap_or_default();
        let now = self.host.now_ms();
        let me = self.node_id();
        let (ext, content) = match fmt.as_str() {
            "json" => {
                let body = json!({
                    "channel": ch.name,
                    "topic": ch.topic,
                    "owner_id": ch.owner_id,
                    "approval": ch.approval,
                    "readonly": ch.readonly,
                    "roster": ch.roster,
                    "banned": ch.banned,
                    "exported_ms": now,
                    "exported_by": me,
                    "messages": list,
                });
                ("json", serde_json::to_string_pretty(&body).unwrap_or_else(|_| "{}".into()))
            }
            "md" | "markdown" => {
                let mut s = String::new();
                s.push_str(&format!("# 频道记录：{}\n\n- 频道主题：{}\n- 群主：{}\n- 加入审批：{}\n- 公告只读：{}\n- 导出时间（毫秒）：{now}\n- 消息数：{}\n\n## 成员名册\n\n", ch.name, ch.desc, if ch.owner_id.is_empty() { "-" } else { &ch.owner_id }, if ch.approval { "是" } else { "否" }, if ch.readonly { "是" } else { "否" }, list.len()));
                for r in &ch.roster {
                    s.push_str(&format!("- {}（{}，{}，{}）\n", r.node_id, r.nickname, r.role, r.status));
                }
                s.push_str("\n## 消息记录\n\n");
                for m in &list {
                    let who = if m.mine { format!("{}（我）", m.nickname) } else { m.nickname.clone() };
                    let att = if m.attachments.is_empty() { String::new() } else { format!(" [附件: {}]", m.attachments.iter().map(|a| format!("{} ({}, {} 字节, sha256 {})", a.name, a.kind, a.size, a.hash)).collect::<Vec<_>>().join("; ")) };
                    s.push_str(&format!("- `{}` `[{}]` **{}** (`{}`): {}{}\n", m.id, m.ts_ms, who, m.from, m.text.replace('\n', " "), att));
                }
                ("md", s)
            }
            other => return Err(format!("不支持的导出格式: {other}（可用 md / json）")),
        };
        let path = match out {
            Some(p) => p,
            None => {
                let dir = format!("{}/exports", self.host.storage_dir());
                std::fs::create_dir_all(&dir).map_err(|e| format!("创建导出目录失败: {e}"))?;
                format!("{}/{}-{}.{}", dir, sanitize_file_name(ch_name), now, ext)
            }
        };
        if let Some(parent) = std::path::Path::new(&path).parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        std::fs::write(&path, content.as_bytes()).map_err(|e| format!("写入导出文件失败: {e}"))?;
        self.audit("channel_export", &format!("{ch_name}"), json!({"format": ext, "messages": list.len()}), true);
        Ok(json!({"exported": true, "channel": ch.name, "path": path, "format": ext, "messages": list.len()}))
    }

    fn channels_view(&self) -> Value {
        let me = self.node_id();
        let items: Vec<Value> = self
            .channels
            .iter()
            .map(|c| {
                json!({
                    "name": c.name,
                    "public": c.public,
                    "anon": c.anon,
                    "creator": c.creator,
                    "token": c.token,
                    "topic": c.topic,
                    "desc": c.desc,
                    "receive": c.receive.to_vec(),
                    "members_online": c.members.len(),
                    "members": Self::members_view(c, &me),
                    "approval": c.approval,
                    "readonly": c.readonly,
                    "pending_join": c.pending_join,
                    "owner_id": c.owner_id,
                    "my_role": self.my_role(c),
                    "roster": Self::roster_view(c, &me),
                    "pending_requests": c.roster.iter().filter(|r| r.status == "pending").count(),
                    "banned": c.banned,
                    "unread_hint": format!("stardust social recv {}", c.name),
                })
            })
            .collect();
        json!({"channels": items})
    }

    fn cmd_channel_create(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let mut name: Option<String> = None;
        let mut anon = false;
        let mut token: Option<String> = None;
        let mut desc = String::new();
        let mut receive = ReceiveFilter::default();
        let mut approval = false;
        let mut readonly = false;
        let mut i = 0;
        while i < args.len() {
            let next = |i: &mut usize| -> Result<String, String> {
                *i += 1;
                args.get(*i).cloned().ok_or_else(|| format!("{} 缺少参数值", args[*i - 1]))
            };
            match args[i].as_str() {
                "--anon" | "--anonymous" => anon = true,
                "--token" => token = Some(next(&mut i)?),
                "--desc" | "--title" => desc = next(&mut i)?,
                "--receive" => receive = ReceiveFilter::from_csv(&next(&mut i)?)?,
                "--approval" | "--approve" | "--join-approval" => approval = true,
                "--readonly" | "--announcement" | "--announce" => readonly = true,
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                a => name = Some(a.to_string()),
            }
            i += 1;
        }
        if anon {
            let tok = match token {
                Some(t) => {
                    if !valid_token(&t) {
                        return Err("匿名频道令牌需为 16~128 位十六进制字符串".into());
                    }
                    t
                }
                None => self.host.random_hex(16),
            };
            let label = self.channel_label_for(name.as_deref().unwrap_or(""), true, Some(&tok));
            if self.find_channel(&label).is_some() {
                return Err(format!("本地已有同名频道标签 {label}，请用 channel join --token {tok} --name <其他标签>"));
            }
            let topic = self.topic_for(&label, true, Some(&tok));
            let ch = Channel {
                name: label.clone(),
                topic: topic.clone(),
                public: false,
                anon: true,
                creator: true,
                token: Some(tok.clone()),
                desc: String::new(),
                receive,
                joined_ms: self.host.now_ms(),
                members: BTreeMap::new(),
                alone_since_ms: self.host.now_ms(),
                cursor_ts: 0,
                cursor_id: String::new(),
                owner_id: self.node_id(),
                approval: false,
                readonly: false,
                roster: vec![RosterEntry { node_id: self.node_id(), nickname: self.profile.nickname.clone(), role: "owner".into(), status: "approved".into(), added_ms: 0, updated_ms: 0 }],
                banned: Vec::new(),
                pending_join: false,
            };
            self.add_channel(ch, cx);
            cx.effect(eff_notify("social/channels", json!({"created": label, "anon": true})));
            return Ok(json!({
                "channel": label,
                "anon": true,
                "token": tok,
                "invite": format!("stardust social channel join --token {tok} --name {label}"),
                "note": "匿名频道：频道名与聊天者昵称均不对外广播，凭令牌加入；请通过可信渠道分享邀请。",
            }));
        }
        let name = name.ok_or("用法: social channel create <频道名> [--desc 简介] [--receive image,video,audio,file]")?;
        valid_channel_name(&name)?;
        if self.find_channel(&name).is_some() {
            return Err(format!("已加入频道 {name}"));
        }
        let topic = self.topic_for(&name, false, None);
        let ch = Channel {
            name: name.clone(),
            topic,
            public: true,
            anon: false,
            creator: true,
            token: None,
            desc,
            receive,
            joined_ms: self.host.now_ms(),
            members: BTreeMap::new(),
            alone_since_ms: self.host.now_ms(),
            cursor_ts: 0,
            cursor_id: String::new(),
            owner_id: self.node_id(),
            approval,
            readonly,
            roster: vec![RosterEntry { node_id: self.node_id(), nickname: self.profile.nickname.clone(), role: "owner".into(), status: "approved".into(), added_ms: 0, updated_ms: 0 }],
            banned: Vec::new(),
            pending_join: false,
        };
        self.add_channel(ch, cx);
        let c = self.find_channel(&name).unwrap().clone();
        self.announce_channel_discovery(cx, &c);
        self.audit("channel_create", &format!("{}/{}", name, c.owner_id), json!({"approval": approval, "readonly": readonly}), true);
        cx.effect(eff_notify("social/channels", json!({"created": name, "anon": false, "approval": approval, "readonly": readonly})));
        Ok(json!({
            "channel": name,
            "public": true,
            "topic": c.topic,
            "approval": approval,
            "readonly": readonly,
            "discoverable": "已加入公共发现主题；其他节点可用 `stardust social discover` 检索并加入",
            "note": if approval { "企业频道：加入需群主/管理员批准；批准后成员才能看到并发送消息。" } else if readonly { "公告频道：仅群主/管理员可发言。" } else { "公开频道：只要创建者在线，频道就一直保留并持续广播，等待其他成员加入；仅手工删除才移除。" },
        }))
    }

    fn cmd_channel_join(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let mut name: Option<String> = None;
        let mut token: Option<String> = None;
        let mut label: Option<String> = None;
        let mut i = 0;
        while i < args.len() {
            let next = |i: &mut usize| -> Result<String, String> {
                *i += 1;
                args.get(*i).cloned().ok_or_else(|| format!("{} 缺少参数值", args[*i - 1]))
            };
            match args[i].as_str() {
                "--token" => token = Some(next(&mut i)?),
                "--name" => label = Some(next(&mut i)?),
                "--receive" => {}
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                a => name = Some(a.to_string()),
            }
            i += 1;
        }
        if let Some(tok) = token {
            if !valid_token(&tok) {
                return Err("匿名频道令牌需为 16~128 位十六进制字符串".into());
            }
            let l = self.channel_label_for(label.as_deref().unwrap_or(""), true, Some(&tok));
            if self.find_channel(&l).is_some() {
                return Err(format!("已加入频道 {l}"));
            }
            let topic = self.topic_for(&l, true, Some(&tok));
            let ch = Channel {
                name: l.clone(),
                topic,
                public: false,
                anon: true,
                creator: false,
                token: Some(tok),
                desc: String::new(),
                receive: ReceiveFilter::default(),
                joined_ms: self.host.now_ms(),
                members: BTreeMap::new(),
                alone_since_ms: self.host.now_ms(),
                cursor_ts: 0,
                cursor_id: String::new(),
                owner_id: String::new(),
                approval: false,
                readonly: false,
                roster: Vec::new(),
                banned: Vec::new(),
                pending_join: false,
            };
            self.add_channel(ch, cx);
            let c = self.find_channel(&l).unwrap().clone();
            self.send_hi(cx, &c, false);
            self.send_history_request(cx, &c);
            cx.effect(eff_notify("social/channels", json!({"joined": l, "anon": true})));
            return Ok(json!({"joined": l, "anon": true}));
        }
        let name = name.ok_or("用法: social channel join <公开频道名> | social channel join --token <令牌> [--name 标签]")?;
        valid_channel_name(&name)?;
        if self.find_channel(&name).is_some() {
            return Err(format!("已加入频道 {name}"));
        }
        let topic = self.topic_for(&name, false, None);
        let disc = self.discovered.get(&topic).cloned();
        let need_approval = disc.as_ref().map(|d| d.approval).unwrap_or(false);
        let ch = Channel {
            name: name.clone(),
            topic,
            public: true,
            anon: false,
            creator: false,
            token: None,
            desc: disc.as_ref().map(|d| d.desc.clone()).unwrap_or_default(),
            receive: ReceiveFilter::default(),
            joined_ms: self.host.now_ms(),
            members: BTreeMap::new(),
            alone_since_ms: self.host.now_ms(),
            cursor_ts: 0,
            cursor_id: String::new(),
            owner_id: String::new(),
            approval: need_approval,
            readonly: disc.as_ref().map(|d| d.readonly).unwrap_or(false),
            roster: Vec::new(),
            banned: Vec::new(),
            pending_join: need_approval,
        };
        self.add_channel(ch, cx);
        let c = self.find_channel(&name).unwrap().clone();
        if need_approval {
            // 企业频道：提交加入申请，等待群主/管理员批准；通过前不广播 hi、不拉取历史、不显示他人消息
            self.send_join_request(cx, &c);
            self.audit("channel_join_request", &format!("{name}/{}", self.node_id()), json!({}), true);
            cx.effect(eff_notify("social/channels", json!({"joined": name, "pending_approval": true})));
            return Ok(json!({"joined": name, "public": true, "pending_approval": true, "topic": c.topic, "note": "该频道需群主/管理员批准；已提交申请，批准后自动进入并同步历史消息。"}));
        }
        self.send_hi(cx, &c, false);
        self.send_history_request(cx, &c);
        cx.effect(eff_notify("social/channels", json!({"joined": name})));
        Ok(json!({"joined": name, "public": true, "topic": c.topic, "note": "已加入频道并广播自我介绍；等待其他成员响应。"}))
    }

    fn add_channel(&mut self, ch: Channel, cx: &mut Ctx) {
        cx.effect(eff_gossip_join(&ch.topic));
        self.channels.push(ch);
        self.save_channels();
    }

    fn cmd_discover(&self, args: &[String]) -> Result<Value, String> {
        let mut rules = self.profile.discover_rules.clone();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--rule" => {
                    i += 1;
                    let r = args.get(i).ok_or("--rule 需要关键词")?.clone();
                    rules.clear();
                    rules.push(r);
                }
                "--all" => rules.clear(),
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                _ => {}
            }
            i += 1;
        }
        let now = self.host.now_ms();
        let items: Vec<&DiscoveredChannel> = self
            .discovered
            .values()
            .filter(|d| now.saturating_sub(d.last_seen_ms) < CHANNEL_CACHE_MS)
            .filter(|d| matches_rules(&rules, &d.name, &d.owner_nick, &d.desc))
            .collect();
        let joined: Vec<&str> = self.channels.iter().map(|c| c.name.as_str()).collect();
        Ok(json!({
            "rules": rules,
            "channels": items.iter().map(|d| json!({
                "name": d.name, "owner_nick": d.owner_nick, "desc": d.desc, "members": d.members,
                "topic": d.topic, "joined": joined.contains(&d.name.as_str()),
                "approval": d.approval, "readonly": d.readonly,
                "last_seen_ms": d.last_seen_ms,
                "join": format!("stardust social channel join {}", d.name),
            })).collect::<Vec<_>>(),
            "note": "公开频道的发现依赖其在线成员周期性广播；所有成员下线后自动消失。",
        }))
    }

    // -----------------------------------------------------------------------
    // 可靠消息层：outbox / ACK / 重试 / 历史同步
    // -----------------------------------------------------------------------

    fn new_msg_id(&self) -> String {
        format!("m{}", self.host.random_hex(12))
    }

    fn save_outbox(&self) {
        self.host.kv_set("outbox", &json!(self.outbox));
    }

    fn save_rel_stats(&self) {
        self.host.kv_set("reliable_stats", &json!(self.rel_stats));
    }

    fn save_mailbox_deferred(&self) {
        self.host.kv_set("mailbox_deferred", &json!(self.mailbox_deferred));
    }

    fn wire_ch(ch: &Channel) -> &str {
        if ch.anon { "" } else { ch.name.as_str() }
    }

    fn queue_outbox(&mut self, id: &str, ch: &Channel, body: Value) {
        let now = self.host.now_ms();
        self.outbox.insert(
            id.to_string(),
            OutboxEntry {
                id: id.to_string(),
                channel: ch.name.clone(),
                topic: ch.topic.clone(),
                body,
                created_ms: now,
                last_send_ms: now,
                attempts: 1,
                state: "pending".to_string(),
                acked_ms: 0,
                via: String::new(),
                last_error: String::new(),
            },
        );
        self.rel_stats.sent_total += 1;
        self.save_outbox();
        self.save_rel_stats();
    }

    /// 收到 ACK：移出 outbox并记录 SLA 统计（延迟、通道、重试次数）。
    fn handle_ack(&mut self, id: &str, from: &str, cx: &mut Ctx, via: &str) -> bool {
        let Some(e) = self.outbox.remove(id) else { return false };
        let now = self.host.now_ms();
        let latency = now.saturating_sub(e.created_ms);
        self.rel_stats.acked_total += 1;
        if via == "mailbox" { self.rel_stats.acked_mailbox += 1; } else { self.rel_stats.acked_gossip += 1; }
        self.rel_stats.latency_sum_ms += latency;
        if latency > self.rel_stats.latency_max_ms { self.rel_stats.latency_max_ms = latency; }
        self.save_outbox();
        self.save_rel_stats();
        cx.effect(eff_notify("social/ack", json!({"channel": e.channel, "id": id, "by": from, "attempts": e.attempts, "via": via, "latency_ms": latency})));
        true
    }

    /// 可靠消息层状态与 SLA 摘要。
    fn reliable_status(&self) -> Value {
        let now = self.host.now_ms();
        let mut pending = 0u64;
        let mut mailbox = 0u64;
        let mut failed = 0u64;
        let mut oldest_pending_ms = 0u64;
        for e in self.outbox.values() {
            match e.state.as_str() {
                "pending" => { pending += 1; oldest_pending_ms = oldest_pending_ms.max(now.saturating_sub(e.created_ms)); }
                "mailbox" => mailbox += 1,
                "failed" => failed += 1,
                _ => {}
            }
        }
        let acked = self.rel_stats.acked_total.max(1);
        json!({
            "sent_total": self.rel_stats.sent_total,
            "acked_total": self.rel_stats.acked_total,
            "acked_gossip": self.rel_stats.acked_gossip,
            "acked_mailbox": self.rel_stats.acked_mailbox,
            "failed_total": self.rel_stats.failed_total,
            "mailbox_queued_total": self.rel_stats.mailbox_queued,
            "retries_total": self.rel_stats.retries_total,
            "ack_rate": (self.rel_stats.acked_total as f64 / self.rel_stats.sent_total.max(1) as f64 * 1000.0).round() / 1000.0,
            "avg_latency_ms": self.rel_stats.latency_sum_ms / acked,
            "max_latency_ms": self.rel_stats.latency_max_ms,
            "outbox_pending": pending,
            "outbox_mailbox": mailbox,
            "outbox_failed": failed,
            "oldest_pending_ms": oldest_pending_ms,
            "deferred_channels": self.mailbox_deferred.keys().cloned().collect::<Vec<_>>(),
            "sla": {
                "gossip_retry_interval_ms": 2000,
                "gossip_ack_deadline_ms": 30000,
                "gossip_max_attempts": 8,
                "mailbox_ttl_ms": 7u64 * 24 * 3600 * 1000,
                "guarantee": "在线：Gossip 每 2s 重试直到 ACK（≤30s/8 次）；仍未确认自动转入优质节点加密信箱离线投递（≤7 天），对方上线解密后回 ACK 并清空发件箱",
            },
            "mailbox": self.host.call(json!({"op": "mailbox_stats"})).get("data").cloned().unwrap_or(Value::Null),
            "outbox": self.outbox.values().cloned().collect::<Vec<_>>(),
        })
    }

    /// 发送方离线兜底：把收件人列表逐一下发给加密信箱（优质节点存储转发）。
    fn queue_mailbox_fallback(&mut self, ch: &Channel, body: &Value) -> (usize, String) {
        let me = self.node_id();
        let mut recipients: Vec<String> = Vec::new();
        for k in ch.members.keys() { recipients.push(k.clone()); }
        for r in &ch.roster { if r.status == "approved" { recipients.push(r.node_id.clone()); } }
        if !ch.owner_id.is_empty() { recipients.push(ch.owner_id.clone()); }
        // 没有已知成员时，退回到当前已知在线联系人（对方若已加入频道即可解密投递）
        if recipients.is_empty() {
            if let Some(arr) = self.host.call(json!({"op": "peers"})).get("data").and_then(Value::as_array) {
                for p in arr.iter().take(16) {
                    if let Some(id) = p.get("node_id").and_then(Value::as_str) { recipients.push(id.to_string()); }
                }
            }
        }
        recipients.sort();
        recipients.dedup();
        recipients.retain(|r| r.len() == 64 && r.chars().all(|c| c.is_ascii_hexdigit()) && r != &me);
        recipients.truncate(64);
        if recipients.is_empty() {
            return (0, "没有可投递的收件人节点（频道尚无成员且无已知联系人）".into());
        }
        let payload = json!({"k": "social_msg", "ch": ch.name, "body": body}).to_string();
        let mut ok_n = 0usize;
        let mut last_err = String::new();
        for rid in &recipients {
            let resp = self.host.call(json!({"op": "mailbox_send", "to": rid, "text": payload}));
            if resp.get("ok").and_then(Value::as_bool) == Some(true) { ok_n += 1; }
            else { last_err = resp.get("error").and_then(Value::as_str).unwrap_or("mailbox_send 失败").to_string(); }
        }
        (ok_n, last_err)
    }

    /// 历史消息负载：只取当前仍保留且未超过自动删除 TTL 的消息（自动删除开启时不会补发已过期消息）。
    fn history_items(&self, ch: &Channel, limit: usize, since_ts: u64, since_id: &str) -> Vec<Value> {
        let now = self.host.now_ms();
        let ttl_ms = self.profile.auto_delete_secs.saturating_mul(1000);
        let mut list: Vec<&Message> = self.messages.get(&ch.name).map(|v| v.iter().collect()).unwrap_or_default();
        if ttl_ms > 0 {
            list.retain(|m| {
                let seen = if m.received_ms > 0 { m.received_ms } else { m.ts_ms };
                now.saturating_sub(seen) < ttl_ms
            });
        }
        // 日志游标过滤：只返回游标之后的新消息（按 ts_ms + id 字典序）
        list.retain(|m| m.ts_ms > since_ts || (m.ts_ms == since_ts && m.id.as_str() > since_id));
        list.sort_by(|a, b| a.ts_ms.cmp(&b.ts_ms).then_with(|| a.id.cmp(&b.id)));
        let start = list.len().saturating_sub(limit.clamp(1, 200));
        list[start..]
            .iter()
            .map(|m| {
                json!(HistoryItem {
                    id: if m.id.is_empty() { format!("legacy-{}-{}", m.from, m.ts_ms) } else { m.id.clone() },
                    ts: m.ts_ms,
                    from: m.from.clone(),
                    nick: m.nickname.clone(),
                    text: m.text.clone(),
                    att: m.attachments.clone(),
                    history: true,
                })
            })
            .collect()
    }

    fn send_history_request(&mut self, cx: &mut Ctx, ch: &Channel) {
        self.hist_req_until.insert(ch.name.clone(), self.host.now_ms() + 20_000);
        cx.effect(eff_gossip_send(
            &ch.topic,
            json!({"t": "hist_req", "ch": Self::wire_ch(ch), "limit": 80, "since_ts": ch.cursor_ts, "since_id": ch.cursor_id, "ts": self.host.now_ms()}),
        ));
    }

    /// 处理历史请求：按频道名/匿名规则校验后，把最近消息定向回发给请求者。
    fn handle_hist_req(&mut self, from: &str, ch: &Channel, data: &Value, cx: &mut Ctx) {
        if from.is_empty() || from == self.node_id() {
            return;
        }
        let wire = data.get("ch").and_then(Value::as_str).unwrap_or("");
        if !ch.anon && wire != ch.name {
            return;
        }
        if ch.anon && !wire.is_empty() {
            return;
        }
        let now = self.host.now_ms();
        if let Some(last) = self.hist_reply_ms.get(from) {
            if now.saturating_sub(*last) < 3000 {
                return;
            }
        }
        self.hist_reply_ms.insert(from.to_string(), now);
        if self.hist_reply_ms.len() > 512 {
            let keep: Vec<String> = self.hist_reply_ms.keys().rev().take(256).cloned().collect();
            self.hist_reply_ms.retain(|k, _| keep.contains(k));
        }
        let limit = data.get("limit").and_then(Value::as_u64).unwrap_or(80) as usize;
        let since_ts = data.get("since_ts").and_then(Value::as_u64).unwrap_or(0);
        let since_id = data.get("since_id").and_then(Value::as_str).unwrap_or("");
        let items = self.history_items(ch, limit, since_ts, since_id);
        self.host.log("info", &format!("[social] 收到历史请求 {}（游标 {since_ts}，{} 条可回复）", ch.name, items.len()));
        if items.is_empty() {
            cx.effect(eff_gossip_send(
                &ch.topic,
                json!({"t": "hist", "ch": Self::wire_ch(ch), "to": from, "msgs": [], "cursor_ts": since_ts, "cursor_id": since_id, "ts": now}),
            ));
            return;
        }
        // gossip 上限 1 MiB：单条文本已限制 64K 字符；这里再限制总条数，避免超大历史包被内核丢弃。
        let items: Vec<Value> = items.into_iter().take(120).collect();
        cx.effect(eff_gossip_send(
            &ch.topic,
            json!({"t": "hist", "ch": Self::wire_ch(ch), "to": from, "msgs": items, "cursor_ts": since_ts, "cursor_id": since_id, "ts": now}),
        ));
    }

    /// 处理历史消息包：只接受发给自己的包，按 ID/三元组去重后合并、持久化并通知界面刷新。
    fn handle_history(&mut self, from: &str, ch: &Channel, data: &Value, cx: &mut Ctx) {
        let me = self.node_id();
        let to = data.get("to").and_then(Value::as_str).unwrap_or("");
        if to != me || from == me {
            return;
        }
        let wire = data.get("ch").and_then(Value::as_str).unwrap_or("");
        if !ch.anon && wire != ch.name {
            return;
        }
        if ch.anon && !wire.is_empty() {
            return;
        }
        let raw = data.get("msgs").and_then(Value::as_array).cloned().unwrap_or_default();
        let now = self.host.now_ms();
        let mut added = 0usize;
        for v in raw.into_iter().take(200) {
            let Ok(it) = serde_json::from_value::<HistoryItem>(v) else { continue };
            if it.from.is_empty() || it.from == me {
                continue;
            }
            let mut text: String = it.text.chars().take(64 * 1024).collect();
            let msg_id = if it.id.is_empty() { format!("legacy-{}-{}", it.from, it.ts) } else { it.id };
            let existing = self.messages.get(&ch.name).map(|l| l.as_slice()).unwrap_or(&[]);
            if has_message(existing, &msg_id, &it.from, it.ts, &text) {
                continue;
            }
            let nick = if ch.anon {
                if it.nick.is_empty() { pseudonym(&self.host, &ch.topic, &it.from) } else { it.nick }
            } else if it.nick.is_empty() {
                format!("节点 {}", &it.from.chars().take(8).collect::<String>())
            } else {
                it.nick
            };
            let mut atts: Vec<Attachment> = it
                .att
                .into_iter()
                .take(16)
                .filter_map(|mut a| {
                    if a.hash.len() != 64 || !a.hash.chars().all(|c| c.is_ascii_hexdigit()) {
                        return None;
                    }
                    a.name = sanitize_file_name(&a.name);
                    if !["image", "video", "audio", "file"].contains(&a.kind.as_str()) {
                        a.kind = kind_from_name(&a.name).to_string();
                    }
                    if !ch.receive.allows(&a.kind) {
                        return None;
                    }
                    a.path = None;
                    Some(a)
                })
                .collect();
            if text.is_empty() && atts.is_empty() {
                continue;
            }
            let _ = &mut text;
            let _ = &mut atts;
            let msg = Message {
                id: msg_id,
                ts_ms: it.ts,
                from: it.from.clone(),
                nickname: nick,
                mine: false,
                text,
                attachments: atts,
                received_ms: now,
                client_id: String::new(),
            };
            self.push_message(&ch.name, msg);
            added += 1;
        }
        // 推进频道日志游标到本批/本地已有的最大 (ts, id)
        let mut cursor_now: Option<(u64, String)> = None;
        for m in self.messages.get(&ch.name).map(|v| v.as_slice()).unwrap_or(&[]) {
            let mid = if m.id.is_empty() { format!("legacy-{}-{}", m.from, m.ts_ms) } else { m.id.clone() };
            if cursor_now.as_ref().map(|(t, i)| m.ts_ms > *t || (m.ts_ms == *t && mid > *i)).unwrap_or(true) {
                cursor_now = Some((m.ts_ms, mid));
            }
        }
        if let Some((ts, id)) = cursor_now {
            if let Some(c) = self.channels.iter_mut().find(|c| c.name == ch.name) {
                if ts > c.cursor_ts || (ts == c.cursor_ts && id > c.cursor_id) {
                    c.cursor_ts = ts;
                    c.cursor_id = id;
                    self.save_channels();
                }
            }
        }
        self.host.log("info", &format!("[social] 历史同步 {}：新增 {} 条（来自 {}）", ch.name, added, from));
        if added > 0 {
            self.save_messages();
            cx.effect(eff_notify("social/history", json!({"channel": ch.name, "added": added, "from": from})));
        }
        self.hist_req_until.remove(&ch.name);
    }

    fn cmd_send(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let ch_name = args.first().ok_or("用法: social send <频道> <文本...> [--client <会话id>]")?;
        let mut client_id = String::new();
        let mut parts: Vec<&str> = Vec::new();
        let mut i = 1;
        while i < args.len() {
            if args[i] == "--client" {
                i += 1;
                client_id = args.get(i).map(|s| s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(64).collect()).unwrap_or_default();
            } else {
                parts.push(args[i].as_str());
            }
            i += 1;
        }
        let text = parts.join(" ");
        if text.trim().is_empty() {
            return Err("消息内容不能为空".into());
        }
        let ch = self.find_channel(ch_name).cloned().ok_or_else(|| format!("未加入频道 {ch_name}（先 social channel join {ch_name}）"))?;
        if ch.pending_join {
            return Err("频道加入申请尚未通过群主/管理员审批，暂不能发言".into());
        }
        if ch.banned.iter().any(|b| b == &self.node_id()) {
            return Err("你已被移出该频道（黑名单），无法发言".into());
        }
        if ch.readonly && !self.is_manager(&ch) {
            return Err("该频道为公告模式，仅群主或管理员可以发言".into());
        }
        let id = self.new_msg_id();
        let ts = self.host.now_ms();
        let msg = Message {
            id: id.clone(),
            ts_ms: ts,
            from: self.node_id(),
            nickname: self.display_nick(&ch),
            mine: true,
            text: text.clone(),
            attachments: Vec::new(),
            received_ms: 0,
            client_id: client_id.clone(),
        };
        let body = json!({
            "t": "msg",
            "id": id,
            "ch": if ch.anon { "" } else { ch.name.as_str() },
            "text": text,
            "nick": msg.nickname,
            "gender": if ch.anon { "n" } else { self.profile.gender.as_str() },
            "ts": msg.ts_ms,
        });
        if ch.anon {
            // 匿名频道：绝不走签名 gossip（会暴露真实节点 ID）。改为经洋葱电路逐一对在线成员匿名投递：
            // 每一跳只知道上一跳/下一跳，接收方只看到 from="anonymous"；不进入 ACK/重试 outbox（重试由电路层负责）。
            let recipients: Vec<String> = ch.members.keys().filter(|k| *k != &self.node_id() && *k != "anonymous").cloned().collect();
            if recipients.is_empty() {
                return Err("匿名频道当前没有已发现在线成员：匿名投递需要至少 1 位在线成员，请等对方上线/加入后再发送（不会退回签名广播以免暴露身份）".into());
            }
            for (idx, to) in recipients.iter().enumerate() {
                let req = format!("anon-{id}-{idx}");
                cx.effect(eff_anon_send(to, &ch.topic, body.clone(), &req, 3));
            }
            self.push_message(&ch.name, msg.clone());
            cx.effect(eff_notify("social/message", json!({"channel": ch.name, "from": msg.from, "nickname": msg.nickname, "text": text, "mine": true, "client": client_id, "ts_ms": msg.ts_ms, "id": id})));
            cx.effect(eff_notify("social/anon_sent", json!({"channel": ch.name, "id": id, "recipients": recipients.len(), "onion": true})));
            return Ok(json!({"sent": true, "channel": ch.name, "ts_ms": msg.ts_ms, "id": id, "onion": true, "recipients": recipients.len()}));
        }
        self.queue_outbox(&id, &ch, body.clone());
        cx.effect(eff_gossip_send(&ch.topic, body));
        self.push_message(&ch.name, msg.clone());
        cx.effect(eff_notify("social/message", json!({"channel": ch.name, "from": msg.from, "nickname": msg.nickname, "text": text, "mine": true, "client": client_id, "ts_ms": msg.ts_ms, "id": id})));
        Ok(json!({"sent": true, "channel": ch.name, "ts_ms": msg.ts_ms, "id": id, "reliable": true}))
    }

    fn cmd_send_file(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let mut ch_name: Option<String> = None;
        let mut path: Option<String> = None;
        let mut caption = String::new();
        let mut client_id = String::new();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--text" | "--caption" => {
                    i += 1;
                    caption = args.get(i).cloned().ok_or("--text 需要参数")?;
                }
                "--client" => {
                    i += 1;
                    client_id = args.get(i).map(|s| s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(64).collect()).unwrap_or_default();
                }
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                a => {
                    if ch_name.is_none() {
                        ch_name = Some(a.to_string());
                    } else {
                        path = Some(a.to_string());
                    }
                }
            }
            i += 1;
        }
        let ch_name = ch_name.ok_or("用法: social send-file <频道> <文件路径> [--text 说明]")?;
        let path = path.ok_or("用法: social send-file <频道> <文件路径> [--text 说明]")?;
        let ch = self.find_channel(&ch_name).cloned().ok_or_else(|| format!("未加入频道 {ch_name}"))?;
        let p = std::path::Path::new(&path);
        let meta = std::fs::metadata(p).map_err(|e| format!("无法读取文件 {path}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("不是普通文件: {path}"));
        }
        let size = meta.len();
        let limits = self.host.call(json!({"op": "limits"}));
        let max = limits.pointer("/data/max_attachment_bytes").and_then(Value::as_u64).unwrap_or(u64::MAX);
        if size > max {
            return Err(format!("文件大小 {size} 超过策略上限 {max} 字节"));
        }
        let file_name = p.file_name().and_then(|s| s.to_str()).unwrap_or("file.bin").to_string();
        let kind = kind_from_name(&file_name).to_string();
        let att = Attachment { hash: String::new(), name: file_name.clone(), mime: mime_from_name(&file_name).to_string(), size, kind: kind.clone(), path: None };
        let req_id = format!("up-{}", self.host.random_hex(8));
        self.pending_uploads.insert(req_id.clone(), (ch.name.clone(), att.clone(), caption, client_id));
        cx.effect(eff_blob_add(&req_id, &path));
        Ok(json!({"uploading": true, "req_id": req_id, "channel": ch.name, "file": file_name, "size": size, "kind": kind}))
    }

    /// 一键清除聊天消息：`social clear [频道]` 清空指定频道；`social clear --all`（或不带参数）清空全部频道的本地消息。
    fn cmd_clear(&mut self, args: &[String]) -> Result<Value, String> {
        let target = args.iter().find(|a| !a.starts_with("--")).cloned();
        let all = args.iter().any(|a| a == "--all") || target.is_none();
        let mut cleared = 0usize;
        if all {
            for list in self.messages.values_mut() {
                cleared += list.len();
                list.clear();
            }
        } else {
            let name = target.clone().unwrap_or_default();
            if self.find_channel(&name).is_none() {
                return Err(format!("未加入频道 {name}"));
            }
            if let Some(list) = self.messages.get_mut(&name) {
                cleared = list.len();
                list.clear();
            }
        }
        // 同步清空核心消息库中的对应频道
        let chans: Vec<String> = if all {
            self.messages.keys().cloned().collect()
        } else {
            target.clone().into_iter().collect()
        };
        for c in chans {
            let _ = self.host.call(json!({"op": "msg_clear", "channel": c}));
        }
        self.save_messages();
        Ok(json!({"cleared": cleared, "all": all, "channel": if all { Value::Null } else { json!(target) }}))
    }

    fn cmd_recv(&self, args: &[String]) -> Result<Value, String> {
        let ch_name = args.first().ok_or("用法: social recv <频道> [--limit N]")?;
        if self.find_channel(ch_name).is_none() {
            return Err(format!("未加入频道 {ch_name}"));
        }
        let mut limit = 50usize;
        if let Some(pos) = args.iter().position(|a| a == "--limit") {
            limit = args.get(pos + 1).and_then(|v| v.parse().ok()).unwrap_or(50);
        }
        let now = self.host.now_ms();
        let ttl_ms = self.profile.auto_delete_secs.saturating_mul(1000);
        // 防御：返回前再按 TTL 过滤一次，避免 tick 尚未执行时把已到期消息发给界面
        let mut msgs = self.messages.get(ch_name).cloned().unwrap_or_default();
        if ttl_ms > 0 {
            msgs.retain(|m| {
                let seen = if m.received_ms > 0 { m.received_ms } else { m.ts_ms };
                now.saturating_sub(seen) < ttl_ms
            });
        }
        let total = msgs.len();
        let start = total.saturating_sub(limit);
        Ok(json!({
            "channel": ch_name,
            "total": total,
            "messages": msgs[start..].to_vec(),
            "auto_delete_secs": self.profile.auto_delete_secs,
            "now_ms": now,
        }))
    }

    // -----------------------------------------------------------------------
    // 事件处理
    // -----------------------------------------------------------------------

    fn handle_discovery(&mut self, from: &str, data: &Value, cx: &mut Ctx) {
        match data.get("t").and_then(Value::as_str) {
            Some("chan") => {
                let (Some(name), Some(topic)) = (data.get("name").and_then(Value::as_str), data.get("topic").and_then(Value::as_str)) else { return };
                if valid_channel_name(name).is_err() || topic.len() != 64 {
                    return;
                }
                // topic 必须与公开频道派生规则一致，防止伪造/劫持
                if self.topic_for(name, false, None) != topic {
                    return;
                }
                let owner = data.get("nick").and_then(Value::as_str).unwrap_or("");
                if from == self.node_id() {
                    return;
                }
                let prev = self.discovered.get(topic).map(|d| d.owner_nick.clone());
                let entry = DiscoveredChannel {
                    name: name.to_string(),
                    topic: topic.to_string(),
                    owner_nick: if owner.is_empty() { format!("节点 {}", &from.chars().take(8).collect::<String>()) } else { owner.to_string() },
                    desc: data.get("desc").and_then(Value::as_str).unwrap_or("").to_string(),
                    members: data.get("members").and_then(Value::as_u64).unwrap_or(0),
                    last_seen_ms: self.host.now_ms(),
                    approval: data.get("approval").and_then(Value::as_bool).unwrap_or(false),
                    readonly: data.get("readonly").and_then(Value::as_bool).unwrap_or(false),
                };
                self.discovered.insert(topic.to_string(), entry);
                self.trim_channel_cache();
                self.save_channel_cache();
                if prev.is_none() {
                    // 新频道出现：若匹配发现规则，以通知形式提示（不自动加入）
                    let d = self.discovered.get(topic).unwrap();
                    if matches_rules(&self.profile.discover_rules, &d.name, &d.owner_nick, &d.desc) {
                        // 通知由 notify effect 发出；此处仅更新内存，下一 tick 统一通知
                    }
                }
            }
            Some("bye") => {
                if let Some(topic) = data.get("topic").and_then(Value::as_str) {
                    self.discovered.remove(topic);
                }
            }
            Some("hello") => {
                // 新节点进入发现主题：立即广播本机公开频道
                for c in self.channels.iter().filter(|c| c.public).cloned().collect::<Vec<_>>() {
                    self.announce_channel_discovery(cx, &c);
                }
                if from == self.node_id() {
                    return;
                }
                let now = self.host.now_ms();
                let last_push = self.cache_pushed_ms.get(from).copied().unwrap_or(0);
                // 优质节点：新节点上线（首次见到 / 超过节流窗口）即推送公开频道缓存
                if self.is_quality() && now.saturating_sub(last_push) >= CACHE_PUSH_THROTTLE_MS {
                    self.cache_pushed_ms.insert(from.to_string(), now);
                    self.push_channel_cache(cx, from, "hello", true);
                }
                // 本机缓存为空或还不认识这个节点：向全网请求一次频道缓存
                if self.discovered.is_empty() || !self.cache_pushed_ms.contains_key(from) {
                    self.request_channel_cache(cx, false);
                }
            }
            Some("cache_req") => {
                // 收到频道缓存请求：有缓存或本身是优质节点的节点回复
                if from == self.node_id() {
                    return;
                }
                let nonce = data.get("nonce").and_then(Value::as_str).unwrap_or("").to_string();
                if nonce.len() > 64 {
                    return;
                }
                if self.is_quality() || !self.discovered.is_empty() {
                    self.push_channel_cache(cx, from, &nonce, false);
                }
            }
            Some("cache") => {
                // 收到频道缓存推送：校验合并、持久化、通知新频道，并回送自己掌握的对端没有的缓存（信息交换）
                let to = data.get("to").and_then(Value::as_str).unwrap_or("");
                if !to.is_empty() && to != self.node_id() {
                    return;
                }
                if from == self.node_id() {
                    return;
                }
                let mut incoming_topics: Vec<String> = Vec::new();
                let mut added = 0usize;
                if let Some(arr) = data.get("chans").and_then(Value::as_array) {
                    for v in arr.iter().take(64) {
                        if let Some(t) = v.get("topic").and_then(Value::as_str) {
                            incoming_topics.push(t.to_string());
                        }
                        if self.merge_cache_entry(from, v) {
                            added += 1;
                        }
                    }
                }
                if added > 0 {
                    self.save_channel_cache();
                }
                // 通知匹配发现规则的新频道
                if let Some(arr) = data.get("chans").and_then(Value::as_array) {
                    for v in arr.iter().take(64) {
                        let (Some(name), Some(topic)) = (v.get("name").and_then(Value::as_str), v.get("topic").and_then(Value::as_str)) else { continue };
                        if let Some(d) = self.discovered.get(topic) {
                            if d.name == name && matches_rules(&self.profile.discover_rules, &d.name, &d.owner_nick, &d.desc) {
                                cx.effect(eff_notify("social/discover", json!({"channel": d.name, "owner_nick": d.owner_nick, "desc": d.desc, "members": d.members, "cached": true})));
                            }
                        }
                    }
                }
                let nonce = data.get("nonce").and_then(Value::as_str).unwrap_or("").to_string();
                let no_reply = data.get("no_reply").and_then(Value::as_bool).unwrap_or(false) || data.get("no_reply").and_then(Value::as_u64).unwrap_or(0) == 1;
                if !no_reply && !nonce.is_empty() && nonce != "hello" && !self.cache_reply_nonces.contains(&nonce) {
                    // 信息交换：把对端还没有的缓存 + 本机公开频道回给对方（只回一次，避免环）
                    self.cache_reply_nonces.push(nonce.clone());
                    if self.cache_reply_nonces.len() > 256 {
                        let drop_n = self.cache_reply_nonces.len() - 256;
                        self.cache_reply_nonces.drain(0..drop_n);
                    }
                    let mut diff: Vec<Value> = Vec::new();
                    for v in self.cache_entries(CACHE_PUSH_MAX) {
                        if let Some(t) = v.get("topic").and_then(Value::as_str) {
                            if !incoming_topics.iter().any(|x| x == t) {
                                diff.push(v);
                            }
                        }
                    }
                    for c in self.channels.iter().filter(|c| c.public) {
                        if !incoming_topics.iter().any(|x| x == &c.topic) && !diff.iter().any(|v| v.get("topic").and_then(Value::as_str) == Some(c.topic.as_str())) {
                            diff.push(json!({"name": c.name, "topic": c.topic, "nick": self.profile.nickname, "desc": c.desc, "members": c.members.len() as u64 + 1, "ts": self.host.now_ms()}));
                        }
                    }
                    if !diff.is_empty() {
                        cx.effect(eff_gossip_send(
                            &self.discovery_topic,
                            json!({"t": "cache_diff", "to": from, "nonce": nonce, "chans": diff, "ts": self.host.now_ms()}),
                        ));
                    }
                }
            }
            Some("cache_diff") => {
                let to = data.get("to").and_then(Value::as_str).unwrap_or("");
                if !to.is_empty() && to != self.node_id() {
                    return;
                }
                if from == self.node_id() {
                    return;
                }
                let mut added = 0usize;
                if let Some(arr) = data.get("chans").and_then(Value::as_array) {
                    for v in arr.iter().take(64) {
                        if self.merge_cache_entry(from, v) {
                            added += 1;
                        }
                    }
                }
                if added > 0 {
                    self.save_channel_cache();
                    cx.effect(eff_notify("social/discover", json!({"count": self.discovered.len(), "exchanged": added})));
                }
            }
            _ => {}
        }
    }

    fn handle_channel_gossip(&mut self, topic: &str, from: &str, data: &Value, anon_delivered: bool, cx: &mut Ctx) {
        let Some(ch) = self.find_channel_by_topic(topic).cloned() else { return };
        let now = self.host.now_ms();
        match data.get("t").and_then(Value::as_str) {
            Some("hi") => {
                let nick = data.get("nick").and_then(Value::as_str).unwrap_or("").to_string();
                if nick.is_empty() {
                    return;
                }
                // 企业频道：被拉黑/需审批但尚未通过的节点，hi 一律忽略
                if !Self::can_participate(&ch, from) {
                    return;
                }
                let is_new = !ch.members.contains_key(from);
                // 兼容旧成员：企业频道里已获准通信但尚不在名册的节点，由管理者补登名册并广播
                if Self::managed(&ch) && self.is_manager(&ch) && !ch.roster.iter().any(|r| r.node_id == from) {
                    if let Some(c) = self.channels.iter_mut().find(|c| c.topic == topic) {
                        Self::roster_upsert(c, from, &nick, "member", "approved", now);
                    }
                    if let Some(c) = self.find_channel_by_topic(topic).cloned() {
                        self.broadcast_roster(cx, &c);
                        self.save_channels();
                    }
                }
                let m = Member {
                    node_id: from.to_string(),
                    nickname: nick,
                    gender: data.get("gender").and_then(Value::as_str).unwrap_or("n").to_string(),
                    avatar_hash: data.get("avatar").and_then(Value::as_str).map(String::from),
                    last_seen_ms: now,
                };
                if let Some(c) = self.channels.iter_mut().find(|c| c.topic == topic) {
                    c.members.insert(from.to_string(), m.clone());
                    c.alone_since_ms = 0;
                }
                // 新成员/重新上线：向对方拉取最近历史消息（后来者不会错过旧消息）
                if is_new {
                    if let Some(c) = self.find_channel_by_topic(topic).cloned() {
                        self.send_history_request(cx, &c);
                    }
                }
                let reply = data.get("re").and_then(Value::as_u64).unwrap_or(0) == 0;
                if reply {
                    let last = self.hi_replied.get(from).copied().unwrap_or(0);
                    if is_new || now.saturating_sub(last) > 10_000 {
                        self.hi_replied.insert(from.to_string(), now);
                        let c = self.find_channel_by_topic(topic).cloned().unwrap();
                        self.send_hi(cx, &c, true);
                        if c.public {
                            self.announce_channel_discovery(cx, &c);
                        }
                    }
                }
                // 拉取对方头像（公开频道才带 avatar 哈希）
                if let (Some(ah), Some(avatar_hash)) = (m.avatar_hash.clone(), m.avatar_hash.clone()) {
                    let _ = ah;
                    if self.find_avatar_cached(&avatar_hash).is_none() {
                        let req_id = format!("avdl-{}", self.host.random_hex(6));
                        let dest = format!("{}/avatars/{}", self.host.storage_dir(), sanitize_file_name(&avatar_hash));
                        self.pending_avatars.insert(req_id.clone(), avatar_hash.clone());
                        cx.effect(eff_blob_download(&req_id, &avatar_hash, &dest));
                    }
                }
                cx.effect(eff_notify("social/members", json!({"channel": ch.name, "join": from, "nickname": m.nickname})));
            }
            Some("bye") => {
                if let Some(c) = self.channels.iter_mut().find(|c| c.topic == topic) {
                    c.members.remove(from);
                }
                cx.effect(eff_notify("social/members", json!({"channel": ch.name, "left": from})));
            }
            Some("ack") => {
                let id = data.get("id").and_then(Value::as_str).unwrap_or("");
                if id.is_empty() {
                    return;
                }
                let to = data.get("to").and_then(Value::as_str).unwrap_or("");
                if !to.is_empty() && to != self.node_id() {
                    return;
                }
                // 只接受当前频道 / 同节点发来的 ACK，避免跨频道伪造
                if to.is_empty() && from == self.node_id() {
                    return;
                }
                self.handle_ack(id, from, cx, "gossip");
            }
            Some("hist_req") => {
                if !Self::can_participate(&ch, from) {
                    return;
                }
                self.handle_hist_req(from, &ch, data, cx)
            }
            Some("hist") => {
                if !Self::can_participate(&ch, from) {
                    return;
                }
                self.handle_history(from, &ch, data, cx)
            }
            Some("join_req") => {
                if from.is_empty() || from == self.node_id() {
                    return;
                }
                let wire_ch = data.get("ch").and_then(Value::as_str).unwrap_or("");
                if !ch.anon && wire_ch != ch.name {
                    return;
                }
                if ch.anon && !wire_ch.is_empty() {
                    return;
                }
                if !self.is_manager(&ch) {
                    return;
                }
                if ch.banned.iter().any(|b| b == from) {
                    self.send_join_decision(cx, &ch, from, false, "已被移出该频道（黑名单）");
                    return;
                }
                if ch.roster.iter().any(|r| r.node_id == from && r.status == "approved") {
                    self.send_join_decision(cx, &ch, from, true, "已是频道成员");
                    return;
                }
                let nick = data.get("nick").and_then(Value::as_str).unwrap_or("").chars().take(48).collect::<String>();
                let nick = if nick.is_empty() { format!("节点 {}", &from.chars().take(8).collect::<String>()) } else { nick };
                if let Some(c) = self.channels.iter_mut().find(|c| c.topic == topic) {
                    if c.approval || Self::managed(c) {
                        Self::roster_upsert(c, from, &nick, "member", "pending", now);
                    } else {
                        // 未开启审批的开放频道：自动通过
                        Self::roster_upsert(c, from, &nick, "member", "approved", now);
                    }
                } else {
                    return;
                }
                let c = self.find_channel_by_topic(topic).cloned().unwrap();
                let auto_ok = !c.approval;
                if auto_ok {
                    self.broadcast_roster(cx, &c);
                    self.send_join_decision(cx, &c, from, true, "开放频道自动通过");
                } else {
                    self.broadcast_roster(cx, &c);
                    self.host.log("info", &format!("[social] 频道 {} 收到 {}（{}）的加入申请，等待审批", c.name, nick, from));
                    self.audit("channel_join_request", &format!("{}/{}", c.name, from), json!({"nickname": nick}), true);
                    cx.effect(eff_notify("social/join_request", json!({"channel": c.name, "node_id": from, "nickname": nick})));
                }
                self.save_channels();
            }
            Some("join_decision") => {
                let me = self.node_id();
                let to = data.get("to").and_then(Value::as_str).unwrap_or("");
                if to != me || from == me {
                    return;
                }
                let allow = data.get("allow").and_then(Value::as_bool).unwrap_or(false);
                let reason = data.get("reason").and_then(Value::as_str).unwrap_or("").to_string();
                // 只接受群主/管理者的决定（群主由 roster 广播或频道 owner_id 得到；无法确定时以首个 allow 为准）
                let authorized = from == ch.owner_id || Self::sender_is_manager(&ch, from) || ch.roster.is_empty();
                if !authorized {
                    return;
                }
                if allow {
                    let my_nick = self.display_nick(&ch);
                    if let Some(c) = self.channels.iter_mut().find(|c| c.topic == topic) {
                        c.pending_join = false;
                        if !c.owner_id.is_empty() && c.owner_id != from && !Self::sender_is_manager(c, from) {
                            // 由管理员批准：记录群主（若尚未知）
                        } else if c.owner_id.is_empty() {
                            c.owner_id = from.to_string();
                        }
                        Self::roster_upsert(c, &me, &my_nick, "member", "approved", now);
                    }
                    let c = self.find_channel_by_topic(topic).cloned().unwrap();
                    self.save_channels();
                    self.audit("channel_join_approved", &format!("{}/{}", c.name, me), json!({"by": from}), true);
                    self.send_hi(cx, &c, false);
                    self.send_history_request(cx, &c);
                    cx.effect(eff_notify("social/channels", json!({"joined": c.name, "approved": true, "pending_approval": false})));
                    cx.effect(eff_notify("social/roster", json!({"channel": c.name, "approved": me, "by": from})));
                } else {
                    let name = ch.name.clone();
                    self.channels.retain(|c| c.topic != topic);
                    self.save_channels();
                    cx.effect(eff_gossip_leave(topic));
                    self.audit("channel_join_denied", &format!("{name}/{}", me), json!({"by": from, "reason": reason}), true);
                    cx.effect(eff_notify("social/join_denied", json!({"channel": name, "reason": reason, "by": from})));
                }
            }
            Some("roster") => {
                // 仅接受群主/管理者广播的名册
                if from == self.node_id() {
                    return;
                }
                let authorized = (!ch.owner_id.is_empty() && from == ch.owner_id) || Self::sender_is_manager(&ch, from);
                if (!ch.owner_id.is_empty() && from == ch.owner_id) || authorized {
                    let owner = data.get("owner").and_then(Value::as_str).unwrap_or("").to_string();
                    let roster: Vec<RosterEntry> = data.get("members").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
                    let banned: Vec<String> = data.get("banned").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
                    if let Some(c) = self.channels.iter_mut().find(|c| c.topic == topic) {
                        if !owner.is_empty() {
                            c.owner_id = owner;
                        }
                        c.approval = data.get("approval").and_then(Value::as_bool).unwrap_or(c.approval);
                        c.readonly = data.get("readonly").and_then(Value::as_bool).unwrap_or(c.readonly);
                        c.roster = roster;
                        c.banned = banned;
                    }
                    self.save_channels();
                    cx.effect(eff_notify("social/roster", json!({"channel": ch.name, "updated": true})));
                }
            }
            Some("kick") => {
                let me = self.node_id();
                let to = data.get("to").and_then(Value::as_str).unwrap_or("");
                if from == me || to.is_empty() || !Self::sender_is_manager(&ch, from) {
                    return;
                }
                if to == me {
                    let name = ch.name.clone();
                    let by = from.to_string();
                    self.channels.retain(|c| c.topic != topic);
                    self.save_channels();
                    cx.effect(eff_gossip_leave(topic));
                    self.audit("channel_kicked", &format!("{name}/{}", me), json!({"by": by}), true);
                    cx.effect(eff_notify("social/kicked", json!({"channel": name, "by": by, "reason": "你已被群主/管理员移出该频道"})));
                } else if let Some(c) = self.channels.iter_mut().find(|c| c.topic == topic) {
                    c.roster.retain(|r| r.node_id != to);
                    c.members.remove(to);
                    if !c.banned.iter().any(|b| b == to) {
                        c.banned.push(to.to_string());
                    }
                    self.save_channels();
                    cx.effect(eff_notify("social/roster", json!({"channel": ch.name, "kicked": to})));
                }
            }
            Some("del") => {
                // 撤回消息：作者本人或群主/管理员可撤回
                if from.is_empty() || from == self.node_id() {
                    return;
                }
                let id = data.get("id").and_then(Value::as_str).unwrap_or("");
                if id.is_empty() {
                    return;
                }
                let wire_ch = data.get("ch").and_then(Value::as_str).unwrap_or("");
                if !ch.anon && wire_ch != ch.name {
                    return;
                }
                if ch.anon && !wire_ch.is_empty() {
                    return;
                }
                let list = self.messages.get(&ch.name).cloned().unwrap_or_default();
                let Some(msg) = list.iter().find(|m| m.id == id).cloned() else { return };
                if !(Self::sender_is_manager(&ch, from) || msg.from == from) {
                    return;
                }
                if let Some(l) = self.messages.get_mut(&ch.name) {
                    l.retain(|m| m.id != id);
                }
                self.save_messages();
                let _ = self.host.call(json!({"op": "msg_delete", "channel": ch.name, "key": id}));
                cx.effect(eff_notify("social/recall", json!({"channel": ch.name, "id": id, "by": from, "remote": true})));
            }
            Some("msg") => {
                if anon_delivered {
                    // 洋葱电路投递的匿名消息：只接受匿名频道；绝不回签名 ACK（否则会暴露接收方与发送者的关系）
                    if !ch.anon || ch.readonly || ch.approval {
                        return;
                    }
                    // 发送者本地节点 ID 不进入该分支：以固定匿名身份入库
                    let msg_id = self.ingest_channel_msg(&ch, ANON_FROM, data, cx);
                    if msg_id.is_empty() {
                        return;
                    }
                    let list = self.messages.get(&ch.name).cloned().unwrap_or_default();
                    if let Some(m) = list.iter().find(|m| m.id == msg_id) {
                        cx.effect(eff_notify("social/message", json!({
                            "channel": ch.name, "message": m, "anon": true
                        })));
                    }
                    return;
                }
                // 自己发出的广播被 gossip 回环/重传回来时直接忽略：本地已在 cmd_send 记账
                if from.is_empty() || from == self.node_id() {
                    return;
                }
                // 匿名频道的消息只能走洋葱电路投递：签名 gossip 到达的 msg 一律丢弃（防身份泄露/降级攻击）
                if ch.anon {
                    return;
                }
                let msg_id = self.ingest_channel_msg(&ch, from, data, cx);
                // 无论是否重复投递都回 ACK（重复包也要让发送方停止重试）
                if !msg_id.is_empty() {
                    cx.effect(eff_gossip_send(
                        &ch.topic,
                        json!({"t": "ack", "id": msg_id, "ch": Self::wire_ch(&ch), "to": from, "ts": now}),
                    ));
                }
            }
            _ => {}
        }
    }

    /// 统一的消息入库逻辑（Gossip 实时消息与离线信箱补投共用）：
    /// 校验频道/权限、去重、下载附件、写入消息库并发出通知；返回消息 id（无效/被拒返回空串）。
    fn ingest_channel_msg(&mut self, ch: &Channel, from: &str, data: &Value, cx: &mut Ctx) -> String {
        if from.is_empty() || from == self.node_id() {
            return String::new();
        }
        let now = self.host.now_ms();
        let wire_ch = data.get("ch").and_then(Value::as_str).unwrap_or("");
        if !ch.anon && wire_ch != ch.name {
            return String::new();
        }
        if ch.anon && !wire_ch.is_empty() {
            return String::new();
        }
        if from == ANON_FROM {
            // 匿名来源无法用节点 ID 做审批/黑名单校验：仅开放型且非只读的匿名频道接受
            if !ch.anon || ch.approval || ch.readonly {
                return String::new();
            }
        } else if !Self::sender_allowed(ch, from) {
            return String::new();
        }
        let mut text = data.get("text").and_then(Value::as_str).unwrap_or("").to_string();
        if text.chars().count() > 64 * 1024 {
            text = text.chars().take(64 * 1024).collect();
        }
        let nick = if ch.anon {
            data.get("nick").and_then(Value::as_str).map(String::from).unwrap_or_else(|| pseudonym(&self.host, &ch.topic, from))
        } else {
            data.get("nick").and_then(Value::as_str).unwrap_or("").to_string()
        };
        if let Some(c) = self.channels.iter_mut().find(|c| c.topic == ch.topic) {
            if from != ANON_FROM {
                if let Some(m) = c.members.get_mut(from) {
                    m.last_seen_ms = now;
                } else {
                    c.members.insert(from.to_string(), Member { node_id: from.to_string(), nickname: nick.clone(), gender: "n".into(), avatar_hash: None, last_seen_ms: now });
                }
            }
            c.alone_since_ms = 0;
        }
        let msg_ts = data.get("ts").and_then(Value::as_u64).unwrap_or(now);
        let msg_id = data
            .get("id")
            .and_then(Value::as_str)
            .map(String::from)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("legacy-{from}-{msg_ts}"));
        let mut atts: Vec<Attachment> = Vec::new();
        let raw_atts: Vec<Attachment> = data
            .get("att")
            .and_then(|v| serde_json::from_value::<Vec<Attachment>>(v.clone()).ok())
            .unwrap_or_default();
        let reply_dir = format!("{}/{}", self.set_download_dir(), sanitize_file_name(&ch.name));
        let existing = self.messages.get(&ch.name).map(|v| v.as_slice()).unwrap_or(&[]);
        let duplicate = has_message(existing, &msg_id, from, msg_ts, &text);
        if !duplicate {
            for mut a in raw_atts.into_iter().take(16) {
                if a.hash.len() != 64 || !a.hash.chars().all(|c| c.is_ascii_hexdigit()) {
                    continue;
                }
                a.name = sanitize_file_name(&a.name);
                if !["image", "video", "audio", "file"].contains(&a.kind.as_str()) {
                    a.kind = kind_from_name(&a.name).to_string();
                }
                if !ch.receive.allows(&a.kind) {
                    self.host.log("info", &format!("[social] 频道 {} 已设置不接收 {} 类型附件，跳过 {}", ch.name, a.kind, a.name));
                    continue;
                }
                let dest = format!("{}/{}", reply_dir, format!("{}-{}", &from.chars().take(6).collect::<String>(), a.name));
                let req_id = format!("dl-{}", self.host.random_hex(8));
                self.pending_downloads.insert(req_id.clone(), (ch.name.clone(), a.clone(), from.to_string()));
                cx.effect(eff_blob_download(&req_id, &a.hash, &dest));
                atts.push(a);
            }
            let msg = Message { id: msg_id.clone(), ts_ms: msg_ts, from: from.to_string(), nickname: nick.clone(), mine: false, text: text.clone(), attachments: atts.clone(), received_ms: 0, client_id: String::new() };
            self.push_message(&ch.name, msg);
            cx.effect(eff_notify(
                "social/message",
                json!({"channel": ch.name, "from": from, "nickname": nick, "text": text, "ts_ms": msg_ts, "id": msg_id, "attachments": atts.iter().map(|a| json!({"name": a.name, "kind": a.kind, "size": a.size, "hash": a.hash})).collect::<Vec<_>>()}),
            ));
        }
        msg_id
    }

    /// 轮询加密信箱：解密发给自己且由 social 发出的离线消息/回执并处理。
    fn poll_mailbox(&mut self, cx: &mut Ctx) {
        let now = self.host.now_ms();
        if now.saturating_sub(self.mailbox_poll_ms) < 3000 {
            return;
        }
        self.mailbox_poll_ms = now;
        let resp = self.host.call(json!({"op": "mailbox_recv", "limit": 50}));
        let items = resp.get("data").and_then(Value::as_array).cloned().unwrap_or_default();
        if !items.is_empty() {
            self.host.log("info", &format!("[social] 加密信箱收到 {} 封离线投递", items.len()));
        }
        for item in items {
            let from = item.get("from").and_then(Value::as_str).unwrap_or("").to_string();
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            let Ok(payload) = serde_json::from_str::<Value>(text) else { continue };
            match payload.get("k").and_then(Value::as_str) {
                Some("social_msg") => {
                    let ch_name = payload.get("ch").and_then(Value::as_str).unwrap_or("").to_string();
                    let body = payload.get("body").cloned().unwrap_or(Value::Null);
                    if ch_name.is_empty() || body.is_null() { continue; }
                    if let Some(ch) = self.find_channel(&ch_name).cloned() {
                        let msg_id = self.ingest_channel_msg(&ch, &from, &body, cx);
                        if msg_id.is_empty() { continue; }
                        // 回执走加密信箱（发送方此刻可能仍离线），同时补发一次 Gossip ACK
                        let ack_payload = json!({"k": "social_ack", "ch": ch.name, "id": msg_id, "ts": now}).to_string();
                        let _ = self.host.call(json!({"op": "mailbox_send", "to": from, "text": ack_payload}));
                        cx.effect(eff_gossip_send(&ch.topic, json!({"t": "ack", "id": msg_id, "ch": Self::wire_ch(&ch), "to": from, "ts": now})));
                        cx.effect(eff_notify("social/mailbox_delivered", json!({"channel": ch.name, "from": from, "id": msg_id})));
                    } else {
                        // 尚未加入该频道：暂存，加入后补投（最多保留 500 条/频道）
                        let q = self.mailbox_deferred.entry(ch_name.clone()).or_default();
                        if q.len() < 500 { q.push(json!({"from": from, "body": body})); }
                        self.save_mailbox_deferred();
                        cx.effect(eff_notify("social/mailbox_deferred", json!({"channel": ch_name, "from": from})));
                    }
                }
                Some("social_ack") => {
                    if let Some(id) = payload.get("id").and_then(Value::as_str) {
                        self.handle_ack(id, &from, cx, "mailbox");
                    }
                }
                _ => {}
            }
        }
        // 补投：频道已加入的暂存离线消息
        if !self.mailbox_deferred.is_empty() {
            let names: Vec<String> = self.mailbox_deferred.keys().cloned().collect();
            for name in names {
                let Some(ch) = self.find_channel(&name).cloned() else { continue };
                let list = self.mailbox_deferred.remove(&name).unwrap_or_default();
                for it in list {
                    let from = it.get("from").and_then(Value::as_str).unwrap_or("").to_string();
                    let body = it.get("body").cloned().unwrap_or(Value::Null);
                    if from.is_empty() || body.is_null() { continue; }
                    let msg_id = self.ingest_channel_msg(&ch, &from, &body, cx);
                    if msg_id.is_empty() { continue; }
                    let ack_payload = json!({"k": "social_ack", "ch": ch.name, "id": msg_id, "ts": now}).to_string();
                    let _ = self.host.call(json!({"op": "mailbox_send", "to": from, "text": ack_payload}));
                    cx.effect(eff_notify("social/mailbox_delivered", json!({"channel": ch.name, "from": from, "id": msg_id, "deferred": true})));
                }
            }
            self.save_mailbox_deferred();
        }
    }

    fn find_avatar_cached(&self, hash: &str) -> Option<String> {
        let p = format!("{}/avatars/{}", self.host.storage_dir(), sanitize_file_name(hash));
        if std::path::Path::new(&p).exists() {
            Some(p)
        } else {
            None
        }
    }

    fn handle_blob_added(&mut self, ev: &Value, cx: &mut Ctx) {
        let req_id = ev.get("req_id").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(hash) = self.pending_avatars.get(&req_id).cloned() {
            if ev.get("ok").and_then(Value::as_bool) == Some(true) {
                self.save_profile();
                self.host.log("info", &format!("[social] 头像已上传到本地 blob 存储 {hash}"));
            } else {
                self.pending_avatars.remove(&req_id);
                self.host.log("warn", &format!("[social] 头像上传失败: {}", ev.get("error").cloned().unwrap_or(Value::Null)));
            }
            return;
        }
        let Some((ch_name, mut att, caption, client_id)) = self.pending_uploads.remove(&req_id) else { return };
        let ok = ev.get("ok").and_then(Value::as_bool) == Some(true);
        if !ok {
            cx.effect(eff_notify("social/upload_failed", json!({"channel": ch_name, "file": att.name, "error": ev.get("error").cloned().unwrap_or(Value::Null)})));
            return;
        }
        att.hash = ev.get("hash").and_then(Value::as_str).unwrap_or("").to_string();
        att.size = ev.get("size").and_then(Value::as_u64).unwrap_or(att.size);
        let Some(ch) = self.find_channel(&ch_name).cloned() else {
            cx.effect(eff_notify("social/upload_failed", json!({"channel": ch_name, "file": att.name, "error": "频道已离开"})));
            return;
        };
        let now = self.host.now_ms();
        let id = self.new_msg_id();
        let msg = Message { id: id.clone(), ts_ms: now, from: self.node_id(), nickname: self.display_nick(&ch), mine: true, text: caption.clone(), attachments: vec![att.clone()], received_ms: 0, client_id: client_id.clone() };
        let body = json!({
            "t": "msg",
            "id": id,
            "ch": if ch.anon { "" } else { ch.name.as_str() },
            "text": caption,
            "nick": msg.nickname,
            "gender": if ch.anon { "n" } else { self.profile.gender.as_str() },
            "ts": now,
            "att": [{"hash": att.hash, "name": att.name, "mime": att.mime, "size": att.size, "kind": att.kind}],
        });
        self.queue_outbox(&id, &ch, body.clone());
        cx.effect(eff_gossip_send(&ch.topic, body));
        self.push_message(&ch.name, msg);
        cx.effect(eff_notify("social/message", json!({"channel": ch.name, "mine": true, "client": client_id, "text": caption, "ts_ms": now, "attachments": [{"name": att.name, "kind": att.kind, "size": att.size, "hash": att.hash}]})));
    }

    fn handle_blob_downloaded(&mut self, ev: &Value, cx: &mut Ctx) {
        let req_id = ev.get("req_id").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(hash) = self.pending_avatars.remove(&req_id) {
            if ev.get("ok").and_then(Value::as_bool) == Some(true) {
                self.host.log("info", &format!("[social] 已缓存成员头像 {hash}"));
            }
            return;
        }
        let Some((ch_name, att, from)) = self.pending_downloads.remove(&req_id) else { return };
        let ok = ev.get("ok").and_then(Value::as_bool) == Some(true);
        let path = ev.get("path").and_then(Value::as_str).unwrap_or("").to_string();
        if ok {
            // 回填消息附件路径
            if let Some(list) = self.messages.get_mut(&ch_name) {
                for m in list.iter_mut().rev() {
                    if m.from == from {
                        for a in m.attachments.iter_mut() {
                            if a.hash == att.hash && a.path.is_none() {
                                a.path = Some(path.clone());
                            }
                        }
                    }
                }
            }
            self.save_messages();
            cx.effect(eff_notify("social/file", json!({"channel": ch_name, "from": from, "name": att.name, "kind": att.kind, "path": path, "ok": true})));
        } else {
            cx.effect(eff_notify("social/file", json!({"channel": ch_name, "from": from, "name": att.name, "kind": att.kind, "ok": false, "error": ev.get("error").cloned().unwrap_or(Value::Null)})));
        }
    }

    fn tick(&mut self, cx: &mut Ctx) {
        self.tick += 1;
        let now = self.host.now_ms();
        // 1) 成员超时下线
        let mut removed_members: Vec<(String, String)> = Vec::new();
        for c in self.channels.iter_mut() {
            let before = c.members.len();
            c.members.retain(|_, m| now.saturating_sub(m.last_seen_ms) < MEMBER_TTL_MS);
            if c.members.len() != before {
                // 有成员超时
            }
            if c.members.len() < before {
                removed_members.push((c.name.clone(), format!("{} -> {}", before, c.members.len())));
            }
        }
        // 2) 非本机创建的频道在其他成员下线超过宽限期后自动清理；本机创建/群主为本机的频道只要本机在线就始终保留，除非手工删除。
        let me = self.node_id();
        let mut to_delete: Vec<Channel> = Vec::new();
        for c in self.channels.iter_mut() {
            let i_am_owner = c.creator || (!c.owner_id.is_empty() && c.owner_id == me);
            if i_am_owner {
                // 创建者在线：频道一直存在并持续广播，等待其他成员加入
                c.alone_since_ms = 0;
                continue;
            }
            if c.members.is_empty() {
                if c.alone_since_ms == 0 {
                    c.alone_since_ms = now;
                }
                let age = now.saturating_sub(c.joined_ms);
                let alone_for = now.saturating_sub(c.alone_since_ms);
                // 仅当频道至少存活过宽限期（或曾经有过成员后全部下线）才删除
                if alone_for >= CHANNEL_GRACE_MS && age >= CHANNEL_GRACE_MS / 2 {
                    to_delete.push(c.clone());
                }
            } else {
                c.alone_since_ms = 0;
            }
        }
        for c in to_delete {
            self.channels.retain(|x| x.topic != c.topic);
            self.host.log("info", &format!("[social] 频道 {} 已无在线成员，自动删除并停止广播", c.name));
            cx.effect(eff_gossip_leave(&c.topic));
            cx.effect(eff_notify("social/channels", json!({"auto_deleted": c.name, "reason": "所有成员均已下线"})));
        }
        if !removed_members.is_empty() {
            self.save_channels();
        }
        // 2.5) 自动删除到期消息：倒计时从本机收到消息的时刻开始（auto_delete_secs=0 表示关闭）
        if self.profile.auto_delete_secs > 0 {
            let ttl_ms = self.profile.auto_delete_secs.saturating_mul(1000);
            let mut changed_ch: Vec<(String, usize)> = Vec::new();
            for (name, list) in self.messages.iter_mut() {
                let before = list.len();
                list.retain(|m| {
                    let seen = if m.received_ms > 0 { m.received_ms } else { m.ts_ms };
                    now.saturating_sub(seen) < ttl_ms
                });
                if list.len() != before {
                    changed_ch.push((name.clone(), before - list.len()));
                }
            }
            if !changed_ch.is_empty() {
                self.save_messages();
                for (name, n) in changed_ch {
                    cx.effect(eff_notify("social/expired", json!({"channel": name, "removed": n, "auto_delete_secs": self.profile.auto_delete_secs})));
                }
            }
        }
        // 2.6) 历史同步请求重试：新加入/刚重启的频道在 20 秒内每 2 秒请求一次历史，直到收到历史或见到在线成员
        if self.tick % 2 == 0 && !self.hist_req_until.is_empty() {
            let pending: Vec<Channel> = self
                .channels
                .iter()
                .filter(|c| {
                    let until = self.hist_req_until.get(&c.name).copied().unwrap_or(0);
                    until > now && c.members.is_empty()
                })
                .cloned()
                .collect();
            for c in pending {
                cx.effect(eff_gossip_send(
                    &c.topic,
                    json!({"t": "hist_req", "ch": Self::wire_ch(&c), "limit": 80, "ts": now}),
                ));
            }
            let names: Vec<String> = self.hist_req_until.keys().cloned().collect();
            for n in names {
                let until = self.hist_req_until.get(&n).copied().unwrap_or(0);
                let has_members = self.find_channel(&n).map(|c| !c.members.is_empty()).unwrap_or(false);
                if until <= now || has_members {
                    self.hist_req_until.remove(&n);
                }
            }
        }
        // 2.8) 可靠消息层（SLA）：每 2 秒重发未被 ACK 的消息；30 秒/8 次仍未确认 → 自动转入优质节点加密信箱离线投递
        if self.tick % 2 == 0 && !self.outbox.is_empty() {
            let mut fallback: Vec<(String, String, u32, String, Value)> = Vec::new();
            let mut to_send: Vec<(String, Value)> = Vec::new();
            let mut dirty = false;
            let mut failed_expired: Vec<String> = Vec::new();
            for e in self.outbox.values_mut() {
                match e.state.as_str() {
                    "mailbox" => {
                        // 已转入加密信箱：由信箱 ACK 驱动；超过 7 天仍未确认则标记 failed
                        if now.saturating_sub(e.created_ms) > 7 * 24 * 3600 * 1000 {
                            e.state = "failed".to_string();
                            e.last_error = "加密信箱 7 天内未收到对方 ACK".to_string();
                            dirty = true;
                        }
                        continue;
                    }
                    "failed" => { continue; }
                    _ => {}
                }
                if now.saturating_sub(e.created_ms) > 30_000 || e.attempts >= 8 {
                    fallback.push((e.id.clone(), e.channel.clone(), e.attempts, e.topic.clone(), e.body.clone()));
                    continue;
                }
                if now.saturating_sub(e.last_send_ms) >= 2000 {
                    e.last_send_ms = now;
                    e.attempts += 1;
                    self.rel_stats.retries_total += 1;
                    to_send.push((e.topic.clone(), e.body.clone()));
                    dirty = true;
                }
            }
            for (topic, body) in to_send {
                cx.effect(eff_gossip_send(&topic, body));
            }
            for (id, ch_name, attempts, _topic, body) in fallback {
                // 离线兜底：写入加密信箱（发给频道成员/名册/群主）
                let (ok_n, err) = match self.find_channel(&ch_name).cloned() {
                    Some(ch) => self.queue_mailbox_fallback(&ch, &body),
                    None => (0, "频道已不存在".to_string()),
                };
                if let Some(e) = self.outbox.get_mut(&id) {
                    if ok_n > 0 {
                        e.state = "mailbox".to_string();
                        e.via = "mailbox".to_string();
                        e.last_error = String::new();
                        self.rel_stats.mailbox_queued += 1;
                        cx.effect(eff_notify("social/mailbox_queued", json!({"channel": ch_name, "id": id, "attempts": attempts, "recipients": ok_n})));
                    } else {
                        e.state = "failed".to_string();
                        e.last_error = format!("30 秒内未收到 ACK 且离线信箱入队失败: {err}");
                        self.rel_stats.failed_total += 1;
                        cx.effect(eff_notify("social/undelivered", json!({"channel": ch_name, "id": id, "attempts": attempts, "reason": e.last_error})));
                    }
                }
                dirty = true;
            }
            // failed 记录只保留最近 200 条，防止无限增长
            if self.outbox.len() > 400 {
                let mut failed_ids: Vec<(u64, String)> = self.outbox.values().filter(|e| e.state == "failed").map(|e| (e.created_ms, e.id.clone())).collect();
                if failed_ids.len() > 200 {
                    failed_ids.sort();
                    let drop_n = failed_ids.len() - 200;
                    let drop: Vec<String> = failed_ids.into_iter().take(drop_n).map(|(_, id)| id).collect();
                    for id in drop { self.outbox.remove(&id); failed_expired.push(id); }
                    dirty = true;
                }
            }
            if dirty {
                self.save_outbox();
                self.save_rel_stats();
            }
        }
        // 2.9) 加密信箱轮询：每 3 秒一次，处理离线消息补投与离线 ACK
        self.poll_mailbox(cx);
        // 3) 周期性：公开频道发现公告 + 频道内 hi 心跳 + 发现表过期清理
        if self.tick % HI_INTERVAL_TICKS == 0 {
            for c in self.channels.clone() {
                if c.pending_join {
                    self.send_join_request(cx, &c);
                    continue;
                }
                self.send_hi(cx, &c, false);
                if !c.approval || self.is_manager(&c) {
                    self.announce_channel_discovery(cx, &c);
                }
            }
            let before = self.discovered.len();
            let now2 = self.host.now_ms();
            // 公开频道缓存 15 分钟无刷新才过期（过期才清除）
            self.discovered.retain(|_, d| now2.saturating_sub(d.last_seen_ms) < CHANNEL_CACHE_MS);
            if self.discovered.len() != before {
                self.save_channel_cache();
                cx.effect(eff_notify("social/discover", json!({"count": self.discovered.len()})));
            }
            // 缓存过旧或为空时，向优质节点刷新一次
            if self.discovered.is_empty() || now2.saturating_sub(self.cache_req_ms) >= CACHE_REQ_THROTTLE_MS {
                self.request_channel_cache(cx, false);
            }
        }
    }
}

fn two_args<'a>(rest: &'a [String], usage: &str) -> Result<(&'a str, &'a str), String> {
    match (rest.first(), rest.get(1)) {
        (Some(a), Some(b)) => Ok((a.as_str(), b.as_str())),
        _ => Err(usage.to_string()),
    }
}

fn random_nickname(host: &Host) -> String {
    let h = host.random_hex(2);
    let n = u16::from_str_radix(&h, 16).unwrap_or(0) % 10000;
    format!("星尘旅人{:04}", n)
}

impl Plugin for SocialPlugin {
    fn new(host: Host) -> Self {
        let mut profile: Profile = serde_json::from_value(host.kv_get("profile")).unwrap_or_default();
        if profile.nickname.trim().is_empty() {
            profile.nickname = random_nickname(&host);
            if profile.gender.is_empty() {
                profile.gender = "n".into();
            }
            profile.updated_ms = host.now_ms();
            host.kv_set("profile", &json!(profile));
        }
        let channels: Vec<Channel> = serde_json::from_value(host.kv_get("channels")).unwrap_or_default();
        let mut messages: BTreeMap<String, Vec<Message>> = serde_json::from_value(host.kv_get("messages")).unwrap_or_default();
        // 与核心消息库（JSONL）合并：以消息库为准补齐 kv 里没有的消息（含其他设备同步来的历史）
        if let Some(chs) = host.call(json!({"op": "msg_channels"})).get("data").and_then(Value::as_array) {
            for c in chs {
                let Some(name) = c.get("channel").and_then(Value::as_str) else { continue };
                let resp = host.call(json!({"op": "msg_query", "channel": name, "limit": 500}));
                let Some(arr) = resp.get("data").and_then(Value::as_array) else { continue };
                let entry = messages.entry(name.to_string()).or_default();
                for v in arr {
                    if let Ok(m) = serde_json::from_value::<Message>(v.clone()) {
                        if !has_message(entry, &m.id, &m.from, m.ts_ms, &m.text) {
                            entry.push(m);
                        }
                    }
                }
            }
        }
        for list in messages.values_mut() {
            dedup_messages(list);
        }
        let discovery_topic = host.topic(DOMAIN_DISCOVER, &[]);
        // 恢复持久化的公开频道缓存（优质节点重启后仍可向新节点推送）
        let mut discovered: BTreeMap<String, DiscoveredChannel> = BTreeMap::new();
        let now0 = host.now_ms();
        if let Some(arr) = host.kv_get("chan_cache").as_array() {
            for v in arr.iter().take(MAX_CACHED_CHANNELS) {
                if let Ok(d) = serde_json::from_value::<DiscoveredChannel>(v.clone()) {
                    if now0.saturating_sub(d.last_seen_ms) < CHANNEL_CACHE_MS && valid_channel_name(&d.name).is_ok() && d.topic.len() == 64 {
                        discovered.insert(d.topic.clone(), d);
                    }
                }
            }
        }
        let outbox: BTreeMap<String, OutboxEntry> = serde_json::from_value(host.kv_get("outbox")).unwrap_or_default();
        let mailbox_deferred: BTreeMap<String, Vec<Value>> = serde_json::from_value(host.kv_get("mailbox_deferred")).unwrap_or_default();
        let rel_stats: ReliableStats = serde_json::from_value(host.kv_get("reliable_stats")).unwrap_or_default();
        SocialPlugin {
            host,
            profile,
            channels,
            messages,
            discovered,
            discovery_topic,
            tick: 0,
            pending_uploads: BTreeMap::new(),
            pending_downloads: BTreeMap::new(),
            pending_avatars: BTreeMap::new(),
            hi_replied: BTreeMap::new(),
            cache_pushed_ms: BTreeMap::new(),
            cache_req_ms: 0,
            cache_reply_nonces: Vec::new(),
            outbox,
            hist_reply_ms: BTreeMap::new(),
            hist_req_until: BTreeMap::new(),
            mailbox_deferred,
            rel_stats,
            mailbox_poll_ms: 0,
        }
    }

    fn command(&mut self, cmd: &str, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        match cmd {
            "meta" => Ok(serde_json::json!({
                "name": "social",
                "title": {"zh": "加密聊天", "en": "Encrypted Chat"},
                "description": {
                    "zh": "加密聊天：公开/匿名频道聊天，图片、视频、文件 P2P 传输，发现规则、头像，消息定时自动删除，多设备同步。",
                    "en": "Anonymous social: public/anonymous channels, P2P text, image, video and file transfer, discovery rules, avatars, timed message auto-delete."
                },
                "icon": "💬", "category": "social",
                "version": env!("CARGO_PKG_VERSION"),
                "upstream": "https://github.com/hktalent/stardust-net",
                "tags": ["chat", "p2p", "social", "channels"], "default_loaded": false,
            })),
            "ui" => Ok(ui_bundle()),
            "whoami" => Ok(self.cmd_whoami()),
            "profile" => self.cmd_profile(args, cx),
            "channel" | "channels" => {
                if cmd == "channels" {
                    Ok(self.channels_view())
                } else {
                    self.cmd_channel(args, cx)
                }
            }
            "discover" => self.cmd_discover(args),
            "send" => self.cmd_send(args, cx),
            "send-file" | "sendfile" => self.cmd_send_file(args, cx),
            "recv" | "messages" | "history" => self.cmd_recv(args),
            "clear" | "purge" => self.cmd_clear(args),
            "recall" | "unsend" => self.cmd_recall(args, cx),
            "export" => self.cmd_export(args),
            "outbox" | "pending" => Ok(json!({"count": self.outbox.len(), "outbox": self.outbox.values().cloned().collect::<Vec<_>>()})),
            "reliable" | "sla" => Ok(self.reliable_status()),
            other => Err(format!("未知命令: {other}（可用: whoami, profile, channel, channels, discover, send, send-file, recv, clear, recall, export, reliable）")),
        }
    }

    fn on_start(&mut self, cx: &mut Ctx) {
        cx.effect(eff_gossip_join(&self.discovery_topic));
        for c in self.channels.clone() {
            cx.effect(eff_gossip_join(&c.topic));
            if c.pending_join {
                // 企业频道：仍在等待审批，重启后重新提交申请（不广播 hi、不拉历史）
                self.send_join_request(cx, &c);
                continue;
            }
            if c.public && self.is_manager(&c) {
                self.announce_channel_discovery(cx, &c);
            }
            self.send_hi(cx, &c, false);
            self.send_history_request(cx, &c);
        }
        // 新上线：向优质节点请求公开频道缓存（缓存由优质节点保存并推送）
        self.request_channel_cache(cx, true);
        self.tick = 0;
    }

    fn on_event(&mut self, ev: &Value, cx: &mut Ctx) {
        match ev.get("type").and_then(Value::as_str) {
            Some("gossip") => {
                let topic = ev.get("topic").and_then(Value::as_str).unwrap_or("").to_string();
                let from = ev.get("from").and_then(Value::as_str).unwrap_or("").to_string();
                let Some(data) = ev.get("data") else { return };
                if topic == self.discovery_topic {
                    self.handle_discovery(&from, data, cx);
                    // 发现主题里的 chan 公告更新后，按规则推送通知
                    if data.get("t").and_then(Value::as_str) == Some("chan") {
                        if let Some(t) = data.get("topic").and_then(Value::as_str) {
                            if let Some(d) = self.discovered.get(t) {
                                if matches_rules(&self.profile.discover_rules, &d.name, &d.owner_nick, &d.desc) {
                                    cx.effect(eff_notify("social/discover", json!({"channel": d.name, "owner_nick": d.owner_nick, "desc": d.desc, "members": d.members})));
                                }
                            }
                        }
                    }
                } else {
                    let anon_delivered = ev.get("anon").and_then(Value::as_bool).unwrap_or(false);
                    self.handle_channel_gossip(&topic, &from, data, anon_delivered, cx);
                }
            }
            Some("blob_added") => self.handle_blob_added(ev, cx),
            Some("blob_downloaded") => self.handle_blob_downloaded(ev, cx),
            // 多端同步：其他设备同步过来的消息（核心消息库已落盘，这里合并进界面状态并通知前端）
            Some("msgstore_synced") => {
                let ch = ev.get("channel").and_then(Value::as_str).unwrap_or("");
                let Some(mv) = ev.get("msg") else { return };
                let Ok(msg) = serde_json::from_value::<Message>(mv.clone()) else { return };
                if ch.is_empty() || self.find_channel(ch).is_none() {
                    return;
                }
                if has_message(self.messages.get(ch).map(|v| v.as_slice()).unwrap_or(&[]), &msg.id, &msg.from, msg.ts_ms, &msg.text) {
                    return;
                }
                let list = self.messages.entry(ch.to_string()).or_default();
                list.push(msg.clone());
                trim_messages(list);
                self.save_messages();
                cx.effect(eff_notify("social/message", json!({
                    "channel": ch, "message": msg, "synced": true
                })));
            }
            Some("tick") => self.tick(cx),
            _ => {}
        }
    }

    fn on_stop(&mut self, _cx: &mut Ctx) {
        self.save_profile();
        self.save_channels();
        self.save_messages();
    }
}

stardust_sdk::export_plugin!(SocialPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    fn ent_channel() -> Channel {
        Channel {
            name: "corp".into(), topic: "t".into(), public: true, anon: false, creator: true, token: None,
            desc: String::new(), receive: ReceiveFilter::default(), joined_ms: 0, members: BTreeMap::new(),
            alone_since_ms: 0, cursor_ts: 0, cursor_id: String::new(), owner_id: "owner".into(),
            approval: true, readonly: false,
            roster: vec![
                RosterEntry { node_id: "owner".into(), nickname: "o".into(), role: "owner".into(), status: "approved".into(), added_ms: 0, updated_ms: 0 },
                RosterEntry { node_id: "m".into(), nickname: "m".into(), role: "member".into(), status: "pending".into(), added_ms: 0, updated_ms: 0 },
            ],
            banned: vec![], pending_join: false,
        }
    }

    #[test]
    fn enterprise_sender_allowed_matrix() {
        let mut ch = ent_channel();
        assert!(SocialPlugin::sender_allowed(&ch, "owner"));
        assert!(!SocialPlugin::sender_allowed(&ch, "m"), "待审批成员不能发言");
        assert!(!SocialPlugin::sender_allowed(&ch, "stranger"), "未申请节点被拒绝");
        SocialPlugin::roster_upsert(&mut ch, "m", "m", "member", "approved", 1);
        assert!(SocialPlugin::sender_allowed(&ch, "m"));
        ch.readonly = true;
        assert!(!SocialPlugin::sender_allowed(&ch, "m"), "公告模式普通成员只读");
        assert!(SocialPlugin::sender_allowed(&ch, "owner"), "公告模式群主可发言");
        SocialPlugin::roster_upsert(&mut ch, "m", "m", "admin", "approved", 2);
        assert!(SocialPlugin::sender_allowed(&ch, "m"), "公告模式管理员可发言");
        ch.readonly = false;
        ch.banned.push("m".into());
        assert!(!SocialPlugin::sender_allowed(&ch, "m"), "黑名单拒绝");
        // 旧数据开放频道（无群主/无名册/非审批/非只读）保持兼容
        let legacy = Channel { owner_id: String::new(), approval: false, readonly: false, roster: vec![], banned: vec![], pending_join: false, ..ent_channel() };
        assert!(SocialPlugin::sender_allowed(&legacy, "anyone"));
        // roster_upsert 不产生重复条目，且更新角色/状态
        SocialPlugin::roster_upsert(&mut ch, "m", "m2", "member", "approved", 3);
        let m: Vec<_> = ch.roster.iter().filter(|r| r.node_id == "m").collect();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].role, "member");
        assert_eq!(m[0].nickname, "m2");
    }

    #[test]
    fn channel_names() {
        assert!(valid_channel_name("general").is_ok());
        assert!(valid_channel_name("星尘-闲聊_1").is_ok());
        assert!(valid_channel_name("").is_err());
        assert!(valid_channel_name("-bad").is_err());
        assert!(valid_channel_name("has space").is_err());
        assert!(valid_channel_name("a/b").is_err());
        assert!(valid_channel_name(&"x".repeat(33)).is_err());
    }

    #[test]
    fn tokens() {
        assert!(valid_token("0123456789abcdef"));
        assert!(!valid_token("short"));
        assert!(!valid_token("zzzzzzzzzzzzzzzz"));
        assert!(valid_token(&"a".repeat(128)));
        assert!(!valid_token(&"a".repeat(129)));
    }

    #[test]
    fn kinds_and_mimes() {
        assert_eq!(kind_from_name("photo.JPG"), "image");
        assert_eq!(kind_from_name("clip.mp4"), "video");
        // 语音/音频附件单独归为 audio，消息里直接内联播放
        assert_eq!(kind_from_name("voice-20261227-101500.weba"), "audio");
        assert_eq!(kind_from_name("song.MP3"), "audio");
        assert_eq!(kind_from_name("clip.ogg"), "audio");
        assert_eq!(kind_from_name("rec.m4a"), "audio");
        assert_eq!(kind_from_name("notes.pdf"), "file");
        assert_eq!(kind_from_name("noext"), "file");
        assert_eq!(mime_from_name("a.png"), "image/png");
        assert_eq!(mime_from_name("voice.weba"), "audio/webm");
        assert_eq!(mime_from_name("song.mp3"), "audio/mpeg");
        assert_eq!(mime_from_name("a.bin"), "application/octet-stream");
    }

    #[test]
    fn sanitize_names() {
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("C:\\Users\\x\\a.txt"), "a.txt");
        assert_eq!(sanitize_file_name("...hidden"), "hidden");
        assert_eq!(sanitize_file_name(""), "file.bin");
        assert_eq!(sanitize_file_name("a\u{0}b.txt"), "ab.txt");
        let long = sanitize_file_name(&format!("{}.txt", "x".repeat(300)));
        assert!(long.chars().count() <= 120);
    }

    #[test]
    fn filters_and_rules() {
        let f = ReceiveFilter::from_csv("image,file").unwrap();
        assert!(f.allows("image"));
        assert!(!f.allows("video"));
        assert!(f.allows("file"));
        let none = ReceiveFilter::from_csv("none").unwrap();
        assert!(!none.allows("image"));
        assert!(ReceiveFilter::from_csv("bogus").is_err());
        let all = ReceiveFilter::default();
        assert_eq!(all.to_vec(), vec!["image", "video", "audio", "file"]);
        // audio 作为独立接收类型：可单独放行，也可随 file 一起放行
        let voice = ReceiveFilter::from_csv("audio").unwrap();
        assert!(voice.allows("audio"));
        assert!(!voice.allows("image"));
        // 只选 image,file 时不收语音
        assert!(!f.allows("audio"));
        // 旧版 profile 里没有 audio 字段时，反序列化默认允许接收语音
        let legacy: ReceiveFilter = serde_json::from_str(r#"{"image":true,"video":true,"file":true}"#).unwrap();
        assert!(legacy.audio);
        let off: ReceiveFilter = serde_json::from_str(r#"{"image":true,"video":true,"file":true,"audio":false}"#).unwrap();
        assert!(!off.allows("audio"));
        assert!(ReceiveFilter::from_csv("image,video,audio,file").unwrap().to_vec().contains(&"audio"));

        assert!(matches_rules(&[], "any", "any", ""));
        assert!(matches_rules(&["星尘".into()], "星尘闲聊", "", ""));
        assert!(matches_rules(&["alice".into()], "room", "Alice-Dev", ""));
        assert!(!matches_rules(&["bob".into()], "room", "alice", "desc"));
    }

    #[test]
    fn auto_delete_parsing_and_defaults() {
        // 默认 60 秒自动删除
        assert_eq!(default_auto_delete_secs(), 60);
        assert_eq!(Profile::default().auto_delete_secs, 60);
        // 缺省字段的旧 profile 也回落到 60
        let p: Profile = serde_json::from_str(r#"{"nickname":"n","gender":"n"}"#).unwrap();
        assert_eq!(p.auto_delete_secs, 60);
        // 每条消息的接收时间戳缺省为 0（旧数据回退到 ts_ms）
        let m: Message = serde_json::from_str(r#"{"ts_ms":1,"from":"a","nickname":"b"}"#).unwrap();
        assert_eq!(m.received_ms, 0);
        // 关闭与合法秒数
        for off in ["off", "OFF", "none", "false", "0", "关闭", " 0 "] {
            assert_eq!(parse_auto_delete(off).unwrap(), 0, "{off}");
        }
        assert_eq!(parse_auto_delete("60").unwrap(), 60);
        assert_eq!(parse_auto_delete("1").unwrap(), 1);
        assert_eq!(parse_auto_delete("86400").unwrap(), 86400);
        // 非法值
        for bad in ["-5", "86401", "abc", "", "1.5"] {
            assert!(parse_auto_delete(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn dedups_duplicate_messages() {
        let mk = |from: &str, ts: u64, text: &str| Message { id: format!("t-{from}-{ts}-{text}"), ts_ms: ts, from: from.into(), nickname: "n".into(), mine: false, text: text.into(), attachments: vec![], received_ms: 0, client_id: String::new() };
        let mut v = vec![mk("a", 1000, "hi"), mk("b", 1000, "hi"), mk("a", 1000, "hi"), mk("a", 1001, "hi"), mk("a", 1000, "yo")];
        dedup_messages(&mut v);
        assert_eq!(v.len(), 4);
        assert!(is_duplicate_message(&v, "a", 1000, "hi"));
        assert!(!is_duplicate_message(&v, "a", 1000, "other"));
    }

    #[test]
    fn trims_messages() {
        let mut v: Vec<Message> = (0..MAX_MESSAGES_PER_CHANNEL + 10)
            .map(|i| Message { id: format!("t-{i}"), ts_ms: i as u64, from: "n".into(), nickname: "x".into(), mine: false, text: format!("{i}"), attachments: vec![], received_ms: 0, client_id: String::new() })
            .collect();
        trim_messages(&mut v);
        assert_eq!(v.len(), MAX_MESSAGES_PER_CHANNEL);
        assert_eq!(v[0].text, "10");
        assert_eq!(v.last().unwrap().text, (MAX_MESSAGES_PER_CHANNEL + 9).to_string());
    }
}
/// 本子模块自带的界面包（HTML 片段 / CSS / JS / 文案）。主程序壳通过 `ui` 命令获取后渲染，
/// 子模块被卸载时整块移除，因此界面天然随子模块存在与消失。
pub fn ui_bundle() -> Value {
    let i18n: Value = serde_json::from_str(include_str!("../ui/ui.i18n.json"))
        .unwrap_or_else(|_| json!({"zh": {}, "en": {}}));
    json!({
        "id": "social",
        "order": 10,
        "icon": "💬",
        "title": {"zh": "加密聊天", "en": "Encrypted Chat"},
        "html": include_str!("../ui/ui.html"),
        "css": include_str!("../ui/ui.css"),
        "js": include_str!("../ui/ui.js"),
        "i18n": i18n,
    })
}
