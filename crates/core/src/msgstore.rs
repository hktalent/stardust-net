//! 消息库：纯 Rust 追加写 JSONL + 内存索引（不引入 SQLite 等外部依赖）。
//!
//! - 每个频道一个文件：`<data_dir>/msgstore/<blake3(channel) 前 16 字节 hex>.jsonl`
//! - 每行：`{"ch": "<频道>", "msg": { ...业务消息 JSON... }}`
//! - 内存索引按频道保存消息与 id 集合，用于去重、搜索、分页游标与设备同步补发；
//!   单频道超过 [`MAX_KEEP_PER_CHANNEL`] 时截断并重写文件。
//! - 同一套存储同时服务：社交插件（聊天记录）、设备同步（多端消息合并）、控制台搜索。

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 单频道内存/磁盘保留的最大消息条数（超出后丢弃最旧的并重写文件）。
pub const MAX_KEEP_PER_CHANNEL: usize = 5000;

#[derive(Default)]
struct ChannelLog {
    msgs: Vec<Value>,
    ids: HashSet<String>,
    /// 已按 MAX_KEEP 截断过：下次追加后需要重写文件。
    dirty_compact: bool,
}

/// 消息去重键：优先使用消息的 `id` 字段；缺失时退回 `from|ts_ms|text`。
pub fn msg_key(msg: &Value) -> String {
    if let Some(id) = msg.get("id").and_then(Value::as_str) {
        if !id.is_empty() {
            return format!("id:{id}");
        }
    }
    let from = msg.get("from").and_then(Value::as_str).unwrap_or("");
    let ts = msg.get("ts_ms").and_then(Value::as_u64).unwrap_or(0);
    let text = msg.get("text").and_then(Value::as_str).unwrap_or("");
    format!("raw:{from}|{ts}|{text}")
}

/// 频道文件名：频道名 BLAKE3 哈希前 16 字节 hex，避免路径穿越与非法字符。
fn channel_file(dir: &Path, channel: &str) -> PathBuf {
    let h = blake3::hash(channel.as_bytes());
    let hex = h.to_hex();
    dir.join(format!("{}.jsonl", &hex.as_str()[..32]))
}

/// 消息时间戳（毫秒）：优先 `ts_ms`，其次 `received_ms`，否则 0。
pub fn msg_ts(msg: &Value) -> u64 {
    msg.get("ts_ms")
        .and_then(Value::as_u64)
        .or_else(|| msg.get("received_ms").and_then(Value::as_u64))
        .unwrap_or(0)
}

pub struct MsgStore {
    dir: PathBuf,
    logs: Mutex<HashMap<String, ChannelLog>>,
}

impl MsgStore {
    /// 打开（或创建）消息库目录；已落盘的频道在首次访问时按需加载。
    pub fn open(dir: impl AsRef<Path>) -> Self {
        let dir = dir.as_ref().to_path_buf();
        let _ = std::fs::create_dir_all(&dir);
        MsgStore { dir, logs: Mutex::new(HashMap::new()) }
    }

    /// 扫描磁盘上的全部频道文件并加载到内存（启动时调用）。
    pub fn load_all(&self) -> usize {
        let mut loaded = 0usize;
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return 0 };
        let files: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().and_then(|x| x.to_str()) == Some("jsonl")).collect();
        for path in files {
            let mut chs: HashMap<String, Vec<Value>> = HashMap::new();
            if let Ok(text) = std::fs::read_to_string(&path) {
                for line in text.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(line) {
                        if let (Some(ch), Some(msg)) = (v.get("ch").and_then(Value::as_str), v.get("msg")) {
                            chs.entry(ch.to_string()).or_default().push(msg.clone());
                        }
                    }
                }
            }
            let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
            for (ch, msgs) in chs {
                let entry = logs.entry(ch).or_default();
                for m in msgs {
                    if entry.ids.insert(msg_key(&m)) {
                        entry.msgs.push(m);
                    }
                }
                if entry.msgs.len() > MAX_KEEP_PER_CHANNEL {
                    let drop_n = entry.msgs.len() - MAX_KEEP_PER_CHANNEL;
                    entry.msgs.drain(..drop_n);
                    entry.dirty_compact = true;
                }
                loaded += 1;
            }
        }
        loaded
    }

    fn ensure_loaded<'a>(&self, logs: &'a mut HashMap<String, ChannelLog>, channel: &str) -> &'a mut ChannelLog {
        if !logs.contains_key(channel) {
            let mut log = ChannelLog::default();
            let path = channel_file(&self.dir, channel);
            if let Ok(text) = std::fs::read_to_string(&path) {
                for line in text.lines() {
                    if let Ok(v) = serde_json::from_str::<Value>(line) {
                        if let Some(m) = v.get("msg") {
                            if log.ids.insert(msg_key(m)) {
                                log.msgs.push(m.clone());
                            }
                        }
                    }
                }
            }
            logs.insert(channel.to_string(), log);
        }
        logs.get_mut(channel).unwrap()
    }

    fn rewrite(&self, channel: &str, msgs: &[Value]) {
        let path = channel_file(&self.dir, channel);
        let tmp = path.with_extension("jsonl.tmp");
        let mut out = String::new();
        for m in msgs {
            if let Ok(line) = serde_json::to_string(&json!({"ch": channel, "msg": m})) {
                out.push_str(&line);
                out.push('\n');
            }
        }
        if std::fs::write(&tmp, out.as_bytes()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    /// 追加一条消息；重复（同 id / 同内容键）返回 false 且不落盘。
    pub fn append(&self, channel: &str, msg: &Value) -> bool {
        if channel.is_empty() {
            return false;
        }
        let key = msg_key(msg);
        let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        let log = self.ensure_loaded(&mut logs, channel);
        if !log.ids.insert(key) {
            return false;
        }
        log.msgs.push(msg.clone());
        let mut compact = false;
        if log.msgs.len() > MAX_KEEP_PER_CHANNEL {
            let drop_n = log.msgs.len() - MAX_KEEP_PER_CHANNEL;
            log.msgs.drain(..drop_n);
            log.dirty_compact = true;
            compact = true;
        }
        if !compact {
            let path = channel_file(&self.dir, channel);
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                let line = serde_json::to_string(&json!({"ch": channel, "msg": msg})).unwrap_or_default();
                let _ = f.write_all(line.as_bytes());
                let _ = f.write_all(b"\n");
                let _ = f.flush();
            }
        } else {
            let snapshot = log.msgs.clone();
            log.dirty_compact = false;
            self.rewrite(channel, &snapshot);
        }
        true
    }

    /// 查询某频道消息：`q` 非空时按文本子串过滤；`before_ts` 提供时只返回更早的消息；
    /// 返回按时间升序、最多 `limit` 条（取最新的 `limit` 条）。
    pub fn query(&self, channel: &str, limit: usize, before_ts: Option<u64>, q: Option<&str>) -> Vec<Value> {
        let limit = limit.clamp(1, MAX_KEEP_PER_CHANNEL);
        let qn = q.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
        let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        let log = self.ensure_loaded(&mut logs, channel);
        let mut hits: Vec<Value> = log
            .msgs
            .iter()
            .filter(|m| before_ts.map(|b| msg_ts(m) < b).unwrap_or(true))
            .filter(|m| match &qn {
                Some(needle) => msg_text(m).to_lowercase().contains(needle.as_str()),
                None => true,
            })
            .cloned()
            .collect();
        if hits.len() > limit {
            hits = hits.split_off(hits.len() - limit);
        }
        hits
    }

    /// 跨频道搜索文本（按时间倒序返回最多 `limit` 条，元素带 `channel` 字段）。
    pub fn search(&self, q: &str, limit: usize) -> Vec<Value> {
        let needle = q.trim().to_lowercase();
        let limit = limit.clamp(1, 500);
        let mut out: Vec<Value> = Vec::new();
        if needle.is_empty() {
            return out;
        }
        // 先列出磁盘上的频道名再合并内存中的频道
        let mut chs: HashSet<String> = self.logs.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect();
        for line in self.channel_names() {
            chs.insert(line);
        }
        for ch in chs {
            let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
            let log = self.ensure_loaded(&mut logs, &ch);
            for m in &log.msgs {
                if msg_text(m).to_lowercase().contains(&needle) {
                    out.push(json!({"channel": ch, "msg": m}));
                }
            }
        }
        out.sort_by(|a, b| msg_ts(&b["msg"]).cmp(&msg_ts(&a["msg"])));
        out.truncate(limit);
        out
    }

    /// 列出已知频道名（`channels.json` 索引 + 内存）。
    pub fn channel_names(&self) -> Vec<String> {
        let idx = self.dir.join("channels.json");
        let mut names: Vec<String> = std::fs::read_to_string(&idx)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .unwrap_or_default();
        let logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        for k in logs.keys() {
            if !names.contains(k) {
                names.push(k.clone());
            }
        }
        names
    }

    fn remember_channel(&self, channel: &str) {
        if channel.is_empty() {
            return;
        }
        let mut names = self.channel_names();
        if !names.iter().any(|n| n == channel) {
            names.push(channel.to_string());
            let _ = std::fs::write(self.dir.join("channels.json"), serde_json::to_string(&names).unwrap_or_default());
        }
    }

    /// 清空某频道（内存 + 磁盘文件）。
    pub fn clear(&self, channel: &str) -> usize {
        let n = {
            let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
            let n = logs.get(channel).map(|l| l.msgs.len()).unwrap_or(0);
            logs.remove(channel);
            n
        };
        let _ = std::fs::remove_file(channel_file(&self.dir, channel));
        let names: Vec<String> = self.channel_names().into_iter().filter(|c| c != channel).collect();
        let _ = std::fs::write(self.dir.join("channels.json"), serde_json::to_string(&names).unwrap_or_default());
        n
    }

    /// 删除某频道中的单条消息（按 id 或内容键匹配）。
    pub fn delete(&self, channel: &str, key: &str) -> bool {
        let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        let log = self.ensure_loaded(&mut logs, channel);
        let before = log.msgs.len();
        log.msgs.retain(|m| {
            let k = msg_key(m);
            let id = m.get("id").and_then(Value::as_str).unwrap_or("");
            !(k == key || id == key)
        });
        if log.msgs.len() == before {
            return false;
        }
        log.ids = log.msgs.iter().map(msg_key).collect();
        let snapshot = log.msgs.clone();
        self.rewrite(channel, &snapshot);
        true
    }

    /// 返回 `since_ts` 之后的消息（跨频道，按时间升序，最多 `limit` 条），供设备同步补发。
    pub fn since(&self, since_ts: u64, limit: usize) -> Vec<Value> {
        let limit = limit.clamp(1, MAX_KEEP_PER_CHANNEL);
        let mut out: Vec<(u64, String, Value)> = Vec::new();
        let chs = self.channel_names();
        for ch in chs {
            let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
            let log = self.ensure_loaded(&mut logs, &ch);
            for m in &log.msgs {
                let ts = msg_ts(m);
                if ts > since_ts {
                    out.push((ts, ch.clone(), json!({"ch": ch, "msg": m})));
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.truncate(limit);
        out.into_iter().map(|(_, _, v)| v).collect()
    }

    /// 频道列表及统计（消息数、最新时间、最新一条文本摘要）。
    pub fn channels(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for ch in self.channel_names() {
            let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
            let log = self.ensure_loaded(&mut logs, &ch);
            let last = log.msgs.last().cloned().unwrap_or(Value::Null);
            out.push(json!({
                "channel": ch,
                "count": log.msgs.len(),
                "last_ts": msg_ts(&last),
                "last_text": msg_text(&last).chars().take(80).collect::<String>(),
            }));
        }
        out.sort_by(|a, b| b["last_ts"].as_u64().cmp(&a["last_ts"].as_u64()));
        out
    }

    /// 全库统计。
    pub fn stats(&self) -> Value {
        let chs = self.channels();
        let total: u64 = chs.iter().filter_map(|c| c["count"].as_u64()).sum();
        json!({
            "channels": chs.len(),
            "messages": total,
            "dir": self.dir.to_string_lossy(),
            "max_keep_per_channel": MAX_KEEP_PER_CHANNEL,
        })
    }

    /// 记录频道名索引（追加到 channels.json），便于重启后列出"空频道"。
    pub fn touch_channel(&self, channel: &str) {
        self.remember_channel(channel);
    }
}

/// 提取消息的可搜索文本：text + 附件文件名。
pub fn msg_text(msg: &Value) -> String {
    let mut s = msg.get("text").and_then(Value::as_str).unwrap_or("").to_string();
    if let Some(arr) = msg.get("attachments").and_then(Value::as_array) {
        for a in arr {
            if let Some(n) = a.get("name").and_then(Value::as_str) {
                s.push(' ');
                s.push_str(n);
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sd-msgstore-{tag}-{}", crate::util::random_hex(6)));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    #[test]
    fn append_dedup_query_persist() {
        let dir = tmp_dir("a");
        let st = MsgStore::open(&dir);
        let m1 = json!({"id":"m1","ts_ms":1000,"from":"alice","text":"你好 星尘"});
        let m2 = json!({"id":"m2","ts_ms":2000,"from":"bob","text":"hello world"});
        assert!(st.append("大厅", &m1));
        assert!(!st.append("大厅", &m1.clone()), "同 id 去重");
        assert!(st.append("大厅", &m2));
        assert_eq!(st.query("大厅", 10, None, None).len(), 2);
        assert_eq!(st.query("大厅", 10, None, Some("星尘")).len(), 1);
        assert_eq!(st.query("大厅", 10, Some(2000), None).len(), 1);
        // 重新打开后从磁盘恢复
        let st2 = MsgStore::open(&dir);
        assert_eq!(st2.load_all(), 1);
        assert_eq!(st2.query("大厅", 10, None, None).len(), 2);
        assert_eq!(st2.search("hello", 10).len(), 1);
        assert_eq!(st2.since(1500, 10).len(), 1);
        assert!(st2.delete("大厅", "m1"));
        assert_eq!(st2.query("大厅", 10, None, None).len(), 1);
        assert_eq!(st2.clear("大厅"), 1);
        assert_eq!(st2.query("大厅", 10, None, None).len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_key_without_id() {
        let dir = tmp_dir("b");
        let st = MsgStore::open(&dir);
        let a = json!({"ts_ms":5,"from":"x","text":"hi"});
        assert!(st.append("c", &a));
        assert!(!st.append("c", &a));
        let b = json!({"ts_ms":6,"from":"x","text":"hi"});
        assert!(st.append("c", &b));
        let _ = std::fs::remove_dir_all(&dir);
    }
}