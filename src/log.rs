//! Event log (/data/adb/recctl/recctl.log): state changes and errors only, never per-frame data.
//! Rotated to recctl.log.1 at 256 KiB.

use crate::timefmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

const MAX_BYTES: u64 = 256 * 1024;

struct Logger {
    path: PathBuf,
    file: Option<File>,
    echo: bool,
}

static LOG: Mutex<Option<Logger>> = Mutex::new(None);

pub fn init(path: PathBuf, echo: bool) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok();
    *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(Logger { path, file, echo });
}

pub fn write(level: &str, msg: &str) {
    let line = format!(
        "{} {} {}\n",
        timefmt::log_stamp(timefmt::now_ms()),
        level,
        msg
    );
    let mut g = LOG.lock().unwrap_or_else(|e| e.into_inner());
    let Some(l) = g.as_mut() else {
        eprint!("{line}");
        return;
    };
    if l.echo {
        eprint!("{line}");
    }
    if let Some(f) = l.file.as_mut() {
        let _ = f.write_all(line.as_bytes());
        if f.metadata().map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
            let old = l.path.with_extension("log.1");
            let _ = std::fs::rename(&l.path, old);
            l.file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&l.path)
                .ok();
        }
    }
}

#[macro_export]
macro_rules! info {
    ($($t:tt)*) => { $crate::log::write("I", &format!($($t)*)) };
}
#[macro_export]
macro_rules! warn {
    ($($t:tt)*) => { $crate::log::write("W", &format!($($t)*)) };
}
#[macro_export]
macro_rules! error {
    ($($t:tt)*) => { $crate::log::write("E", &format!($($t)*)) };
}
