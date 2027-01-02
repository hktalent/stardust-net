//! Rust 原生媒体引擎端到端基准：抓屏 → JPEG / VideoToolbox H.264 → 本机流。
//! 运行：
//!   cargo run --release -p stardust-plugin-assist --example native_bench -- 5          # MJPEG
//!   cargo run --release -p stardust-plugin-assist --example native_bench -- 5 h264     # fMP4（MSE）
//!   cargo run --release -p stardust-plugin-assist --example native_bench -- 5 annexb   # Annex-B（WebRTC 预编码轨）
//!   cargo run --release -p stardust-plugin-assist --example native_bench -- 5 rtp      # 原生 RTP（RFC 6184）
#[path = "../src/native.rs"]
mod native;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
mod cursor {
    use std::ffi::c_void;
    #[repr(C)] #[derive(Clone, Copy)] pub struct CGPoint { pub x: f64, pub y: f64 }
    extern "C" {
        fn CGEventCreate(source: *const c_void) -> *mut c_void;
        fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
        fn CGWarpMouseCursorPosition(new_cursor_position: CGPoint) -> i32;
    }
    pub fn current() -> CGPoint { unsafe { let ev = CGEventCreate(std::ptr::null()); CGEventGetLocation(ev) } }
    pub fn warp(p: CGPoint) { unsafe { let _ = CGWarpMouseCursorPosition(p); } }
}

fn main() {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(5).clamp(1, 30);
    let mode = std::env::args().nth(2).unwrap_or_else(|| "mjpeg".into());
    let max_w: u32 = std::env::args().nth(3).and_then(|s| s.parse().ok()).unwrap_or(0);
    if !native::supported() { println!("native engine unsupported on this platform"); return; }
    let h = native::start(false).expect("start native media server");
    let port: u16 = h.base_url().rsplit(':').next().unwrap().parse().unwrap();
    // 配置编码器（H.264 路径按 60fps 上限测试；MJPEG 沿用原 60fps 边界计数）
    {
        let mut c = TcpStream::connect(("127.0.0.1", port)).expect("connect config");
        let body = format!(r#"{{"fps":60,"max_width":{max_w},"bitrate_kbps":8000}}"#);
        let req = format!("POST /config HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Stardust-Native: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", h.token(), body.len(), body);
        c.write_all(req.as_bytes()).unwrap();
        let mut r = Vec::new(); let _ = c.read_to_end(&mut r);
    }
    let path = match mode.as_str() {
        "h264" => "/h264",
        "annexb" => "/h264/annexb",
        "rtp" => "/rtp",
        _ => "/stream?fps=60",
    };
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Stardust-Native: {}\r\nConnection: close\r\n\r\n", h.token());
    s.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 65536];
    // CGDisplayStream 只在屏幕变化时推帧；连续抖动鼠标以模拟正常操作下的画面变化。
    #[cfg(target_os = "macos")]
    let orig = cursor::current();
    #[cfg(target_os = "macos")]
    let anim_stop = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "macos")]
    {
        let st = anim_stop.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            while !st.load(Ordering::Relaxed) {
                let t = t0.elapsed().as_secs_f64();
                cursor::warp(cursor::CGPoint { x: orig.x + (t * 6.0).sin() * 60.0, y: orig.y + (t * 5.0).cos() * 40.0 });
                std::thread::sleep(Duration::from_millis(8));
            }
            cursor::warp(orig);
        });
    }
    let mut header_done = false;
    let mut body: Vec<u8> = Vec::new();
    let mut frames = 0usize;
    let mut bytes = 0usize;
    let mut stream_meta = String::new();
    let mut t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(secs) {
        match s.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                if !header_done {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        stream_meta = String::from_utf8_lossy(&buf[..p]).lines().filter(|l| l.to_ascii_lowercase().starts_with("x-stardust") || l.to_ascii_lowercase().starts_with("content-type")).collect::<Vec<_>>().join(" | ");
                        if !String::from_utf8_lossy(&buf[..p]).starts_with("HTTP/1.1 200") {
                            println!("stream error: {}", stream_meta); return;
                        }
                        header_done = true;
                        let rest = buf[p + 4..].to_vec();
                        let (n, b) = consume(&rest, &mode, &mut body, &mut frames, &mut bytes);
                        let _ = (n, b);
                        t0 = Instant::now();
                    }
                } else {
                    let (n, b) = consume(&tmp[..n], &mode, &mut body, &mut frames, &mut bytes);
                    let _ = (n, b);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(_) => break,
        }
    }
    #[cfg(target_os = "macos")]
    anim_stop.store(true, Ordering::Relaxed);
    let elapsed = t0.elapsed().as_secs_f64();
    println!("native_bench[{mode}]: {} frames in {:.2}s = {:.1} fps, {:.1} KB/s ({:.0} ms/frame); {}",
        frames, elapsed, frames as f64 / elapsed, bytes as f64 / elapsed / 1024.0, elapsed * 1000.0 / frames.max(1) as f64, stream_meta);
}

/// 增量解析流并按帧计数，返回 (本块帧数, 本块字节数)。
fn consume(chunk: &[u8], mode: &str, carry: &mut Vec<u8>, frames: &mut usize, bytes: &mut usize) -> (usize, usize) {
    match mode {
        "mjpeg" => {
            let pat = b"--stardustframe";
            let mut hay = Vec::with_capacity(carry.len() + chunk.len());
            hay.extend_from_slice(carry);
            hay.extend_from_slice(chunk);
            let n = hay.windows(pat.len()).filter(|w| *w == pat).count();
            *frames += n;
            *bytes += chunk.len();
            let keep = pat.len() - 1;
            *carry = hay[hay.len().saturating_sub(keep)..].to_vec();
            (n, chunk.len())
        }
        "h264" => {
            // fMP4：每个 moof 表示一帧；跨块边界保留 3 字节
            let mut hay = Vec::with_capacity(carry.len() + chunk.len());
            hay.extend_from_slice(carry);
            hay.extend_from_slice(chunk);
            let n = hay.windows(4).filter(|w| *w == b"moof").count();
            *frames += n;
            *bytes += chunk.len();
            let keep = 3.min(hay.len());
            *carry = hay[hay.len() - keep..].to_vec();
            (n, chunk.len())
        }
        "annexb" => {
            // 13 字节大端帧头 + 数据
            let mut buf = Vec::with_capacity(carry.len() + chunk.len());
            buf.extend_from_slice(carry);
            buf.extend_from_slice(chunk);
            let mut off = 0usize; let mut n = 0usize;
            while off + 13 <= buf.len() {
                let len = u32::from_be_bytes([buf[off + 1], buf[off + 2], buf[off + 3], buf[off + 4]]) as usize;
                if len > 64 * 1024 * 1024 { break; }
                if off + 13 + len > buf.len() { break; }
                off += 13 + len; n += 1;
            }
            *frames += n;
            *bytes += chunk.len();
            *carry = buf[off..].to_vec();
            (n, chunk.len())
        }
        "rtp" => {
            // 4 字节大端包长 + RTP 包；带 marker 位的最后一个 RTP 包计为一帧
            let mut buf = Vec::with_capacity(carry.len() + chunk.len());
            buf.extend_from_slice(carry);
            buf.extend_from_slice(chunk);
            let mut off = 0usize; let mut n = 0usize;
            while off + 4 <= buf.len() {
                let len = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as usize;
                if len < 12 || len > 4 * 1024 * 1024 { break; }
                if off + 4 + len > buf.len() { break; }
                if buf[off + 4 + 1] & 0x80 != 0 { n += 1; }
                off += 4 + len;
            }
            *frames += n;
            *bytes += chunk.len();
            *carry = buf[off..].to_vec();
            (n, chunk.len())
        }
        _ => { *bytes += chunk.len(); (0, chunk.len()) }
    }
}
