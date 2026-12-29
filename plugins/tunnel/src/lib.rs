//! 星尘之网子程序：本地服务映射与 P2P 转发（反向/正向代理）。
//!
//! 功能：
//! - `expose`：把本地/内网服务（如 `172.26.90.66:8879` 的 Web、`127.0.0.1:22` 的 SSH、
//!   3389 远程桌面、3306/5432 数据库）映射为一个公开服务名 `自定义字符.唯一数字`（如 `xnxbbhsf.482913`）。
//!   默认向全网广播（任何人可见服务名、标题、类型，并可经 P2P 访问）；`--private` 不广播，
//!   仅把服务名告知指定的人后，对方用 `--peer <node_id>` 直接访问。
//! - `services`：列出本机已暴露的服务与从 P2P 网络发现到的公开服务。
//! - `open`：在本机监听一个 TCP 端口，把连接通过加密的 P2P 流转发到提供方节点的目标服务
//!   （支持 Web / SSH / RDP / 数据库等任意 TCP 协议）。支持 `txxx://<服务名>` 形式。
//! - `browse`：`open` + 用系统默认浏览器/客户端打开（Web 服务即"内部浏览器"入口）。
//! - `unexpose`：下线服务并广播撤回通告。
//!
//! 原理：提供方节点上的本子程序收到 `stream_in` 事件后，让宿主把该 P2P 流接到本地目标服务；
//! 访问方节点上的本子程序让宿主建立"本机监听端口 <-> 对端 P2P 流"的双向管道。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use stardust_sdk::{eff_blob_add, eff_gossip_join, eff_gossip_send, eff_notify, Ctx, Host, Plugin};
use std::collections::BTreeMap;
mod quick;

pub const TOPIC_DOMAIN: &str = "stardust.tunnel.services.v1";
const ANNOUNCE_INTERVAL_TICKS: u64 = 10;
const SERVICE_TTL_MS: u64 = 45_000;

// ---------------------------------------------------------------------------
// 服务名与类型（纯逻辑，可单测）
// ---------------------------------------------------------------------------

/// 校验并拆分服务名 `自定义字符.唯一的数字`。
/// 自定义部分：1~20 位小写字母/数字；数字部分：1~10 位数字。
pub fn split_service_name(name: &str) -> Result<(&str, &str), String> {
    let (custom, digits) = name
        .split_once('.')
        .ok_or_else(|| format!("服务名 '{name}' 格式应为 自定义字符.数字，例如 xnxbbhsf.482913"))?;
    if custom.is_empty() || custom.len() > 20 || !custom.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return Err(format!("自定义字符部分 '{custom}' 只允许 1~20 位小写字母或数字"));
    }
    if digits.is_empty() || digits.len() > 10 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("数字部分 '{digits}' 只允许 1~10 位数字"));
    }
    Ok((custom, digits))
}

/// 从 `txxx://name` 或裸服务名中提取服务名。
pub fn parse_service_arg(arg: &str) -> String {
    let s = arg.strip_prefix("txxx://").unwrap_or(arg);
    let s = s.split('/').next().unwrap_or(s);
    let s = s.split('?').next().unwrap_or(s);
    s.trim().to_ascii_lowercase()
}

/// 解析暴露目标：`host:port` 或 `http://host:port` 等，返回规范化 `host:port`。
pub fn parse_target(target: &str) -> Result<String, String> {
    let t = target.trim();
    let t = t.split_once("://").map(|(_, rest)| rest).unwrap_or(t);
    let t = t.split('/').next().unwrap_or(t);
    let (host, port) = t
        .rsplit_once(':')
        .ok_or_else(|| format!("目标 '{target}' 应为 host:port，例如 172.26.90.66:8879"))?;
    if host.is_empty() {
        return Err("目标主机不能为空".into());
    }
    let port: u16 = port.parse().map_err(|_| format!("端口无效: {port}"))?;
    if port == 0 {
        return Err("端口不能为 0".into());
    }
    // IPv6 字面量补方括号
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() };
    Ok(format!("{host}:{port}"))
}

/// 根据端口猜测服务类型（用户可用 `--kind` 覆盖）。
pub fn guess_kind(target: &str, explicit: Option<&str>) -> String {
    const KINDS: &[&str] = &["web", "ssh", "rdp", "db", "tcp"];
    if let Some(k) = explicit {
        if KINDS.contains(&k) {
            return k.to_string();
        }
    }
    let port: u16 = target.rsplit_once(':').and_then(|(_, p)| p.parse().ok()).unwrap_or(0);
    match port {
        80 | 443 | 3000 | 5000 | 5173 | 9000 | 8000..=8999 => "web",
        22 | 2222 => "ssh",
        3389 => "rdp",
        1433 | 1521 | 3306 | 5432 | 6379 | 27017 | 9200 => "db",
        _ => "tcp",
    }
    .to_string()
}

/// 生成随机唯一数字部分（6 位，100000~999999）。
pub fn random_digits(hex_random: &str) -> String {
    let mut n: u32 = 0;
    for b in hex_random.bytes().take(8) {
        let v = (b as char).to_digit(16).unwrap_or(0);
        n = n.wrapping_mul(16).wrapping_add(v);
    }
    (100000 + (n % 900000)).to_string()
}

// ---------------------------------------------------------------------------
// 状态
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Service {
    pub name: String,
    pub title: String,
    pub kind: String,
    pub target: String,
    pub private: bool,
    /// 可选访问密钥：为空表示任何对等节点可访问；非空时访问方必须在 tunnel open --key 提供。
    #[serde(default)]
    pub access_key: String,
    /// 允许访问的节点 ID 白名单；为空表示不限制。认证基于 QUIC 对端节点身份，不依赖可伪造的 IP。
    #[serde(default)]
    pub allow_nodes: Vec<String>,
    pub created_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteService {
    pub name: String,
    pub title: String,
    pub kind: String,
    pub node_id: String,
    pub ts_ms: u64,
    #[serde(default)]
    pub auth: bool,
    #[serde(skip)]
    pub last_seen_ms: u64,
}

pub struct TunnelPlugin {
    host: Host,
    services: Vec<Service>,
    registry: BTreeMap<String, RemoteService>,
    topic: String,
    tick: u64,
    bridges: BTreeMap<String, Value>,
}

impl TunnelPlugin {
    fn make_name(&self, custom: &str) -> Result<String, String> {
        // 自定义部分校验（数字由本机生成）
        split_service_name(&format!("{custom}.0"))?;
        for _ in 0..8 {
            let digits = random_digits(&self.host.random_hex(8));
            let name = format!("{custom}.{digits}");
            if !self.services.iter().any(|s| s.name == name) {
                return Ok(name);
            }
        }
        Err("无法生成唯一数字，请重试".into())
    }

    fn announce(&self, cx: &mut Ctx, svc: &Service) {
        cx.effect(eff_gossip_send(
            &self.topic,
            json!({
                "t": "svc",
                "name": svc.name,
                "title": svc.title,
                "kind": svc.kind,
                "node": self.node_id(),
                "auth": !svc.access_key.is_empty(),
                "ts": self.host.now_ms(),
            }),
        ));
    }

    fn node_id(&self) -> String {
        self.host.node_info().get("node_id").and_then(Value::as_str).unwrap_or("").to_string()
    }

    fn save(&self) {
        self.host.kv_set("services", &json!(self.services));
    }

    fn add_service(&mut self, svc: Service) {
        self.services.retain(|s| s.name != svc.name);
        self.services.push(svc);
        self.save();
    }

    fn cmd_expose(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let mut target: Option<String> = None;
        let mut custom: Option<String> = None;
        let mut title: Option<String> = None;
        let mut kind: Option<String> = None;
        let mut private = false;
        let mut avatar: Option<String> = None;
        let mut access_key = String::new();
        let mut allow_nodes: Vec<String> = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let next = |i: &mut usize| -> Result<String, String> {
                *i += 1;
                args.get(*i).cloned().ok_or_else(|| format!("{} 缺少参数值", args[*i - 1]))
            };
            match args[i].as_str() {
                "--name" => custom = Some(next(&mut i)?),
                "--title" => title = Some(next(&mut i)?),
                "--kind" => kind = Some(next(&mut i)?),
                "--private" => private = true,
                "--icon" => avatar = Some(next(&mut i)?),
                "--key" => access_key = next(&mut i)?,
                "--require-key" => access_key = self.host.random_hex(8),
                "--allow" => {
                    let v = next(&mut i)?;
                    allow_nodes = v.split(',').map(|s| s.trim().to_string()).filter(|s| s.len() >= 8 && s.chars().all(|c| c.is_ascii_hexdigit())).collect();
                }
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                a => target = Some(a.to_string()),
            }
            i += 1;
        }
        let _ = avatar;
        let target = parse_target(&target.ok_or("用法: tunnel expose <host:port> [--name 自定义字符] [--title 标题] [--kind web|ssh|rdp|db|tcp] [--private]")?)?;
        let custom = custom.unwrap_or_else(|| "svc".to_string());
        let name = self.make_name(&custom)?;
        let title = title.unwrap_or_else(|| format!("{} ({})", name, target));
        let kind = guess_kind(&target, kind.as_deref());
        if !access_key.is_empty() && (access_key.len() < 6 || access_key.len() > 128) {
            return Err("访问密钥长度需在 6~128 字符之间".into());
        }
        let svc = Service { name: name.clone(), title, kind: kind.clone(), target, private, access_key, allow_nodes, created_ms: self.host.now_ms() };
        self.add_service(svc.clone());
        if !private {
            cx.effect(eff_gossip_join(&self.topic));
            self.announce(cx, &svc);
        }
        Ok(json!({
            "name": svc.name,
            "title": svc.title,
            "kind": svc.kind,
            "target": svc.target,
            "private": svc.private,
            "auth_required": !svc.access_key.is_empty(),
            "allow_nodes": svc.allow_nodes,
            "access_key": if svc.access_key.is_empty() { Value::Null } else { json!(svc.access_key) },
            "public_url": format!("txxx://{}", svc.name),
            "broadcast": !svc.private,
        }))
    }

    fn cmd_unexpose(&mut self, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        let name = args.first().ok_or("用法: tunnel unexpose <服务名>")?.clone();
        let before = self.services.len();
        self.services.retain(|s| s.name != name);
        if self.services.len() == before {
            return Err(format!("本机没有暴露服务 {}", name));
        }
        self.save();
        cx.effect(eff_gossip_send(&self.topic, json!({"t": "svc_off", "name": name, "node": self.node_id()})));
        Ok(json!({"removed": name}))
    }

    fn cmd_services(&self) -> Value {
        let remote: Vec<&RemoteService> = self.registry.values().collect();
        json!({"own": self.services, "remote": remote, "bridges": self.bridges})
    }

    /// 供核心 carrier 回退入站使用：校验服务名、节点白名单、访问密钥后返回本地目标地址。
    /// 与 QUIC 入站的 `stream_in` 校验逻辑保持一致，避免绕过授权。
    fn cmd_resolve(&self, args: &[String]) -> Result<Value, String> {
        let mut service: Option<String> = None;
        let mut peer = String::new();
        let mut key = String::new();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--peer" => { i += 1; peer = args.get(i).cloned().ok_or("--peer 需要节点 ID")?; }
                "--key" => { i += 1; key = args.get(i).cloned().ok_or("--key 需要访问密钥")?; }
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                a => service = Some(parse_service_arg(a)),
            }
            i += 1;
        }
        let service = service.ok_or("用法: resolve <服务名> --peer <节点ID> [--key <密钥>]")?;
        let svc = self.services.iter().find(|s| s.name == service).ok_or_else(|| format!("未知服务 {service}"))?;
        if !svc.allow_nodes.is_empty() && !svc.allow_nodes.iter().any(|n| n == &peer) {
            return Err(format!("节点 {peer} 不在服务 {} 的白名单中", svc.name));
        }
        if !svc.access_key.is_empty() && svc.access_key != key {
            return Err(format!("服务 {} 访问密钥错误", svc.name));
        }
        Ok(json!({"target": svc.target, "service": svc.name, "title": svc.title, "kind": svc.kind}))
    }

    fn cmd_open(&mut self, args: &[String], cx: &mut Ctx, browse: bool) -> Result<Value, String> {
        let mut service: Option<String> = None;
        let mut peer: Option<String> = None;
        let mut listen = "127.0.0.1:0".to_string();
        let mut access_key = String::new();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--peer" => {
                    i += 1;
                    peer = Some(args.get(i).cloned().ok_or("--peer 需要节点 ID")?);
                }
                "--listen" => {
                    i += 1;
                    listen = args.get(i).cloned().ok_or("--listen 需要地址，例如 127.0.0.1:18080")?;
                }
                "--open" => {}
                "--key" => {
                    i += 1;
                    access_key = args.get(i).cloned().ok_or("--key 需要访问密钥")?;
                }
                a if a.starts_with("--") => return Err(format!("未知参数: {a}")),
                a => service = Some(parse_service_arg(a)),
            }
            i += 1;
        }
        let service = service.ok_or("用法: tunnel open <服务名|txxx://服务名> [--peer <节点ID>] [--listen 127.0.0.1:18080]")?;
        split_service_name(&service)?;
        let (peer_id, title, kind) = match peer {
            Some(p) => (p, String::new(), "tcp".to_string()),
            None => {
                let r = self.registry.get(&service).ok_or_else(|| {
                    format!("未发现公开服务 {service}（可能已下线/过期；私有服务请用 --peer <节点ID>）")
                })?;
                if r.auth && access_key.is_empty() {
                    return Err(format!("服务 {service} 需要访问密钥，请追加 --key <密钥>"));
                }
                (r.node_id.clone(), r.title.clone(), r.kind.clone())
            }
        };
        let req_id = format!("br-{}-{}", service, self.host.now_ms());
        let resp = self.host.call(json!({
            "op": "bridge_listen",
            "req_id": req_id,
            "bind": listen,
            "peer": peer_id,
            "plugin": "tunnel",
            "proto": "tunnel",
            "meta": {"service": service, "key": access_key},
        }));
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(format!("无法建立本地转发: {}", resp.get("error").cloned().unwrap_or(Value::Null)));
        }
        let addr = resp.pointer("/data/addr").and_then(Value::as_str).unwrap_or("").to_string();
        self.bridges.insert(req_id.clone(), json!({"service": service, "peer": peer_id, "addr": addr, "kind": kind, "title": title}));
        let url = format!("http://{addr}/");
        let mut url_opened = false;
        if browse || kind == "web" {
            url_opened = open_in_browser(&url);
        }
        cx.effect(eff_notify("tunnel/bridge", json!({"req_id": req_id, "service": service, "addr": addr})));
        Ok(json!({
            "req_id": req_id,
            "service": service,
            "peer": peer_id,
            "listen": addr,
            "local_url": url,
            "txxx": format!("txxx://{service}"),
            "kind": if kind.is_empty() { "tcp".to_string() } else { kind },
            "title": title,
            "opened_in_browser": url_opened,
        }))
    }

    fn handle_gossip(&mut self, from: &str, data: &Value) {
        let now = self.host.now_ms();
        match data.get("t").and_then(Value::as_str) {
            Some("svc") => {
                let (Some(name), Some(node)) = (data.get("name").and_then(Value::as_str), data.get("node").and_then(Value::as_str))
                else {
                    return;
                };
                if split_service_name(name).is_err() || node.is_empty() {
                    return;
                }
                // 防伪造：通告中的 node 必须与 gossip 来源一致
                if !from.is_empty() && from != node {
                    return;
                }
                // 自己发出的回环忽略（自己的服务从 own 读取）
                if node == self.node_id() {
                    return;
                }
                self.registry.insert(
                    name.to_string(),
                    RemoteService {
                        name: name.to_string(),
                        title: data.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
                        kind: data.get("kind").and_then(Value::as_str).unwrap_or("tcp").to_string(),
                        node_id: node.to_string(),
                        ts_ms: data.get("ts").and_then(Value::as_u64).unwrap_or(now),
                        auth: data.get("auth").and_then(Value::as_bool).unwrap_or(false),
                        last_seen_ms: now,
                    },
                );
            }
            Some("svc_off") => {
                if let Some(name) = data.get("name").and_then(Value::as_str) {
                    self.registry.remove(name);
                }
            }
            _ => {}
        }
    }
}

/// 尝试用系统默认程序打开 URL；失败不报错。
fn open_in_browser(url: &str) -> bool {
    #[cfg(target_os = "macos")]
    let cmd = ("open", vec![url]);
    #[cfg(target_os = "windows")]
    let cmd = ("cmd", vec!["/C", "start", "", url]);
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = ("xdg-open", vec![url]);
    std::process::Command::new(cmd.0)
        .args(cmd.1)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

impl Plugin for TunnelPlugin {
    fn new(host: Host) -> Self {
        let services: Vec<Service> = serde_json::from_value(host.kv_get("services")).unwrap_or_default();
        let topic = host.topic(TOPIC_DOMAIN, &[]);
        TunnelPlugin { host, services, registry: BTreeMap::new(), topic, tick: 0, bridges: BTreeMap::new() }
    }

    fn command(&mut self, cmd: &str, args: &[String], cx: &mut Ctx) -> Result<Value, String> {
        match cmd {
            "meta" => Ok(serde_json::json!({
                "name": "tunnel",
                "title": {"zh": "本地服务转发", "en": "Local Service Tunnel"},
                "description": {
                    "zh": "P2P 反向/正向代理：把内网 Web/SSH/远程桌面/数据库服务映射为 txxx://名.数字，任何对等节点可访问。",
                    "en": "P2P reverse/forward proxy: map LAN web/SSH/RDP/database services to txxx://name.number, reachable by any peer."
                },
                "icon": "⇄", "category": "network",
                "version": env!("CARGO_PKG_VERSION"),
                "upstream": "https://github.com/hktalent/stardust-net",
                "tags": ["tunnel", "proxy", "ssh", "web", "rdp"], "default_loaded": false,
            })),
            "ui" => Ok(ui_bundle()),
            "expose" => self.cmd_expose(args, cx),
            "unexpose" => self.cmd_unexpose(args, cx),
            "services" | "list" => Ok(self.cmd_services()),
            "open" => self.cmd_open(args, cx, false),
            "resolve" => self.cmd_resolve(args),
            "browse" => self.cmd_open(args, cx, true),
            // 快捷转发：-L tcp://127.0.0.1:22 -F rtcp://SERVER:PORT -T token（把本机服务反向发布到远端端口）
            "quick" => {
                let spec = quick::parse_quick_args(args)?;
                quick::start_client(&spec)
            }
            // 一键启动配置文件中的全部转发规则（INI 风格：[common] + 每条规则一节）
            "run" | "config" => {
                let mut file: Option<String> = None;
                let mut i = 0;
                while i < args.len() {
                    match args[i].as_str() {
                        "-c" | "--config" => { i += 1; file = args.get(i).cloned(); }
                        a => return Err(format!("未知参数: {a}（用法: run -c tunnel.ini）")),
                    }
                    i += 1;
                }
                let path = file.ok_or("用法: tunnel run -c tunnel.ini")?;
                let text = std::fs::read_to_string(&path).map_err(|e| format!("读取配置 {path} 失败: {e}"))?;
                let specs = quick::parse_ini_config(&text)?;
                let mut res = json!({"started": []});
                let mut started = Vec::new();
                for sp in &specs {
                    match quick::start_client(sp) {
                        Ok(v) => started.push(v),
                        Err(e) => { let _ = quick::stop_rules(None); return Err(format!("规则 {} 启动失败: {e}", sp.name)); }
                    }
                }
                res["started"] = json!(started);
                res["count"] = json!(started.len());
                Ok(res)
            }
            // 内置转发服务器：serve --listen 0.0.0.0:7000 --token <共享密钥> [--allow-ports 1024-65535]
            "serve" => {
                let (listen, token, allow) = quick::parse_serve_args(args)?;
                quick::start_server(&listen, &token, allow)
            }
            "quick-status" | "forwards" => Ok(quick::list_rules()),
            "quick-stop" => {
                let id = args.first().and_then(|a| a.parse::<u32>().ok());
                Ok(quick::stop_rules(id))
            }
            "close" => {
                let req_id = args.first().ok_or("用法: tunnel close <req_id>")?;
                let resp = self.host.call(json!({"op": "bridge_close", "req_id": req_id}));
                self.bridges.remove(req_id);
                Ok(resp)
            }
            other => Err(format!("未知命令: {other}（可用: expose, unexpose, services, open, browse, close）")),
        }
    }

    fn on_start(&mut self, cx: &mut Ctx) {
        cx.effect(eff_gossip_join(&self.topic));
        for svc in self.services.clone() {
            if !svc.private {
                self.announce(cx, &svc);
            }
        }
        self.tick = 0;
    }

    fn on_event(&mut self, ev: &Value, cx: &mut Ctx) {
        match ev.get("type").and_then(Value::as_str) {
            Some("gossip") => {
                let from = ev.get("from").and_then(Value::as_str).unwrap_or("");
                if let Some(data) = ev.get("data") {
                    self.handle_gossip(from, data);
                }
            }
            Some("tick") => {
                self.tick += 1;
                let now = self.host.now_ms();
                // 过期清理
                let before = self.registry.len();
                self.registry.retain(|_, r| now.saturating_sub(r.last_seen_ms) < SERVICE_TTL_MS && now.saturating_sub(r.ts_ms) < 24 * 3600 * 1000);
                if self.registry.len() != before {
                    cx.effect(eff_notify("tunnel/services", json!({"changed": true, "count": self.registry.len()})));
                }
                if self.tick % ANNOUNCE_INTERVAL_TICKS == 0 {
                    for svc in self.services.clone() {
                        if !svc.private {
                            self.announce(cx, &svc);
                        }
                    }
                }
            }
            Some("stream_in") => {
                // 入站 P2P 流：访问方想连本机暴露的某个服务
                let handle = ev.get("handle").and_then(Value::as_u64).unwrap_or(0);
                let peer = ev.get("peer").and_then(Value::as_str).unwrap_or("");
                let proto = ev.get("proto").and_then(Value::as_str).unwrap_or("");
                let service = ev.pointer("/meta/service").and_then(Value::as_str).unwrap_or("");
                if proto != "tunnel" {
                    cx.effect(stardust_sdk::eff_stream_close(handle));
                    return;
                }
                let provided_key = ev.pointer("/meta/key").and_then(Value::as_str).unwrap_or("");
                let peer_allowed = |svc: &Service| svc.allow_nodes.is_empty() || svc.allow_nodes.iter().any(|n| n == peer);
                match self.services.iter().find(|s| s.name == service) {
                    Some(svc) if !peer_allowed(svc) => {
                        self.host.log("warn", &format!("拒绝服务 {} 的非白名单节点 {peer}", svc.name));
                        cx.effect(eff_notify("tunnel/denied", json!({"service": svc.name, "from": peer, "reason": "allow_nodes"})));
                        cx.effect(stardust_sdk::eff_stream_close(handle));
                    }
                    Some(svc) if !svc.access_key.is_empty() && svc.access_key != provided_key => {
                        self.host.log("warn", &format!("拒绝服务 {} 的未授权访问（来自 {peer}）", svc.name));
                        cx.effect(eff_notify("tunnel/denied", json!({"service": svc.name, "from": peer})));
                        cx.effect(stardust_sdk::eff_stream_close(handle));
                    }
                    Some(svc) => {
                        self.host.log("info", &format!("转发 P2P 流 {handle} 来自 {peer} -> {} ({})", svc.name, svc.target));
                        cx.effect(json!({"effect": "stream_connect_tcp", "handle": handle, "target": svc.target}));
                        cx.effect(eff_notify("tunnel/proxy", json!({"service": svc.name, "from": peer, "target": svc.target})));
                    }
                    None => {
                        self.host.log("warn", &format!("拒绝未知服务 {service} 的访问请求（来自 {peer}）"));
                        cx.effect(stardust_sdk::eff_stream_close(handle));
                    }
                }
            }
            Some("bridge_listening") => {
                let req_id = ev.get("req_id").and_then(Value::as_str).unwrap_or("").to_string();
                let addr = ev.get("addr").and_then(Value::as_str).unwrap_or("");
                if let Some(b) = self.bridges.get_mut(&req_id) {
                    b["addr"] = json!(addr);
                }
            }
            Some("bridge_error") => {
                let req_id = ev.get("req_id").and_then(Value::as_str).unwrap_or("");
                let err = ev.get("error").and_then(Value::as_str).unwrap_or("unknown");
                self.bridges.remove(req_id);
                self.host.log("warn", &format!("转发监听 {req_id} 失败: {err}"));
            }
            Some("blob_added") => {
                // 保留扩展：服务图标等附件上传（暂未启用）
                let _ = eff_blob_add("noop", "");
            }
            _ => {}
        }
    }
}

stardust_sdk::export_plugin!(TunnelPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_name_rules() {
        assert!(split_service_name("xnxbbhsf.482913").is_ok());
        assert_eq!(split_service_name("xnxbbhsf.482913").unwrap(), ("xnxbbhsf", "482913"));
        assert!(split_service_name("xnxbbhsf").is_err());
        assert!(split_service_name("中文.123").is_err());
        assert!(split_service_name(".123").is_err());
        assert!(split_service_name("abc.12x").is_err());
        assert!(split_service_name("abcdefghijklmnopqrstu.1").is_err());
    }

    #[test]
    fn parse_urls_and_targets() {
        assert_eq!(parse_service_arg("txxx://xnxbbhsf.482913"), "xnxbbhsf.482913");
        assert_eq!(parse_service_arg("txxx://xnxbbhsf.482913/index.html?x=1"), "xnxbbhsf.482913");
        assert_eq!(parse_service_arg("XNXBBHSF.482913"), "xnxbbhsf.482913");
        assert_eq!(parse_target("172.26.90.66:8879").unwrap(), "172.26.90.66:8879");
        assert_eq!(parse_target("http://172.26.90.66:8879/api").unwrap(), "172.26.90.66:8879");
        assert_eq!(parse_target("ssh://127.0.0.1:22").unwrap(), "127.0.0.1:22");
        assert!(parse_target("172.26.90.66").is_err());
        assert!(parse_target(":80").is_err());
        assert!(parse_target("host:0").is_err());
        assert_eq!(parse_target("[::1]:8080").unwrap(), "[::1]:8080");
    }

    #[test]
    fn kinds_guessed_from_port() {
        assert_eq!(guess_kind("10.0.0.1:8879", None), "web");
        assert_eq!(guess_kind("10.0.0.1:22", None), "ssh");
        assert_eq!(guess_kind("10.0.0.1:3389", None), "rdp");
        assert_eq!(guess_kind("10.0.0.1:3306", None), "db");
        assert_eq!(guess_kind("10.0.0.1:9999", None), "tcp");
        assert_eq!(guess_kind("10.0.0.1:9999", Some("ssh")), "ssh");
    }

    #[test]
    fn service_backward_compatible_without_access_key() {
        let old = r#"{"name":"svc.123","title":"t","kind":"web","target":"127.0.0.1:80","private":false,"created_ms":1}"#;
        let svc: Service = serde_json::from_str(old).unwrap();
        assert!(svc.access_key.is_empty());
        let announced = r#"{"name":"svc.123","title":"t","kind":"web","node_id":"n","ts_ms":1}"#;
        let r: RemoteService = serde_json::from_str(announced).unwrap();
        assert!(!r.auth);
    }

    #[test]
    fn digits_in_range() {
        for h in ["ffffffff", "00000000", "abcdef12", "zz"] {
            let d: u32 = random_digits(h).parse().unwrap();
            assert!((100000..=999999).contains(&d), "{d}");
        }
    }
}
/// 本子模块自带的界面包（HTML 片段 / CSS / JS / 文案）。主程序壳通过 `ui` 命令获取后渲染，
/// 子模块被卸载时整块移除，因此界面天然随子模块存在与消失。
pub fn ui_bundle() -> Value {
    let i18n: Value = serde_json::from_str(include_str!("../ui/ui.i18n.json"))
        .unwrap_or_else(|_| json!({"zh": {}, "en": {}}));
    json!({
        "id": "tunnel",
        "order": 20,
        "icon": "⇄",
        "title": {"zh": "本地服务转发", "en": "Service Tunnel"},
        "html": include_str!("../ui/ui.html"),
        "css": include_str!("../ui/ui.css"),
        "js": include_str!("../ui/ui.js"),
        "i18n": i18n,
    })
}
