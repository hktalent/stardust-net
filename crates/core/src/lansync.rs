//! 同网络直连同步（LAN Sync · 非 P2P）。
//!
//! 场景：本机某个目录 ⇄ 家里 NAS / 局域网内另一台电脑上的目录，**不走 P2P / gossip / 公共 relay**，
//! 直接在可信局域网内用 HTTP/1.1（token 鉴权）完成双向同步与备份。
//!
//! 两种用法：
//! - NAS / 被连接一方：`stardust lansync serve --dir <目录> --listen 0.0.0.0:9791 --token <口令>`
//! - 本机：`stardust lansync sync --dir <本地目录> --peer http://<NAS-IP>:9791 --token <口令> [--delete] [--watch 30]`
//!
//! 特性：
//! - 双向同步：本地独有→上传；对方独有→下载；两边都有且内容不同→按修改时间新者胜（旧内容先归档）；
//! - 删除同步（`--delete`，默认关闭）：仅当文件内容与上次同步记录一致时，才把一侧的删除传播到另一侧
//!   （删除不是物理删除：服务端移到 `.stardust-lan/trash/<ts>/`，本机移到 `.stardust-lan/trash/<ts>/`）；
//! - 版本快照：覆盖/删除前自动归档到 `.stardust-lan/versions/<ts>/<相对路径>`（服务端保留最近 30 批）；
//! - 完整性：BLAKE3 逐文件校验（PUT 带 `X-Stardust-Hash`，服务端落盘前校验；下载后本地校验）；
//! - 安全：token 常量时间比较；拒绝绝对路径、`..`、反斜杠、控制字符与 `.stardust-lan` 保留目录；
//!   PUT 先写 `.stardust-lan/tmp` 临时文件，校验通过后原子 rename；符号链接/设备文件不参与同步；
//! - 增量：本机缓存上次的文件大小 + mtime + hash，未变化的文件不重复计算哈希；
//! - `--dry-run` 只打印计划不落盘；`--watch <秒>` 周期性同步；`--mode both|push|pull`（push=本机为准只上传，
//!   pull=NAS 为准只下载）。
//!
//! 协议（仅明文 HTTP，面向可信内网；跨公网请走 VPN / 内网穿透隧道 / 反向代理）：
//! - `GET  /v1/info`
//! - `GET  /v1/manifest` → `{ok, entries:[{path,size,mtime_ms,hash,mode}]}`
//! - `GET  /v1/file?path=<urlencoded>` → 文件字节（`X-Stardust-Hash / Mtime-Ms / Mode`）
//! - `PUT  /v1/file?path=..&mtime_ms=..&mode=..`（`X-Stardust-Hash`，原始字节体）
//! - `POST /v1/delete?path=..`
//!
//! 实现只用 tokio TCP + 手写极简 HTTP/1.1，不引入额外依赖。

use crate::config::save_json;
use crate::util::{now_ms, random_hex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::{TcpListener, TcpStream};

const META_DIR: &str = ".stardust-lan";
const PROTO_VERSION: u32 = 1;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_JSON_BYTES: usize = 512 * 1024 * 1024;
const DEFAULT_MAX_FILE_BYTES: u64 = 16 * 1024 * 1024 * 1024; // 16 GiB
const KEEP_VERSION_BATCHES: usize = 30;
const TMP_PREFIX: &str = ".stardust-lan-tmp-";

// ---------------------------------------------------------------------------
// 数据模型
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    pub mtime_ms: i64,
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub mode: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StateFile {
    #[serde(default)]
    size: u64,
    #[serde(default)]
    mtime_ms: i64,
    #[serde(default)]
    hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SyncState {
    #[serde(default)]
    peer: String,
    #[serde(default)]
    last_sync_ms: u64,
    #[serde(default)]
    files: BTreeMap<String, StateFile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    Both,
    Push,
    Pull,
}

impl SyncMode {
    fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "both" | "two-way" | "dual" => Ok(SyncMode::Both),
            "push" | "send" | "upload" | "send-only" => Ok(SyncMode::Push),
            "pull" | "receive" | "download" | "receive-only" => Ok(SyncMode::Pull),
            other => Err(format!("未知同步模式 {other}（可选 both | push | pull）")),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncReport {
    pub peer: String,
    pub mode: String,
    pub dry_run: bool,
    pub uploaded: usize,
    pub downloaded: usize,
    pub deleted_remote: usize,
    pub deleted_local: usize,
    pub conflicts: usize,
    pub unchanged: usize,
    pub skipped: usize,
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub errors: Vec<String>,
    pub elapsed_ms: u64,
}

// ---------------------------------------------------------------------------
// 路径与编码校验
// ---------------------------------------------------------------------------

/// 校验同步相对路径：禁止绝对路径、`..`、反斜杠、控制字符、空段与保留元数据目录。
pub fn valid_rel(rel: &str) -> Result<(), String> {
    if rel.is_empty() || rel.len() > 4096 {
        return Err("路径为空或过长".into());
    }
    if rel.starts_with('/') || rel.contains('\\') {
        return Err(format!("非法路径（绝对路径或反斜杠）: {rel}"));
    }
    if rel.chars().any(|c| c.is_control()) {
        return Err("路径包含控制字符".into());
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("非法路径段: {rel}"));
        }
        if seg == META_DIR || seg.starts_with(TMP_PREFIX) {
            return Err(format!("路径使用保留名称: {rel}"));
        }
    }
    Ok(())
}

fn safe_join(root: &Path, rel: &str) -> Result<PathBuf, String> {
    valid_rel(rel)?;
    let mut p = root.to_path_buf();
    for seg in rel.split('/') {
        p.push(seg);
    }
    Ok(p)
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.as_bytes() {
        let ok = b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~');
        if ok {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn percent_decode(s: &str) -> Result<String, String> {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err("百分号编码不完整".into());
                }
                let h = |c: u8| -> Option<u8> {
                    match c {
                        b'0'..=b'9' => Some(c - b'0'),
                        b'a'..=b'f' => Some(c - b'a' + 10),
                        b'A'..=b'F' => Some(c - b'A' + 10),
                        _ => None,
                    }
                };
                let (Some(a), Some(b)) = (h(bytes[i + 1]), h(bytes[i + 2])) else {
                    return Err("百分号编码非法".into());
                };
                out.push(a * 16 + b);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "路径不是合法 UTF-8".into())
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if let (Ok(k), Ok(v)) = (percent_decode(k), percent_decode(v)) {
            m.insert(k, v);
        }
    }
    m
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn validate_token(t: &str) -> Result<(), String> {
    if t.len() < 8 {
        return Err("同步口令（--token）至少 8 个字符".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 本地扫描 / 哈希缓存（阻塞部分，放 spawn_blocking）
// ---------------------------------------------------------------------------

fn should_skip_name(name: &str) -> bool {
    if name == META_DIR || name.starts_with(TMP_PREFIX) || name.starts_with(".stardust-lan") {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    matches!(lower.as_str(), ".ds_store" | "thumbs.db" | "desktop.ini")
}

fn mtime_ms_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn mode_of(meta: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.mode() & 0o7777) as u32
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

fn hash_file_blake3(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().to_hex().to_string())
}

fn walk_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let name_s = name.to_string_lossy().to_string();
        if should_skip_name(&name_s) {
            continue;
        }
        let p = ent.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue; // 不跟随符号链接，避免把目录外内容同步出去或绕过根目录
        }
        if meta.is_dir() {
            walk_files(root, &p, out);
        } else if meta.is_file() {
            out.push(p);
        }
    }
}

fn rel_of(root: &Path, p: &Path) -> Option<String> {
    let rel = p.strip_prefix(root).ok()?;
    let segs: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
    if segs.is_empty() {
        None
    } else {
        Some(segs.join("/"))
    }
}

fn scan_blocking(root: &Path, cache: &BTreeMap<String, StateFile>) -> (Vec<Entry>, BTreeMap<String, StateFile>, Vec<String>) {
    let mut files = Vec::new();
    walk_files(root, root, &mut files);
    let mut entries = Vec::new();
    let mut new_cache: BTreeMap<String, StateFile> = BTreeMap::new();
    let mut errors = Vec::new();
    for p in files {
        let Some(rel) = rel_of(root, &p) else {
            continue;
        };
        if valid_rel(&rel).is_err() {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        let size = meta.len();
        let mtime = mtime_ms_of(&meta);
        let hit = cache.get(&rel).filter(|c| c.size == size && c.mtime_ms == mtime && !c.hash.is_empty());
        let hash = if let Some(c) = hit {
            c.hash.clone()
        } else {
            match hash_file_blake3(&p) {
                Ok(h) => h,
                Err(e) => {
                    errors.push(format!("{rel}: {e}"));
                    continue;
                }
            }
        };
        new_cache.insert(rel.clone(), StateFile { size, mtime_ms: mtime, hash: hash.clone() });
        entries.push(Entry { path: rel, size, mtime_ms: mtime, hash, mode: mode_of(&meta) });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    (entries, new_cache, errors)
}

fn meta_dir(root: &Path) -> PathBuf {
    root.join(META_DIR)
}

fn cache_path(root: &Path) -> PathBuf {
    meta_dir(root).join("index-cache.json")
}

fn load_cache(path: &Path) -> BTreeMap<String, StateFile> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_cache(path: &Path, cache: &BTreeMap<String, StateFile>) {
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if let Ok(s) = serde_json::to_string(cache) {
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

/// 覆盖/删除前归档旧文件到 `.stardust-lan/versions/<ts>/<rel>`（保留最近 `KEEP_VERSION_BATCHES` 批）。
fn archive_existing(root: &Path, rel: &str, abs: &Path, batch: u128) -> std::io::Result<bool> {
    if !abs.is_file() {
        return Ok(false);
    }
    let dst = meta_dir(root).join("versions").join(batch.to_string()).join(rel);
    if let Some(p) = dst.parent() {
        std::fs::create_dir_all(p)?;
    }
    if std::fs::rename(abs, &dst).is_err() {
        std::fs::copy(abs, &dst)?;
        let _ = std::fs::remove_file(abs);
    }
    // 只保留最近 N 批（按目录名时间戳排序）
    let vdir = meta_dir(root).join("versions");
    if let Ok(rd) = std::fs::read_dir(&vdir) {
        let mut names: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        names.sort();
        if names.len() > KEEP_VERSION_BATCHES {
            for n in &names[..names.len() - KEEP_VERSION_BATCHES] {
                let _ = std::fs::remove_dir_all(vdir.join(n));
            }
        }
    }
    Ok(true)
}

fn set_file_meta(abs: &Path, mtime_ms: i64, mode: u32) {
    if mtime_ms > 0 {
        let t = UNIX_EPOCH + Duration::from_millis(mtime_ms as u64);
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(abs) {
            let _ = f.set_times(std::fs::FileTimes::new().set_modified(t));
        }
    }
    #[cfg(unix)]
    if mode != 0 {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(abs, std::fs::Permissions::from_mode(mode & 0o7777));
    }
    #[cfg(not(unix))]
    let _ = mode;
}

// ---------------------------------------------------------------------------
// 服务端（NAS 侧）：`lansync serve`
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ServerShared {
    /// 最近一次同步客户端上报的进度快照
    progress: Mutex<Option<Value>>,
    /// 最近一次目录扫描统计（文件数/字节数/时间）
    manifest_stats: Mutex<Option<Value>>,
}

pub struct ServeConfig {
    pub root: PathBuf,
    pub token: String,
    pub name: String,
    pub read_only: bool,
    pub max_file_bytes: u64,
    shared: Arc<ServerShared>,
}

impl ServeConfig {
    pub fn new(root: PathBuf, token: String, name: Option<String>, read_only: bool) -> Self {
        let name = name.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "stardust-lansync".into())
        });
        ServeConfig { root, token, name, read_only, max_file_bytes: DEFAULT_MAX_FILE_BYTES, shared: Arc::new(ServerShared::default()) }
    }
}

const DASHBOARD_HTML: &str = include_str!("lansync_dashboard.html");

/// 运行服务端直到进程退出。
pub async fn run_serve(root: PathBuf, listen: String, token: Option<String>, name: Option<String>, read_only: bool) -> anyhow::Result<()> {
    std::fs::create_dir_all(&root).map_err(|e| anyhow::anyhow!("创建目录 {} 失败: {e}", root.display()))?;
    let token = match token {
        Some(t) => {
            if let Err(e) = validate_token(&t) {
                anyhow::bail!(e);
            }
            t
        }
        None => std::env::var("STARDUST_LANSYNC_TOKEN").ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| format!("ls-{}", random_hex(16))),
    };
    if let Err(e) = validate_token(&token) {
        anyhow::bail!(e);
    }
    let cfg = Arc::new(ServeConfig::new(root.clone(), token.clone(), name, read_only));
    let listener = TcpListener::bind(&listen).await.map_err(|e| anyhow::anyhow!("监听 {listen} 失败: {e}"))?;
    let addr = listener.local_addr()?;
    println!("星尘之网 · 同网络直连同步服务（LAN Sync，非 P2P）已启动");
    println!("  同步目录: {}", root.display());
    println!("  监听地址: {addr}");
    println!("  访问口令: {token}");
    println!("  {}", if read_only { "模式: 只读（只允许下载，拒绝上传/删除）" } else { "模式: 可读写（支持双向同步）" });
    println!("  状态面板: http://<本机IP>:{}/?token={token}", addr.port());
    println!("  本机同步命令示例:");
    println!("    stardust lansync sync --dir <本地目录> --peer http://<本机IP>:{}/ --token {token}", addr.port());
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                crate::log_line("warn", &format!("lansync accept 失败: {e}"));
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let cfg = cfg.clone();
        tokio::spawn(async move {
            let _ = handle_server_conn(stream, cfg, peer.to_string()).await;
        });
    }
}

/// 测试用：在已有 listener 上运行服务端，`shutdown` 触发后退出。
pub async fn serve_until(listener: TcpListener, cfg: Arc<ServeConfig>, mut shutdown: tokio::sync::oneshot::Receiver<()>) {
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            r = listener.accept() => {
                match r {
                    Ok((stream, peer)) => {
                        let cfg = cfg.clone();
                        tokio::spawn(async move {
                            let _ = handle_server_conn(stream, cfg, peer.to_string()).await;
                        });
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        }
    }
}

struct ReqHead {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    content_length: u64,
}

async fn read_head<R: AsyncBufReadExt + Unpin>(rd: &mut R) -> Result<Option<ReqHead>, String> {
    let mut total = 0usize;
    let mut first = String::new();
    match rd.read_line(&mut first).await {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(e) => return Err(format!("读取请求行失败: {e}")),
    }
    total += first.len();
    if total > MAX_HEADER_BYTES {
        return Err("请求头过大".into());
    }
    let first = first.trim_end_matches(['\r', '\n']);
    let mut it = first.split(' ');
    let method = it.next().unwrap_or("").to_ascii_uppercase();
    let target = it.next().unwrap_or("");
    if method.is_empty() || target.is_empty() {
        return Err("请求行格式错误".into());
    }
    let (path_raw, query) = match target.split_once('?') {
        Some((p, q)) => (p, q.to_string()),
        None => (target, String::new()),
    };
    let path = percent_decode(path_raw)?;
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let n = rd.read_line(&mut line).await.map_err(|e| format!("读取请求头失败: {e}"))?;
        if n == 0 {
            break;
        }
        total += n;
        if total > MAX_HEADER_BYTES {
            return Err("请求头过大".into());
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_length = headers.get("content-length").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    Ok(Some(ReqHead { method, path, query, headers, content_length }))
}

async fn send_json<W: AsyncWriteExt + Unpin>(wr: &mut W, status: u16, body: &Value) -> std::io::Result<()> {
    let data = body.to_string();
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        411 => "Length Required",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        data.len()
    );
    wr.write_all(head.as_bytes()).await?;
    wr.write_all(data.as_bytes()).await?;
    wr.flush().await
}

async fn send_html<W: AsyncWriteExt + Unpin>(wr: &mut W, html: &str) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        html.len()
    );
    wr.write_all(head.as_bytes()).await?;
    wr.write_all(html.as_bytes()).await?;
    wr.flush().await
}

async fn read_body<R: AsyncReadExt + Unpin>(rd: &mut R, len: u64, max: u64) -> Result<Vec<u8>, String> {
    if len > max {
        return Err(format!("请求体过大（{len} 字节）"));
    }
    let mut buf = vec![0u8; len as usize];
    rd.read_exact(&mut buf).await.map_err(|e| format!("读取请求体失败: {e}"))?;
    Ok(buf)
}

async fn handle_server_conn(mut stream: TcpStream, cfg: Arc<ServeConfig>, _peer: String) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let (r, mut w) = stream.into_split();
    let mut rd = BufReader::new(r);
    let head = match read_head(&mut rd).await {
        Ok(Some(h)) => h,
        Ok(None) => return Ok(()),
        Err(e) => {
            let _ = send_json(&mut w, 400, &json!({"ok": false, "error": e})).await;
            return Ok(());
        }
    };
    // 鉴权：所有 /v1/* 接口都需要令牌；状态面板 HTML 本身不含数据，可公开访问（页面内数据接口仍需令牌）
    if head.path.starts_with("/v1/") {
        let tok = head.headers.get("x-stardust-token").map(String::as_str).unwrap_or("");
        if !ct_eq(tok, &cfg.token) {
            let _ = send_json(&mut w, 401, &json!({"ok": false, "error": "同步口令错误或缺失"})).await;
            return Ok(());
        }
    }
    let q = parse_query(&head.query);
    match (head.method.as_str(), head.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            let _ = send_html(&mut w, DASHBOARD_HTML).await;
        }
        ("GET", "/v1/status") => {
            let manifest = cfg.shared.manifest_stats.lock().ok().and_then(|g| g.clone());
            let progress = cfg.shared.progress.lock().ok().and_then(|g| g.clone());
            let _ = send_json(&mut w, 200, &json!({
                "ok": true, "service": "stardust-lansync", "version": PROTO_VERSION,
                "name": cfg.name, "read_only": cfg.read_only, "server_time_ms": now_ms(),
                "manifest": manifest, "progress": progress,
            })).await;
        }
        ("POST", "/v1/report") => {
            let parsed = match read_body(&mut rd, head.content_length, 4 * 1024 * 1024).await {
                Ok(b) => serde_json::from_slice::<Value>(&b).ok(),
                Err(e) => {
                    let _ = send_json(&mut w, 400, &json!({"ok": false, "error": e})).await;
                    return Ok(());
                }
            };
            match parsed {
                Some(mut v) if v.is_object() => {
                    v["received_ms"] = json!(now_ms());
                    if let Ok(mut g) = cfg.shared.progress.lock() { *g = Some(v); }
                    let _ = send_json(&mut w, 200, &json!({"ok": true})).await;
                }
                _ => { let _ = send_json(&mut w, 400, &json!({"ok": false, "error": "进度上报必须是 JSON 对象"})).await; }
            }
        }
        ("GET", "/v1/info") => {
            let root = cfg.root.clone();
            let cpath = cache_path(&root);
            let scanned = tokio::task::spawn_blocking(move || {
                let cache = load_cache(&cpath);
                let (entries, new_cache, _errs) = scan_blocking(&root, &cache);
                save_cache(&cpath, &new_cache);
                entries
            })
            .await
            .unwrap_or_default();
            let bytes: u64 = scanned.iter().map(|e| e.size).sum();
            if let Ok(mut g) = cfg.shared.manifest_stats.lock() {
                *g = Some(json!({"files": scanned.len(), "bytes": bytes, "updated_ms": now_ms()}));
            }
            let _ = send_json(&mut w, 200, &json!({
                "ok": true, "service": "stardust-lansync", "version": PROTO_VERSION,
                "name": cfg.name, "files": scanned.len(), "bytes": bytes,
                "read_only": cfg.read_only, "server_time_ms": now_ms(),
            }))
            .await;
        }
        ("GET", "/v1/manifest") => {
            let root = cfg.root.clone();
            let cpath = cache_path(&root);
            let (entries, errs) = tokio::task::spawn_blocking(move || {
                let cache = load_cache(&cpath);
                let (entries, new_cache, errs) = scan_blocking(&root, &cache);
                save_cache(&cpath, &new_cache);
                (entries, errs)
            })
            .await
            .unwrap_or_default();
            if let Ok(mut g) = cfg.shared.manifest_stats.lock() {
                *g = Some(json!({"files": entries.len(), "bytes": entries.iter().map(|e| e.size).sum::<u64>(), "updated_ms": now_ms()}));
            }
            let _ = send_json(&mut w, 200, &json!({"ok": true, "entries": entries, "errors": errs, "server_time_ms": now_ms()})).await;
        }
        ("GET", "/v1/file") => {
            let Some(rel) = q.get("path").cloned() else {
                let _ = send_json(&mut w, 400, &json!({"ok": false, "error": "缺少 path"})).await;
                return Ok(());
            };
            let abs = match safe_join(&cfg.root, &rel) {
                Ok(p) => p,
                Err(e) => {
                    let _ = send_json(&mut w, 400, &json!({"ok": false, "error": e})).await;
                    return Ok(());
                }
            };
            let meta = match tokio::fs::symlink_metadata(&abs).await {
                Ok(m) if m.is_file() => m,
                _ => {
                    let _ = send_json(&mut w, 404, &json!({"ok": false, "error": "文件不存在"})).await;
                    return Ok(());
                }
            };
            let mtime = mtime_ms_of(&meta);
            let mode = mode_of(&meta);
            let size = meta.len();
            let hash = tokio::task::spawn_blocking({
                let abs = abs.clone();
                move || hash_file_blake3(&abs).unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {size}\r\nX-Stardust-Hash: {hash}\r\nX-Stardust-Mtime-Ms: {mtime}\r\nX-Stardust-Mode: {mode}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
            );
            w.write_all(head.as_bytes()).await?;
            let mut f = tokio::fs::File::open(&abs).await?;
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                let n = f.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                w.write_all(&buf[..n]).await?;
            }
            let _ = w.flush().await;
        }
        ("PUT", "/v1/file") => {
            if cfg.read_only {
                let _ = send_json(&mut w, 403, &json!({"ok": false, "error": "服务端为只读模式，拒绝上传"})).await;
                return Ok(());
            }
            let Some(rel) = q.get("path").cloned() else {
                let _ = send_json(&mut w, 400, &json!({"ok": false, "error": "缺少 path"})).await;
                return Ok(());
            };
            let abs = match safe_join(&cfg.root, &rel) {
                Ok(p) => p,
                Err(e) => {
                    let _ = send_json(&mut w, 400, &json!({"ok": false, "error": e})).await;
                    return Ok(());
                }
            };
            if head.headers.get("transfer-encoding").map(|v| v.to_ascii_lowercase().contains("chunked")).unwrap_or(false) {
                let _ = send_json(&mut w, 411, &json!({"ok": false, "error": "不支持 chunked，请提供 Content-Length"})).await;
                return Ok(());
            }
            if head.content_length > cfg.max_file_bytes {
                let _ = send_json(&mut w, 413, &json!({"ok": false, "error": format!("文件超过上限 {} 字节", cfg.max_file_bytes)})).await;
                return Ok(());
            }
            let mtime_ms: i64 = q.get("mtime_ms").and_then(|s| s.parse().ok()).unwrap_or(0);
            let mode: u32 = q.get("mode").and_then(|s| s.parse().ok()).unwrap_or(0o644);
            let expect_hash = head.headers.get("x-stardust-hash").cloned().unwrap_or_default();
            // 临时文件放在 .stardust-lan/tmp，保证与目标同文件系统可原子 rename
            let tmp_dir = meta_dir(&cfg.root).join("tmp");
            if let Err(e) = std::fs::create_dir_all(&tmp_dir) {
                let _ = send_json(&mut w, 500, &json!({"ok": false, "error": format!("创建临时目录失败: {e}")})).await;
                return Ok(());
            }
            let tmp = tmp_dir.join(random_hex(12));
            let mut f = match tokio::fs::File::create(&tmp).await {
                Ok(f) => f,
                Err(e) => {
                    let _ = send_json(&mut w, 500, &json!({"ok": false, "error": format!("创建临时文件失败: {e}")})).await;
                    return Ok(());
                }
            };
            let mut hasher = blake3::Hasher::new();
            let mut remaining = head.content_length;
            let mut buf = vec![0u8; 256 * 1024];
            let mut io_err: Option<String> = None;
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                match rd.read(&mut buf[..want]).await {
                    Ok(0) => {
                        io_err = Some("上传连接提前关闭".into());
                        break;
                    }
                    Ok(n) => {
                        if let Err(e) = f.write_all(&buf[..n]).await {
                            io_err = Some(format!("写入失败: {e}"));
                            break;
                        }
                        hasher.update(&buf[..n]);
                        remaining -= n as u64;
                    }
                    Err(e) => {
                        io_err = Some(format!("读取上传数据失败: {e}"));
                        break;
                    }
                }
            }
            let _ = f.sync_all().await;
            drop(f);
            if let Some(e) = io_err {
                let _ = tokio::fs::remove_file(&tmp).await;
                let _ = send_json(&mut w, 400, &json!({"ok": false, "error": e})).await;
                return Ok(());
            }
            let actual = hasher.finalize().to_hex().to_string();
            if !expect_hash.is_empty() && !ct_eq(&actual, &expect_hash) {
                let _ = tokio::fs::remove_file(&tmp).await;
                let _ = send_json(&mut w, 409, &json!({"ok": false, "error": "哈希校验失败（传输可能损坏）", "hash": actual})).await;
                return Ok(());
            }
            let root = cfg.root.clone();
            let abs2 = abs.clone();
            let rel2 = rel.clone();
            let tmp2 = tmp.clone();
            let res = tokio::task::spawn_blocking(move || -> Result<bool, String> {
                if let Some(p) = abs2.parent() {
                    std::fs::create_dir_all(p).map_err(|e| format!("创建目录失败: {e}"))?;
                }
                let batch = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                let archived = archive_existing(&root, &rel2, &abs2, batch).map_err(|e| format!("归档旧版本失败: {e}"))?;
                std::fs::rename(&tmp2, &abs2).map_err(|e| format!("落盘失败: {e}"))?;
                set_file_meta(&abs2, mtime_ms, mode);
                Ok(archived)
            })
            .await
            .unwrap_or_else(|e| Err(format!("任务失败: {e}")));
            match res {
                Ok(archived) => {
                    let _ = send_json(&mut w, 200, &json!({"ok": true, "path": rel, "size": head.content_length, "hash": actual, "archived": archived})).await;
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    let _ = send_json(&mut w, 500, &json!({"ok": false, "error": e})).await;
                }
            }
        }
        ("POST", "/v1/delete") => {
            if cfg.read_only {
                let _ = send_json(&mut w, 403, &json!({"ok": false, "error": "服务端为只读模式，拒绝删除"})).await;
                return Ok(());
            }
            let _ = read_body(&mut rd, head.content_length, 1024 * 1024).await;
            let Some(rel) = q.get("path").cloned() else {
                let _ = send_json(&mut w, 400, &json!({"ok": false, "error": "缺少 path"})).await;
                return Ok(());
            };
            let abs = match safe_join(&cfg.root, &rel) {
                Ok(p) => p,
                Err(e) => {
                    let _ = send_json(&mut w, 400, &json!({"ok": false, "error": e})).await;
                    return Ok(());
                }
            };
            let root = cfg.root.clone();
            let rel2 = rel.clone();
            let res = tokio::task::spawn_blocking(move || -> Result<bool, String> {
                let meta = std::fs::symlink_metadata(&abs).map_err(|e| format!("查看文件失败: {e}"))?;
                if !meta.is_file() {
                    return Ok(false);
                }
                let batch = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                let dst = meta_dir(&root).join("trash").join(batch.to_string()).join(&rel2);
                if let Some(p) = dst.parent() {
                    std::fs::create_dir_all(p).map_err(|e| format!("创建回收站目录失败: {e}"))?;
                }
                if std::fs::rename(&abs, &dst).is_err() {
                    std::fs::copy(&abs, &dst).map_err(|e| format!("移入回收站失败: {e}"))?;
                    let _ = std::fs::remove_file(&abs);
                }
                Ok(true)
            })
            .await
            .unwrap_or_else(|e| Err(format!("任务失败: {e}")));
            match res {
                Ok(deleted) => {
                    let _ = send_json(&mut w, 200, &json!({"ok": true, "path": rel, "deleted": deleted})).await;
                }
                Err(e) => {
                    // 文件不存在不算错误
                    if e.contains("No such file") || e.contains("os error 2") {
                        let _ = send_json(&mut w, 200, &json!({"ok": true, "path": rel, "deleted": false})).await;
                    } else {
                        let _ = send_json(&mut w, 500, &json!({"ok": false, "error": e})).await;
                    }
                }
            }
        }
        _ => {
            let _ = send_json(&mut w, 404, &json!({"ok": false, "error": "未知接口"})).await;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 客户端（本机）：HTTP/1.1 直连
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Peer {
    pub host: String,
    pub port: u16,
    pub base: String,
}

pub fn parse_peer(input: &str) -> Result<Peer, String> {
    let s = input.trim();
    let s = s.strip_prefix("http://").ok_or_else(|| "仅支持 http://（局域网直连；跨公网请走 VPN / 隧道 / 反代）".to_string())?;
    let s = s.trim_end_matches('/');
    if s.contains('/') {
        return Err("peer 只接受 http://主机:端口 形式（不支持路径前缀）".into());
    }
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p)) => {
            let port: u16 = p.parse().map_err(|_| format!("端口非法: {p}"))?;
            (h.to_string(), port)
        }
        None => (s.to_string(), 9791u16),
    };
    let host = host.trim_matches(['[', ']']).to_string();
    if host.is_empty() {
        return Err("peer 缺少主机名".into());
    }
    Ok(Peer { host: host.clone(), port, base: format!("http://{host}:{port}") })
}

enum ReqBody {
    None,
    Bytes(Vec<u8>),
    File { path: PathBuf, size: u64 },
}

async fn send_request(peer: &Peer, token: &str, method: &str, target: &str, headers: &[(&str, String)], body: ReqBody) -> Result<(u16, HashMap<String, String>, BufReader<OwnedReadHalf>), String> {
    let mut stream = TcpStream::connect((peer.host.as_str(), peer.port)).await.map_err(|e| format!("连接 {}:{} 失败: {e}", peer.host, peer.port))?;
    let _ = stream.set_nodelay(true);
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nX-Stardust-Token: {token}\r\n", peer.host, peer.port);
    match &body {
        ReqBody::None => {}
        ReqBody::Bytes(b) => head.push_str(&format!("Content-Length: {}\r\nContent-Type: application/json\r\n", b.len())),
        ReqBody::File { size, .. } => head.push_str(&format!("Content-Length: {size}\r\nContent-Type: application/octet-stream\r\n")),
    }
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.map_err(|e| format!("发送请求头失败: {e}"))?;
    match body {
        ReqBody::None => {}
        ReqBody::Bytes(b) => stream.write_all(&b).await.map_err(|e| format!("发送请求体失败: {e}"))?,
        ReqBody::File { path, .. } => {
            let mut f = tokio::fs::File::open(&path).await.map_err(|e| format!("打开本地文件失败: {e}"))?;
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                let n = f.read(&mut buf).await.map_err(|e| format!("读取本地文件失败: {e}"))?;
                if n == 0 {
                    break;
                }
                stream.write_all(&buf[..n]).await.map_err(|e| format!("发送文件内容失败: {e}"))?;
            }
        }
    }
    stream.flush().await.map_err(|e| format!("刷新连接失败: {e}"))?;
    let (r, _w) = stream.into_split();
    let mut rd = BufReader::new(r);
    let mut line = String::new();
    let n = rd.read_line(&mut line).await.map_err(|e| format!("读取响应失败: {e}"))?;
    if n == 0 {
        return Err("对方未返回响应（连接被关闭）".into());
    }
    let status = line.split_whitespace().nth(1).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    let mut resp_headers = HashMap::new();
    let mut total = n;
    loop {
        let mut l = String::new();
        let k = rd.read_line(&mut l).await.map_err(|e| format!("读取响应头失败: {e}"))?;
        if k == 0 {
            break;
        }
        total += k;
        if total > MAX_HEADER_BYTES {
            return Err("响应头过大".into());
        }
        let l = l.trim_end_matches(['\r', '\n']);
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            resp_headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok((status, resp_headers, rd))
}

async fn read_resp_json(rd: &mut BufReader<OwnedReadHalf>, headers: &HashMap<String, String>) -> Result<Value, String> {
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).ok_or("响应缺少 Content-Length")?;
    let buf = read_body(rd, len as u64, MAX_JSON_BYTES as u64).await?;
    serde_json::from_slice(&buf).map_err(|e| format!("响应 JSON 解析失败: {e}"))
}

async fn fetch_manifest(peer: &Peer, token: &str) -> Result<Vec<Entry>, String> {
    let (status, headers, mut rd) = send_request(peer, token, "GET", "/v1/manifest", &[], ReqBody::None).await?;
    let v = read_resp_json(&mut rd, &headers).await.unwrap_or_else(|e| json!({"ok": false, "error": e}));
    if status != 200 || v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(format!("获取对方清单失败（HTTP {status}）: {}", v.get("error").and_then(Value::as_str).unwrap_or("未知错误")));
    }
    let entries: Vec<Entry> = v.get("entries").cloned().and_then(|e| serde_json::from_value(e).ok()).unwrap_or_default();
    Ok(entries)
}

async fn upload_one(peer: &Peer, token: &str, root: &Path, e: &Entry) -> Result<u64, String> {
    let abs = safe_join(root, &e.path)?;
    let target = format!("/v1/file?path={}&mtime_ms={}&mode={}", percent_encode(&e.path), e.mtime_ms, e.mode);
    let headers = [("X-Stardust-Hash", e.hash.clone())];
    let (status, rh, mut rd) = send_request(peer, token, "PUT", &target, &headers, ReqBody::File { path: abs, size: e.size }).await?;
    let v = read_resp_json(&mut rd, &rh).await.unwrap_or_else(|_| json!({}));
    if status != 200 || v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(format!("{}: 上传失败（HTTP {status}）: {}", e.path, v.get("error").and_then(Value::as_str).unwrap_or("未知错误")));
    }
    Ok(e.size)
}

async fn download_one(peer: &Peer, token: &str, root: &Path, e: &Entry) -> Result<u64, String> {
    let abs = safe_join(root, &e.path)?;
    let target = format!("/v1/file?path={}", percent_encode(&e.path));
    let (status, rh, mut rd) = send_request(peer, token, "GET", &target, &[], ReqBody::None).await?;
    if status != 200 {
        let v = read_resp_json(&mut rd, &rh).await.unwrap_or_else(|_| json!({}));
        return Err(format!("{}: 下载失败（HTTP {status}）: {}", e.path, v.get("error").and_then(Value::as_str).unwrap_or("未知错误")));
    }
    let expected_hash = rh.get("x-stardust-hash").cloned().unwrap_or_default();
    if !expected_hash.is_empty() && !e.hash.is_empty() && !ct_eq(&expected_hash, &e.hash) {
        return Err(format!("{}: 对方文件哈希已变化，本次跳过", e.path));
    }
    let mtime_ms: i64 = rh.get("x-stardust-mtime-ms").and_then(|s| s.parse().ok()).unwrap_or(e.mtime_ms);
    let mode: u32 = rh.get("x-stardust-mode").and_then(|s| s.parse().ok()).unwrap_or(e.mode);
    let tmp_dir = meta_dir(root).join("tmp");
    std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建临时目录失败: {e}"))?;
    let tmp = tmp_dir.join(random_hex(12));
    let mut f = tokio::fs::File::create(&tmp).await.map_err(|e| format!("创建临时文件失败: {e}"))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    let res: Result<(), String> = async {
        loop {
            let n = rd.read(&mut buf).await.map_err(|e| format!("读取下载数据失败: {e}"))?;
            if n == 0 {
                break;
            }
            f.write_all(&buf[..n]).await.map_err(|e| format!("写入临时文件失败: {e}"))?;
            hasher.update(&buf[..n]);
            total += n as u64;
        }
        f.flush().await.map_err(|e| format!("刷新临时文件失败: {e}"))?;
        Ok(())
    }
    .await;
    drop(f);
    if let Err(err) = res {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(format!("{}: {err}", e.path));
    }
    if let Some(cl) = rh.get("content-length").and_then(|s| s.parse::<u64>().ok()) {
        if cl != total {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(format!("{}: 下载不完整（{total}/{cl} 字节）", e.path));
        }
    }
    let actual = hasher.finalize().to_hex().to_string();
    let want = if !e.hash.is_empty() { e.hash.clone() } else { expected_hash };
    if !want.is_empty() && !ct_eq(&actual, &want) {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(format!("{}: 下载后哈希校验失败", e.path));
    }
    let root2 = root.to_path_buf();
    let abs2 = abs.clone();
    let rel2 = e.path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        if let Some(p) = abs2.parent() {
            std::fs::create_dir_all(p).map_err(|e| format!("创建目录失败: {e}"))?;
        }
        let batch = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let _ = archive_existing(&root2, &rel2, &abs2, batch);
        std::fs::rename(&tmp, &abs2).map_err(|e| format!("落盘失败: {e}"))?;
        set_file_meta(&abs2, mtime_ms, mode);
        Ok(())
    })
    .await
    .map_err(|e| format!("任务失败: {e}"))??;
    Ok(total)
}

async fn delete_remote_one(peer: &Peer, token: &str, rel: &str) -> Result<(), String> {
    let target = format!("/v1/delete?path={}", percent_encode(rel));
    let (status, rh, mut rd) = send_request(peer, token, "POST", &target, &[], ReqBody::Bytes(b"{}".to_vec())).await?;
    let v = read_resp_json(&mut rd, &rh).await.unwrap_or_else(|_| json!({}));
    if status != 200 || v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(format!("{rel}: 远端删除失败（HTTP {status}）: {}", v.get("error").and_then(Value::as_str).unwrap_or("未知错误")));
    }
    Ok(())
}

fn delete_local_one(root: &Path, rel: &str) -> Result<(), String> {
    let abs = safe_join(root, rel)?;
    let meta = match std::fs::symlink_metadata(&abs) {
        Ok(m) => m,
        Err(_) => return Ok(()),
    };
    if !meta.is_file() {
        return Ok(());
    }
    let batch = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dst = meta_dir(root).join("trash").join(batch.to_string()).join(rel);
    if let Some(p) = dst.parent() {
        std::fs::create_dir_all(p).map_err(|e| format!("创建回收站目录失败: {e}"))?;
    }
    if std::fs::rename(&abs, &dst).is_err() {
        std::fs::copy(&abs, &dst).map_err(|e| format!("移入回收站失败: {e}"))?;
        let _ = std::fs::remove_file(&abs);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 同步计划与执行
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Action {
    Upload(Entry),
    Download(Entry),
    DeleteRemote(String),
    DeleteLocal(String),
}

/// 生成同步动作计划（纯函数，便于单测）。
fn plan_actions(
    local: &BTreeMap<String, Entry>,
    remote: &BTreeMap<String, Entry>,
    state: &BTreeMap<String, StateFile>,
    mode: SyncMode,
    delete: bool,
) -> (Vec<Action>, usize, usize) {
    let mut actions = Vec::new();
    let mut conflicts = 0usize;
    let mut unchanged = 0usize;
    let mut keys: Vec<String> = local.keys().chain(remote.keys()).cloned().collect();
    keys.sort();
    keys.dedup();
    for rel in keys {
        match (local.get(&rel), remote.get(&rel)) {
            (Some(l), Some(r)) => {
                if l.hash == r.hash {
                    unchanged += 1;
                    continue;
                }
                match mode {
                    SyncMode::Push => actions.push(Action::Upload(l.clone())),
                    SyncMode::Pull => actions.push(Action::Download(r.clone())),
                    SyncMode::Both => {
                        conflicts += 1;
                        if l.mtime_ms >= r.mtime_ms {
                            actions.push(Action::Upload(l.clone()));
                        } else {
                            actions.push(Action::Download(r.clone()));
                        }
                    }
                }
            }
            (Some(l), None) => {
                // 远端缺失：若本地内容与上次同步一致 → 是远端删除了它，按开关传播到本地；否则本地有新改动 → 上传
                let was_synced_same = state.get(&rel).map(|s| s.hash == l.hash).unwrap_or(false);
                match mode {
                    SyncMode::Pull => {
                        if delete && was_synced_same {
                            actions.push(Action::DeleteLocal(rel.clone()));
                        }
                    }
                    SyncMode::Push => actions.push(Action::Upload(l.clone())),
                    SyncMode::Both => {
                        if delete && was_synced_same {
                            actions.push(Action::DeleteLocal(rel.clone()));
                        } else {
                            actions.push(Action::Upload(l.clone()));
                        }
                    }
                }
            }
            (None, Some(r)) => {
                // 本地缺失：若远端内容与上次同步一致 → 是本机删除了它，按开关传播到远端；否则远端有新内容 → 下载
                let was_synced_same = state.get(&rel).map(|s| s.hash == r.hash).unwrap_or(false);
                match mode {
                    SyncMode::Push => {
                        if delete && was_synced_same {
                            actions.push(Action::DeleteRemote(rel.clone()));
                        }
                    }
                    SyncMode::Pull => actions.push(Action::Download(r.clone())),
                    SyncMode::Both => {
                        if delete && was_synced_same {
                            actions.push(Action::DeleteRemote(rel.clone()));
                        } else {
                            actions.push(Action::Download(r.clone()));
                        }
                    }
                }
            }
            (None, None) => {}
        }
    }
    (actions, conflicts, unchanged)
}

pub struct SyncOptions {
    pub root: PathBuf,
    pub peer: String,
    pub token: String,
    pub mode: SyncMode,
    pub delete: bool,
    pub dry_run: bool,
    pub concurrency: usize,
}

const PROGRESS_BLOCKS: usize = 2048;

fn mode_name(m: SyncMode) -> &'static str {
    match m {
        SyncMode::Both => "both",
        SyncMode::Push => "push",
        SyncMode::Pull => "pull",
    }
}

/// 同步进度（实时上报到 NAS 端状态面板）。
struct ProgressInner {
    run_id: String,
    phase: String,
    mode: String,
    started_ms: u64,
    started_instant: std::time::Instant,
    local_files: usize,
    local_bytes: u64,
    remote_files: usize,
    remote_bytes: u64,
    unchanged_files: usize,
    conflicts: usize,
    planned_transfer_files: usize,
    planned_transfer_bytes: u64,
    done_files: usize,
    done_bytes: u64,
    active_files: usize,
    errors: usize,
    deleted_remote: usize,
    deleted_local: usize,
    total_bytes: u64,
    synced_bytes: u64,
    blocks: Vec<u8>,
    ranges: HashMap<String, (usize, usize)>,
    finished: bool,
    error: Option<String>,
}

impl ProgressInner {
    fn new(mode: SyncMode) -> Self {
        ProgressInner {
            run_id: random_hex(8),
            phase: "starting".into(),
            mode: mode_name(mode).into(),
            started_ms: now_ms(),
            started_instant: std::time::Instant::now(),
            local_files: 0,
            local_bytes: 0,
            remote_files: 0,
            remote_bytes: 0,
            unchanged_files: 0,
            conflicts: 0,
            planned_transfer_files: 0,
            planned_transfer_bytes: 0,
            done_files: 0,
            done_bytes: 0,
            active_files: 0,
            errors: 0,
            deleted_remote: 0,
            deleted_local: 0,
            total_bytes: 0,
            synced_bytes: 0,
            blocks: Vec::new(),
            ranges: HashMap::new(),
            finished: false,
            error: None,
        }
    }

    fn set_phase(&mut self, p: &str) {
        self.phase = p.to_string();
    }

    fn set_layout(&mut self, layout: BlockLayout) {
        self.total_bytes = layout.total_bytes;
        self.synced_bytes = layout.synced_bytes;
        self.blocks = layout.blocks;
        self.ranges = layout.ranges;
    }

    fn begin(&mut self, path: &str) {
        self.active_files += 1;
        if let Some(&(a, b)) = self.ranges.get(path) {
            for i in a..b {
                if self.blocks.get(i) == Some(&0) {
                    self.blocks[i] = 2;
                }
            }
        }
    }

    fn finish_ok(&mut self, path: &str, bytes: u64) {
        self.active_files = self.active_files.saturating_sub(1);
        self.done_files += 1;
        self.done_bytes = self.done_bytes.saturating_add(bytes);
        if let Some(&(a, b)) = self.ranges.get(path) {
            for i in a..b {
                if let Some(v) = self.blocks.get_mut(i) {
                    if *v != 4 {
                        *v = 3;
                    }
                }
            }
        }
    }

    fn finish_err(&mut self, path: &str) {
        self.active_files = self.active_files.saturating_sub(1);
        self.errors += 1;
        if let Some(&(a, b)) = self.ranges.get(path) {
            for i in a..b {
                if let Some(v) = self.blocks.get_mut(i) {
                    *v = 4;
                }
            }
        }
    }

    fn snapshot(&self) -> Value {
        let transfer_percent = if self.planned_transfer_files == 0 {
            100.0
        } else if self.planned_transfer_bytes > 0 {
            (self.done_bytes as f64 * 100.0 / self.planned_transfer_bytes as f64).min(100.0)
        } else {
            (self.done_files as f64 * 100.0 / self.planned_transfer_files as f64).min(100.0)
        };
        let overall_percent = if self.total_bytes == 0 {
            100.0
        } else {
            (((self.synced_bytes.saturating_add(self.done_bytes)).min(self.total_bytes)) as f64 * 100.0 / self.total_bytes as f64).min(100.0)
        };
        let block_bytes = if self.blocks.is_empty() { 0 } else { self.total_bytes / self.blocks.len() as u64 };
        json!({
            "run_id": self.run_id, "service": "stardust-lansync", "phase": self.phase, "mode": self.mode,
            "started_ms": self.started_ms, "updated_ms": now_ms(),
            "elapsed_ms": self.started_instant.elapsed().as_millis() as u64,
            "finished": self.finished, "error": self.error,
            "local_files": self.local_files, "local_bytes": self.local_bytes,
            "remote_files": self.remote_files, "remote_bytes": self.remote_bytes,
            "unchanged_files": self.unchanged_files, "conflicts": self.conflicts,
            "planned_transfer_files": self.planned_transfer_files, "planned_transfer_bytes": self.planned_transfer_bytes,
            "done_files": self.done_files, "done_bytes": self.done_bytes,
            "active_files": self.active_files, "errors": self.errors,
            "deleted_remote": self.deleted_remote, "deleted_local": self.deleted_local,
            "total_bytes": self.total_bytes, "synced_bytes": self.synced_bytes,
            "overall_percent": overall_percent, "transfer_percent": transfer_percent,
            "block_count": self.blocks.len(), "block_bytes": block_bytes,
            "blocks": self.blocks,
        })
    }
}

struct BlockLayout {
    total_bytes: u64,
    synced_bytes: u64,
    blocks: Vec<u8>,
    ranges: HashMap<String, (usize, usize)>,
}

/// 把本次同步涉及的文件按字节顺序映射到固定数量的块（默认 2048 块）：
/// 0=待传输 1=已一致 2=传输中 3=已完成 4=失败。
fn build_block_layout(local: &BTreeMap<String, Entry>, upload_paths: &HashSet<String>, download_paths: &HashSet<String>, extra_downloads: &[Entry]) -> BlockLayout {
    let total_bytes: u64 = local.values().map(|e| e.size).sum::<u64>() + extra_downloads.iter().map(|e| e.size).sum::<u64>();
    let mut layout = BlockLayout { total_bytes, synced_bytes: 0, blocks: Vec::new(), ranges: HashMap::new() };
    if total_bytes == 0 {
        return layout;
    }
    let n = PROGRESS_BLOCKS as u64;
    layout.blocks = vec![0u8; PROGRESS_BLOCKS];
    let mut off: u64 = 0;
    let mut mark = |layout: &mut BlockLayout, path: &str, size: u64, off: &mut u64| {
        let start = *off;
        let end = start.saturating_add(size);
        *off = end;
        let b0 = (((start as u128 * n as u128) / total_bytes as u128) as usize).min(PROGRESS_BLOCKS - 1);
        let b1 = if size == 0 {
            b0 + 1
        } else {
            (((((end - 1) as u128) * n as u128) / total_bytes as u128) as usize + 1).min(PROGRESS_BLOCKS)
        };
        let b1 = b1.max(b0 + 1).min(PROGRESS_BLOCKS);
        layout.ranges.insert(path.to_string(), (b0, b1));
        if upload_paths.contains(path) || download_paths.contains(path) {
            for i in b0..b1 {
                layout.blocks[i] = 0;
            }
        } else {
            for i in b0..b1 {
                layout.blocks[i] = 1;
            }
            layout.synced_bytes = layout.synced_bytes.saturating_add(size);
        }
    };
    for (path, e) in local.iter() {
        mark(&mut layout, path, e.size, &mut off);
    }
    for e in extra_downloads {
        mark(&mut layout, &e.path, e.size, &mut off);
    }
    layout
}

async fn report_progress(peer: &Peer, token: &str, snap: &Value) -> Result<(), String> {
    let body = serde_json::to_vec(snap).map_err(|e| e.to_string())?;
    let (status, rh, mut rd) = send_request(peer, token, "POST", "/v1/report", &[], ReqBody::Bytes(body)).await?;
    let v = read_resp_json(&mut rd, &rh).await.unwrap_or_else(|_| json!({}));
    if status != 200 || v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(format!("HTTP {status}"));
    }
    Ok(())
}

fn spawn_reporter(tracker: Arc<Mutex<ProgressInner>>, peer: Peer, token: String) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(700));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let (snap, finished) = {
                let g = tracker.lock().unwrap();
                (g.snapshot(), g.finished)
            };
            let _ = tokio::time::timeout(Duration::from_millis(2500), report_progress(&peer, &token, &snap)).await;
            if finished {
                break;
            }
        }
    })
}

/// 执行一次同网络直连同步，返回报告（期间会尽力向对方上报实时进度，失败不影响同步）。
pub async fn sync_once(opts: &SyncOptions) -> Result<SyncReport, String> {
    let peer = parse_peer(&opts.peer)?;
    let tracker = Arc::new(Mutex::new(ProgressInner::new(opts.mode)));
    let reporter = spawn_reporter(tracker.clone(), peer.clone(), opts.token.clone());
    let res = sync_once_inner(opts, &peer, &tracker).await;
    {
        let mut t = tracker.lock().unwrap();
        match &res {
            Ok(_) => t.phase = "done".into(),
            Err(e) => {
                t.phase = "failed".into();
                t.error = Some(e.clone());
            }
        }
        t.finished = true;
    }
    let snap = tracker.lock().unwrap().snapshot();
    let _ = tokio::time::timeout(Duration::from_millis(2500), report_progress(&peer, &opts.token, &snap)).await;
    reporter.abort();
    res
}

async fn sync_once_inner(opts: &SyncOptions, peer: &Peer, tracker: &Arc<Mutex<ProgressInner>>) -> Result<SyncReport, String> {
    let started = std::time::Instant::now();
    std::fs::create_dir_all(&opts.root).map_err(|e| format!("创建本地目录失败: {e}"))?;
    std::fs::create_dir_all(meta_dir(&opts.root)).map_err(|e| format!("创建元数据目录失败: {e}"))?;
    let state_file = meta_dir(&opts.root).join("state.json");
    let mut state: SyncState = std::fs::read_to_string(&state_file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if state.peer != peer.base {
        state = SyncState { peer: peer.base.clone(), ..Default::default() };
    }
    let state_before: BTreeMap<String, StateFile> = state.files.clone();

    if let Ok(mut t) = tracker.lock() {
        t.set_phase("fetching_manifest");
    }
    // 远端清单
    let remote_entries = fetch_manifest(peer, &opts.token).await?;
    let mut remote: BTreeMap<String, Entry> = BTreeMap::new();
    for e in remote_entries {
        if valid_rel(&e.path).is_ok() {
            remote.insert(e.path.clone(), e);
        }
    }
    if let Ok(mut t) = tracker.lock() {
        t.remote_files = remote.len();
        t.remote_bytes = remote.values().map(|e| e.size).sum();
        t.set_phase("scanning_local");
    }
    // 本地清单（复用哈希缓存）
    let root = opts.root.clone();
    let cache = state_before.clone();
    let (local_entries, new_cache, scan_errs) = tokio::task::spawn_blocking(move || scan_blocking(&root, &cache))
        .await
        .map_err(|e| format!("扫描本地目录失败: {e}"))?;
    let local: BTreeMap<String, Entry> = local_entries.into_iter().map(|e| (e.path.clone(), e)).collect();
    if let Ok(mut t) = tracker.lock() {
        t.local_files = local.len();
        t.local_bytes = local.values().map(|e| e.size).sum();
        t.set_phase("planning");
    }

    let (actions, conflicts, unchanged) = plan_actions(&local, &remote, &state_before, opts.mode, opts.delete);
    let mut report = SyncReport {
        peer: peer.base.clone(),
        mode: mode_name(opts.mode).into(),
        dry_run: opts.dry_run,
        conflicts,
        unchanged,
        errors: scan_errs,
        ..Default::default()
    };

    let mut uploads: Vec<Entry> = Vec::new();
    let mut downloads: Vec<Entry> = Vec::new();
    let mut del_remote: Vec<String> = Vec::new();
    let mut del_local: Vec<String> = Vec::new();
    for a in actions {
        match a {
            Action::Upload(e) => uploads.push(e),
            Action::Download(e) => downloads.push(e),
            Action::DeleteRemote(r) => del_remote.push(r),
            Action::DeleteLocal(r) => del_local.push(r),
        }
    }
    let upload_paths: HashSet<String> = uploads.iter().map(|e| e.path.clone()).collect();
    let download_paths: HashSet<String> = downloads.iter().map(|e| e.path.clone()).collect();
    let mut extra_dl: Vec<Entry> = downloads.iter().filter(|e| !local.contains_key(&e.path)).cloned().collect();
    extra_dl.sort_by(|a, b| a.path.cmp(&b.path));
    let layout = build_block_layout(&local, &upload_paths, &download_paths, &extra_dl);
    let planned_bytes: u64 = uploads.iter().map(|e| e.size).sum::<u64>() + downloads.iter().map(|e| e.size).sum::<u64>();
    if let Ok(mut t) = tracker.lock() {
        t.conflicts = conflicts;
        t.unchanged_files = unchanged;
        t.planned_transfer_files = uploads.len() + downloads.len();
        t.planned_transfer_bytes = planned_bytes;
        t.set_layout(layout);
    }

    if opts.dry_run {
        report.uploaded = uploads.len();
        report.downloaded = downloads.len();
        report.deleted_remote = del_remote.len();
        report.deleted_local = del_local.len();
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        return Ok(report);
    }

    let conc = opts.concurrency.clamp(1, 32);
    let mut state_next = state_before.clone();

    // 上传（并发受限；实时更新块状态）
    if !uploads.is_empty() {
        if let Ok(mut t) = tracker.lock() {
            t.set_phase("uploading");
        }
    }
    let up_results: Vec<Result<(String, u64), String>> = {
        use futures::StreamExt;
        let root = opts.root.clone();
        let token = opts.token.clone();
        let peer2 = peer.clone();
        futures::stream::iter(uploads.into_iter().map(move |e| {
            let root = root.clone();
            let token = token.clone();
            let peer2 = peer2.clone();
            let tracker = tracker.clone();
            async move {
                if let Ok(mut t) = tracker.lock() {
                    t.begin(&e.path);
                }
                let res = upload_one(&peer2, &token, &root, &e).await;
                match &res {
                    Ok(n) => {
                        if let Ok(mut t) = tracker.lock() {
                            t.finish_ok(&e.path, *n);
                        }
                    }
                    Err(_) => {
                        if let Ok(mut t) = tracker.lock() {
                            t.finish_err(&e.path);
                        }
                    }
                }
                match res {
                    Ok(n) => Ok((e.path.clone(), n)),
                    Err(err) => Err(err),
                }
            }
        }))
        .buffer_unordered(conc)
        .collect()
        .await
    };
    for r in up_results {
        match r {
            Ok((path, n)) => {
                report.uploaded += 1;
                report.bytes_up += n;
                if let Some(e) = local.get(&path) {
                    state_next.insert(path.clone(), StateFile { size: e.size, mtime_ms: e.mtime_ms, hash: e.hash.clone() });
                }
            }
            Err(e) => report.errors.push(e),
        }
    }

    // 下载（并发受限）
    if !downloads.is_empty() {
        if let Ok(mut t) = tracker.lock() {
            t.set_phase("downloading");
        }
    }
    let down_results: Vec<Result<(String, u64, Entry), String>> = {
        use futures::StreamExt;
        let root = opts.root.clone();
        let token = opts.token.clone();
        let peer2 = peer.clone();
        futures::stream::iter(downloads.into_iter().map(move |e| {
            let root = root.clone();
            let token = token.clone();
            let peer2 = peer2.clone();
            let tracker = tracker.clone();
            async move {
                if let Ok(mut t) = tracker.lock() {
                    t.begin(&e.path);
                }
                let res = download_one(&peer2, &token, &root, &e).await;
                match &res {
                    Ok(n) => {
                        if let Ok(mut t) = tracker.lock() {
                            t.finish_ok(&e.path, *n);
                        }
                    }
                    Err(_) => {
                        if let Ok(mut t) = tracker.lock() {
                            t.finish_err(&e.path);
                        }
                    }
                }
                match res {
                    Ok(n) => Ok((e.path.clone(), n, e.clone())),
                    Err(err) => Err(err),
                }
            }
        }))
        .buffer_unordered(conc)
        .collect()
        .await
    };
    for r in down_results {
        match r {
            Ok((path, n, e)) => {
                report.downloaded += 1;
                report.bytes_down += n;
                state_next.insert(path, StateFile { size: e.size, mtime_ms: e.mtime_ms, hash: e.hash.clone() });
            }
            Err(e) => report.errors.push(e),
        }
    }

    if !del_remote.is_empty() || !del_local.is_empty() {
        if let Ok(mut t) = tracker.lock() {
            t.set_phase("deleting");
        }
    }

    // 远端删除
    for rel in del_remote {
        match delete_remote_one(peer, &opts.token, &rel).await {
            Ok(()) => {
                report.deleted_remote += 1;
                state_next.remove(&rel);
                if let Ok(mut t) = tracker.lock() {
                    t.deleted_remote = report.deleted_remote;
                }
            }
            Err(e) => report.errors.push(e),
        }
    }
    // 本地删除（移入本地回收站）
    for rel in del_local {
        match delete_local_one(&opts.root, &rel) {
            Ok(()) => {
                report.deleted_local += 1;
                state_next.remove(&rel);
                if let Ok(mut t) = tracker.lock() {
                    t.deleted_local = report.deleted_local;
                }
            }
            Err(e) => report.errors.push(format!("{rel}: {e}")),
        }
    }

    if let Ok(mut t) = tracker.lock() {
        t.set_phase("saving_state");
    }
    // 合并未变化文件的缓存（保留未参与本次动作的条目，缓存新扫描结果）
    let mut merged: BTreeMap<String, StateFile> = BTreeMap::new();
    for (k, v) in &state_next {
        merged.insert(k.clone(), v.clone());
    }
    for (k, v) in &new_cache {
        // 只有在本地文件与远端最终状态一致时才记入（简单起见：本地扫描到的都记，删除动作已清理）
        if local.contains_key(k) {
            merged.insert(k.clone(), v.clone());
        }
    }
    state.files = merged;
    state.peer = peer.base.clone();
    state.last_sync_ms = now_ms();
    save_json(&state_file, &state).map_err(|e| format!("保存同步状态失败: {e}"))?;
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

// ---------------------------------------------------------------------------
// CLI 入口
// ---------------------------------------------------------------------------

pub async fn serve_cli(root: PathBuf, listen: String, token: Option<String>, name: Option<String>, read_only: bool) -> anyhow::Result<()> {
    run_serve(root, listen, token, name, read_only).await
}

pub async fn sync_cli(
    root: PathBuf,
    peer: String,
    token: String,
    mode: String,
    delete: bool,
    dry_run: bool,
    watch: u64,
    json_out: bool,
    concurrency: usize,
) -> anyhow::Result<i32> {
    let mode = SyncMode::parse(&mode).map_err(|e| anyhow::anyhow!(e))?;
    let token = if token.trim().is_empty() { std::env::var("STARDUST_LANSYNC_TOKEN").unwrap_or_default() } else { token };
    if let Err(e) = validate_token(&token) {
        anyhow::bail!(e);
    }
    let opts = SyncOptions { root, peer, token, mode, delete, dry_run, concurrency: concurrency.max(1) };
    let mut code = 0;
    loop {
        match sync_once(&opts).await {
            Ok(rep) => {
                if json_out {
                    println!("{}", serde_json::to_string(&rep).unwrap_or_default());
                } else {
                    let tag = if rep.dry_run { "（演练，不落盘）" } else { "" };
                    println!(
                        "同步完成{tag}: 上传 {} ({} 字节) / 下载 {} ({} 字节) / 远端删除 {} / 本地删除 {} / 冲突 {} / 未变化 {} / 跳过 {} / 耗时 {}ms",
                        rep.uploaded, rep.bytes_up, rep.downloaded, rep.bytes_down, rep.deleted_remote, rep.deleted_local, rep.conflicts, rep.unchanged, rep.skipped, rep.elapsed_ms
                    );
                    for e in rep.errors.iter().take(20) {
                        println!("  ! {e}");
                    }
                    if rep.errors.len() > 20 {
                        println!("  …… 还有 {} 条错误", rep.errors.len() - 20);
                    }
                }
                if rep.errors.is_empty() {
                    code = 0;
                } else if rep.uploaded + rep.downloaded + rep.deleted_remote + rep.deleted_local == 0 {
                    code = 1;
                }
            }
            Err(e) => {
                if json_out {
                    println!("{}", json!({"ok": false, "error": e}));
                } else {
                    eprintln!("同步失败: {e}");
                }
                code = 1;
            }
        }
        if watch == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(watch)).await;
    }
    Ok(code)
}

pub async fn info_cli(peer: String, token: String, json_out: bool) -> anyhow::Result<i32> {
    let token = if token.trim().is_empty() { std::env::var("STARDUST_LANSYNC_TOKEN").unwrap_or_default() } else { token };
    let p = match parse_peer(&peer) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return Ok(1);
        }
    };
    let (status, headers, mut rd) = match send_request(&p, &token, "GET", "/v1/info", &[], ReqBody::None).await {
        Ok(x) => x,
        Err(e) => {
            eprintln!("{e}");
            return Ok(1);
        }
    };
    let v = read_resp_json(&mut rd, &headers).await.unwrap_or_else(|e| json!({"ok": false, "error": e}));
    if json_out {
        println!("{}", v);
    } else if status == 200 && v.get("ok").and_then(Value::as_bool) == Some(true) {
        println!("对方服务: {} ({})", v["name"].as_str().unwrap_or("-"), v["service"].as_str().unwrap_or("-"));
        println!("  文件数: {}   总大小: {} 字节   只读: {}", v["files"], v["bytes"], v["read_only"]);
    } else {
        eprintln!("查询失败（HTTP {status}）: {}", v.get("error").and_then(Value::as_str).unwrap_or("未知错误"));
        return Ok(1);
    }
    Ok(0)
}

/// 供主程序 Web 控制台调用：向对方 `/v1/status` 查询状态，返回原始 JSON（不包含任何本地口令）。
pub async fn query_status(peer: &str, token: &str) -> Result<Value, String> {
    let p = parse_peer(peer)?;
    let (status, headers, mut rd) = send_request(&p, token, "GET", "/v1/status", &[], ReqBody::None).await?;
    let v = read_resp_json(&mut rd, &headers).await.unwrap_or_else(|e| json!({"ok": false, "error": e}));
    if status == 200 && v.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(v)
    } else if status == 401 {
        Err("同步口令错误或缺失（HTTP 401）".into())
    } else {
        Err(format!("查询失败（HTTP {status}）: {}", v.get("error").and_then(Value::as_str).unwrap_or("未知错误")))
    }
}

/// 查询对方同步状态与最近一次进度，并给出状态面板地址。
pub async fn status_cli(peer: String, token: String, json_out: bool) -> anyhow::Result<i32> {
    let token = if token.trim().is_empty() { std::env::var("STARDUST_LANSYNC_TOKEN").unwrap_or_default() } else { token };
    let p = match parse_peer(&peer) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return Ok(1);
        }
    };
    let (status, headers, mut rd) = match send_request(&p, &token, "GET", "/v1/status", &[], ReqBody::None).await {
        Ok(x) => x,
        Err(e) => {
            eprintln!("{e}");
            return Ok(1);
        }
    };
    let v = read_resp_json(&mut rd, &headers).await.unwrap_or_else(|e| json!({"ok": false, "error": e}));
    if json_out {
        println!("{}", v);
    } else if status == 200 && v.get("ok").and_then(Value::as_bool) == Some(true) {
        println!("对方服务: {} ({})", v["name"].as_str().unwrap_or("-"), v["service"].as_str().unwrap_or("-"));
        if let Some(m) = v.get("manifest").filter(|x| x.is_object()) {
            println!("目录扫描: {} 个文件 / {} 字节", m["files"], m["bytes"]);
        } else {
            println!("目录扫描: 尚未扫描（首次同步或访问 /v1/info 后生成）");
        }
        if let Some(pr) = v.get("progress").filter(|x| x.is_object()) {
            println!(
                "最近同步: 阶段={} 总体={:.1}% 本次={:.1}% ({} / {} 文件, {} / {} 字节) 失败={} 耗时={}ms",
                pr["phase"].as_str().unwrap_or("-"),
                pr["overall_percent"].as_f64().unwrap_or(0.0),
                pr["transfer_percent"].as_f64().unwrap_or(0.0),
                pr["done_files"], pr["planned_transfer_files"], pr["done_bytes"], pr["planned_transfer_bytes"],
                pr["errors"], pr["elapsed_ms"]
            );
        } else {
            println!("最近同步: 暂无上报");
        }
        println!("状态面板: {}/?token={token}", p.base);
    } else if status == 401 {
        eprintln!("查询失败（HTTP 401）: 同步口令错误或缺失");
        return Ok(1);
    } else {
        eprintln!("查询失败（HTTP {status}）: {}", v.get("error").and_then(Value::as_str).unwrap_or("未知错误"));
        return Ok(1);
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// 单测
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_rel_rejects_unsafe_paths() {
        assert!(valid_rel("a/b.txt").is_ok());
        assert!(valid_rel("中文 目录/文件.md").is_ok());
        for bad in ["", "/etc/passwd", "../x", "a/../../x", "a//b", "a\\b", ".stardust-lan/x", "a/.stardust-lan/x", "a/.stardust-lan-tmp-1", "a/\u{0001}b"] {
            assert!(valid_rel(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn percent_roundtrip_and_query() {
        let s = "资料/2026 report (终版)+x.md";
        let enc = percent_encode(s);
        assert!(!enc.contains('/'));
        assert_eq!(percent_decode(&enc).unwrap(), s);
        let q = parse_query("path=a%2Fb.txt&mtime_ms=123&mode=420");
        assert_eq!(q.get("path").unwrap(), "a/b.txt");
        assert_eq!(q.get("mtime_ms").unwrap(), "123");
        assert_eq!(q.get("mode").unwrap(), "420");
    }

    #[test]
    fn plan_both_mode_and_delete_propagation() {
        let e = |p: &str, h: &str, m: i64| Entry { path: p.into(), size: 1, mtime_ms: m, hash: h.into(), mode: 0o644 };
        let mut local = BTreeMap::new();
        local.insert("same.txt".into(), e("same.txt", "h1", 10));
        local.insert("local-only.txt".into(), e("local-only.txt", "h2", 10));
        local.insert("conflict.txt".into(), e("conflict.txt", "hL", 200));
        local.insert("del-local.txt".into(), e("del-local.txt", "h3", 10));
        let mut remote = BTreeMap::new();
        remote.insert("same.txt".into(), e("same.txt", "h1", 10));
        remote.insert("remote-only.txt".into(), e("remote-only.txt", "h4", 10));
        remote.insert("conflict.txt".into(), e("conflict.txt", "hR", 100));
        remote.insert("del-remote.txt".into(), e("del-remote.txt", "h5", 10));
        let mut state = BTreeMap::new();
        state.insert("del-local.txt".into(), StateFile { size: 1, mtime_ms: 10, hash: "h3".into() });
        state.insert("del-remote.txt".into(), StateFile { size: 1, mtime_ms: 10, hash: "h5".into() });
        let (actions, conflicts, unchanged) = plan_actions(&local, &remote, &state, SyncMode::Both, true);
        assert_eq!(unchanged, 1);
        assert_eq!(conflicts, 1);
        let kinds: Vec<String> = actions
            .iter()
            .map(|a| match a {
                Action::Upload(e) => format!("up:{}", e.path),
                Action::Download(e) => format!("down:{}", e.path),
                Action::DeleteRemote(p) => format!("delr:{p}"),
                Action::DeleteLocal(p) => format!("dell:{p}"),
            })
            .collect();
        assert!(kinds.contains(&"up:local-only.txt".to_string()));
        assert!(kinds.contains(&"up:conflict.txt".to_string()));
        assert!(kinds.contains(&"down:remote-only.txt".to_string()));
        assert!(kinds.contains(&"dell:del-local.txt".to_string()));
        assert!(kinds.contains(&"delr:del-remote.txt".to_string()));
        // 关闭删除传播：删除的文件会从另一侧恢复
        let (actions2, _, _) = plan_actions(&local, &remote, &state, SyncMode::Both, false);
        let kinds2: Vec<String> = actions2
            .iter()
            .map(|a| match a {
                Action::Upload(e) => format!("up:{}", e.path),
                Action::Download(e) => format!("down:{}", e.path),
                Action::DeleteRemote(p) => format!("delr:{p}"),
                Action::DeleteLocal(p) => format!("dell:{p}"),
            })
            .collect();
        assert!(kinds2.contains(&"down:del-remote.txt".to_string()));
        assert!(kinds2.contains(&"up:del-local.txt".to_string()));
        // push / pull 单向
        let (push, _, _) = plan_actions(&local, &remote, &state, SyncMode::Push, false);
        assert!(push.iter().all(|a| matches!(a, Action::Upload(_))));
        let (pull, _, _) = plan_actions(&local, &remote, &state, SyncMode::Pull, false);
        assert!(pull.iter().all(|a| matches!(a, Action::Download(_))));
    }

    #[tokio::test]
    async fn lan_sync_end_to_end_bidirectional() {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("local");
        let nas = tmp.path().join("nas");
        std::fs::create_dir_all(local.join("sub")).unwrap();
        std::fs::create_dir_all(&nas).unwrap();
        std::fs::write(local.join("hello.txt"), b"hello lan sync").unwrap();
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(local.join("sub/big.bin"), &big).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = Arc::new(ServeConfig::new(nas.clone(), "test-token-123".into(), Some("nas".into()), false));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let srv = tokio::spawn(serve_until(listener, cfg.clone(), rx));
        let peer = format!("http://127.0.0.1:{}", addr.port());
        let opts = SyncOptions { root: local.clone(), peer: peer.clone(), token: "test-token-123".into(), mode: SyncMode::Both, delete: false, dry_run: false, concurrency: 4 };

        // 1) 首次双向：本地独有文件上传到 NAS
        let r1 = sync_once(&opts).await.unwrap();
        assert_eq!(r1.uploaded, 2, "errors={:?}", r1.errors);
        assert!(r1.errors.is_empty());
        assert_eq!(std::fs::read(nas.join("hello.txt")).unwrap(), b"hello lan sync");
        assert_eq!(std::fs::read(nas.join("sub/big.bin")).unwrap(), big);

        // 2) NAS 侧新增 + 修改 → 本机拉取
        std::fs::write(nas.join("from-nas.txt"), b"written on nas").unwrap();
        std::fs::write(nas.join("hello.txt"), b"updated on nas, newer mtime").unwrap();
        // 确保 NAS 侧 mtime 更新
        let newer = SystemTime::now() + Duration::from_secs(5);
        let f = std::fs::OpenOptions::new().write(true).open(nas.join("hello.txt")).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(newer)).unwrap();
        drop(f);
        let r2 = sync_once(&opts).await.unwrap();
        assert_eq!(r2.uploaded, 0, "errors={:?}", r2.errors);
        assert_eq!(r2.downloaded, 2, "errors={:?}", r2.errors);
        assert_eq!(std::fs::read(local.join("from-nas.txt")).unwrap(), b"written on nas");
        assert_eq!(std::fs::read(local.join("hello.txt")).unwrap(), b"updated on nas, newer mtime");
        // 本机覆盖前旧内容已归档
        let vers = meta_dir(&local).join("versions");
        assert!(std::fs::read_dir(&vers).map(|mut d| d.next().is_some()).unwrap_or(false), "local versions missing");

        // 3) 本机修改另一个文件并新增 → 上传；冲突：本机 mtime 更新时本机胜、NAS 旧版归档
        std::fs::write(local.join("sub/big.bin"), b"small rewrite").unwrap();
        std::fs::write(local.join("new-local.md"), b"# new").unwrap();
        std::fs::write(local.join("from-nas.txt"), b"local newer version").unwrap();
        let future = SystemTime::now() + Duration::from_secs(10);
        let fe = std::fs::OpenOptions::new().write(true).open(local.join("from-nas.txt")).unwrap();
        fe.set_times(std::fs::FileTimes::new().set_modified(future)).unwrap();
        drop(fe);
        let r3 = sync_once(&opts).await.unwrap();
        assert_eq!(r3.uploaded, 3, "uploaded={} downloaded={} conflicts={} errors={:?}", r3.uploaded, r3.downloaded, r3.conflicts, r3.errors);
        assert_eq!(r3.conflicts, 2);
        assert_eq!(std::fs::read(nas.join("sub/big.bin")).unwrap(), b"small rewrite");
        assert_eq!(std::fs::read(nas.join("new-local.md")).unwrap(), b"# new");
        assert_eq!(std::fs::read(nas.join("from-nas.txt")).unwrap(), b"local newer version");
        let nas_vers = meta_dir(&nas).join("versions");
        assert!(std::fs::read_dir(&nas_vers).map(|mut d| d.next().is_some()).unwrap_or(false), "nas versions missing");

        // 4) 不带 --delete：本机删除后被 NAS 版本恢复
        std::fs::remove_file(local.join("new-local.md")).unwrap();
        let r4 = sync_once(&opts).await.unwrap();
        assert_eq!(r4.downloaded, 1, "errors={:?}", r4.errors);
        assert!(local.join("new-local.md").exists());

        // 5) 带 --delete：删除传播到 NAS（进 NAS 回收站），本机保持删除
        std::fs::remove_file(local.join("new-local.md")).unwrap();
        let mut opts_del = SyncOptions { delete: true, ..opts };
        opts_del.mode = SyncMode::Both;
        let r5 = sync_once(&opts_del).await.unwrap();
        assert_eq!(r5.deleted_remote, 1, "errors={:?}", r5.errors);
        assert_eq!(r5.uploaded + r5.downloaded, 0, "errors={:?}", r5.errors);
        assert!(!local.join("new-local.md").exists());
        assert!(!nas.join("new-local.md").exists());
        let trash = meta_dir(&nas).join("trash");
        assert!(std::fs::read_dir(&trash).map(|mut d| d.next().is_some()).unwrap_or(false), "nas trash missing");

        // 6) 鉴权与路径穿越
        let bad = fetch_manifest(&parse_peer(&peer).unwrap(), "wrong-token-xx").await;
        assert!(bad.is_err());
        let (st, _, _) = send_request(&parse_peer(&peer).unwrap(), "test-token-123", "GET", "/v1/file?path=..%2Fevil", &[], ReqBody::None).await.unwrap();
        assert_eq!(st, 400);
        let (st2, _, _) = send_request(&parse_peer(&peer).unwrap(), "test-token-123", "PUT", "/v1/file?path=a%2F..%2F..%2Fevil.txt&mtime_ms=0&mode=420", &[("X-Stardust-Hash", "x".into())], ReqBody::Bytes(b"x".to_vec())).await.unwrap();
        assert_eq!(st2, 400);

        // 7) dry-run 不改动
        std::fs::write(local.join("dry.txt"), b"dry").unwrap();
        let mut opts_dry = opts_del;
        opts_dry.dry_run = true;
        let r7 = sync_once(&opts_dry).await.unwrap();
        assert_eq!(r7.uploaded, 1);
        assert!(!nas.join("dry.txt").exists());

        let _ = tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
    }

    #[tokio::test]
    async fn readonly_server_rejects_upload() {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("local");
        let nas = tmp.path().join("nas");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&nas).unwrap();
        std::fs::write(local.join("a.txt"), b"a").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = Arc::new(ServeConfig::new(nas.clone(), "readonly-token".into(), None, true));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let srv = tokio::spawn(serve_until(listener, cfg, rx));
        let opts = SyncOptions { root: local, peer: format!("http://127.0.0.1:{}", addr.port()), token: "readonly-token".into(), mode: SyncMode::Both, delete: false, dry_run: false, concurrency: 2 };
        let r = sync_once(&opts).await.unwrap();
        assert_eq!(r.uploaded, 0);
        assert!(!r.errors.is_empty());
        assert!(!nas.join("a.txt").exists());
        let _ = tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
    }
    #[tokio::test]
    async fn status_dashboard_progress_and_report() {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("local");
        let nas = tmp.path().join("nas");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&nas).unwrap();
        std::fs::write(local.join("a.txt"), b"hello progress").unwrap();
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(local.join("b.bin"), &payload).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cfg = Arc::new(ServeConfig::new(nas.clone(), "test-token-123".into(), Some("nas".into()), false));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let srv = tokio::spawn(serve_until(listener, cfg, rx));
        let base = format!("http://127.0.0.1:{}", addr.port());
        let peer = parse_peer(&base).unwrap();
        let opts = SyncOptions { root: local.clone(), peer: base.clone(), token: "test-token-123".into(), mode: SyncMode::Push, delete: false, dry_run: false, concurrency: 2 };
        let r = sync_once(&opts).await.unwrap();
        assert_eq!(r.uploaded, 2, "errors={:?}", r.errors);

        // 1) 状态面板 HTML 无需口令即可打开（数据接口仍需口令）
        let (st, hd, mut rd) = send_request(&peer, "wrong-token", "GET", "/", &[], ReqBody::None).await.unwrap();
        assert_eq!(st, 200);
        let len: usize = hd["content-length"].parse().unwrap();
        let html = String::from_utf8(read_body(&mut rd, len as u64, MAX_JSON_BYTES as u64).await.unwrap()).unwrap();
        assert!(html.contains("块状态图"));
        assert!(html.contains("/v1/status"));

        // 2) /v1/status 必须鉴权
        let (st, _, _) = send_request(&peer, "wrong-token", "GET", "/v1/status", &[], ReqBody::None).await.unwrap();
        assert_eq!(st, 401);

        // 3) 同步过程中已上报进度：完成后 phase=done，块全部完成，目录扫描统计可用
        let (st, hd, mut rd) = send_request(&peer, "test-token-123", "GET", "/v1/status", &[], ReqBody::None).await.unwrap();
        assert_eq!(st, 200);
        let v = read_resp_json(&mut rd, &hd).await.unwrap();
        assert_eq!(v["ok"], true);
        assert!(v["manifest"].is_object(), "manifest stats should exist: {v}");
        let p = &v["progress"];
        assert_eq!(p["phase"], "done");
        assert_eq!(p["finished"], true);
        assert_eq!(p["planned_transfer_files"], 2);
        assert_eq!(p["done_files"], 2);
        assert_eq!(p["done_bytes"], "hello progress".len() as u64 + 200_000);
        let blocks = p["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), PROGRESS_BLOCKS);
        assert!(blocks.iter().all(|b| b.as_u64() == Some(3) || b.as_u64() == Some(1)), "blocks={:?}", &blocks[..10]);
        assert!(blocks.iter().any(|b| b.as_u64() == Some(3)));

        // 4) 再同步一次（无变化），目录扫描统计应反映 2 个文件在对方
        let r2 = sync_once(&opts).await.unwrap();
        assert_eq!(r2.uploaded, 0);
        let (_, hd, mut rd) = send_request(&peer, "test-token-123", "GET", "/v1/status", &[], ReqBody::None).await.unwrap();
        let v2 = read_resp_json(&mut rd, &hd).await.unwrap();
        assert_eq!(v2["manifest"]["files"], 2);
        assert_eq!(v2["progress"]["phase"], "done");

        // 5) 上报接口校验：非对象 JSON 返回 400
        let (st, _, _) = send_request(&peer, "test-token-123", "POST", "/v1/report", &[], ReqBody::Bytes(b"[]".to_vec())).await.unwrap();
        assert_eq!(st, 400);

        let _ = tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
    }

}
