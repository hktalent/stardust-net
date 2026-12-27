//! 星尘之网 · 本地 Web 控制台（桌面界面）。
//!
//! 设计：
//! - 只监听回环地址（默认 `127.0.0.1:9787`），非回环来源的连接一律拒绝；
//! - 启动时生成一次性访问令牌，打印形如 `http://127.0.0.1:9787/?token=<hex>` 的地址并自动用系统浏览器打开；
//! - 页面（`web_ui.html`）内嵌在二进制里，无外部依赖、无需 Node 构建；
//! - 所有操作都通过本地 IPC 转给守护进程（`POST /api/rpc` 透传 IPC 请求），实时事件经 SSE（`GET /api/events?topics=...`）推送；
//! - 本模块不引入额外 crate：只用 tokio 的 TCP + 手写极简 HTTP/1.1。

use crate::config::Paths;
use crate::ipc;
use crate::util::random_hex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const INDEX_HTML: &str = include_str!("web_ui.html");
/// 公共页脚脚本：由 `site-links/sync.py` 从 `site-links/links.json` 生成（勿手改）。
const FOOTER_JS: &str = include_str!("web_footer.js");
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// 上传硬上限（策略里的 max_attachment_bytes 会再校验一次）。
const MAX_UPLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// 上传暂存文件保留时长，超过后在下次上传时清理。
const UPLOAD_TTL_SECS: u64 = 24 * 3600;

/// 启动本地 Web 控制台（阻塞直到进程被终止）。
pub async fn run_web(paths: Paths, listen: String, open_browser: bool, fixed_token: Option<String>) -> anyhow::Result<()> {
    paths.ensure()?;
    // 确保守护进程已运行（未初始化时会给出明确错误）
    ipc::ensure_daemon(&paths).await?;
    let token = match fixed_token {
        Some(t) if t.len() >= 8 => t,
        Some(_) => anyhow::bail!("--token 至少 8 个字符"),
        None => format!("sd-{}", random_hex(16)),
    };
    let listener = TcpListener::bind(&listen).await.map_err(|e| anyhow::anyhow!("监听 {listen} 失败: {e}"))?;
    let addr = listener.local_addr()?;
    let url = format!("http://{addr}/?token={token}");
    println!("星尘之网 · 本地控制台已启动");
    println!("  访问地址: {url}");
    println!("  数据目录: {}", paths.root.display());
    println!("  访问令牌: {token}（仅本次启动有效；页面会自动保存）");
    println!("  按 Ctrl-C 关闭控制台（守护进程仍在后台运行，可用 stardust stop 停止）");
    if !addr.ip().is_loopback() {
        crate::log_line("warn", "控制台绑定在非回环地址，请确认网络环境可信");
    }
    if open_browser {
        open_in_browser(&url);
    }
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                crate::log_line("warn", &format!("web accept 失败: {e}"));
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if !peer.ip().is_loopback() {
            drop(stream);
            continue;
        }
        let paths2 = paths.clone();
        let token2 = token.clone();
        tokio::spawn(async move {
            let _ = handle_conn(stream, paths2, token2).await;
        });
    }
}

fn open_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let (bin, args): (&str, Vec<&str>) = ("open", vec![url]);
    #[cfg(target_os = "windows")]
    let (bin, args): (&str, Vec<&str>) = ("cmd", vec!["/C", "start", "", url]);
    #[cfg(all(unix, not(target_os = "macos")))]
    let (bin, args): (&str, Vec<&str>) = ("xdg-open", vec![url]);
    let _ = std::process::Command::new(bin).args(args).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
}

async fn handle_conn(stream: TcpStream, paths: Paths, token: String) -> std::io::Result<()> {
    let (rd, mut wr) = stream.into_split();
    let mut reader = BufReader::new(rd);
    let mut header_buf: Vec<u8> = Vec::with_capacity(2048);
    let mut line = String::new();
    let mut content_length: usize = 0;
    let mut first_line = String::new();
    let mut headers: HashMap<String, String> = HashMap::new();
    let mut line_no = 0usize;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(());
        }
        header_buf.extend_from_slice(line.as_bytes());
        if header_buf.len() > MAX_HEADER_BYTES {
            return respond(&mut wr, 431, "text/plain; charset=utf-8", b"header too large").await;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if line_no == 0 {
            first_line = trimmed.to_string();
        } else if trimmed.is_empty() {
            break;
        } else if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            if key == "content-length" {
                content_length = v.trim().parse().unwrap_or(0);
            }
            headers.insert(key, v.trim().to_string());
        }
        line_no += 1;
    }
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };
    let query_token = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "token")
        .map(|(_, v)| v.to_string());
    let provided = headers.get("x-stardust-token").cloned().or(query_token);
    let authorized = provided.as_deref().map(|t| t == token).unwrap_or(false);

    // 文件上传走流式落盘，不把整个请求体读进内存
    if method == "POST" && path == "/api/social/send-file" {
        return handle_social_send_file(reader, &mut wr, &paths, authorized, &query, content_length).await;
    }

    if content_length > MAX_BODY_BYTES {
        return respond(&mut wr, 413, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "请求体过大"})).unwrap()).await;
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).await?;
    }

    match (method.as_str(), path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            respond(&mut wr, 200, "text/html; charset=utf-8", INDEX_HTML.as_bytes()).await
        }
        ("GET", "/footer.js") => {
            respond(&mut wr, 200, "application/javascript; charset=utf-8", FOOTER_JS.as_bytes()).await
        }
        ("GET", "/favicon.ico") => respond(&mut wr, 204, "image/x-icon", b"").await,
        ("GET", "/api/health") => {
            let data = json!({"ok": true, "app": "stardust-web", "version": env!("CARGO_PKG_VERSION")});
            respond(&mut wr, 200, "application/json; charset=utf-8", &serde_json::to_vec(&data).unwrap()).await
        }
        ("OPTIONS", _) => respond(&mut wr, 204, "text/plain", b"").await,
        ("POST", "/api/rpc") => {
            if !authorized {
                return respond(&mut wr, 401, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "未授权：缺少或错误的访问令牌"})).unwrap()).await;
            }
            let req: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    return respond(&mut wr, 400, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": format!("非法 JSON: {e}")})).unwrap()).await;
                }
            };
            let resp = match ipc::request(&paths, req).await {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
            };
            respond(&mut wr, 200, "application/json; charset=utf-8", &serde_json::to_vec(&resp).unwrap()).await
        }
        ("GET", "/api/blob") => {
            if !authorized {
                return respond(&mut wr, 401, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "未授权：缺少或错误的访问令牌"})).unwrap()).await;
            }
            handle_blob_get(&mut wr, &paths, &query, &headers).await
        }
        ("GET", "/api/events") => {
            if !authorized {
                return respond(&mut wr, 401, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "未授权"})).unwrap()).await;
            }
            let topics: Vec<String> = query
                .split('&')
                .filter_map(|kv| kv.split_once('='))
                .find(|(k, _)| *k == "topics")
                .map(|(_, v)| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
                .unwrap_or_default();
            sse_stream(&mut wr, &paths, topics).await
        }
        _ => respond(&mut wr, 404, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "not found"})).unwrap()).await,
    }
}

async fn respond<W: AsyncWriteExt + Unpin>(wr: &mut W, status: u16, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n\r\n",
        body.len()
    );
    wr.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        wr.write_all(body).await?;
    }
    wr.flush().await
}

/// SSE：把守护进程的推送事件流原样转给浏览器。
async fn sse_stream<W: AsyncWriteExt + Unpin>(wr: &mut W, paths: &Paths, topics: Vec<String>) -> std::io::Result<()> {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nX-Accel-Buffering: no\r\n\r\n";
    wr.write_all(head.as_bytes()).await?;
    wr.write_all(b": connected\n\n").await?;
    wr.flush().await?;
    let stream = match ipc::connect(paths).await {
        Ok(s) => s,
        Err(_) => {
            let msg = "event: error\ndata: {\"error\":\"守护进程未运行\"}\n\n";
            let _ = wr.write_all(msg.as_bytes()).await;
            return wr.flush().await;
        }
    };
    let (rd, mut ipc_wr) = tokio::io::split(stream);
    let req = json!({"id": 1, "cmd": "subscribe", "topics": topics});
    let mut line = req.to_string();
    line.push('\n');
    ipc_wr.write_all(line.as_bytes()).await?;
    ipc_wr.flush().await?;
    let mut reader = BufReader::new(rd);
    let mut buf = String::new();
    loop {
        buf.clear();
        match tokio::time::timeout(Duration::from_secs(15), reader.read_line(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => break,
            Ok(Ok(_)) => {
                let t = buf.trim();
                if t.is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(t) {
                    if v.get("push").and_then(Value::as_bool) == Some(true) {
                        let data = format!("data: {}\n\n", json!({"topic": v.get("topic"), "payload": v.get("payload")}));
                        if wr.write_all(data.as_bytes()).await.is_err() {
                            break;
                        }
                        if wr.flush().await.is_err() {
                            break;
                        }
                    }
                    continue;
                }
            }
            Err(_) => {
                // 心跳，保持连接并探测客户端是否还在
                if wr.write_all(b": ping\n\n").await.is_err() || wr.flush().await.is_err() {
                    break;
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 社交文件上传：浏览器选择 / 拖放 / 粘贴的文件 → 暂存到数据目录 → 走 social send-file
// ---------------------------------------------------------------------------

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 极简百分号解码（前端用 encodeURIComponent 编码，'+' 按字面量处理）。
fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| pct_decode(v))
}

/// 只保留文件名本身：去掉目录部分、控制字符和各平台非法字符，限制长度。
fn sanitize_upload_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '<' | '>' | '|' | ':' | '*' | '?'))
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').trim();
    let name: String = trimmed.chars().take(120).collect();
    if name.is_empty() {
        "file.bin".to_string()
    } else {
        name
    }
}

fn valid_upload_channel(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 100
        && name != "."
        && name != ".."
        && !name.chars().any(|c| c.is_control() || c == '/' || c == '\\')
}

/// 可按「内联预览」方式返回的媒体类型白名单（按文件名扩展名判断，不信任客户端传入的 MIME）。
/// 只允许栅格图片、常见音视频容器；SVG/HTML 等可执行脚本的格式一律按附件下载，避免同源脚本注入。
fn preview_content_type(name: &str) -> Option<&'static str> {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "weba" => "audio/webm",
        "flac" => "audio/flac",
        _ => return None,
    })
}

/// RFC 5987 风格的百分号编码（用于 Content-Disposition 的 filename*）。
fn pct_encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// 解析单段 `Range: bytes=start-end` 请求头，返回闭区间 (start, end)。
fn parse_byte_range(header: &str, total: u64) -> Result<(u64, u64), ()> {
    let spec = header.trim().strip_prefix("bytes=").ok_or(())?;
    let spec = spec.split(',').next().unwrap_or("").trim();
    let (a, b) = spec.split_once('-').ok_or(())?;
    if total == 0 {
        return Err(());
    }
    if a.is_empty() {
        // 后缀形式：bytes=-N（最后 N 字节）
        let n: u64 = b.parse().map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        return Ok((total.saturating_sub(n), total - 1));
    }
    let start: u64 = a.parse().map_err(|_| ())?;
    if start >= total {
        return Err(());
    }
    let end = if b.is_empty() { total - 1 } else { b.parse::<u64>().map_err(|_| ())?.min(total - 1) };
    if end < start {
        return Err(());
    }
    Ok((start, end))
}

/// `GET /api/blob?hash=<hex>&name=<文件名>&token=<令牌>`：把本机 blob 存储里的附件流式返回给浏览器，
/// 支持 Range 请求（视频拖动进度条 / 音频 seek），内容只来自守护进程导出的只读预览缓存。
async fn handle_blob_get<W: AsyncWriteExt + Unpin>(
    wr: &mut W,
    paths: &Paths,
    query: &str,
    headers: &HashMap<String, String>,
) -> std::io::Result<()> {
    let bad = |msg: &str| json!({"ok": false, "error": msg});
    let hash = query_param(query, "hash").unwrap_or_default().trim().to_ascii_lowercase();
    if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return respond(wr, 400, "application/json; charset=utf-8", &json_resp_bytes(&bad("缺少或非法的 hash"))).await;
    }
    let name = sanitize_upload_name(&query_param(query, "name").unwrap_or_default());
    let resp = match ipc::request(paths, json!({"id": 1, "cmd": "blob_preview", "hash": hash, "plugin": "social"})).await {
        Ok(v) => v,
        Err(e) => return respond(wr, 500, "application/json; charset=utf-8", &json_resp_bytes(&bad(&format!("请求守护进程失败: {e:#}")))).await,
    };
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = resp.get("error").and_then(Value::as_str).unwrap_or("blob 不可用").to_string();
        return respond(wr, 404, "application/json; charset=utf-8", &json_resp_bytes(&bad(&msg))).await;
    }
    let path = resp.pointer("/output/path").and_then(Value::as_str).unwrap_or("").to_string();
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => return respond(wr, 500, "application/json; charset=utf-8", &json_resp_bytes(&bad(&format!("打开预览缓存失败: {e}")))).await,
    };
    let total = match file.metadata().await {
        Ok(m) => m.len(),
        Err(e) => return respond(wr, 500, "application/json; charset=utf-8", &json_resp_bytes(&bad(&format!("读取文件信息失败: {e}")))).await,
    };
    let inline_ct = preview_content_type(&name);
    let (status, content_type, disposition) = match inline_ct {
        Some(ct) => (200u16, ct, "inline".to_string()),
        None => (
            200u16,
            "application/octet-stream",
            format!("attachment; filename=\"download.bin\"; filename*=UTF-8''{}", pct_encode_uri_component(&name)),
        ),
    };
    let mut start: u64 = 0;
    let mut end: u64 = total.saturating_sub(1);
    let mut status = status;
    if let Some(rh) = headers.get("range") {
        match parse_byte_range(rh, total) {
            Ok((s, e)) => {
                start = s;
                end = e;
                status = 206;
            }
            Err(()) => {
                let head = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                wr.write_all(head.as_bytes()).await?;
                return wr.flush().await;
            }
        }
    }
    let len: u64 = if total == 0 { 0 } else { end - start + 1 };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nCache-Control: private, max-age=3600\r\nContent-Disposition: {disposition}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n",
        reason = if status == 206 { "Partial Content" } else { "OK" }
    );
    if status == 206 {
        head.push_str(&format!("Content-Range: bytes {start}-{end}/{total}\r\n"));
    }
    head.push_str("\r\n");
    wr.write_all(head.as_bytes()).await?;
    if len > 0 {
        let mut file = file;
        use tokio::io::AsyncSeekExt;
        file.seek(std::io::SeekFrom::Start(start)).await?;
        let mut limited = file.take(len);
        tokio::io::copy(&mut limited, wr).await?;
    }
    wr.flush().await
}

fn json_resp_bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap_or_default()
}

async fn handle_social_send_file<W: AsyncWriteExt + Unpin>(
    mut reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    wr: &mut W,
    paths: &Paths,
    authorized: bool,
    query: &str,
    content_length: usize,
) -> std::io::Result<()> {
    let err = |_status: u16, msg: &str| json!({"ok": false, "error": msg});
    if !authorized {
        let v = err(401, "未授权：缺少或错误的访问令牌");
        return respond(wr, 401, "application/json; charset=utf-8", &json_resp_bytes(&v)).await;
    }
    let channel = query_param(query, "channel").unwrap_or_default();
    if !valid_upload_channel(&channel) {
        let v = err(400, "缺少或非法的 channel 参数");
        return respond(wr, 400, "application/json; charset=utf-8", &json_resp_bytes(&v)).await;
    }
    let file_name = sanitize_upload_name(&query_param(query, "name").unwrap_or_default());
    let caption: String = query_param(query, "text").unwrap_or_default().chars().take(1000).collect();
    if content_length == 0 {
        let v = err(400, "文件内容为空");
        return respond(wr, 400, "application/json; charset=utf-8", &json_resp_bytes(&v)).await;
    }
    if content_length as u64 > MAX_UPLOAD_BYTES {
        let v = err(413, "文件超过上传上限");
        return respond(wr, 413, "application/json; charset=utf-8", &json_resp_bytes(&v)).await;
    }
    // 策略上限（与 social send-file 的检查一致，提前拒绝避免白传）
    let policy = ipc::request(paths, json!({"id": 1, "cmd": "policy_show"})).await.ok();
    if let Some(max) = policy
        .as_ref()
        .and_then(|p| p.pointer("/output/policy/limits/max_attachment_bytes"))
        .and_then(Value::as_u64)
    {
        if content_length as u64 > max {
            let v = err(413, &format!("文件大小 {content_length} 超过策略上限 {max} 字节"));
            return respond(wr, 413, "application/json; charset=utf-8", &json_resp_bytes(&v)).await;
        }
    }
    // 上传暂存放在插件临时目录 tmp/ 下：子模块卸载时连同临时数据一并清理
    let dir = paths.plugin_data_dir("social").join("tmp").join("uploads");
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        let v = err(500, &format!("创建上传目录失败: {e}"));
        return respond(wr, 500, "application/json; charset=utf-8", &json_resp_bytes(&v)).await;
    }
    prune_uploads(&dir).await;
    // 每次上传放进独立随机子目录，暂存文件名保持用户原始文件名（消息里显示的附件名取自文件 basename）
    let sub = dir.join(random_hex(8));
    if let Err(e) = tokio::fs::create_dir_all(&sub).await {
        let v = err(500, &format!("创建上传目录失败: {e}"));
        return respond(wr, 500, "application/json; charset=utf-8", &json_resp_bytes(&v)).await;
    }
    let saved = sub.join(&file_name);
    let mut f = match tokio::fs::File::create(&saved).await {
        Ok(f) => f,
        Err(e) => {
            let v = err(500, &format!("创建暂存文件失败: {e}"));
            return respond(wr, 500, "application/json; charset=utf-8", &json_resp_bytes(&v)).await;
        }
    };
    let mut limited = (&mut reader).take(content_length as u64);
    let copied = tokio::io::copy(&mut limited, &mut f).await;
    let _ = f.flush().await;
    let ok_copy = matches!(copied, Ok(n) if n == content_length as u64);
    drop(f);
    if !ok_copy {
        let _ = tokio::fs::remove_dir_all(&sub).await;
        let v = err(400, "上传中断：请求体长度与 Content-Length 不一致");
        return respond(wr, 400, "application/json; charset=utf-8", &json_resp_bytes(&v)).await;
    }
    let saved_str = saved.to_string_lossy().to_string();
    let mut args: Vec<String> = vec!["send-file".into(), channel.clone(), saved_str.clone()];
    if !caption.trim().is_empty() {
        args.push("--text".into());
        args.push(caption);
    }
    let req = json!({"id": 1, "cmd": "call", "plugin": "social", "args": args});
    let resp = match ipc::request(paths, req).await {
        Ok(v) => v,
        Err(e) => err(500, &format!("转发到守护进程失败: {e:#}")),
    };
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        let _ = tokio::fs::remove_dir_all(&sub).await;
    }
    respond(wr, 200, "application/json; charset=utf-8", &json_resp_bytes(&resp)).await
}

/// 清理超过 TTL 的上传暂存文件（blob 添加通常在秒级完成，之后的清理是安全的）。
async fn prune_uploads(dir: &std::path::Path) {
    let mut rd = match tokio::fs::read_dir(dir).await {
        Ok(r) => r,
        Err(_) => return,
    };
    let now = std::time::SystemTime::now();
    while let Ok(Some(ent)) = rd.next_entry().await {
        let p = ent.path();
        let old = ent
            .metadata()
            .await
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .map(|d| d.as_secs() > UPLOAD_TTL_SECS)
            .unwrap_or(false);
        if old {
            if ent.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                let _ = tokio::fs::remove_dir_all(&p).await;
            } else {
                let _ = tokio::fs::remove_file(&p).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_types_whitelist_media_only() {
        assert_eq!(preview_content_type("a.PNG"), Some("image/png"));
        assert_eq!(preview_content_type("clip.mp4"), Some("video/mp4"));
        assert_eq!(preview_content_type("voice-1.weba"), Some("audio/webm"));
        assert_eq!(preview_content_type("song.mp3"), Some("audio/mpeg"));
        // SVG/HTML/JS/未知类型不允许内联，只能作为附件下载
        assert_eq!(preview_content_type("x.svg"), None);
        assert_eq!(preview_content_type("x.html"), None);
        assert_eq!(preview_content_type("x.js"), None);
        assert_eq!(preview_content_type("x.bin"), None);
        assert_eq!(preview_content_type("noext"), None);
    }

    #[test]
    fn byte_range_parsing() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Ok((0, 99)));
        assert_eq!(parse_byte_range("bytes=100-", 1000), Ok((100, 999)));
        assert_eq!(parse_byte_range("bytes=900-5000", 1000), Ok((900, 999)));
        assert_eq!(parse_byte_range("bytes=-200", 1000), Ok((800, 999)));
        assert_eq!(parse_byte_range("bytes=0-0", 1), Ok((0, 0)));
        assert!(parse_byte_range("bytes=1000-", 1000).is_err());
        assert!(parse_byte_range("bytes=5-1", 1000).is_err());
        assert!(parse_byte_range("items=0-1", 1000).is_err());
        assert!(parse_byte_range("bytes=abc", 1000).is_err());
        assert!(parse_byte_range("bytes=0-1", 0).is_err());
    }

    #[test]
    fn pct_encode_keeps_unreserved() {
        assert_eq!(pct_encode_uri_component("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(pct_encode_uri_component("中文 1.png"), "%E4%B8%AD%E6%96%87%201.png");
    }
}
