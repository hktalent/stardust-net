//! 星尘之网子程序：工作成果同步（一期）。
//!
//! 目标：多台设备（公司 / 家里）把若干工作目录互相同步，P2P 直传、端到端加密、无中心服务器；
//! 内置版本历史与一键回滚、设备信任名单、单向模式、内容定义式忽略规则与块级增量传输。
//!
//! 设计：
//! - 一个「同步目录」由 `id + 同步密码` 标识；topic = BLAKE3("stardust.sync.folder.v1", id, 密码)，
//!   不知道密码就无法加入该目录的 gossip topic，天然实现"同步前密码校验"。
//! - 文件索引（rel path / size / mtime / BLAKE3 hash / deleted）经 gossip 分片广播、按「新者胜」合并；
//! - 文件内容经 iroh-blobs 传输：变更文件先 `blob_add` 入本地 blob 存储，对端按需 `blob_download` 到目标路径；
//! - 删除同步：本地删除记录为墓碑（deleted），广播给对端；本地晚于远端的新修改优先（会重新广播）；
//! - 两端同时修改同一文件：本地副本改名保留为 `<文件名>.conflict-<时间戳>` 后落盘远端版本，冲突文件随后也会被同步；
//! - 版本历史：每个文件被索引过的每一份内容都归档到 `<storage>/versions/<目录>/<rel哈希>/`，默认每个路径保留最近 10 版；
//!   `sync versions` 查看、`sync restore` 一键回滚（回滚结果会作为新版本同步给对端）；远端覆盖/删除前先归档旧版本；
//! - 企业级控制：`--mode both|send-only|receive-only` 单向/双向模式；`sync trust` 设备信任名单（非空时只接受名单内设备的同步消息）；
//!   根目录 `.stardustignore`（每行一条规则，`#` 注释）本地忽略且不同步；关键操作写核心审计日志；
//! - 路径安全：拒绝绝对路径、`..`、反斜杠与控制字符，落盘路径必须位于同步目录内。
//!
//! 本子程序不链接任何网络库：网络/存储/哈希全部通过主程序宿主的 effect 与回调完成。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use stardust_sdk::*;
use notify::Watcher;
use std::collections::{BTreeMap, BTreeSet};

pub const DOMAIN_SYNC_FOLDER: &str = "stardust.sync.folder.v1";
/// 扫描/广播间隔（tick，1 tick = 1 秒）。
pub const SCAN_INTERVAL_TICKS: u64 = 4;
/// 对端设备心跳间隔。
pub const HI_INTERVAL_TICKS: u64 = 4;
/// 对端设备过期时间。
pub const PEER_TTL_MS: u64 = 45_000;
/// 单条 gossip 索引分片的最大 JSON 字节数（核心层 gossip 上限默认 1MiB，留足余量）。
pub const MAX_CHUNK_BYTES: usize = 24_000;
/// 多久没有广播过索引就强制重播一次（最终一致：弥补对端暂停/离线期间错过的索引更新）。
pub const INDEX_REBROADCAST_MS: u64 = 20_000;
/// 默认忽略的目录名。
pub const IGNORE_DIRS: &[&str] = &[".git", ".stardust", "node_modules", ".svn", ".hg", "__pycache__"];
/// 块级增量传输：块大小与启用阈值（小于阈值的文件仍走整文件 blob 下载）。
pub const BLOCK_SIZE: usize = 256 * 1024;
pub const BLOCK_MIN_FILE: u64 = 512 * 1024;
/// 等待对端清单的超时（超时后回退整文件 blob 下载）。
pub const MANIFEST_WAIT_MS: u64 = 15000;
/// 块请求重试间隔。
pub const BLOCK_RETRY_MS: u64 = 2500;
/// 默认忽略的文件名/后缀规则。
pub const IGNORE_NAMES: &[&str] = &[".ds_store", "thumbs.db", "desktop.ini"];

// ---------------------------------------------------------------------------
// 数据模型
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Folder {
    pub id: String,
    pub path: String,
    /// 由 id + 同步密码派生的 gossip topic（密码本身不落盘）
    pub topic: String,
    pub enabled: bool,
    #[serde(default)]
    pub ignore: Vec<String>,
    pub added_ms: u64,
    #[serde(skip)]
    pub last_scan_ms: u64,
    #[serde(skip)]
    pub last_broadcast_ms: u64,
    #[serde(skip)]
    pub peers: BTreeMap<String, u64>,
    /// 同步模式：both（默认双向）/ send-only（只发不收）/ receive-only（只收不发，本地改动会被远端覆盖）
    #[serde(default = "default_mode")]
    pub mode: String,
    /// 设备信任名单（设备号列表）。为空 = 知道目录 id + 同步密码即可同步；非空 = 只接受名单内设备。
    #[serde(default)]
    pub trusted: Vec<String>,
    /// 每个路径保留的历史版本数量上限（默认 10）
    #[serde(default = "default_max_versions")]
    pub max_versions: usize,
    /// 版本保留策略（P0）：按时间保留，0 = 不按时间清理（单位：天）
    #[serde(default)]
    pub max_age_days: u64,
    /// 版本保留策略（P0）：版本库总大小上限（字节），0 = 不限；超出时从最旧版本开始删
    #[serde(default)]
    pub max_bytes: u64,
    /// 选择性同步（P1）：只同步这些子路径（相对路径或目录前缀，如 `docs`、`src/app`）；空 = 全部
    #[serde(default)]
    pub selected: Vec<String>,
    /// 全球发现（v16）：把目录 ID 匿名广播到全局发现主题，便于经种子/优质节点发现同目录设备
    #[serde(default)]
    pub discover: bool,
    /// 发现/会合中继（v16）：为发现的目录缓存设备在线信息并应答 `who` 查询
    #[serde(default)]
    pub relay: bool,
    /// 带宽上限（kbps，0 = 不限）；同时作用于块请求节奏与服务端出块字节数（P1 限速）
    #[serde(default)]
    pub limit_kbps: u64,
}

pub fn default_mode() -> String {
    "both".to_string()
}
pub fn default_max_versions() -> usize {
    10
}

/// 一条文件历史版本（内容存放在 `<storage>/versions/<folder>/<rel哈希>/<id>.bin`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VersionEntry {
    pub id: String,
    pub rel: String,
    pub ts_ms: u64,
    pub size: u64,
    pub hash: String,
    /// local（本地新内容）/ remote（远端同步落盘）/ remote-overwrite（远端覆盖前的本地内容）/
    /// deleted-local（同步删除前的本地内容）/ conflict-local（冲突另存前的本地内容）/ restored（回滚产生）
    pub by: String,
    /// 校验链（P2）：前一个版本的内容哈希（空 = 链根）；chain = blake3(prev + "|" + hash)
    #[serde(default)]
    pub prev: String,
    #[serde(default)]
    pub chain: String,
}

/// 每个同步目录的运行统计（用于 `sync stats` 与界面展示）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SyncStats {
    pub files_uploaded: u64,
    pub files_downloaded: u64,
    pub bytes_uploaded: u64,
    pub bytes_downloaded: u64,
    pub blocks_sent: u64,
    pub blocks_received: u64,
    pub conflicts: u64,
    pub deletes: u64,
    pub versions_archived: u64,
    pub restores: u64,
    #[serde(default)]
    pub last_event_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Entry {
    pub size: u64,
    pub mtime_ms: u64,
    pub hash: String,
    #[serde(default)]
    pub deleted: bool,
    /// 权限位（Unix mode & 0o7777；0 = 未知/不保留，兼容旧端）
    #[serde(default)]
    pub mode: u32,
    /// 文件创建时间 ms（best-effort：Unix birthtime，0 = 未知；仅记录/展示，不回写）
    #[serde(default)]
    pub btime_ms: u64,
    /// 条目类型：空/`file` = 普通文件，`symlink` = 符号链接（跨平台文件语义，兼容旧端）
    #[serde(default)]
    pub kind: String,
    /// 符号链接目标（仅 kind == "symlink"）
    #[serde(default)]
    pub link: String,
    /// 属主 UID/GID（Unix，best-effort；None = 不保留）
    #[serde(default)]
    pub uid: Option<u32>,
    #[serde(default)]
    pub gid: Option<u32>,
    /// 扩展属性与 POSIX ACL（Linux 的 system.posix_acl_access/default 即 ACL）：name -> hex(value)
    #[serde(default)]
    pub xattrs: BTreeMap<String, String>,
}
impl Entry {
    pub fn is_symlink(&self) -> bool { self.kind == "symlink" }
    pub fn is_file(&self) -> bool { self.kind.is_empty() || self.kind == "file" }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct FolderIndex {
    pub files: BTreeMap<String, Entry>,
    pub clock: u64,
}

#[derive(Debug, Clone)]
struct PendingDownload {
    folder_id: String,
    rel: String,
    hash: String,
    size: u64,
    mtime_ms: u64,
    mode: u32,
    btime_ms: u64,
    dest: String,
    /// 已重试次数
    attempts: u32,
    /// 完整远端条目（用于回写属主/xattr/ACL/软链等文件语义）
    full: Entry,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileManifest {
    pub hash: String,
    pub size: u64,
    pub block_size: u64,
    pub blocks: Vec<String>,
    /// 是否内容定义分块（CDC）：块边界由内容 gear 哈希决定，改一处只重传受影响块
    #[serde(default)]
    pub cdc: bool,
    /// 每个块的长度（CDC 必需；旧端固定块清单为空，回退 block_size 均分）
    #[serde(default)]
    pub sizes: Vec<u64>,
}

#[derive(Debug, Clone)]
struct BlockWait {
    folder_id: String,
    rel: String,
    hash: String,
    size: u64,
    mtime_ms: u64,
    mode: u32,
    btime_ms: u64,
    dest: String,
    first_req_ms: u64,
    full: Entry,
}

#[derive(Debug, Clone)]
struct BlockDownload {
    folder_id: String,
    rel: String,
    hash: String,
    size: u64,
    mtime_ms: u64,
    mode: u32,
    btime_ms: u64,
    dest: String,
    manifest: FileManifest,
    have: Vec<bool>,
    /// 已在途（已发出请求但尚未收到）的块号 -> 请求时间 ms，避免重复请求同一块
    inflight: BTreeMap<usize, u64>,
    last_req_ms: u64,
    attempts: u32,
    full: Entry,
}

#[derive(Debug, Clone, Default)]
struct ChunkBuffer {
    total: usize,
    parts: Vec<Option<Vec<(String, Entry)>>>,
}

// ---------------------------------------------------------------------------
// 纯函数助手（可单测）
// ---------------------------------------------------------------------------

/// 规划块请求（类 BitTorrent 分片并发调度）：把缺失块按每组至多 `cap` 块切分，轮询分配给多个已知提供方（最多 8 个），
/// 返回 `(目标提供方, 块号列表)`；没有任何提供方时返回单个 `(None, 块列表)` 走广播兼容路径。
/// `attempts` 用于重试时轮换起始提供方，避免一直撞在同一个离线节点上。
pub fn plan_block_requests(missing: &[usize], providers: &[String], attempts: u32, cap: usize) -> Vec<(Option<String>, Vec<usize>)> {
    const MAX_GROUPS: usize = 8;
    let cap = cap.max(1);
    let miss: Vec<usize> = missing.iter().copied().take(cap.saturating_mul(MAX_GROUPS)).collect();
    if miss.is_empty() {
        return Vec::new();
    }
    if providers.is_empty() {
        return vec![(None, miss.into_iter().take(cap).collect())];
    }
    let n = providers.len().min(MAX_GROUPS);
    let rot = (attempts as usize) % n;
    let mut out = Vec::new();
    for (gi, chunk) in miss.chunks(cap).enumerate() {
        if gi >= MAX_GROUPS { break; }
        let p = providers[(rot + gi) % n].clone();
        out.push((Some(p), chunk.to_vec()));
    }
    out
}

pub fn valid_folder_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 40 {
        return Err("同步目录 id 长度需为 1~40".into());
    }
    if !id.chars().next().unwrap().is_ascii_alphanumeric() {
        return Err("同步目录 id 需以字母或数字开头".into());
    }
    for c in id.chars() {
        if !(c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err(format!("同步目录 id 含非法字符 {c:?}（只允许字母、数字、-、_）"));
        }
    }
    Ok(())
}

/// 校验并规范化相对路径；拒绝绝对路径、盘符、`..`、反斜杠、控制字符。
pub fn safe_rel(rel: &str) -> Result<String, String> {
    if rel.is_empty() || rel.len() > 1024 {
        return Err("路径为空或过长".into());
    }
    if rel.contains('\\') {
        return Err("路径不能包含反斜杠".into());
    }
    if rel.starts_with('/') {
        return Err("拒绝绝对路径".into());
    }
    if rel.contains('\0') || rel.chars().any(|c| c.is_control()) {
        return Err("路径含控制字符".into());
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in rel.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return Err("拒绝 .. 路径穿越".into()),
            _ => {
                // Windows 盘符 / 保留名
                if seg.len() >= 2 && seg.as_bytes()[1] == b':' && seg.as_bytes()[0].is_ascii_alphabetic() {
                    return Err("拒绝盘符路径".into());
                }
                parts.push(seg);
            }
        }
    }
    if parts.is_empty() {
        return Err("路径为空".into());
    }
    Ok(parts.join("/"))
}

/// 是否被忽略规则命中。`ignore` 是用户附加规则（子串或 `*.ext` 后缀，大小写不敏感）。
/// gitignore 风格通配：`*`/`?` 在单段内匹配，`**` 跨目录（匹配 0..n 个路径段）。
fn glob_match(pat: &str, s: &str) -> bool {
    fn seg(p: &[u8], s: &[u8]) -> bool {
        let (mut pi, mut si, mut star, mut mark) = (0usize, 0usize, usize::MAX, 0usize);
        while si < s.len() {
            if pi < p.len() && (p[pi] == b'?' || p[pi] == s[si]) { pi += 1; si += 1; }
            else if pi < p.len() && p[pi] == b'*' { star = pi; mark = si; pi += 1; }
            else if star != usize::MAX { pi = star + 1; mark += 1; si = mark; }
            else { return false; }
        }
        while pi < p.len() && p[pi] == b'*' { pi += 1; }
        pi == p.len()
    }
    fn rec(p: &[&str], t: &[&str]) -> bool {
        if p.is_empty() { return t.is_empty(); }
        if p[0] == "**" {
            for k in 0..=t.len() {
                if rec(&p[1..], &t[k..]) { return true; }
            }
            return false;
        }
        if t.is_empty() { return false; }
        if seg(p[0].as_bytes(), t[0].as_bytes()) { rec(&p[1..], &t[1..]) } else { false }
    }
    let pv: Vec<&str> = pat.split('/').filter(|x| !x.is_empty()).collect();
    let tv: Vec<&str> = s.split('/').filter(|x| !x.is_empty()).collect();
    rec(&pv, &tv)
}

/// 单条 ignore 规则是否命中（`rel` 为小写相对路径，`name` 为小写文件名）。
fn ignore_rule_hits(pat: &str, rel: &str, name: &str) -> bool {
    if pat.is_empty() { return false; }
    let dir_only = pat.ends_with('/');
    let pat = pat.trim_end_matches('/');
    if pat.is_empty() { return false; }
    let anchored = pat.starts_with('/');
    let pat = pat.trim_start_matches('/');
    let segs: Vec<&str> = rel.split('/').collect();
    if dir_only {
        // 目录规则：命中路径中任一祖先目录
        let mut acc = String::new();
        for (i, seg) in segs.iter().enumerate() {
            if i == segs.len() - 1 { break; }
            if !acc.is_empty() { acc.push('/'); }
            acc.push_str(seg);
            let hit = if !pat.contains('/') { glob_match(pat, seg) } else { glob_match(pat, &acc) };
            if hit { return true; }
        }
        return false;
    }
    if !pat.contains('/') {
        // 无斜杠：匹配文件名或任一目录段；纯字面规则同时保留旧版的子串匹配语义（如 `secret` 命中 `my-secret.txt`）
        if !pat.contains('*') && !pat.contains('?') && rel.contains(pat) {
            return true;
        }
        segs.iter().any(|seg| glob_match(pat, seg)) || glob_match(pat, name)
    } else if anchored {
        glob_match(pat, rel)
    } else {
        glob_match(pat, rel)
    }
}

pub fn is_ignored(rel: &str, name: &str, ignore: &[String]) -> bool {
    let lower_name = name.to_ascii_lowercase();
    if IGNORE_NAMES.contains(&lower_name.as_str()) {
        return true;
    }
    if lower_name.ends_with(".tmp") || lower_name.ends_with(".swp") || lower_name.ends_with(".part") || lower_name.ends_with(".crdownload") || lower_name.starts_with("~$") || lower_name.starts_with(".~") {
        return true;
    }
    let lower_rel = rel.to_ascii_lowercase();
    // 规则按顺序求值，后命中的规则覆盖前者；`!` 前缀取反（重新纳入同步）；支持 `**` 跨目录通配
    let mut ignored = false;
    for rule in ignore {
        let r = rule.trim().to_ascii_lowercase();
        if r.is_empty() || r.starts_with('#') {
            continue;
        }
        let (neg, pat) = if let Some(rest) = r.strip_prefix('!') { (true, rest.trim()) } else { (false, r.as_str()) };
        let pat = pat.strip_prefix("./").unwrap_or(pat);
        if ignore_rule_hits(pat, &lower_rel, &lower_name) {
            ignored = !neg;
        }
    }
    ignored
}

/// 相对路径所在目录（posix 风格），顶层文件返回空串。
pub fn rel_parent(rel: &str) -> String {
    match rel.rfind('/') {
        Some(i) => rel[..i].to_string(),
        None => String::new(),
    }
}

/// 本地文件系统路径 -> 索引相对路径（`/` 分隔）。
pub fn to_rel(root: &std::path::Path, path: &std::path::Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut out = Vec::new();
    for c in rel.components() {
        match c {
            std::path::Component::Normal(s) => out.push(s.to_str()?.to_string()),
            _ => return None,
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join("/"))
    }
}

/// 冲突副本名：`a.txt` -> `a.conflict-<ts>.txt`。
/// 读取同步目录根部的 `.stardustignore`（每行一条规则，`#` 开头为注释，支持 `!` 取反前的简单子集：与 `--ignore` 同语法）。
pub fn load_ignore_file(root: &std::path::Path) -> Vec<String> {
    let p = root.join(".stardustignore");
    let Ok(text) = std::fs::read_to_string(&p) else { return Vec::new() };
    text.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.to_string())
        .take(500)
        .collect()
}

/// 设备信任判断：名单为空表示开放（知道密码即可同步），否则只接受名单内设备号。
pub fn trusted_ok(trusted: &[String], from: &str) -> bool {
    trusted.is_empty() || trusted.iter().any(|t| t == from)
}

/// 归一化同步模式；未知值回退 both。
pub fn norm_mode(mode: &str) -> String {
    match mode.trim().to_ascii_lowercase().as_str() {
        "send-only" | "sendonly" | "send_only" | "send" | "up" => "send-only".into(),
        "receive-only" | "receiveonly" | "receive_only" | "recv" | "down" => "receive-only".into(),
        _ => "both".into(),
    }
}

/// 版本裁剪计划：返回某路径超出 `keep` 条时需要删除的最旧版本（按 ts_ms 升序）。
pub fn prune_plan(entries: &[VersionEntry], rel: &str, keep: usize) -> Vec<VersionEntry> {
    let keep = keep.max(1);
    let mut mine: Vec<&VersionEntry> = entries.iter().filter(|e| e.rel == rel).collect();
    if mine.len() <= keep {
        return Vec::new();
    }
    mine.sort_by(|a, b| a.ts_ms.cmp(&b.ts_ms).then(a.id.cmp(&b.id)));
    let drop_n = mine.len() - keep;
    mine.into_iter().take(drop_n).cloned().collect()
}

pub fn conflict_name(rel: &str, ts: u64) -> String {
    let (dir, name) = match rel.rfind('/') {
        Some(i) => (&rel[..=i], &rel[i + 1..]),
        None => ("", rel),
    };
    let tagged = match name.rfind('.') {
        Some(i) if i > 0 => format!("{}.conflict-{}{}", &name[..i], ts, &name[i..]),
        _ => format!("{name}.conflict-{ts}"),
    };
    format!("{dir}{tagged}")
}


// ---------------------------------------------------------------------------
// 块级 rsync 增量：清单 / 块缓存 / 组装（纯函数，可单测）
// ---------------------------------------------------------------------------

pub fn blake3_hex(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

/// 本地块缓存目录：`<同步目录>/.stardust/blocks`（`.stardust` 已在忽略列表，不会被同步）。
pub fn block_cache_dir(root: &std::path::Path) -> std::path::PathBuf {
    root.join(".stardust").join("blocks")
}

pub fn block_cache_path(root: &std::path::Path, hash: &str) -> std::path::PathBuf {
    block_cache_dir(root).join(hash)
}

/// 内容定义分块（CDC）参数：最小 64KB / 平均 256KB / 最大 1MB（FastCDC 风格 gear 哈希）。
pub const CDC_MIN: usize = 64 * 1024;
pub const CDC_AVG_MASK: u64 = (1 << 18) - 1;
// 上限 512KB：单块 base64 后 < 700KB，保证能装进 GossipHub 单条 ≤1MB 的消息上限
pub const CDC_MAX: usize = 512 * 1024;

/// 固定 256 字节 gear 指纹表（由 splitmix64 确定性生成，双端一致）。
fn gear_table() -> [u64; 256] {
    let mut t = [0u64; 256];
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    for slot in t.iter_mut() {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        *slot = z ^ (z >> 31);
    }
    t
}

/// 流式读取文件，按内容定义边界切块并计算整文件/每块 BLAKE3。
/// 小文件（不足 CDC_MIN）只有一个块；块边界只依赖内容，不依赖路径或偏移。
pub fn manifest_of_file(path: &std::path::Path, _block_size: usize) -> std::io::Result<FileManifest> {
    use std::io::Read;
    let mut f = std::io::BufReader::new(std::fs::File::open(path)?);
    let gear = gear_table();
    let mut blocks = Vec::new();
    let mut sizes = Vec::new();
    let mut whole = blake3::Hasher::new();
    let mut size = 0u64;
    let mut cur: Vec<u8> = Vec::with_capacity(CDC_AVG_MASK as usize);
    let mut h: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 { break; }
        for &b in &buf[..n] {
            cur.push(b);
            whole.update(&[b]);
            size += 1;
            h = (h << 1).wrapping_add(gear[b as usize]);
            if cur.len() >= CDC_MAX || (cur.len() >= CDC_MIN && (h & CDC_AVG_MASK) == 0) {
                blocks.push(blake3_hex(&cur));
                sizes.push(cur.len() as u64);
                cur.clear();
                h = 0;
            }
        }
    }
    if !cur.is_empty() {
        blocks.push(blake3_hex(&cur));
        sizes.push(cur.len() as u64);
    }
    Ok(FileManifest { hash: whole.finalize().to_hex().to_string(), size, block_size: (CDC_AVG_MASK + 1) as u64, blocks, cdc: true, sizes })
}

/// 兼容旧端/旧清单：按清单描述读取第 index 个块（CDC 用 sizes 计算偏移，旧格式退回固定 block_size）。
pub fn read_manifest_block(path: &std::path::Path, mf: &FileManifest, index: usize) -> Option<(Vec<u8>, String)> {
    use std::io::{Read, Seek, SeekFrom};
    if index >= mf.blocks.len() { return None; }
    let (offset, len): (u64, usize) = if mf.cdc && mf.sizes.len() == mf.blocks.len() {
        let off: u64 = mf.sizes[..index].iter().sum();
        (off, mf.sizes[index] as usize)
    } else {
        let bs = mf.block_size.max(1);
        (index as u64 * bs, bs as usize)
    };
    let mut f = std::fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        let n = f.read(&mut buf[filled..]).ok()?;
        if n == 0 { break; }
        filled += n;
    }
    if filled == 0 { return None; }
    buf.truncate(filled);
    let h = blake3_hex(&buf);
    Some((buf, h))
}

/// 读取指定块（旧固定分块接口，保留兼容与单测）；索引越界返回 None。返回 (原始字节, blake3 hex)。
pub fn read_block(path: &std::path::Path, block_size: usize, index: usize) -> Option<(Vec<u8>, String)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    f.seek(SeekFrom::Start((index as u64) * block_size as u64)).ok()?;
    let mut buf = vec![0u8; block_size];
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = f.read(&mut buf[filled..]).ok()?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    if filled == 0 {
        return None;
    }
    buf.truncate(filled);
    let h = blake3_hex(&buf);
    Some((buf, h))
}

/// 计算本地已有哪些块（块缓存命中或现有本地文件对应块哈希一致），返回缺失下标。
/// CDC 下跨位置内容匹配：本地清单任何位置出现同一块哈希都可复用（rsync 滚动匹配效果）。
pub fn missing_blocks(root: &std::path::Path, rel: &str, manifest: &FileManifest) -> Vec<usize> {
    let avg = manifest.block_size.max(1) as usize;
    let abs = root.join(rel);
    let local_manifest = if abs.is_file() { manifest_of_file(&abs, avg).ok() } else { None };
    let local_hashes: std::collections::HashSet<&str> = local_manifest.as_ref().map(|lm| lm.blocks.iter().map(String::as_str).collect()).unwrap_or_default();
    let mut missing = Vec::new();
    for (i, h) in manifest.blocks.iter().enumerate() {
        if block_cache_path(root, h).is_file() {
            continue;
        }
        if local_hashes.contains(h.as_str()) {
            continue;
        }
        missing.push(i);
    }
    missing
}

/// 将本地现有文件中哈希匹配的块复制进块缓存（增量：未变化的块不传输；CDC 支持内容在文件内移位）。
pub fn seed_cache_from_local(root: &std::path::Path, rel: &str, manifest: &FileManifest) {
    let avg = manifest.block_size.max(1) as usize;
    let abs = root.join(rel);
    if !abs.is_file() {
        return;
    }
    let Ok(local) = manifest_of_file(&abs, avg) else { return };
    // 本地块哈希 -> 本地块下标
    let mut idx_by_hash: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (i, h) in local.blocks.iter().enumerate() {
        idx_by_hash.entry(h.as_str()).or_insert(i);
    }
    let _ = std::fs::create_dir_all(block_cache_dir(root));
    for h in &manifest.blocks {
        let cache = block_cache_path(root, h);
        if cache.is_file() {
            continue;
        }
        let Some(li) = idx_by_hash.get(h.as_str()).copied() else { continue };
        let Some((bytes, bh)) = read_manifest_block(&abs, &local, li) else { continue };
        if bh == *h {
            let _ = std::fs::write(&cache, &bytes);
        }
    }
}

/// 从块缓存组装目标文件：先写 `.stardust/<tmp>`，再原子 rename 到目标路径。
pub fn assemble_from_cache(root: &std::path::Path, dest: &std::path::Path, manifest: &FileManifest) -> Result<(), String> {
    use std::io::Write;
    let tmp_dir = root.join(".stardust");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| e.to_string())?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = tmp_dir.join(format!("assemble-{}-{}.part", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)));
    let mut out = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    let mut whole = blake3::Hasher::new();
    for h in &manifest.blocks {
        let data = std::fs::read(block_cache_path(root, h)).map_err(|e| format!("缺少块 {h}: {e}"))?;
        if blake3_hex(&data) != *h {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("块校验失败 {h}"));
        }
        whole.update(&data);
        out.write_all(&data).map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())?;
    drop(out);
    let got = whole.finalize().to_hex().to_string();
    if got != manifest.hash {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("组装后整文件校验失败: {got} != {}", manifest.hash));
    }
    std::fs::rename(&tmp, dest).map_err(|e| e.to_string())?;
    Ok(())
}

/// 把索引条目按 JSON 体积分片。
pub fn chunk_entries(entries: &[(String, Entry)], max_bytes: usize) -> Vec<Vec<(String, Entry)>> {
    let mut chunks: Vec<Vec<(String, Entry)>> = Vec::new();
    let mut cur: Vec<(String, Entry)> = Vec::new();
    let mut cur_len = 2usize;
    for (rel, e) in entries {
        let item_len = serde_json::to_string(&json!([rel, e])).map(|s| s.len()).unwrap_or(64) + 1;
        if !cur.is_empty() && cur_len + item_len > max_bytes {
            chunks.push(std::mem::take(&mut cur));
            cur_len = 2;
        }
        cur.push((rel.clone(), e.clone()));
        cur_len += item_len;
    }
    if !cur.is_empty() || chunks.is_empty() {
        chunks.push(cur);
    }
    chunks
}

/// 合并规则：远端条目 vs 本地条目的决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeDecision {
    /// 无需动作（已一致或本地更新）
    Keep,
    /// 需要向远端下载文件并落盘
    Download,
    /// 本地存在冲突修改：先保留冲突副本再下载远端
    ConflictThenDownload,
    /// 需要删除本地文件（远端墓碑且不旧于本地）
    Delete,
}

pub fn decide(local: Option<&Entry>, remote: &Entry) -> MergeDecision {
    match (local, remote.deleted) {
        // 远端删除
        (None, true) => MergeDecision::Keep,
        (Some(l), true) => {
            if l.deleted {
                MergeDecision::Keep
            } else if remote.mtime_ms >= l.mtime_ms {
                MergeDecision::Delete
            } else {
                MergeDecision::Keep
            }
        }
        // 远端存在
        (None, false) => MergeDecision::Download,
        (Some(l), false) => {
            if l.deleted {
                // 本地删除 vs 远端存在：新建时间（mtime）新者胜
                if remote.mtime_ms >= l.mtime_ms {
                    MergeDecision::Download
                } else {
                    MergeDecision::Keep
                }
            } else if l.hash == remote.hash {
                MergeDecision::Keep
            } else if remote.mtime_ms > l.mtime_ms {
                if l.mtime_ms > 0 && l.size > 0 {
                    MergeDecision::ConflictThenDownload
                } else {
                    MergeDecision::Download
                }
            } else {
                MergeDecision::Keep
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 插件
// ---------------------------------------------------------------------------

pub struct SyncPlugin {
    host: Host,
    folders: Vec<Folder>,
    indexes: BTreeMap<String, FolderIndex>,
    /// 哈希缓存：`rel|size|mtime` -> hash
    hash_cache: BTreeMap<String, String>,
    pending_downloads: BTreeMap<String, PendingDownload>,
    /// 下载失败后的重试队列：(到期时间 ms, 任务)
    retry_downloads: Vec<(u64, PendingDownload)>,
    pending_uploads: BTreeMap<String, (String, String)>,
    upload_done: BTreeSet<String>,
    chunks: BTreeMap<String, ChunkBuffer>,
    tick: u64,
    /// 已广播索引的签名（folder_id -> 上次广播的 entries 摘要），避免重复广播
    last_sent_sig: BTreeMap<String, u64>,
    /// 块级增量：等待对端文件清单的下载（key = folder|rel|hash）
    block_wait: BTreeMap<String, BlockWait>,
    /// 块级增量：进行中的块下载（key = folder|rel|hash）
    block_downloads: BTreeMap<String, BlockDownload>,
    /// 块级增量：已知持有某文件清单的对等端（key = folder|rel|hash -> 节点集合），用于多提供方并行拉块
    blk_owners: BTreeMap<String, BTreeSet<String>>,
    /// 原生文件系统事件监听（macOS FSEvents / Linux inotify / Windows ReadDirectoryChangesW），key = folder id
    watchers: BTreeMap<String, notify::RecommendedWatcher>,
    /// 被原生 watcher 标记为有变化的目录
    dirty: std::sync::Arc<std::sync::Mutex<BTreeSet<String>>>,
    /// 版本历史索引（folder_id -> 版本条目列表）
    versions: BTreeMap<String, Vec<VersionEntry>>,
    /// 每个目录的运行统计
    stats: BTreeMap<String, SyncStats>,
    stats_dirty: bool,
    /// 下载热路径不再每文件重写整份索引/哈希缓存，改为脏标记 + tick 定时合并落盘
    dirty_indexes: BTreeSet<String>,
    hash_cache_dirty: bool,
    /// 全球发现/会合中继：已知目录 `directory_id -> {name, relay, devices:{node:ts}, updated_ms}`
    discovered: BTreeMap<String, Value>,
    /// 清单缓存（P0 性能）：`folder|rel` -> (size, mtime_ms, manifest)，避免每个 blk_req 都重算整文件哈希
    man_cache: BTreeMap<String, (u64, u64, FileManifest)>,
    /// 限速状态：folder_id -> (窗口起始 ms, 本窗口已发出字节)
    serve_rate: BTreeMap<String, (u64, u64)>,
    /// 是否已加入全局发现主题
    discover_joined: bool,
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

impl SyncPlugin {
    fn node_id(&self) -> String {
        self.host.node_info().get("node_id").and_then(Value::as_str).unwrap_or("").to_string()
    }

    fn save_folders(&self) {
        self.host.kv_set("folders", &json!(self.folders));
    }

    fn index_key(id: &str) -> String {
        format!("index/{id}")
    }

    fn save_index(&self, id: &str) {
        if let Some(idx) = self.indexes.get(id) {
            self.host.kv_set(&Self::index_key(id), &json!(idx));
        }
    }

    fn save_hash_cache(&self) {
        // 只保存最近 5000 条，防止无限膨胀
        if self.hash_cache.len() > 5000 {
            let keep: BTreeMap<String, String> = self.hash_cache.iter().rev().take(4000).map(|(k, v)| (k.clone(), v.clone())).collect();
            self.host.kv_set("hash_cache", &json!(keep));
        } else {
            self.host.kv_set("hash_cache", &json!(self.hash_cache));
        }
    }

    fn derive_topic(&self, id: &str, secret: &str) -> String {
        self.host.topic(DOMAIN_SYNC_FOLDER, &[id, secret])
    }

    fn folder(&self, id: &str) -> Option<&Folder> {
        self.folders.iter().find(|f| f.id == id)
    }

    // -----------------------------------------------------------------------
    // 命令
    // -----------------------------------------------------------------------

    /// 为同步目录安装/重建原生文件系统事件 watcher（回调只做轻量标记，实际扫描在 tick 中执行）。
    fn ensure_watcher(&mut self, f: &Folder) {
        self.watchers.remove(&f.id);
        if !f.enabled {
            return;
        }
        let dirty = self.dirty.clone();
        let id = f.id.clone();
        let mut watcher = match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if res.is_ok() {
                if let Ok(mut d) = dirty.lock() {
                    d.insert(id.clone());
                }
            }
        }) {
            Ok(w) => w,
            Err(e) => {
                self.host.log("warn", &format!("[sync] 原生 watcher 创建失败 {}: {e}", f.id));
                return;
            }
        };
        if let Err(e) = watcher.watch(std::path::Path::new(&f.path), notify::RecursiveMode::Recursive) {
            self.host.log("warn", &format!("[sync] 原生 watcher 监听失败 {} ({}): {e}", f.id, f.path));
            return;
        }
        self.watchers.insert(f.id.clone(), watcher);
        self.host.log("info", &format!("[sync] 已启用原生文件系统事件监听: {} ({})", f.id, f.path));
    }

    // -----------------------------------------------------------------------
    // 版本历史 / 信任名单 / 模式 / 审计 / 统计
    // -----------------------------------------------------------------------

    fn audit(&self, action: &str, target: &str, ok: bool, detail: Value) {
        let _ = self.host.call(json!({"op": "audit_log", "action": action, "target": target, "ok": ok, "detail": detail}));
    }

    fn bump<F: FnOnce(&mut SyncStats)>(&mut self, id: &str, f: F) {
        let now = self.host.now_ms();
        let st = self.stats.entry(id.to_string()).or_default();
        f(st);
        st.last_event_ms = now;
        self.stats_dirty = true;
    }

    fn save_versions(&self, id: &str) {
        self.host.kv_set(&format!("versions/{id}"), &json!(self.versions.get(id).cloned().unwrap_or_default()));
    }

    fn save_all_stats(&self) {
        self.host.kv_set("stats", &json!(self.stats));
    }

    fn version_path(&self, folder_id: &str, rel: &str, vid: &str) -> std::path::PathBuf {
        let rh = blake3_hex(rel.as_bytes());
        std::path::PathBuf::from(self.host.storage_dir())
            .join("versions")
            .join(folder_id)
            .join(&rh[..16])
            .join(format!("{vid}.bin"))
    }

    /// 归档一份文件内容为历史版本（同一路径同一内容哈希只存一份；超出 max_versions 删除最旧版本）。
    fn archive_version(&mut self, folder: &Folder, rel: &str, src: &std::path::Path, hash: &str, size: u64, by: &str) {
        if hash.len() != 64 || !src.is_file() {
            return;
        }
        let mut list = self.versions.get(&folder.id).cloned().unwrap_or_default();
        if list.iter().any(|v| v.rel == rel && v.hash == hash) {
            return;
        }
        let now = self.host.now_ms();
        let base = format!("{now}-{}", &hash[..8]);
        let mut vid = base.clone();
        let mut n = 1u32;
        while list.iter().any(|v| v.id == vid) {
            vid = format!("{base}-{n}");
            n += 1;
        }
        let dest = self.version_path(&folder.id, rel, &vid);
        if let Some(parent) = dest.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                return;
            }
        }
        let tmp = dest.with_extension("part");
        if std::fs::copy(src, &tmp).is_err() || std::fs::rename(&tmp, &dest).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        let prev_hash = list.iter().rev().find(|v| v.rel == rel).map(|v| v.hash.clone()).unwrap_or_default();
        let chain = blake3_hex(format!("{prev_hash}|{hash}").as_bytes());
        list.push(VersionEntry { id: vid, rel: rel.to_string(), ts_ms: now, size, hash: hash.to_string(), by: by.to_string(), prev: prev_hash, chain });
        let keep = folder.max_versions.max(1);
        let plan = prune_plan(&list, rel, keep);
        for v in &plan {
            let _ = std::fs::remove_file(self.version_path(&folder.id, rel, &v.id));
        }
        if !plan.is_empty() {
            list.retain(|v| !(v.rel == rel && plan.iter().any(|p| p.id == v.id)));
        }
        // 版本保留策略（P0）：按时间（max_age_days）与版本库总大小（max_bytes）裁剪
        if folder.max_age_days > 0 {
            let cutoff = now.saturating_sub(folder.max_age_days.saturating_mul(86_400_000));
            let old: Vec<VersionEntry> = list.iter().filter(|v| v.ts_ms < cutoff).cloned().collect();
            for v in &old {
                let _ = std::fs::remove_file(self.version_path(&folder.id, &v.rel, &v.id));
            }
            if !old.is_empty() {
                list.retain(|v| !old.iter().any(|o| o.id == v.id));
            }
        }
        if folder.max_bytes > 0 {
            let total: u64 = list.iter().map(|v| v.size).sum();
            if total > folder.max_bytes {
                let mut oldest = list.clone();
                oldest.sort_by_key(|v| v.ts_ms);
                let mut cur = total;
                for v in oldest {
                    if cur <= folder.max_bytes {
                        break;
                    }
                    let _ = std::fs::remove_file(self.version_path(&folder.id, &v.rel, &v.id));
                    cur = cur.saturating_sub(v.size);
                    list.retain(|x| x.id != v.id);
                }
            }
        }
        self.versions.insert(folder.id.clone(), list);
        self.save_versions(&folder.id);
        let fid = folder.id.clone();
        self.bump(&fid, |s| s.versions_archived += 1);
    }

    fn cmd_versions(&self, args: &[String]) -> Result<Value, String> {
        let id = args.first().ok_or("用法: sync versions <目录ID> [文件路径]")?;
        if self.folder(id).is_none() {
            return Err(format!("未找到同步目录 {id}"));
        }
        let rel_filter: Option<String> = args.get(1).filter(|a| !a.starts_with("--")).cloned();
        let cur = self.indexes.get(id).cloned().unwrap_or_default();
        let mut list: Vec<Value> = self
            .versions
            .get(id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|v| rel_filter.as_ref().map(|r| r == &v.rel).unwrap_or(true))
            .map(|v| {
                let current = cur.files.get(&v.rel).map(|e| !e.deleted && e.hash == v.hash).unwrap_or(false);
                json!({
                    "id": v.id, "rel": v.rel, "ts_ms": v.ts_ms, "size": v.size, "hash": v.hash, "by": v.by,
                    "current": current, "exists": self.version_path(id, &v.rel, &v.id).is_file(),
                })
            })
            .collect();
        list.sort_by(|a, b| b["ts_ms"].as_u64().cmp(&a["ts_ms"].as_u64()).then(b["rel"].as_str().cmp(&a["rel"].as_str())));
        Ok(json!({"folder": id, "count": list.len(), "versions": list, "hint": "sync restore <目录ID> <文件路径> [--version <版本ID>]"}))
    }

    fn cmd_restore(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        if args.len() < 2 {
            return Err("用法: sync restore <目录ID> <文件路径> [--version <版本ID>]".into());
        }
        let id = args[0].clone();
        let rel = safe_rel(&args[1])?;
        let mut vid: Option<String> = None;
        let mut i = 2;
        while i < args.len() {
            if args[i] == "--version" {
                i += 1;
                vid = args.get(i).cloned();
            } else {
                return Err(format!("未知参数: {}", args[i]));
            }
            i += 1;
        }
        let folder = self.folder(&id).cloned().ok_or_else(|| format!("未找到同步目录 {id}"))?;
        let cur = self.indexes.get(&id).and_then(|ix| ix.files.get(&rel)).cloned();
        let list: Vec<VersionEntry> = self.versions.get(&id).cloned().unwrap_or_default().into_iter().filter(|v| v.rel == rel).collect();
        let target = match &vid {
            Some(v) => list.iter().find(|x| &x.id == v).cloned().ok_or_else(|| format!("未找到版本 {v}"))?,
            None => {
                let mut sorted = list.clone();
                sorted.sort_by(|a, b| b.ts_ms.cmp(&a.ts_ms).then(b.id.cmp(&a.id)));
                sorted
                    .into_iter()
                    .find(|v| cur.as_ref().map(|c| c.deleted || c.hash != v.hash).unwrap_or(true))
                    .ok_or("没有可回滚的旧版本（当前已是唯一版本）")?
            }
        };
        let src = self.version_path(&id, &rel, &target.id);
        if !src.is_file() {
            return Err(format!("版本内容文件缺失: {}", src.display()));
        }
        let root = std::path::PathBuf::from(&folder.path);
        let abs = root.join(&rel);
        if let Some(parent) = abs.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = abs.with_extension(format!("stardust-restore-{}", self.host.random_hex(4)));
        std::fs::copy(&src, &tmp).map_err(|e| format!("复制版本失败: {e}"))?;
        std::fs::rename(&tmp, &abs).map_err(|e| format!("替换目标文件失败: {e}"))?;
        // mtime 设为当前时间：恢复后的内容作为新版本（新者胜）同步给对端
        let _ = set_mtime(&abs, std::time::SystemTime::now());
        let uploaded = self.scan_and_broadcast(&id, cx, true)?;
        self.bump(&id, |s| s.restores += 1);
        self.audit("sync_restore", &format!("{id}/{rel}"), true, json!({"version": target.id, "hash": target.hash}));
        let _ = uploaded;
        Ok(json!({"restored": rel, "folder": id, "version": target.id, "hash": target.hash, "size": target.size, "by": target.by}))
    }

    fn cmd_trust(&mut self, args: &[String], add: bool) -> Result<Value, String> {
        let usage = if add { "用法: sync trust <目录ID> <设备号>" } else { "用法: sync untrust <目录ID> <设备号>" };
        let (Some(id), Some(dev)) = (args.first(), args.get(1)) else { return Err(usage.into()) };
        if dev.len() < 8 || dev.len() > 128 || !dev.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err("设备号格式不正确（应为 8~128 位字母数字）".into());
        }
        let Some(f) = self.folders.iter_mut().find(|f| f.id == *id) else {
            return Err(format!("未找到同步目录 {id}"));
        };
        if add {
            if !f.trusted.contains(dev) {
                f.trusted.push(dev.clone());
            }
        } else {
            f.trusted.retain(|d| d != dev);
        }
        let trusted = f.trusted.clone();
        self.save_folders();
        self.audit(if add { "sync_trust" } else { "sync_untrust" }, &format!("{id}/{dev}"), true, json!({"trusted": trusted}));
        Ok(json!({
            "folder": id, "device": dev, "trusted": trusted,
            "note": if trusted.is_empty() { "信任名单为空：知道目录 ID + 同步密码的设备都可同步" } else { "仅名单内设备可同步此目录（其他设备的索引/块请求会被忽略）" },
        }))
    }

    fn cmd_mode(&mut self, args: &[String]) -> Result<Value, String> {
        let id = args.first().ok_or("用法: sync mode <目录ID> both|send-only|receive-only")?;
        let raw = args.get(1).ok_or("用法: sync mode <目录ID> both|send-only|receive-only")?;
        let mode = norm_mode(raw);
        let Some(f) = self.folders.iter_mut().find(|f| f.id == *id) else {
            return Err(format!("未找到同步目录 {id}"));
        };
        f.mode = mode.clone();
        self.save_folders();
        self.audit("sync_mode", id, true, json!({"mode": mode}));
        Ok(json!({
            "folder": id, "mode": mode,
            "note": match mode.as_str() {
                "send-only" => "只发不收：本机内容同步给对端，但不接受对端的文件/删除",
                "receive-only" => "只收不发：只接收对端内容，本地改动会被对端版本覆盖（覆盖前会归档旧版本）",
                _ => "双向同步：两端取新者胜，冲突保留副本",
            },
        }))
    }

    fn cmd_stats(&self, args: &[String]) -> Value {
        let only: Option<String> = args.first().filter(|a| !a.starts_with("--")).cloned();
        let folders: Vec<Value> = self
            .folders
            .iter()
            .filter(|f| only.as_ref().map(|o| *o == f.id).unwrap_or(true))
            .map(|f| {
                let st = self.stats.get(&f.id).cloned().unwrap_or_default();
                let vers = self.versions.get(&f.id).map(|v| v.len()).unwrap_or(0);
                json!({
                    "id": f.id, "mode": f.mode, "trusted": f.trusted,
                    "files_uploaded": st.files_uploaded, "files_downloaded": st.files_downloaded,
                    "bytes_uploaded": st.bytes_uploaded, "bytes_downloaded": st.bytes_downloaded,
                    "blocks_sent": st.blocks_sent, "blocks_received": st.blocks_received,
                    "conflicts": st.conflicts, "deletes": st.deletes, "restores": st.restores,
                    "versions_archived": st.versions_archived, "versions_stored": vers,
                    "last_event_ms": st.last_event_ms,
                })
            })
            .collect();
        json!({
            "folders": folders,
            "active_block_downloads": self.block_downloads.len(),
            "waiting_downloads": self.pending_downloads.len(),
            "active_watchers": self.watchers.len(),
        })
    }

    /// 带宽上限（P1）：`sync limit <目录ID> [--kbps N]`（0 = 不限）。
    fn cmd_limit(&mut self, args: &[String]) -> Result<Value, String> {
        let id = args.first().ok_or("用法: sync limit <目录ID> [--kbps N]")?.clone();
        let Some(pos) = self.folders.iter().position(|f| f.id == id) else {
            return Err(format!("未找到同步目录 {id}"));
        };
        let mut kbps = self.folders[pos].limit_kbps;
        let mut i = 1usize;
        while i < args.len() {
            match args[i].as_str() {
                "--kbps" => {
                    i += 1;
                    kbps = args.get(i).ok_or("--kbps 缺少参数值")?.parse::<u64>().map_err(|_| "--kbps 需要非负整数")?;
                }
                "--off" | "--reset" => kbps = 0,
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                _ => {}
            }
            i += 1;
        }
        if args.len() > 1 {
            self.folders[pos].limit_kbps = kbps;
            self.save_folders();
            self.audit("sync_limit", &id, true, json!({"limit_kbps": kbps}));
        }
        Ok(json!({
            "folder": id,
            "limit_kbps": self.folders[pos].limit_kbps,
            "note": "0 = 不限速；非 0 时同时限制本端出块速率（按字节窗口）与请求节奏（每秒可请求的块数）。",
        }))
    }

    /// 版本库完整性校验（P2 校验链）：逐条校验版本文件哈希与 prev/chain 链接。
    fn cmd_verify(&mut self, args: &[String]) -> Result<Value, String> {
        let id = args.first().ok_or("用法: sync verify <目录ID>")?.clone();
        let folder = self.folder(&id).cloned().ok_or_else(|| format!("未找到同步目录 {id}"))?;
        let list = self.versions.get(&id).cloned().unwrap_or_default();
        if list.is_empty() {
            return Ok(json!({"folder": id, "checked": 0, "ok": true, "errors": [], "note": "版本库为空"}));
        }
        let mut by_rel: BTreeMap<String, Vec<VersionEntry>> = BTreeMap::new();
        for v in &list {
            by_rel.entry(v.rel.clone()).or_default().push(v.clone());
        }
        let mut checked = 0usize;
        let mut errors: Vec<Value> = Vec::new();
        let mut notes = 0usize;
        for (rel, mut vs) in by_rel {
            vs.sort_by(|a, b| a.ts_ms.cmp(&b.ts_ms).then(a.id.cmp(&b.id)));
            let mut prev: Option<VersionEntry> = None;
            for v in vs {
                checked += 1;
                let p = self.version_path(&folder.id, &rel, &v.id);
                match std::fs::read(&p) {
                    Ok(bytes) => {
                        let h = blake3_hex(&bytes);
                        if h != v.hash {
                            errors.push(json!({"rel": rel, "version": v.id, "error": "文件内容哈希与记录不一致", "expect": v.hash, "actual": h}));
                        }
                    }
                    Err(e) => errors.push(json!({"rel": rel, "version": v.id, "error": format!("版本文件缺失或不可读: {e}")})),
                }
                let expect_chain = blake3_hex(format!("{}|{}", v.prev, v.hash).as_bytes());
                if v.chain.is_empty() {
                    notes += 1; // 旧版本无校验链，跳过链检查（向后兼容）
                } else if v.chain != expect_chain {
                    errors.push(json!({"rel": rel, "version": v.id, "error": "校验链自校验失败（chain 与 prev/hash 不符）"}));
                } else if let Some(pv) = &prev {
                    if v.prev != pv.hash {
                        errors.push(json!({"rel": rel, "version": v.id, "error": "校验链断裂（prev 与上一版本哈希不符）", "prev": v.prev, "prev_expected": pv.hash}));
                    }
                } else if !v.prev.is_empty() {
                    notes += 1; // 前序版本已被保留策略裁剪：链根不可核验，但不视为错误
                }
                prev = Some(v);
            }
        }
        let ok = errors.is_empty();
        self.audit("sync_verify", &id, ok, json!({"checked": checked, "errors": errors.len()}));
        Ok(json!({"folder": id, "checked": checked, "ok": ok, "errors": errors, "chain_root_or_legacy": notes}))
    }

    /// 版本差异预览（P2）：`sync diff <目录ID> <相对路径> [--from <版本ID|current>] [--to <版本ID|current>]`
    fn cmd_diff(&mut self, args: &[String]) -> Result<Value, String> {
        let id = args.first().ok_or("用法: sync diff <目录ID> <相对路径> [--from <版本ID|current>] [--to <版本ID|current>]")?.clone();
        let rel = args.get(1).ok_or("缺少文件相对路径")?.clone();
        let rel = safe_rel(&rel)?;
        let folder = self.folder(&id).cloned().ok_or_else(|| format!("未找到同步目录 {id}"))?;
        let mut from_id: Option<String> = None;
        let mut to_id: Option<String> = None;
        let mut i = 2usize;
        while i < args.len() {
            match args[i].as_str() {
                "--from" => { i += 1; from_id = Some(args.get(i).ok_or("--from 缺少参数值")?.clone()); }
                "--to" => { i += 1; to_id = Some(args.get(i).ok_or("--to 缺少参数值")?.clone()); }
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                _ => {}
            }
            i += 1;
        }
        let mut vs: Vec<VersionEntry> = self.versions.get(&id).map(|l| l.iter().filter(|v| v.rel == rel).cloned().collect()).unwrap_or_default();
        vs.sort_by(|a, b| a.ts_ms.cmp(&b.ts_ms).then(a.id.cmp(&b.id)));
        let read_ver = |vid: &str, folder: &Folder| -> Result<(Vec<u8>, String), String> {
            if vid == "current" {
                let p = std::path::Path::new(&folder.path).join(&rel);
                let b = std::fs::read(&p).map_err(|e| format!("读取当前文件失败: {e}"))?;
                let h = blake3_hex(&b);
                return Ok((b, h));
            }
            let v = vs.iter().find(|v| v.id == vid).ok_or_else(|| format!("未找到版本 {vid}"))?;
            let p = self.version_path(&folder.id, &rel, &v.id);
            let b = std::fs::read(&p).map_err(|e| format!("读取版本文件失败: {e}"))?;
            let h = blake3_hex(&b);
            Ok((b, h))
        };
        let (from_label, to_label) = match (&from_id, &to_id) {
            (None, None) => {
                if vs.is_empty() { return Err("该文件没有历史版本（只有当前内容）".into()); }
                // 默认：最近一个「内容与当前磁盘文件不同」的历史版本 → current；若当前内容本身就归档在版本库里，则对比最后两个版本
                let cur_path = std::path::Path::new(&folder.path).join(&rel);
                let cur_hash = std::fs::read(&cur_path).map(|b| blake3_hex(&b)).unwrap_or_default();
                if let Some(v) = vs.iter().rev().find(|v| v.hash != cur_hash) {
                    (v.id.clone(), "current".to_string())
                } else if vs.len() >= 2 {
                    (vs[vs.len() - 2].id.clone(), vs[vs.len() - 1].id.clone())
                } else {
                    (vs[0].id.clone(), "current".to_string())
                }
            }
            _ => {
                let to = to_id.clone().unwrap_or_else(|| "current".into());
                let from = from_id.clone().unwrap_or_else(|| vs.last().map(|v| v.id.clone()).unwrap_or_else(|| "current".into()));
                (from, to)
            }
        };
        let (a, ha) = read_ver(&from_label, &folder)?;
        let (b, hb) = read_ver(&to_label, &folder)?;
        let mut out = json!({
            "folder": id, "rel": rel, "from": from_label, "to": to_label,
            "from_hash": ha, "to_hash": hb, "from_size": a.len(), "to_size": b.len(), "identical": ha == hb,
        });
        if ha != hb {
            let texty = |x: &[u8]| x.len() <= 512 * 1024 && !x.iter().take(4096).any(|c| *c == 0);
            if texty(&a) && texty(&b) {
                let (diff, added, removed) = line_diff(&String::from_utf8_lossy(&a), &String::from_utf8_lossy(&b));
                if let Some(o) = out.as_object_mut() {
                    o.insert("added".into(), json!(added));
                    o.insert("removed".into(), json!(removed));
                    o.insert("diff".into(), json!(diff));
                }
            } else if let Some(o) = out.as_object_mut() {
                o.insert("binary".into(), json!(true));
                o.insert("note".into(), json!("二进制文件只比较哈希与大小，不展示行级差异"));
            }
        }
        Ok(out)
    }

    /// 选择性同步（P1）：配置只同步哪些子路径。用法：
    ///   sync select <目录ID>                      查看当前选择
    ///   sync select <目录ID> --set docs,src/app   只同步这些子路径（逗号分隔；`--set ""` 清空 = 全部）
    ///   sync select <目录ID> --add docs/notes     追加子路径
    ///   sync select <目录ID> --remove docs/notes  移除子路径
    ///   sync select <目录ID> --all                同步全部（清空选择）
    fn cmd_select(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let id = args.first().ok_or("用法: sync select <目录ID> [--set a,b | --add p | --remove p | --all]")?.clone();
        let Some(pos) = self.folders.iter().position(|f| f.id == id) else {
            return Err(format!("未找到同步目录 {id}"));
        };
        let mut sel = self.folders[pos].selected.clone();
        let mut changed = false;
        let mut i = 1usize;
        let mut norm = |raw: &str| -> Result<String, String> {
            let t = raw.trim().trim_matches('/').to_string();
            if t.is_empty() {
                return Ok(t);
            }
            if t.split('/').any(|seg| seg == ".." || seg.is_empty()) {
                return Err(format!("非法子路径: {raw}"));
            }
            Ok(t)
        };
        while i < args.len() {
            match args[i].as_str() {
                "--set" => {
                    i += 1;
                    let raw = args.get(i).ok_or("--set 缺少参数值")?;
                    sel.clear();
                    for part in raw.split(',') {
                        let p = norm(part)?;
                        if !p.is_empty() {
                            sel.push(p);
                        }
                    }
                    changed = true;
                }
                "--add" => {
                    i += 1;
                    let raw = args.get(i).ok_or("--add 缺少参数值")?;
                    for part in raw.split(',') {
                        let p = norm(part)?;
                        if !p.is_empty() && !sel.contains(&p) {
                            sel.push(p);
                            changed = true;
                        }
                    }
                }
                "--remove" | "--rm" => {
                    i += 1;
                    let raw = args.get(i).ok_or("--remove 缺少参数值")?;
                    for part in raw.split(',') {
                        let p = norm(part)?;
                        sel.retain(|x| x != &p);
                        changed = true;
                    }
                }
                "--all" | "--clear" | "--reset" => {
                    sel.clear();
                    changed = true;
                }
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                _ => {}
            }
            i += 1;
        }
        if changed {
            sel.sort();
            sel.dedup();
            self.folders[pos].selected = sel.clone();
            self.save_folders();
            self.audit("sync_select", &id, true, json!({"selected": sel}));
            if self.folders[pos].enabled {
                let _ = self.scan_and_broadcast(&id, cx, true);
            }
        }
        Ok(json!({
            "folder": id,
            "selected": sel,
            "mode": if sel.is_empty() { "all" } else { "selected" },
            "changed": changed,
            "note": "selected 为空 = 同步整个目录；非空 = 只扫描/下载这些子路径（可用 --add / --remove / --set / --all 调整）。",
        }))
    }

    /// 版本保留策略（P0）：按时间（天）与版本库总大小上限裁剪历史版本。
    fn cmd_retention(&mut self, args: &[String]) -> Result<Value, String> {
        let id = args.first().ok_or("用法: sync retention <目录ID> [--days N] [--bytes N]")?.clone();
        let Some(pos) = self.folders.iter().position(|f| f.id == id) else {
            return Err(format!("未找到同步目录 {id}"));
        };
        let mut i = 1usize;
        let mut changed = false;
        while i < args.len() {
            match args[i].as_str() {
                "--days" => {
                    i += 1;
                    let v = args.get(i).ok_or("--days 缺少参数值")?.parse::<u64>().map_err(|_| "--days 需要非负整数")?;
                    self.folders[pos].max_age_days = v;
                    changed = true;
                }
                "--bytes" => {
                    i += 1;
                    let v = args.get(i).ok_or("--bytes 缺少参数值")?.parse::<u64>().map_err(|_| "--bytes 需要非负整数（字节）")?;
                    self.folders[pos].max_bytes = v;
                    changed = true;
                }
                "--reset" => {
                    self.folders[pos].max_age_days = 0;
                    self.folders[pos].max_bytes = 0;
                    changed = true;
                }
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                _ => {}
            }
            i += 1;
        }
        if changed {
            self.save_folders();
            self.audit("sync_retention", &id, true, json!({"max_age_days": self.folders[pos].max_age_days, "max_bytes": self.folders[pos].max_bytes}));
        }
        let f = &self.folders[pos];
        Ok(json!({
            "folder": id,
            "max_age_days": f.max_age_days,
            "max_bytes": f.max_bytes,
            "max_versions": f.max_versions,
            "note": "0 = 不限制；达到上限时在归档新版本时自动从最旧版本开始清理。",
        }))
    }

    /// 全球发现 / 会合中继开关（v16）。
    fn cmd_flag(&mut self, args: &[String], kind: FlagKind, cx: &mut Ctx) -> Result<Value, String> {
        let (id, field) = match kind {
            FlagKind::Discover => ("sync discover <目录ID> [on|off]", "discover"),
            FlagKind::Relay => ("sync relay <目录ID> [on|off]", "relay"),
        };
        let id = args.first().ok_or_else(|| format!("用法: {id}"))?.clone();
        let Some(pos) = self.folders.iter().position(|f| f.id == id) else {
            return Err(format!("未找到同步目录 {id}"));
        };
        let cur = if matches!(kind, FlagKind::Discover) { self.folders[pos].discover } else { self.folders[pos].relay };
        let on = match args.get(1).map(|s| s.to_ascii_lowercase()) {
            None => cur,
            Some(v) if matches!(v.as_str(), "on" | "1" | "true" | "yes" | "enable") => true,
            Some(v) if matches!(v.as_str(), "off" | "0" | "false" | "no" | "disable") => false,
            Some(other) => return Err(format!("参数需为 on/off，得到 {other}")),
        };
        if args.len() > 1 {
            if matches!(kind, FlagKind::Discover) { self.folders[pos].discover = on; } else { self.folders[pos].relay = on; }
            self.save_folders();
            self.audit("sync_flag", &format!("{id}:{field}"), true, json!({"field": field, "on": on}));
        }
        let any_disc = self.folders.iter().any(|f| f.discover);
        let any_relay = self.folders.iter().any(|f| f.relay);
        if (any_disc || any_relay) && !self.discover_joined {
            cx.effect(eff_gossip_join(DISCOVER_TOPIC));
            self.discover_joined = true;
        }
        if on {
            // 立即广播一次发现/中继公告
            let f = self.folders[pos].clone();
            if matches!(kind, FlagKind::Discover) || f.discover {
                cx.effect(eff_gossip_send(DISCOVER_TOPIC, json!({"t": "dir", "id": f.id, "name": f.id, "device": self.node_id(), "relay": f.relay, "ts": self.host.now_ms()})));
            }
            if matches!(kind, FlagKind::Relay) || f.relay {
                cx.effect(eff_gossip_send(DISCOVER_TOPIC, json!({"t": "relay", "device": self.node_id(), "ts": self.host.now_ms()})));
            }
            cx.effect(eff_gossip_send(DISCOVER_TOPIC, json!({"t": "who", "device": self.node_id(), "ts": self.host.now_ms()})));
        }
        Ok(json!({
            "folder": id,
            "field": field,
            "enabled": on,
            "global_discovery_topic": DISCOVER_TOPIC,
            "note": "discover=把目录 ID 匿名广播到全局发现主题（不经目录密码，无法读取任何文件内容）；relay=本节点作为会合中继缓存并应答已知目录的设备在线信息，帮助 NAT 后节点互相发现。",
        }))
    }

    fn cmd_discovered(&self) -> Value {
        let now = self.host.now_ms();
        let mut dirs = Vec::new();
        let mut relays = Vec::new();
        for (id, v) in &self.discovered {
            if let Some(dev) = id.strip_prefix("relay:") {
                relays.push(json!({"device": dev, "online": v.get("ts").and_then(Value::as_u64).map(|t| now.saturating_sub(t) < PEER_TTL_MS * 4).unwrap_or(false), "ts": v.get("ts")}));
                continue;
            }
            let devices: Vec<Value> = v.get("devices").and_then(Value::as_object).map(|m| m.iter().map(|(d, t)| {
                let ts = t.as_u64().unwrap_or(0);
                json!({"device": d, "online": now.saturating_sub(ts) < PEER_TTL_MS * 4, "last_seen_ms": ts})
            }).collect()).unwrap_or_default();
            dirs.push(json!({
                "id": id,
                "name": v.get("name").cloned().unwrap_or(Value::Null),
                "relay": v.get("relay").and_then(Value::as_bool).unwrap_or(false),
                "updated_ms": v.get("updated_ms").cloned().unwrap_or(Value::Null),
                "devices": devices,
            }));
        }
        json!({"dirs": dirs, "relays": relays, "topic": DISCOVER_TOPIC})
    }

    /// 处理全局发现主题 `sync/discover/v1` 的消息（目录公告 / 中继公告 / who 会合查询）。
    fn handle_discover(&mut self, from: &str, data: &Value, cx: &mut Ctx) {
        // 防伪造：device 必须等于信封验签来源
        if let Some(dev) = data.get("device").and_then(Value::as_str) {
            if dev != from {
                return;
            }
        }
        let now = self.host.now_ms();
        let mut dirty = false;
        match data.get("t").and_then(Value::as_str) {
            Some("dir") => {
                let Some(id) = data.get("id").and_then(Value::as_str) else { return };
                if valid_folder_id(id).is_err() || id == self.node_id() {
                    return;
                }
                let entry = self.discovered.entry(id.to_string()).or_insert_with(|| json!({"devices": {}}));
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert("name".into(), data.get("name").cloned().unwrap_or(json!(id)));
                    obj.insert("relay".into(), json!(data.get("relay").and_then(Value::as_bool).unwrap_or(false)));
                    obj.insert("updated_ms".into(), json!(now));
                    let devs = obj.entry("devices").or_insert_with(|| json!({}));
                    if let Some(m) = devs.as_object_mut() {
                        m.insert(from.to_string(), json!(now));
                        // 只保留最近 64 台设备，避免无限增长
                        if m.len() > 64 {
                            let mut pairs: Vec<(String, u64)> = m.iter().map(|(k, v)| (k.clone(), v.as_u64().unwrap_or(0))).collect();
                            pairs.sort_by_key(|(_, t)| std::cmp::Reverse(*t));
                            pairs.truncate(64);
                            *m = pairs.into_iter().map(|(k, t)| (k, json!(t))).collect();
                        }
                    }
                }
                dirty = true;
                // 本节点是该目录的会合中继：立即回发已知设备列表
                if self.folders.iter().any(|f| f.id == id && f.relay) {
                    if let Some(entry) = self.discovered.get(id).cloned() {
                        cx.effect(eff_gossip_send(DISCOVER_TOPIC, json!({"t": "dirs", "device": self.node_id(), "entries": [entry_with_id(id, &entry)], "ts": now})));
                    }
                }
            }
            Some("relay") => {
                if from != self.node_id() {
                    self.discovered.insert(format!("relay:{from}"), json!({"ts": now}));
                    dirty = true;
                }
            }
            Some("who") => {
                if !self.folders.iter().any(|f| f.relay) || from == self.node_id() {
                    return;
                }
                // 中继节点应答：返回缓存的目录与设备在线信息（会合信息，不含任何文件内容）
                let entries: Vec<Value> = self.discovered.iter().filter(|(k, _)| !k.starts_with("relay:")).map(|(k, v)| entry_with_id(k, v)).collect();
                if !entries.is_empty() {
                    cx.effect(eff_gossip_send(DISCOVER_TOPIC, json!({"t": "dirs", "device": self.node_id(), "entries": entries, "ts": now})));
                }
            }
            Some("dirs") => {
                // 先把中继节点记下来
                if let Some(dev) = data.get("device").and_then(Value::as_str) {
                    if dev != self.node_id() {
                        self.discovered.insert(format!("relay:{dev}"), json!({"ts": now}));
                        dirty = true;
                    }
                }
                if let Some(list) = data.get("entries").and_then(Value::as_array) {
                    for ent in list {
                        let Some(id) = ent.get("id").and_then(Value::as_str) else { continue };
                        if valid_folder_id(id).is_err() || id == self.node_id() {
                            continue;
                        }
                        let e = self.discovered.entry(id.to_string()).or_insert_with(|| json!({"devices": {}}));
                        if let Some(obj) = e.as_object_mut() {
                            obj.insert("name".into(), ent.get("name").cloned().unwrap_or(json!(id)));
                            obj.insert("relay".into(), ent.get("relay").cloned().unwrap_or(json!(false)));
                            obj.insert("updated_ms".into(), json!(now));
                            let devs = obj.entry("devices").or_insert_with(|| json!({}));
                            if let (Some(dst), Some(src)) = (devs.as_object_mut(), ent.get("devices").and_then(Value::as_object)) {
                                for (d, t) in src {
                                    let ts = t.as_u64().unwrap_or(0);
                                    let cur = dst.get(d).and_then(Value::as_u64).unwrap_or(0);
                                    if ts > cur {
                                        dst.insert(d.clone(), json!(ts));
                                    }
                                }
                            }
                        }
                        dirty = true;
                    }
                }
            }
            _ => {}
        }
        if dirty {
            let _ = self.host.kv_set("discovered", &json!(self.discovered));
        }
    }

    fn cmd_add(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let mut path: Option<String> = None;
        let mut id: Option<String> = None;
        let mut secret: Option<String> = None;
        let mut disabled = false;
        let mut ignore: Vec<String> = Vec::new();
        let mut mode = default_mode();
        let mut max_versions = default_max_versions();
        let mut i = 0;
        while i < args.len() {
            let next = |i: &mut usize| -> Result<String, String> {
                *i += 1;
                args.get(*i).cloned().ok_or_else(|| format!("{} 缺少参数值", args[*i - 1]))
            };
            match args[i].as_str() {
                "--id" => id = Some(next(&mut i)?),
                "--secret" => secret = Some(next(&mut i)?),
                "--ignore" => ignore.extend(next(&mut i)?.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty())),
                "--mode" => mode = norm_mode(&next(&mut i)?),
                "--max-versions" => max_versions = next(&mut i)?.parse::<usize>().map_err(|_| "--max-versions 需要正整数")?.clamp(1, 200),
                "--disabled" | "--paused" => disabled = true,
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                a => path = Some(a.to_string()),
            }
            i += 1;
        }
        let path = path.ok_or("用法: sync add <目录路径> [--id 目录ID] --secret <同步密码> [--ignore 规则,规则] [--mode both|send-only|receive-only] [--max-versions 10] [--disabled]")?;
        let abs = std::fs::canonicalize(&path).map_err(|e| format!("目录不存在或不可访问 {path}: {e}"))?;
        if !abs.is_dir() {
            return Err(format!("不是目录: {}", abs.display()));
        }
        let path_str = abs.to_string_lossy().to_string();
        if self.folders.iter().any(|f| f.path == path_str) {
            return Err(format!("目录 {path_str} 已在同步列表中"));
        }
        let id = match id {
            Some(i) => i,
            None => {
                let base = abs.file_name().and_then(|s| s.to_str()).unwrap_or("folder").to_ascii_lowercase();
                let cleaned: String = base.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
                let cleaned = cleaned.trim_matches('-').to_string();
                if cleaned.is_empty() { "folder".to_string() } else { cleaned }
            }
        };
        valid_folder_id(&id)?;
        if self.folders.iter().any(|f| f.id == id) {
            return Err(format!("同步目录 id 已存在: {id}"));
        }
        let (secret, source) = match secret {
            Some(s) if !s.is_empty() => (s, "命令行 --secret"),
            _ => match std::env::var("STARDUST_SYNC_SECRET") {
                Ok(s) if !s.is_empty() => (s, "环境变量 STARDUST_SYNC_SECRET"),
                _ => return Err("需要同步密码：请通过 --secret <密码> 或环境变量 STARDUST_SYNC_SECRET 提供（其他设备需用相同 id 与密码才能同步）".into()),
            },
        };
        if secret.len() < 6 {
            return Err("同步密码长度至少 6 位".into());
        }
        let topic = self.derive_topic(&id, &secret);
        let f = Folder {
            id: id.clone(), path: path_str.clone(), topic: topic.clone(), enabled: !disabled, ignore,
            added_ms: self.host.now_ms(), last_scan_ms: 0, last_broadcast_ms: 0, peers: BTreeMap::new(),
            mode, trusted: Vec::new(), max_versions,
            max_age_days: 0, max_bytes: 0, selected: Vec::new(), discover: false, relay: false, limit_kbps: 0,
        };
        self.folders.push(f.clone());
        self.save_folders();
        self.ensure_watcher(&f);
        self.indexes.entry(id.clone()).or_default();
        self.audit("sync_folder_add", &id, true, json!({"path": path_str, "mode": f.mode, "ignored": f.ignore.len()}));
        if !disabled {
            cx.effect(eff_gossip_join(&topic));
            let _ = self.scan_and_broadcast(&id, cx, true);
        }
        Ok(json!({
            "id": id,
            "path": path_str,
            "topic": topic,
            "enabled": !disabled,
            "password_source": source,
            "mode": f.mode,
            "max_versions": f.max_versions,
            "note": "其他设备执行：sync add <目录> --id <同一 id> --secret <同一密码>；密码不会落盘，仅用于派生 gossip topic。支持 .stardustignore、sync versions / restore 版本回滚。",
        }))
    }

    fn cmd_remove(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let id = args.first().ok_or("用法: sync remove <目录ID>")?;
        let Some(pos) = self.folders.iter().position(|f| f.id == *id) else {
            return Err(format!("未找到同步目录 {id}"));
        };
        let f = self.folders.remove(pos);
        self.watchers.remove(id);
        cx.effect(eff_gossip_leave(&f.topic));
        self.save_folders();
        self.indexes.remove(id);
        self.host.call(json!({"op": "kv_set", "key": Self::index_key(id), "value": Value::Null}));
        self.audit("sync_folder_remove", id, true, json!({"path": f.path}));
        Ok(json!({"removed": id, "path": f.path, "note": "本地文件与历史版本保留，仅停止同步。"}))
    }

    fn cmd_list(&self) -> Value {
        json!({
            "folders": self.folders.iter().map(|f| json!({
                "id": f.id, "path": f.path, "enabled": f.enabled, "ignore": f.ignore,
                "topic": f.topic, "files_indexed": self.indexes.get(&f.id).map(|i| i.files.len()).unwrap_or(0),
                "peers_online": f.peers.len(),
                "mode": f.mode, "trusted": f.trusted, "max_versions": f.max_versions,
                "versions": self.versions.get(&f.id).map(|v| v.len()).unwrap_or(0),
            })).collect::<Vec<_>>(),
        })
    }


    /// 扫描同步目录中的冲突副本（`*.conflict-<ts>.*`），用于 UI 冲突可视化。
    fn conflicts_of(&self, f: &Folder) -> Vec<Value> {
        let root = std::path::Path::new(&f.path);
        let mut out = Vec::new();
        if !root.is_dir() {
            return out;
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for ent in rd.flatten() {
                let path = ent.path();
                let name = ent.file_name().to_string_lossy().to_string();
                if path.is_dir() {
                    if !IGNORE_DIRS.contains(&name.as_str()) {
                        stack.push(path);
                    }
                } else if name.contains(".conflict-") {
                    if let Some(rel) = to_rel(root, &path) {
                        let md = std::fs::metadata(&path).ok();
                        out.push(json!({
                            "rel": rel,
                            "size": md.as_ref().map(|m| m.len()).unwrap_or(0),
                            "mtime_ms": md.as_ref().and_then(|m| m.modified().ok())
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0),
                        }));
                    }
                }
            }
        }
        out.sort_by(|a, b| a["rel"].as_str().cmp(&b["rel"].as_str()));
        out
    }

    fn cmd_conflicts(&self, args: &[String]) -> Value {
        let only: Option<String> = args.first().filter(|a| !a.starts_with("--")).cloned();
        let mut all = Vec::new();
        for f in self.folders.iter().filter(|f| only.as_ref().map(|o| *o == f.id).unwrap_or(true)) {
            for mut c in self.conflicts_of(f) {
                if let Some(o) = c.as_object_mut() {
                    o.insert("id".into(), json!(f.id));
                }
                all.push(c);
            }
        }
        json!({"conflicts": all, "count": all.len()})
    }

    fn cmd_status(&self, args: &[String]) -> Value {
        let only: Option<String> = args.first().filter(|a| !a.starts_with("--")).cloned();
        let now = self.host.now_ms();
        let folders: Vec<Value> = self
            .folders
            .iter()
            .filter(|f| only.as_ref().map(|o| *o == f.id).unwrap_or(true))
            .map(|f| {
                let files = self.indexes.get(&f.id).map(|i| i.files.values().filter(|e| !e.deleted).count()).unwrap_or(0);
                let tombstones = self.indexes.get(&f.id).map(|i| i.files.values().filter(|e| e.deleted).count()).unwrap_or(0);
                let bytes: u64 = self.indexes.get(&f.id).map(|i| i.files.values().filter(|e| !e.deleted).map(|e| e.size).sum()).unwrap_or(0);
                json!({
                    "id": f.id, "path": f.path, "enabled": f.enabled,
                    "files": files, "tombstones": tombstones, "bytes": bytes,
                    "peers_online": f.peers.iter().filter(|(_, t)| now.saturating_sub(**t) < PEER_TTL_MS).map(|(k, _)| k.clone()).collect::<Vec<_>>(),
                    "last_scan_ms": f.last_scan_ms,
                    "mode": f.mode, "trusted": f.trusted, "max_versions": f.max_versions,
                    "versions_stored": self.versions.get(&f.id).map(|v| v.len()).unwrap_or(0),
                    "waiting_downloads": self.pending_downloads.values().filter(|p| p.folder_id == f.id).count(),
                    "conflicts": self.conflicts_of(f),
                })
            })
            .collect();
        json!({"folders": folders, "scan_interval_s": SCAN_INTERVAL_TICKS})
    }

    fn cmd_pause(&mut self, args: &[String], cx: &mut Ctx, pause: bool) -> Result<Value, String> {
        let id = args.first().ok_or("用法: sync pause|resume <目录ID>")?;
        let Some(f) = self.folders.iter_mut().find(|f| f.id == *id) else {
            return Err(format!("未找到同步目录 {id}"));
        };
        f.enabled = !pause;
        let topic = f.topic.clone();
        self.save_folders();
        if pause {
            cx.effect(eff_gossip_leave(&topic));
        } else {
            cx.effect(eff_gossip_join(&topic));
            // 恢复时主动向对端发带 resume 标记的心跳，请对端立即回播索引，追平暂停期间的变化
            cx.effect(eff_gossip_send(&topic, json!({"t": "hi", "folder": id, "device": self.node_id(), "ts": self.host.now_ms(), "resume": true})));
            let idx = self.indexes.get(id).cloned().unwrap_or_default();
            self.broadcast_index(id, &idx, cx);
            if let Some(f) = self.folders.iter_mut().find(|f| f.id == *id) {
                f.last_broadcast_ms = self.host.now_ms();
            }
            self.last_sent_sig.insert(id.clone(), fnv1a(&serde_json::to_string(&idx.files).unwrap_or_default()) ^ idx.clock);
        }
        Ok(json!({"id": id, "enabled": !pause}))
    }

    // -----------------------------------------------------------------------
    // 扫描 + 广播
    // -----------------------------------------------------------------------

    fn walk(&self, root: &std::path::Path, dir: &std::path::Path, ignore: &[String], out: &mut Vec<Scanned>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for ent in rd.flatten() {
            let p = ent.path();
            let name = ent.file_name().to_string_lossy().to_string();
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_dir() {
                if IGNORE_DIRS.contains(&name.as_str()) || name == ".stardust-tmp" {
                    continue;
                }
                self.walk(root, &p, ignore, out);
            } else if ft.is_file() || ft.is_symlink() {
                if name == ".stardustignore" {
                    continue;
                }
                let Some(rel) = to_rel(root, &p) else { continue };
                if is_ignored(&rel, &name, ignore) {
                    continue;
                }
                // 使用 symlink_metadata：不跟随符号链接，分别采集链接目标与普通文件
                let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
                let mtime_ms = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0);
                let (uid, gid) = file_owner(&md);
                if ft.is_symlink() {
                    let target = std::fs::read_link(&p).map(|t| t.to_string_lossy().to_string()).unwrap_or_default();
                    out.push(Scanned { rel, abs: p, size: 0, mtime_ms, mode: file_mode(&md), btime_ms: file_btime_ms(&md), kind: "symlink".into(), link: target, uid, gid, xattrs: BTreeMap::new() });
                } else if md.is_file() {
                    let xattrs = read_xattrs(&p);
                    out.push(Scanned { rel, abs: p, size: md.len(), mtime_ms, mode: file_mode(&md), btime_ms: file_btime_ms(&md), kind: "file".into(), link: String::new(), uid, gid, xattrs });
                }
            }
        }
    }

    fn hash_of(&mut self, rel: &str, abs: &std::path::Path, size: u64, mtime_ms: u64) -> Option<String> {
        let key = format!("{rel}|{size}|{mtime_ms}");
        if let Some(h) = self.hash_cache.get(&key) {
            return Some(h.clone());
        }
        let resp = self.host.call(json!({"op": "hash_file", "path": abs.to_string_lossy()}));
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let h = resp.pointer("/data/hash").and_then(Value::as_str)?.to_string();
        self.hash_cache.insert(key, h.clone());
        Some(h)
    }

    /// 批量哈希缺失缓存的文件：插件内直接流式 BLAKE3（不多次往返宿主 IPC），万级目录扫描显著更快。
    fn batch_hash_missing(&mut self, items: &[(String, std::path::PathBuf, u64, u64)]) -> Vec<Option<String>> {
        use std::io::Read;
        let mut out: Vec<Option<String>> = vec![None; items.len()];
        for (i, (rel, abs, size, mtime)) in items.iter().enumerate() {
            let key = format!("{rel}|{size}|{mtime}");
            if let Some(h) = self.hash_cache.get(&key) { out[i] = Some(h.clone()); continue; }
            let Ok(mut f) = std::fs::File::open(abs) else { continue };
            let mut hasher = blake3::Hasher::new();
            let mut buf = [0u8; 64 * 1024];
            let mut ok = true;
            loop {
                match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => { hasher.update(&buf[..n]); }
                    Err(_) => { ok = false; break; }
                }
            }
            if !ok { continue; }
            let h = hasher.finalize().to_hex().to_string();
            self.hash_cache.insert(key, h.clone());
            out[i] = Some(h);
        }
        out
    }

    /// 扫描目录并与索引比对；有变更则更新索引、上传新文件、广播索引。返回变更数。
    fn scan_and_broadcast(&mut self, id: &str, cx: &mut Ctx, force: bool) -> Result<usize, String> {
        let Some(folder) = self.folder(id).cloned() else { return Err(format!("未找到同步目录 {id}")) };
        if !folder.enabled && !force {
            return Ok(0);
        }
        let root = std::path::PathBuf::from(&folder.path);
        if !root.is_dir() {
            return Err(format!("同步目录不可访问: {}", folder.path));
        }
        let now = self.host.now_ms();
        let receive_only = folder.mode == "receive-only";
        let mut found: Vec<Scanned> = Vec::new();
        let mut ignore = folder.ignore.clone();
        ignore.extend(load_ignore_file(&root));
        self.walk(&root, &root, &ignore, &mut found);
        let mut idx = self.indexes.get(id).cloned().unwrap_or_default();
        let mut changed = false;
        let mut to_upload: Vec<(String, String)> = Vec::new(); // (rel, hash)
        let limits = self.host.call(json!({"op": "limits"}));
        let max_file = limits.pointer("/data/max_sync_file_bytes").and_then(Value::as_u64).unwrap_or(u64::MAX);
        let mut seen: BTreeSet<String> = BTreeSet::new();
        // 先过滤（选择性同步/大小上限），再批量计算缺失哈希
        let mut scan_list: Vec<Scanned> = Vec::new();
        for item in found.drain(..) {
            if !path_selected(&folder.selected, &item.rel) { continue; }
            if item.is_symlink() {
                if item.link.is_empty() || item.link.len() > 4096 || item.link.contains('\0') {
                    self.host.log("warn", &format!("[sync] 跳过无效符号链接 {}", item.rel));
                    continue;
                }
            } else if item.size > max_file {
                self.host.log("warn", &format!("[sync] 跳过超过策略上限的文件 {}（{} > {max_file}）", item.rel, item.size));
                continue;
            }
            scan_list.push(item);
        }
        // 批量哈希（普通文件；符号链接用目标内容哈希）
        let hash_jobs: Vec<(String, std::path::PathBuf, u64, u64)> = scan_list.iter().filter(|x| x.is_symlink()).map(|x| (x.rel.clone(), x.abs.clone(), 0, x.mtime_ms)).collect();
        let _ = hash_jobs;
        let file_jobs: Vec<(String, std::path::PathBuf, u64, u64)> = scan_list.iter().filter(|x| !x.is_symlink()).map(|x| (x.rel.clone(), x.abs.clone(), x.size, x.mtime_ms)).collect();
        let hashed = self.batch_hash_missing(&file_jobs);
        let mut hi = 0usize;
        for item in scan_list {
            let Scanned { rel, abs, size, mtime_ms, mode: fmode, btime_ms, kind, link, uid, gid, xattrs } = item;
            let hash = if kind == "symlink" {
                blake3_hex(format!("symlink:{link}").as_bytes())
            } else {
                let h = hashed.get(hi).cloned().flatten();
                hi += 1;
                let Some(h) = h else { continue };
                h
            };
            seen.insert(rel.clone());
            let new_entry = Entry { size, mtime_ms, hash: hash.clone(), deleted: false, mode: fmode, btime_ms, kind: kind.clone(), link: link.clone(), uid, gid, xattrs: xattrs.clone() };
            let unchanged = idx.files.get(&rel).map(|e| *e == new_entry).unwrap_or(false);
            if unchanged { continue; }
            let same_content_as_old = idx.files.get(&rel).map(|e| !e.deleted && e.hash == hash && e.is_file() == new_entry.is_file() && e.link == link).unwrap_or(false);
            if !same_content_as_old {
                // 只有已跟踪过的文件内容被改写才归档旧状态；首次纳入索引（全新文件/首次全量扫描）不产生版本副本，
                // 否则万级文件首扫会为每个文件复制一份并反复重写版本清单（O(N²)）。
                let previously_tracked = idx.files.get(&rel).map(|e| !e.deleted).unwrap_or(false);
                if new_entry.is_file() {
                    if previously_tracked {
                        self.archive_version(&folder, &rel, &abs, &hash, size, "local");
                    }
                    to_upload.push((rel.clone(), hash.clone()));
                }
                let old_was_file = idx.files.get(&rel).map(|e| !e.deleted && e.is_file()).unwrap_or(false);
                if new_entry.is_symlink() && old_was_file {
                    // 文件变链接：仍把旧内容归档
                    self.archive_version(&folder, &rel, &abs, &hash, size, "local");
                }
            }
            idx.files.insert(rel, new_entry);
            changed = true;
        }
        // 本地删除 → 墓碑
        // 注意：正在应用远端版本的路径（整文件下载、CDC 块下载、等待清单）在冲突改名 / 原子替换期间可能短暂不存在，
        // 此时不能误判为本地删除并广播墓碑，否则会把对端的源文件删掉导致下载永远无法完成。
        let pending_rels: Vec<(String, String)> = self.pending_downloads.values().map(|p| (p.folder_id.clone(), p.rel.clone()))
            .chain(self.retry_downloads.iter().map(|(_, p)| (p.folder_id.clone(), p.rel.clone())))
            .chain(self.block_wait.values().map(|b| (b.folder_id.clone(), b.rel.clone())))
            .chain(self.block_downloads.values().map(|d| (d.folder_id.clone(), d.rel.clone())))
            .collect();
        for (rel, e) in idx.files.iter_mut() {
            if !e.deleted && !seen.contains(rel) {
                if pending_rels.iter().any(|(fid, r)| fid == id && r == rel) {
                    continue;
                }
                e.deleted = true;
                e.mtime_ms = now;
                changed = true;
            }
        }
        if changed {
            idx.clock += 1;
            self.indexes.insert(id.to_string(), idx.clone());
            self.save_index(id);
            self.save_hash_cache();
        }
        if let Some(f) = self.folders.iter_mut().find(|f| f.id == *id) {
            f.last_scan_ms = now;
        }
        // 计算索引摘要，避免无变化时重复广播
        let sig = fnv1a(&serde_json::to_string(&idx.files).unwrap_or_default()) ^ idx.clock;
        // 即使本地无变化，只要距上次广播超过 INDEX_REBROADCAST_MS 也重播一次（反熵），
        // 让暂停后恢复/曾短暂离线而错过索引更新的对端自动追平。
        let stale = now.saturating_sub(folder.last_broadcast_ms) >= INDEX_REBROADCAST_MS;
        let need_broadcast = changed || force || stale || self.last_sent_sig.get(id).copied() != Some(sig);
        if !folder.enabled || receive_only {
            return Ok(0);
        }
        if need_broadcast {
            for (rel, hash) in &to_upload {
                let abs = root.join(rel);
                let up_key = format!("{id}|{rel}|{hash}");
                if self.upload_done.contains(&up_key) {
                    continue;
                }
                let req_id = format!("up-{}", self.host.random_hex(8));
                self.pending_uploads.insert(req_id.clone(), (id.to_string(), up_key));
                cx.effect(eff_blob_add(&req_id, &abs.to_string_lossy()));
            }
            self.broadcast_index(id, &idx, cx);
            if let Some(f) = self.folders.iter_mut().find(|f| f.id == *id) {
                f.last_broadcast_ms = now;
            }
            self.last_sent_sig.insert(id.to_string(), sig);
        }
        if !to_upload.is_empty() {
            let n = to_upload.len() as u64;
            let bytes: u64 = to_upload.iter().filter_map(|(r, _)| idx.files.get(r).map(|e| e.size)).sum();
            self.bump(id, |s| {
                s.files_uploaded += n;
                s.bytes_uploaded += bytes;
            });
        }
        Ok(to_upload.len())
    }

    fn broadcast_index(&self, id: &str, idx: &FolderIndex, cx: &mut Ctx) {
        let Some(folder) = self.folder(id) else { return };
        let entries: Vec<(String, Entry)> = idx.files.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let chunks = chunk_entries(&entries, MAX_CHUNK_BYTES);
        let seq = self.host.random_hex(6);
        let total = chunks.len();
        for (i, chunk) in chunks.iter().enumerate() {
            let files: Vec<Value> = chunk.iter().map(|(rel, e)| json!([rel, e])).collect();
            cx.effect(eff_gossip_send(
                &folder.topic,
                json!({
                    "t": "idx",
                    "folder": id,
                    "device": self.node_id(),
                    "seq": seq,
                    "part": i,
                    "total": total,
                    "clock": idx.clock,
                    "files": files,
                }),
            ));
        }
    }

    // -----------------------------------------------------------------------
    // 接收远端索引并合并
    // -----------------------------------------------------------------------

    fn on_index_chunk(&mut self, from: &str, data: &Value, cx: &mut Ctx) {
        let (Some(folder_id), Some(seq), Some(part), Some(total)) = (
            data.get("folder").and_then(Value::as_str),
            data.get("seq").and_then(Value::as_str),
            data.get("part").and_then(Value::as_u64),
            data.get("total").and_then(Value::as_u64),
        ) else {
            return;
        };
        let Some(folder) = self.folder(folder_id).cloned() else { return };
        if !folder.enabled {
            return;
        }
        let total = total as usize;
        if total == 0 || total > 4096 || part as usize >= total {
            return;
        }
        let Some(files) = data.get("files").and_then(Value::as_array) else { return };
        let mut parsed: Vec<(String, Entry)> = Vec::new();
        for item in files {
            let Some(arr) = item.as_array() else { continue };
            let (Some(rel), Some(obj)) = (arr.first().and_then(Value::as_str), arr.get(1)) else { continue };
            let Ok(rel) = safe_rel(rel) else { continue };
            let mut e: Entry = serde_json::from_value(obj.clone()).unwrap_or_default();
            e.mode &= 0o7777;
            if !e.is_file() && !e.is_symlink() {
                continue;
            }
            if e.is_symlink() && (e.link.is_empty() || e.link.len() > 4096 || e.link.contains('\0')) {
                continue;
            }
            if e.xattrs.len() > 32 || e.xattrs.values().any(|v| v.len() > 32 * 1024) {
                e.xattrs.clear();
            }
            if !e.deleted && (e.hash.len() != 64 || !e.hash.chars().all(|c| c.is_ascii_hexdigit())) {
                continue;
            }
            parsed.push((rel, e));
        }
        let key = format!("{folder_id}|{from}|{seq}");
        let buf = self.chunks.entry(key.clone()).or_insert_with(|| ChunkBuffer { total, parts: vec![None; total] });
        if buf.total != total {
            return;
        }
        buf.parts[part as usize] = Some(parsed);
        if buf.parts.iter().any(|p| p.is_none()) {
            return;
        }
        let done = self.chunks.remove(&key).unwrap();
        let mut entries: Vec<(String, Entry)> = Vec::new();
        for p in done.parts.into_iter().flatten() {
            entries.extend(p);
        }
        self.merge_remote(folder_id, from, entries, cx);
    }

    fn merge_remote(&mut self, folder_id: &str, from: &str, entries: Vec<(String, Entry)>, cx: &mut Ctx) {
        // 记录哪些对等端宣告持有哪些文件版本，供后续块增量下载时并行向多个提供方拉块
        if !from.is_empty() && from != self.node_id() {
            for (rel, e) in &entries {
                if !e.deleted && e.hash.len() == 64 {
                    let k = format!("{}|{}|{}", folder_id, rel, e.hash);
                    let set = self.blk_owners.entry(k).or_default();
                    set.insert(from.to_string());
                    while set.len() > 16 {
                        let first = set.iter().next().cloned();
                        match first { Some(x) => { set.remove(&x); } None => break }
                    }
                }
            }
        }
        let Some(folder) = self.folder(folder_id).cloned() else { return };
        if !folder.enabled {
            return;
        }
        // 只发不收：不应用任何远端变更（文件/删除都忽略）
        if folder.mode == "send-only" {
            return;
        }
        let receive_only = folder.mode == "receive-only";
        let root = std::path::PathBuf::from(&folder.path);
        let mut idx = self.indexes.get(folder_id).cloned().unwrap_or_default();
        let mut local_changed = false;
        let mut need_rebroadcast = false;
        let now = self.host.now_ms();
        for (rel, remote) in entries {
            // 选择性同步（P1）：未选中的子路径既不下载也不删除本地文件
            if !path_selected(&folder.selected, &rel) {
                continue;
            }
            let abs = root.join(&rel);
            let local = idx.files.get(&rel).cloned();
            // 只收不发：远端永远优先（本地改动被覆盖，覆盖前归档旧版本）
            let decision = if receive_only {
                match &local {
                    Some(l) if !l.deleted && remote.deleted => MergeDecision::Delete,
                    Some(l) if !l.deleted && l.hash == remote.hash => MergeDecision::Keep,
                    _ if remote.deleted => MergeDecision::Keep,
                    _ => MergeDecision::Download,
                }
            } else {
                decide(local.as_ref(), &remote)
            };
            match decision {
                MergeDecision::Keep => {
                    // 远端墓碑 vs 本地删除：保留墓碑即可
                    if remote.deleted {
                        if let Some(l) = local.as_ref() {
                            if !l.deleted && remote.mtime_ms >= l.mtime_ms {
                                // 已在上面的 Decide::Delete 分支处理，不会到这里
                            }
                        }
                    } else if local.is_none() {
                        // 本地索引缺该文件（索引丢失）：补上索引但不下载（磁盘可能已有）
                        if abs.is_file() {
                            idx.files.insert(rel, remote);
                            local_changed = true;
                        }
                    } else if let Some(l) = local.as_ref() {
                        if l.deleted && remote.deleted && remote.mtime_ms > l.mtime_ms {
                            idx.files.insert(rel, remote);
                            local_changed = true;
                        }
                    }
                }
                MergeDecision::Delete => {
                    // 删除前归档本地内容，可随时 restore
                    if let Some(l) = local.as_ref() {
                        if !l.deleted {
                            self.archive_version(&folder, &rel, &abs, &l.hash, l.size, "deleted-local");
                        }
                    }
                    match std::fs::remove_file(&abs) {
                        Ok(()) => {
                            idx.files.insert(rel.clone(), remote.clone());
                            local_changed = true;
                            let fid = folder_id.to_string();
                            self.bump(&fid, |s| s.deletes += 1);
                            cx.effect(eff_notify("sync/event", json!({"action": "deleted", "folder": folder_id, "path": rel})));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            idx.files.insert(rel.clone(), remote.clone());
                            local_changed = true;
                        }
                        Err(e) => {
                            self.host.log("warn", &format!("[sync] 删除 {rel} 失败: {e}"));
                        }
                    }
                }
                MergeDecision::ConflictThenDownload | MergeDecision::Download => {
                    // 覆盖前归档本地旧内容（远端覆盖 / 冲突另存）
                    if let Some(l) = local.as_ref() {
                        if !l.deleted && l.hash != remote.hash {
                            let by = if decision == MergeDecision::ConflictThenDownload { "conflict-local" } else { "remote-overwrite" };
                            self.archive_version(&folder, &rel, &abs, &l.hash, l.size, by);
                        }
                    }
                    // 下载前先确保父目录存在由宿主导出时创建；冲突则重命名本地副本
                    if decision == MergeDecision::ConflictThenDownload {
                        let cname = conflict_name(&rel, now / 1000);
                        let cabs = root.join(&cname);
                        if std::fs::rename(&abs, &cabs).is_ok() {
                            let fid = folder_id.to_string();
                            self.bump(&fid, |s| s.conflicts += 1);
                            self.host.log("info", &format!("[sync] 冲突：本地 {rel} 已另存为 {cname}，采用远端版本"));
                            // 冲突副本作为新的本地文件，下一轮扫描会上传
                        }
                    }
                    if remote.is_symlink() {
                        // 跨平台文件语义：符号链接按目标重建，不传输内容 blob
                        let _ = std::fs::remove_file(&abs);
                        if let Some(parent) = abs.parent() { let _ = std::fs::create_dir_all(parent); }
                        #[cfg(unix)]
                        let linked = std::os::unix::fs::symlink(&remote.link, &abs).is_ok();
                        #[cfg(not(unix))]
                        let linked = { let _ = &remote.link; false };
                        if linked {
                            #[cfg(unix)]
                            apply_owner(&abs, remote.uid, remote.gid);
                            idx.files.insert(rel.clone(), remote.clone());
                            local_changed = true;
                            let fid = folder_id.to_string();
                            self.bump(&fid, |s| { s.files_downloaded += 1; });
                            cx.effect(eff_notify("sync/event", json!({"action": "symlink", "folder": folder_id, "path": rel, "target": remote.link})));
                        } else {
                            self.host.log("warn", &format!("[sync] 创建符号链接失败（平台不支持或目标非法）: {rel}"));
                        }
                        continue;
                    }
                    if remote.is_file() && remote.size >= BLOCK_MIN_FILE && remote.hash.len() == 64 {
                        // 块级 rsync 增量：先向对端请求清单，只拉缺失块；超时回退整文件 blob 下载。
                        let key = format!("{folder_id}|{rel}|{}", remote.hash);
                        self.block_wait.insert(key, BlockWait {
                            folder_id: folder_id.to_string(), rel: rel.clone(), hash: remote.hash.clone(),
                            size: remote.size, mtime_ms: remote.mtime_ms, mode: remote.mode, btime_ms: remote.btime_ms,
                            dest: abs.to_string_lossy().to_string(), first_req_ms: now, full: remote.clone(),
                        });
                        if folder.enabled {
                            cx.effect(eff_gossip_send(&folder.topic, json!({"t": "man_req", "folder": folder_id, "rel": rel, "hash": remote.hash, "device": self.node_id()})));
                        }
                    } else {
                        let req_id = format!("dl-{}", self.host.random_hex(8));
                        self.pending_downloads.insert(
                            req_id.clone(),
                            PendingDownload { folder_id: folder_id.to_string(), rel: rel.clone(), hash: remote.hash.clone(), size: remote.size, mtime_ms: remote.mtime_ms, mode: remote.mode, btime_ms: remote.btime_ms, dest: abs.to_string_lossy().to_string(), attempts: 0, full: remote.clone() },
                        );
                        cx.effect(eff_blob_download(&req_id, &remote.hash, &abs.to_string_lossy()));
                    }
                }
            }
        }
        if local_changed {
            idx.clock += 1;
            self.indexes.insert(folder_id.to_string(), idx.clone());
            self.save_hash_cache();
            self.indexes.get(folder_id).map(|i| i.clock);
            self.save_index(folder_id);
        }
        if need_rebroadcast || local_changed {
            // 本地索引发生变化（删除、墓碑更新）→ 广播并让对端确认
            need_rebroadcast = false;
            let _ = need_rebroadcast;
            let idx2 = self.indexes.get(folder_id).cloned().unwrap_or_default();
            if folder.enabled {
                self.broadcast_index(folder_id, &idx2, cx);
                self.last_sent_sig.insert(folder_id.to_string(), fnv1a(&serde_json::to_string(&idx2.files).unwrap_or_default()) ^ idx2.clock);
            }
        }
    }

    fn on_blob_added(&mut self, ev: &Value, _cx: &mut Ctx) {
        let req_id = ev.get("req_id").and_then(Value::as_str).unwrap_or("").to_string();
        let Some((_folder, key)) = self.pending_uploads.remove(&req_id) else { return };
        if ev.get("ok").and_then(Value::as_bool) == Some(true) {
            self.upload_done.insert(key);
        } else {
            self.host.log("warn", &format!("[sync] 上传文件到 blob 存储失败: {}", ev.get("error").cloned().unwrap_or(Value::Null)));
        }
    }

    fn on_blob_downloaded(&mut self, ev: &Value, cx: &mut Ctx) {
        let req_id = ev.get("req_id").and_then(Value::as_str).unwrap_or("").to_string();
        let Some(p) = self.pending_downloads.remove(&req_id) else { return };
        let ok = ev.get("ok").and_then(Value::as_bool) == Some(true);
        if !ok {
            let err = ev.get("error").cloned().unwrap_or(Value::Null);
            if p.attempts < 5 {
                // 远端可能尚未把文件写入 blob 存储（blob_add 与索引广播并发）：延迟重试
                let mut p2 = p;
                p2.attempts += 1;
                let due = self.host.now_ms() + 1500;
                let msg = format!("[sync] 下载 {} 失败（第 {} 次），稍后重试: {err}", p2.rel, p2.attempts);
                self.retry_downloads.push((due, p2));
                self.host.log("info", &msg);
            } else {
                self.host.log("warn", &format!("[sync] 下载 {} 重试多次仍失败，放弃: {err}", p.rel));
                cx.effect(eff_notify("sync/event", json!({"action": "download_failed", "folder": p.folder_id, "path": p.rel, "error": err})));
            }
            return;
        }
        // 还原文件语义：mtime + 权限位 + 属主 + xattr/ACL（Unix，best-effort）
        apply_entry_meta(std::path::Path::new(&p.dest), &p.full);
        // 整文件下载（含清单等待超时回退）完成后，把本地内容按 CDC 切块写入块缓存，
        // 这样后续对同一文件的增量修改仍能只传变化块，而不是全部重传。
        if p.full.is_file() && p.size >= BLOCK_MIN_FILE {
            if let Some(f) = self.folder(&p.folder_id).cloned() {
                let abs = std::path::Path::new(&f.path).join(&p.rel);
                if let Ok(mf) = manifest_of_file(&abs, BLOCK_SIZE) {
                    seed_cache_from_local(std::path::Path::new(&f.path), &p.rel, &mf);
                }
            }
        }
        // 仅当覆盖了此前已跟踪的本地内容时才归档 remote 版本；首次下载的新文件没有旧内容可归档，
        // 否则万级文件同步会为每个文件复制版本并反复重写版本清单（O(N²) 卡死）。
        let overwrites_known = self.indexes.get(&p.folder_id).and_then(|i| i.files.get(&p.rel)).map(|e| !e.deleted && e.hash != p.hash).unwrap_or(false);
        if overwrites_known {
            if let Some(f) = self.folder(&p.folder_id).cloned() {
                if p.full.is_file() {
                    self.archive_version(&f, &p.rel, std::path::Path::new(&p.dest), &p.hash, p.size, "remote");
                }
            }
        }
        self.bump(&p.folder_id, |s| {
            s.files_downloaded += 1;
            s.bytes_downloaded += p.size;
        });
        // 热路径原地更新索引，禁止整份 FolderIndex 克隆（万级文件时会退化成 O(N²)）。
        let idx = self.indexes.entry(p.folder_id.clone()).or_default();
        idx.files.insert(p.rel.clone(), Entry { size: p.size, mtime_ms: p.mtime_ms, hash: p.hash.clone(), deleted: false, mode: p.mode, btime_ms: p.btime_ms, ..p.full.clone() });
        idx.clock += 1;
        self.dirty_indexes.insert(p.folder_id.clone());
        self.hash_cache.insert(format!("{}|{}|{}", p.rel, p.size, p.mtime_ms), p.hash.clone());
        self.hash_cache_dirty = true;
        cx.effect(eff_notify("sync/event", json!({"action": "downloaded", "folder": p.folder_id, "path": p.rel, "size": p.size})));
    }


    // -----------------------------------------------------------------------
    // 块级 rsync 增量：清单请求/响应、块请求/响应、组装完成
    // -----------------------------------------------------------------------

    /// 带缓存的清单获取：文件 size/mtime 未变则直接复用上次清单（按 size+mtime 失效）。
    fn manifest_cached(&mut self, folder: &Folder, rel: &str) -> Option<FileManifest> {
        let abs = std::path::Path::new(&folder.path).join(rel);
        let md = std::fs::metadata(&abs).ok()?;
        let (size, mtime_ms) = (md.len(), file_mtime_ms(&md));
        let ck = format!("{}|{}", folder.id, rel);
        if let Some((s, m, mf)) = self.man_cache.get(&ck) {
            if *s == size && *m == mtime_ms {
                return Some(mf.clone());
            }
        }
        let mf = manifest_of_file(&abs, BLOCK_SIZE).ok()?;
        if self.man_cache.len() > 64 {
            self.man_cache.clear();
        }
        self.man_cache.insert(ck, (size, mtime_ms, mf.clone()));
        Some(mf)
    }

    fn send_blk_req(&mut self, folder: &Folder, key: &str, now: u64, cx: &mut Ctx) {
        let Some(d) = self.block_downloads.get(key).cloned() else { return };
        let per_req = if folder.limit_kbps == 0 { 16usize } else { ((folder.limit_kbps * 1000 / 8) / (BLOCK_SIZE as u64)).max(1) as usize };
        let cap = per_req.min(16);
        // 已知持有该文件版本的在线提供方（排除自身）；按 attempts 轮换起点
        let me = self.node_id();
        let mut providers: Vec<String> = self.blk_owners.get(key).map(|s| {
            let mut v: Vec<String> = s.iter().filter(|p| **p != me && (folder.peers.is_empty() || folder.peers.contains_key(*p))).cloned().collect();
            // 若在线过滤后为空但 peers 记录为空（旧路径），退回使用全部已知提供方
            if v.is_empty() && folder.peers.is_empty() { v = s.iter().filter(|p| **p != me).cloned().collect(); }
            v
        }).unwrap_or_default();
        providers.sort();
        providers.dedup();
        let attempts = d.attempts;
        // 仅请求「尚未拥有且不在途（或已超时）」的块，避免同一块被重复请求
        let miss: Vec<usize> = d.have.iter().enumerate()
            .filter(|(i, h)| !**h && d.inflight.get(i).map(|t| now.saturating_sub(*t) >= BLOCK_RETRY_MS).unwrap_or(true))
            .map(|(i, _)| i).take(cap * 8).collect();
        if miss.is_empty() { return; }
        let plan = plan_block_requests(&miss, &providers, attempts, cap);
        if plan.is_empty() { return; }
        if let Some(dd) = self.block_downloads.get_mut(key) {
            dd.last_req_ms = now;
            dd.attempts = dd.attempts.saturating_add(1);
            for (_, blocks) in &plan {
                for b in blocks { dd.inflight.insert(*b, now); }
            }
        }
        for (peer, blocks) in plan {
            let mut msg = json!({"t": "blk_req", "folder": d.folder_id, "rel": d.rel, "hash": d.hash, "blocks": blocks, "to": self.node_id(), "device": self.node_id()});
            if let Some(p) = peer {
                msg["peer"] = json!(p);
            }
            cx.effect(eff_gossip_send(&folder.topic, msg));
        }
    }

    fn on_man_req(&mut self, from: &str, folder: &Folder, data: &Value, cx: &mut Ctx) {
        let Some(rel) = data.get("rel").and_then(Value::as_str).and_then(|r| safe_rel(r).ok()) else { return };
        let Some(hash) = data.get("hash").and_then(Value::as_str).filter(|h| h.len() == 64) else { return };
        let Some(mf) = self.manifest_cached(folder, &rel) else { return };
        if mf.hash != hash { return; }
        self.host.log("info", &format!("[sync] 发送 {} 清单（{} 块）给 {}", rel, mf.blocks.len(), from));
        cx.effect(eff_gossip_send(&folder.topic, json!({"t": "man", "folder": folder.id, "rel": rel, "hash": hash, "manifest": mf, "to": from, "device": self.node_id()})));
    }

    fn on_man(&mut self, from: &str, folder: &Folder, data: &Value, cx: &mut Ctx) {
        if let Some(to) = data.get("to").and_then(Value::as_str) {
            if to != self.node_id() { return; }
        }
        if !from.is_empty() && from != self.node_id() {
            if let Some(h) = data.get("hash").and_then(Value::as_str).filter(|h| h.len() == 64) {
                if let Some(rel) = data.get("rel").and_then(Value::as_str) {
                    self.blk_owners.entry(format!("{}|{}|{}", folder.id, rel, h)).or_default().insert(from.to_string());
                }
            }
        }
        let Some(rel) = data.get("rel").and_then(Value::as_str).and_then(|r| safe_rel(r).ok()) else { return };
        let Some(hash) = data.get("hash").and_then(Value::as_str).filter(|h| h.len() == 64) else { return };
        let Ok(mf) = serde_json::from_value::<FileManifest>(data.get("manifest").cloned().unwrap_or(Value::Null)) else { return };
        if mf.hash != hash || mf.block_size == 0 || mf.block_size > (16 * 1024 * 1024) || mf.blocks.is_empty() || mf.blocks.len() > 100_000 {
            return;
        }
        if mf.blocks.iter().any(|h| h.len() != 64 || !h.chars().all(|c| c.is_ascii_hexdigit())) {
            return;
        }
        if mf.cdc {
            // CDC 清单必须给出与块数一致的块长度，且总长等于文件大小、每块在 [1, CDC_MAX] 内
            if mf.sizes.len() != mf.blocks.len() || mf.sizes.iter().sum::<u64>() != mf.size || mf.sizes.iter().any(|n| *n == 0 || *n > CDC_MAX as u64) {
                return;
            }
        } else {
            let expect = ((mf.size + mf.block_size - 1) / mf.block_size) as usize;
            if expect != mf.blocks.len() {
                return;
            }
        }
        let key = format!("{}|{}|{}", folder.id, rel, hash);
        let Some(w) = self.block_wait.remove(&key) else { return };
        let root = std::path::PathBuf::from(&folder.path);
        let missing = missing_blocks(&root, &rel, &mf);
        if missing.is_empty() {
            // 本地文件已具备全部块：直接按清单组装/确认，无需传输
            let abs = root.join(&rel);
            if manifest_of_file(&abs, mf.block_size as usize).map(|m| m.hash == hash).unwrap_or(false) {
                self.finish_block_download(&w.folder_id, &w.rel, &hash, w.size, w.mtime_ms, w.mode, w.btime_ms, &w.dest, &w.full, cx);
            } else {
                let req_id = format!("dl-{}", self.host.random_hex(8));
                self.pending_downloads.insert(req_id.clone(), PendingDownload { folder_id: w.folder_id, rel: w.rel, hash: w.hash, size: w.size, mtime_ms: w.mtime_ms, mode: w.mode, btime_ms: w.btime_ms, dest: w.dest.clone(), attempts: 0, full: w.full.clone() });
                cx.effect(eff_blob_download(&req_id, &hash, &w.dest));
            }
            return;
        }
        let mut have = vec![true; mf.blocks.len()];
        for i in &missing { have[*i] = false; }
        self.host.log("info", &format!("[sync] {} 清单 {} 块，本地缺 {} 块，开始块增量下载", rel, mf.blocks.len(), missing.len()));
        self.block_downloads.insert(key.clone(), BlockDownload {
            folder_id: w.folder_id, rel: w.rel, hash: w.hash, size: w.size, mtime_ms: w.mtime_ms,
            mode: w.mode, btime_ms: w.btime_ms,
            dest: w.dest, manifest: mf, have, inflight: BTreeMap::new(), last_req_ms: 0, attempts: 0, full: w.full.clone(),
        });
        self.send_blk_req(folder, &key, self.host.now_ms(), cx);
    }

    fn on_blk_req(&mut self, from: &str, folder: &Folder, data: &Value, cx: &mut Ctx) {
        let Some(rel) = data.get("rel").and_then(Value::as_str).and_then(|r| safe_rel(r).ok()) else { return };
        let Some(hash) = data.get("hash").and_then(Value::as_str).filter(|h| h.len() == 64) else { return };
        let to = data.get("to").and_then(Value::as_str).unwrap_or(from);
        // 定向提供方约束：请求方指定了「只由某个已知持有该块的节点回包」，其余节点直接忽略，避免重复回包浪费带宽
        if let Some(peer) = data.get("peer").and_then(Value::as_str) {
            if peer != self.node_id() {
                return;
            }
        }
        let abs = std::path::Path::new(&folder.path).join(&rel);
        let Some(mf) = self.manifest_cached(folder, &rel) else { return };
        if mf.hash != hash { return; }
        let Some(req) = data.get("blocks").and_then(Value::as_array) else { return };
        // 出块限速（P1）：limit_kbps>0 时按 1 秒窗口限制发出的原始字节数，超出则本轮不发，请求方按 BLOCK_RETRY_MS 重试
        let now_ms = self.host.now_ms();
        let budget = folder.limit_kbps * 1000 / 8;
        let (win_start, used) = self.serve_rate.get(&folder.id).copied().unwrap_or((now_ms, 0));
        let (win_start, mut used) = if folder.limit_kbps > 0 && now_ms.saturating_sub(win_start) >= 1000 { (now_ms, 0) } else { (win_start, used) };
        let mut sent = 0u64;
        for (n, idx) in req.iter().filter_map(Value::as_u64).enumerate() {
            if n >= 32 { break; }
            let i = idx as usize;
            if i >= mf.blocks.len() { continue; }
            let Some((bytes, bh)) = read_manifest_block(&abs, &mf, i) else { continue };
            if bh != mf.blocks[i] { continue; }
            if folder.limit_kbps > 0 && used.saturating_add(bytes.len() as u64) > budget {
                break;
            }
            used = used.saturating_add(bytes.len() as u64);
            sent += 1;
            // 自动压缩传输：块 ≥ 512B 时尝试 LZ4 块压缩，只有确实变小（≥5%）才压缩并标记 enc=lz4，否则原样发送
            let (payload, enc) = encode_block_payload(&bytes);
            cx.effect(eff_gossip_send(&folder.topic, json!({
                "t": "blk", "folder": folder.id, "rel": rel, "hash": hash, "index": i,
                "data": payload, "enc": enc, "size": bytes.len(), "to": to, "device": self.node_id(),
            })));
        }
        if folder.limit_kbps > 0 {
            self.serve_rate.insert(folder.id.clone(), (win_start, used));
        }
        if sent > 0 {
            let fid = folder.id.clone();
            self.bump(&fid, |s| s.blocks_sent += sent);
        }
    }

    fn on_blk(&mut self, _from: &str, folder: &Folder, data: &Value, cx: &mut Ctx) {
        if let Some(to) = data.get("to").and_then(Value::as_str) {
            if to != self.node_id() { return; }
        }
        let Some(rel) = data.get("rel").and_then(Value::as_str) else { return };
        let Some(hash) = data.get("hash").and_then(Value::as_str) else { return };
        let Some(index) = data.get("index").and_then(Value::as_u64).map(|v| v as usize) else { return };
        let Some(b64) = data.get("data").and_then(Value::as_str) else { return };
        let enc = data.get("enc").and_then(Value::as_str).unwrap_or("raw");
        let Some(mut bytes) = b64_decode(b64) else { return };
        if enc == "lz4" {
            let expect_size = data.get("size").and_then(Value::as_u64).unwrap_or(0) as usize;
            match lz4_decompress(&bytes, expect_size) {
                Some(d) => bytes = d,
                None => {
                    self.host.log("warn", &format!("[sync] 压缩块解压失败 {rel} #{index}，丢弃等待重发"));
                    return;
                }
            }
        }
        let key = format!("{}|{}|{}", folder.id, rel, hash);
        let Some(d) = self.block_downloads.get(&key).cloned() else { return };
        if index >= d.manifest.blocks.len() { return; }
        let expect = &d.manifest.blocks[index];
        if blake3_hex(&bytes) != *expect {
            self.host.log("warn", &format!("[sync] 块校验失败 {rel} #{index}，丢弃并重试"));
            let root = std::path::PathBuf::from(&folder.path);
            let _ = std::fs::remove_file(block_cache_path(&root, expect));
            return;
        }
        let root = std::path::PathBuf::from(&folder.path);
        let cache = block_cache_path(&root, expect);
        if let Some(parent) = cache.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = cache.with_extension("part");
        if std::fs::write(&tmp, &bytes).is_err() || std::fs::rename(&tmp, &cache).is_err() {
            return;
        }
        let done = if let Some(dd) = self.block_downloads.get_mut(&key) {
            dd.have[index] = true;
            dd.inflight.remove(&index);
            dd.have.iter().all(|x| *x)
        } else { false };
        if done {
            let dd = self.block_downloads.remove(&key).unwrap();
            seed_cache_from_local(&root, &dd.rel, &dd.manifest);
            match assemble_from_cache(&root, std::path::Path::new(&dd.dest), &dd.manifest) {
                Ok(()) => {
                    self.host.log("info", &format!("[sync] 块增量组装完成 {}（{} 块）", dd.rel, dd.manifest.blocks.len()));
                    self.finish_block_download(&dd.folder_id, &dd.rel, &dd.hash, dd.size, dd.mtime_ms, dd.mode, dd.btime_ms, &dd.dest, &dd.full, cx);
                }
                Err(e) => {
                    self.host.log("warn", &format!("[sync] 块组装失败 {}: {e}，回退整文件下载", dd.rel));
                    let req_id = format!("dl-{}", self.host.random_hex(8));
                    let h = dd.hash.clone();
                    let dest = dd.dest.clone();
                    self.pending_downloads.insert(req_id.clone(), PendingDownload { folder_id: dd.folder_id, rel: dd.rel, hash: dd.hash, size: dd.size, mtime_ms: dd.mtime_ms, mode: dd.mode, btime_ms: dd.btime_ms, dest: dd.dest, attempts: 0, full: dd.full.clone() });
                    cx.effect(eff_blob_download(&req_id, &h, &dest));
                }
            }
        } else {
            self.send_blk_req(folder, &key, self.host.now_ms(), cx);
        }
    }

    fn finish_block_download(&mut self, folder_id: &str, rel: &str, hash: &str, size: u64, mtime_ms: u64, mode: u32, btime_ms: u64, dest: &str, extra: &Entry, cx: &mut Ctx) {
        let mut meta = extra.clone();
        meta.mtime_ms = mtime_ms;
        meta.mode = mode;
        meta.btime_ms = btime_ms;
        apply_entry_meta(std::path::Path::new(dest), &meta);
        let overwrites_known = self.indexes.get(folder_id).and_then(|i| i.files.get(rel)).map(|e| !e.deleted && e.hash != hash).unwrap_or(false);
        if overwrites_known {
            if let Some(f) = self.folder(folder_id).cloned() {
                self.archive_version(&f, rel, std::path::Path::new(dest), hash, size, "remote");
            }
        }
        self.bump(folder_id, |s| {
            s.files_downloaded += 1;
            s.bytes_downloaded += size;
        });
        let idx = self.indexes.entry(folder_id.to_string()).or_default();
        idx.files.insert(rel.to_string(), Entry { size, mtime_ms, hash: hash.to_string(), deleted: false, mode, btime_ms, ..extra.clone() });
        idx.clock += 1;
        self.dirty_indexes.insert(folder_id.to_string());
        self.hash_cache.insert(format!("{rel}|{size}|{mtime_ms}"), hash.to_string());
        self.hash_cache_dirty = true;
        cx.effect(eff_notify("sync/event", json!({"action": "downloaded", "folder": folder_id, "path": rel, "size": size, "mode": "block_delta"})));
    }

    fn tick(&mut self, cx: &mut Ctx) {
        self.tick += 1;
        let now = self.host.now_ms();
        if self.stats_dirty && self.tick % 5 == 0 {
            self.save_all_stats();
            self.stats_dirty = false;
        }
        if self.tick % 5 == 0 {
            if !self.dirty_indexes.is_empty() {
                let ids: Vec<String> = self.dirty_indexes.iter().cloned().collect();
                self.dirty_indexes.clear();
                for id in ids { self.save_index(&id); }
            }
            if self.hash_cache_dirty {
                self.save_hash_cache();
                self.hash_cache_dirty = false;
            }
        }
        // 原生事件驱动：FSEvents/inotify/ReadDirectoryChangesW 标记的目录立即扫描（不再等轮询周期）
        // 正在应用远端下载时，本地新落盘文件已由下载路径写入索引，无需 watcher 反复全量扫描
        let downloads_active = !self.pending_downloads.is_empty() || !self.block_wait.is_empty() || !self.block_downloads.is_empty();
        let dirty_ids: Vec<String> = {
            let mut d = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
            if downloads_active {
                // 保留脏标记延迟到下载结束后再扫描，丢弃当前批次以免饥饿
                Vec::new()
            } else {
                std::mem::take(&mut *d).into_iter().collect()
            }
        };
        for id in dirty_ids {
            let enabled = self.folders.iter().any(|f| f.id == id && f.enabled);
            if !enabled { continue; }
            if let Err(e) = self.scan_and_broadcast(&id, cx, false) {
                self.host.log("warn", &format!("[sync] 原生事件触发扫描 {id} 失败: {e}"));
            }
        }
        // 块级增量：等待清单超时回退整文件 blob；未完成块请求定时重发
        let wait_keys: Vec<String> = self.block_wait.keys().cloned().collect();
        for key in wait_keys {
            let Some(w) = self.block_wait.get(&key).cloned() else { continue };
            if now.saturating_sub(w.first_req_ms) >= MANIFEST_WAIT_MS {
                // 已进入块下载则移除等待项
                if self.block_downloads.contains_key(&key) {
                    self.block_wait.remove(&key);
                    continue;
                }
                self.block_wait.remove(&key);
                if let Ok(md) = std::fs::metadata(&w.dest) {
                    if md.len() == w.size { continue; }
                }
                self.host.log("info", &format!("[sync] 未收到 {}/{} 清单，回退整文件下载", w.folder_id, w.rel));
                let req_id = format!("dl-{}", self.host.random_hex(8));
                let dest = w.dest.clone();
                let hash = w.hash.clone();
                self.pending_downloads.insert(req_id.clone(), PendingDownload { folder_id: w.folder_id, rel: w.rel, hash: w.hash, size: w.size, mtime_ms: w.mtime_ms, mode: w.mode, btime_ms: w.btime_ms, dest: w.dest, attempts: 0, full: w.full.clone() });
                cx.effect(eff_blob_download(&req_id, &hash, &dest));
            }
        }
        let retry_keys: Vec<String> = self.block_downloads.keys().cloned().collect();
        for key in retry_keys {
            let Some(d) = self.block_downloads.get(&key).cloned() else { continue };
            if now.saturating_sub(d.last_req_ms) < BLOCK_RETRY_MS { continue; }
            let Some(folder) = self.folder(&d.folder_id).cloned() else { continue };
            if !folder.enabled { continue; }
            if d.have.iter().all(|x| *x) { continue; }
            self.send_blk_req(&folder, &key, now, cx);
        }
        // 失败下载重试
        if !self.retry_downloads.is_empty() {
            let mut due_now = Vec::new();
            let mut keep = Vec::new();
            for (due, p) in std::mem::take(&mut self.retry_downloads) {
                if due <= now {
                    due_now.push(p);
                } else {
                    keep.push((due, p));
                }
            }
            self.retry_downloads = keep;
            for p in due_now {
                // 文件已就位（其他途径下载成功）则跳过
                if let Ok(md) = std::fs::metadata(&p.dest) {
                    if md.len() == p.size {
                        continue;
                    }
                }
                let req_id = format!("dl-{}", self.host.random_hex(8));
                cx.effect(eff_blob_download(&req_id, &p.hash, &p.dest));
                self.pending_downloads.insert(req_id, p);
            }
        }
        // 设备心跳
        if self.tick % HI_INTERVAL_TICKS == 0 {
            for f in self.folders.iter_mut() {
                f.peers.retain(|_, t| now.saturating_sub(*t) < PEER_TTL_MS);
            }
            for f in self.folders.clone() {
                if f.enabled {
                    cx.effect(eff_gossip_send(&f.topic, json!({"t": "hi", "folder": f.id, "device": self.node_id(), "ts": now})));
                }
            }
            // 全球发现 / 会合中继公告（v16）：discover 的目录广播目录 ID（匿名，无文件内容），relay 节点广播自己；同时发起 who 会合查询
            let any_disc = self.folders.iter().any(|f| f.discover);
            let any_relay = self.folders.iter().any(|f| f.relay);
            if any_disc || any_relay {
                if !self.discover_joined {
                    cx.effect(eff_gossip_join(DISCOVER_TOPIC));
                    self.discover_joined = true;
                }
                for f in self.folders.clone() {
                    if f.discover || f.relay {
                        cx.effect(eff_gossip_send(DISCOVER_TOPIC, json!({"t": "dir", "id": f.id, "name": f.id, "device": self.node_id(), "relay": f.relay, "ts": now})));
                    }
                }
                if any_relay {
                    cx.effect(eff_gossip_send(DISCOVER_TOPIC, json!({"t": "relay", "device": self.node_id(), "ts": now})));
                }
                if any_disc {
                    cx.effect(eff_gossip_send(DISCOVER_TOPIC, json!({"t": "who", "device": self.node_id(), "ts": now})));
                }
            }
        }
        // 周期扫描
        if self.tick % SCAN_INTERVAL_TICKS == 0 {
            let ids: Vec<String> = self.folders.iter().filter(|f| f.enabled).map(|f| f.id.clone()).collect();
            for id in ids {
                let resp = self.host.call(json!({"op": "policy_check", "action": "gossip", "peer": ""}));
                if resp.get("ok").and_then(Value::as_bool) == Some(true) && resp.pointer("/data/allowed").and_then(Value::as_bool) == Some(false) {
                    continue;
                }
                if let Err(e) = self.scan_and_broadcast(&id, cx, false) {
                    self.host.log("warn", &format!("[sync] 扫描 {id} 失败: {e}"));
                }
            }
        }
    }

    fn handle_gossip(&mut self, topic: &str, from: &str, data: &Value, cx: &mut Ctx) {
        let Some(folder) = self.folders.iter().find(|f| f.topic == topic).cloned() else { return };
        if data.get("folder").and_then(Value::as_str) != Some(folder.id.as_str()) {
            return;
        }
        // 设备信任名单：名单非空时，只接受名单内设备的同步消息（索引/清单/块请求全部忽略）
        if !trusted_ok(&folder.trusted, from) {
            return;
        }
        // 防伪造：device 字段必须等于 gossip 信封验签后的来源节点
        if let Some(dev) = data.get("device").and_then(Value::as_str) {
            if dev != from {
                return;
            }
        }
        match data.get("t").and_then(Value::as_str) {
            Some("hi") => {
                let resume = data.get("resume").and_then(Value::as_bool).unwrap_or(false);
                if let Some(f) = self.folders.iter_mut().find(|f| f.id == folder.id) {
                    let is_new = !f.peers.contains_key(from);
                    f.peers.insert(from.to_string(), self.host.now_ms());
                    if is_new || resume {
                        // 新设备出现：立即广播本机索引（即使为空，也用于探测/触发对端回播）并通知
                        let idx = self.indexes.get(&folder.id).cloned().unwrap_or_default();
                        self.broadcast_index(&folder.id, &idx, cx);
                        self.last_sent_sig.insert(folder.id.clone(), fnv1a(&serde_json::to_string(&idx.files).unwrap_or_default()) ^ idx.clock);
                        cx.effect(eff_notify("sync/event", json!({"action": "peer_online", "folder": folder.id, "peer": from})));
                    }
                }
            }
            Some("man_req") => self.on_man_req(from, &folder, data, cx),
            Some("man") => self.on_man(from, &folder, data, cx),
            Some("blk_req") => self.on_blk_req(from, &folder, data, cx),
            Some("blk") => self.on_blk(from, &folder, data, cx),
            Some("idx") => {
                // 收到索引但尚未记录对端（可能它的 hi 丢了）：记下来，并回播一次本机索引（非空时）
                let known = self.folders.iter().find(|f| f.id == folder.id).map(|f| f.peers.contains_key(from)).unwrap_or(false);
                if !known {
                    if let Some(f) = self.folders.iter_mut().find(|f| f.id == folder.id) {
                        f.peers.insert(from.to_string(), self.host.now_ms());
                    }
                    let idx = self.indexes.get(&folder.id).cloned().unwrap_or_default();
                    if !idx.files.is_empty() {
                        self.broadcast_index(&folder.id, &idx, cx);
                        self.last_sent_sig.insert(folder.id.clone(), fnv1a(&serde_json::to_string(&idx.files).unwrap_or_default()) ^ idx.clock);
                    }
                    cx.effect(eff_notify("sync/event", json!({"action": "peer_online", "folder": folder.id, "peer": from})));
                }
                self.on_index_chunk(from, data, cx);
            }
            _ => {}
        }
    }
}

/// 全局发现 / 会合中继主题（所有启用 discover/relay 的节点都会订阅；只承载目录 ID、设备在线时间等会合元数据，不含任何文件内容）。
const DISCOVER_TOPIC: &str = "3602b9cbd40d9586f0218265f78796cf0d74891ae14ea66de43b0cc564ab7348"; // = sha256("stardust-sync-discover-v1")，hex 32 字节

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlagKind { Discover, Relay }

fn entry_with_id(id: &str, v: &Value) -> Value {
    let mut o = v.clone();
    if let Some(m) = o.as_object_mut() {
        m.insert("id".into(), json!(id));
    }
    o
}

/// 读取文件权限位（Unix mode & 0o7777；非 Unix 返回 0 = 不保留）。
fn file_mode(md: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        md.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        let _ = md;
        0
    }
}

/// 文件修改时间（毫秒；失败返回 0）。
fn file_mtime_ms(md: &std::fs::Metadata) -> u64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 文件创建时间（best-effort；Unix birthtime 支持的文件系统才有值，否则 0）。
fn file_btime_ms(md: &std::fs::Metadata) -> u64 {
    md.created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
struct Scanned {
    rel: String,
    abs: std::path::PathBuf,
    size: u64,
    mtime_ms: u64,
    mode: u32,
    btime_ms: u64,
    kind: String,
    link: String,
    uid: Option<u32>,
    gid: Option<u32>,
    xattrs: BTreeMap<String, String>,
}
impl Scanned {
    fn is_symlink(&self) -> bool { self.kind == "symlink" }
}

fn hex_enc(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    for b in data { use std::fmt::Write; let _ = write!(&mut s, "{b:02x}"); }
    s
}
fn hex_dec(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 { return None; }
    let mut out = Vec::with_capacity(s.len() / 2);
    let b = s.as_bytes();
    for i in (0..b.len()).step_by(2) {
        let hi = (b[i] as char).to_digit(16)?;
        let lo = (b[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// 采集扩展属性（含 Linux POSIX ACL：system.posix_acl_access / default）。
/// 限 32 个属性、单个 ≤ 16KB，避免索引膨胀；读取失败的属性跳过。
#[cfg(unix)]
fn read_xattrs(path: &std::path::Path) -> BTreeMap<String, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let mut map = BTreeMap::new();
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else { return map };
    unsafe {
        #[cfg(target_os = "linux")]
        let size = libc::listxattr(cpath.as_ptr(), std::ptr::null_mut(), 0);
        #[cfg(target_os = "macos")]
        let size = libc::listxattr(cpath.as_ptr(), std::ptr::null_mut(), 0, 0);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let size: libc::ssize_t = -1;
        if size <= 0 || size > 64 * 1024 { return map; }
        let mut names = vec![0u8; size as usize];
        #[cfg(target_os = "linux")]
        let got = libc::listxattr(cpath.as_ptr(), names.as_mut_ptr() as *mut libc::c_char, names.len());
        #[cfg(target_os = "macos")]
        let got = libc::listxattr(cpath.as_ptr(), names.as_mut_ptr() as *mut libc::c_char, names.len(), 0);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let got: libc::ssize_t = -1;
        if got <= 0 { return map; }
        names.truncate(got as usize);
        for raw in names.split(|b| *b == 0) {
            if raw.is_empty() || map.len() >= 32 { continue; }
            let Ok(name) = std::str::from_utf8(raw) else { continue };
            // 跳过内核安全标签与 macOS 系统 ACL 以外的受保护项（读取多会 EPERM，且不应跨机复制）
            if name.starts_with("security.") || name.starts_with("trusted.") { continue; }
            let Ok(cname) = CString::new(name) else { continue };
            #[cfg(target_os = "linux")]
            let vsize = libc::getxattr(cpath.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0);
            #[cfg(target_os = "macos")]
            let vsize = libc::getxattr(cpath.as_ptr(), cname.as_ptr(), std::ptr::null_mut(), 0, 0, 0);
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let vsize: libc::ssize_t = -1;
            if vsize <= 0 || vsize > 16 * 1024 { continue; }
            let mut val = vec![0u8; vsize as usize];
            #[cfg(target_os = "linux")]
            let vgot = libc::getxattr(cpath.as_ptr(), cname.as_ptr(), val.as_mut_ptr() as *mut libc::c_void, val.len());
            #[cfg(target_os = "macos")]
            let vgot = libc::getxattr(cpath.as_ptr(), cname.as_ptr(), val.as_mut_ptr() as *mut libc::c_void, val.len(), 0, 0);
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let vgot: libc::ssize_t = -1;
            if vgot > 0 {
                val.truncate(vgot as usize);
                map.insert(name.to_string(), hex_enc(&val));
            }
        }
    }
    map
}
#[cfg(not(unix))]
fn read_xattrs(_path: &std::path::Path) -> BTreeMap<String, String> { BTreeMap::new() }

/// 回写扩展属性/ACL（best-effort：权限不足、目标文件系统不支持时静默跳过，不阻断同步）。
#[cfg(unix)]
fn write_xattrs(path: &std::path::Path, xattrs: &BTreeMap<String, String>) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    if xattrs.is_empty() { return; }
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else { return };
    for (name, hex) in xattrs.iter().take(32) {
        if name.starts_with("security.") || name.starts_with("trusted.") { continue; }
        let Some(val) = hex_dec(hex) else { continue };
        if val.len() > 16 * 1024 { continue; }
        let Ok(cname) = CString::new(name.as_str()) else { continue };
        unsafe {
            #[cfg(target_os = "linux")]
            { libc::setxattr(cpath.as_ptr(), cname.as_ptr(), val.as_ptr() as *const libc::c_void, val.len(), 0); }
            #[cfg(target_os = "macos")]
            { libc::setxattr(cpath.as_ptr(), cname.as_ptr(), val.as_ptr() as *const libc::c_void, val.len(), 0, 0); }
        }
    }
}
#[cfg(not(unix))]
fn write_xattrs(_path: &std::path::Path, _xattrs: &BTreeMap<String, String>) {}

/// 回写属主（Unix；非 root 时仅同属主/可 chown 才成功，失败静默）。
fn apply_owner(path: &std::path::Path, uid: Option<u32>, gid: Option<u32>) {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if uid.is_none() && gid.is_none() { return; }
        let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else { return };
        let u = uid.unwrap_or(u32::MAX);
        let g = gid.unwrap_or(u32::MAX);
        unsafe { libc::chown(cpath.as_ptr(), u, g); }
    }
    #[cfg(not(unix))]
    { let _ = (path, uid, gid); }
}

/// 采集文件 uid/gid（Unix）。
fn file_owner(md: &std::fs::Metadata) -> (Option<u32>, Option<u32>) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (Some(md.uid()), Some(md.gid()))
    }
    #[cfg(not(unix))]
    { let _ = md; (None, None) }
}

/// 下载完成后回写全部文件语义：mtime + 权限位 + 属主 + xattr/ACL。
fn apply_entry_meta(path: &std::path::Path, e: &Entry) {
    apply_file_meta(path, e.mtime_ms, e.mode);
    apply_owner(path, e.uid, e.gid);
    write_xattrs(path, &e.xattrs);
}

/// 下载完成后回写元数据：修改时间（mtime）+ 权限位（Unix）。创建时间无法通过标准库回写，只在索引中记录。
fn apply_file_meta(path: &std::path::Path, mtime_ms: u64, mode: u32) {
    if mtime_ms > 0 {
        if let Some(t) = std::time::SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_millis(mtime_ms)) {
            let _ = set_mtime(path, t);
        }
    }
    #[cfg(unix)]
    if mode != 0 {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o7777));
    }
    #[cfg(not(unix))]
    let _ = mode;
}

/// 选择性同步：selected 为空 = 全部；否则 rel 必须等于某个选中路径或位于其目录下。
pub fn path_selected(selected: &[String], rel: &str) -> bool {
    if selected.is_empty() {
        return true;
    }
    selected.iter().any(|p| {
        let p = p.trim_matches('/');
        !p.is_empty() && (rel == p || rel.starts_with(&format!("{p}/")))
    })
}

/// 自动压缩（P0）：LZ4 raw block 压缩（无第三方依赖）。返回空 Vec 表示放弃压缩。
pub fn lz4_compress(src: &[u8]) -> Vec<u8> {
    const HASH_LOG: u32 = 12;
    const MIN_MATCH: usize = 4;
    if src.len() < MIN_MATCH + 8 {
        return Vec::new();
    }
    let mut out: Vec<u8> = Vec::with_capacity(src.len());
    let mut table = vec![u32::MAX; 1 << HASH_LOG];
    let (mut i, mut anchor) = (0usize, 0usize);
    let limit = src.len().saturating_sub(12);
    while i < limit {
        let seq = u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]]);
        let h = (seq.wrapping_mul(2654435761) >> (32 - HASH_LOG)) as usize;
        let cand = table[h];
        table[h] = i as u32;
        if cand != u32::MAX && i > cand as usize && i - cand as usize <= 65535
            && src[cand as usize..cand as usize + 4] == src[i..i + 4]
        {
            let mut mlen = 4usize;
            while i + mlen < src.len() && src[cand as usize + mlen] == src[i + mlen] {
                mlen += 1;
            }
            let lit = i - anchor;
            let ml = mlen - MIN_MATCH;
            out.push(((lit.min(15) as u8) << 4) | (ml.min(15) as u8));
            if lit >= 15 {
                let mut r = lit - 15;
                while r >= 255 { out.push(255); r -= 255; }
                out.push(r as u8);
            }
            out.extend_from_slice(&src[anchor..i]);
            out.extend_from_slice(&((i - cand as usize) as u16).to_le_bytes());
            if ml >= 15 {
                let mut r = ml - 15;
                while r >= 255 { out.push(255); r -= 255; }
                out.push(r as u8);
            }
            i += mlen;
            anchor = i;
        } else {
            i += 1;
        }
    }
    let lit = src.len() - anchor;
    out.push((lit.min(15) as u8) << 4);
    if lit >= 15 {
        let mut r = lit - 15;
        while r >= 255 { out.push(255); r -= 255; }
        out.push(r as u8);
    }
    out.extend_from_slice(&src[anchor..]);
    out
}

/// LZ4 raw block 解压；`expected` 为原始长度，校验不一致返回 None。
pub fn lz4_decompress(src: &[u8], expected: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(expected.min(64 * 1024 * 1024));
    let mut i = 0usize;
    while i < src.len() {
        let tok = src[i];
        i += 1;
        let mut lit = (tok >> 4) as usize;
        if lit == 15 {
            loop {
                let b = *src.get(i)?;
                i += 1;
                lit += b as usize;
                if b != 255 { break; }
            }
        }
        let end = i.checked_add(lit)?;
        if end > src.len() || out.len() + lit > expected {
            return None;
        }
        out.extend_from_slice(&src[i..end]);
        i = end;
        if i >= src.len() {
            break;
        }
        if i + 2 > src.len() {
            return None;
        }
        let off = u16::from_le_bytes([src[i], src[i + 1]]) as usize;
        i += 2;
        if off == 0 || off > out.len() {
            return None;
        }
        let mut ml = (tok & 0x0f) as usize;
        if ml == 15 {
            loop {
                let b = *src.get(i)?;
                i += 1;
                ml += b as usize;
                if b != 255 { break; }
            }
        }
        let ml = ml + 4;
        if out.len() + ml > expected {
            return None;
        }
        let mut pos = out.len() - off;
        for _ in 0..ml {
            let b = out[pos];
            out.push(b);
            pos += 1;
        }
    }
    if out.len() != expected {
        return None;
    }
    Some(out)
}

/// 块负载编码：≥512B 且 LZ4 压缩后至少小 5% 才压缩（返回 base64 + "lz4"），否则原样 base64 + "raw"。
fn encode_block_payload(bytes: &[u8]) -> (String, &'static str) {
    if bytes.len() >= 512 {
        let c = lz4_compress(bytes);
        if !c.is_empty() && c.len() * 100 <= bytes.len() * 95 {
            return (b64_encode(&c), "lz4");
        }
    }
    (b64_encode(bytes), "raw")
}

/// 行级差异（LCS，规模上限 600 行；超出则退化为前缀/后缀摘要）。
fn line_diff(a: &str, b: &str) -> (Vec<String>, usize, usize) {
    const MAX: usize = 600;
    let al: Vec<&str> = a.lines().collect();
    let bl: Vec<&str> = b.lines().collect();
    if al.len() > MAX || bl.len() > MAX {
        let mut pre = 0usize;
        while pre < al.len().min(bl.len()) && al[pre] == bl[pre] { pre += 1; }
        let (mut sa, mut sb) = (al.len(), bl.len());
        while sa > pre && sb > pre && al[sa - 1] == bl[sb - 1] { sa -= 1; sb -= 1; }
        let removed = sa.saturating_sub(pre);
        let added = sb.saturating_sub(pre);
        return (vec![format!("(文件较大：前 {pre} 行相同，其后 -{removed} / +{added} 行，已省略逐行差异)")], added, removed);
    }
    let (n, m) = (al.len(), bl.len());
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if al[i] == bl[j] { dp[i + 1][j + 1] + 1 } else { dp[i + 1][j].max(dp[i][j + 1]) };
        }
    }
    let (mut i, mut j, mut out, mut added, mut removed) = (0usize, 0usize, Vec::new(), 0usize, 0usize);
    while i < n && j < m {
        if al[i] == bl[j] { out.push(format!("  {}", al[i])); i += 1; j += 1; }
        else if dp[i + 1][j] >= dp[i][j + 1] { out.push(format!("- {}", al[i])); removed += 1; i += 1; }
        else { out.push(format!("+ {}", bl[j])); added += 1; j += 1; }
    }
    while i < n { out.push(format!("- {}", al[i])); removed += 1; i += 1; }
    while j < m { out.push(format!("+ {}", bl[j])); added += 1; j += 1; }
    (out, added, removed)
}

fn set_mtime(path: &std::path::Path, t: std::time::SystemTime) -> std::io::Result<()> {
    let f = std::fs::File::options().write(true).open(path)?;
    f.set_modified(t)
}

impl Plugin for SyncPlugin {
    fn new(host: Host) -> Self {
        let folders: Vec<Folder> = serde_json::from_value(host.kv_get("folders")).unwrap_or_default();
        let mut indexes = BTreeMap::new();
        for f in &folders {
            let idx: FolderIndex = serde_json::from_value(host.kv_get(&Self::index_key(&f.id))).unwrap_or_default();
            indexes.insert(f.id.clone(), idx);
        }
        let hash_cache: BTreeMap<String, String> = serde_json::from_value(host.kv_get("hash_cache")).unwrap_or_default();
        let mut versions: BTreeMap<String, Vec<VersionEntry>> = BTreeMap::new();
        for f in &folders {
            let v: Vec<VersionEntry> = serde_json::from_value(host.kv_get(&format!("versions/{}", f.id))).unwrap_or_default();
            if !v.is_empty() {
                versions.insert(f.id.clone(), v);
            }
        }
        let stats: BTreeMap<String, SyncStats> = serde_json::from_value(host.kv_get("stats")).unwrap_or_default();
        let discovered: BTreeMap<String, Value> = serde_json::from_value(host.kv_get("discovered")).unwrap_or_default();
        SyncPlugin {
            host,
            folders,
            indexes,
            hash_cache,
            pending_downloads: BTreeMap::new(),
            block_wait: BTreeMap::new(),
            block_downloads: BTreeMap::new(),
            blk_owners: BTreeMap::new(),
            watchers: BTreeMap::new(),
            dirty: std::sync::Arc::new(std::sync::Mutex::new(BTreeSet::new())),
            retry_downloads: Vec::new(),
            pending_uploads: BTreeMap::new(),
            upload_done: BTreeSet::new(),
            chunks: BTreeMap::new(),
            tick: 0,
            last_sent_sig: BTreeMap::new(),
            versions,
            stats,
            stats_dirty: false,
            dirty_indexes: BTreeSet::new(),
            hash_cache_dirty: false,
            discovered,
            man_cache: BTreeMap::new(),
            serve_rate: BTreeMap::new(),
            discover_joined: false,
        }
    }

    fn command(&mut self, cmd: &str, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        match cmd {
            "meta" => Ok(serde_json::json!({
                "name": "sync",
                "title": {"zh": "工作成果同步", "en": "Work Sync"},
                "description": {
                    "zh": "多设备工作目录同步：公司/家里自动双向同步，口令派生加密频道，块级增量传输与 LZ4 自动压缩，选择性同步子目录，保留权限位与修改/创建时间，版本历史（按数量/时间/空间保留、校验链、差异预览、一键回滚），带宽限速，全局发现与会合中继，设备信任名单，单向/双向模式，冲突保留副本。",
                    "en": "Multi-device work-folder sync: automatic two-way sync between office and home, password-derived encrypted topic, block-level delta transfer with automatic LZ4 compression, selective sub-folder sync, POSIX mode + mtime/btime preservation, version history (count/age/size retention, hash chain, diff preview, one-click rollback), bandwidth limit, global discovery and rendezvous relay, trusted-device allowlist, one-way/two-way modes, conflict copies."
                },
                "icon": "⟳", "category": "sync",
                "version": env!("CARGO_PKG_VERSION"),
                "upstream": "https://github.com/hktalent/stardust-net",
                "tags": ["sync", "files", "folders", "backup"], "default_loaded": false,
            })),
            "ui" => Ok(ui_bundle()),
            "add" => self.cmd_add(args, cx),
            "remove" | "rm" => self.cmd_remove(args, cx),
            "list" | "ls" => Ok(self.cmd_list()),
            "status" => Ok(self.cmd_status(args)),
            "conflicts" => Ok(self.cmd_conflicts(args)),
            "pause" => self.cmd_pause(args, cx, true),
            "resume" => self.cmd_pause(args, cx, false),
            "versions" | "history" => self.cmd_versions(args),
            "restore" | "rollback" => self.cmd_restore(args, cx),
            "trust" => self.cmd_trust(args, true),
            "untrust" => self.cmd_trust(args, false),
            "trusted" => {
                let id = args.first().ok_or("用法: sync trusted <目录ID>")?;
                let f = self.folder(id).ok_or_else(|| format!("未找到同步目录 {id}"))?;
                Ok(json!({"folder": id, "trusted": f.trusted, "open": f.trusted.is_empty()}))
            }
            "mode" => self.cmd_mode(args),
            "stats" => Ok(self.cmd_stats(args)),
            "select" | "selective" => self.cmd_select(args, cx),
            "retention" => self.cmd_retention(args),
            "discover" => self.cmd_flag(args, FlagKind::Discover, cx),
            "relay" => self.cmd_flag(args, FlagKind::Relay, cx),
            "discovered" => Ok(self.cmd_discovered()),
            "limit" => self.cmd_limit(args),
            "verify" => self.cmd_verify(args),
            "diff" => self.cmd_diff(args),
            "now" | "sync" => {
                let only: Option<String> = args.first().filter(|a| !a.starts_with("--")).cloned();
                let ids: Vec<String> = self.folders.iter().filter(|f| only.as_ref().map(|o| *o == f.id).unwrap_or(true)).filter(|f| f.enabled).map(|f| f.id.clone()).collect();
                if ids.is_empty() {
                    return Err("没有启用的同步目录".into());
                }
                let mut results = Vec::new();
                for id in ids {
                    match self.scan_and_broadcast(&id, cx, true) {
                        Ok(n) => results.push(json!({"id": id, "uploaded": n})),
                        Err(e) => results.push(json!({"id": id, "error": e})),
                    }
                }
                Ok(json!({"results": results}))
            }
            other => Err(format!("未知命令: {other}（可用: add, remove, list, status, conflicts, pause, resume, now, versions, restore, trust, untrust, trusted, mode, stats, select, retention, discover, relay, discovered, limit, verify, diff）")),
        }
    }

    fn on_start(&mut self, cx: &mut Ctx) {
        self.tick = 0;
        if self.folders.iter().any(|f| f.discover || f.relay) {
            cx.effect(eff_gossip_join(DISCOVER_TOPIC));
            self.discover_joined = true;
            let now = self.host.now_ms();
            for f in self.folders.clone() {
                if f.discover || f.relay {
                    cx.effect(eff_gossip_send(DISCOVER_TOPIC, json!({"t": "dir", "id": f.id, "name": f.id, "device": self.node_id(), "relay": f.relay, "ts": now})));
                }
                if f.relay {
                    cx.effect(eff_gossip_send(DISCOVER_TOPIC, json!({"t": "relay", "device": self.node_id(), "ts": now})));
                }
            }
            cx.effect(eff_gossip_send(DISCOVER_TOPIC, json!({"t": "who", "device": self.node_id(), "ts": now})));
        }
        for f in self.folders.clone() {
            if !f.enabled {
                continue;
            }
            cx.effect(eff_gossip_join(&f.topic));
            self.ensure_watcher(&f);
            // 启动即扫描比对一次，有变更则上传并广播
            let _ = self.scan_and_broadcast(&f.id, cx, true);
        }
    }

    fn on_event(&mut self, ev: &Value, cx: &mut Ctx) {
        match ev.get("type").and_then(Value::as_str) {
            Some("gossip") => {
                let topic = ev.get("topic").and_then(Value::as_str).unwrap_or("").to_string();
                let from = ev.get("from").and_then(Value::as_str).unwrap_or("").to_string();
                if let Some(data) = ev.get("data") {
                    if topic == DISCOVER_TOPIC {
                        self.handle_discover(&from, data, cx);
                    } else {
                        self.handle_gossip(&topic, &from, data, cx);
                    }
                }
            }
            Some("blob_added") => self.on_blob_added(ev, cx),
            Some("blob_downloaded") => self.on_blob_downloaded(ev, cx),
            Some("tick") => self.tick(cx),
            _ => {}
        }
    }

    fn on_stop(&mut self, _cx: &mut Ctx) {
        self.watchers.clear();
        for f in &self.folders {
            self.save_index(&f.id);
        }
        self.save_folders();
        self.save_hash_cache();
        self.save_all_stats();
    }
}

stardust_sdk::export_plugin!(SyncPlugin);

#[cfg(test)]
mod tests {
    #[test]
    fn plan_block_requests_spreads_across_providers_and_rotates() {
        let missing: Vec<usize> = (0..20).collect();
        let providers = vec!["p1".to_string(), "p2".to_string(), "p3".to_string()];
        let plan = plan_block_requests(&missing, &providers, 0, 8);
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0], (Some("p1".into()), (0..8).collect::<Vec<_>>()));
        assert_eq!(plan[1], (Some("p2".into()), (8..16).collect::<Vec<_>>()));
        assert_eq!(plan[2], (Some("p3".into()), (16..20).collect::<Vec<_>>()));
        // 重试时轮换起点，避免一直撞同一提供方
        let plan2 = plan_block_requests(&missing, &providers, 1, 8);
        assert_eq!(plan2[0].0.as_deref(), Some("p2"));
        // 无提供方：回退广播单个请求且最多 cap 块
        let b = plan_block_requests(&missing, &[], 0, 8);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].0, None);
        assert_eq!(b[0].1.len(), 8);
        // 单提供方：按 cap 切分，最多 4 组
        let one = vec!["solo".to_string()];
        let p1 = plan_block_requests(&missing, &one, 0, 4);
        assert_eq!(p1.len(), 5); // 20 块 / 每组 4 块 = 5 组（上限 8 组）
        assert!(p1.iter().all(|(p, c)| p.as_deref() == Some("solo") && c.len() == 4));
        // 上限：最多 8 组，每组最多 cap 块
        let many: Vec<usize> = (0..200).collect();
        let p2 = plan_block_requests(&many, &providers, 0, 16);
        assert_eq!(p2.len(), 8);
        assert!(p2.iter().all(|(_, c)| c.len() == 16));
    }

    use super::*;

    fn e(size: u64, mtime_ms: u64, hash: &str) -> Entry {
        Entry { size, mtime_ms, hash: hash.to_string(), deleted: false, mode: 0, btime_ms: 0, ..Default::default() }
    }
    fn tomb(mtime_ms: u64) -> Entry {
        Entry { size: 0, mtime_ms, hash: String::new(), deleted: true, mode: 0, btime_ms: 0, ..Default::default() }
    }

    #[test]
    fn lz4_block_roundtrip() {
        // 可压缩：重复文本
        let mut data = Vec::new();
        for i in 0..4000u32 {
            data.extend_from_slice(format!("stardust-sync-line-{} repeated payload;", i % 17).as_bytes());
        }
        let c = lz4_compress(&data);
        assert!(!c.is_empty(), "compressible data must shrink");
        assert!(c.len() < data.len() / 2, "expected LZ4 to at least halve repetitive data ({} -> {})", data.len(), c.len());
        assert_eq!(lz4_decompress(&c, data.len()).unwrap(), data);
        // 小块 / 空块
        let cs0 = lz4_compress(b"abc");
        assert!(cs0.is_empty() || lz4_decompress(&cs0, 3).unwrap() == b"abc");
        let small = b"hello stardust".to_vec();
        let cs = lz4_compress(&small);
        if cs.is_empty() { assert_eq!(encode_block_payload(&small).1, "raw"); } else { assert_eq!(lz4_decompress(&cs, small.len()).unwrap(), small); }
        // 不可压缩（伪随机）：encode_block_payload 必须回退 raw
        let mut rnd = Vec::with_capacity(2048);
        let mut x: u32 = 0x1234_5678;
        for _ in 0..2048 {
            x ^= x << 13; x ^= x >> 17; x ^= x << 5;
            rnd.push((x & 0xff) as u8);
        }
        let (b64, enc) = encode_block_payload(&rnd);
        if enc == "lz4" {
            let raw = b64_decode(&b64).unwrap();
            assert_eq!(lz4_decompress(&raw, rnd.len()).unwrap(), rnd);
        } else {
            assert_eq!(b64_decode(&b64).unwrap(), rnd);
        }
        // 畸形输入不得 panic
        assert!(lz4_decompress(&[0xff, 0xff], 100).is_none());
        assert!(lz4_decompress(&[0x00, 0x01, 0x00], 4).is_none());
        // 截断校验失败
        let mut bad = c.clone();
        bad.truncate(bad.len() / 2);
        let _ = lz4_decompress(&bad, data.len());
    }

    #[test]
    fn ignore_rules_negation_and_globstar() {
        let rules = vec![
            "*.log".to_string(),
            "!keep.log".to_string(),
            "build/".to_string(),
            "**/tmp/**".to_string(),
            "docs/**/*.bak".to_string(),
            "!docs/important.bak".to_string(),
            "cache".to_string(),
        ];
        assert!(is_ignored("a.log", "a.log", &rules));
        assert!(!is_ignored("keep.log", "keep.log", &rules), "!keep.log re-includes");
        assert!(!is_ignored("sub/keep.log", "keep.log", &rules), "basename negation applies at any depth");
        assert!(is_ignored("build/x/y.o", "y.o", &rules));
        assert!(is_ignored("x/tmp/a/b.txt", "b.txt", &rules));
        assert!(is_ignored("tmp/a.txt", "a.txt", &rules));
        assert!(is_ignored("docs/sub/deep/old.bak", "old.bak", &rules));
        assert!(!is_ignored("docs/important.bak", "important.bak", &rules));
        assert!(is_ignored("cache", "cache", &rules));
        assert!(is_ignored("a/cache/file.bin", "file.bin", &rules));
        assert!(!is_ignored("src/main.rs", "main.rs", &rules));
        // 空规则、注释不生效
        assert!(!is_ignored("main.rs", "main.rs", &["  ".to_string(), "# comment".to_string()]));
        // glob_match 基本行为
        assert!(glob_match("**/*.tmp", "a/b/c.tmp"));
        assert!(glob_match("**/*.tmp", "c.tmp"));
        assert!(glob_match("a/**/b", "a/b"));
        assert!(glob_match("a/**/b", "a/x/y/b"));
        assert!(!glob_match("a/**/b", "a/x/y/c"));
        assert!(glob_match("*.log", "x.log"));
        assert!(!glob_match("*.log", "x.log.txt"));
    }

    #[test]
    fn line_diff_basic() {
        let (d, add, del) = line_diff("a\nb\nc\n", "a\nB\nc\n");
        assert_eq!((add, del), (1, 1));
        assert!(d.iter().any(|x| x == "+ B"));
        assert!(d.iter().any(|x| x == "- b"));
        let (d2, a2, r2) = line_diff("x\n", "x\n");
        assert_eq!((a2, r2), (0, 0));
        assert_eq!(d2.len(), 1);
    }

    #[test]
    fn selective_sync_paths() {
        let none: Vec<String> = vec![];
        assert!(path_selected(&none, "a/b.txt"));
        let sel = vec!["docs".to_string(), "src/app".to_string()];
        assert!(path_selected(&sel, "docs/a.md"));
        assert!(path_selected(&sel, "docs/deep/b.md"));
        assert!(path_selected(&sel, "src/app/main.rs"));
        assert!(!path_selected(&sel, "src/app2/main.rs"));
        assert!(!path_selected(&sel, "docs2/a.md"));
        assert!(!path_selected(&sel, "other.txt"));
    }

    #[test]
    fn entry_meta_backward_compatible() {
        // 旧端 JSON（无 mode/btime_ms）仍可反序列化；新端字段可往返
        let old: Entry = serde_json::from_value(json!({"size": 3, "mtime_ms": 100, "hash": "aa", "deleted": false})).unwrap();
        assert_eq!((old.mode, old.btime_ms), (0, 0));
        let new: Entry = serde_json::from_value(json!({"size": 3, "mtime_ms": 100, "hash": "aa", "deleted": false, "mode": 0o755, "btime_ms": 99})).unwrap();
        assert_eq!(new.mode, 0o755);
        assert_eq!(new.btime_ms, 99);
        let v = serde_json::to_value(&new).unwrap();
        assert_eq!(v["mode"], 0o755);
        // 旧端 Folder JSON 无新字段也能加载
        let f: Folder = serde_json::from_value(json!({"id": "d", "path": "/tmp/x", "topic": "t", "enabled": true, "added_ms": 1})).unwrap();
        assert!(f.selected.is_empty() && !f.discover && !f.relay && f.max_age_days == 0 && f.max_bytes == 0);
    }

    #[test]
    fn folder_ids() {
        assert!(valid_folder_id("work").is_ok());
        assert!(valid_folder_id("Work_2026-01").is_ok());
        assert!(valid_folder_id("").is_err());
        assert!(valid_folder_id("-bad").is_err());
        assert!(valid_folder_id("a/b").is_err());
        assert!(valid_folder_id(&"x".repeat(41)).is_err());
    }

    #[test]
    fn rel_paths() {
        assert_eq!(safe_rel("a/b/c.txt").unwrap(), "a/b/c.txt");
        assert_eq!(safe_rel("./a//b.txt").unwrap(), "a/b.txt");
        assert_eq!(safe_rel("a/./b.txt").unwrap(), "a/b.txt");
        assert!(safe_rel("../etc/passwd").is_err());
        assert!(safe_rel("a/../../b").is_err());
        assert!(safe_rel("/etc/passwd").is_err());
        assert!(safe_rel("C:/Windows/x").is_err());
        assert!(safe_rel("a\\b").is_err());
        assert!(safe_rel("").is_err());
        assert!(safe_rel("a\0b").is_err());
    }

    #[test]
    fn ignores() {
        let none: Vec<String> = vec![];
        assert!(is_ignored(".DS_Store", ".DS_Store", &none));
        assert!(is_ignored("a/b.tmp", "b.tmp", &none));
        assert!(is_ignored("a/~$doc.docx", "~$doc.docx", &none));
        assert!(!is_ignored("a/report.docx", "report.docx", &none));
        let rules = vec!["*.log".to_string(), "cache/".to_string(), "secret".to_string()];
        assert!(is_ignored("a/x.log", "x.log", &rules));
        assert!(is_ignored("cache/x.bin", "x.bin", &rules));
        assert!(is_ignored("a/my-secret.txt", "my-secret.txt", &rules));
        assert!(!is_ignored("a/main.rs", "main.rs", &rules));
    }

    #[test]
    fn conflict_and_parent() {
        assert_eq!(conflict_name("a.txt", 1700000000), "a.conflict-1700000000.txt");
        assert_eq!(conflict_name("dir/a.txt", 5), "dir/a.conflict-5.txt");
        assert_eq!(conflict_name("Makefile", 5), "Makefile.conflict-5");
        assert_eq!(rel_parent("a/b/c.txt"), "a/b");
        assert_eq!(rel_parent("c.txt"), "");
    }

    #[test]
    fn chunking() {
        let entries: Vec<(String, Entry)> = (0..200)
            .map(|i| (format!("dir/file-{i}.txt"), e(10, 1000 + i, &"a".repeat(64))))
            .collect();
        let chunks = chunk_entries(&entries, 2000);
        assert!(chunks.len() > 1);
        let total: usize = chunks.iter().map(|c| c.len()).sum();
        assert_eq!(total, 200);
        for c in chunks {
            let s = serde_json::to_string(&c).unwrap();
            assert!(s.len() <= 2000 + 200, "chunk too big: {}", s.len());
        }
    }


    #[test]
    fn block_delta_only_transfers_changed_blocks() {
        let root = std::env::temp_dir().join(format!("sd-sync-blk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // 源文件：约 1.5MB 伪随机内容（CDC 平均 256KB 一块，稳定切出多块）
        let src: Vec<u8> = (0..1536 * 1024).fold((Vec::with_capacity(1536 * 1024), 0x1234_5678_9ABC_DEF0u64), |(mut v, mut x), _| {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            v.push((x >> 33) as u8);
            (v, x)
        }).0;
        let src_path = root.join("source.bin");
        std::fs::write(&src_path, &src).unwrap();
        let mf = manifest_of_file(&src_path, BLOCK_SIZE).unwrap();
        assert!(mf.cdc && mf.blocks.len() >= 2);
        assert_eq!(mf.hash, blake3_hex(&src));
        // 本地已有第 0 块一致、其余块不同（内容定义分块：保留首块边界，后续全部损坏）
        let mut local = src.clone();
        let first_len = mf.sizes[0] as usize;
        for b in &mut local[first_len..] { *b ^= 0xFF; }
        std::fs::create_dir_all(block_cache_dir(&root)).unwrap();
        std::fs::write(root.join("dest.bin"), &local).unwrap();
        let missing = missing_blocks(&root, "dest.bin", &mf);
        let expect: Vec<usize> = (1..mf.blocks.len()).collect();
        assert_eq!(missing, expect);
        // 只缓存缺失块，然后组装（首块由 seed_cache_from_local 从现有文件复用，不传输）
        for i in missing {
            let (bytes, h) = read_manifest_block(&src_path, &mf, i).unwrap();
            assert_eq!(h, mf.blocks[i]);
            std::fs::write(block_cache_path(&root, &h), &bytes).unwrap();
        }
        seed_cache_from_local(&root, "dest.bin", &mf);
        let dest = root.join("out").join("dest.bin");
        assemble_from_cache(&root, &dest, &mf).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), src);
        // 篡改块缓存会被组装拒绝
        let (bad,) = {
            let (_, h) = read_manifest_block(&src_path, &mf, 1).unwrap();
            (block_cache_path(&root, &h),)
        };
        std::fs::write(&bad, b"corrupted").unwrap();
        assert!(assemble_from_cache(&root, &dest, &mf).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ignore_file_trust_mode_and_prune() {
        let root = std::env::temp_dir().join(format!("sd-sync-ign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".stardustignore"), "# 注释\n*.log\n\n  build/  \nsecret.tmp\n").unwrap();
        let rules = load_ignore_file(&root);
        assert_eq!(rules, vec!["*.log".to_string(), "build/".to_string(), "secret.tmp".to_string()]);
        assert!(is_ignored("a/x.log", "x.log", &rules));
        assert!(is_ignored("build/out.bin", "out.bin", &rules));
        assert!(!is_ignored("src/main.rs", "main.rs", &rules));
        assert!(load_ignore_file(&root.join("nope")).is_empty());
        let _ = std::fs::remove_dir_all(&root);

        assert!(trusted_ok(&[], "anyone"));
        assert!(trusted_ok(&["dev-a".into(), "dev-b".into()], "dev-b"));
        assert!(!trusted_ok(&["dev-a".into()], "dev-x"));
        assert_eq!(norm_mode("send-only"), "send-only");
        assert_eq!(norm_mode("RECEIVE_ONLY"), "receive-only");
        assert_eq!(norm_mode("weird"), "both");

        let mk = |i: u64, rel: &str| VersionEntry { id: format!("{i}-h"), rel: rel.to_string(), ts_ms: i, size: 1, hash: "a".repeat(64), by: "local".into(), prev: String::new(), chain: String::new() };
        let list = vec![mk(1, "a.txt"), mk(2, "a.txt"), mk(3, "a.txt"), mk(4, "b.txt")];
        let plan = prune_plan(&list, "a.txt", 2);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].ts_ms, 1);
        assert!(prune_plan(&list, "b.txt", 2).is_empty());
        // keep 至少保留 1 版
        assert_eq!(prune_plan(&list, "a.txt", 0).len(), 2);
    }

    #[test]
    fn merge_rules() {
        let a = e(10, 100, "aa");
        let b = e(10, 200, "bb");
        assert_eq!(decide(None, &a), MergeDecision::Download);
        assert_eq!(decide(Some(&a), &a), MergeDecision::Keep);
        assert_eq!(decide(Some(&a), &b), MergeDecision::ConflictThenDownload);
        assert_eq!(decide(Some(&b), &a), MergeDecision::Keep);
        assert_eq!(decide(Some(&a), &tomb(150)), MergeDecision::Delete);
        assert_eq!(decide(Some(&e(10, 300, "cc")), &tomb(150)), MergeDecision::Keep);
        assert_eq!(decide(Some(&tomb(50)), &a), MergeDecision::Download);
        assert_eq!(decide(Some(&tomb(500)), &a), MergeDecision::Keep);
        assert_eq!(decide(None, &tomb(1)), MergeDecision::Keep);
    }

    #[test]
    fn cdc_manifest_reuses_blocks_after_insert() {
        let dir = std::env::temp_dir().join(format!("sd-cdc-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("big.bin");
        // 1.2MB 伪随机内容（由简单 LCG 生成，避免重复）
        let mut data = Vec::with_capacity(1_200_000);
        let mut x: u64 = 12345;
        for _ in 0..1_200_000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            data.push((x >> 33) as u8);
        }
        std::fs::write(&p, &data).unwrap();
        let m1 = manifest_of_file(&p, 256 * 1024).unwrap();
        assert!(m1.cdc && m1.sizes.len() == m1.blocks.len() && m1.sizes.iter().sum::<u64>() == m1.size);
        assert!(m1.blocks.len() >= 2, "1.2MB should split into multiple CDC chunks");
        // 在文件头部插入 100 字节：插入点之前的块应完全相同（内容定义分块抗移位）
        let mut data2 = vec![7u8; 100];
        data2.extend_from_slice(&data);
        std::fs::write(&p, &data2).unwrap();
        let m2 = manifest_of_file(&p, 256 * 1024).unwrap();
        let common = m1.blocks.iter().filter(|h| m2.blocks.contains(h)).count();
        assert!(common >= 1, "CDC should keep shared chunks after insertion, common={common} of {}", m1.blocks.len());
        // 相同内容两次切块必须一致
        let m3 = manifest_of_file(&p, 256 * 1024).unwrap();
        assert_eq!(m2.blocks, m3.blocks);
        assert_eq!(m2.sizes, m3.sizes);
        // read_manifest_block 按 sizes 偏移读取并校验
        let (blk, h) = read_manifest_block(&p, &m2, 0).unwrap();
        assert_eq!(h, m2.blocks[0]);
        assert_eq!(blk.len() as u64, m2.sizes[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
/// 本子模块自带的界面包（HTML 片段 / CSS / JS / 文案）。主程序壳通过 `ui` 命令获取后渲染，
/// 子模块被卸载时整块移除，因此界面天然随子模块存在与消失。
pub fn ui_bundle() -> Value {
    let i18n: Value = serde_json::from_str(include_str!("../ui/ui.i18n.json"))
        .unwrap_or_else(|_| json!({"zh": {}, "en": {}}));
    json!({
        "id": "sync",
        "order": 30,
        "icon": "⟳",
        "title": {"zh": "工作成果同步", "en": "Work Sync"},
        "html": include_str!("../ui/ui.html"),
        "css": include_str!("../ui/ui.css"),
        "js": include_str!("../ui/ui.js"),
        "i18n": i18n,
    })
}
