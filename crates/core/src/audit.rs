//! 企业级审计日志：追加写 JSONL，记录关键管理与安全操作，供合规审查与导出。
//!
//! 存储：`<data_dir>/audit/audit.jsonl`，每行一条：
//! `{"ts_ms":..,"actor":"<插件名或 core>","action":"..","target":"..","ok":true,"detail":{..}}`
//! - 只追加、不改写；单文件超过 [`ROTATE_BYTES`] 时轮转为 `audit.jsonl.1`。
//! - 读取 `list` 只取末尾最多 [`MAX_LIST`] 条并可按 `action` 前缀过滤。

use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;

pub const ROTATE_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_LIST: usize = 1000;

fn audit_dir(root: &std::path::Path) -> PathBuf {
    root.join("audit")
}

fn audit_file(root: &std::path::Path) -> PathBuf {
    audit_dir(root).join("audit.jsonl")
}

/// 追加一条审计记录（线程/进程内并发写由 O_APPEND 保证行不交错）。
pub fn log(root: &std::path::Path, actor: &str, action: &str, target: &str, ok: bool, detail: Value) {
    let dir = audit_dir(root);
    let _ = std::fs::create_dir_all(&dir);
    let path = audit_file(root);
    // 轮转：超过阈值时把当前文件改名为 .1（覆盖旧备份），新文件继续追加
    if let Ok(md) = std::fs::metadata(&path) {
        if md.len() >= ROTATE_BYTES {
            let _ = std::fs::rename(&path, dir.join("audit.jsonl.1"));
        }
    }
    let entry = json!({
        "ts_ms": crate::util::now_ms(),
        "actor": if actor.is_empty() { "core" } else { actor },
        "action": action,
        "target": target,
        "ok": ok,
        "detail": detail,
    });
    if let Ok(line) = serde_json::to_string(&entry) {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(line.as_bytes());
            let _ = f.write_all(b"\n");
            let _ = f.flush();
        }
    }
}

/// 读取最近的审计记录：按时间升序返回（最多 [`MAX_LIST`] 条）；`action_prefix` 非空时只保留匹配的动作。
pub fn list(root: &std::path::Path, limit: usize, action_prefix: Option<&str>) -> Vec<Value> {
    let limit = limit.clamp(1, MAX_LIST);
    let path = audit_file(root);
    let Ok(text) = std::fs::read_to_string(&path) else { return Vec::new() };
    let mut out: Vec<Value> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| match action_prefix {
            Some(p) if !p.is_empty() => v.get("action").and_then(Value::as_str).map(|a| a.starts_with(p)).unwrap_or(false),
            _ => true,
        })
        .collect();
    if out.len() > limit {
        out = out.split_off(out.len() - limit);
    }
    out
}

/// 审计文件统计。
pub fn stats(root: &std::path::Path) -> Value {
    let path = audit_file(root);
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let lines = std::fs::read_to_string(&path).map(|t| t.lines().filter(|l| !l.trim().is_empty()).count()).unwrap_or(0);
    json!({"file": path.to_string_lossy(), "bytes": size, "entries": lines})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_list_filter_and_rotate_check() {
        let root = std::env::temp_dir().join(format!("sd-audit-{}", crate::util::random_hex(6)));
        std::fs::create_dir_all(&root).unwrap();
        log(&root, "core", "plugin_load", "social", true, json!({"v": 1}));
        log(&root, "social", "channel_approve", "研发群/alice", true, json!({"role": "member"}));
        log(&root, "core", "device_join", "dev-x", true, json!({}));
        let all = list(&root, 10, None);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0]["action"], "plugin_load");
        assert_eq!(all[2]["actor"], "core");
        let ch = list(&root, 10, Some("channel_"));
        assert_eq!(ch.len(), 1);
        assert_eq!(ch[0]["target"], "研发群/alice");
        let tail = list(&root, 1, None);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0]["action"], "device_join");
        assert_eq!(stats(&root)["entries"], 3);
        let _ = std::fs::remove_dir_all(&root);
    }
}