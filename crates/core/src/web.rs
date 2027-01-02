//! 星尘之网 · 本地 Web 控制台（桌面界面）。
//!
//! 设计：
//! - 只监听回环地址（默认 `127.0.0.1:9787`），非回环来源的连接一律拒绝；
//! - 启动时生成一次性访问令牌，打印形如 `http://127.0.0.1:9787/?token=<hex>` 的地址并自动用系统浏览器打开；
//! - 页面（`web_ui.html`）内嵌在二进制里，无外部依赖、无需 Node 构建；
//! - 所有操作都通过本地 IPC 转给守护进程（`POST /api/rpc` 透传 IPC 请求），实时事件经 SSE（`GET /api/events?topics=...`）推送；
//! - 本模块不引入额外 crate：只用 tokio 的 TCP + 手写极简 HTTP/1.1。

use crate::config::{load_json, save_json, Paths};
use crate::ipc;
use crate::util::{now_ms, random_hex};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const INDEX_HTML: &str = include_str!("web_ui.html");
/// 公共页脚脚本：由 `site-links/sync.py` 从 `site-links/links.json` 生成（勿手改）。
const FOOTER_JS: &str = include_str!("web_footer.js");
/// 移动端 / PWA 静态资源（内嵌，随二进制分发；也供「内网 Web 版」「移动端」发行包复用）：
/// - `assets/mobile.html`：手机端连接引导页（`/mobile`），输入服务器地址 + 令牌即可进入控制台，并可「添加到主屏幕」；
/// - `assets/manifest.webmanifest`、`assets/sw.js`：PWA 清单与离线外壳 Service Worker（只缓存静态外壳，绝不缓存 `/api/*`）；
/// - 图标 PNG/SVG：主屏幕图标 / maskable 图标 / apple-touch-icon。
const MOBILE_HTML: &str = include_str!("assets/mobile.html");
const MANIFEST_JSON: &str = include_str!("assets/manifest.webmanifest");
const SW_JS: &str = include_str!("assets/sw.js");
const ICON_SVG: &[u8] = include_bytes!("assets/icon.svg");
const ICON_192_PNG: &[u8] = include_bytes!("assets/icon-192.png");
const ICON_512_PNG: &[u8] = include_bytes!("assets/icon-512.png");
const ICON_MASKABLE_512_PNG: &[u8] = include_bytes!("assets/icon-maskable-512.png");
const APPLE_TOUCH_ICON_PNG: &[u8] = include_bytes!("assets/apple-touch-icon.png");
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
/// 上传硬上限（策略里的 max_attachment_bytes 会再校验一次）。
const MAX_UPLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// 上传暂存文件保留时长，超过后在下次上传时清理。
const UPLOAD_TTL_SECS: u64 = 24 * 3600;

/// 控制台用户（局域网多用户共用 1 个实例）。`role` 为 `admin` 或 `user`。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WebUser {
    pub name: String,
    pub token: String,
    #[serde(default = "default_user_role")]
    pub role: String,
    #[serde(default)]
    pub created_ms: u64,
}
fn default_user_role() -> String {
    "user".into()
}
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct WebUsersFile {
    #[serde(default)]
    users: Vec<WebUser>,
}

/// 读取 `web_users.json` 中的用户列表（不存在或损坏时返回空）。
pub fn load_users_file(paths: &Paths) -> Vec<WebUser> {
    load_json::<WebUsersFile>(&paths.web_users()).users
}

/// 保存用户列表到 `web_users.json`（仅本人可读）。
pub fn save_users_file(paths: &Paths, users: &[WebUser]) -> std::io::Result<()> {
    let f = WebUsersFile { users: users.to_vec() };
    save_json(&paths.web_users(), &f)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(paths.web_users(), std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn valid_user_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 32 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// 新增（或覆盖同名）控制台用户；不指定 token 时随机生成。返回创建的用户（含令牌，仅此一次可见）。
pub fn add_web_user(paths: &Paths, name: &str, role: &str, token: Option<String>) -> Result<WebUser, String> {
    if !valid_user_name(name) {
        return Err("用户名需为 1~32 位字母/数字/_-. ".into());
    }
    let role = match role {
        "admin" | "user" => role.to_string(),
        _ => return Err("role 只能是 admin 或 user".into()),
    };
    let token = match token {
        Some(t) => {
            if t.len() < 8 {
                return Err("令牌至少 8 个字符".into());
            }
            t
        }
        None => format!("sd-{}", random_hex(16)),
    };
    let mut users = load_users_file(paths);
    if users.iter().any(|u| u.token == token && u.name != name) {
        return Err("该令牌已被其他用户使用".into());
    }
    let u = WebUser { name: name.to_string(), token, role, created_ms: now_ms() };
    match users.iter_mut().find(|x| x.name == name) {
        Some(x) => *x = u.clone(),
        None => users.push(u.clone()),
    }
    save_users_file(paths, &users).map_err(|e| format!("保存用户失败: {e}"))?;
    Ok(u)
}

/// 删除控制台用户；返回是否确实删除。
pub fn remove_web_user(paths: &Paths, name: &str) -> Result<bool, String> {
    let mut users = load_users_file(paths);
    let before = users.len();
    users.retain(|u| u.name != name);
    if users.len() == before {
        return Ok(false);
    }
    save_users_file(paths, &users).map_err(|e| format!("保存用户失败: {e}"))?;
    Ok(true)
}

/// 常量时间字符串比较（避免令牌比较的时序侧信道）。
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Debug, Clone)]
struct Principal {
    name: String,
    admin: bool,
}

/// 解析访问令牌：启动时的管理员令牌（admin）→ `web_users.json` 用户 → 环境变量 `STARDUST_WEB_USERS`（`name:token[:admin]`，逗号分隔）。
fn resolve_principal(paths: &Paths, admin_token: &str, provided: Option<&str>) -> Option<Principal> {
    let t = provided?;
    if ct_eq(t, admin_token) {
        return Some(Principal { name: "admin".into(), admin: true });
    }
    for u in load_users_file(paths) {
        if ct_eq(t, &u.token) {
            return Some(Principal { name: u.name, admin: u.role == "admin" });
        }
    }
    if let Ok(env) = std::env::var("STARDUST_WEB_USERS") {
        for entry in env.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let mut parts = entry.splitn(3, ':');
            let (Some(name), Some(tok)) = (parts.next(), parts.next()) else { continue };
            let role = parts.next().unwrap_or("user");
            if ct_eq(t, tok) {
                return Some(Principal { name: name.to_string(), admin: role == "admin" });
            }
        }
    }
    None
}

/// 仅管理员可执行的 RPC 命令（普通局域网用户可聊天/传文件/用转发/同步，但不能改策略、装卸模块、升级或停守护进程）。
const ADMIN_RPC_CMDS: &[&str] = &[
    "stop",
    "config_set",
    "policy_set",
    "policy_trust",
    "policy_block",
    "policy_unblock",
    "policy_dist",
    "device_pair_start",
    "device_join",
    "device_remove",
    "device_unlink",
    "device_sync_now",
    "msg_clear",
    "msg_append",
    "roles_list",
    "plugin_load",
    "plugin_fetch",
    "plugin_unload",
    "plugin_check_update",
    "add_peer",
    "quality_set",
    "upgrade_check",
    "upgrade_apply",
];


/// 演示节点只读模式：由 `STARDUST_DEMO_READONLY=1` 开启。
/// 公网 Demo 的令牌会出现在页面里，因此即使令牌泄露，也只能读取演示状态，
/// 不能写配置、装卸/更新插件、改策略、启停守护进程或调用有副作用的子模块命令。
pub(crate) fn demo_readonly() -> bool {
    std::env::var("STARDUST_DEMO_READONLY")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

const DEMO_SAFE_RPC_CMDS: &[&str] = &[
    "status", "peers", "quality_status", "directory", "release_info", "plugin_list",
    "config_show", "policy_show", "roles_list", "audit_list", "audit_stats",
    "msg_stats", "msg_channels", "msg_query", "msg_search", "msg_since", "devices",
    "anon_status", "anon_inbox", "ui_list", "blob_preview",
];

/// 子模块只读命令白名单（演示节点默认拒绝其它一切 `call`，含会写盘、联网、拉起进程的命令）。
fn demo_call_allowed(plugin: &str, cmd: &str) -> bool {
    match plugin {
        "social" => matches!(cmd, "whoami" | "channels" | "recv" | "messages" | "history" | "outbox" | "pending" | "reliable" | "sla"),
        "sync" => matches!(cmd, "list" | "ls" | "status" | "conflicts" | "versions" | "history" | "trusted" | "stats" | "discovered" | "verify" | "diff"),
        "tunnel" => matches!(cmd, "services" | "list" | "quick-status" | "forwards"),
        "rcm" | "mplay" => matches!(cmd, "info" | "status"),
        "assist" => matches!(cmd, "sessions" | "list" | "ls" | "info"),
        _ => false,
    }
}

/// 返回 `Some(原因)` 表示演示只读模式拒绝该 RPC。
pub(crate) fn demo_guard(req: &Value) -> Option<String> {
    if !demo_readonly() {
        return None;
    }
    let cmd = req.get("cmd").and_then(Value::as_str).unwrap_or("");
    if cmd == "call" {
        let plugin = req.get("plugin").and_then(Value::as_str).unwrap_or("");
        let sub = req
            .get("args")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .unwrap_or("");
        if demo_call_allowed(plugin, sub) {
            return None;
        }
        return Some(format!("演示节点为只读模式：禁止调用 {plugin} {sub}"));
    }
    if DEMO_SAFE_RPC_CMDS.contains(&cmd) {
        None
    } else {
        Some(format!("演示节点为只读模式：禁止执行 {cmd}"))
    }
}

/// 启动本地 Web 控制台（阻塞直到进程被终止）。
/// `allow_lan = true` 时允许局域网内其它主机访问（多用户共享同一实例，每个用户使用各自令牌）。
pub async fn run_web(paths: Paths, listen: String, open_browser: bool, fixed_token: Option<String>, allow_lan: bool) -> anyhow::Result<()> {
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
    if allow_lan {
        println!("  局域网共享: 已允许（非回环来源需携带有效令牌；可用 `stardust web-user add <名字>` 给每位局域网用户分配独立令牌）");
        let users = load_users_file(&paths);
        let env_users = std::env::var("STARDUST_WEB_USERS").ok().filter(|s| !s.trim().is_empty()).is_some();
        println!("  已配置用户: {} 个（web_users.json）+ 环境变量 STARDUST_WEB_USERS: {}", users.len(), if env_users { "是" } else { "否" });
        if addr.ip().is_unspecified() {
            println!("  局域网用户访问格式: http://<本机局域网IP>:{}/?token=<各自令牌>", addr.port());
        }
    }
    println!("  按 Ctrl-C 关闭控制台（守护进程仍在后台运行，可用 stardust stop 停止）");
    if !addr.ip().is_loopback() && !allow_lan {
        crate::log_line("warn", "控制台绑定在非回环地址但未开启 --lan，非本机连接会被拒绝");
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
        if !peer.ip().is_loopback() && !allow_lan {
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
    let principal = resolve_principal(&paths, &token, provided.as_deref());
    let authorized = principal.is_some();
    if !authorized && provided.is_some() {
        // 轻微延迟，抬高在线暴力猜测令牌的成本
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    // 文件上传走流式落盘，不把整个请求体读进内存
    if method == "POST" && path == "/api/social/send-file" {
        if demo_readonly() {
            let body = serde_json::to_vec(&json!({"ok": false, "error": "演示节点为只读模式：禁止上传文件"})).unwrap();
            return respond(&mut wr, 403, "application/json; charset=utf-8", &body).await;
        }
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
        ("GET", "/") | ("GET", "/index.html") | ("GET", "/console") | ("GET", "/console/") | ("GET", "/standalone") | ("GET", "/standalone.html") => {
            // /standalone?standalone=<plugin>&token=... 复用同一外壳，前端只挂载单个子模块（独立窗口）
            respond(&mut wr, 200, "text/html; charset=utf-8", INDEX_HTML.as_bytes()).await
        }
        ("GET", "/footer.js") => {
            respond(&mut wr, 200, "application/javascript; charset=utf-8", FOOTER_JS.as_bytes()).await
        }
        // ---- Mobile / PWA (mobile web edition): static shell, no token required ----
        ("GET", "/mobile") | ("GET", "/mobile.html") | ("GET", "/m") => {
            respond(&mut wr, 200, "text/html; charset=utf-8", MOBILE_HTML.as_bytes()).await
        }
        ("GET", "/manifest.webmanifest") => {
            respond(&mut wr, 200, "application/manifest+json; charset=utf-8", MANIFEST_JSON.as_bytes()).await
        }
        ("GET", "/sw.js") => {
            // 版本号写进缓存名，升级后新 SW 会清掉旧外壳缓存；Service-Worker-Allowed 允许作用域覆盖整站。
            let body = SW_JS.replace("__VERSION__", env!("CARGO_PKG_VERSION"));
            respond_extra_headers(
                &mut wr, 200, "application/javascript; charset=utf-8",
                "Cache-Control: no-cache
Service-Worker-Allowed: /",
                body.as_bytes(),
            ).await
        }
        ("GET", "/icons/icon.svg") => respond_img(&mut wr, "image/svg+xml", ICON_SVG).await,
        ("GET", "/icons/icon-192.png") => respond_img(&mut wr, "image/png", ICON_192_PNG).await,
        ("GET", "/icons/icon-512.png") => respond_img(&mut wr, "image/png", ICON_512_PNG).await,
        ("GET", "/icons/icon-maskable-512.png") => respond_img(&mut wr, "image/png", ICON_MASKABLE_512_PNG).await,
        ("GET", "/apple-touch-icon.png") | ("GET", "/apple-touch-icon-precomposed.png") => respond_img(&mut wr, "image/png", APPLE_TOUCH_ICON_PNG).await,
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
            let cmd = req.get("cmd").and_then(Value::as_str).unwrap_or("");
            let is_admin = principal.as_ref().map(|p| p.admin).unwrap_or(false);
            if let Some(reason) = demo_guard(&req) {
                return respond(&mut wr, 403, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": reason, "demo_readonly": true})).unwrap()).await;
            }
            if !is_admin && ADMIN_RPC_CMDS.contains(&cmd) {
                let who = principal.as_ref().map(|p| p.name.as_str()).unwrap_or("?");
                return respond(&mut wr, 403, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": format!("权限不足：用户 {who} 无权执行 {cmd}，该操作需要管理员令牌")})).unwrap()).await;
            }
            let resp = match ipc::request(&paths, req).await {
                Ok(v) => v,
                Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
            };
            respond(&mut wr, 200, "application/json; charset=utf-8", &serde_json::to_vec(&resp).unwrap()).await
        }
        ("GET", "/api/lansync/status") => {
            if !authorized {
                return respond(&mut wr, 401, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "未授权：缺少或错误的访问令牌"})).unwrap()).await;
            }
            let v = lansync_status_json(&paths).await;
            respond(&mut wr, 200, "application/json; charset=utf-8", &serde_json::to_vec(&v).unwrap()).await
        }
        ("POST", "/api/lansync/config") => {
            if !authorized {
                return respond(&mut wr, 401, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "未授权：缺少或错误的访问令牌"})).unwrap()).await;
            }
            if !principal.as_ref().map(|p| p.admin).unwrap_or(false) || demo_readonly() {
                return respond(&mut wr, 403, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "权限不足：仅管理员可在非演示模式下修改同网络同步配置"})).unwrap()).await;
            }
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let resp = match save_lansync_config(&paths, &req) {
                Ok(cfg) => json!({"ok": true, "config": cfg}),
                Err(e) => json!({"ok": false, "error": e}),
            };
            respond(&mut wr, 200, "application/json; charset=utf-8", &serde_json::to_vec(&resp).unwrap()).await
        }
        ("POST", "/api/lansync/sync") => {
            if !authorized {
                return respond(&mut wr, 401, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "未授权：缺少或错误的访问令牌"})).unwrap()).await;
            }
            if !principal.as_ref().map(|p| p.admin).unwrap_or(false) || demo_readonly() {
                return respond(&mut wr, 403, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "权限不足：仅管理员可在非演示模式下触发同网络同步"})).unwrap()).await;
            }
            let resp = match spawn_lansync_sync(&paths) {
                Ok(()) => json!({"ok": true, "started": true}),
                Err(e) => json!({"ok": false, "error": e}),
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
            // 前端用 encodeURIComponent 编码（如 social%2F），这里必须先百分号解码再按逗号切分，
            // 否则 topics 会变成 ["social%2F"]，任何插件事件都无法匹配、SSE 永远收不到推送。
            let topics = parse_sse_topics(&query);
            sse_stream(&mut wr, &paths, topics).await
        }
        _ => respond(&mut wr, 404, "application/json; charset=utf-8", &serde_json::to_vec(&json!({"ok": false, "error": "not found"})).unwrap()).await,
    }
}

static LANSYNC_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 读取并校验 `<data-dir>/lansync.json`，返回 (dir, peer, token, mode, delete, concurrency, watch)。
fn read_lansync_cfg(paths: &Paths) -> Result<(String, String, String, String, bool, u64, u64), String> {
    let cfg_path = paths.root.join("lansync.json");
    let cfg: Value = std::fs::read(&cfg_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .filter(|v| v.is_object())
        .ok_or_else(|| "尚未配置同网络同步（缺少 lansync.json）".to_string())?;
    let dir = cfg.get("dir").and_then(Value::as_str).unwrap_or("").to_string();
    let peer = cfg.get("peer").and_then(Value::as_str).unwrap_or("").to_string();
    let token = cfg
        .get("token")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("STARDUST_LANSYNC_TOKEN").ok())
        .unwrap_or_default();
    if dir.trim().is_empty() || peer.trim().is_empty() {
        return Err("配置不完整：dir / peer 均不能为空".into());
    }
    crate::lansync::parse_peer(&peer)?;
    let mode = cfg.get("mode").and_then(Value::as_str).unwrap_or("both").to_string();
    if !matches!(mode.as_str(), "push" | "pull" | "both") {
        return Err("mode 只能是 push / pull / both".into());
    }
    let delete = cfg.get("delete").and_then(Value::as_bool).unwrap_or(false);
    let concurrency = cfg.get("concurrency").and_then(Value::as_u64).unwrap_or(8).clamp(1, 128);
    let watch = cfg.get("watch").and_then(Value::as_u64).unwrap_or(0).min(86_400);
    Ok((dir, peer, token, mode, delete, concurrency, watch))
}

/// 保存界面提交的同网络同步配置（token 留空表示沿用旧口令）。
fn save_lansync_config(paths: &Paths, req: &Value) -> Result<Value, String> {
    if !req.is_object() {
        return Err("请求体必须是 JSON 对象".into());
    }
    let dir = req.get("dir").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if dir.is_empty() || !std::path::Path::new(&dir).is_absolute() {
        return Err("本机目录必须是非空的绝对路径".into());
    }
    if !std::path::Path::new(&dir).is_dir() {
        return Err(format!("本机目录不存在或不是目录：{dir}"));
    }
    let peer = req.get("peer").and_then(Value::as_str).unwrap_or("").trim().trim_end_matches('/').to_string();
    crate::lansync::parse_peer(&peer)?;
    let mode = req.get("mode").and_then(Value::as_str).unwrap_or("both").to_string();
    if !matches!(mode.as_str(), "push" | "pull" | "both") {
        return Err("mode 只能是 push / pull / both".into());
    }
    let delete = req.get("delete").and_then(Value::as_bool).unwrap_or(false);
    let concurrency = req.get("concurrency").and_then(Value::as_u64).unwrap_or(8);
    if !(1..=128).contains(&concurrency) {
        return Err("并发数需在 1~128 之间".into());
    }
    let watch = req.get("watch").and_then(Value::as_u64).unwrap_or(60);
    if watch > 86_400 {
        return Err("后台定时间隔不能超过 86400 秒".into());
    }
    let new_token = req.get("token").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let old_token = read_lansync_cfg(paths).map(|x| x.2).unwrap_or_default();
    let token = if new_token.is_empty() { old_token } else { new_token };
    let cfg_path = paths.root.join("lansync.json");
    let out = json!({
        "dir": dir, "peer": peer, "token": token, "mode": mode,
        "delete": delete, "concurrency": concurrency, "watch": watch,
    });
    std::fs::write(&cfg_path, serde_json::to_vec_pretty(&out).map_err(|e| e.to_string())?)
        .map_err(|e| format!("保存 lansync.json 失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(json!({
        "dir": dir, "dir_exists": true, "peer": peer, "mode": mode,
        "delete": delete, "concurrency": concurrency, "watch": watch, "token_set": !token.is_empty(),
    }))
}

/// 立即在后台触发一次同网络同步（同一时刻只允许一个任务），进度会经 /v1/report 上报到对方并在界面轮询显示。
fn spawn_lansync_sync(paths: &Paths) -> Result<(), String> {
    let (dir, peer, token, mode, delete, concurrency, _watch) = read_lansync_cfg(paths)?;
    if dir.trim().is_empty() {
        return Err("配置缺少本机目录".into());
    }
    if token.trim().is_empty() {
        return Err("配置缺少访问口令".into());
    }
    if LANSYNC_RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Err("已有同网络同步任务正在运行，请等待本轮结束".into());
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            LANSYNC_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
            return Err(format!("无法定位主程序: {e}"));
        }
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("lansync").arg("sync").arg("--dir").arg(&dir).arg("--peer").arg(&peer).arg("--mode").arg(&mode).arg("--concurrency").arg(concurrency.to_string()).arg("--json");
    if delete {
        cmd.arg("--delete");
    }
    cmd.env("STARDUST_LANSYNC_TOKEN", &token);
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
                LANSYNC_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
            });
            Ok(())
        }
        Err(e) => {
            LANSYNC_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
            Err(format!("启动同步进程失败: {e}"))
        }
    }
}

/// 主程序控制台「同网络同步」面板的数据源：
/// 读取 `<data-dir>/lansync.json` 的同步配置，并实时向对方 `/v1/status` 查询；
/// 永远不回传口令明文，只返回 `token_set` 布尔值。
async fn lansync_status_json(paths: &Paths) -> Value {
    let cfg_path = paths.root.join("lansync.json");
    let cfg: Value = match std::fs::read(&cfg_path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        Some(v) if v.is_object() => v,
        _ => return json!({"ok": true, "configured": false}),
    };
    let dir = cfg.get("dir").and_then(Value::as_str).unwrap_or("").to_string();
    let peer = cfg.get("peer").and_then(Value::as_str).unwrap_or("").to_string();
    let token = cfg
        .get("token")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("STARDUST_LANSYNC_TOKEN").ok())
        .unwrap_or_default();
    let config = json!({
        "dir": dir,
        "dir_exists": !dir.is_empty() && std::path::Path::new(&dir).is_dir(),
        "peer": peer,
        "mode": cfg.get("mode").and_then(Value::as_str).unwrap_or("both"),
        "delete": cfg.get("delete").and_then(Value::as_bool).unwrap_or(false),
        "concurrency": cfg.get("concurrency").and_then(Value::as_u64).unwrap_or(8),
        "watch": cfg.get("watch").and_then(Value::as_u64).unwrap_or(0),
        "token_set": !token.trim().is_empty(),
    });
    if peer.trim().is_empty() {
        return json!({"ok": true, "configured": true, "reachable": false, "config": config, "error": "配置缺少 peer（对方地址）"});
    }
    match crate::lansync::query_status(&peer, &token).await {
        Ok(remote) => json!({"ok": true, "configured": true, "reachable": true, "config": config, "remote": remote}),
        Err(e) => json!({"ok": true, "configured": true, "reachable": false, "config": config, "error": e}),
    }
}

async fn respond_img<W: AsyncWriteExt + Unpin>(wr: &mut W, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    respond_extra_headers(wr, 200, content_type, "Cache-Control: public, max-age=86400", body).await
}

async fn respond<W: AsyncWriteExt + Unpin>(wr: &mut W, status: u16, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    respond_extra_headers(wr, status, content_type, "Cache-Control: no-store", body).await
}

async fn respond_extra_headers<W: AsyncWriteExt + Unpin>(
    wr: &mut W, status: u16, content_type: &str, cache_header: &str, body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{cache_header}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n\r\n",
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

/// 解析 `/api/events?topics=a%2F,b%2F` 的订阅主题列表（先解码再按逗号拆分）。
fn parse_sse_topics(query: &str) -> Vec<String> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "topics")
        .map(|(_, v)| pct_decode(v).split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default()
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
    // 浏览器会话 id：同一节点被多个浏览器共用时用于区分消息来源（仅透传，不参与加密/路由）
    let client_id: String = query_param(query, "client").unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(64).collect();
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
    if !client_id.is_empty() {
        args.push("--client".into());
        args.push(client_id);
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
    fn sse_topics_are_percent_decoded() {
        // 浏览器发送 encodeURIComponent("social/,sync/") = "social%2F%2Csync%2F"
        assert_eq!(parse_sse_topics("topics=social%2F%2Csync%2F&token=x"), vec!["social/".to_string(), "sync/".to_string()]);
        assert_eq!(parse_sse_topics("topics=social/"), vec!["social/".to_string()]);
        assert!(parse_sse_topics("token=x").is_empty());
    }

    #[test]
    fn pct_encode_keeps_unreserved() {
        assert_eq!(pct_encode_uri_component("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(pct_encode_uri_component("中文 1.png"), "%E4%B8%AD%E6%96%87%201.png");
    }

    #[test]
    fn demo_guard_blocks_mutations_and_allows_readonly() {
        assert!(demo_call_allowed("social", "channels"));
        assert!(!demo_call_allowed("social", "send"));
        assert!(!demo_call_allowed("social", "send-file"));
        assert!(!demo_call_allowed("assist", "mobile"));
        assert!(!demo_call_allowed("tunnel", "expose"));
        assert!(!demo_call_allowed("sync", "add"));
        assert!(!demo_call_allowed("unknown", "status"));
        assert!(DEMO_SAFE_RPC_CMDS.contains(&"status"));
        assert!(!DEMO_SAFE_RPC_CMDS.contains(&"plugin_load"));
        assert!(!DEMO_SAFE_RPC_CMDS.contains(&"config_set"));
        assert!(!DEMO_SAFE_RPC_CMDS.contains(&"stop"));
        assert!(!DEMO_SAFE_RPC_CMDS.contains(&"call"));
    }
}
