//! Rust 原生媒体引擎端到端基准：抓屏 → JPEG 编码 → 本机 MJPEG 流。
//! 运行：cargo run --release -p stardust-plugin-assist --example native_bench -- 5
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
    pub fn current() -> CGPoint {
        unsafe { let ev = CGEventCreate(std::ptr::null()); let p = CGEventGetLocation(ev); p }
    }
    pub fn warp(p: CGPoint) { unsafe { let _ = CGWarpMouseCursorPosition(p); } }
}

fn main() {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(5).clamp(1, 30);
    if !native::supported() { println!("native engine unsupported on this platform"); return; }
    let h = native::start(false).expect("start native media server");
    let port: u16 = h.base_url().rsplit(':').next().unwrap().parse().unwrap();
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let req = format!("GET /stream?fps=60 HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Stardust-Native: {}\r\nConnection: close\r\n\r\n", h.token());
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
    let t0 = Instant::now();
    let mut header_done = false;
    let mut frames = 0usize;
    let mut bytes = 0usize;
    while t0.elapsed() < Duration::from_secs(secs) {
        match s.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                if !header_done {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..p]).to_string();
                        if !head.starts_with("HTTP/1.1 200") { println!("stream error: {}", head.lines().next().unwrap_or("")); return; }
                        header_done = true;
                        let body = buf[p + 4..].to_vec();
                        frames += count_boundaries(&body);
                        bytes += n;
                        buf.clear();
                    }
                } else {
                    frames += count_boundaries(&tmp[..n]);
                    bytes += n;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(_) => break,
        }
    }
    #[cfg(target_os = "macos")]
    anim_stop.store(true, Ordering::Relaxed);
    let elapsed = t0.elapsed().as_secs_f64();
    println!("native_bench: {} frames in {:.2}s = {:.1} fps, {:.1} KB/s ({:.0} ms/frame)",
        frames, elapsed, frames as f64 / elapsed, bytes as f64 / elapsed / 1024.0, elapsed * 1000.0 / frames.max(1) as f64);
}

fn count_boundaries(hay: &[u8]) -> usize {
    let pat = b"--stardustframe";
    hay.windows(pat.len()).filter(|w| *w == pat).count()
}
