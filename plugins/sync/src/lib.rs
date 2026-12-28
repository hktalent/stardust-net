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
pub const MANIFEST_WAIT_MS: u64 = 4000;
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub size: u64,
    pub mtime_ms: u64,
    pub hash: String,
    #[serde(default)]
    pub deleted: bool,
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
    dest: String,
    /// 已重试次数
    attempts: u32,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct FileManifest {
    hash: String,
    size: u64,
    block_size: u64,
    blocks: Vec<String>,
}

#[derive(Debug, Clone)]
struct BlockWait {
    folder_id: String,
    rel: String,
    hash: String,
    size: u64,
    mtime_ms: u64,
    dest: String,
    first_req_ms: u64,
}

#[derive(Debug, Clone)]
struct BlockDownload {
    folder_id: String,
    rel: String,
    hash: String,
    size: u64,
    mtime_ms: u64,
    dest: String,
    manifest: FileManifest,
    have: Vec<bool>,
    last_req_ms: u64,
    attempts: u32,
}

#[derive(Debug, Clone, Default)]
struct ChunkBuffer {
    total: usize,
    parts: Vec<Option<Vec<(String, Entry)>>>,
}

// ---------------------------------------------------------------------------
// 纯函数助手（可单测）
// ---------------------------------------------------------------------------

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
pub fn is_ignored(rel: &str, name: &str, ignore: &[String]) -> bool {
    let lower_name = name.to_ascii_lowercase();
    if IGNORE_NAMES.contains(&lower_name.as_str()) {
        return true;
    }
    if lower_name.ends_with(".tmp") || lower_name.ends_with(".swp") || lower_name.ends_with(".part") || lower_name.ends_with(".crdownload") || lower_name.starts_with("~$") || lower_name.starts_with(".~") {
        return true;
    }
    let lower_rel = rel.to_ascii_lowercase();
    for rule in ignore {
        let r = rule.trim().to_ascii_lowercase();
        if r.is_empty() {
            continue;
        }
        if let Some(ext) = r.strip_prefix("*.") {
            if lower_name.ends_with(&format!(".{ext}")) {
                return true;
            }
        } else if r.ends_with('/') {
            let d = r.trim_end_matches('/');
            if lower_rel.split('/').any(|seg| seg == d) {
                return true;
            }
        } else if lower_rel.contains(&r) {
            return true;
        }
    }
    false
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

/// 读取已有文件的块哈希清单；文件不存在返回 None。
pub fn manifest_of_file(path: &std::path::Path, block_size: usize) -> std::io::Result<FileManifest> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut blocks = Vec::new();
    let mut whole = blake3::Hasher::new();
    let mut size = 0u64;
    let mut buf = vec![0u8; block_size.max(1)];
    loop {
        let mut filled = 0usize;
        while filled < buf.len() {
            let n = f.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        size += filled as u64;
        whole.update(&buf[..filled]);
        blocks.push(blake3_hex(&buf[..filled]));
        if filled < buf.len() {
            break;
        }
    }
    Ok(FileManifest { hash: whole.finalize().to_hex().to_string(), size, block_size: block_size as u64, blocks })
}

/// 读取指定块；索引越界返回 None。返回 (原始字节, blake3 hex)。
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
pub fn missing_blocks(root: &std::path::Path, rel: &str, manifest: &FileManifest) -> Vec<usize> {
    let bs = manifest.block_size.max(1) as usize;
    let abs = root.join(rel);
    let mut missing = Vec::new();
    let local_manifest = if abs.is_file() { manifest_of_file(&abs, bs).ok() } else { None };
    for (i, h) in manifest.blocks.iter().enumerate() {
        if block_cache_path(root, h).is_file() {
            continue;
        }
        if let Some(lm) = local_manifest.as_ref() {
            if lm.blocks.get(i).map(|x| x == h).unwrap_or(false) {
                continue;
            }
        }
        missing.push(i);
    }
    missing
}

/// 将本地现有文件中哈希匹配的块复制进块缓存（rsync 增量：未变化的块不传输）。
pub fn seed_cache_from_local(root: &std::path::Path, rel: &str, manifest: &FileManifest) {
    let bs = manifest.block_size.max(1) as usize;
    let abs = root.join(rel);
    if !abs.is_file() {
        return;
    }
    let _ = std::fs::create_dir_all(block_cache_dir(root));
    for (i, h) in manifest.blocks.iter().enumerate() {
        let cache = block_cache_path(root, h);
        if cache.is_file() {
            continue;
        }
        let Some((bytes, bh)) = read_block(&abs, bs, i) else { continue };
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
    let tmp = tmp_dir.join(format!("assemble-{}.part", blake3_hex(format!("{:?}", std::time::SystemTime::now()).as_bytes())));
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
    /// 原生文件系统事件监听（macOS FSEvents / Linux inotify / Windows ReadDirectoryChangesW），key = folder id
    watchers: BTreeMap<String, notify::RecommendedWatcher>,
    /// 被原生 watcher 标记为有变化的目录
    dirty: std::sync::Arc<std::sync::Mutex<BTreeSet<String>>>,
    /// 版本历史索引（folder_id -> 版本条目列表）
    versions: BTreeMap<String, Vec<VersionEntry>>,
    /// 每个目录的运行统计
    stats: BTreeMap<String, SyncStats>,
    stats_dirty: bool,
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
        list.push(VersionEntry { id: vid, rel: rel.to_string(), ts_ms: now, size, hash: hash.to_string(), by: by.to_string() });
        let keep = folder.max_versions.max(1);
        let plan = prune_plan(&list, rel, keep);
        for v in &plan {
            let _ = std::fs::remove_file(self.version_path(&folder.id, rel, &v.id));
        }
        if !plan.is_empty() {
            list.retain(|v| !(v.rel == rel && plan.iter().any(|p| p.id == v.id)));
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

    fn walk(&self, root: &std::path::Path, dir: &std::path::Path, ignore: &[String], out: &mut Vec<(String, std::path::PathBuf, u64, u64)>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for ent in rd.flatten() {
            let p = ent.path();
            let name = ent.file_name().to_string_lossy().to_string();
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_dir() {
                if IGNORE_DIRS.contains(&name.as_str()) || name.starts_with('.') && name == ".stardust-tmp" {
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
                let Ok(md) = std::fs::metadata(&p) else { continue };
                if !md.is_file() {
                    continue;
                }
                let mtime_ms = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                out.push((rel, p, md.len(), mtime_ms));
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
        let mut found: Vec<(String, std::path::PathBuf, u64, u64)> = Vec::new();
        let mut ignore = folder.ignore.clone();
        ignore.extend(load_ignore_file(&root));
        self.walk(&root, &root, &ignore, &mut found);
        let mut idx = self.indexes.get(id).cloned().unwrap_or_default();
        let mut changed = false;
        let mut to_upload: Vec<(String, String)> = Vec::new(); // (rel, hash)
        let limits = self.host.call(json!({"op": "limits"}));
        let max_file = limits.pointer("/data/max_sync_file_bytes").and_then(Value::as_u64).unwrap_or(u64::MAX);
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for (rel, abs, size, mtime_ms) in found {
            if size > max_file {
                self.host.log("warn", &format!("[sync] 跳过超过策略上限的文件 {rel}（{size} > {max_file}）"));
                continue;
            }
            seen.insert(rel.clone());
            match idx.files.get(&rel) {
                Some(e) if !e.deleted && e.size == size && e.mtime_ms == mtime_ms => {}
                _ => {
                    let Some(hash) = self.hash_of(&rel, &abs, size, mtime_ms) else { continue };
                    let same_as_old = idx.files.get(&rel).map(|e| !e.deleted && e.hash == hash).unwrap_or(false);
                    if !same_as_old {
                        // 新内容先归档为历史版本（旧内容此前已被索引时归档），再排队上传
                        self.archive_version(&folder, &rel, &abs, &hash, size, "local");
                        to_upload.push((rel.clone(), hash.clone()));
                    }
                    idx.files.insert(rel, Entry { size, mtime_ms, hash, deleted: false });
                    changed = true;
                }
            }
        }
        // 本地删除 → 墓碑
        for (rel, e) in idx.files.iter_mut() {
            if !e.deleted && !seen.contains(rel) {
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
            let files: Vec<Value> = chunk.iter().map(|(rel, e)| json!([rel, {"size": e.size, "mtime_ms": e.mtime_ms, "hash": e.hash, "deleted": e.deleted}])).collect();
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
            let e = Entry {
                size: obj.get("size").and_then(Value::as_u64).unwrap_or(0),
                mtime_ms: obj.get("mtime_ms").and_then(Value::as_u64).unwrap_or(0),
                hash: obj.get("hash").and_then(Value::as_str).unwrap_or("").to_string(),
                deleted: obj.get("deleted").and_then(Value::as_bool).unwrap_or(false),
            };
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

    fn merge_remote(&mut self, folder_id: &str, _from: &str, entries: Vec<(String, Entry)>, cx: &mut Ctx) {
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
                    if remote.size >= BLOCK_MIN_FILE && remote.hash.len() == 64 {
                        // 块级 rsync 增量：先向对端请求清单，只拉缺失块；超时回退整文件 blob 下载。
                        let key = format!("{folder_id}|{rel}|{}", remote.hash);
                        self.block_wait.insert(key, BlockWait {
                            folder_id: folder_id.to_string(), rel: rel.clone(), hash: remote.hash.clone(),
                            size: remote.size, mtime_ms: remote.mtime_ms, dest: abs.to_string_lossy().to_string(), first_req_ms: now,
                        });
                        if folder.enabled {
                            cx.effect(eff_gossip_send(&folder.topic, json!({"t": "man_req", "folder": folder_id, "rel": rel, "hash": remote.hash, "device": self.node_id()})));
                        }
                    } else {
                        let req_id = format!("dl-{}", self.host.random_hex(8));
                        self.pending_downloads.insert(
                            req_id.clone(),
                            PendingDownload { folder_id: folder_id.to_string(), rel: rel.clone(), hash: remote.hash.clone(), size: remote.size, mtime_ms: remote.mtime_ms, dest: abs.to_string_lossy().to_string(), attempts: 0 },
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
        // 还原 mtime，保证新者胜的判定一致
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(t) = std::time::SystemTime::UNIX_EPOCH
                .checked_add(std::time::Duration::from_millis(p.mtime_ms))
            {
                let _ = set_mtime(std::path::Path::new(&p.dest), t);
            }
        }
        if let Some(f) = self.folder(&p.folder_id).cloned() {
            self.archive_version(&f, &p.rel, std::path::Path::new(&p.dest), &p.hash, p.size, "remote");
        }
        self.bump(&p.folder_id, |s| {
            s.files_downloaded += 1;
            s.bytes_downloaded += p.size;
        });
        let mut idx = self.indexes.get(&p.folder_id).cloned().unwrap_or_default();
        idx.files.insert(p.rel.clone(), Entry { size: p.size, mtime_ms: p.mtime_ms, hash: p.hash.clone(), deleted: false });
        idx.clock += 1;
        self.indexes.insert(p.folder_id.clone(), idx.clone());
        self.save_index(&p.folder_id);
        self.hash_cache.insert(format!("{}|{}|{}", p.rel, p.size, p.mtime_ms), p.hash.clone());
        self.save_hash_cache();
        cx.effect(eff_notify("sync/event", json!({"action": "downloaded", "folder": p.folder_id, "path": p.rel, "size": p.size})));
    }


    // -----------------------------------------------------------------------
    // 块级 rsync 增量：清单请求/响应、块请求/响应、组装完成
    // -----------------------------------------------------------------------

    fn send_blk_req(&mut self, folder: &Folder, key: &str, now: u64, cx: &mut Ctx) {
        let Some(d) = self.block_downloads.get(key).cloned() else { return };
        let miss: Vec<usize> = d.have.iter().enumerate().filter(|(_, h)| !**h).map(|(i, _)| i).take(8).collect();
        if miss.is_empty() { return; }
        if let Some(dd) = self.block_downloads.get_mut(key) { dd.last_req_ms = now; dd.attempts = dd.attempts.saturating_add(1); }
        cx.effect(eff_gossip_send(&folder.topic, json!({"t": "blk_req", "folder": d.folder_id, "rel": d.rel, "hash": d.hash, "blocks": miss, "to": self.node_id(), "device": self.node_id()})));
    }

    fn on_man_req(&mut self, from: &str, folder: &Folder, data: &Value, cx: &mut Ctx) {
        let Some(rel) = data.get("rel").and_then(Value::as_str).and_then(|r| safe_rel(r).ok()) else { return };
        let Some(hash) = data.get("hash").and_then(Value::as_str).filter(|h| h.len() == 64) else { return };
        let abs = std::path::Path::new(&folder.path).join(&rel);
        let Ok(mf) = manifest_of_file(&abs, BLOCK_SIZE) else { return };
        if mf.hash != hash { return; }
        self.host.log("info", &format!("[sync] 发送 {} 清单（{} 块）给 {}", rel, mf.blocks.len(), from));
        cx.effect(eff_gossip_send(&folder.topic, json!({"t": "man", "folder": folder.id, "rel": rel, "hash": hash, "manifest": mf, "to": from, "device": self.node_id()})));
    }

    fn on_man(&mut self, _from: &str, folder: &Folder, data: &Value, cx: &mut Ctx) {
        if let Some(to) = data.get("to").and_then(Value::as_str) {
            if to != self.node_id() { return; }
        }
        let Some(rel) = data.get("rel").and_then(Value::as_str).and_then(|r| safe_rel(r).ok()) else { return };
        let Some(hash) = data.get("hash").and_then(Value::as_str).filter(|h| h.len() == 64) else { return };
        let Ok(mf) = serde_json::from_value::<FileManifest>(data.get("manifest").cloned().unwrap_or(Value::Null)) else { return };
        if mf.hash != hash || mf.block_size == 0 || mf.block_size > (16 * 1024 * 1024) || mf.blocks.is_empty() || mf.blocks.len() > 100_000 {
            return;
        }
        let expect = ((mf.size + mf.block_size - 1) / mf.block_size) as usize;
        if expect != mf.blocks.len() || mf.blocks.iter().any(|h| h.len() != 64 || !h.chars().all(|c| c.is_ascii_hexdigit())) {
            return;
        }
        let key = format!("{}|{}|{}", folder.id, rel, hash);
        let Some(w) = self.block_wait.remove(&key) else { return };
        let root = std::path::PathBuf::from(&folder.path);
        let missing = missing_blocks(&root, &rel, &mf);
        if missing.is_empty() {
            // 本地文件已具备全部块：直接按清单组装/确认，无需传输
            let abs = root.join(&rel);
            if manifest_of_file(&abs, mf.block_size as usize).map(|m| m.hash == hash).unwrap_or(false) {
                self.finish_block_download(&w.folder_id, &w.rel, &hash, w.size, w.mtime_ms, &w.dest, cx);
            } else {
                let req_id = format!("dl-{}", self.host.random_hex(8));
                self.pending_downloads.insert(req_id.clone(), PendingDownload { folder_id: w.folder_id, rel: w.rel, hash: w.hash, size: w.size, mtime_ms: w.mtime_ms, dest: w.dest.clone(), attempts: 0 });
                cx.effect(eff_blob_download(&req_id, &hash, &w.dest));
            }
            return;
        }
        let mut have = vec![true; mf.blocks.len()];
        for i in &missing { have[*i] = false; }
        self.host.log("info", &format!("[sync] {} 清单 {} 块，本地缺 {} 块，开始块增量下载", rel, mf.blocks.len(), missing.len()));
        self.block_downloads.insert(key.clone(), BlockDownload {
            folder_id: w.folder_id, rel: w.rel, hash: w.hash, size: w.size, mtime_ms: w.mtime_ms,
            dest: w.dest, manifest: mf, have, last_req_ms: 0, attempts: 0,
        });
        self.send_blk_req(folder, &key, self.host.now_ms(), cx);
    }

    fn on_blk_req(&mut self, from: &str, folder: &Folder, data: &Value, cx: &mut Ctx) {
        let Some(rel) = data.get("rel").and_then(Value::as_str).and_then(|r| safe_rel(r).ok()) else { return };
        let Some(hash) = data.get("hash").and_then(Value::as_str).filter(|h| h.len() == 64) else { return };
        let to = data.get("to").and_then(Value::as_str).unwrap_or(from);
        let abs = std::path::Path::new(&folder.path).join(&rel);
        let Ok(mf) = manifest_of_file(&abs, BLOCK_SIZE) else { return };
        if mf.hash != hash { return; }
        let Some(req) = data.get("blocks").and_then(Value::as_array) else { return };
        let mut sent = 0u64;
        for (n, idx) in req.iter().filter_map(Value::as_u64).enumerate() {
            if n >= 16 { break; }
            let i = idx as usize;
            if i >= mf.blocks.len() { continue; }
            let Some((bytes, bh)) = read_block(&abs, BLOCK_SIZE, i) else { continue };
            if bh != mf.blocks[i] { continue; }
            sent += 1;
            cx.effect(eff_gossip_send(&folder.topic, json!({
                "t": "blk", "folder": folder.id, "rel": rel, "hash": hash, "index": i,
                "data": b64_encode(&bytes), "to": to, "device": self.node_id(),
            })));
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
        let Some(bytes) = b64_decode(b64) else { return };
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
            dd.have.iter().all(|x| *x)
        } else { false };
        if done {
            let dd = self.block_downloads.remove(&key).unwrap();
            seed_cache_from_local(&root, &dd.rel, &dd.manifest);
            match assemble_from_cache(&root, std::path::Path::new(&dd.dest), &dd.manifest) {
                Ok(()) => {
                    self.host.log("info", &format!("[sync] 块增量组装完成 {}（{} 块）", dd.rel, dd.manifest.blocks.len()));
                    self.finish_block_download(&dd.folder_id, &dd.rel, &dd.hash, dd.size, dd.mtime_ms, &dd.dest, cx);
                }
                Err(e) => {
                    self.host.log("warn", &format!("[sync] 块组装失败 {}: {e}，回退整文件下载", dd.rel));
                    let req_id = format!("dl-{}", self.host.random_hex(8));
                    let h = dd.hash.clone();
                    let dest = dd.dest.clone();
                    self.pending_downloads.insert(req_id.clone(), PendingDownload { folder_id: dd.folder_id, rel: dd.rel, hash: dd.hash, size: dd.size, mtime_ms: dd.mtime_ms, dest: dd.dest, attempts: 0 });
                    cx.effect(eff_blob_download(&req_id, &h, &dest));
                }
            }
        } else {
            self.send_blk_req(folder, &key, self.host.now_ms(), cx);
        }
    }

    fn finish_block_download(&mut self, folder_id: &str, rel: &str, hash: &str, size: u64, mtime_ms: u64, dest: &str, cx: &mut Ctx) {
        if let Some(t) = std::time::SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_millis(mtime_ms)) {
            let _ = set_mtime(std::path::Path::new(dest), t);
        }
        if let Some(f) = self.folder(folder_id).cloned() {
            self.archive_version(&f, rel, std::path::Path::new(dest), hash, size, "remote");
        }
        self.bump(folder_id, |s| {
            s.files_downloaded += 1;
            s.bytes_downloaded += size;
        });
        let mut idx = self.indexes.get(folder_id).cloned().unwrap_or_default();
        idx.files.insert(rel.to_string(), Entry { size, mtime_ms, hash: hash.to_string(), deleted: false });
        idx.clock += 1;
        self.indexes.insert(folder_id.to_string(), idx.clone());
        self.save_index(folder_id);
        self.hash_cache.insert(format!("{rel}|{size}|{mtime_ms}"), hash.to_string());
        self.save_hash_cache();
        cx.effect(eff_notify("sync/event", json!({"action": "downloaded", "folder": folder_id, "path": rel, "size": size, "mode": "block_delta"})));
    }

    fn tick(&mut self, cx: &mut Ctx) {
        self.tick += 1;
        let now = self.host.now_ms();
        if self.stats_dirty && self.tick % 5 == 0 {
            self.save_all_stats();
            self.stats_dirty = false;
        }
        // 原生事件驱动：FSEvents/inotify/ReadDirectoryChangesW 标记的目录立即扫描（不再等轮询周期）
        let dirty_ids: Vec<String> = {
            let mut d = self.dirty.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *d).into_iter().collect()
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
                self.pending_downloads.insert(req_id.clone(), PendingDownload { folder_id: w.folder_id, rel: w.rel, hash: w.hash, size: w.size, mtime_ms: w.mtime_ms, dest: w.dest, attempts: 0 });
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
        SyncPlugin {
            host,
            folders,
            indexes,
            hash_cache,
            pending_downloads: BTreeMap::new(),
            block_wait: BTreeMap::new(),
            block_downloads: BTreeMap::new(),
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
        }
    }

    fn command(&mut self, cmd: &str, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        match cmd {
            "meta" => Ok(serde_json::json!({
                "name": "sync",
                "title": {"zh": "工作成果同步", "en": "Work Sync"},
                "description": {
                    "zh": "多设备工作目录同步：公司/家里自动双向同步，口令派生加密频道，块级增量传输，文件版本历史与一键回滚，设备信任名单，单向/双向模式，冲突保留副本。",
                    "en": "Multi-device work-folder sync: automatic two-way sync between office and home, password-derived encrypted topic, block-level delta transfer, per-file version history with one-click rollback, trusted-device allowlist, one-way/two-way modes, conflict copies."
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
            other => Err(format!("未知命令: {other}（可用: add, remove, list, status, conflicts, pause, resume, now, versions, restore, trust, untrust, trusted, mode, stats）")),
        }
    }

    fn on_start(&mut self, cx: &mut Ctx) {
        self.tick = 0;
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
                    self.handle_gossip(&topic, &from, data, cx);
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
    use super::*;

    fn e(size: u64, mtime_ms: u64, hash: &str) -> Entry {
        Entry { size, mtime_ms, hash: hash.to_string(), deleted: false }
    }
    fn tomb(mtime_ms: u64) -> Entry {
        Entry { size: 0, mtime_ms, hash: String::new(), deleted: true }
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
        // 源文件：3 块（700KB，块大小 256KB）
        let src: Vec<u8> = (0..700 * 1024).map(|i| ((i * 31 + 7) % 251) as u8).collect();
        let src_path = root.join("source.bin");
        std::fs::write(&src_path, &src).unwrap();
        let mf = manifest_of_file(&src_path, BLOCK_SIZE).unwrap();
        assert_eq!(mf.blocks.len(), 3);
        assert_eq!(mf.hash, blake3_hex(&src));
        // 本地已有第 0 块一致、第 1/2 块不同
        let mut local = src.clone();
        for b in &mut local[BLOCK_SIZE..] { *b ^= 0xFF; }
        std::fs::create_dir_all(block_cache_dir(&root)).unwrap();
        std::fs::write(root.join("dest.bin"), &local).unwrap();
        let missing = missing_blocks(&root, "dest.bin", &mf);
        assert_eq!(missing, vec![1, 2]);
        // 只缓存缺失的 1、2 块，然后组装
        for i in missing {
            let (bytes, h) = read_block(&src_path, BLOCK_SIZE, i).unwrap();
            assert_eq!(h, mf.blocks[i]);
            std::fs::write(block_cache_path(&root, &h), &bytes).unwrap();
        }
        seed_cache_from_local(&root, "dest.bin", &mf);
        let dest = root.join("out").join("dest.bin");
        assemble_from_cache(&root, &dest, &mf).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), src);
        // 篡改块缓存会被组装拒绝
        let (bad,) = {
            let (_, h) = read_block(&src_path, BLOCK_SIZE, 1).unwrap();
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

        let mk = |i: u64, rel: &str| VersionEntry { id: format!("{i}-h"), rel: rel.to_string(), ts_ms: i, size: 1, hash: "a".repeat(64), by: "local".into() };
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
