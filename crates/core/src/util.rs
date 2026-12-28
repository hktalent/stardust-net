//! 小工具：时间、随机数、格式化。

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn random_hex(n: usize) -> String {
    let mut buf = vec![0u8; n];
    if getrandom::fill(&mut buf).is_err() {
        // 极端情况下退化为时间种子，仅用于非关键随机数（如通知 nonce）
        let t = now_ms();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((t >> ((i % 8) * 8)) & 0xff) as u8;
        }
    }
    crate::identity::hex_encode(&buf)
}

/// 把 Unix 毫秒格式化为 `YYYY-MM-DD HH:MM:SS`（UTC，简洁稳定，不引入时间库）。
pub fn fmt_ts(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = (secs / 86400, secs % 86400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mth = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mth <= 2 { y + 1 } else { y };
    format!("{y:04}-{mth:02}-{d:02} {h:02}:{m:02}:{s:02}")
}

/// 截断长字符串便于终端展示。
pub fn short(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let t: String = s.chars().take(n).collect();
        format!("{t}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formats_epoch() {
        assert_eq!(fmt_ts(0), "1970-01-01 00:00:00");
        assert_eq!(fmt_ts(1_700_000_000_000), "2023-11-14 22:13:20");
    }
    #[test]
    fn random_hex_len() {
        assert_eq!(random_hex(8).len(), 16);
        assert_ne!(random_hex(16), random_hex(16));
    }
}
/// 在同步上下文中安全地等待一个异步任务：
/// 当前线程若已在 Tokio 运行时内（例如守护进程的 async 主循环里调用同步辅助函数），
/// 使用 `block_in_place` 让出执行权，避免 "Cannot start a runtime from within a runtime" 崩溃；
/// 否则直接 `Handle::block_on`（例如插件宿主线程）。
pub fn block_on_rt<F: std::future::Future>(rt: &tokio::runtime::Handle, fut: F) -> F::Output {
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::block_in_place(|| rt.block_on(fut))
    } else {
        rt.block_on(fut)
    }
}
