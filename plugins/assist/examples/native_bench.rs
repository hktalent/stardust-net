//! Rust 原生媒体引擎端到端基准：抓屏 → JPEG 编码 → 本机 MJPEG 流。
//! 运行：cargo run --release -p stardust-plugin-assist --example native_bench -- 5
#[path = "../src/native.rs"]
mod native;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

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
    let elapsed = t0.elapsed().as_secs_f64();
    println!("native_bench: {} frames in {:.2}s = {:.1} fps, {:.1} KB/s ({:.0} ms/frame)",
        frames, elapsed, frames as f64 / elapsed, bytes as f64 / elapsed / 1024.0, elapsed * 1000.0 / frames.max(1) as f64);
}

fn count_boundaries(hay: &[u8]) -> usize {
    let pat = b"--stardustframe";
    hay.windows(pat.len()).filter(|w| *w == pat).count()
}
