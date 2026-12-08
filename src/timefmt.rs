//! Wall-clock helpers (epoch milliseconds ↔ local ISO 8601 / file names).

use crate::sys;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn split(ms: i64) -> (i64, u32) {
    (ms.div_euclid(1000), ms.rem_euclid(1000) as u32)
}

/// 2026-12-08T14:02:11.320+08:00
pub fn iso(ms: i64) -> String {
    let (s, frac) = split(ms);
    let t = sys::local_time(s);
    let off = t.gmtoff;
    let sign = if off < 0 { '-' } else { '+' };
    let off = off.abs();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}{}{:02}:{:02}",
        t.year,
        t.month,
        t.day,
        t.hour,
        t.min,
        t.sec,
        frac,
        sign,
        off / 3600,
        (off % 3600) / 60
    )
}

/// ("2026-12-08", "20261208_140211")
pub fn file_stamp(ms: i64) -> (String, String) {
    let t = sys::local_time(split(ms).0);
    (
        format!("{:04}-{:02}-{:02}", t.year, t.month, t.day),
        format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}",
            t.year, t.month, t.day, t.hour, t.min, t.sec
        ),
    )
}

/// Local calendar day as a comparable number (yyyymmdd).
pub fn day_key(ms: i64) -> u32 {
    let t = sys::local_time(split(ms).0);
    t.year as u32 * 10000 + t.month * 100 + t.day
}

/// "12-08 14:02:11" for the log
pub fn log_stamp(ms: i64) -> String {
    let t = sys::local_time(split(ms).0);
    format!(
        "{:02}-{:02} {:02}:{:02}:{:02}",
        t.month, t.day, t.hour, t.min, t.sec
    )
}

/// 3725 s → "1:02:05", 65 s → "1:05"
pub fn hms(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        let s = iso(1_765_000_000_123);
        assert_eq!(s.len(), "2026-12-08T14:02:11.320+08:00".len());
        assert!(s.contains(".123"));
        let (d, f) = file_stamp(1_765_000_000_000);
        assert_eq!(d.len(), 10);
        assert_eq!(f.len(), 15);
        assert_eq!(hms(3725), "1:02:05");
        assert_eq!(hms(65), "1:05");
        assert!(day_key(1_765_000_000_000) > 20250000);
    }
}
