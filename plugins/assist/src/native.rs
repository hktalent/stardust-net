//! 远程协助原生媒体服务（Rust 抓屏/JPEG 编码/输入注入）。
//!
//! 版权与许可证说明：本文件中的 CGDisplayStream 推流抓屏部分适配自 RustDesk `libs/scrap/quartz`
//! （https://github.com/rustdesk/rustdesk，提交 0e8cfbf58014652b21589ca1d21eb95dd99fd469，AGPL-3.0；
//! 其上游 scrap 为 MIT，Copyright (c) 2017 Ram <quadrupleslap@gmail.com>）。本项目整体按 AGPL-3.0 发布，
//! 详见仓库根目录 LICENSE 与 THIRD_PARTY_NOTICES.md。
//!
//! 目标：把原先依赖 Python 子进程 + 系统截屏命令 + osascript 的热路径迁到 Rust：
//! - macOS 通过 CoreGraphics 抓屏、ImageIO 编码 JPEG、CGEvent 注入鼠标/键盘；
//! - 在 127.0.0.1 随机端口提供 `/health`、`/frame`、`/stream`、`/input`、`/config`；
//! - Python 控制面只负责 WebRTC/文件/剪贴板等协议，通过 `--native-url` 接入本服务；
//! - 其它平台暂保留原有回退路径（`supported()` 返回 false）。

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAX_HEADER: usize = 16 * 1024;
const MAX_BODY: usize = 128 * 1024;

#[derive(Clone, Debug)]
struct Config {
    fps: u32,
    max_width: u32,
    quality: u8,
}

impl Default for Config {
    fn default() -> Self {
        Config { fps: 12, max_width: 0, quality: 78 }
    }
}

struct Shared {
    cfg: Mutex<Config>,
    latest: Mutex<Latest>,
    cv: Condvar,
    stop: AtomicBool,
    seq: AtomicU64,
    capture_error: Mutex<String>,
    capture_mode: Mutex<String>,
    token: String,
}

struct Latest {
    jpeg: Vec<u8>,
    width: u32,
    height: u32,
    at: Option<Instant>,
}

impl Shared {
    fn publish(&self, jpeg: Vec<u8>, width: u32, height: u32) {
        let mut l = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        l.jpeg = jpeg;
        l.width = width;
        l.height = height;
        l.at = Some(Instant::now());
        self.seq.fetch_add(1, Ordering::Relaxed);
        self.cv.notify_all();
    }

    fn set_error(&self, msg: impl Into<String>) {
        *self.capture_error.lock().unwrap_or_else(|e| e.into_inner()) = msg.into();
    }
}

/// 原生助手句柄：停止信号 + 访问地址/令牌。
pub struct NativeHandle {
    base_url: String,
    token: String,
    shared: Arc<Shared>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl NativeHandle {
    pub fn base_url(&self) -> &str { &self.base_url }
    pub fn token(&self) -> &str { &self.token }
    pub fn stop(&self) { self.shared.stop.store(true, Ordering::SeqCst); self.shared.cv.notify_all(); }
}

impl Drop for NativeHandle {
    fn drop(&mut self) {
        self.stop();
        // 给抓屏/连接线程一点时间退出；不阻塞插件卸载太久
        for _ in 0..20 {
            if self.threads.iter().all(|t| t.is_finished()) { break; }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

pub fn supported() -> bool {
    cfg!(target_os = "macos")
}

/// 启动原生媒体服务（仅回环监听）。失败时返回 Err，由调用方回退 Python 助手。
pub fn start(view_only: bool) -> Result<NativeHandle, String> {
    if !supported() { return Err("当前平台未启用 Rust 原生媒体引擎".into()); }
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("绑定原生媒体端口失败: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let token = random_token();
    let shared = Arc::new(Shared {
        cfg: Mutex::new(Config::default()),
        latest: Mutex::new(Latest { jpeg: Vec::new(), width: 0, height: 0, at: None }),
        cv: Condvar::new(),
        stop: AtomicBool::new(false),
        seq: AtomicU64::new(0),
        capture_error: Mutex::new(String::new()),
        capture_mode: Mutex::new("starting".into()),
        token: token.clone(),
    });
    // 仅查看模式由 Python 权限层先拦截；原生层同样拒绝 input，避免绕过。
    let view_only_flag = Arc::new(AtomicBool::new(view_only));

    let mut threads = Vec::new();
    {
        let sh = shared.clone();
        threads.push(thread::spawn(move || capture_loop(sh)));
    }
    {
        let sh = shared.clone();
        let vo = view_only_flag.clone();
        threads.push(thread::spawn(move || accept_loop(listener, sh, vo)));
    }
    Ok(NativeHandle { base_url: format!("http://127.0.0.1:{port}"), token, shared, threads })
}

fn random_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for _ in 0..4 {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

fn capture_loop(sh: Arc<Shared>) {
    // 首选 CGDisplayStream 推流抓屏（参考 RustDesk libs/scrap）；不可用时回退拉取式抓屏。
    let mut push = match platform::PushCapture::start() {
        Ok(p) => {
            if let Ok(mut m) = sh.capture_mode.lock() { *m = "rust-cgdisplaystream".into(); }
            Some(p)
        }
        Err(e) => {
            // 没有权限时不缓存错误，由拉取路径在每一轮给出明确提示，用户授权后可自动恢复
            if !e.contains("未获得屏幕录制权限") { sh.set_error(e); }
            None
        }
    };
    let mut after_seq = 0u64;
    let mut consecutive_errors = 0u32;
    while !sh.stop.load(Ordering::SeqCst) {
        let cfg = sh.cfg.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let t0 = Instant::now();
        let frame_res: Result<Option<platform::Frame>, String>;
        let mut push_idle = false;
        if let Some(p) = push.as_ref() {
            if p.stopped() {
                push = None;
                continue;
            }
            // 屏幕静止时 CGDisplayStream 不推帧：等到下一个变化或 250ms 后检查停止标志
            match p.next_jpeg(&mut after_seq, cfg.max_width, cfg.quality, Duration::from_millis(250)) {
                Ok(Some(f)) => { frame_res = Ok(Some(f)); }
                Ok(None) => { frame_res = Ok(None); push_idle = true; }
                Err(e) => { frame_res = Err(e); }
            }
        } else {
            frame_res = platform::capture_jpeg(cfg.max_width, cfg.quality).map(Some);
        }
        match frame_res {
            Ok(Some(frame)) => {
                consecutive_errors = 0;
                sh.set_error("");
                if let Ok(mut m) = sh.capture_mode.lock() { *m = frame.mode.to_string(); }
                sh.publish(frame.jpeg, frame.width, frame.height);
            }
            Ok(None) => {
                if push_idle { continue; }
            }
            Err(e) => {
                consecutive_errors += 1;
                sh.set_error(e);
                // 无权限/无显示器：降低轮询频率，等待用户授权后自动恢复
                let backoff = (consecutive_errors.min(6) as u64) * 120;
                thread::sleep(Duration::from_millis(backoff));
                // 推流建立失败后尝试降级为拉取路径
                if push.is_some() { push = None; }
                continue;
            }
        }
        let interval = Duration::from_millis((1000 / cfg.fps.clamp(1, 60).max(1)) as u64);
        let elapsed = t0.elapsed();
        if interval > elapsed {
            let rem = interval - elapsed;
            let mut waited = Duration::ZERO;
            while waited < rem && !sh.stop.load(Ordering::SeqCst) {
                let step = Duration::from_millis(10).min(rem - waited);
                thread::sleep(step);
                waited += step;
            }
        }
    }
}

fn accept_loop(listener: TcpListener, sh: Arc<Shared>, view_only: Arc<AtomicBool>) {
    while !sh.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let s = sh.clone();
                let vo = view_only.clone();
                thread::spawn(move || { let _ = handle_conn(stream, s, vo); });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(8));
            }
            Err(_) => thread::sleep(Duration::from_millis(30)),
        }
    }
}

fn handle_conn(mut stream: TcpStream, sh: Arc<Shared>, view_only: Arc<AtomicBool>) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(15000)));
    let _ = stream.set_nodelay(true);
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let head_end = loop {
        if buf.len() > MAX_HEADER { return write_json(&mut stream, 431, &json!({"ok":false,"error":"header too large"})); }
        let n = stream.read(&mut tmp)?;
        if n == 0 { return Ok(()); }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") { break pos + 4; }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') { Some((p, q)) => (p.to_string(), q.to_string()), None => (target.clone(), String::new()) };
    let mut content_len = 0usize;
    let mut auth_ok = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if k == "content-length" { content_len = v.parse::<usize>().unwrap_or(0); }
            else if k == "x-stardust-native" && constant_eq(v, &sh.token) { auth_ok = true; }
        }
    }
    if content_len > MAX_BODY { return write_json(&mut stream, 413, &json!({"ok":false,"error":"body too large"})); }
    // /health 允许无令牌；其余接口必须带本次会话随机令牌，避免本机其它进程借用抓屏/注入能力
    if !path.eq("/health") && !auth_ok {
        return write_json(&mut stream, 403, &json!({"ok":false,"error":"forbidden"}));
    }
    let mut body = Vec::with_capacity(content_len);
    let already = buf.len().saturating_sub(head_end).min(content_len);
    body.extend_from_slice(&buf[head_end..head_end + already]);
    while body.len() < content_len {
        let need = (content_len - body.len()).min(tmp.len());
        let n = stream.read(&mut tmp[..need])?;
        if n == 0 { break; }
        body.extend_from_slice(&tmp[..n]);
    }
    match (method.as_str(), path.as_str()) {
        ("GET", "/health") => {
            let err = sh.capture_error.lock().map(|s| s.clone()).unwrap_or_default();
            let mode = sh.capture_mode.lock().map(|s| s.clone()).unwrap_or_default();
            let l = sh.latest.lock().unwrap_or_else(|e| e.into_inner());
            let cfg = sh.cfg.lock().unwrap_or_else(|e| e.into_inner()).clone();
            write_json(&mut stream, 200, &json!({
                "ok": err.is_empty(), "engine": "rust-native", "mode": mode, "error": err,
                "seq": sh.seq.load(Ordering::Relaxed), "width": l.width, "height": l.height,
                "fps": cfg.fps, "quality": cfg.quality, "view_only": view_only.load(Ordering::Relaxed),
                "trusted_input": platform::input_trusted(),
            }))
        }
        ("GET", "/frame") => {
            let q = Query::parse(&query);
            let wait_ms = q.get_u32("wait", 1500).min(5000);
            let deadline = Instant::now() + Duration::from_millis(wait_ms as u64);
            let mut l = sh.latest.lock().unwrap_or_else(|e| e.into_inner());
            while l.jpeg.is_empty() && Instant::now() < deadline && !sh.stop.load(Ordering::SeqCst) {
                let rem = deadline.saturating_duration_since(Instant::now());
                let (g, _) = sh.cv.wait_timeout(l, rem.min(Duration::from_millis(200))).unwrap_or_else(|e| e.into_inner());
                l = g;
            }
            if l.jpeg.is_empty() {
                let err = sh.capture_error.lock().map(|s| s.clone()).unwrap_or_default();
                return write_json(&mut stream, 503, &json!({"ok":false,"error": if err.is_empty() { "暂时没有画面".to_string() } else { err }}));
            }
            let data = l.jpeg.clone(); let w = l.width; let h = l.height; drop(l);
            write_binary(&mut stream, 200, "image/jpeg", &data, &[("X-Stardust-Width", &w.to_string()), ("X-Stardust-Height", &h.to_string()), ("X-Stardust-Seq", &sh.seq.load(Ordering::Relaxed).to_string())])
        }
        ("GET", "/stream") => stream_mjpeg(stream, sh, &query),
        ("POST", "/input") => {
            if view_only.load(Ordering::Relaxed) {
                return write_json(&mut stream, 403, &json!({"ok":false,"error":"当前为仅查看模式：仅可观看画面"}));
            }
            let ev: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let (ok, err) = platform::inject_event(&ev);
            let code = if ok { 200 } else { 200 };
            write_json(&mut stream, code, &json!({"ok": ok, "error": err}))
        }
        ("POST", "/config") => {
            let ev: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            if let Ok(mut cfg) = sh.cfg.lock() {
                if let Some(v) = ev.get("fps").and_then(Value::as_u64) { cfg.fps = (v as u32).clamp(1, 60); }
                if let Some(v) = ev.get("max_width").and_then(Value::as_u64) { cfg.max_width = (v as u32).min(7680); }
                if let Some(v) = ev.get("quality").and_then(Value::as_u64) { cfg.quality = (v as u8).clamp(10, 100); }
                write_json(&mut stream, 200, &json!({"ok":true,"fps":cfg.fps,"max_width":cfg.max_width,"quality":cfg.quality}))
            } else {
                write_json(&mut stream, 500, &json!({"ok":false,"error":"config lock"}))
            }
        }
        _ => write_json(&mut stream, 404, &json!({"ok":false,"error":"not found"})),
    }
}

fn stream_mjpeg(mut stream: TcpStream, sh: Arc<Shared>, query: &str) -> std::io::Result<()> {
    let q = Query::parse(query);
    let max_fps = q.get_u32("fps", 15).clamp(1, 60);
    let min_interval = Duration::from_millis((1000 / max_fps) as u64);
    // 等首帧，没有画面时返回 JSON 503，便于 Python 端识别并记录原因
    {
        let deadline = Instant::now() + Duration::from_millis(2500);
        let mut l = sh.latest.lock().unwrap_or_else(|e| e.into_inner());
        while l.jpeg.is_empty() && Instant::now() < deadline && !sh.stop.load(Ordering::SeqCst) {
            let rem = deadline.saturating_duration_since(Instant::now());
            let (g, _) = sh.cv.wait_timeout(l, rem.min(Duration::from_millis(200))).unwrap_or_else(|e| e.into_inner());
            l = g;
        }
        if l.jpeg.is_empty() {
            let err = sh.capture_error.lock().map(|s| s.clone()).unwrap_or_default();
            drop(l);
            return write_json(&mut stream, 503, &json!({"ok":false,"error": if err.is_empty() { "暂时没有画面".to_string() } else { err }}));
        }
    }
    let header = "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=stardustframe\r\nCache-Control: no-store\r\nConnection: close\r\nPragma: no-cache\r\n\r\n";
    stream.write_all(header.as_bytes())?;
    let mut last_seq = 0u64;
    let mut last_sent: Option<Instant> = None;
    while !sh.stop.load(Ordering::SeqCst) {
        let (data, seq) = {
            let mut l = sh.latest.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let fresh = !l.jpeg.is_empty() && sh.seq.load(Ordering::Relaxed) != last_seq;
                if fresh || sh.stop.load(Ordering::SeqCst) { break; }
                let (g, _) = sh.cv.wait_timeout(l, Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner());
                l = g;
            }
            (l.jpeg.clone(), sh.seq.load(Ordering::Relaxed))
        };
        if sh.stop.load(Ordering::SeqCst) { break; }
        if data.is_empty() || seq == last_seq { continue; }
        if let Some(prev) = last_sent {
            let elapsed = prev.elapsed();
            if elapsed < min_interval {
                thread::sleep(min_interval - elapsed);
            }
        }
        let part = format!("--stardustframe\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", data.len());
        if stream.write_all(part.as_bytes()).is_err() || stream.write_all(&data).is_err() || stream.write_all(b"\r\n").is_err() {
            break;
        }
        last_seq = seq;
        last_sent = Some(Instant::now());
    }
    Ok(())
}

struct Query(Vec<(String, String)>);
impl Query {
    fn parse(q: &str) -> Self {
        let mut v = Vec::new();
        for pair in q.split('&') {
            if pair.is_empty() { continue; }
            let (k, val) = pair.split_once('=').unwrap_or((pair, ""));
            v.push((k.to_string(), val.to_string()));
        }
        Query(v)
    }
    fn get_u32(&self, key: &str, default: u32) -> u32 {
        self.0.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.parse::<u32>().ok()).unwrap_or(default)
    }
}

fn write_json(stream: &mut TcpStream, code: u16, body: &Value) -> std::io::Result<()> {
    let bytes = body.to_string();
    write_binary(stream, code, "application/json; charset=utf-8", bytes.as_bytes(), &[])
}

fn write_binary(stream: &mut TcpStream, code: u16, ctype: &str, data: &[u8], extra: &[(&str, &str)]) -> std::io::Result<()> {
    let reason = match code { 200 => "OK", 403 => "Forbidden", 404 => "Not Found", 413 => "Payload Too Large", 431 => "Request Header Fields Too Large", 503 => "Service Unavailable", _ => "OK" };
    let mut head = format!("HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n", data.len());
    for (k, v) in extra { head.push_str(&format!("{k}: {v}\r\n")); }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(data)?;
    stream.flush()
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() { return None; }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn constant_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() { return false; }
    let mut diff = 0u8;
    for i in 0..a.len() { diff |= a[i] ^ b[i]; }
    diff == 0
}

// ===========================================================================
// macOS 原生实现：CoreGraphics 抓屏 + ImageIO JPEG 编码 + CGEvent 输入
// ===========================================================================
#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use block::{Block, ConcreteBlock};
    use std::ffi::{c_char, c_void};

    #[repr(C)] #[derive(Clone, Copy)] struct CGPoint { x: f64, y: f64 }
    #[repr(C)] #[derive(Clone, Copy)] struct CGSize { width: f64, height: f64 }
    #[repr(C)] #[derive(Clone, Copy)] struct CGRect { origin: CGPoint, size: CGSize }
    type CGImageRef = *mut c_void;
    type CGContextRef = *mut c_void;
    type CGColorSpaceRef = *mut c_void;
    type CFRef = *mut c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const c_void);
        fn CFDataCreateMutable(allocator: *const c_void, capacity: isize) -> CFRef;
        fn CFDataGetLength(data: *const c_void) -> isize;
        fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
        fn CFStringCreateWithCString(allocator: *const c_void, s: *const c_char, encoding: u32) -> CFRef;
        fn CFNumberCreate(allocator: *const c_void, the_type: i32, value_ptr: *const c_void) -> CFRef;
        fn CFDictionaryCreate(allocator: *const c_void, keys: *const *const c_void, values: *const *const c_void, num_values: isize, key_callbacks: *const c_void, value_callbacks: *const c_void) -> CFRef;
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayCreateImage(display: u32) -> CGImageRef;
        fn CGImageCreate(width: usize, height: usize, bits_per_component: usize, bits_per_pixel: usize, bytes_per_row: usize, space: CGColorSpaceRef, bitmap_info: u32, provider: *mut c_void, decode: *const c_void, should_interpolate: bool, intent: u32) -> CGImageRef;
        fn CGDataProviderCreateWithData(info: *mut c_void, data: *const c_void, size: usize, release_data: *const c_void) -> *mut c_void;
        fn CGDisplayBounds(display: u32) -> CGRect;
        fn CGImageGetWidth(image: CGImageRef) -> usize;
        fn CGImageGetHeight(image: CGImageRef) -> usize;
        fn CGImageRelease(image: CGImageRef);
        fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
        fn CGColorSpaceRelease(space: CGColorSpaceRef);
        fn CGBitmapContextCreate(data: *mut c_void, width: usize, height: usize, bits_per_component: usize, bytes_per_row: usize, space: CGColorSpaceRef, bitmap_info: u32) -> CGContextRef;
        fn CGBitmapContextCreateImage(ctx: CGContextRef) -> CGImageRef;
        fn CGContextDrawImage(ctx: CGContextRef, rect: CGRect, image: CGImageRef);
        fn CGContextSetInterpolationQuality(ctx: CGContextRef, quality: i32);
        fn CGContextRelease(ctx: CGContextRef);
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
        fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
        fn CGDisplayModeGetPixelHeight(mode: *mut c_void) -> usize;
        fn CGDisplayPixelsWide(display: u32) -> usize;
        fn CGDisplayPixelsHigh(display: u32) -> usize;
        fn CGDisplayStreamCreateWithDispatchQueue(display: u32, output_width: usize, output_height: usize, pixel_format: u32, properties: *mut c_void, queue: *mut c_void, handler: *const c_void) -> *mut c_void;
        fn CGDisplayStreamStart(stream: *mut c_void) -> i32;
        fn CGDisplayStreamStop(stream: *mut c_void) -> i32;
        static kCGDisplayStreamShowCursor: *const c_void;
        static kCGDisplayStreamPreserveAspectRatio: *const c_void;
        static kCGDisplayStreamMinimumFrameTime: *const c_void;
        static kCGDisplayStreamQueueDepth: *const c_void;
        static kCFBooleanTrue: *const c_void;
        static kCFBooleanFalse: *const c_void;
        fn CGEventCreateMouseEvent(source: *mut c_void, mouse_type: u32, mouse_cursor_position: CGPoint, mouse_button: u32) -> *mut c_void;
        fn CGEventCreateKeyboardEvent(source: *mut c_void, virtual_key: u16, key_down: bool) -> *mut c_void;
        fn CGEventCreateScrollWheelEvent2(source: *mut c_void, units: u32, wheel_count: u32, wheel1: i32, wheel2: i32, wheel3: i32) -> *mut c_void;
        fn CGEventKeyboardSetUnicodeString(event: *mut c_void, length: u32, string: *const u16);
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
        fn CGEventPost(tap: u32, event: *mut c_void);
        fn CGEventSourceCreate(state: i32) -> *mut c_void;
    }

    #[link(name = "IOSurface", kind = "framework")]
    extern "C" {
        fn IOSurfaceGetBaseAddressOfPlane(surface: *mut c_void, plane: usize) -> *mut c_void;
        fn IOSurfaceGetBytesPerRowOfPlane(surface: *mut c_void, plane: usize) -> usize;
        fn IOSurfaceLock(surface: *mut c_void, options: u32, seed: *mut u32) -> i32;
        fn IOSurfaceUnlock(surface: *mut c_void, options: u32, seed: *mut u32) -> i32;
    }

    #[link(name = "System", kind = "dylib")]
    extern "C" {
        fn dispatch_queue_create(label: *const c_char, attr: *mut c_void) -> *mut c_void;
        fn dispatch_release(object: *mut c_void);
    }

    #[link(name = "ImageIO", kind = "framework")]
    extern "C" {
        fn CGImageDestinationCreateWithData(data: CFRef, uti: *const c_void, count: usize, options: *const c_void) -> CFRef;
        fn CGImageDestinationAddImage(dest: CFRef, image: CGImageRef, properties: *const c_void);
        fn CGImageDestinationFinalize(dest: CFRef) -> bool;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }

    pub struct Frame {
        pub jpeg: Vec<u8>,
        pub width: u32,
        pub height: u32,
        pub mode: &'static str,
    }

    unsafe fn cf_release(p: CFRef) { if !p.is_null() { CFRelease(p as *const c_void); } }

    /// 把 CGImage 编码为 JPEG；max_width>0 且小于源宽时先用位图上下文缩放。
    unsafe fn encode_jpeg(src: CGImageRef, max_width: u32, quality: u8) -> Result<Vec<u8>, String> {
        let sw = CGImageGetWidth(src);
        let sh = CGImageGetHeight(src);
        if sw == 0 || sh == 0 { return Err("抓屏返回空图像".into()); }
        let mut scaled: CGImageRef = std::ptr::null_mut();
        let mut ctx: CGContextRef = std::ptr::null_mut();
        let mut space: CGColorSpaceRef = std::ptr::null_mut();
        let mut pixels: Vec<u8> = Vec::new();
        let use_image: CGImageRef;
        if max_width > 0 && (max_width as usize) < sw {
            let tw = max_width as usize;
            let th = ((sh as f64) * (tw as f64) / (sw as f64)).round().max(1.0) as usize;
            space = CGColorSpaceCreateDeviceRGB();
            if space.is_null() { return Err("创建设备色彩空间失败".into()); }
            pixels.resize(tw * th * 4, 0);
            // kCGImageAlphaPremultipliedLast (1) | kCGBitmapByteOrder32Big (4 << 12)
            ctx = CGBitmapContextCreate(pixels.as_mut_ptr() as *mut c_void, tw, th, 8, tw * 4, space, 1 | (4 << 12));
            if ctx.is_null() {
                CGColorSpaceRelease(space);
                return Err("创建缩放位图上下文失败".into());
            }
            CGContextSetInterpolationQuality(ctx, 3);
            CGContextDrawImage(ctx, CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: tw as f64, height: th as f64 } }, src);
            scaled = CGBitmapContextCreateImage(ctx);
            if scaled.is_null() {
                CGContextRelease(ctx); CGColorSpaceRelease(space);
                return Err("缩放抓屏图像失败".into());
            }
            use_image = scaled;
        } else {
            use_image = src;
        }

        let data = CFDataCreateMutable(std::ptr::null(), 0);
        if data.is_null() {
            if !scaled.is_null() { CGImageRelease(scaled); }
            if !ctx.is_null() { CGContextRelease(ctx); }
            if !space.is_null() { CGColorSpaceRelease(space); }
            return Err("创建 CFMutableData 失败".into());
        }
        let uti = CFStringCreateWithCString(std::ptr::null(), b"public.jpeg\0".as_ptr() as *const c_char, 0x0800_0100);
        let dest = CGImageDestinationCreateWithData(data, uti as *const c_void, 1, std::ptr::null());
        if dest.is_null() {
            cf_release(uti); cf_release(data);
            if !scaled.is_null() { CGImageRelease(scaled); }
            if !ctx.is_null() { CGContextRelease(ctx); }
            if !space.is_null() { CGColorSpaceRelease(space); }
            return Err("创建 JPEG 编码器失败".into());
        }
        let q = (quality as f64 / 100.0).clamp(0.1, 1.0);
        let key = CFStringCreateWithCString(std::ptr::null(), b"kCGImageDestinationLossyCompressionQuality\0".as_ptr() as *const c_char, 0x0800_0100);
        let num = CFNumberCreate(std::ptr::null(), 13 /* kCFNumberDoubleType */, &q as *const f64 as *const c_void);
        let keys: [*const c_void; 1] = [key as *const c_void];
        let vals: [*const c_void; 1] = [num as *const c_void];
        let props = CFDictionaryCreate(std::ptr::null(), keys.as_ptr(), vals.as_ptr(), 1,
            &kCFTypeDictionaryKeyCallBacks as *const u8 as *const c_void,
            &kCFTypeDictionaryValueCallBacks as *const u8 as *const c_void);
        CGImageDestinationAddImage(dest, use_image, props as *const c_void);
        let ok = CGImageDestinationFinalize(dest);
        let mut out = Vec::new();
        if ok {
            let len = CFDataGetLength(data as *const c_void);
            let ptr = CFDataGetBytePtr(data as *const c_void);
            if len > 0 && !ptr.is_null() { out.extend_from_slice(std::slice::from_raw_parts(ptr, len as usize)); }
        }
        cf_release(props); cf_release(num); cf_release(key); cf_release(dest); cf_release(uti); cf_release(data);
        if !scaled.is_null() { CGImageRelease(scaled); }
        if !ctx.is_null() { CGContextRelease(ctx); }
        if !space.is_null() { CGColorSpaceRelease(space); }
        if out.is_empty() { Err("JPEG 编码结果为空".into()) } else { Ok(out) }
    }

    /// 一帧来自 CGDisplayStream 的 BGRA 原始像素（结构参考 RustDesk libs/scrap/quartz/frame.rs，MIT）。
    pub struct RawFrame {
        pub width: usize,
        pub height: usize,
        pub stride: usize,
        pub data: Vec<u8>,
        pub seq: u64,
    }

    struct StreamState {
        frame: Mutex<Option<RawFrame>>,
        cv: Condvar,
        stopped: AtomicBool,
        seq: AtomicU64,
    }

    /// macOS CGDisplayStream 推流抓屏（适配自 RustDesk libs/scrap/quartz 的 CGDisplayStream 用法，MIT）。
    /// 相比 CGDisplayCreateImage 的“每帧全屏拉取”，这里由系统在屏幕变化时推送 IOSurface，只在回调里做一次内存拷贝。
    pub struct StreamCapture {
        stream: *mut c_void,
        queue: *mut c_void,
        state: Arc<StreamState>,
        width: usize,
        height: usize,
    }

    impl StreamCapture {
        pub fn start() -> Result<Self, String> {
            unsafe {
                if !CGPreflightScreenCaptureAccess() {
                    return Err("未获得屏幕录制权限：请在 系统设置 → 隐私与安全性 → 屏幕录制 中授权星尘之网/终端".into());
                }
                let display = CGMainDisplayID();
                let mode = CGDisplayCopyDisplayMode(display);
                let (mut width, mut height) = if !mode.is_null() {
                    let w = CGDisplayModeGetPixelWidth(mode);
                    let h = CGDisplayModeGetPixelHeight(mode);
                    CFRelease(mode as *const c_void);
                    (w, h)
                } else { (0, 0) };
                if width == 0 || height == 0 {
                    width = CGDisplayPixelsWide(display);
                    height = CGDisplayPixelsHigh(display);
                }
                if width == 0 || height == 0 { return Err("无法获取主显示器分辨率".into()); }

                let state = Arc::new(StreamState {
                    frame: Mutex::new(None),
                    cv: Condvar::new(),
                    stopped: AtomicBool::new(false),
                    seq: AtomicU64::new(0),
                });
                let st = state.clone();
                let handler = ConcreteBlock::new(move |status: i32, _time: u64, surface: *mut c_void, _update: *mut c_void| {
                    if status == 3 { // kCGDisplayStreamFrameStatusStopped
                        st.stopped.store(true, Ordering::SeqCst);
                        st.cv.notify_all();
                        return;
                    }
                    if status != 0 || surface.is_null() { return; } // 0 = FrameComplete
                    unsafe {
                        if IOSurfaceLock(surface, 1 /* read only */, std::ptr::null_mut()) != 0 { return; }
                        let base = IOSurfaceGetBaseAddressOfPlane(surface, 0) as *const u8;
                        let stride = IOSurfaceGetBytesPerRowOfPlane(surface, 0);
                        let len = stride * height;
                        let mut data = vec![0u8; len];
                        if !base.is_null() {
                            std::ptr::copy_nonoverlapping(base, data.as_mut_ptr(), len);
                        }
                        IOSurfaceUnlock(surface, 1, std::ptr::null_mut());
                        let seq = st.seq.fetch_add(1, Ordering::Relaxed) + 1;
                        let mut guard = st.frame.lock().unwrap_or_else(|e| e.into_inner());
                        *guard = Some(RawFrame { width, height, stride, data, seq });
                        st.cv.notify_all();
                    }
                }).copy();
                let queue = dispatch_queue_create(b"com.stardust.assist.displaystream\0".as_ptr() as *const c_char, std::ptr::null_mut());
                if queue.is_null() { return Err("创建 dispatch queue 失败".into()); }

                // 属性字典：显示光标、保持宽高比、最小帧间隔、队列深度 3（参考 scrap/quartz/config.rs）
                let throttle: f64 = 1.0 / 60.0;
                let queue_len: i8 = 3;
                let num_throttle = CFNumberCreate(std::ptr::null(), 13 /* Double */, &throttle as *const f64 as *const c_void);
                let num_queue = CFNumberCreate(std::ptr::null(), 1 /* SInt8 */, &queue_len as *const i8 as *const c_void);
                let keys: [*const c_void; 4] = [kCGDisplayStreamShowCursor, kCGDisplayStreamPreserveAspectRatio, kCGDisplayStreamMinimumFrameTime, kCGDisplayStreamQueueDepth];
                let vals: [*const c_void; 4] = [kCFBooleanTrue as *const c_void, kCFBooleanTrue as *const c_void, num_throttle as *const c_void, num_queue as *const c_void];
                let props = CFDictionaryCreate(std::ptr::null(), keys.as_ptr(), vals.as_ptr(), 4,
                    &kCFTypeDictionaryKeyCallBacks as *const u8 as *const c_void,
                    &kCFTypeDictionaryValueCallBacks as *const u8 as *const c_void);
                // 'BGRA' packed little-endian
                let pixfmt = (('B' as u32) << 24) | (('G' as u32) << 16) | (('R' as u32) << 8) | ('A' as u32);
                let stream = CGDisplayStreamCreateWithDispatchQueue(display, width, height, pixfmt, props,
                    queue, &*handler as *const Block<_, _> as *const c_void);
                cf_release(props); cf_release(num_throttle); cf_release(num_queue);
                if stream.is_null() {
                    dispatch_release(queue);
                    return Err("创建 CGDisplayStream 失败".into());
                }
                let err = CGDisplayStreamStart(stream);
                if err != 0 {
                    cf_release(stream);
                    dispatch_release(queue);
                    return Err(format!("启动 CGDisplayStream 失败（CGError={err}）"));
                }
                Ok(StreamCapture { stream, queue, state, width, height })
            }
        }

        pub fn width(&self) -> usize { self.width }
        pub fn height(&self) -> usize { self.height }

        /// 阻塞等待下一帧（最多 timeout），只返回比 `after_seq` 更新的帧。
        pub fn next_frame(&self, after_seq: u64, timeout: Duration) -> Option<RawFrame> {
            let deadline = Instant::now() + timeout;
            let mut guard = self.state.frame.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if self.state.stopped.load(Ordering::SeqCst) { return None; }
                if let Some(f) = guard.as_ref() {
                    if f.seq > after_seq {
                        return guard.take();
                    }
                }
                let now = Instant::now();
                if now >= deadline { return None; }
                let (g, _) = self.state.cv.wait_timeout(guard, (deadline - now).min(Duration::from_millis(200))).unwrap_or_else(|e| e.into_inner());
                guard = g;
            }
        }

        pub fn stopped(&self) -> bool { self.state.stopped.load(Ordering::SeqCst) }
    }

    impl Drop for StreamCapture {
        fn drop(&mut self) {
            if !self.stream.is_null() {
                unsafe {
                    let _ = CGDisplayStreamStop(self.stream);
                    // 等回调收到 Stopped，避免释放队列后仍有回调访问
                    for _ in 0..50 {
                        if self.state.stopped.load(Ordering::SeqCst) { break; }
                        thread::sleep(Duration::from_millis(5));
                    }
                    cf_release(self.stream);
                    if !self.queue.is_null() { dispatch_release(self.queue); }
                }
            }
        }
    }

    /// 把 BGRA 原始帧编码为 JPEG（缩放/质量复用 encode_jpeg）。参考 RustDesk scrap Frame 的像素布局。
    pub fn encode_raw_jpeg(frame: &RawFrame, max_width: u32, quality: u8) -> Result<Frame, String> {
        unsafe {
            let space = CGColorSpaceCreateDeviceRGB();
            if space.is_null() { return Err("创建设备色彩空间失败".into()); }
            // kCGImageAlphaPremultipliedFirst (2) | kCGBitmapByteOrder32Little (2 << 12)
            let info = 2u32 | (2u32 << 12);
            let provider = CGDataProviderCreateWithData(std::ptr::null_mut(), frame.data.as_ptr() as *const c_void, frame.data.len(), std::ptr::null());
            if provider.is_null() { CGColorSpaceRelease(space); return Err("创建图像数据提供器失败".into()); }
            let img = CGImageCreate(frame.width, frame.height, 8, 32, frame.stride, space, info, provider, std::ptr::null(), false, 0);
            CFRelease(provider as *const c_void);
            if img.is_null() { CGColorSpaceRelease(space); return Err("从 BGRA 帧创建图像失败".into()); }
            let jpeg = encode_jpeg(img, max_width, quality);
            CGImageRelease(img);
            CGColorSpaceRelease(space);
            let jpeg = jpeg?;
            let (w, h) = if max_width > 0 && (max_width as usize) < frame.width {
                let th = ((frame.height as f64) * (max_width as f64) / (frame.width as f64)).round().max(1.0) as u32;
                (max_width, th)
            } else { (frame.width as u32, frame.height as u32) };
            Ok(Frame { jpeg, width: w, height: h, mode: "rust-cgdisplaystream-imageio" })
        }
    }

    /// 供 capture_loop 使用的推流抓屏句柄。
    pub struct PushCapture(StreamCapture);

    impl PushCapture {
        pub fn start() -> Result<Self, String> { Ok(PushCapture(StreamCapture::start()?)) }
        pub fn stopped(&self) -> bool { self.0.stopped() }
        pub fn next_jpeg(&self, after_seq: &mut u64, max_width: u32, quality: u8, timeout: Duration) -> Result<Option<Frame>, String> {
            match self.0.next_frame(*after_seq, timeout) {
                Some(raw) => {
                    *after_seq = raw.seq;
                    encode_raw_jpeg(&raw, max_width, quality).map(Some)
                }
                None => Ok(None),
            }
        }
    }

    pub fn capture_jpeg(max_width: u32, quality: u8) -> Result<Frame, String> {
        unsafe {
            if !CGPreflightScreenCaptureAccess() {
                return Err("未获得屏幕录制权限：请在 系统设置 → 隐私与安全性 → 屏幕录制 中授权星尘之网/终端".into());
            }
            let display = CGMainDisplayID();
            let img = CGDisplayCreateImage(display);
            if img.is_null() { return Err("抓屏失败（可能缺少屏幕录制权限或没有显示器）".into()); }
            let sw = CGImageGetWidth(img) as u32;
            let sh = CGImageGetHeight(img) as u32;
            let res = encode_jpeg(img, max_width, quality);
            CGImageRelease(img);
            let jpeg = res?;
            let (w, h) = if max_width > 0 && max_width < sw {
                let tw = max_width;
                let th = ((sh as f64) * (tw as f64) / (sw as f64)).round().max(1.0) as u32;
                (tw, th)
            } else { (sw, sh) };
            Ok(Frame { jpeg, width: w, height: h, mode: "rust-coregraphics-imageio" })
        }
    }

    pub fn input_trusted() -> bool { unsafe { AXIsProcessTrusted() } }

    fn source() -> *mut c_void {
        unsafe { CGEventSourceCreate(1 /* kCGEventSourceStateHIDSystemState */) }
    }

    fn post(event: *mut c_void) {
        if event.is_null() { return; }
        unsafe { CGEventPost(0 /* kCGHIDEventTap */, event); CFRelease(event); }
    }

    fn screen_point(nx: f64, ny: f64) -> CGPoint {
        unsafe {
            let d = CGMainDisplayID();
            let b = CGDisplayBounds(d);
            CGPoint {
                x: b.origin.x + b.size.width * nx.clamp(0.0, 1.0),
                y: b.origin.y + b.size.height * ny.clamp(0.0, 1.0),
            }
        }
    }

    fn mouse_event(kind: u32, p: CGPoint, button: u32, click_state: i64) -> *mut c_void {
        unsafe {
            let ev = CGEventCreateMouseEvent(source(), kind, p, button);
            if !ev.is_null() && click_state > 0 {
                CGEventSetIntegerValueField(ev, 1 /* kCGMouseEventClickState */, click_state);
            }
            ev
        }
    }

    pub fn inject_event(ev: &Value) -> (bool, String) {
        if !input_trusted() {
            return (false, "未获得辅助功能权限：请在 系统设置 → 隐私与安全性 → 辅助功能 中授权星尘之网/终端".into());
        }
        let ty = ev.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "move" => {
                let x = ev.get("x").and_then(Value::as_f64).unwrap_or(0.0);
                let y = ev.get("y").and_then(Value::as_f64).unwrap_or(0.0);
                post(mouse_event(5 /* moved */, screen_point(x, y), 0, 0));
                (true, String::new())
            }
            "click" => {
                let x = ev.get("x").and_then(Value::as_f64).unwrap_or(0.0);
                let y = ev.get("y").and_then(Value::as_f64).unwrap_or(0.0);
                let button = ev.get("button").and_then(Value::as_i64).unwrap_or(0);
                let count = ev.get("count").and_then(Value::as_i64).unwrap_or(1).clamp(1, 3);
                let p = screen_point(x, y);
                let (down, up, btn) = if button == 2 { (3, 4, 1) } else if button == 1 { (25, 26, 2) } else { (1, 2, 0) };
                for i in 1..=count {
                    post(mouse_event(down, p, btn, i));
                    thread::sleep(Duration::from_millis(25));
                    post(mouse_event(up, p, btn, i));
                    if i < count { thread::sleep(Duration::from_millis(55)); }
                }
                (true, String::new())
            }
            "scroll" => {
                let dy = ev.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
                let dx = ev.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
                let ev2 = unsafe { CGEventCreateScrollWheelEvent2(source(), 1 /* line */, 2, (-dy).round() as i32, dx.round() as i32, 0) };
                post(ev2);
                (true, String::new())
            }
            "key" => {
                let spec = ev.get("key").and_then(Value::as_str).unwrap_or("");
                inject_chord(spec)
            }
            "type" => {
                let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
                inject_text(text)
            }
            _ => (false, "unknown input type".into()),
        }
    }

    fn inject_chord(spec: &str) -> (bool, String) {
        let raw = spec.trim().to_ascii_lowercase();
        if raw.is_empty() { return (false, "空按键".into()); }
        let mut mods: u64 = 0;
        let mut key = String::new();
        for part in raw.split('+').map(|p| p.trim()).filter(|p| !p.is_empty()) {
            match part {
                "cmd" | "command" | "meta" | "super" | "win" | "windows" => mods |= 1 << 20,
                "ctrl" | "control" => mods |= 1 << 18,
                "alt" | "option" | "opt" => mods |= 1 << 19,
                "shift" => mods |= 1 << 17,
                other => key = other.to_string(),
            }
        }
        let code = key_code(&key);
        let Some(code) = code else { return (false, format!("不支持的按键: {key}")); };
        unsafe {
            let src = source();
            let down = CGEventCreateKeyboardEvent(src, code, true);
            let up = CGEventCreateKeyboardEvent(src, code, false);
            if mods != 0 {
                CGEventSetFlags(down, mods);
                CGEventSetFlags(up, mods);
            }
            post(down);
            thread::sleep(Duration::from_millis(18));
            post(up);
            pump(15);
        }
        (true, String::new())
    }

    /// 通过 Unicode 字符串事件输入文字（支持中文/emoji），每次最多 20 个 UTF-16 单元。
    fn inject_text(text: &str) -> (bool, String) {
        let units: Vec<u16> = text.encode_utf16().take(2000).collect();
        if units.is_empty() { return (false, String::new()); }
        unsafe {
            let src = source();
            for chunk in units.chunks(20) {
                let down = CGEventCreateKeyboardEvent(src, 0, true);
                let up = CGEventCreateKeyboardEvent(src, 0, false);
                if down.is_null() || up.is_null() { return (false, "创建键盘事件失败".into()); }
                CGEventKeyboardSetUnicodeString(down, chunk.len() as u32, chunk.as_ptr());
                CGEventKeyboardSetUnicodeString(up, chunk.len() as u32, chunk.as_ptr());
                post(down);
                post(up);
                pump(12);
            }
        }
        (true, String::new())
    }

    // 短暂让出 CPU，让刚投递的 CGEvent 尽快被系统事件队列取走。
    fn pump(ms: u64) {
        thread::sleep(Duration::from_millis(ms));
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn encodes_synthetic_bitmap_to_resized_jpeg() {
            unsafe {
                let space = CGColorSpaceCreateDeviceRGB();
                assert!(!space.is_null());
                let ctx = CGBitmapContextCreate(std::ptr::null_mut(), 64, 48, 8, 0, space, 1 | (4 << 12));
                assert!(!ctx.is_null(), "bitmap context");
                let img = CGBitmapContextCreateImage(ctx);
                assert!(!img.is_null(), "bitmap image");
                let jpeg = encode_jpeg(img, 32, 75).expect("jpeg encode");
                assert!(jpeg.len() > 100 && jpeg[0] == 0xff && jpeg[1] == 0xd8, "jpeg magic");
                assert!(jpeg[jpeg.len() - 2] == 0xff && jpeg[jpeg.len() - 1] == 0xd9, "jpeg end");
                CGImageRelease(img);
                CGContextRelease(ctx);
                CGColorSpaceRelease(space);
            }
        }

        #[test]
        fn cgdisplaystream_push_delivers_bgra_frame() {
            unsafe {
                if !CGPreflightScreenCaptureAccess() { return; }
            }
            // 推流抓屏只在画面变化时推送；轻微移动鼠标触发首帧。
            extern "C" { fn CGWarpMouseCursorPosition(p: CGPoint) -> i32; fn CGEventCreate(source: *const c_void) -> *mut c_void; fn CGEventGetLocation(ev: *mut c_void) -> CGPoint; }
            let orig = unsafe { let ev = CGEventCreate(std::ptr::null()); CGEventGetLocation(ev) };
            let cap = StreamCapture::start().expect("start CGDisplayStream");
            let mut after = 0u64;
            let mut got = None;
            for _ in 0..40 {
                unsafe { let _ = CGWarpMouseCursorPosition(CGPoint { x: orig.x + 3.0, y: orig.y + 2.0 }); }
                if let Some(f) = cap.next_frame(after, Duration::from_millis(80)) {
                    after = f.seq;
                    got = Some(f);
                    break;
                }
            }
            unsafe { let _ = CGWarpMouseCursorPosition(orig); }
            let f = got.expect("CGDisplayStream should deliver a frame when screen changes");
            assert_eq!(f.data.len(), f.stride * f.height);
            assert!(f.width >= 320 && f.height >= 200);
            // BGRA 原始帧经 ImageIO 编码后应得到合法 JPEG
            let enc = encode_raw_jpeg(&f, 640, 70).expect("encode raw frame");
            assert_eq!(&enc.jpeg[..2], &[0xff, 0xd8]);
            assert_eq!(enc.width, 640);
        }

        #[test]
        fn captures_real_screen_when_permitted() {
            unsafe {
                if !CGPreflightScreenCaptureAccess() { return; }
            }
            for i in 0..5 {
                let t0 = std::time::Instant::now();
                let f = capture_jpeg(if i >= 3 { 1280 } else { 0 }, 78).expect("real screen capture");
                eprintln!("capture_jpeg[{}]: {}x{} {} bytes in {:?}", i, f.width, f.height, f.jpeg.len(), t0.elapsed());
                assert!(f.jpeg.len() > 200 && f.width > 0 && f.height > 0);
                assert_eq!(&f.jpeg[..2], &[0xff, 0xd8]);
            }
        }
    }

    fn key_code(k: &str) -> Option<u16> {
        let s = match k {
            "return" | "enter" => "enter", "escape" | "esc" => "esc", "backspace" | "delete" => "delete",
            "forwarddelete" | "del" => "forwarddelete", "spacebar" | "space" => "space",
            "arrowup" | "up" => "up", "arrowdown" | "down" => "down", "arrowleft" | "left" => "left",
            "arrowright" | "right" => "right", "pgup" | "pageup" => "pageup", "pgdn" | "pagedown" => "pagedown",
            other => other,
        };
        let code = match s {
            "a" => 0, "s" => 1, "d" => 2, "f" => 3, "h" => 4, "g" => 5, "z" => 6, "x" => 7, "c" => 8,
            "v" => 9, "b" => 11, "q" => 12, "w" => 13, "e" => 14, "r" => 15, "y" => 16, "t" => 17,
            "1" => 18, "2" => 19, "3" => 20, "4" => 21, "6" => 22, "5" => 23, "=" => 24, "9" => 25,
            "7" => 26, "-" => 27, "8" => 28, "0" => 29, "]" => 30, "o" => 31, "u" => 32, "[" => 33,
            "i" => 34, "p" => 35, "enter" => 36, "l" => 37, "j" => 38, "'" => 39, "k" => 40, ";" => 41,
            "\\" => 42, "," => 43, "/" => 44, "n" => 45, "m" => 46, "." => 47, "tab" => 48, "space" => 49,
            "`" => 50, "delete" => 51, "esc" => 53, "forwarddelete" => 117,
            "home" => 115, "end" => 119, "pageup" => 116, "pagedown" => 121,
            "f1" => 122, "f2" => 120, "f3" => 99, "f4" => 118, "f5" => 96, "f6" => 97,
            "f7" => 98, "f8" => 100, "f9" => 101, "f10" => 109, "f11" => 103, "f12" => 111,
            "up" => 126, "down" => 125, "left" => 123, "right" => 124,
            _ => {
                let mut chars = k.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    // 单字符经 Unicode 事件更可靠，按键码映射仅覆盖常见 ANSI 字符
                    match c {
                        'a'..='z' => return key_code(&c.to_string()),
                        'A'..='Z' => return key_code(&c.to_ascii_lowercase().to_string()),
                        other => return key_code(&other.to_string()),
                    }
                }
                return None;
            }
        };
        Some(code)
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;
    pub struct Frame { pub jpeg: Vec<u8>, pub width: u32, pub height: u32, pub mode: &'static str }
    pub fn capture_jpeg(_max_width: u32, _quality: u8) -> Result<Frame, String> {
        Err("Rust 原生抓屏暂仅在 macOS 启用，其它平台回退原助手".into())
    }
    pub fn input_trusted() -> bool { false }
    pub fn inject_event(_ev: &Value) -> (bool, String) { (false, "Rust 原生输入暂仅在 macOS 启用".into()) }
    pub struct PushCapture;
    impl PushCapture {
        pub fn start() -> Result<Self, String> { Err("当前平台未启用推流抓屏".into()) }
        pub fn stopped(&self) -> bool { true }
        pub fn next_jpeg(&self, _after: &mut u64, _mw: u32, _q: u8, _t: Duration) -> Result<Option<Frame>, String> { Ok(None) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(port: u16, method: &str, path: &str, token: Option<&str>, body: &str) -> (u16, String, Vec<u8>) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect native server");
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        if let Some(t) = token { req.push_str(&format!("X-Stardust-Native: {t}\r\n")); }
        if !body.is_empty() { req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len())); }
        req.push_str("\r\n");
        req.push_str(body);
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).to_string();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head.split_whitespace().nth(1).and_then(|x| x.parse::<u16>().ok()).unwrap_or(0);
        (status, head.to_string(), body.as_bytes().to_vec())
    }

    #[test]
    fn native_server_requires_token_and_enforces_view_only() {
        if !supported() { return; }
        let h = start(true).expect("start native server");
        let port: u16 = h.base_url().rsplit(':').next().unwrap().parse().unwrap();
        let (st, _, body) = http(port, "GET", "/health", None, "");
        assert_eq!(st, 200);
        let j: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(j["engine"], "rust-native");
        assert_eq!(j["view_only"], true);
        // 其它接口无令牌一律 403
        assert_eq!(http(port, "GET", "/frame", None, "").0, 403);
        assert_eq!(http(port, "POST", "/input", None, "{}").0, 403);
        // 仅查看模式：带令牌也不能注入输入
        let (st, _, body) = http(port, "POST", "/input", Some(h.token()), r#"{"type":"move","x":0.5,"y":0.5}"#);
        assert_eq!(st, 403);
        let j: Value = serde_json::from_slice(&body).unwrap();
        assert!(j["error"].as_str().unwrap().contains("仅查看"));
        // 配置接口可在仅查看模式下调帧率/画质
        let (st, _, body) = http(port, "POST", "/config", Some(h.token()), r#"{"fps":30,"quality":70,"max_width":960}"#);
        assert_eq!(st, 200);
        let j: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(j["fps"], 30);
        assert_eq!(j["max_width"], 960);
        assert_eq!(j["quality"], 70);
        // 未知路径 404
        assert_eq!(http(port, "GET", "/nope", Some(h.token()), "").0, 404);
    }
}
