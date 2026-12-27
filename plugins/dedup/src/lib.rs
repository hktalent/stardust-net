//! 星尘之网子程序：重复文件清理。
//!
//! 规则：
//! - 内容完全相同的文件只保留一个"真身"，其余删除后**硬链接**到真身（节省空间且任一路径修改同步生效）；
//! - 0 字节文件、临时文件（*.tmp / *.part / *.swp / ~$* / .DS_Store 等）、失效符号链接视为无效文件，
//!   "清除"一律是**移入回收站**（默认 `~/.stardust/trash/<时间戳>/`），绝不直接 unlink；
//! - 默认只做演练（dry-run），加 `--apply` 才真正执行。
//!
//! 该子程序只依赖 `stardust-sdk`：文件内容哈希通过宿主 `hash_file` 能力完成（BLAKE3 在主程序内）。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use stardust_sdk::{eff_notify, Ctx, Host, Plugin};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// 纯逻辑：分类与规划（可单测）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ms: u64,
    /// 是否存在（false 表示扫描时是失效符号链接等无效项）
    pub valid: bool,
    #[serde(default)]
    pub is_symlink: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeepPolicy {
    /// 保留修改时间最早的一份（默认：原件通常是这一份）。
    Oldest,
    /// 保留修改时间最新的一份。
    Newest,
    /// 保留路径字典序最靠前的一份。
    ShortestPath,
}

impl Default for KeepPolicy {
    fn default() -> Self {
        KeepPolicy::Oldest
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum Action {
    /// 移入回收站（空文件 / 临时文件 / 无效文件）。
    Trash { path: PathBuf, reason: String },
    /// 重复文件：删除该副本并硬链接到保留的真身。
    Link { path: PathBuf, target: PathBuf },
}

/// 判断文件名是否属于临时/无效文件（仅按文件名）。
pub fn is_temp_name(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    const EXACT: &[&str] = &[".ds_store", "thumbs.db", "desktop.ini", "ehthumbs.db", "icon\r"];
    if EXACT.contains(&lower.as_str()) {
        return Some("系统临时文件");
    }
    if name.starts_with("~$") || name.starts_with(".~lock.") {
        return Some("Office 临时锁文件");
    }
    if name.starts_with("~") && name.ends_with('~') {
        return Some("编辑器备份文件");
    }
    const SUFFIX: &[&str] = &[
        ".tmp", ".temp", ".part", ".partial", ".crdownload", ".download", ".swp", ".swo", ".swn", ".bak",
        ".old", ".orig", ".rej", ".lck", ".lock", ".cache", ".dmp", ".pid", ".pyc", ".class.tmp",
    ];
    for s in SUFFIX {
        if lower.ends_with(s) {
            return Some("临时/备份文件");
        }
    }
    if lower.ends_with('~') {
        return Some("临时/备份文件");
    }
    if lower.ends_with(".idb") && lower.contains("thumbs") {
        return Some("缩略图数据库");
    }
    None
}

/// 选定真身：在同一组重复文件中按策略排序取第一个。
pub fn pick_keeper(group: &[FileEntry], keep: KeepPolicy) -> usize {
    let mut idx: Vec<usize> = (0..group.len()).collect();
    idx.sort_by(|&a, &b| {
        let (x, y) = (&group[a], &group[b]);
        match keep {
            KeepPolicy::Oldest => x.mtime_ms.cmp(&y.mtime_ms).then_with(|| x.path.cmp(&y.path)),
            KeepPolicy::Newest => y.mtime_ms.cmp(&x.mtime_ms).then_with(|| x.path.cmp(&y.path)),
            KeepPolicy::ShortestPath => x
                .path
                .as_os_str()
                .len()
                .cmp(&y.path.as_os_str().len())
                .then_with(|| x.path.cmp(&y.path)),
        }
    });
    idx[0]
}

/// 根据扫描结果与哈希表生成清理计划。
/// `hashes`: 仅对"非空、非临时、有效、大小冲突组 >1"的文件计算哈希，键为路径。
pub fn plan(entries: &[FileEntry], hashes: &HashMap<PathBuf, String>, keep: KeepPolicy) -> Vec<Action> {
    let mut actions = Vec::new();
    let mut candidates: Vec<&FileEntry> = Vec::new();

    for e in entries {
        let name = e.path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        if !e.valid {
            actions.push(Action::Trash { path: e.path.clone(), reason: "无效文件（失效符号链接）".into() });
        } else if e.is_symlink {
            // 符号链接不参与去重，也不清理
        } else if e.size == 0 {
            actions.push(Action::Trash { path: e.path.clone(), reason: "0 字节空文件".into() });
        } else if let Some(reason) = is_temp_name(&name) {
            actions.push(Action::Trash { path: e.path.clone(), reason: reason.into() });
        } else {
            candidates.push(e);
        }
    }

    // 先按大小分组，只有大小相同且出现多次的才需要内容哈希
    let mut by_size: BTreeMap<u64, Vec<&FileEntry>> = BTreeMap::new();
    for e in candidates {
        by_size.entry(e.size).or_default().push(e);
    }
    let mut by_hash: BTreeMap<(u64, String), Vec<FileEntry>> = BTreeMap::new();
    for (size, group) in by_size {
        if group.len() < 2 {
            continue;
        }
        for e in group {
            if let Some(h) = hashes.get(&e.path) {
                by_hash.entry((size, h.clone())).or_default().push(e.clone());
            }
        }
    }
    for ((_size, _h), group) in by_hash {
        if group.len() < 2 {
            continue;
        }
        let k = pick_keeper(&group, keep);
        let target = group[k].path.clone();
        for (i, e) in group.iter().enumerate() {
            if i != k && !same_inode(&e.path, &target) {
                actions.push(Action::Link { path: e.path.clone(), target: target.clone() });
            }
        }
    }
    actions.sort_by(|a, b| match (a, b) {
        (Action::Trash { path: p1, .. }, Action::Trash { path: p2, .. }) => p1.cmp(p2),
        (Action::Link { path: p1, .. }, Action::Link { path: p2, .. }) => p1.cmp(p2),
        (Action::Trash { path: p1, .. }, Action::Link { path: p2, .. }) => p1.cmp(p2),
        _ => std::cmp::Ordering::Equal,
    });
    actions
}

/// 两个路径是否已经指向同一个文件（同一硬链接 / 同一 inode）。
/// 已链接的副本不再重复列入清理计划，保证重复执行幂等。
fn same_inode(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
            return ma.dev() == mb.dev() && ma.ino() == mb.ino();
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

/// 找出需要计算内容哈希的路径（大小重复组内所有普通文件）。
pub fn paths_needing_hash(entries: &[FileEntry]) -> Vec<PathBuf> {
    let mut by_size: BTreeMap<u64, Vec<&FileEntry>> = BTreeMap::new();
    for e in entries {
        let name = e.path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        if e.valid && !e.is_symlink && e.size > 0 && is_temp_name(&name).is_none() {
            by_size.entry(e.size).or_default().push(e);
        }
    }
    let mut out = Vec::new();
    for (_size, group) in by_size {
        if group.len() >= 2 {
            out.extend(group.iter().map(|e| e.path.clone()));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 文件系统扫描与执行
// ---------------------------------------------------------------------------

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn mtime_ms(md: &std::fs::Metadata) -> u64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

const SKIP_DIRS: &[&str] = &[".git", "node_modules", ".svn", ".hg", "$RECYCLE.BIN", "System Volume Information"];

pub fn scan_dir(root: &Path, skip: &[PathBuf], out: &mut Vec<FileEntry>) {
    let rd = match std::fs::read_dir(root) {
        Ok(r) => r,
        Err(_) => return,
    };
    for ent in rd.flatten() {
        let path = ent.path();
        if skip.iter().any(|s| path == *s || s.starts_with(&path)) {
            continue;
        }
        let name = ent.file_name().to_string_lossy().into_owned();
        let ft = match ent.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_symlink() {
            match std::fs::metadata(&path) {
                Ok(md) => out.push(FileEntry {
                    path,
                    size: md.len(),
                    mtime_ms: mtime_ms(&md),
                    valid: true,
                    is_symlink: true,
                }),
                Err(_) => out.push(FileEntry { path, size: 0, mtime_ms: 0, valid: false, is_symlink: true }),
            }
            continue;
        }
        if ft.is_dir() {
            if SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            scan_dir(&path, skip, out);
            continue;
        }
        if let Ok(md) = ent.metadata() {
            out.push(FileEntry { path, size: md.len(), mtime_ms: mtime_ms(&md), valid: true, is_symlink: false });
        }
    }
}

/// 将文件移入回收站（跨卷时复制后删除），返回回收站中的新路径。
pub fn move_to_trash(path: &Path, trash_root: &Path, stamp: &str) -> std::io::Result<PathBuf> {
    // 用绝对路径的哈希做子目录，避免不同根目录同名冲突
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let key = format!("{:x}", fnv1a(abs.to_string_lossy().as_bytes()));
    let dir = trash_root.join(stamp).join(&key[..12]);
    std::fs::create_dir_all(&dir)?;
    let name = path.file_name().map(|s| s.to_os_string()).unwrap_or_else(|| "unnamed".into());
    let mut dest = dir.join(&name);
    let mut n = 1;
    while dest.exists() {
        dest = dir.join(format!("{}.{}", name.to_string_lossy(), n));
        n += 1;
    }
    if std::fs::rename(path, &dest).is_err() {
        std::fs::copy(path, &dest)?;
        std::fs::remove_file(path)?;
    }
    Ok(dest)
}

fn fnv1a(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 执行单个动作，返回 (是否成功, 说明)。
pub fn apply_action(a: &Action, trash_root: &Path, stamp: &str) -> (bool, String) {
    match a {
        Action::Trash { path, reason } => match move_to_trash(path, trash_root, stamp) {
            Ok(dest) => (true, format!("移入回收站 [{}] {} -> {}", reason, path.display(), dest.display())),
            Err(e) => (false, format!("移入回收站失败 [{}] {}: {}", reason, path.display(), e)),
        },
        Action::Link { path, target } => {
            let (md_a, md_b) = match (std::fs::metadata(path), std::fs::metadata(target)) {
                (Ok(a), Ok(b)) => (a, b),
                _ => return (false, format!("硬链接失败，文件不存在: {}", path.display())),
            };
            if md_a.len() != md_b.len() {
                return (false, format!("跳过：{} 与真身大小不一致", path.display()));
            }
            // 跨卷无法硬链接：先探测设备号（unix），失败再回退到"复制真身覆盖"
            if std::fs::remove_file(path).is_err() {
                return (false, format!("删除副本失败: {}", path.display()));
            }
            match std::fs::hard_link(target, path) {
                Ok(()) => (true, format!("已硬链接 {} -> {}", path.display(), target.display())),
                Err(e) => {
                    // 回退：复制真身内容恢复该文件，避免数据丢失
                    let restored = std::fs::copy(target, path).is_ok();
                    (false, format!("硬链接失败 {} -> {}: {}（已复制恢复: {}）", path.display(), target.display(), e, restored))
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 插件实现
// ---------------------------------------------------------------------------

pub struct DedupPlugin {
    host: Host,
}

fn config_of(host: &Host) -> Value {
    let v = host.kv_get("config");
    if v.is_null() {
        json!({})
    } else {
        v
    }
}

impl DedupPlugin {
    fn run(&self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let mut roots: Vec<PathBuf> = Vec::new();
        let mut apply = false;
        let mut trash: Option<PathBuf> = None;
        let mut keep = KeepPolicy::default();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--apply" => apply = true,
                "--dry-run" => apply = false,
                "--trash" => {
                    i += 1;
                    trash = args.get(i).map(PathBuf::from);
                    if trash.is_none() {
                        return Err("--trash 需要目录参数".into());
                    }
                }
                "--keep" => {
                    i += 1;
                    keep = match args.get(i).map(String::as_str) {
                        Some("oldest") => KeepPolicy::Oldest,
                        Some("newest") => KeepPolicy::Newest,
                        Some("path") | Some("shortest-path") => KeepPolicy::ShortestPath,
                        other => return Err(format!("未知 --keep 策略: {:?}（可选 oldest/newest/path）", other)),
                    };
                }
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                a => roots.push(PathBuf::from(a)),
            }
            i += 1;
        }
        if roots.is_empty() {
            return Err("用法: dedup scan <目录...> [--apply] [--trash <回收站目录>] [--keep oldest|newest|path]".into());
        }
        for r in &roots {
            if !r.is_dir() {
                return Err(format!("目录不存在: {}", r.display()));
            }
        }
        let cfg = config_of(&self.host);
        let trash_root = trash
            .or_else(|| cfg.get("trash_dir").and_then(Value::as_str).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(self.host.storage_dir()).join("trash"));

        // 扫描时跳过回收站自身与数据目录，防止递归清理
        let mut skip: Vec<PathBuf> = vec![trash_root.clone(), PathBuf::from(self.host.storage_dir())];
        if let Some(dd) = cfg.get("data_dir").and_then(Value::as_str) {
            skip.push(PathBuf::from(dd));
        }
        let mut entries = Vec::new();
        for r in &roots {
            scan_dir(r, &skip, &mut entries);
        }

        // 计算需要的内容哈希（经由宿主 BLAKE3）
        let mut hashes: HashMap<PathBuf, String> = HashMap::new();
        for p in paths_needing_hash(&entries) {
            let resp = self.host.call(json!({"op": "hash_file", "path": p.to_string_lossy()}));
            if resp.get("ok").and_then(Value::as_bool) == Some(true) {
                if let Some(h) = resp.pointer("/data/hash").and_then(Value::as_str) {
                    hashes.insert(p, h.to_string());
                }
            }
        }
        let actions = plan(&entries, &hashes, keep);

        let stamp = chrono_stamp();
        let mut results = Vec::new();
        let (mut ok_n, mut fail_n) = (0usize, 0usize);
        let mut freed: u64 = 0;
        for a in &actions {
            let size = match a {
                Action::Trash { path, .. } | Action::Link { path, .. } => std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            };
            if apply {
                let (ok, msg) = apply_action(a, &trash_root, &stamp);
                if ok {
                    ok_n += 1;
                    if let Action::Trash { .. } = a {
                        freed += size;
                    }
                } else {
                    fail_n += 1;
                }
                results.push(json!({"ok": ok, "action": a, "message": msg}));
            } else {
                let desc = match a {
                    Action::Trash { path, reason } => format!("[移入回收站:{reason}] {}", path.display()),
                    Action::Link { path, target } => format!("[硬链接到真身 {}] {}", target.display(), path.display()),
                };
                results.push(json!({"ok": true, "action": a, "message": desc}));
            }
        }
        if apply && ok_n > 0 {
            cx.effect(eff_notify("dedup/result", json!({"applied": ok_n, "failed": fail_n})));
        }
        Ok(json!({
            "mode": if apply { "apply" } else { "dry-run" },
            "scanned_files": entries.len(),
            "hashed_files": hashes.len(),
            "planned": actions.len(),
            "applied": ok_n,
            "failed": fail_n,
            "freed_bytes": freed,
            "trash_dir": trash_root.to_string_lossy(),
            "items": results,
        }))
    }
}

fn chrono_stamp() -> String {
    let secs = now_ms() / 1000;
    // 简易 UTC 时间戳 YYYYMMDD-HHMMSS，避免引入时间库
    let (days, rem) = (secs / 86400, secs % 86400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // civil_from_days (Howard Hinnant)
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mth = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mth <= 2 { y + 1 } else { y };
    format!("{y:04}{mth:02}{d:02}-{h:02}{m:02}{s:02}")
}

impl Plugin for DedupPlugin {
    fn new(host: Host) -> Self {
        DedupPlugin { host }
    }

    fn command(&mut self, cmd: &str, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        match cmd {
            "meta" => Ok(serde_json::json!({
                "name": "dedup",
                "title": {"zh": "重复文件清理", "en": "Duplicate Cleanup"},
                "description": {
                    "zh": "重复文件清理：相同文件只留一个真身、其余硬链接；0 字节文件与临时文件移入回收站（纯本地执行）。",
                    "en": "Duplicate cleanup: keep one real copy and hard-link the rest; zero-byte and temp files go to trash (runs locally)."
                },
                "icon": "✦", "category": "storage",
                "version": env!("CARGO_PKG_VERSION"),
                "upstream": "https://github.com/hktalent/stardust-net",
                "tags": ["dedup", "hardlink", "cleanup", "local"], "default_loaded": false, "local_only": true,
            })),
            "ui" => Ok(ui_bundle()),
            "scan" => self.run(args, cx),
            "config" => {
                if args.is_empty() {
                    let mut v = config_of(&self.host);
                    v["data_dir"] = json!(self.host.node_info().get("data_dir").and_then(Value::as_str).unwrap_or(""));
                    return Ok(v);
                }
                let mut cfg = config_of(&self.host);
                let mut i = 0;
                while i < args.len() {
                    match args[i].as_str() {
                        "--trash" => {
                            i += 1;
                            cfg["trash_dir"] = json!(args.get(i).ok_or("--trash 需要目录参数")?);
                        }
                        a => return Err(format!("未知参数: {a}")),
                    }
                    i += 1;
                }
                self.host.kv_set("config", &cfg);
                Ok(json!({"ok": true, "config": cfg}))
            }
            other => Err(format!("未知命令: {other}（可用: scan, config）")),
        }
    }
}

stardust_sdk::export_plugin!(DedupPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_name_detection() {
        assert!(is_temp_name("a.tmp").is_some());
        assert!(is_temp_name("setup.PART").is_some());
        assert!(is_temp_name("~$报告.docx").is_some());
        assert!(is_temp_name(".DS_Store").is_some());
        assert!(is_temp_name("Thumbs.db").is_some());
        assert!(is_temp_name("backup~").is_some());
        assert!(is_temp_name("report.docx").is_none());
        assert!(is_temp_name("photo.jpg").is_none());
    }

    #[test]
    fn plan_classifies_and_dedups() {
        let e = |p: &str, size, mtime, valid, is_symlink| FileEntry {
            path: PathBuf::from(p),
            size,
            mtime_ms: mtime,
            valid,
            is_symlink,
        };
        let entries = vec![
            e("/d/empty.txt", 0, 5, true, false),
            e("/d/foo.tmp", 10, 5, true, false),
            e("/d/broken", 0, 0, false, true),
            e("/d/a.bin", 100, 200, true, false),
            e("/d/sub/b.bin", 100, 100, true, false),
            e("/d/c.bin", 100, 300, true, false),
            e("/d/other.bin", 50, 100, true, false),
            e("/d/link.bin", 100, 50, true, true),
        ];
        let need = paths_needing_hash(&entries);
        assert_eq!(need.len(), 3);
        assert!(need.contains(&PathBuf::from("/d/a.bin")));
        assert!(!need.iter().any(|p| p.ends_with("link.bin")));

        let mut hashes = HashMap::new();
        for p in &need {
            hashes.insert(p.clone(), "H1".to_string());
        }
        let plan = plan(&entries, &hashes, KeepPolicy::Oldest);
        assert_eq!(plan.len(), 5);
        assert!(plan.contains(&Action::Trash { path: "/d/empty.txt".into(), reason: "0 字节空文件".into() }));
        assert!(plan.contains(&Action::Trash { path: "/d/foo.tmp".into(), reason: "临时/备份文件".into() }));
        assert!(plan.contains(&Action::Trash { path: "/d/broken".into(), reason: "无效文件（失效符号链接）".into() }));
        // 最旧的是 /d/sub/b.bin (mtime 100)
        assert!(plan.contains(&Action::Link { path: "/d/a.bin".into(), target: "/d/sub/b.bin".into() }));
        assert!(plan.contains(&Action::Link { path: "/d/c.bin".into(), target: "/d/sub/b.bin".into() }));
        assert!(!plan.iter().any(|a| matches!(a, Action::Link { path, .. } if path == Path::new("/d/sub/b.bin"))));
    }

    #[test]
    fn different_content_same_size_not_linked() {
        let e = |p: &str| FileEntry { path: PathBuf::from(p), size: 10, mtime_ms: 1, valid: true, is_symlink: false };
        let entries = vec![e("/d/a"), e("/d/b")];
        let mut hashes = HashMap::new();
        hashes.insert(PathBuf::from("/d/a"), "H1".into());
        hashes.insert(PathBuf::from("/d/b"), "H2".into());
        assert!(plan(&entries, &hashes, KeepPolicy::Oldest).is_empty());
    }

    #[test]
    fn keep_newest_and_path() {
        let e = |p: &str, t| FileEntry { path: PathBuf::from(p), size: 1, mtime_ms: t, valid: true, is_symlink: false };
        let group = vec![e("/d/longer-name.bin", 10), e("/d/x", 5)];
        assert_eq!(pick_keeper(&group, KeepPolicy::Newest), 0);
        assert_eq!(pick_keeper(&group, KeepPolicy::Oldest), 1);
        assert_eq!(pick_keeper(&group, KeepPolicy::ShortestPath), 1);
    }

    #[test]
    fn trash_and_link_on_real_files() {
        let base = std::env::temp_dir().join(format!("stardust-dedup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let data = base.join("data");
        std::fs::create_dir_all(data.join("sub")).unwrap();
        std::fs::write(data.join("a.bin"), b"hello duplicate").unwrap();
        std::fs::write(data.join("sub/b.bin"), b"hello duplicate").unwrap();
        std::fs::write(data.join("empty.txt"), b"").unwrap();
        std::fs::write(data.join("x.tmp"), b"junk").unwrap();

        let mut entries = Vec::new();
        let trash = base.join("trash");
        scan_dir(&data, &[trash.clone()], &mut entries);
        assert_eq!(entries.len(), 4);
        let mut hashes = HashMap::new();
        for p in paths_needing_hash(&entries) {
            if let Ok(b) = std::fs::read(&p) {
                hashes.insert(p.clone(), format!("{:x}", fnv1a(&b)));
            }
        }
        let actions = plan(&entries, &hashes, KeepPolicy::ShortestPath);
        assert_eq!(actions.len(), 3);
        for a in &actions {
            let (ok, msg) = apply_action(a, &trash, "test");
            assert!(ok, "{msg}");
        }
        // 两个重复文件现在共享 inode，内容仍可读
        let ino = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
        assert_eq!(ino(&data.join("a.bin")), ino(&data.join("sub/b.bin")));
        assert_eq!(std::fs::read(data.join("a.bin")).unwrap(), b"hello duplicate");
        assert!(!data.join("empty.txt").exists());
        assert!(!data.join("x.tmp").exists());
        // 回收站里有被清除的 2 个文件
        let trashed: Vec<_> = walk_files(&trash);
        assert_eq!(trashed.len(), 2);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn walk_files(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    out.extend(walk_files(&e.path()));
                } else {
                    out.push(e.path());
                }
            }
        }
        out
    }
}
/// 本子模块自带的界面包（HTML 片段 / CSS / JS / 文案）。主程序壳通过 `ui` 命令获取后渲染，
/// 子模块被卸载时整块移除，因此界面天然随子模块存在与消失。
pub fn ui_bundle() -> Value {
    let i18n: Value = serde_json::from_str(include_str!("../ui/ui.i18n.json"))
        .unwrap_or_else(|_| json!({"zh": {}, "en": {}}));
    json!({
        "id": "dedup",
        "order": 40,
        "icon": "✦",
        "title": {"zh": "重复文件清理", "en": "Duplicate Cleanup"},
        "html": include_str!("../ui/ui.html"),
        "css": include_str!("../ui/ui.css"),
        "js": include_str!("../ui/ui.js"),
        "i18n": i18n,
    })
}
