//! 启动 Rust 原生媒体服务并保持运行，供集成测试/基准与 Python 助手联调。
//! 输出一行：`<base_url> <token>`；收到 SIGINT/EOF 后退出。
struct StderrLog;
impl log::Log for StderrLog {
    fn enabled(&self, m: &log::Metadata) -> bool { m.level() <= log::Level::Trace }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) { eprintln!("[{}] {} {}: {}", r.level(), r.target(), r.module_path().unwrap_or(""), r.args()); }
    }
    fn flush(&self) {}
}
static LOGGER: StderrLog = StderrLog;

#[path = "../src/native.rs"]
mod native;

fn main() {
    let _ = log::set_logger(&LOGGER); log::set_max_level(log::LevelFilter::Info);
    if !native::supported() {
        eprintln!("native engine unsupported on this platform");
        std::process::exit(2);
    }
    let h = native::start(std::env::args().any(|a| a == "--view-only")).expect("start native media server");
    println!("{} {}", h.base_url(), h.token());
    loop { std::thread::sleep(std::time::Duration::from_secs(3600)); }
}
