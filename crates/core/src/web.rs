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
    if content_length > MAX_BODY_BYTES {
        return respond(&mut wr, 413, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "请求体过大"})).unwrap()).await;
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).await?;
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