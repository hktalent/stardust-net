//! 快捷转发：极简配置（-L / -F 形式）、标准 INI 配置文件模式，以及内置中继服务端（反向发布）。
//!
//! 设计：
//! - `serve --listen 0.0.0.0:8080 --token <共享密钥>`：内置 TCP 控制/转发服务器；
//! - 客户端 `quick -L "tcp://127.0.0.1:22" -F "rtcp://SERVER_IP:8080" -T <共享密钥> [--remote-port 2222]`：
//!   把本机 `127.0.0.1:22` 通过加密信道发布到服务端的 `0.0.0.0:2222`（默认远端端口 = 本地端口）；
//! - 配置文件 `run -c tunnel.ini`：`[common] server_addr/server_port/token` +
//!   若干 `[name] type=tcp local_ip=127.0.0.1 local_port=22 remote_port=6000` 规则，一次启动全部规则；
//! - 帧协议：1 字节类型 + 4 字节大端长度 + 负载；OPEN / DATA / CLOSE / JSON 控制（含心跳）。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

pub const FRAME_OPEN: u8 = 1;
pub const FRAME_DATA: u8 = 2;
pub const FRAME_CLOSE: u8 = 3;
pub const FRAME_JSON: u8 = 4;
const MAX_FRAME: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickSpec {
    pub name: String,
    /// 本地被发布的服务地址 host:port
    pub local: String,
    pub server_host: String,
    pub ctrl_port: u16,
    pub remote_port: u16,
    pub token: String,
}

/// 解析 `tcp://host:port`（也接受裸 host:port）为 `host:port`。
pub fn parse_local_endpoint(s: &str) -> Result<String, String> {
    let t = s.trim();
    let (proto, rest) = match t.split_once("://") {
        Some((p, r)) => (p.to_ascii_lowercase(), r),
        None => ("tcp".to_string(), t),
    };
    if proto != "tcp" {
        return Err(format!("仅支持 tcp:// 本地服务，收到 {proto}://"));
    }
    let rest = rest.split('/').next().unwrap_or(rest);
    let (host, port) = rest.rsplit_once(':').ok_or_else(|| format!("地址 '{s}' 应为 tcp://host:port"))?;
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    let port: u16 = port.parse().map_err(|_| format!("端口无效: {port}"))?;
    if port == 0 { return Err("本地端口不能为 0".into()); }
    Ok(format!("{host}:{port}"))
}

/// 解析 `-F rtcp://HOST:PORT[/REMOTE_PORT]`：返回 (server_host, ctrl_port, remote_port_opt)。
pub fn parse_forward_endpoint(s: &str) -> Result<(String, u16, Option<u16>), String> {
    let t = s.trim();
    let (proto, rest) = t.split_once("://").ok_or_else(|| format!("转发地址 '{s}' 应形如 rtcp://SERVER_IP:8080"))?;
    if !proto.eq_ignore_ascii_case("rtcp") && !proto.eq_ignore_ascii_case("tcp") {
        return Err(format!("仅支持 rtcp:// 转发入口，收到 {proto}://"));
    }
    // 可写 rtcp://HOST:CTRL/PUBLIC 指定远端发布端口
    let (hostport, path) = match rest.split_once('/') {
        Some((a, b)) if !b.is_empty() => (a, Some(b)),
        _ => (rest, None),
    };
    let (host, port) = hostport.rsplit_once(':').ok_or_else(|| format!("转发地址 '{s}' 缺少端口，应形如 rtcp://SERVER_IP:8080"))?;
    if host.is_empty() { return Err("转发服务器地址不能为空".into()); }
    let ctrl: u16 = port.parse().map_err(|_| format!("端口无效: {port}"))?;
    if ctrl == 0 { return Err("控制端口不能为 0".into()); }
    let remote = match path {
        Some(p) => {
            let rp: u16 = p.parse().map_err(|_| format!("远端发布端口无效: {p}"))?;
            if rp == 0 { return Err("远端发布端口不能为 0".into()); }
            Some(rp)
        }
        None => None,
    };
    Ok((host.to_string(), ctrl, remote))
}

/// 解析 `-L` / `-F` / `-T` / `--remote-port` / `--name` 形式的快捷参数。
pub fn parse_quick_args(args: &[String]) -> Result<QuickSpec, String> {
    let mut listen: Option<String> = None;
    let mut forward: Option<String> = None;
    let mut token = String::new();
    let mut remote_port: Option<u16> = None;
    let mut name = "quick".to_string();
    let mut i = 0;
    while i < args.len() {
        let next = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| format!("{} 缺少参数值", args[*i - 1]))
        };
        match args[i].as_str() {
            "-L" | "--listen" => listen = Some(next(&mut i)?),
            "-F" | "--forward" => forward = Some(next(&mut i)?),
            "-T" | "--token" => token = next(&mut i)?,
            "--remote-port" => {
                let v = next(&mut i)?;
                remote_port = Some(v.parse().map_err(|_| format!("--remote-port 无效: {v}"))?);
            }
            "--name" => name = next(&mut i)?,
            a if a.starts_with("--name=") => name = a[7..].to_string(),
            a => return Err(format!("未知参数: {a}（用法: -L \"tcp://127.0.0.1:22\" -F \"rtcp://SERVER_IP:8080\" -T <密钥> [--remote-port 2222]）")),
        }
        i += 1;
    }
    let local_raw = listen.ok_or("缺少 -L \"tcp://127.0.0.1:22\"")?;
    let fwd_raw = forward.ok_or("缺少 -F \"rtcp://SERVER_IP:8080\"")?;
    if token.len() < 6 {
        return Err("需要 -T <共享密钥>（至少 6 个字符，与服务端一致）".into());
    }
    let local = parse_local_endpoint(&local_raw)?;
    let (server_host, ctrl_port, remote_from_path) = parse_forward_endpoint(&fwd_raw)?;
    let local_port: u16 = local.rsplit_once(':').and_then(|(_, p)| p.parse().ok()).unwrap_or(0);
    let rp = remote_port.or(remote_from_path).unwrap_or(local_port);
    if rp == 0 { return Err("无法确定远端发布端口，请用 --remote-port 指定".into()); }
    Ok(QuickSpec { name, local, server_host, ctrl_port, remote_port: rp, token })
}

/// 解析标准 INI 风格的转发配置（`[common]` + 每条隧道一个节）。
pub fn parse_ini_config(text: &str) -> Result<Vec<QuickSpec>, String> {
    let mut common: HashMap<String, String> = HashMap::new();
    let mut sections: Vec<(String, HashMap<String, String>)> = Vec::new();
    let mut cur: Option<(String, HashMap<String, String>)> = None;
    for (ln, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if let Some(s) = cur.take() { sections.push(s); }
            let name = line[1..line.len() - 1].trim().to_string();
            if name.is_empty() { return Err(format!("第 {} 行：节名为空", ln + 1)); }
            cur = Some((name, HashMap::new()));
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("第 {} 行不是 key = value: {line}", ln + 1));
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_matches('"').to_string();
        match &mut cur {
            None => { common.insert(key, val); }
            Some((name, map)) if name.eq_ignore_ascii_case("common") => { common.insert(key, val); }
            Some((_, map)) => { map.insert(key, val); }
        }
    }
    if let Some(s) = cur.take() { sections.push(s); }
    let server_addr = common.get("server_addr").cloned().ok_or("缺少 [common] server_addr")?;
    let server_port: u16 = common.get("server_port").and_then(|v| v.parse().ok()).ok_or("缺少或无效 [common] server_port")?;
    let token = common.get("token").cloned().unwrap_or_default();
    if token.len() < 6 { return Err("[common] token 至少 6 个字符".into()); }
    let mut specs = Vec::new();
    for (name, map) in sections {
        if name.eq_ignore_ascii_case("common") { continue; }
        let typ = map.get("type").map(|s| s.to_ascii_lowercase()).unwrap_or_else(|| "tcp".into());
        if typ != "tcp" {
            return Err(format!("节 [{name}] 的 type={typ} 暂不支持（支持 tcp）"));
        }
        let local_ip = map.get("local_ip").cloned().unwrap_or_else(|| "127.0.0.1".into());
        let local_port: u16 = map.get("local_port").and_then(|v| v.parse().ok()).ok_or_else(|| format!("节 [{name}] 缺少或无效 local_port"))?;
        let remote_port: u16 = map.get("remote_port").and_then(|v| v.parse().ok()).ok_or_else(|| format!("节 [{name}] 缺少或无效 remote_port"))?;
        if local_port == 0 || remote_port == 0 {
            return Err(format!("节 [{name}] 端口不能为 0"));
        }
        specs.push(QuickSpec {
            name,
            local: format!("{local_ip}:{local_port}"),
            server_host: server_addr.clone(),
            ctrl_port: server_port,
            remote_port,
            token: token.clone(),
        });
    }
    if specs.is_empty() { return Err("配置文件中没有转发规则（例如 [ssh] type=tcp local_ip=127.0.0.1 local_port=22 remote_port=6000）".into()); }
    Ok(specs)
}

// ---------------------------------------------------------------------------
// 帧读写
// ---------------------------------------------------------------------------

fn write_frame(w: &Arc<Mutex<TcpStream>>, typ: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut s = w.lock().unwrap_or_else(|e| e.into_inner());
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.push(typ);
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(payload);
    s.write_all(&buf)?;
    s.flush()
}
fn write_data(w: &Arc<Mutex<TcpStream>>, sid: u32, data: &[u8]) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(4 + data.len());
    buf.extend_from_slice(&sid.to_be_bytes());
    buf.extend_from_slice(data);
    write_frame(w, FRAME_DATA, &buf)
}
fn read_frame(r: &mut TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
    let mut h = [0u8; 5];
    r.read_exact(&mut h)?;
    let len = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
    if len > MAX_FRAME { return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too large")); }
    let mut p = vec![0u8; len];
    r.read_exact(&mut p)?;
    Ok((h[0], p))
}

static NEXT_RULE_ID: AtomicU32 = AtomicU32::new(1);

#[derive(Clone)]
pub struct RunningRule {
    pub id: u32,
    pub desc: String,
    pub stop: Arc<AtomicBool>,
}

static RULES: OnceLock<Mutex<Vec<RunningRule>>> = OnceLock::new();
fn rules() -> &'static Mutex<Vec<RunningRule>> { RULES.get_or_init(|| Mutex::new(Vec::new())) }

pub fn list_rules() -> Value {
    let list = rules().lock().unwrap_or_else(|e| e.into_inner());
    json!({
        "count": list.len(),
        "rules": list.iter().map(|r| json!({"id": r.id, "desc": r.desc, "running": !r.stop.load(Ordering::Relaxed)})).collect::<Vec<_>>()
    })
}

pub fn stop_rules(id: Option<u32>) -> Value {
    let mut list = rules().lock().unwrap_or_else(|e| e.into_inner());
    let mut stopped = 0;
    if let Some(id) = id {
        for r in list.iter() { if r.id == id && !r.stop.swap(true, Ordering::Relaxed) { stopped += 1; } }
        list.retain(|r| r.id != id);
    } else {
        for r in list.iter() { if !r.stop.swap(true, Ordering::Relaxed) { stopped += 1; } }
        list.clear();
    }
    json!({"stopped": stopped, "remaining": list.len()})
}

// ---------------------------------------------------------------------------
// 服务端：绑定远端端口，把外部连接经控制连接反向隧道到客户端
// ---------------------------------------------------------------------------

pub fn start_server(listen: &str, token: &str, allow_ports: (u16, u16)) -> Result<Value, String> {
    if token.len() < 6 { return Err("服务端 token 至少 6 个字符（--token）".into()); }
    let listener = TcpListener::bind(listen).map_err(|e| format!("监听 {listen} 失败: {e}"))?;
    let addr = listener.local_addr().map(|a| a.to_string()).unwrap_or_else(|_| listen.to_string());
    let stop = Arc::new(AtomicBool::new(false));
    let token = token.to_string();
    let st = stop.clone();
    std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        loop {
            if st.load(Ordering::Relaxed) { break; }
            match listener.accept() {
                Ok((stream, peer)) => {
                    let tok = token.clone();
                    let st2 = st.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = handle_client_control(stream, &tok, allow_ports, st2) {
                            eprintln!("[tunnel-serve] {peer}: {e}");
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(80)),
                Err(_) => std::thread::sleep(Duration::from_millis(120)),
            }
        }
    });
    let id = NEXT_RULE_ID.fetch_add(1, Ordering::Relaxed);
    rules().lock().unwrap().push(RunningRule { id, desc: format!("serve {addr}"), stop: stop.clone() });
    Ok(json!({"id": id, "listen": addr, "protocol": "stardust-mux/1", "ports_allowed": format!("{}-{}", allow_ports.0, allow_ports.1)}))
}

fn handle_client_control(mut stream: TcpStream, token: &str, allow_ports: (u16, u16), stop: Arc<AtomicBool>) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    // 首行 JSON 登录/绑定：{"op":"bind","token":"...","remote_port":6000,"name":"ssh"}
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return Ok(()),
            Ok(_) => {
                if byte[0] == b'\n' { break; }
                line.push(byte[0]);
                if line.len() > 4096 { return Err("登录行过长".into()); }
            }
            Err(e) => return Err(format!("读取登录失败: {e}")),
        }
    }
    let req: Value = serde_json::from_slice(&line).map_err(|e| format!("登录格式错误: {e}"))?;
    if req.get("op").and_then(Value::as_str) != Some("bind") {
        let _ = stream.write_all(b"{\"ok\":false,\"error\":\"op must be bind\"}\n");
        return Ok(());
    }
    if req.get("token").and_then(Value::as_str).unwrap_or("") != token {
        let _ = stream.write_all(b"{\"ok\":false,\"error\":\"token mismatch\"}\n");
        return Ok(());
    }
    let want_port = req.get("remote_port").and_then(Value::as_u64).unwrap_or(0) as u16;
    if want_port != 0 && (want_port < allow_ports.0 || want_port > allow_ports.1) {
        let _ = stream.write_all(b"{\"ok\":false,\"error\":\"port not allowed\"}\n");
        return Ok(());
    }
    let bind_host = req.get("remote_host").and_then(Value::as_str).unwrap_or("0.0.0.0");
    let listener = match TcpListener::bind((bind_host, want_port)) {
        Ok(l) => l,
        Err(e) => {
            let msg = json!({"ok": false, "error": format!("绑定端口 {want_port} 失败: {e}")}).to_string();
            let _ = stream.write_all(format!("{msg}\n").as_bytes());
            return Ok(());
        }
    };
    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(want_port);
    let reply = json!({"ok": true, "port": actual_port, "name": req.get("name").and_then(Value::as_str).unwrap_or(""), "engine": "stardust-mux/1"}).to_string();
    stream.write_all(format!("{reply}\n").as_bytes()).map_err(|e| e.to_string())?;

    // 控制连接进入帧模式
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let writer = Arc::new(Mutex::new(stream.try_clone().map_err(|e| e.to_string())?));
    let streams: Arc<Mutex<HashMap<u32, Arc<Mutex<TcpStream>>>>> = Arc::new(Mutex::new(HashMap::new()));
    // 接受外部连接 → 分配流 id → 发 OPEN → 双向转发
    {
        let stop = stop.clone();
        let writer2 = writer.clone();
        let streams2 = streams.clone();
        let _ = listener.set_nonblocking(true);
        std::thread::spawn(move || {
            let sid_gen = AtomicU32::new(1);
            loop {
                if stop.load(Ordering::Relaxed) { break; }
                match listener.accept() {
                    Ok((ext, peer)) => {
                        // macOS 上非阻塞 listener accept 出的连接会继承非阻塞标志，这里显式改回阻塞读取
                        let _ = ext.set_nonblocking(false);
                        let _ = ext.set_nodelay(true);
                        let sid = sid_gen.fetch_add(1, Ordering::Relaxed);
                        let ext_w = Arc::new(Mutex::new(ext.try_clone().unwrap_or_else(|_| ext.try_clone().unwrap())));
                        // 上面 try_clone 两次；失败时退回使用原句柄
                        streams2.lock().unwrap().insert(sid, ext_w.clone());
                        let open = json!({"id": sid, "peer": peer.to_string()}).to_string();
                        if write_frame(&writer2, FRAME_OPEN, open.as_bytes()).is_err() { break; }
                        let w3 = writer2.clone();
                        let streams3 = streams2.clone();
                        std::thread::spawn(move || {
                            let mut ext_r = ext;
                            let mut buf = vec![0u8; 16 * 1024];
                            loop {
                                match ext_r.read(&mut buf) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        if write_data(&w3, sid, &buf[..n]).is_err() { break; }
                                    }
                                    Err(_) => break,
                                }
                            }
                            let _ = write_frame(&w3, FRAME_CLOSE, &sid.to_be_bytes());
                            streams3.lock().unwrap().remove(&sid);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(50)),
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            }
        });
    }
    // 控制连接读循环：DATA → 写外部连接；CLOSE → 关闭外部连接；JSON ping → pong
    let mut reader = stream;
    loop {
        if stop.load(Ordering::Relaxed) { break; }
        match read_frame(&mut reader) {
            Ok((FRAME_DATA, p)) if p.len() >= 4 => {
                let sid = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
                if let Some(w) = streams.lock().unwrap().get(&sid).cloned() {
                    let mut s = w.lock().unwrap_or_else(|e| e.into_inner());
                    if s.write_all(&p[4..]).is_err() { streams.lock().unwrap().remove(&sid); }
                }
            }
            Ok((FRAME_CLOSE, p)) if p.len() >= 4 => {
                let sid = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
                if let Some(w) = streams.lock().unwrap().remove(&sid) {
                    let _ = w.lock().unwrap_or_else(|e| e.into_inner()).shutdown(Shutdown::Both);
                }
            }
            Ok((FRAME_JSON, p)) => {
                let v: Value = serde_json::from_slice(&p).unwrap_or(Value::Null);
                if v.get("op").and_then(Value::as_str) == Some("ping") {
                    let _ = write_frame(&writer, FRAME_JSON, br#"{"op":"pong"}"#);
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(_) => break,
        }
    }
    // 清理所有外部连接
    for (_, w) in streams.lock().unwrap().drain() {
        let _ = w.lock().unwrap_or_else(|e| e.into_inner()).shutdown(Shutdown::Both);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 客户端：把本地服务发布到远端服务端端口
// ---------------------------------------------------------------------------

pub fn start_client(spec: &QuickSpec) -> Result<Value, String> {
    let addr = format!("{}:{}", spec.server_host, spec.ctrl_port);
    let mut stream = TcpStream::connect(&addr).map_err(|e| format!("连接转发服务器 {addr} 失败: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let bind = json!({"op": "bind", "token": spec.token, "remote_port": spec.remote_port, "name": spec.name}).to_string();
    stream.write_all(format!("{bind}\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match stream.read(&mut b) {
            Ok(0) => return Err("服务端在握手阶段关闭连接".into()),
            Ok(_) => {
                if b[0] == b'\n' { break; }
                line.push(b[0]);
                if line.len() > 4096 { return Err("服务端响应过长".into()); }
            }
            Err(e) => return Err(format!("读取握手响应失败: {e}")),
        }
    }
    let resp: Value = serde_json::from_slice(&line).map_err(|e| format!("握手响应格式错误: {e}"))?;
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(format!("远端发布失败: {}", resp.get("error").and_then(Value::as_str).unwrap_or("未知错误")));
    }
    let actual_port = resp.get("port").and_then(Value::as_u64).unwrap_or(spec.remote_port as u64) as u16;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let writer = Arc::new(Mutex::new(stream.try_clone().map_err(|e| e.to_string())?));
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let spec2 = spec.clone();
    let writer2 = writer.clone();
    std::thread::spawn(move || {
        let mut reader = stream;
        let streams: Arc<Mutex<HashMap<u32, Arc<Mutex<TcpStream>>>>> = Arc::new(Mutex::new(HashMap::new()));
        // 心跳线程
        {
            let w = writer2.clone();
            let st = stop2.clone();
            std::thread::spawn(move || loop {
                if st.load(Ordering::Relaxed) { break; }
                std::thread::sleep(Duration::from_secs(15));
                if write_frame(&w, FRAME_JSON, br#"{"op":"ping"}"#).is_err() { break; }
            });
        }
        loop {
            if stop2.load(Ordering::Relaxed) { break; }
            match read_frame(&mut reader) {
                Ok((FRAME_OPEN, p)) => {
                    let v: Value = serde_json::from_slice(&p).unwrap_or(Value::Null);
                    let sid = v.get("id").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let w = writer2.clone();
                    let streams2 = streams.clone();
                    let local = spec2.local.clone();
                    // 同步连接本地目标并登记写端，确保紧随 OPEN 之后的 DATA 帧不会因写端尚未登记而丢失
                    let Ok(local_stream) = TcpStream::connect(&local) else {
                        let _ = write_frame(&w, FRAME_CLOSE, &sid.to_be_bytes());
                        continue;
                    };
                    let _ = local_stream.set_nodelay(true);
                    let Ok(local_w) = local_stream.try_clone() else {
                        let _ = write_frame(&w, FRAME_CLOSE, &sid.to_be_bytes());
                        continue;
                    };
                    streams2.lock().unwrap().insert(sid, Arc::new(Mutex::new(local_w)));
                    std::thread::spawn(move || {
                        let mut r = local_stream;
                        let mut buf = vec![0u8; 16 * 1024];
                        loop {
                            match r.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => { if write_data(&w, sid, &buf[..n]).is_err() { break; } }
                                Err(_) => break,
                            }
                        }
                        let _ = write_frame(&w, FRAME_CLOSE, &sid.to_be_bytes());
                        streams2.lock().unwrap().remove(&sid);
                    });
                }
                Ok((FRAME_DATA, p)) if p.len() >= 4 => {
                    let sid = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
                    if let Some(w) = streams.lock().unwrap().get(&sid).cloned() {
                        let mut s = w.lock().unwrap_or_else(|e| e.into_inner());
                        if s.write_all(&p[4..]).is_err() { streams.lock().unwrap().remove(&sid); }
                    }
                }
                Ok((FRAME_CLOSE, p)) if p.len() >= 4 => {
                    let sid = u32::from_be_bytes([p[0], p[1], p[2], p[3]]);
                    if let Some(w) = streams.lock().unwrap().remove(&sid) {
                        let _ = w.lock().unwrap_or_else(|e| e.into_inner()).shutdown(Shutdown::Both);
                    }
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => continue,
                Err(_) => break,
            }
        }
        for (_, w) in streams.lock().unwrap().drain() {
            let _ = w.lock().unwrap_or_else(|e| e.into_inner()).shutdown(Shutdown::Both);
        }
    });
    let id = NEXT_RULE_ID.fetch_add(1, Ordering::Relaxed);
    let desc = format!("{} {} -> {}:{} (ctrl {}:{})", spec.name, spec.local, spec.server_host, actual_port, spec.server_host, spec.ctrl_port);
    rules().lock().unwrap().push(RunningRule { id, desc: desc.clone(), stop: stop.clone() });
    Ok(json!({
        "id": id,
        "name": spec.name,
        "local": spec.local,
        "remote_listen": format!("{}:{}", spec.server_host, actual_port),
        "server_ctrl": addr,
        "engine": "stardust-mux/1",
    }))
}

pub fn start_specs(specs: &[QuickSpec]) -> Result<Value, String> {
    let mut started = Vec::new();
    for s in specs {
        match start_client(s) {
            Ok(v) => started.push(v),
            Err(e) => {
                // 启动失败时回滚已启动规则，避免半开状态
                let _ = stop_rules(None);
                return Err(format!("规则 {} 启动失败: {e}", s.name));
            }
        }
    }
    Ok(json!({"started": started, "count": started.len()}))
}

/// 从 CLI 参数中解析 `serve` 参数。
pub fn parse_serve_args(args: &[String]) -> Result<(String, String, (u16, u16)), String> {
    let mut listen = "0.0.0.0:7000".to_string();
    let mut token = String::new();
    let mut allow = (1024u16, 65535u16);
    let mut i = 0;
    while i < args.len() {
        let next = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| format!("{} 缺少参数值", args[*i - 1]))
        };
        match args[i].as_str() {
            "--listen" | "-l" => listen = next(&mut i)?,
            "--token" | "-T" => token = next(&mut i)?,
            "--allow-ports" => {
                let v = next(&mut i)?;
                let (a, b) = v.split_once('-').ok_or("--allow-ports 格式应为 1024-65535")?;
                let a: u16 = a.parse().map_err(|_| "起始端口无效")?;
                let b: u16 = b.parse().map_err(|_| "结束端口无效")?;
                if a == 0 || b < a { return Err("端口范围无效".into()); }
                allow = (a, b);
            }
            a => return Err(format!("未知参数: {a}（用法: serve --listen 0.0.0.0:7000 --token <共享密钥> [--allow-ports 1024-65535]）")),
        }
        i += 1;
    }
    if token.len() < 6 { return Err("需要 --token <共享密钥>（至少 6 个字符）".into()); }
    Ok((listen, token, allow))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_syntax_parses() {
        let a: Vec<String> = vec!["-L", "tcp://127.0.0.1:22", "-F", "rtcp://192.168.1.10:8080", "-T", "secret123"].iter().map(|s| s.to_string()).collect();
        let s = parse_quick_args(&a).unwrap();
        assert_eq!(s.local, "127.0.0.1:22");
        assert_eq!(s.server_host, "192.168.1.10");
        assert_eq!(s.ctrl_port, 8080);
        assert_eq!(s.remote_port, 22);
        assert_eq!(s.token, "secret123");
        let a2: Vec<String> = vec!["-L", "tcp://127.0.0.1:3306", "-F", "rtcp://example.com:7000/13306", "-T", "abcdef"].iter().map(|s| s.to_string()).collect();
        let s2 = parse_quick_args(&a2).unwrap();
        assert_eq!(s2.remote_port, 13306);
        let a3: Vec<String> = vec!["-L", "tcp://127.0.0.1:3306", "-F", "rtcp://example.com:7000", "-T", "abcdef", "--remote-port", "23306"].iter().map(|s| s.to_string()).collect();
        assert_eq!(parse_quick_args(&a3).unwrap().remote_port, 23306);
        assert!(parse_quick_args(&["-L", "tcp://127.0.0.1:22", "-F", "rtcp://h:1"].iter().map(|s| s.to_string()).collect::<Vec<_>>()).is_err());
    }

    #[test]
    fn ini_config_parses() {
        let cfg = r#"
# 通用段
[common]
server_addr = 10.0.0.8
server_port = 7000
token = s3cr3t-token

[ssh]
type = tcp
local_ip = 127.0.0.1
local_port = 22
remote_port = 6000

[web]
type = tcp
local_ip = 192.168.1.5
local_port = 8080
remote_port = 18080
"#;
        let specs = parse_ini_config(cfg).unwrap();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].name, "ssh");
        assert_eq!(specs[0].local, "127.0.0.1:22");
        assert_eq!(specs[0].remote_port, 6000);
        assert_eq!(specs[0].server_host, "10.0.0.8");
        assert_eq!(specs[1].local, "192.168.1.5:8080");
        assert!(parse_ini_config("[common]\nserver_addr=x\n").is_err());
    }

    #[test]
    fn mux_end_to_end_local_echo() {
        // 本地起一个 echo 服务，再起内置转发服务器，把 echo 端口发布到远端随机端口，再连过去验证数据环路
        let echo = TcpListener::bind("127.0.0.1:0").unwrap();
        let echo_addr = echo.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            for conn in echo.incoming() {
                let Ok(mut c) = conn else { break };
                std::thread::spawn(move || {
                    let mut b = [0u8; 1024];
                    while let Ok(n) = c.read(&mut b) {
                        if n == 0 { break; }
                        if c.write_all(&b[..n]).is_err() { break; }
                    }
                });
            }
        });
        let srv = start_server("127.0.0.1:0", "testtoken", (1024, 65535)).unwrap();
        let srv_addr = srv["listen"].as_str().unwrap().to_string();
        let (host, port) = srv_addr.rsplit_once(':').unwrap();
        let spec = QuickSpec { name: "echo".into(), local: echo_addr, server_host: host.to_string(), ctrl_port: port.parse().unwrap(), remote_port: 0, token: "testtoken".into() };
        let started = start_client(&spec).unwrap();
        let remote = started["remote_listen"].as_str().unwrap().to_string();
        let mut c = TcpStream::connect(&remote).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(b"hello-stardust").unwrap();
        let mut buf = [0u8; 14];
        c.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello-stardust");
        // 错误 token 必须被拒绝
        let mut bad = TcpStream::connect(&srv_addr).unwrap();
        bad.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        bad.write_all(b"{\"op\":\"bind\",\"token\":\"wrongtoken\",\"remote_port\":0}\n").unwrap();
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        while bad.read(&mut b).map(|n| n > 0).unwrap_or(false) { if b[0] == b'\n' { break; } line.push(b[0]); }
        let v: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(v["ok"], false);
        let _ = stop_rules(None);
    }
}
