//! 星尘之网子程序：远程协助（Remote Assistance）。
//!
//! 设计（全部在本子模块内完成，不修改核心；通过核心通用能力注册到主程序）：
//! - 发起方（"我"）右键聊天对象或任意位置 → 发起远程协助：本机先启动一个只监听 127.0.0.1 的
//!   远程桌面网关（内置 Python 助手：浏览器实时 MJPEG 画面 + 鼠标/键盘注入），拿到本地服务地址；
//! - 发起方经星尘之网加密 gossip 向目标节点的 node_id 发送邀请（携带会话 sid 与一次性随机 token）；
//! - 目标节点收到邀请后点击「接受」，本子模块调用核心 `bridge_listen` 在本机开一个回环端口，
//!   把浏览器 HTTP 请求经加密 P2P 应用流转发到发起方的本地远程桌面服务；发起方收到 `stream_in`
//!   时校验 sid + token + 对端节点，通过后才把流接到本机远程桌面服务；
//! - 无需额外密码：接受动作本身就是授权；会话可随时结束（结束即杀掉本地助手并通知对端）。
//!
//! 该子模块默认不加载，由用户在控制台/CLI 按需加载；卸载时其界面、右键菜单与本地助手全部清理。

mod native;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use stardust_sdk::{eff_gossip_join, eff_gossip_send, eff_notify, eff_stream_close, Ctx, Host, Plugin};
use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const PLUGIN_NAME: &str = "assist";
const SIGNAL_DOMAIN: &str = "stardust.assist.signal.v1";
const INVITE_TTL_MS: u64 = 10 * 60 * 1000;
const HELPER_SRC: &str = include_str!("../helper/assist_helper.py");
const VIEWER_SRC: &str = include_str!("../helper/assist_viewer.py");

pub fn meta() -> Value {
    json!({
        "name": PLUGIN_NAME,
        "title": {"zh": "远程协助", "en": "Remote Assistance"},
        "description": {
            "zh": "远程协助：右键任意位置或聊天对象即可向对方发起邀请；对方点击接受后无需密码，通过加密 P2P 流实时查看并操作发起方桌面（本机启动远程桌面服务并映射）。",
            "en": "Remote assistance: right-click anywhere or a chat peer to invite them; once they accept, they can view and control the initiator's desktop in real time without a password over an encrypted P2P stream (a local remote-desktop service is started and mapped)."
        },
        "icon": "🤝",
        "category": "remote-access",
        "version": env!("CARGO_PKG_VERSION"),
        "upstream": "https://github.com/hktalent/stardust-net",
        "tags": ["remote", "assist", "desktop", "control", "screen", "p2p"],
        "default_loaded": false,
        "local_only": false,
        "needs_external_service": false,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub sid: String,
    /// host = 发起方（桌面被查看/操作）；viewer = 接受方（查看/操作对方桌面）
    pub role: String,
    pub peer: String,
    #[serde(default)]
    pub peer_nick: String,
    #[serde(default)]
    pub my_nick: String,
    #[serde(default)]
    pub note: String,
    /// pending | active | declined | ended | expired
    pub status: String,
    pub token: String,
    pub created_ms: u64,
    #[serde(default)]
    pub local_service: String,
    #[serde(default)]
    pub local_url: String,
    #[serde(default)]
    pub bridge_req: String,
    /// 发起方本机内置 TURN 中继地址（127.0.0.1:port），浏览器经第二条 P2P 流中继时使用。
    #[serde(default)]
    pub turn_service: String,
    /// 查看方本地 TURN 映射的 req_id。
    #[serde(default)]
    pub turn_bridge_req: String,
    /// 查看方本地 TURN 映射地址（127.0.0.1:port），通过 local_url 的 ?turn= 传给浏览器。
    #[serde(default)]
    pub local_turn: String,
    /// 会话类型：空 = 点对点协助；mobile = 手机配对码远程访问本机。
    #[serde(default)]
    pub kind: String,
    /// 手机访问配对码（仅 host 端内存/本地 kv 保存，不对外广播）。
    #[serde(default)]
    pub mobile_code: String,
    /// 手机可打开的远程桌面地址（http://<局域网IP>:port/m）。
    #[serde(default)]
    pub mobile_url: String,
    /// 公网配对入口（例如 https://sdn.51pwn.com/m），手机输入随机编号即可跨网配对。
    #[serde(default)]
    pub public_url: String,
    /// 仅查看模式：手机只能看画面，不能注入鼠标键盘、读写剪贴板或传文件。
    #[serde(default)]
    pub view_only: bool,
}

/// 校验 host:port 形式的本机/内网目标（仅允许回环或私有地址由策略决定，这里做基本格式校验）。
pub fn valid_target(t: &str) -> bool {
    let t = t.trim();
    let Some((host, port)) = t.rsplit_once(':') else { return false };
    if host.is_empty() || host.len() > 255 || host.contains(char::is_whitespace) {
        return false;
    }
    matches!(port.parse::<u16>(), Ok(p) if p > 0)
}

/// 校验节点 ID / 票据参数：非空、无空白、长度受限。
pub fn valid_peer_arg(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty() && s.len() <= 256 && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// 手机配对码：6~32 位字母数字，避免空白和易混淆控制字符。
pub fn valid_mobile_code(c: &str) -> bool {
    let c = c.trim();
    (6..=32).contains(&c.len()) && c.chars().all(|ch| ch.is_ascii_alphanumeric())
}

/// 生成 8 位数字随机编号（使用宿主 CSPRNG 提供的随机十六进制）。
pub fn gen_mobile_code(random_hex: &str) -> String {
    let b = random_hex.as_bytes();
    let mut out = String::with_capacity(8);
    for i in 0..8 {
        let v = b.get(i).copied().unwrap_or(b'0');
        out.push(char::from(b'0' + (v % 10)));
    }
    out
}

/// 本机局域网 IPv4（通过 UDP 路由查询得到，不实际发包）。
pub fn local_ipv4() -> String {
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(a) = sock.local_addr() {
                let ip = a.ip();
                if !ip.is_loopback() && !ip.is_unspecified() {
                    return ip.to_string();
                }
            }
        }
    }
    "127.0.0.1".to_string()
}

/// 从参数列表中解析 `--flag value` / 位置参数。
fn parse_args(args: &[String], flags: &[&str]) -> (Vec<String>, BTreeMap<String, String>) {
    parse_args_ex(args, flags, &[])
}

/// 解析 `--key value`（value_flags）与无值开关（bool_flags）；布尔开关不会吞掉后面的 `--public` 等选项。
fn parse_args_ex(args: &[String], value_flags: &[&str], bool_flags: &[&str]) -> (Vec<String>, BTreeMap<String, String>) {
    let mut pos = Vec::new();
    let mut map = BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(k) = a.strip_prefix("--") {
            if bool_flags.contains(&k) {
                map.insert(k.to_string(), "1".into());
            } else if value_flags.contains(&k) {
                match args.get(i + 1) {
                    Some(v) if !v.starts_with("--") => {
                        map.insert(k.to_string(), v.clone());
                        i += 2;
                        continue;
                    }
                    _ => {
                        map.insert(k.to_string(), "1".into());
                    }
                }
            } else {
                map.insert(k.to_string(), "1".into());
            }
        } else {
            pos.push(a.clone());
        }
        i += 1;
    }
    (pos, map)
}

fn pick_free_port() -> Result<u16, String> {
    let l = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| format!("分配本地端口失败: {e}"))?;
    let p = l.local_addr().map_err(|e| e.to_string())?.port();
    drop(l);
    Ok(p)
}

fn python_bin() -> Result<String, String> {
    for name in ["python3", "python"] {
        if Command::new(name)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            return Ok(name.to_string());
        }
    }
    Err("未找到 python3/python：远程协助的本地网关需要 Python 3（macOS/Linux 通常自带；Windows 请安装 python3）".into())
}

pub struct AssistPlugin {
    host: Host,
    topic: String,
    sessions: BTreeMap<String, Session>,
    children: BTreeMap<String, Child>,
    natives: BTreeMap<String, native::NativeHandle>,
    tick: u64,
    last_prune_ms: u64,
}

impl AssistPlugin {
    fn node_id(&self) -> String {
        self.host.node_info().get("node_id").and_then(Value::as_str).unwrap_or("").to_string()
    }

    fn save(&self) {
        let list: Vec<&Session> = self.sessions.values().collect();
        self.host.kv_set("sessions", &json!(list));
    }

    fn now(&self) -> u64 {
        self.host.now_ms()
    }

    fn signal(&self, cx: &mut Ctx, kind: &str, sess: &Session) {
        let mut v = json!({
            "t": kind,
            "to": sess.peer,
            "from": self.node_id(),
            "sid": sess.sid,
            "ts": self.now(),
        });
        if kind == "invite" {
            v["token"] = json!(sess.token);
            v["nick"] = json!(sess.my_nick);
            v["note"] = json!(sess.note);
            v["service"] = json!("local-remote-desktop");
        }
        cx.effect(eff_gossip_send(&self.topic, v));
    }

    fn spawn_helper(&mut self, sid: &str, token: &str, mobile_code: Option<&str>, relay_url: Option<&str>, view_only: bool) -> Result<(String, String, Child), String> {
        let dir = std::path::PathBuf::from(self.host.storage_dir());
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建子模块数据目录失败: {e}"))?;
        let script = dir.join("assist_helper.py");
        let changed = std::fs::read_to_string(&script).map(|s| s != HELPER_SRC).unwrap_or(true);
        if changed {
            let mut f = std::fs::File::create(&script).map_err(|e| format!("写入远程助手脚本失败: {e}"))?;
            f.write_all(HELPER_SRC.as_bytes()).map_err(|e| format!("写入远程助手脚本失败: {e}"))?;
        }
        let py = python_bin()?;
        // 原生媒体引擎：抓屏/JPEG 编码/输入注入在 Rust 进程内完成；失败时回退 Python 助手。
        let native = if native::supported() {
            match native::start(view_only) {
                Ok(h) => Some(h),
                Err(e) => { self.host.log("warn", &format!("[assist] Rust 原生媒体引擎启动失败，将使用回退引擎: {e}")); None }
            }
        } else { None };
        let port = pick_free_port()?;
        let turn_port = pick_free_port()?;
        let mut cmd = Command::new(&py);
        cmd.arg(&script)
            .arg("--port")
            .arg(port.to_string())
            .arg("--turn-port")
            .arg(turn_port.to_string())
            .arg("--turn-user")
            .arg(sid)
            .arg("--turn-pass")
            .arg(token);
        let mut relay_status_path: Option<std::path::PathBuf> = None;
        if view_only {
            cmd.arg("--view-only");
        }
        if let Some(h) = &native {
            cmd.arg("--native-url").arg(h.base_url()).arg("--native-token").arg(h.token());
        }
        if let Some(code) = mobile_code {
            // 手机模式：显式监听所有网卡，配对码开启后才允许访问画面/输入接口。
            cmd.arg("--bind").arg("0.0.0.0").arg("--mobile-code").arg(code);
            if let Some(url) = relay_url {
                // 公网配对：由本机助手主动连到 demo 中继登记随机编号，手机无需直连本机端口。
                let sp = dir.join(format!("relay-{sid}.json"));
                let _ = std::fs::remove_file(&sp);
                // 审批控制目录：助手写入待确认列表，主界面写入批准/拒绝命令，由助手转交中继。
                let ctl = self.relay_ctl_dir(sid);
                let _ = std::fs::remove_dir_all(&ctl);
                let _ = std::fs::create_dir_all(&ctl);
                cmd.arg("--relay-url").arg(url)
                    .arg("--relay-code").arg(code)
                    .arg("--relay-status-file").arg(&sp)
                    .arg("--relay-ctl-dir").arg(&ctl);
                relay_status_path = Some(sp);
            }
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("启动本地远程桌面服务失败（{py}）: {e}"))?;
        // 等待本地 HTTP 服务与内置 TURN 中继就绪（最多 8 秒，兼容较慢的 Python 启动环境）
        let deadline = Instant::now() + Duration::from_millis(8000);
        let mut ready_http = false;
        let mut ready_turn = false;
        while Instant::now() < deadline {
            if let Ok(Some(st)) = child.try_wait() {
                return Err(format!("本地远程桌面服务启动后立即退出（状态 {st}），请确认 Python 可用"));
            }
            for (p, flag) in [(port, &mut ready_http), (turn_port, &mut ready_turn)] {
                if !*flag
                    && std::net::TcpStream::connect_timeout(
                        &format!("127.0.0.1:{p}").parse().unwrap(),
                        Duration::from_millis(120),
                    )
                    .is_ok()
                {
                    *flag = true;
                }
            }
            if ready_http && ready_turn {
                break;
            }
            std::thread::sleep(Duration::from_millis(60));
        }
        if !ready_http {
            let _ = child.kill();
            let _ = child.wait();
            return Err("本地远程桌面服务在 8 秒内未就绪".into());
        }
        if let Some(sp) = relay_status_path {
            // 等待助手把随机编号登记到公网配对中继（demo）；失败则直接回滚，避免界面显示一个连不上的编号。
            let deadline = Instant::now() + Duration::from_millis(10000);
            let mut relay_state: Option<Value> = None;
            while Instant::now() < deadline {
                if let Ok(Some(st)) = child.try_wait() {
                    return Err(format!("本地助手中继客户端提前退出（状态 {st}）"));
                }
                if let Ok(txt) = std::fs::read_to_string(&sp) {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        relay_state = Some(v);
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            match relay_state {
                Some(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => {}
                Some(v) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let msg = v.get("error").and_then(Value::as_str).unwrap_or("未知错误");
                    return Err(format!("公网配对注册失败：{msg}"));
                }
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("公网配对服务注册超时，请检查网络后重试".into());
                }
            }
        }
        let engine = if native.is_some() { "rust-native" } else { "python" };
        if let Some(h) = native {
            self.natives.insert(sid.to_string(), h);
        }
        self.host.log("info", &format!("[assist] 本地远程桌面服务已启动 sid={sid} -> 127.0.0.1:{port}，TURN 中继 127.0.0.1:{turn_port}（就绪={ready_turn}，媒体引擎={engine}）"));
        Ok((format!("127.0.0.1:{port}"), if ready_turn { format!("127.0.0.1:{turn_port}") } else { String::new() }, child))
    }

    fn relay_ctl_dir(&self, sid: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(self.host.storage_dir()).join(format!("relay-ctl-{sid}"))
    }

    fn relay_pending_for(&self, sid: &str) -> Vec<Value> {
        let fp = self.relay_ctl_dir(sid).join("relay-pending.json");
        let Ok(txt) = std::fs::read_to_string(fp) else { return Vec::new() };
        let Ok(v) = serde_json::from_str::<Value>(&txt) else { return Vec::new() };
        v.get("pending").and_then(Value::as_array).cloned().unwrap_or_default()
    }

    fn cmd_approval(&mut self, args: &[String], allow: bool) -> Result<Value, String> {
        let sid = args.first().ok_or("用法: assist mobile-approve <sid> <peer>")?;
        let peer = args.get(1).ok_or("缺少待确认连接的 peer")?;
        if peer.is_empty() || peer.len() > 64 || !peer.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err("非法的连接标识".into());
        }
        let Some(s) = self.sessions.get(sid) else { return Err(format!("未找到手机会话 {sid}")) };
        if s.kind != "mobile" || s.public_url.is_empty() {
            return Err("该会话不是公网手机远程".into());
        }
        let ctl = self.relay_ctl_dir(sid);
        std::fs::create_dir_all(&ctl).map_err(|e| format!("创建审批目录失败: {e}"))?;
        let fp = ctl.join(format!("cmd-{peer}.json"));
        let tmp = ctl.join(format!("cmd-{peer}.json.tmp"));
        std::fs::write(&tmp, json!({"peer": peer, "allow": allow}).to_string()).map_err(|e| format!("写入审批命令失败: {e}"))?;
        std::fs::rename(&tmp, &fp).map_err(|e| format!("提交审批命令失败: {e}"))?;
        Ok(json!({"ok": true, "sid": sid, "peer": peer, "approved": allow}))
    }

    fn kill_helper(&mut self, sid: &str) {
        if let Some(h) = self.natives.remove(sid) {
            h.stop();
        }
        if let Some(mut c) = self.children.remove(sid) {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn cmd_invite(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let (pos, flags) = parse_args(args, &["note", "target", "nick", "peer"]);
        let peer = flags.get("peer").cloned().or_else(|| pos.first().cloned()).ok_or(
            "用法: assist invite <对方节点ID> [--note 说明] [--target host:port] [--nick 我的昵称]",
        )?;
        let peer = peer.trim().to_string();
        if !valid_peer_arg(&peer) {
            return Err("对方设备号 非法（应为 64 位设备号或邀请链接，不能含空白）".into());
        }
        // 同一对端已有未结束的主动会话：直接返回，避免重复启动多个本地服务
        if let Some(s) = self.sessions.values().find(|s| s.role == "host" && s.peer == peer && matches!(s.status.as_str(), "pending" | "active")) {
            return Ok(self.session_view(s));
        }
        let sid = format!("as-{}", self.host.random_hex(6));
        let token = self.host.random_hex(16);
        let me = self.node_id();
        let nick = flags.get("nick").cloned().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| format!("节点 {}", me.chars().take(8).collect::<String>()));
        let (service, turn_service, child) = if let Some(t) = flags.get("target") {
            let t = t.trim().to_string();
            if !valid_target(&t) {
                return Err(format!("--target 格式应为 host:port，例如 127.0.0.1:5900（收到 {t}）"));
            }
            (t, String::new(), None)
        } else {
            let (target, turn, child) = self.spawn_helper(&sid, &token, None, None, false)?;
            (target, turn, Some(child))
        };
        let sess = Session {
            sid: sid.clone(),
            role: "host".into(),
            peer,
            peer_nick: String::new(),
            my_nick: nick,
            note: flags.get("note").cloned().unwrap_or_default().chars().take(200).collect(),
            status: "pending".into(),
            token,
            created_ms: self.now(),
            local_service: service,
            local_url: String::new(),
            bridge_req: String::new(),
            turn_service,
            turn_bridge_req: String::new(),
            local_turn: String::new(),
            kind: String::new(),
            mobile_code: String::new(),
            mobile_url: String::new(),
            public_url: String::new(),
            view_only: false,
        };
        if let Some(c) = child {
            self.children.insert(sid.clone(), c);
        }
        self.sessions.insert(sid.clone(), sess.clone());
        self.save();
        self.signal(cx, "invite", &sess);
        cx.effect(eff_notify("assist/sessions", json!({"action": "invited", "sid": sid, "peer": sess.peer})));
        let mut out = self.session_view(&sess);
        out["message"] = json!("已向对方发送远程协助邀请；对方点击「接受」后即可无需密码实时查看/操作本机");
        Ok(out)
    }

    /// 开启“手机远程访问”：生成/设置配对码，启动仅本机/局域网可访问的移动端远程桌面网关。
    fn cmd_mobile(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let (pos, flags) = parse_args_ex(args, &["code", "public"], &["view-only"]);
        let view_only = flags.contains_key("view-only");
        let relay_url: Option<String> = match flags.get("public").map(|s| s.trim()) {
            None => None,
            Some("") | Some("1") => Some("https://sdn.51pwn.com".to_string()),
            Some(u) => {
                if u.len() > 200 || u.chars().any(|c| c.is_whitespace() || c.is_control())
                    || !(u.starts_with("https://") || u.starts_with("http://"))
                {
                    return Err("--public 需为 http:// 或 https:// 开头的配对服务地址，例如 https://sdn.51pwn.com".into());
                }
                Some(u.trim_end_matches('/').to_string())
            }
        };
        let code = if let Some(c) = flags.get("code").or_else(|| pos.first()) {
            let c = c.trim().to_string();
            if !valid_mobile_code(&c) {
                return Err("配对码需为 6~32 位字母或数字".into());
            }
            if relay_url.is_some() && c.len() < 8 {
                return Err("公网随机编号至少 8 位，避免被枚举；留空会自动生成 8 位随机编号".into());
            }
            c
        } else {
            gen_mobile_code(&self.host.random_hex(16))
        };
        // 同一时间保留一个手机会话：先把旧的手机会话结束并释放端口
        let old: Vec<String> = self.sessions.values()
            .filter(|s| s.kind == "mobile" && matches!(s.status.as_str(), "pending" | "active"))
            .map(|s| s.sid.clone()).collect();
        for sid in old {
            let _ = self.cmd_end(&sid, cx);
        }
        let sid = format!("mb-{}", self.host.random_hex(6));
        let token = self.host.random_hex(16);
        let (target, turn_service, child) = self.spawn_helper(&sid, &token, Some(&code), relay_url.as_deref(), view_only)?;
        let port = target.rsplit(':').next().unwrap_or("0").to_string();
        let mobile_url = format!("http://{}:{}/m", local_ipv4(), port);
        let public_url = relay_url.as_ref().map(|u| format!("{u}/m")).unwrap_or_default();
        let me = self.node_id();
        let sess = Session {
            sid: sid.clone(),
            role: "host".into(),
            peer: String::new(),
            peer_nick: "手机".into(),
            my_nick: format!("节点 {}", me.chars().take(8).collect::<String>()),
            note: "手机远程访问".into(),
            status: "active".into(),
            token,
            created_ms: self.now(),
            local_service: target,
            local_url: String::new(),
            bridge_req: String::new(),
            turn_service,
            turn_bridge_req: String::new(),
            local_turn: String::new(),
            kind: "mobile".into(),
            mobile_code: code,
            mobile_url,
            public_url,
            view_only,
        };
        self.children.insert(sid.clone(), child);
        self.sessions.insert(sid.clone(), sess.clone());
        self.save();
        cx.effect(eff_notify("assist/sessions", json!({"action": "mobile_started", "sid": sid, "mobile_url": sess.mobile_url})));
        let mut out = self.session_view(&sess);
        let mode = if view_only { "（仅查看模式）" } else { "" };
        out["message"] = if sess.public_url.is_empty() {
            json!(format!("手机远程已开启{mode}：同一 Wi-Fi 下用手机打开下方地址并输入配对码；跨网可改用「开启公网手机远程（无需域名）」"))
        } else {
            json!(format!("公网手机远程已开启{mode}：手机跨网打开 {} 输入随机编号 {} 发起连接，需要在本页面点击「批准」后手机才能看到画面；同一 Wi-Fi 也可打开下方局域网地址", sess.public_url, sess.mobile_code))
        };
        Ok(out)
    }

    /// 命令行查看器：按对码加入公网配对中继，启动原生 Tk 窗口（可捕获应用级快捷键）。
    fn cmd_join(&mut self, args: &[String], _cx: &mut Ctx) -> Result<Value, String> {
        let (pos, flags) = parse_args(args, &["code", "server"]);
        let code = flags.get("code").cloned().or_else(|| pos.first().cloned())
            .ok_or("用法: assist join <对码> [--server https://sdn.51pwn.com]")?;
        let code = code.trim().to_string();
        if !valid_mobile_code(&code) || code.len() < 6 {
            return Err("对码需为 6~32 位字母或数字（家里电脑「开启公网手机远程」后显示的 8 位编号）".into());
        }
        let server = flags.get("server").cloned().unwrap_or_else(|| "https://sdn.51pwn.com".to_string());
        let server = server.trim().trim_end_matches('/').to_string();
        if server.len() > 200 || server.chars().any(|c| c.is_whitespace() || c.is_control())
            || !(server.starts_with("https://") || server.starts_with("http://"))
        {
            return Err("--server 需为 http:// 或 https:// 开头的配对服务地址".into());
        }
        let dir = std::path::PathBuf::from(self.host.storage_dir());
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建子模块数据目录失败: {e}"))?;
        let script = dir.join("assist_viewer.py");
        let changed = std::fs::read_to_string(&script).map(|s| s != VIEWER_SRC).unwrap_or(true);
        if changed {
            let mut f = std::fs::File::create(&script).map_err(|e| format!("写入命令行查看器脚本失败: {e}"))?;
            f.write_all(VIEWER_SRC.as_bytes()).map_err(|e| format!("写入命令行查看器脚本失败: {e}"))?;
        }
        let py = python_bin()?;
        let mut cmd = Command::new(&py);
        cmd.arg(&script).arg("--code").arg(&code).arg("--server").arg(&server)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let child = cmd.spawn().map_err(|e| format!("启动命令行远程协助窗口失败: {e}"))?;
        Ok(json!({
            "ok": true, "code": code, "server": server, "pid": child.id(),
            "message": format!("已启动原生远程协助窗口（对码 {code}）；窗口内点击画面后可直接按快捷键，关闭窗口即结束"),
        }))
    }

    fn cmd_accept(&mut self, sid: &str, cx: &mut Ctx) -> Result<Value, String> {
        let Some(s) = self.sessions.get(sid).cloned() else { return Err(format!("未找到远程协助会话 {sid}")) };
        if s.role != "viewer" || s.status != "pending" {
            return Err(format!("会话 {sid} 当前状态为 {}，无法接受", s.status));
        }
        let req_id = format!("assist-{}-{}", sid, self.now());
        let resp = self.host.call(json!({
            "op": "bridge_listen",
            "req_id": req_id,
            "bind": "127.0.0.1:0",
            "peer": s.peer,
            "plugin": PLUGIN_NAME,
            "proto": "assist",
            "meta": {"sid": sid, "token": s.token},
        }));
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(format!("建立本地远程协助映射失败: {}", resp.get("error").cloned().unwrap_or(Value::Null)));
        }
        let addr = resp.pointer("/data/addr").and_then(Value::as_str).unwrap_or("").to_string();
        if addr.is_empty() {
            return Err("核心未返回本地映射地址".into());
        }
        // 第二条 P2P 映射：把发起方内置 TURN 中继（仅 TCP）暴露到查看方本机，供浏览器在 NAT 不通时中继
        let mut local_turn = String::new();
        let mut turn_req_id = String::new();
        if !s.turn_service.is_empty() {
            let treq = format!("assist-turn-{}-{}", sid, self.now());
            let tresp = self.host.call(json!({
                "op": "bridge_listen",
                "req_id": treq,
                "bind": "127.0.0.1:0",
                "peer": s.peer,
                "plugin": PLUGIN_NAME,
                "proto": "assist",
                "meta": {"sid": sid, "token": s.token, "kind": "turn"},
            }));
            if tresp.get("ok").and_then(Value::as_bool) == Some(true) {
                let taddr = tresp.pointer("/data/addr").and_then(Value::as_str).unwrap_or("").to_string();
                if !taddr.is_empty() {
                    local_turn = taddr.replace("0.0.0.0", "127.0.0.1");
                    turn_req_id = treq;
                }
            }
        }
        let sess = self.sessions.get_mut(sid).unwrap();
        sess.status = "active".into();
        // 优先用 127.0.0.1 形式给浏览器；?turn= 告知浏览器可用的本地 TURN 中继地址与一次性凭证
        let base = format!("http://{}", addr.replace("0.0.0.0", "127.0.0.1"));
        sess.local_url = if local_turn.is_empty() {
            base
        } else {
            format!("{base}/?turn={local_turn}&tu={sid}&tp={}", s.token)
        };
        sess.bridge_req = req_id;
        sess.turn_bridge_req = turn_req_id;
        sess.local_turn = local_turn;
        let sess = sess.clone();
        self.save();
        self.signal(cx, "accept", &sess);
        cx.effect(eff_notify("assist/sessions", json!({"action": "accepted", "sid": sid, "url": sess.local_url})));
        Ok(self.session_view(&sess))
    }

    fn cmd_end(&mut self, sid: &str, cx: &mut Ctx) -> Result<Value, String> {
        let Some(mut s) = self.sessions.get(sid).cloned() else { return Err(format!("未找到远程协助会话 {sid}")) };
        self.kill_helper(sid);
        if !s.bridge_req.is_empty() {
            let _ = self.host.call(json!({"op": "bridge_close", "req_id": s.bridge_req}));
            s.bridge_req.clear();
        }
        if !s.turn_bridge_req.is_empty() {
            let _ = self.host.call(json!({"op": "bridge_close", "req_id": s.turn_bridge_req}));
            s.turn_bridge_req.clear();
        }
        s.status = "ended".into();
        self.sessions.insert(sid.to_string(), s.clone());
        self.save();
        self.signal(cx, "end", &s);
        cx.effect(eff_notify("assist/sessions", json!({"action": "ended", "sid": sid})));
        Ok(self.session_view(&s))
    }

    fn session_view(&self, s: &Session) -> Value {
        let mut v = json!({
            "sid": s.sid,
            "role": s.role,
            "peer": s.peer,
            "peer_nick": s.peer_nick,
            "my_nick": s.my_nick,
            "note": s.note,
            "status": s.status,
            "created_ms": s.created_ms,
            "local_service": s.local_service,
            "local_url": s.local_url,
            "bridge_req": s.bridge_req,
            "local_turn": s.local_turn,
            "turn_ready": !s.turn_service.is_empty(),
            "kind": s.kind,
        });
        if s.kind == "mobile" {
            v["mobile_url"] = json!(s.mobile_url);
            v["mobile_code"] = json!(s.mobile_code);
            v["public_url"] = json!(s.public_url);
            v["view_only"] = json!(s.view_only);
            if !s.public_url.is_empty() {
                v["pending"] = json!(self.relay_pending_for(&s.sid));
            }
        }
        if s.role == "viewer" {
            v["remote"] = json!(s.peer);
        }
        v
    }

    fn cmd_sessions(&self) -> Value {
        let me = self.node_id();
        let mut items: Vec<Value> = self.sessions.values().map(|s| self.session_view(s)).collect();
        items.sort_by(|a, b| b["created_ms"].as_u64().unwrap_or(0).cmp(&a["created_ms"].as_u64().unwrap_or(0)));
        json!({"node_id": me, "sessions": items, "count": items.len()})
    }

    fn handle_gossip(&mut self, from: &str, data: &Value, cx: &mut Ctx) {
        let me = self.node_id();
        let Some(kind) = data.get("t").and_then(Value::as_str) else { return };
        let to = data.get("to").and_then(Value::as_str).unwrap_or("");
        if to != me || from.is_empty() || from == me {
            return;
        }
        let sid = data.get("sid").and_then(Value::as_str).unwrap_or("").to_string();
        if sid.is_empty() || sid.len() > 64 || !sid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return;
        }
        match kind {
            "invite" => {
                let token = data.get("token").and_then(Value::as_str).unwrap_or("").to_string();
                if token.len() < 16 || token.len() > 128 {
                    return;
                }
                if self.sessions.contains_key(&sid) {
                    return;
                }
                let sess = Session {
                    sid: sid.clone(),
                    role: "viewer".into(),
                    peer: from.to_string(),
                    peer_nick: data.get("nick").and_then(Value::as_str).unwrap_or("").chars().take(64).collect(),
                    my_nick: String::new(),
                    note: data.get("note").and_then(Value::as_str).unwrap_or("").chars().take(200).collect(),
                    status: "pending".into(),
                    token,
                    created_ms: self.now(),
                    local_service: String::new(),
                    local_url: String::new(),
                    bridge_req: String::new(),
                    turn_service: String::new(),
                    turn_bridge_req: String::new(),
                    local_turn: String::new(),
                    kind: String::new(),
                    mobile_code: String::new(),
                    mobile_url: String::new(),
                    public_url: String::new(),
                    view_only: false,
                };
                self.sessions.insert(sid.clone(), sess.clone());
                self.save();
                self.host.log("info", &format!("[assist] 收到来自 {from} 的远程协助邀请 sid={sid}"));
                cx.effect(eff_notify("assist/invite", json!({
                    "sid": sid, "from": from, "nickname": sess.peer_nick, "note": sess.note, "ts_ms": sess.created_ms
                })));
            }
            "accept" => {
                if let Some(s) = self.sessions.get_mut(&sid) {
                    if s.role == "host" && s.peer == from && matches!(s.status.as_str(), "pending" | "active") {
                        s.status = "active".into();
                        let ev = json!({"action": "accepted", "sid": sid, "peer": from});
                        self.save();
                        cx.effect(eff_notify("assist/sessions", ev));
                    }
                }
            }
            "decline" => {
                if let Some(s) = self.sessions.get_mut(&sid) {
                    if s.role == "host" && s.peer == from && s.status == "pending" {
                        s.status = "declined".into();
                        self.kill_helper(&sid);
                        let ev = json!({"action": "declined", "sid": sid, "peer": from});
                        self.save();
                        cx.effect(eff_notify("assist/sessions", ev));
                    }
                }
            }
            "end" => {
                let mut had = false;
                if let Some(s) = self.sessions.get_mut(&sid) {
                    if s.peer == from && s.status != "ended" {
                        s.status = "ended".into();
                        had = true;
                    }
                }
                if had {
                    self.kill_helper(&sid);
                    if let Some(req) = self.sessions.get(&sid).map(|s| s.bridge_req.clone()) {
                        if !req.is_empty() {
                            let _ = self.host.call(json!({"op": "bridge_close", "req_id": req}));
                        }
                    }
                    if let Some(treq) = self.sessions.get(&sid).map(|s| s.turn_bridge_req.clone()) {
                        if !treq.is_empty() {
                            let _ = self.host.call(json!({"op": "bridge_close", "req_id": treq}));
                        }
                    }
                    self.save();
                    cx.effect(eff_notify("assist/sessions", json!({"action": "ended", "sid": sid, "peer": from})));
                }
            }
            _ => {}
        }
    }

    fn handle_stream_in(&mut self, handle: u64, peer: &str, proto: &str, meta: &Value, cx: &mut Ctx) {
        if proto != "assist" {
            cx.effect(eff_stream_close(handle));
            return;
        }
        let sid = meta.get("sid").and_then(Value::as_str).unwrap_or("");
        let token = meta.get("token").and_then(Value::as_str).unwrap_or("");
        let want_turn = meta.get("kind").and_then(Value::as_str) == Some("turn");
        let found = self.sessions.values().find(|s| {
            s.role == "host" && s.sid == sid && s.token == token && s.peer == peer && matches!(s.status.as_str(), "pending" | "active")
        }).cloned();
        match found {
            Some(mut s) => {
                let target = if want_turn {
                    if s.turn_service.is_empty() { return cx.effect(eff_stream_close(handle)); }
                    s.turn_service.clone()
                } else {
                    s.local_service.clone()
                };
                if s.status == "pending" && !want_turn {
                    s.status = "active".into();
                    self.sessions.insert(sid.to_string(), s.clone());
                    self.save();
                    cx.effect(eff_notify("assist/sessions", json!({"action": "accepted", "sid": sid, "peer": peer})));
                }
                self.host.log("info", &format!("[assist] 已授权对端 {peer} 的远程协助流 #{handle}（{}）-> {target}", if want_turn { "turn" } else { "http" }));
                cx.effect(json!({"effect": "stream_connect_tcp", "handle": handle, "target": target}));
                if !want_turn {
                    cx.effect(eff_notify("assist/active", json!({"sid": sid, "from": peer, "service": s.local_service})));
                }
            }
            None => {
                self.host.log("warn", &format!("[assist] 拒绝未授权/已结束的远程协助流 #{handle}（来自 {peer}，sid={sid}）"));
                cx.effect(eff_stream_close(handle));
            }
        }
    }

    fn prune(&mut self, cx: &mut Ctx) {
        let now = self.now();
        let mut changed = false;
        let expired: Vec<String> = self
            .sessions
            .values()
            .filter(|s| s.status == "pending" && now.saturating_sub(s.created_ms) > INVITE_TTL_MS)
            .map(|s| s.sid.clone())
            .collect();
        for sid in expired {
            if let Some(s) = self.sessions.get_mut(&sid) {
                s.status = "expired".into();
                changed = true;
            }
            self.kill_helper(&sid);
        }
        // 清理很早以前结束的会话，避免列表无限增长
        let before = self.sessions.len();
        self.sessions.retain(|_, s| {
            !(matches!(s.status.as_str(), "ended" | "declined" | "expired") && now.saturating_sub(s.created_ms) > 24 * 3600 * 1000)
        });
        if changed || self.sessions.len() != before {
            self.save();
            cx.effect(eff_notify("assist/sessions", json!({"action": "pruned", "count": self.sessions.len()})));
        }
    }
}

impl Drop for AssistPlugin {
    fn drop(&mut self) {
        for (_, mut c) in std::mem::take(&mut self.children) {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Plugin for AssistPlugin {
    fn new(host: Host) -> Self {
        let topic = host.topic(SIGNAL_DOMAIN, &[]);
        let stored: Vec<Session> = serde_json::from_value(host.kv_get("sessions")).unwrap_or_default();
        let mut sessions = BTreeMap::new();
        for mut s in stored {
            // 守护进程重启后本地助手/映射已不存在：未结束会话统一标记为 ended
            if !matches!(s.status.as_str(), "ended" | "declined" | "expired") {
                s.status = "ended".into();
            }
            sessions.insert(s.sid.clone(), s);
        }
        AssistPlugin { host, topic, sessions, children: BTreeMap::new(), natives: BTreeMap::new(), tick: 0, last_prune_ms: 0 }
    }

    fn command(&mut self, cmd: &str, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        match cmd {
            "meta" => Ok(meta()),
            "ui" => Ok(ui_bundle()),
            "info" => Ok(json!({
                "name": PLUGIN_NAME,
                "node_id": self.node_id(),
                "version": env!("CARGO_PKG_VERSION"),
                "upstream": "https://github.com/hktalent/stardust-net",
            })),
            "invite" => self.cmd_invite(args, cx),
            "mobile" | "phone" => self.cmd_mobile(args, cx),
            "join" | "connect" => self.cmd_join(args, cx),
            "accept" => {
                let sid = args.first().ok_or("用法: assist accept <sid>")?;
                self.cmd_accept(sid, cx)
            }
            "decline" => {
                let sid = args.first().ok_or("用法: assist decline <sid>")?;
                let Some(s) = self.sessions.get(sid).cloned() else { return Err(format!("未找到会话 {sid}")) };
                if s.role != "viewer" || s.status != "pending" {
                    return Err("只能拒绝待接受的邀请".into());
                }
                let mut s2 = s.clone();
                s2.status = "declined".into();
                self.sessions.insert(sid.clone(), s2.clone());
                self.save();
                self.signal(cx, "decline", &s2);
                cx.effect(eff_notify("assist/sessions", json!({"action": "declined", "sid": sid})));
                Ok(self.session_view(&s2))
            }
            "end" | "stop" | "close" => {
                let sid = args.first().ok_or("用法: assist end <sid>")?;
                self.cmd_end(sid, cx)
            }
            "mobile-approve" => self.cmd_approval(args, true),
            "mobile-deny" => self.cmd_approval(args, false),
            "sessions" | "list" | "ls" => Ok(self.cmd_sessions()),
            other => Err(format!("未知命令: {other}（可用: invite, join/connect, accept, decline, mobile, mobile-approve, mobile-deny, end, sessions, info, meta, ui）")),
        }
    }

    fn on_start(&mut self, cx: &mut Ctx) {
        cx.effect(eff_gossip_join(&self.topic));
    }

    fn on_event(&mut self, ev: &Value, cx: &mut Ctx) {
        match ev.get("type").and_then(Value::as_str) {
            Some("gossip") => {
                let from = ev.get("from").and_then(Value::as_str).unwrap_or("");
                if let Some(data) = ev.get("data") {
                    self.handle_gossip(from, data, cx);
                }
            }
            Some("stream_in") => {
                let handle = ev.get("handle").and_then(Value::as_u64).unwrap_or(0);
                let peer = ev.get("peer").and_then(Value::as_str).unwrap_or("");
                let proto = ev.get("proto").and_then(Value::as_str).unwrap_or("");
                let meta = ev.get("meta").cloned().unwrap_or(Value::Null);
                self.handle_stream_in(handle, peer, proto, &meta, cx);
            }
            Some("tick") => {
                self.tick += 1;
                if self.tick % 2 == 0 && self.now().saturating_sub(self.last_prune_ms) >= 2000 {
                    self.last_prune_ms = self.now();
                    self.prune(cx);
                }
            }
            _ => {}
        }
    }
}

pub fn ui_bundle() -> Value {
    let i18n: Value = serde_json::from_str(include_str!("../ui/ui.i18n.json"))
        .unwrap_or_else(|_| json!({"zh": {}, "en": {}}));
    json!({
        "id": PLUGIN_NAME,
        "order": 25,
        "icon": "🤝",
        "title": {"zh": "远程协助", "en": "Remote Assistance"},
        "html": include_str!("../ui/ui.html"),
        "css": include_str!("../ui/ui.css"),
        "js": include_str!("../ui/ui.js"),
        "i18n": i18n,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_peer_and_target() {
        assert!(valid_peer_arg("a".repeat(64).as_str()));
        assert!(!valid_peer_arg(""));
        assert!(!valid_peer_arg("abc def"));
        assert!(valid_target("127.0.0.1:5900"));
        assert!(valid_target("192.168.1.20:3389"));
        assert!(!valid_target("127.0.0.1"));
        assert!(!valid_target("127.0.0.1:0"));
        assert!(!valid_target("bad host:22"));
    }

    #[test]
    fn parses_invite_flags_and_positionals() {
        let args: Vec<String> = ["peer123", "--note", "帮我看下", "--target", "127.0.0.1:5900", "--nick", "alice"]
            .iter().map(|s| s.to_string()).collect();
        let (pos, flags) = parse_args(&args, &["note", "target", "nick", "peer"]);
        assert_eq!(pos, vec!["peer123".to_string()]);
        assert_eq!(flags.get("note").unwrap(), "帮我看下");
        assert_eq!(flags.get("target").unwrap(), "127.0.0.1:5900");
        assert_eq!(flags.get("nick").unwrap(), "alice");
    }

    #[test]
    fn mobile_code_validation_and_generation() {
        assert!(valid_mobile_code("123456"));
        assert!(valid_mobile_code("Home2026"));
        assert!(!valid_mobile_code("12345"));
        assert!(!valid_mobile_code("abc def"));
        assert!(!valid_mobile_code("中文123456"));
        let c = gen_mobile_code("0123456789abcdef");
        assert_eq!(c.len(), 8);
        assert!(c.chars().all(|x| x.is_ascii_digit()));
        assert!(valid_mobile_code(&c));
    }

    #[test]
    fn parses_mobile_view_only_flag() {
        let args: Vec<String> = ["--code", "12345678", "--public", "--view-only"].iter().map(|s| s.to_string()).collect();
        let (pos, flags) = parse_args_ex(&args, &["code", "public"], &["view-only"]);
        assert!(pos.is_empty());
        assert_eq!(flags.get("code").unwrap(), "12345678");
        assert!(flags.contains_key("public"));
        assert!(flags.contains_key("view-only"));
    }

    #[test]
    fn meta_has_description() {
        let m = meta();
        assert_eq!(m["name"], "assist");
        assert!(m["description"]["zh"].as_str().unwrap().contains("远程协助"));
        assert!(m["description"]["en"].as_str().unwrap().contains("Remote assistance"));
        assert_eq!(m["default_loaded"], false);
    }
}

stardust_sdk::export_plugin!(AssistPlugin);