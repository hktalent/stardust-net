//! 星尘之网子程序：工作成果同步（一期）。
//!
//! 目标：对标 syncthing —— 多台设备（公司 / 家里）把若干工作目录互相同步，P2P 直传、端到端加密、无中心服务器。
//!
//! 设计：
//! - 一个「同步目录」由 `id + 同步密码` 标识；topic = BLAKE3("stardust.sync.folder.v1", id, 密码)，
//!   不知道密码就无法加入该目录的 gossip topic，天然实现"同步前密码校验"。
//! - 文件索引（rel path / size / mtime / BLAKE3 hash / deleted）经 gossip 分片广播、按「新者胜」合并；
//! - 文件内容经 iroh-blobs 传输：变更文件先 `blob_add` 入本地 blob 存储，对端按需 `blob_download` 到目标路径；
//! - 删除同步：本地删除记录为墓碑（deleted），广播给对端；本地晚于远端的新修改优先（会重新广播）；
//! - 两端同时修改同一文件：本地副本改名保留为 `<文件名>.conflict-<时间戳>` 后落盘远端版本，冲突文件随后也会被同步；
//! - 路径安全：拒绝绝对路径、`..`、反斜杠与控制字符，落盘路径必须位于同步目录内。
//!
//! 本子程序不链接任何网络库：网络/存储/哈希全部通过主程序宿主的 effect 与回调完成。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use stardust_sdk::*;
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

    fn cmd_add(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let mut path: Option<String> = None;
        let mut id: Option<String> = None;
        let mut secret: Option<String> = None;
        let mut disabled = false;
        let mut ignore: Vec<String> = Vec::new();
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
                "--disabled" | "--paused" => disabled = true,
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                a => path = Some(a.to_string()),
            }
            i += 1;
        }
        let path = path.ok_or("用法: sync add <目录路径> [--id 目录ID] --secret <同步密码> [--ignore 规则,规则] [--disabled]")?;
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
        let f = Folder { id: id.clone(), path: path_str.clone(), topic: topic.clone(), enabled: !disabled, ignore, added_ms: self.host.now_ms(), last_scan_ms: 0, last_broadcast_ms: 0, peers: BTreeMap::new() };
        self.folders.push(f);
        self.save_folders();
        self.indexes.entry(id.clone()).or_default();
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
            "note": "其他设备执行：sync add <目录> --id <同一 id> --secret <同一密码>；密码不会落盘，仅用于派生 gossip topic。",
        }))
    }

    fn cmd_remove(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let id = args.first().ok_or("用法: sync remove <目录ID>")?;
        let Some(pos) = self.folders.iter().position(|f| f.id == *id) else {
            return Err(format!("未找到同步目录 {id}"));
        };
        let f = self.folders.remove(pos);
        cx.effect(eff_gossip_leave(&f.topic));
        self.save_folders();
        self.indexes.remove(id);
        self.host.call(json!({"op": "kv_set", "key": Self::index_key(id), "value": Value::Null}));
        Ok(json!({"removed": id, "path": f.path, "note": "本地文件保留，仅停止同步。"}))
    }

    fn cmd_list(&self) -> Value {
        json!({
            "folders": self.folders.iter().map(|f| json!({
                "id": f.id, "path": f.path, "enabled": f.enabled, "ignore": f.ignore,
                "topic": f.topic, "files_indexed": self.indexes.get(&f.id).map(|i| i.files.len()).unwrap_or(0),
                "peers_online": f.peers.len(),
            })).collect::<Vec<_>>(),
        })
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
                    "waiting_downloads": self.pending_downloads.values().filter(|p| p.folder_id == f.id).count(),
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
        let mut found: Vec<(String, std::path::PathBuf, u64, u64)> = Vec::new();
        self.walk(&root, &root, &folder.ignore, &mut found);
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
        if !folder.enabled {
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
        let root = std::path::PathBuf::from(&folder.path);
        let mut idx = self.indexes.get(folder_id).cloned().unwrap_or_default();
        let mut local_changed = false;
        let mut need_rebroadcast = false;
        let now = self.host.now_ms();
        for (rel, remote) in entries {
            let abs = root.join(&rel);
            let local = idx.files.get(&rel).cloned();
            let decision = decide(local.as_ref(), &remote);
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
                    match std::fs::remove_file(&abs) {
                        Ok(()) => {
                            idx.files.insert(rel.clone(), remote.clone());
                            local_changed = true;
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
                    // 下载前先确保父目录存在由宿主导出时创建；冲突则重命名本地副本
                    if decision == MergeDecision::ConflictThenDownload {
                        let cname = conflict_name(&rel, now / 1000);
                        let cabs = root.join(&cname);
                        if std::fs::rename(&abs, &cabs).is_ok() {
                            self.host.log("info", &format!("[sync] 冲突：本地 {rel} 已另存为 {cname}，采用远端版本"));
                            // 冲突副本作为新的本地文件，下一轮扫描会上传
                        }
                    }
                    let req_id = format!("dl-{}", self.host.random_hex(8));
                    self.pending_downloads.insert(
                        req_id.clone(),
                        PendingDownload { folder_id: folder_id.to_string(), rel: rel.clone(), hash: remote.hash.clone(), size: remote.size, mtime_ms: remote.mtime_ms, dest: abs.to_string_lossy().to_string(), attempts: 0 },
                    );
                    cx.effect(eff_blob_download(&req_id, &remote.hash, &abs.to_string_lossy()));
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
        let mut idx = self.indexes.get(&p.folder_id).cloned().unwrap_or_default();
        idx.files.insert(p.rel.clone(), Entry { size: p.size, mtime_ms: p.mtime_ms, hash: p.hash.clone(), deleted: false });
        idx.clock += 1;
        self.indexes.insert(p.folder_id.clone(), idx.clone());
        self.save_index(&p.folder_id);
        self.hash_cache.insert(format!("{}|{}|{}", p.rel, p.size, p.mtime_ms), p.hash.clone());
        self.save_hash_cache();
        cx.effect(eff_notify("sync/event", json!({"action": "downloaded", "folder": p.folder_id, "path": p.rel, "size": p.size})));
    }

    fn tick(&mut self, cx: &mut Ctx) {
        self.tick += 1;
        let now = self.host.now_ms();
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
        SyncPlugin {
            host,
            folders,
            indexes,
            hash_cache,
            pending_downloads: BTreeMap::new(),
            retry_downloads: Vec::new(),
            pending_uploads: BTreeMap::new(),
            upload_done: BTreeSet::new(),
            chunks: BTreeMap::new(),
            tick: 0,
            last_sent_sig: BTreeMap::new(),
        }
    }

    fn command(&mut self, cmd: &str, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        match cmd {
            "meta" => Ok(serde_json::json!({
                "name": "sync",
                "title": {"zh": "工作成果同步", "en": "Work Sync"},
                "description": {
                    "zh": "类 Syncthing 的多设备目录同步：公司/家里工作目录自动双向同步，口令派生加密频道，冲突保留副本。",
                    "en": "Syncthing-style multi-device folder sync: bidirectional work-directory sync between office and home, password-derived encrypted topic, conflicts kept as copies."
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
            "pause" => self.cmd_pause(args, cx, true),
            "resume" => self.cmd_pause(args, cx, false),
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
            other => Err(format!("未知命令: {other}（可用: add, remove, list, status, pause, resume, now）")),
        }
    }

    fn on_start(&mut self, cx: &mut Ctx) {
        self.tick = 0;
        for f in self.folders.clone() {
            if !f.enabled {
                continue;
            }
            cx.effect(eff_gossip_join(&f.topic));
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
        for f in &self.folders {
            self.save_index(&f.id);
        }
        self.save_folders();
        self.save_hash_cache();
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
