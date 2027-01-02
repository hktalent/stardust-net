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

#[path = "native_rtc.rs"]
mod rtc_engine;

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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
    bitrate_kbps: u32,
    display: u32,
}

impl Default for Config {
    fn default() -> Self {
        Config { fps: 30, max_width: 0, quality: 78, bitrate_kbps: 6000, display: 0 }
    }
}

/// 一帧来自推流抓屏（CGDisplayStream）的 BGRA 原始像素。
pub struct RawFrame {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub data: Vec<u8>,
    pub seq: u64,
}

/// H.264 编码配置（SPS/PPS 来自 VideoToolbox 的 CMFormatDescription）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct H264Config {
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl H264Config {
    pub fn codec_string(&self) -> String {
        if self.sps.len() >= 4 {
            format!("avc1.{:02X}{:02X}{:02X}", self.sps[1], self.sps[2], self.sps[3])
        } else {
            "avc1.42E01E".to_string()
        }
    }
}

#[derive(Clone)]
pub struct H264Frame {
    pub seq: u64,
    pub pts_ms: i64,
    pub keyframe: bool,
    /// Annex-B（start code + NAL），关键帧前带 SPS/PPS；用于 WebRTC 预编码轨与原生播放器。
    pub annexb: Vec<u8>,
    /// AVCC（4 字节长度前缀 NAL），用于 fMP4 封装。
    pub avcc: Vec<u8>,
}

struct H264State {
    config: Mutex<Option<H264Config>>,
    frames: Mutex<VecDeque<Arc<H264Frame>>>,
    cv: Condvar,
    seq: AtomicU64,
    error: Mutex<String>,
    mode: Mutex<String>,
}

impl H264State {
    fn new() -> Self {
        H264State {
            config: Mutex::new(None),
            frames: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            seq: AtomicU64::new(0),
            error: Mutex::new(String::new()),
            mode: Mutex::new("starting".into()),
        }
    }

    fn publish(&self, cfg: Option<H264Config>, f: H264Frame) -> Arc<H264Frame> {
        if let Some(c) = cfg {
            let mut cur = self.config.lock().unwrap_or_else(|e| e.into_inner());
            let changed = match cur.as_ref() {
                Some(old) => old != &c,
                None => true,
            };
            if changed {
                *cur = Some(c);
                self.frames.lock().unwrap_or_else(|e| e.into_inner()).clear();
            }
        }
        let mut g = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        if f.keyframe { g.clear(); }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut f = f;
        f.seq = seq;
        let arc = Arc::new(f);
        g.push_back(arc.clone());
        while g.len() > 300 { g.pop_front(); }
        self.cv.notify_all();
        arc
    }

    fn clear_error(&self) { *self.error.lock().unwrap_or_else(|e| e.into_inner()) = String::new(); }
    fn set_error(&self, msg: impl Into<String>) { *self.error.lock().unwrap_or_else(|e| e.into_inner()) = msg.into(); }
    fn error(&self) -> String { self.error.lock().map(|s| s.clone()).unwrap_or_default() }
    fn mode(&self) -> String { self.mode.lock().map(|s| s.clone()).unwrap_or_default() }
}

/// AIMD 码率控制：写入耗时/丢帧反馈 → 慢启动增长、拥塞时乘性降低，驱动 VideoToolbox 目标码率。
pub struct AimdRateController {
    target_kbps: AtomicU32,
    min_kbps: AtomicU32,
    max_kbps: AtomicU32,
    last_change: Mutex<Instant>,
    congested: AtomicBool,
    samples: AtomicU64,
    drops: AtomicU64,
}

impl AimdRateController {
    pub fn new(initial_kbps: u32, min_kbps: u32, max_kbps: u32) -> Self {
        let max = max_kbps.max(min_kbps.max(200));
        AimdRateController {
            target_kbps: AtomicU32::new(initial_kbps.clamp(min_kbps.max(200), max)),
            min_kbps: AtomicU32::new(min_kbps.max(200)),
            max_kbps: AtomicU32::new(max),
            last_change: Mutex::new(Instant::now()),
            congested: AtomicBool::new(false),
            samples: AtomicU64::new(0),
            drops: AtomicU64::new(0),
        }
    }
    pub fn set_bounds(&self, initial_kbps: u32, min_kbps: u32, max_kbps: u32) {
        let max = max_kbps.max(min_kbps.max(200));
        self.min_kbps.store(min_kbps.max(200), Ordering::Relaxed);
        self.max_kbps.store(max, Ordering::Relaxed);
        self.target_kbps.store(initial_kbps.clamp(min_kbps.max(200), max), Ordering::Relaxed);
        *self.last_change.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }
    pub fn target_kbps(&self) -> u32 { self.target_kbps.load(Ordering::Relaxed) }
    fn mark(&self, congested: bool) { if congested { self.congested.store(true, Ordering::Relaxed); } }
    /// write_ms：单帧写入耗时；dropped：是否因背压丢弃/写失败。每秒最多调整一次。
    pub fn feedback(&self, write_ms: u32, dropped: bool) {
        self.samples.fetch_add(1, Ordering::Relaxed);
        if dropped || write_ms > 60 {
            self.drops.fetch_add(1, Ordering::Relaxed);
            self.mark(true);
        }
        self.maybe_adjust(Instant::now());
    }
    pub fn maybe_adjust(&self, now: Instant) {
        let mut last = self.last_change.lock().unwrap_or_else(|e| e.into_inner());
        if now.duration_since(*last) < Duration::from_millis(1000) { return; }
        *last = now;
        let min = self.min_kbps.load(Ordering::Relaxed);
        let max = self.max_kbps.load(Ordering::Relaxed);
        let cur = self.target_kbps.load(Ordering::Relaxed);
        let cong = self.congested.swap(false, Ordering::Relaxed);
        let next = if cong {
            ((cur as f64 * 0.8) as u32).max(min)
        } else {
            (cur + (cur / 10).max(100)).min(max)
        };
        self.target_kbps.store(next, Ordering::Relaxed);
    }
    pub fn stats(&self) -> Value {
        json!({
            "target_kbps": self.target_kbps(),
            "min_kbps": self.min_kbps.load(Ordering::Relaxed),
            "max_kbps": self.max_kbps.load(Ordering::Relaxed),
            "samples": self.samples.load(Ordering::Relaxed),
            "drops": self.drops.load(Ordering::Relaxed),
        })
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
    h264: H264State,
    h264_clients: AtomicU32,
    jpeg_pending: Mutex<Option<Arc<RawFrame>>>,
    jpeg_cv: Condvar,
    /// 最近一次请求 JPEG/MJPEG 画面的时间（单调毫秒）；仅在有观看方时编码 JPEG，避免与 H.264 争抢 CPU。
    jpeg_wanted: AtomicU64,
    rtc: Arc<rtc_engine::NativeRtc>,
    rate: Arc<AimdRateController>,
    force_key: AtomicBool,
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
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.cv.notify_all();
        self.shared.rtc.close_all();
    }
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
    let rtc = Arc::new(rtc_engine::NativeRtc::new()?);
    let rate = Arc::new(AimdRateController::new(Config::default().bitrate_kbps, 400, 30000));
    let shared = Arc::new(Shared {
        cfg: Mutex::new(Config::default()),
        latest: Mutex::new(Latest { jpeg: Vec::new(), width: 0, height: 0, at: None }),
        cv: Condvar::new(),
        stop: AtomicBool::new(false),
        seq: AtomicU64::new(0),
        capture_error: Mutex::new(String::new()),
        capture_mode: Mutex::new("starting".into()),
        token: token.clone(),
        h264: H264State::new(),
        h264_clients: AtomicU32::new(0),
        jpeg_pending: Mutex::new(None),
        jpeg_cv: Condvar::new(),
        jpeg_wanted: AtomicU64::new(0),
        rtc,
        rate,
        force_key: AtomicBool::new(false),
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
        threads.push(thread::spawn(move || jpeg_worker(sh)));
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

const JPEG_TTL_MS: u64 = 4000;

fn jpeg_touch(sh: &Shared) {
    sh.jpeg_wanted.store(monotonic_ms().max(0) as u64, Ordering::Relaxed);
}

fn jpeg_active(sh: &Shared) -> bool {
    let last = sh.jpeg_wanted.load(Ordering::Relaxed);
    last > 0 && (monotonic_ms().max(0) as u64).saturating_sub(last) < JPEG_TTL_MS
}

/// JPEG 编码工作线程：与抓屏/H.264 主循环解耦，ImageIO 软件编码不再阻塞硬件 H.264 路径。
fn jpeg_worker(sh: Arc<Shared>) {
    while !sh.stop.load(Ordering::SeqCst) {
        let raw = {
            let mut pend = sh.jpeg_pending.lock().unwrap_or_else(|e| e.into_inner());
            while pend.is_none() && !sh.stop.load(Ordering::SeqCst) {
                let (g, _) = sh.jpeg_cv.wait_timeout(pend, Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner());
                pend = g;
            }
            match pend.take() { Some(r) => r, None => continue }
        };
        if !jpeg_active(&sh) { continue; }
        let cfg = sh.cfg.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match platform::encode_raw_jpeg(&raw, cfg.max_width, cfg.quality) {
            Ok(frame) => {
                if let Ok(mut m) = sh.capture_mode.lock() { *m = frame.mode.to_string(); }
                sh.set_error("");
                sh.publish(frame.jpeg, frame.width, frame.height);
            }
            Err(e) => sh.set_error(e),
        }
    }
}

struct H264ClientGuard<'a>(&'a AtomicU32);
impl<'a> H264ClientGuard<'a> {
    fn new(c: &'a AtomicU32) -> Self { c.fetch_add(1, Ordering::Relaxed); H264ClientGuard(c) }
}
impl Drop for H264ClientGuard<'_> {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::Relaxed); }
}

#[cfg(target_os = "macos")]
fn encode_h264_frame(sh: &Shared, enc: &mut Option<platform::VtEncoder>, raw: &RawFrame, cfg: &Config, pts_ms: i64) -> Result<(), String> {
    let (tw, th) = platform::scaled_size(raw.width, raw.height, cfg.max_width);
    let recreate = match enc.as_ref() {
        Some(e) => e.width() != tw || e.height() != th,
        None => true,
    };
    if recreate {
        let target = sh.rate.target_kbps();
        *enc = Some(platform::VtEncoder::new(tw, th, cfg.fps, target.min(cfg.bitrate_kbps.max(400)))?);
    }
    let e = enc.as_mut().unwrap();
    let target = sh.rate.target_kbps().min(cfg.bitrate_kbps.max(400));
    e.set_bitrate(target);
    let force = sh.force_key.swap(false, Ordering::SeqCst);
    // 直接在目标 CVPixelBuffer 上完成缩放（vImage）或拷贝，省去中间 RawFrame 分配与二次拷贝
    e.encode_into(raw, pts_ms, force)?;
    if let Ok(mut m) = sh.h264.mode.lock() {
        *m = if e.hardware() { "videotoolbox-h264-hw".into() } else { "videotoolbox-h264-sw".into() };
    }
    for f in e.take_frames() {
        let cfg = if f.sps.is_some() {
            Some(H264Config { sps: f.sps.clone().unwrap_or_default(), pps: f.pps.clone().unwrap_or_default(), width: f.width, height: f.height })
        } else { None };
        let published = sh.h264.publish(cfg, f.frame);
        sh.rtc.push_frame(&published);
        sh.rate.feedback(0, false);
    }
    sh.h264.clear_error();
    Ok(())
}

fn capture_loop(sh: Arc<Shared>) {
    // 首选 CGDisplayStream 推流抓屏（参考 RustDesk libs/scrap）；不可用时回退拉取式抓屏。
    let mut cur_display = sh.cfg.lock().map(|c| c.display).unwrap_or(0);
    let mut push = match platform::PushCapture::start_display(cur_display) {
        Ok(p) => {
            if let Ok(mut m) = sh.capture_mode.lock() { *m = if cur_display == 0 { "rust-cgdisplaystream".into() } else { format!("rust-cgdisplaystream#{}", cur_display) }; }
            Some(p)
        }
        Err(e) => {
            if !e.contains("未获得屏幕录制权限") { sh.set_error(e); }
            None
        }
    };
    let mut after_seq = 0u64;
    let mut consecutive_errors = 0u32;
    let mut last_processed = Instant::now() - Duration::from_secs(1);
    #[cfg(target_os = "macos")]
    let mut h264_encoder: Option<platform::VtEncoder> = None;
    while !sh.stop.load(Ordering::SeqCst) {
        let cfg = sh.cfg.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if cfg.display != cur_display {
            cur_display = cfg.display;
            push = match platform::PushCapture::start_display(cur_display) {
                Ok(p) => {
                    if let Ok(mut m) = sh.capture_mode.lock() { *m = if cur_display == 0 { "rust-cgdisplaystream".into() } else { format!("rust-cgdisplaystream#{}", cur_display) }; }
                    Some(p)
                }
                Err(e) => { sh.set_error(e); None }
            };
            after_seq = 0;
            continue;
        }
        let t0 = Instant::now();
        // 帧率节流：推流路径下按配置帧率处理，避免 60fps 原始回调把 JPEG/H264 队列打满
        let interval = Duration::from_millis((1000 / cfg.fps.clamp(1, 60)) as u64);
        if let Some(p) = push.as_ref() {
            if p.stopped() { push = None; continue; }
            let raw = p.next_raw(&mut after_seq, Duration::from_millis(250));
            let Some(raw) = raw else { continue };
            if let Some(prev) = Some(last_processed) {
                let elapsed = prev.elapsed();
                if elapsed < interval {
                    let mut waited = Duration::ZERO;
                    let rem = interval - elapsed;
                    while waited < rem && !sh.stop.load(Ordering::SeqCst) {
                        let step = Duration::from_millis(4).min(rem - waited);
                        thread::sleep(step);
                        waited += step;
                    }
                }
            }
            last_processed = Instant::now();
            let raw_arc = Arc::new(raw);
            // 1) 硬件 H.264 优先（有客户端时才编码）
            #[cfg(target_os = "macos")]
            if sh.h264_clients.load(Ordering::Relaxed) > 0 {
                // 使用相对启动的毫秒时间戳；帧内 seq 仅用于订阅排序
                let pts = monotonic_ms();
                if let Err(e) = encode_h264_frame(&sh, &mut h264_encoder, &raw_arc, &cfg, pts) {
                    sh.h264.set_error(e);
                    h264_encoder = None;
                }
            }
            // 2) JPEG 交给独立工作线程，仅保留最新待编码帧；没有 JPEG 观看方时跳过编码，避免与 H.264 争抢 CPU
            if jpeg_active(&sh) {
                let mut pend = sh.jpeg_pending.lock().unwrap_or_else(|e| e.into_inner());
                *pend = Some(raw_arc);
                sh.jpeg_cv.notify_one();
            }
            consecutive_errors = 0;
            continue;
        }

        // 拉取回退路径（仅在推流不可用时）
        match platform::capture_jpeg(cfg.max_width, cfg.quality) {
            Ok(frame) => {
                consecutive_errors = 0;
                sh.set_error("");
                if let Ok(mut m) = sh.capture_mode.lock() { *m = frame.mode.to_string(); }
                sh.publish(frame.jpeg, frame.width, frame.height);
            }
            Err(e) => {
                consecutive_errors += 1;
                sh.set_error(e);
                let backoff = (consecutive_errors.min(6) as u64) * 120;
                thread::sleep(Duration::from_millis(backoff));
                continue;
            }
        }
        let elapsed = t0.elapsed();
        if interval > elapsed { thread::sleep(interval - elapsed); }
    }
}

fn monotonic_ms() -> i64 {
    use std::sync::OnceLock;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as i64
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
                "fps": cfg.fps, "quality": cfg.quality, "bitrate_kbps": cfg.bitrate_kbps,
                "view_only": view_only.load(Ordering::Relaxed),
                "trusted_input": platform::input_trusted(),
                "h264": {"mode": sh.h264.mode(), "error": sh.h264.error(), "clients": sh.h264_clients.load(Ordering::Relaxed)},
                "rtc": sh.rtc.status(),
                "rate": sh.rate.stats(),
                "display": sh.cfg.lock().map(|c| c.display).unwrap_or(0),
                "displays": platform::PushCapture::display_info(),
            }))
        }
        ("GET", "/frame") => {
            jpeg_touch(&sh);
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
        ("GET", "/h264/info") => h264_info(&mut stream, &sh),
        ("GET", "/h264") => stream_h264_fmp4(stream, sh, &query),
        ("GET", "/h264/annexb") => stream_h264_annexb(stream, sh),
        ("GET", "/rtp") => stream_rtp(stream, sh),
        ("GET", "/displays") => write_json(&mut stream, 200, &json!({"ok": true, "selected": sh.cfg.lock().map(|c| c.display).unwrap_or(0), "displays": platform::PushCapture::display_info()})),
        ("POST", "/rtc/offer") => {
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let mut req = req;
            if let Some(obj) = req.as_object_mut() {
                if !obj.contains_key("sid") {
                    let sid = format!("rtc-{}", sh.seq.load(Ordering::Relaxed));
                    obj.insert("sid".into(), Value::String(sid));
                }
            }
            let sid = req.get("sid").and_then(Value::as_str).unwrap_or("default").to_string();
            match sh.rtc.offer(&sh, &view_only, &req) {
                Ok(sdp) => {
                    sh.force_key.store(true, Ordering::SeqCst);
                    write_json(&mut stream, 200, &json!({"ok":true,"sid":sid,"type":"answer","sdp":sdp,"engine":"rust-webrtc"}))
                }
                Err(e) => write_json(&mut stream, 500, &json!({"ok":false,"error":e})),
            }
        }
        ("POST", "/rtc/candidates") => {
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let sid = req.get("sid").and_then(Value::as_str).unwrap_or("default");
            let n = sh.rtc.add_candidates(sid, &req.get("candidates").cloned().unwrap_or(json!([])));
            write_json(&mut stream, 200, &json!({"ok":true,"added":n}))
        }
        ("POST", "/rtc/close") => {
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            if let Some(sid) = req.get("sid").and_then(Value::as_str) { sh.rtc.close(sid); }
            else { sh.rtc.close_all(); }
            write_json(&mut stream, 200, &json!({"ok":true}))
        }
        ("GET", "/rtc/status") => write_json(&mut stream, 200, &json!({"ok":true,"rtc":sh.rtc.status(),"rate":sh.rate.stats()})),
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
                if let Some(v) = ev.get("bitrate_kbps").or_else(|| ev.get("bitrate")).and_then(Value::as_u64) {
                    cfg.bitrate_kbps = (v as u32).clamp(200, 60000);
                    sh.rate.set_bounds(cfg.bitrate_kbps, (cfg.bitrate_kbps / 6).max(300), cfg.bitrate_kbps * 2);
                }
                if let Some(v) = ev.get("min_bitrate_kbps").and_then(Value::as_u64) {
                    sh.rate.set_bounds(cfg.bitrate_kbps, v as u32, cfg.bitrate_kbps * 2);
                }
                if let Some(v) = ev.get("display").and_then(Value::as_u64) { cfg.display = (v as u32).min(15); }
                write_json(&mut stream, 200, &json!({"ok":true,"fps":cfg.fps,"max_width":cfg.max_width,"quality":cfg.quality,"bitrate_kbps":cfg.bitrate_kbps,"display":cfg.display,"rate":sh.rate.stats()}))
            } else {
                write_json(&mut stream, 500, &json!({"ok":false,"error":"config lock"}))
            }
        }
        _ => write_json(&mut stream, 404, &json!({"ok":false,"error":"not found"})),
    }
}

fn stream_mjpeg(mut stream: TcpStream, sh: Arc<Shared>, query: &str) -> std::io::Result<()> {
    jpeg_touch(&sh);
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
        jpeg_touch(&sh);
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


// ---------------------------------------------------------------------------
// H.264 分发：fMP4（MSE）、Annex-B（WebRTC 预编码轨）与原生 RTP（RFC 6184）
// ---------------------------------------------------------------------------

fn h264_info(stream: &mut TcpStream, sh: &Shared) -> std::io::Result<()> {
    // 还没有配置时临时充当一次客户端，触发抓屏循环创建 VideoToolbox 会话
    let _guard = H264ClientGuard::new(&sh.h264_clients);
    let deadline = Instant::now() + Duration::from_millis(900);
    let mut cfg;
    loop {
        cfg = sh.h264.config.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if cfg.is_some() || Instant::now() >= deadline || sh.stop.load(Ordering::SeqCst) { break; }
        let g = sh.h264.frames.lock().unwrap_or_else(|e| e.into_inner());
        let _ = sh.h264.cv.wait_timeout(g, Duration::from_millis(80));
    }
    let err = sh.h264.error();
    let mode = sh.h264.mode();
    let body = match cfg {
        Some(c) => json!({
            "ok": true, "ready": true, "native": true, "codec": c.codec_string(), "width": c.width, "height": c.height,
            "mode": mode, "hardware": mode.ends_with("-hw"), "error": err,
            "transports": ["fmp4", "annexb", "rtp"],
        }),
        None => json!({"ok": true, "ready": false, "native": true, "codec": "avc1.42E01E", "mode": mode, "hardware": false, "error": err}),
    };
    write_json(stream, 200, &body)
}

/// 从 H264State 取一批待发送帧：首次发送从关键帧开始，之后只取新帧。
fn take_h264_batch(sh: &Shared, sent_any: &mut bool, last_seq: &mut u64, wait: Duration) -> Vec<Arc<H264Frame>> {
    let deadline = Instant::now() + wait;
    let mut g = sh.h264.frames.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if *sent_any {
            let out: Vec<Arc<H264Frame>> = g.iter().filter(|f| f.seq > *last_seq).cloned().collect();
            if !out.is_empty() { return out; }
        } else {
            if let Some(pos) = g.iter().rposition(|f| f.keyframe) {
                return g.iter().skip(pos).cloned().collect();
            }
        }
        if sh.stop.load(Ordering::SeqCst) || Instant::now() >= deadline { return Vec::new(); }
        let (ng, _) = sh.h264.cv.wait_timeout(g, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner());
        g = ng;
    }
}

fn stream_h264_fmp4(mut stream: TcpStream, sh: Arc<Shared>, _query: &str) -> std::io::Result<()> {
    let _guard = H264ClientGuard::new(&sh.h264_clients);
    // 等首个配置与关键帧
    let deadline = Instant::now() + Duration::from_millis(3000);
    let cfg = loop {
        if let Some(c) = sh.h264.config.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            let g = sh.h264.frames.lock().unwrap_or_else(|e| e.into_inner());
            if g.iter().any(|f| f.keyframe) { break Some(c); }
        }
        if Instant::now() >= deadline || sh.stop.load(Ordering::SeqCst) { break None; }
        thread::sleep(Duration::from_millis(20));
    };
    let Some(cfg) = cfg else {
        let err = sh.h264.error();
        return write_json(&mut stream, 503, &json!({"ok": false, "error": if err.is_empty() { "H.264 编码器尚未就绪（需要屏幕录制权限且屏幕有变化）".to_string() } else { err }}));
    };
    let codec = cfg.codec_string();
    let init = mp4_init_segment(&cfg);
    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nCache-Control: no-store\r\nConnection: close\r\nX-Stardust-Codec: {codec}\r\nX-Stardust-Encoder: {}\r\n\r\n", sh.h264.mode());
    stream.write_all(head.as_bytes())?;
    stream.write_all(&init)?;
    let fps = sh.cfg.lock().unwrap_or_else(|e| e.into_inner()).fps.clamp(1, 60);
    let duration = (90000u32 / fps.max(1)).max(1);
    let mut sent_any = false;
    let mut last_seq = 0u64;
    let mut seq_no = 1u32;
    let mut dts = 0u64;
    let active_cfg = cfg;
    while !sh.stop.load(Ordering::SeqCst) {
        // 配置变化（如分辨率切换）时结束当前流，客户端会自动重连
        if let Some(c) = sh.h264.config.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            if c != active_cfg { break; }
        }
        let batch = take_h264_batch(&sh, &mut sent_any, &mut last_seq, Duration::from_millis(500));
        if batch.is_empty() { continue; }
        for f in batch {
            if !sent_any && !f.keyframe { last_seq = f.seq; continue; }
            let seg = mp4_media_segment(seq_no, dts, duration, f.keyframe, &f.avcc);
            if stream.write_all(&seg).is_err() { return Ok(()); }
            seq_no = seq_no.wrapping_add(1).max(1);
            dts += duration as u64;
            last_seq = f.seq;
            sent_any = true;
        }
    }
    Ok(())
}

/// Annex-B 帧流（给 WebRTC 预编码轨）：13 字节帧头 + Annex-B 数据。
/// 帧头：flags(u8, bit0=关键帧) | len(u32 BE) | pts_ms(i64 BE)。
fn stream_h264_annexb(mut stream: TcpStream, sh: Arc<Shared>) -> std::io::Result<()> {
    let _guard = H264ClientGuard::new(&sh.h264_clients);
    let deadline = Instant::now() + Duration::from_millis(3000);
    let cfg = loop {
        if let Some(c) = sh.h264.config.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            let g = sh.h264.frames.lock().unwrap_or_else(|e| e.into_inner());
            if g.iter().any(|f| f.keyframe) { break Some(c); }
        }
        if Instant::now() >= deadline || sh.stop.load(Ordering::SeqCst) { break None; }
        thread::sleep(Duration::from_millis(20));
    };
    let Some(cfg) = cfg else {
        let err = sh.h264.error();
        return write_json(&mut stream, 503, &json!({"ok": false, "error": if err.is_empty() { "H.264 编码器尚未就绪".to_string() } else { err }}));
    };
    let codec = cfg.codec_string();
    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-stardust-h264-annexb\r\nCache-Control: no-store\r\nConnection: close\r\nX-Stardust-Codec: {codec}\r\nX-Stardust-Encoder: {}\r\n\r\n", sh.h264.mode());
    stream.write_all(head.as_bytes())?;
    let mut sent_any = false;
    let mut last_seq = 0u64;
    while !sh.stop.load(Ordering::SeqCst) {
        let batch = take_h264_batch(&sh, &mut sent_any, &mut last_seq, Duration::from_millis(500));
        for f in batch {
            if !sent_any && !f.keyframe { last_seq = f.seq; continue; }
            let mut hdr = [0u8; 13];
            hdr[0] = if f.keyframe { 1 } else { 0 };
            hdr[1..5].copy_from_slice(&(f.annexb.len() as u32).to_be_bytes());
            hdr[5..13].copy_from_slice(&f.pts_ms.to_be_bytes());
            if stream.write_all(&hdr).is_err() || stream.write_all(&f.annexb).is_err() { return Ok(()); }
            last_seq = f.seq;
            sent_any = true;
        }
    }
    Ok(())
}

/// 原生 RTP 流：每个 RTP 包前加 4 字节大端长度；H.264 over RTP（RFC 6184，单 NAL + FU-A）。
fn stream_rtp(mut stream: TcpStream, sh: Arc<Shared>) -> std::io::Result<()> {
    let _guard = H264ClientGuard::new(&sh.h264_clients);
    let deadline = Instant::now() + Duration::from_millis(3000);
    let cfg = loop {
        if let Some(c) = sh.h264.config.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            let g = sh.h264.frames.lock().unwrap_or_else(|e| e.into_inner());
            if g.iter().any(|f| f.keyframe) { break Some(c); }
        }
        if Instant::now() >= deadline || sh.stop.load(Ordering::SeqCst) { break None; }
        thread::sleep(Duration::from_millis(20));
    };
    let Some(cfg) = cfg else {
        let err = sh.h264.error();
        return write_json(&mut stream, 503, &json!({"ok": false, "error": if err.is_empty() { "H.264 编码器尚未就绪".to_string() } else { err }}));
    };
    let codec = cfg.codec_string();
    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-stardust-rtp\r\nCache-Control: no-store\r\nConnection: close\r\nX-Stardust-Codec: {codec}\r\nX-Stardust-Clock: 90000\r\nX-Stardust-Payload-Type: 96\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    let mut sent_any = false;
    let mut last_seq = 0u64;
    let mut seq: u16 = (random_token().as_bytes()[0] as u16) << 8 | 1;
    let ssrc: u32 = 0x5354_4E31; // "STN1"
    while !sh.stop.load(Ordering::SeqCst) {
        let batch = take_h264_batch(&sh, &mut sent_any, &mut last_seq, Duration::from_millis(500));
        for f in batch {
            if !sent_any && !f.keyframe { last_seq = f.seq; continue; }
            let nalus = split_annexb(&f.annexb);
            let ts = f.pts_ms.max(0).saturating_mul(90) as u32;
            let pkts = rtp_packetize_h264(&nalus, &mut seq, ts, ssrc, 1188);
            for p in pkts {
                if stream.write_all(&(p.len() as u32).to_be_bytes()).is_err() || stream.write_all(&p).is_err() { return Ok(()); }
            }
            last_seq = f.seq;
            sent_any = true;
        }
    }
    Ok(())
}

/// 拆分 Annex-B 码流为 NAL 单元（去掉 3/4 字节起始码）。
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else { i += 1; }
    }
    let mut out = Vec::new();
    for (idx, &st) in starts.iter().enumerate() {
        let mut s = st + 3;
        let end = if idx + 1 < starts.len() { starts[idx + 1] } else { data.len() };
        if s < end && data[s] == 0 { s += 1; }
        if s < end { out.push(&data[s..end]); }
    }
    out
}

/// H.264 over RTP 打包（RFC 6184）：小 NAL 单包，大于 max_payload 的 NAL 用 FU-A 分片。
pub fn rtp_packetize_h264(nalus: &[&[u8]], seq: &mut u16, timestamp: u32, ssrc: u32, max_payload: usize) -> Vec<Vec<u8>> {
    let max_payload = max_payload.max(32);
    let mut out = Vec::new();
    for (ni, nal) in nalus.iter().enumerate() {
        if nal.is_empty() { continue; }
        let last_nal = ni + 1 == nalus.len();
        if nal.len() <= max_payload {
            let mut p = Vec::with_capacity(12 + nal.len());
            p.extend_from_slice(&[0x80, if last_nal { 0x60 | 0x80 } else { 0x60 }]);
            p.extend_from_slice(&seq.to_be_bytes());
            p.extend_from_slice(&timestamp.to_be_bytes());
            p.extend_from_slice(&ssrc.to_be_bytes());
            p.extend_from_slice(nal);
            *seq = seq.wrapping_add(1);
            out.push(p);
        } else {
            let nal_type = nal[0] & 0x1f;
            let f_nri = nal[0] & 0xe0;
            let indicator = f_nri | 28;
            let frag_size = max_payload - 2;
            let body = &nal[1..];
            let mut off = 0usize;
            while off < body.len() {
                let end = (off + frag_size).min(body.len());
                let start = off == 0;
                let finish = end == body.len();
                let mut fh = nal_type;
                if start { fh |= 0x80; }
                if finish { fh |= 0x40; }
                let marker = last_nal && finish;
                let mut p = Vec::with_capacity(12 + 2 + (end - off));
                p.extend_from_slice(&[0x80, if marker { 96 | 0x80 } else { 96 }]);
                p.extend_from_slice(&seq.to_be_bytes());
                p.extend_from_slice(&timestamp.to_be_bytes());
                p.extend_from_slice(&ssrc.to_be_bytes());
                p.push(indicator);
                p.push(fh);
                p.extend_from_slice(&body[off..end]);
                *seq = seq.wrapping_add(1);
                out.push(p);
                off = end;
            }
        }
    }
    out
}

// --------------------------- fMP4 封装（H.264） ---------------------------

fn be32(v: u32) -> [u8; 4] { v.to_be_bytes() }
fn mp4_box(typ: &[u8; 4], payload: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&be32((8 + payload.len()) as u32));
    out.extend_from_slice(typ);
    out.extend_from_slice(&payload);
    out
}
fn mp4_full(typ: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + body.len());
    p.extend_from_slice(&be32(((version as u32) << 24) | (flags & 0x00ff_ffff)));
    p.extend_from_slice(body);
    mp4_box(typ, p)
}
const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

pub fn mp4_init_segment(cfg: &H264Config) -> Vec<u8> {
    let mut out = Vec::new();
    let mut ftyp = Vec::new();
    ftyp.extend_from_slice(b"isom");
    ftyp.extend_from_slice(&be32(0x200));
    for b in [b"isom", b"iso6", b"mp41", b"avc1"] { ftyp.extend_from_slice(b); }
    out.extend_from_slice(&mp4_box(b"ftyp", ftyp));

    // mvhd
    let mut mvhd = Vec::new();
    mvhd.extend_from_slice(&be32(0)); // creation
    mvhd.extend_from_slice(&be32(0)); // modification
    mvhd.extend_from_slice(&be32(1000)); // timescale
    mvhd.extend_from_slice(&be32(0)); // duration
    mvhd.extend_from_slice(&be32(0x0001_0000)); // rate
    mvhd.extend_from_slice(&[0x01, 0x00, 0, 0, 0, 0, 0, 0, 0, 0]); // volume + reserved
    for m in MATRIX { mvhd.extend_from_slice(&be32(m)); }
    for _ in 0..6 { mvhd.extend_from_slice(&be32(0)); }
    mvhd.extend_from_slice(&be32(2)); // next_track_id
    let mvhd = mp4_full(b"mvhd", 0, 0, &mvhd);

    // tkhd
    let mut tkhd = Vec::new();
    tkhd.extend_from_slice(&be32(0)); // creation
    tkhd.extend_from_slice(&be32(0)); // modification
    tkhd.extend_from_slice(&be32(1)); // track_id
    tkhd.extend_from_slice(&be32(0)); // reserved
    tkhd.extend_from_slice(&be32(0)); // duration
    tkhd.extend_from_slice(&[0u8; 8]); // reserved
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // layer
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // volume
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for m in MATRIX { tkhd.extend_from_slice(&be32(m)); }
    tkhd.extend_from_slice(&be32(cfg.width << 16));
    tkhd.extend_from_slice(&be32(cfg.height << 16));
    let tkhd = mp4_full(b"tkhd", 0, 0x000007, &tkhd);

    // mdhd
    let mut mdhd = Vec::new();
    mdhd.extend_from_slice(&be32(0));
    mdhd.extend_from_slice(&be32(0));
    mdhd.extend_from_slice(&be32(90000));
    mdhd.extend_from_slice(&be32(0));
    mdhd.extend_from_slice(&0x55c4u16.to_be_bytes()); // und
    mdhd.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = mp4_full(b"mdhd", 0, 0, &mdhd);

    // hdlr
    let mut hdlr = Vec::new();
    hdlr.extend_from_slice(&be32(0));
    hdlr.extend_from_slice(b"vide");
    hdlr.extend_from_slice(&[0u8; 12]);
    hdlr.extend_from_slice(b"StardustVideo\0");
    let hdlr = mp4_full(b"hdlr", 0, 0, &hdlr);

    // vmhd
    let mut vmhd = Vec::new();
    vmhd.extend_from_slice(&0u16.to_be_bytes());
    vmhd.extend_from_slice(&[0u8; 6]);
    let vmhd = mp4_full(b"vmhd", 0, 1, &vmhd);

    // dinf/dref/url
    let url = mp4_full(b"url ", 0, 1, &[]);
    let mut dref_body = Vec::new();
    dref_body.extend_from_slice(&be32(1));
    dref_body.extend_from_slice(&url);
    let dref = mp4_full(b"dref", 0, 0, &dref_body);
    let dinf = mp4_box(b"dinf", dref);

    // stbl
    let mut avcc = Vec::new();
    avcc.push(1);
    avcc.push(*cfg.sps.get(1).unwrap_or(&0x42));
    avcc.push(*cfg.sps.get(2).unwrap_or(&0xe0));
    avcc.push(*cfg.sps.get(3).unwrap_or(&0x1f));
    avcc.push(0xff); // lengthSizeMinusOne = 3
    avcc.push(0xe1); // numSPS = 1
    avcc.extend_from_slice(&(cfg.sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&cfg.sps);
    avcc.push(1); // numPPS = 1
    avcc.extend_from_slice(&(cfg.pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&cfg.pps);
    let avcc_box = mp4_box(b"avcC", avcc);

    let mut avc1 = Vec::new();
    avc1.extend_from_slice(&[0u8; 6]);
    avc1.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1.extend_from_slice(&0u16.to_be_bytes());
    avc1.extend_from_slice(&0u16.to_be_bytes());
    avc1.extend_from_slice(&[0u8; 12]);
    avc1.extend_from_slice(&(cfg.width as u16).to_be_bytes());
    avc1.extend_from_slice(&(cfg.height as u16).to_be_bytes());
    avc1.extend_from_slice(&be32(0x0048_0000));
    avc1.extend_from_slice(&be32(0x0048_0000));
    avc1.extend_from_slice(&be32(0));
    avc1.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    let mut cname = [0u8; 32];
    let name = b"Stardust H.264";
    cname[0] = name.len() as u8;
    cname[1..1 + name.len()].copy_from_slice(name);
    avc1.extend_from_slice(&cname);
    avc1.extend_from_slice(&0x0018u16.to_be_bytes());
    avc1.extend_from_slice(&0xffffu16.to_be_bytes());
    avc1.extend_from_slice(&avcc_box);
    let avc1_box = mp4_box(b"avc1", avc1);

    let mut stsd_body = Vec::new();
    stsd_body.extend_from_slice(&be32(1));
    stsd_body.extend_from_slice(&avc1_box);
    let stsd = mp4_full(b"stsd", 0, 0, &stsd_body);
    let mut stts_body = Vec::new(); stts_body.extend_from_slice(&be32(0));
    let stts = mp4_full(b"stts", 0, 0, &stts_body);
    let mut stsc_body = Vec::new(); stsc_body.extend_from_slice(&be32(0));
    let stsc = mp4_full(b"stsc", 0, 0, &stsc_body);
    let mut stsz_body = Vec::new(); stsz_body.extend_from_slice(&be32(0)); stsz_body.extend_from_slice(&be32(0));
    let stsz = mp4_full(b"stsz", 0, 0, &stsz_body);
    let mut stco_body = Vec::new(); stco_body.extend_from_slice(&be32(0));
    let stco = mp4_full(b"stco", 0, 0, &stco_body);

    let mut stbl = Vec::new();
    for b in [stsd, stts, stsc, stsz, stco] { stbl.extend_from_slice(&b); }
    let stbl = mp4_box(b"stbl", stbl);
    let minf = mp4_box(b"minf", [vmhd, dinf, stbl].concat());
    let mdia = mp4_box(b"mdia", [mdhd, hdlr, minf].concat());
    let trak = mp4_box(b"trak", [tkhd, mdia].concat());

    // mvex/trex
    let mut trex = Vec::new();
    trex.extend_from_slice(&be32(1)); // track_id
    trex.extend_from_slice(&be32(1)); // default_sample_description_index
    trex.extend_from_slice(&be32(0));
    trex.extend_from_slice(&be32(0));
    trex.extend_from_slice(&be32(0));
    let trex = mp4_full(b"trex", 0, 0, &trex);
    let mvex = mp4_box(b"mvex", trex);

    let moov = mp4_box(b"moov", [mvhd, trak, mvex].concat());
    out.extend_from_slice(&moov);
    out
}

pub fn mp4_media_segment(seq_no: u32, base_dts: u64, duration: u32, keyframe: bool, avcc: &[u8]) -> Vec<u8> {
    let sample_flags: u32 = if keyframe { 0x0200_0000 } else { 0x0101_0000 };
    let build_moof = |data_offset: u32| -> Vec<u8> {
        let mfhd = mp4_full(b"mfhd", 0, 0, &be32(seq_no));
        let mut tfhd_body = Vec::new();
        tfhd_body.extend_from_slice(&be32(1)); // track_id
        let tfhd = mp4_full(b"tfhd", 0, 0x020000, &tfhd_body); // default-base-is-moof
        let mut tfdt_body = Vec::new();
        tfdt_body.extend_from_slice(&base_dts.to_be_bytes());
        let tfdt = mp4_full(b"tfdt", 1, 0, &tfdt_body);
        let mut trun_body = Vec::new();
        trun_body.extend_from_slice(&be32(1)); // sample_count
        trun_body.extend_from_slice(&data_offset.to_be_bytes());
        trun_body.extend_from_slice(&sample_flags.to_be_bytes()); // first_sample_flags
        trun_body.extend_from_slice(&duration.to_be_bytes());
        trun_body.extend_from_slice(&(avcc.len() as u32).to_be_bytes());
        trun_body.extend_from_slice(&sample_flags.to_be_bytes());
        let trun = mp4_full(b"trun", 0, 0x000705, &trun_body);
        let traf = mp4_box(b"traf", [tfhd, tfdt, trun].concat());
        mp4_box(b"moof", [mfhd, traf].concat())
    };
    let moof0 = build_moof(0);
    let moof = build_moof((moof0.len() + 8) as u32);
    let mut mdat = Vec::with_capacity(8 + avcc.len());
    mdat.extend_from_slice(&be32((8 + avcc.len()) as u32));
    mdat.extend_from_slice(b"mdat");
    mdat.extend_from_slice(avcc);
    [moof, mdat].concat()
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
        fn CFBooleanGetValue(b: *const c_void) -> u8;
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
        fn CGGetActiveDisplayList(max_displays: u32, active_displays: *mut u32, display_count: *mut u32) -> i32;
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

    #[link(name = "CoreVideo", kind = "framework")]
    extern "C" {
        fn CVPixelBufferCreate(allocator: *const c_void, width: usize, height: usize, pixel_format: u32, attrs: *const c_void, out: *mut *mut c_void) -> i32;
        fn CVPixelBufferLockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferGetBaseAddress(pb: *mut c_void) -> *mut c_void;
        fn CVPixelBufferGetBytesPerRow(pb: *mut c_void) -> usize;
        fn CVPixelBufferRelease(pb: *mut c_void);
    }

    #[link(name = "CoreMedia", kind = "framework")]
    extern "C" {
        fn CMSampleBufferGetDataBuffer(sample: *mut c_void) -> *mut c_void;
        fn CMSampleBufferGetFormatDescription(sample: *mut c_void) -> *mut c_void;
        fn CMBlockBufferGetDataPointer(buffer: *mut c_void, offset: usize, length_at_offset: *mut usize, total_length: *mut usize, data_pointer: *mut *mut c_char) -> i32;
        fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt: *mut c_void, index: usize, ptr_out: *mut *const u8, size_out: *mut usize, count_out: *mut usize, nal_len_out: *mut i32) -> i32;
        fn CMSampleBufferGetOutputPresentationTimeStamp(sample: *mut c_void) -> CMTime;
    }

    #[link(name = "VideoToolbox", kind = "framework")]
    extern "C" {
        fn VTCompressionSessionCreate(allocator: *const c_void, width: i32, height: i32, codec_type: u32, encoder_spec: *const c_void, source_attrs: *const c_void, compressed_allocator: *const c_void, callback: *const c_void, refcon: *mut c_void, session_out: *mut *mut c_void) -> i32;
        fn VTSessionSetProperty(session: *mut c_void, key: *const c_void, value: *const c_void) -> i32;
        fn VTSessionCopyProperty(session: *mut c_void, key: *const c_void, allocator: *const c_void, value_out: *mut *mut c_void) -> i32;
        fn VTCompressionSessionPrepareToEncodeFrames(session: *mut c_void) -> i32;
        fn VTCompressionSessionEncodeFrame(session: *mut c_void, image: *mut c_void, pts: CMTime, duration: CMTime, frame_props: *const c_void, refcon: *mut c_void, flags_out: *mut u32) -> i32;
        fn VTCompressionSessionCompleteFrames(session: *mut c_void, until_pts: CMTime) -> i32;
        fn VTCompressionSessionInvalidate(session: *mut c_void);
        static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: *const c_void;
        static kVTCompressionPropertyKey_RealTime: *const c_void;
        static kVTCompressionPropertyKey_ProfileLevel: *const c_void;
        static kVTProfileLevel_H264_Baseline_AutoLevel: *const c_void;
        static kVTCompressionPropertyKey_AllowFrameReordering: *const c_void;
        static kVTCompressionPropertyKey_MaxKeyFrameInterval: *const c_void;
        static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: *const c_void;
        static kVTCompressionPropertyKey_AverageBitRate: *const c_void;
        static kVTCompressionPropertyKey_ExpectedFrameRate: *const c_void;
        static kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder: *const c_void;
        static kVTEncodeFrameOptionKey_ForceKeyFrame: *const c_void;
    }

    #[link(name = "Accelerate", kind = "framework")]
    extern "C" {
        fn vImageScale_ARGB8888(src: *const vImage_Buffer, dst: *const vImage_Buffer, temp: *mut c_void, flags: u32) -> i32;
    }

    #[repr(C)]
    struct vImage_Buffer { data: *mut c_void, height: usize, width: usize, row_bytes: usize }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMTime { value: i64, timescale: i32, flags: u32, epoch: i64 }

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
        pub fn active_displays() -> Vec<u32> {
            unsafe {
                let mut ids = [0u32; 16];
                let mut n = 0u32;
                if CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut n) == 0 && n > 0 {
                    return ids[..n as usize].to_vec();
                }
                vec![CGMainDisplayID()]
            }
        }

        pub fn display_info() -> Value {
            let active = Self::active_displays();
            let names: Vec<Value> = active.iter().enumerate().map(|(i, id)| {
                let b = unsafe { CGDisplayBounds(*id) };
                json!({"index": i, "id": id, "main": i == 0, "width": b.size.width as i64, "height": b.size.height as i64,
                       "x": b.origin.x as i64, "y": b.origin.y as i64})
            }).collect();
            json!({"count": active.len(), "active": names, "mode": "cgdisplaystream"})
        }

        /// 按显示器索引（0=主显示器，1..N 为活跃显示器列表）启动推流抓屏。
        pub fn start_display(index: u32) -> Result<Self, String> {
            let active = Self::active_displays();
            let main_id = unsafe { CGMainDisplayID() };
            let display = if index == 0 { main_id } else { *active.get(index as usize).or_else(|| active.get(active.len().saturating_sub(1))).unwrap_or(&main_id) };
            unsafe {
                if !CGPreflightScreenCaptureAccess() {
                    return Err("未获得屏幕录制权限：请在 系统设置 → 隐私与安全性 → 屏幕录制 中授权星尘之网/终端".into());
                }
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

        pub fn start() -> Result<Self, String> { Self::start_display(0) }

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

    /// 计算编码目标尺寸（max_width=0 或大于源宽时保持原尺寸）。
    pub fn scaled_size(w: usize, h: usize, max_width: u32) -> (usize, usize) {
        if max_width > 0 && (max_width as usize) < w && w > 0 {
            let tw = max_width as usize;
            let th = ((h as f64) * (tw as f64) / (w as f64)).round().max(1.0) as usize;
            (tw, th)
        } else { (w, h) }
    }

    /// 用 Accelerate vImage 把 BGRA 帧缩放到目标尺寸。
    pub fn scale_raw(raw: &RawFrame, tw: usize, th: usize) -> Result<RawFrame, String> {
        unsafe {
            let src = vImage_Buffer { data: raw.data.as_ptr() as *mut c_void, height: raw.height, width: raw.width, row_bytes: raw.stride };
            let mut out = vec![0u8; tw * th * 4];
            let dst = vImage_Buffer { data: out.as_mut_ptr() as *mut c_void, height: th, width: tw, row_bytes: tw * 4 };
            let err = vImageScale_ARGB8888(&src, &dst, std::ptr::null_mut(), 0);
            if err != 0 { return Err(format!("vImage 缩放失败: {err}")); }
            Ok(RawFrame { width: tw, height: th, stride: tw * 4, data: out, seq: raw.seq })
        }
    }

    pub struct EncodedFrame {
        pub sps: Option<Vec<u8>>,
        pub pps: Option<Vec<u8>>,
        pub width: u32,
        pub height: u32,
        pub frame: H264Frame,
    }

    struct VtShared {
        frames: Mutex<Vec<EncodedFrame>>,
        params: Mutex<(Vec<u8>, Vec<u8>)>,
    }

    unsafe fn avcc_to_annexb(avcc: &[u8], sps: &[u8], pps: &[u8]) -> (Vec<u8>, bool) {
        let mut out = Vec::with_capacity(avcc.len() + sps.len() + pps.len() + 16);
        let mut key = false;
        let mut i = 0usize;
        while i + 4 <= avcc.len() {
            let n = u32::from_be_bytes([avcc[i], avcc[i + 1], avcc[i + 2], avcc[i + 3]]) as usize;
            i += 4;
            if n == 0 || i + n > avcc.len() { break; }
            let nal = &avcc[i..i + n];
            let t = nal[0] & 0x1f;
            if t == 5 { key = true; }
            if t == 5 && !sps.is_empty() && !pps.is_empty() {
                for p in [sps, pps] {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(p);
                }
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
            i += n;
        }
        (out, key)
    }

    unsafe fn extract_param(fmt: *mut c_void, index: usize) -> Option<Vec<u8>> {
        let mut ptr: *const u8 = std::ptr::null();
        let mut size = 0usize;
        let mut count = 0usize;
        let mut nal_len = 0i32;
        if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, index, &mut ptr, &mut size, &mut count, &mut nal_len) == 0
            && !ptr.is_null() && size > 0 && size < 4096 {
            Some(std::slice::from_raw_parts(ptr, size).to_vec())
        } else { None }
    }

    extern "C" fn vt_output_callback(refcon: *mut c_void, _src: *mut c_void, status: i32, _flags: u32, sample: *mut c_void) {
        if refcon.is_null() || sample.is_null() || status != 0 { return; }
        let sh = unsafe { &*(refcon as *const VtShared) };
        unsafe {
            let fmt = CMSampleBufferGetFormatDescription(sample);
            let mut sps_now: Option<Vec<u8>> = None;
            let mut pps_now: Option<Vec<u8>> = None;
            if !fmt.is_null() {
                if let Some(s) = extract_param(fmt, 0) { sps_now = Some(s); }
                if let Some(p) = extract_param(fmt, 1) { pps_now = Some(p); }
            }
            let (mut sps, mut pps) = sh.params.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let mut cfg_changed = false;
            if let Some(s) = &sps_now { if s != &sps { sps = s.clone(); cfg_changed = true; } }
            if let Some(p) = &pps_now { if p != &pps { pps = p.clone(); cfg_changed = true; } }
            if cfg_changed { *sh.params.lock().unwrap_or_else(|e| e.into_inner()) = (sps.clone(), pps.clone()); }
            let block = CMSampleBufferGetDataBuffer(sample);
            if block.is_null() { return; }
            let mut len_at = 0usize;
            let mut total = 0usize;
            let mut ptr: *mut c_char = std::ptr::null_mut();
            if CMBlockBufferGetDataPointer(block, 0, &mut len_at, &mut total, &mut ptr) != 0 || ptr.is_null() || total == 0 { return; }
            let avcc = std::slice::from_raw_parts(ptr as *const u8, total).to_vec();
            let (annexb, key) = avcc_to_annexb(&avcc, &sps, &pps);
            if annexb.is_empty() { return; }
            let pts = CMSampleBufferGetOutputPresentationTimeStamp(sample);
            let pts_ms = if pts.timescale > 0 { pts.value * 1000 / pts.timescale as i64 } else { pts.value };
            let frame = H264Frame { seq: 0, pts_ms, keyframe: key, annexb, avcc };
            let width = 0u32; let height = 0u32;
            let _ = (width, height);
            // 宽高由 VtEncoder 创建时写入共享；回调只需附带参数集变化
            let sps_opt = if cfg_changed || key { Some(sps) } else { None };
            let pps_opt = if cfg_changed || key { Some(pps) } else { None };
            sh.frames.lock().unwrap_or_else(|e| e.into_inner()).push(EncodedFrame { sps: sps_opt, pps: pps_opt, width: 0, height: 0, frame });
        }
    }

    /// VideoToolbox 硬件 H.264 编码器（实时低延迟，B 帧关闭，Baseline AutoLevel）。
    pub struct VtEncoder {
        session: *mut c_void,
        shared: Arc<VtShared>,
        refcon: *mut c_void,
        width: usize,
        height: usize,
        hardware: bool,
    }

    unsafe fn vt_set_num(session: *mut c_void, key: *const c_void, v: i32) {
        let n = CFNumberCreate(std::ptr::null(), 3 /* kCFNumberSInt32Type */, &v as *const i32 as *const c_void);
        if !n.is_null() { let _ = VTSessionSetProperty(session, key, n as *const c_void); cf_release(n); }
    }
    unsafe fn vt_set_f64(session: *mut c_void, key: *const c_void, v: f64) {
        let n = CFNumberCreate(std::ptr::null(), 13 /* kCFNumberDoubleType */, &v as *const f64 as *const c_void);
        if !n.is_null() { let _ = VTSessionSetProperty(session, key, n as *const c_void); cf_release(n); }
    }

    impl VtEncoder {
        pub fn new(width: usize, height: usize, fps: u32, bitrate_kbps: u32) -> Result<Self, String> {
            unsafe {
                let shared = Arc::new(VtShared { frames: Mutex::new(Vec::new()), params: Mutex::new((Vec::new(), Vec::new())) });
                // 编码器规格：优先硬件编码（允许系统自动回退软件编码器）
                let spec_keys: [*const c_void; 1] = [kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder];
                let spec_vals: [*const c_void; 1] = [kCFBooleanTrue];
                let spec = CFDictionaryCreate(std::ptr::null(), spec_keys.as_ptr(), spec_vals.as_ptr(), 1,
                    &kCFTypeDictionaryKeyCallBacks as *const u8 as *const c_void,
                    &kCFTypeDictionaryValueCallBacks as *const u8 as *const c_void);
                let refcon = Arc::into_raw(shared.clone()) as *mut c_void;
                let mut session: *mut c_void = std::ptr::null_mut();
                let codec_type: u32 = 0x6176_6331; // kCMVideoCodecType_H264 'avc1'
                let st = VTCompressionSessionCreate(std::ptr::null(), width as i32, height as i32, codec_type,
                    spec as *const c_void, std::ptr::null(), std::ptr::null(),
                    vt_output_callback as *const c_void, refcon, &mut session);
                cf_release(spec);
                if st != 0 || session.is_null() {
                    let _ = Arc::from_raw(refcon as *const VtShared);
                    return Err(format!("VideoToolbox 创建 H.264 编码会话失败（OSStatus={st}）"));
                }
                let _ = VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
                let _ = VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_Baseline_AutoLevel);
                let _ = VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
                vt_set_num(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, (fps.max(1) * 2) as i32);
                vt_set_num(session, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, 2);
                vt_set_num(session, kVTCompressionPropertyKey_AverageBitRate, (bitrate_kbps.max(200) as i32).saturating_mul(1000));
                vt_set_f64(session, kVTCompressionPropertyKey_ExpectedFrameRate, fps.max(1) as f64);
                let _ = VTCompressionSessionPrepareToEncodeFrames(session);
                let mut hw = false;
                let mut val: *mut c_void = std::ptr::null_mut();
                if VTSessionCopyProperty(session, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder, std::ptr::null(), &mut val as *mut *mut c_void) == 0 && !val.is_null() {
                    hw = CFBooleanGetValue(val as *const c_void) != 0;
                    cf_release(val);
                }
                Ok(VtEncoder { session, shared, refcon, width, height, hardware: hw })
            }
        }
        pub fn width(&self) -> usize { self.width }
        pub fn height(&self) -> usize { self.height }
        pub fn hardware(&self) -> bool { self.hardware }
        /// 动态调整目标码率（AIMD 拥塞控制）。
        pub fn set_bitrate(&mut self, bitrate_kbps: u32) {
            unsafe { vt_set_num(self.session, kVTCompressionPropertyKey_AverageBitRate, (bitrate_kbps.max(200) as i32).saturating_mul(1000)); }
        }

        pub fn encode(&mut self, frame: &RawFrame, pts_ms: i64, force_key: bool) -> Result<(), String> {
            self.encode_into(frame, pts_ms, force_key)
        }

        /// 把源 BGRA 帧编码为 H.264：同尺寸直接行拷贝；不同尺寸则用 vImage 直接缩放写入目标像素缓冲，避免中间拷贝。
        pub fn encode_into(&mut self, frame: &RawFrame, pts_ms: i64, force_key: bool) -> Result<(), String> {
            unsafe {
                let mut pb: *mut c_void = std::ptr::null_mut();
                let pixfmt: u32 = 0x4247_5241; // kCVPixelFormatType_32BGRA
                let st = CVPixelBufferCreate(std::ptr::null(), self.width, self.height, pixfmt, std::ptr::null(), &mut pb);
                if st != 0 || pb.is_null() { return Err(format!("CVPixelBufferCreate 失败: {st}")); }
                let lock = CVPixelBufferLockBaseAddress(pb, 0);
                if lock != 0 { CVPixelBufferRelease(pb); return Err(format!("CVPixelBufferLockBaseAddress 失败: {lock}")); }
                let dst = CVPixelBufferGetBaseAddress(pb) as *mut u8;
                let dst_stride = CVPixelBufferGetBytesPerRow(pb);
                if dst.is_null() { CVPixelBufferUnlockBaseAddress(pb, 0); CVPixelBufferRelease(pb); return Err("CVPixelBuffer 基址为空".into()); }
                if frame.width == self.width && frame.height == self.height {
                    let row = self.width * 4;
                    if frame.stride == dst_stride && frame.data.len() >= row * self.height {
                        std::ptr::copy_nonoverlapping(frame.data.as_ptr(), dst, row * self.height);
                    } else {
                        for y in 0..self.height {
                            let src_off = y * frame.stride;
                            if src_off + row <= frame.data.len() {
                                std::ptr::copy_nonoverlapping(frame.data.as_ptr().add(src_off), dst.add(y * dst_stride), row);
                            }
                        }
                    }
                } else {
                    let src = vImage_Buffer { data: frame.data.as_ptr() as *mut c_void, height: frame.height, width: frame.width, row_bytes: frame.stride };
                    let dstb = vImage_Buffer { data: dst as *mut c_void, height: self.height, width: self.width, row_bytes: dst_stride };
                    let err = vImageScale_ARGB8888(&src, &dstb, std::ptr::null_mut(), 0);
                    if err != 0 { CVPixelBufferUnlockBaseAddress(pb, 0); CVPixelBufferRelease(pb); return Err(format!("vImage 缩放失败: {err}")); }
                }
                CVPixelBufferUnlockBaseAddress(pb, 0);
                let pts = CMTime { value: pts_ms.max(0), timescale: 1000, flags: 1, epoch: 0 };
                let dur = CMTime { value: 0, timescale: 1000, flags: 0, epoch: 0 };
                let props = if force_key {
                    let k: [*const c_void; 1] = [kVTEncodeFrameOptionKey_ForceKeyFrame];
                    let v: [*const c_void; 1] = [kCFBooleanTrue];
                    CFDictionaryCreate(std::ptr::null(), k.as_ptr(), v.as_ptr(), 1,
                        &kCFTypeDictionaryKeyCallBacks as *const u8 as *const c_void,
                        &kCFTypeDictionaryValueCallBacks as *const u8 as *const c_void)
                } else { std::ptr::null_mut() };
                let mut flags = 0u32;
                let st = VTCompressionSessionEncodeFrame(self.session, pb, pts, dur, props as *const c_void, std::ptr::null_mut(), &mut flags);
                cf_release(props);
                CVPixelBufferRelease(pb);
                if st != 0 { return Err(format!("VideoToolbox 编码失败（OSStatus={st}）")); }
                Ok(())
            }
        }

        pub fn take_frames(&self) -> Vec<EncodedFrame> {
            let mut g = self.shared.frames.lock().unwrap_or_else(|e| e.into_inner());
            let mut out: Vec<EncodedFrame> = g.drain(..).collect();
            for f in out.iter_mut() { f.width = self.width as u32; f.height = self.height as u32; }
            out
        }
    }

    impl Drop for VtEncoder {
        fn drop(&mut self) {
            unsafe {
                if !self.session.is_null() {
                    let invalid = CMTime { value: 0, timescale: 0, flags: 0, epoch: 0 };
                    let _ = VTCompressionSessionCompleteFrames(self.session, invalid);
                    VTCompressionSessionInvalidate(self.session);
                    CFRelease(self.session);
                }
                if !self.refcon.is_null() { let _ = Arc::from_raw(self.refcon as *const VtShared); }
            }
        }
    }

    /// 供 capture_loop 使用的推流抓屏句柄。
    pub struct PushCapture(StreamCapture);

    impl PushCapture {
        pub fn start() -> Result<Self, String> { Ok(PushCapture(StreamCapture::start()?)) }
        pub fn start_display(index: u32) -> Result<Self, String> { Ok(PushCapture(StreamCapture::start_display(index)?)) }
        pub fn display_info() -> Value { StreamCapture::display_info() }
        pub fn stopped(&self) -> bool { self.0.stopped() }
        pub fn next_raw(&self, after_seq: &mut u64, timeout: Duration) -> Option<RawFrame> {
            match self.0.next_frame(*after_seq, timeout) {
                Some(raw) => { *after_seq = raw.seq; Some(raw) }
                None => None,
            }
        }
        #[allow(dead_code)]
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
    pub fn encode_raw_jpeg(_raw: &RawFrame, _max_width: u32, _quality: u8) -> Result<Frame, String> {
        Err("Rust 原生抓屏暂仅在 macOS 启用，其它平台回退原助手".into())
    }
    pub fn display_info() -> Value { json!({"count": 0, "active": [], "mode": "unsupported"}) }
    pub struct PushCapture;
    impl PushCapture {
        pub fn start() -> Result<Self, String> { Err("当前平台未启用推流抓屏".into()) }
        pub fn start_display(_index: u32) -> Result<Self, String> { Err("当前平台未启用推流抓屏".into()) }
        pub fn display_info() -> Value { json!({"count": 0, "active": [], "mode": "unsupported"}) }
        pub fn stopped(&self) -> bool { true }
        pub fn next_jpeg(&self, _after: &mut u64, _mw: u32, _q: u8, _t: Duration) -> Result<Option<Frame>, String> { Ok(None) }
        pub fn next_raw(&self, _after: &mut u64, _t: Duration) -> Option<RawFrame> { None }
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
    fn test_sps() -> Vec<u8> { vec![0x67, 0x42, 0xC0, 0x1F, 0xDA, 0x01, 0x40, 0x16] }
    fn test_pps() -> Vec<u8> { vec![0x68, 0xCE, 0x3C, 0x80] }

    #[test]
    fn mp4_init_and_segment_have_valid_structure() {
        let cfg = H264Config { sps: test_sps(), pps: test_pps(), width: 1280, height: 720 };
        assert_eq!(cfg.codec_string(), "avc1.42C01F");
        let init = mp4_init_segment(&cfg);
        assert_eq!(&init[4..8], b"ftyp");
        let mut pos = 0usize;
        let mut types = Vec::new();
        while pos + 8 <= init.len() {
            let sz = u32::from_be_bytes(init[pos..pos + 4].try_into().unwrap()) as usize;
            if sz < 8 || pos + sz > init.len() { break; }
            types.push(String::from_utf8_lossy(&init[pos + 4..pos + 8]).to_string());
            pos += sz;
        }
        assert!(types.contains(&"ftyp".to_string()));
        assert!(types.contains(&"moov".to_string()));
        assert_eq!(pos, init.len(), "boxes must consume init segment exactly");
        assert!(init.windows(4).any(|w| w == b"avcC"));
        // 关键帧 media segment
        let avcc = [0, 0, 0, 4, 0x65, 0x88, 0x84, 0x21];
        let seg = mp4_media_segment(1, 0, 3000, true, &avcc);
        assert_eq!(&seg[4..8], b"moof");
        let moof_sz = u32::from_be_bytes(seg[0..4].try_into().unwrap()) as usize;
        assert_eq!(&seg[moof_sz + 4..moof_sz + 8], b"mdat");
        assert_eq!(seg.len(), moof_sz + 8 + avcc.len());
        // trun data_offset 应指向 mdat payload 起点（moof + 8）
        let marker = b"trun";
        let trun = seg.windows(4).position(|w| w == marker).unwrap() - 4;
        let flags = u32::from_be_bytes(seg[trun + 8..trun + 12].try_into().unwrap()) & 0xffffff;
        assert_eq!(flags & 0x1, 1);
        let sample_count = u32::from_be_bytes(seg[trun + 12..trun + 16].try_into().unwrap());
        let data_offset = u32::from_be_bytes(seg[trun + 16..trun + 20].try_into().unwrap()) as usize;
        assert_eq!(sample_count, 1);
        assert_eq!(data_offset, moof_sz + 8);
    }

    #[test]
    fn rtp_packetizer_fu_a_roundtrip() {
        let small = vec![0x65, 1, 2, 3, 4];
        let big: Vec<u8> = (0..3000).map(|i| if i == 0 { 0x65 } else { (i % 251) as u8 }).collect();
        let mut large_nal = vec![0x41u8];
        large_nal.extend_from_slice(&big[1..]);
        let nalus: Vec<&[u8]> = vec![&small, &large_nal];
        let mut seq = 100u16;
        let pkts = rtp_packetize_h264(&nalus, &mut seq, 90000 * 7, 0x11223344, 1000);
        assert!(pkts.len() > 3);
        assert_eq!(seq, 100 + pkts.len() as u16);
        // 第一包是单 NAL，标记位为 0（不是最后一包）
        assert_eq!(pkts[0][1] & 0x80, 0);
        assert_eq!(&pkts[0][12..], &small[..]);
        let mut rebuilt = Vec::new();
        let mut started = false;
        for (i, p) in pkts.iter().enumerate() {
            assert_eq!(p[0], 0x80);
            assert_eq!(u16::from_be_bytes(p[2..4].try_into().unwrap()), 100 + i as u16);
            assert_eq!(u32::from_be_bytes(p[4..8].try_into().unwrap()), 90000 * 7);
            assert_eq!(u32::from_be_bytes(p[8..12].try_into().unwrap()), 0x11223344);
            if i == 0 { continue; }
            let ind = p[12];
            let fh = p[13];
            assert_eq!(ind & 0x1f, 28);
            let typ = fh & 0x1f;
            assert_eq!(typ, 1);
            if fh & 0x80 != 0 { started = true; rebuilt.push(ind & 0xe0 | typ); }
            rebuilt.extend_from_slice(&p[14..]);
            let is_last = i + 1 == pkts.len();
            assert_eq!(p[1] & 0x80 != 0, is_last);
            let _ = started;
        }
        assert_eq!(rebuilt, large_nal);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn videotoolbox_encodes_h264_keyframe() {
        let (w, h) = (640usize, 360usize);
        let mut data = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                data[o] = (x * 255 / w) as u8;
                data[o + 1] = (y * 255 / h) as u8;
                data[o + 2] = 128;
                data[o + 3] = 255;
            }
        }
        let raw = RawFrame { width: w, height: h, stride: w * 4, data, seq: 1 };
        let mut enc = platform::VtEncoder::new(w, h, 30, 2000).expect("create VT encoder");
        enc.encode(&raw, 0, false).expect("encode first frame");
        let mut frames = Vec::new();
        for _ in 0..200 {
            frames.extend(enc.take_frames());
            if !frames.is_empty() { break; }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!frames.is_empty(), "VideoToolbox should emit an encoded frame");
        let f = &frames[0];
        assert!(f.frame.keyframe, "first encoded frame should be a keyframe");
        assert!(f.frame.avcc.len() > 4);
        assert!(f.frame.annexb.windows(4).any(|w| w == [0, 0, 0, 1]));
        assert!(split_annexb(&f.frame.annexb).iter().any(|n| n[0] & 0x1f == 5), "IDR slice expected");
        assert!(f.sps.as_ref().map(|s| !s.is_empty()).unwrap_or(false), "SPS expected");
        println!("VideoToolbox encoder hardware={} frame_bytes={}", enc.hardware(), f.frame.annexb.len());
    }

    #[test]
    fn aimd_controller_backs_off_and_recovers() {
        let c = AimdRateController::new(4000, 500, 8000);
        let t0 = Instant::now();
        assert_eq!(c.target_kbps(), 4000);
        c.maybe_adjust(t0 + Duration::from_millis(1001));
        assert_eq!(c.target_kbps(), 4400, "healthy: +10% slow start");
        c.feedback(120, false);
        c.maybe_adjust(t0 + Duration::from_millis(2100));
        assert_eq!(c.target_kbps(), 3520, "congestion: x0.8");
        for i in 0..20 {
            c.feedback(90, i % 2 == 0);
            c.maybe_adjust(t0 + Duration::from_millis(3200 + i as u64 * 1100));
        }
        assert_eq!(c.target_kbps(), 500, "never below min");
        for i in 0..40 {
            c.maybe_adjust(t0 + Duration::from_millis(30000 + i as u64 * 1100));
        }
        assert_eq!(c.target_kbps(), 8000, "never above max");
    }

    #[test]
    fn aimd_set_bounds_clamps_target() {
        let c = AimdRateController::new(6000, 400, 12000);
        c.set_bounds(200, 300, 700);
        assert_eq!(c.target_kbps(), 300);
        c.set_bounds(99999, 300, 700);
        assert_eq!(c.target_kbps(), 700);
    }

}
