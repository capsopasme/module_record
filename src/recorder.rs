//! The recording thread: wake → drain → VAD/encode → sleep. One per session.
//!
//! Loop period is WAKE_MS (default 600 ms, ≤ buffer/3). A command (stop/pause/mark) wakes it
//! at once through a condvar. Guards (battery, temperature, space, module disabled, maximum
//! duration, Assistant's microphone cut-off) ride on a 60 s tick — no extra timers.

use crate::audio::{self, Source};
use crate::config::Config;
use crate::json::Obj;
use crate::pipeline::{self, Pipeline, Signal};
use crate::state::{RecState, Shared};
use crate::storage::{self, Storage, StoreParams};
use crate::timefmt::{file_stamp, now_ms};
use crate::{paths, sys, vad};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const GUARD_EVERY: Duration = Duration::from_secs(60);
const GUARD_EVERY_PAUSED: Duration = Duration::from_secs(30);
const BACKOFF: [u64; 6] = [1, 2, 5, 10, 15, 30];

pub fn spawn(cfg: Config, sh: Arc<Shared>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("recorder".into())
        .spawn(move || {
            let r = std::panic::catch_unwind(AssertUnwindSafe(|| run(cfg, &sh)));
            if r.is_err() {
                crate::error!("recorder thread panicked");
                sh.update(|s| {
                    s.state = RecState::Idle;
                    s.sub = "";
                    s.speaking = false;
                    s.reason = "error".into();
                    s.warn = "录音线程异常退出，已写入的音频保留".into();
                });
            }
        })
}

fn fail_start(sh: &Shared, reason: &str, msg: String) {
    crate::error!("start failed: {msg}");
    sh.update(|s| {
        s.state = RecState::Idle;
        s.sub = "";
        s.reason = reason.into();
        s.warn = msg;
    });
}

#[derive(Debug, PartialEq)]
pub enum Guard {
    Ok,
    Stop(&'static str, String),
    Pause(&'static str, String),
    Resume,
}

pub struct Battery {
    pub capacity: Option<i64>,
    pub temp_c: Option<f64>,
    pub plugged: bool,
}

fn read_num(p: &str) -> Option<i64> {
    std::fs::read_to_string(p).ok()?.trim().parse().ok()
}

pub fn battery() -> Battery {
    let ps = "/sys/class/power_supply";
    let plugged = ["usb", "ac", "wireless", "dc"]
        .iter()
        .any(|s| read_num(&format!("{ps}/{s}/online")) == Some(1));
    Battery {
        capacity: read_num(&format!("{ps}/battery/capacity")),
        temp_c: read_num(&format!("{ps}/battery/temp")).map(|t| t as f64 / 10.0),
        plugged,
    }
}

pub fn module_disabled() -> bool {
    let m = paths::moddir();
    m.join("disable").exists() || m.join("remove").exists()
}

pub fn free_mb(dir: &Path) -> Option<u64> {
    let mut p = Some(dir);
    while let Some(d) = p {
        if d.exists() {
            return sys::free_bytes(d).ok().map(|b| b / (1024 * 1024));
        }
        p = d.parent();
    }
    None
}

pub const STORAGE_LOCKED: &str = "存储尚未解锁：开机后请先解锁一次屏幕";

pub fn getprop(name: &str) -> Option<String> {
    let bin = Path::new("/system/bin/getprop");
    if !bin.exists() {
        return None;
    }
    std::process::Command::new(bin)
        .arg(name)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Internal storage is credential-encrypted until the first unlock after boot.
pub fn storage_ready(out: &Path) -> bool {
    if !out.starts_with("/data/media") {
        return true;
    }
    getprop("sys.user.0.ce_available").is_none_or(|v| v == "true")
}

pub fn boot_completed() -> bool {
    getprop("sys.boot_completed").is_none_or(|v| v == "1")
}

/// Checks run before a session starts. Err = human-readable reason.
pub fn preflight(cfg: &Config) -> Result<(), String> {
    if module_disabled() {
        return Err("模块已在 KernelSU 管理器中停用或待卸载".into());
    }
    if cfg.flag("PAUSE_ON_MIC_BLOCK") && paths::mic_flag().exists() {
        return Err("麦克风已断流，请先在 Assistant 中恢复".into());
    }
    let out = PathBuf::from(cfg.text("OUT_DIR"));
    if !storage_ready(&out) {
        return Err(STORAGE_LOCKED.into());
    }
    if let Some(mb) = free_mb(&out) {
        if mb < cfg.int("MIN_FREE_MB") as u64 {
            return Err(format!("剩余空间仅 {mb} MB（低于 MIN_FREE_MB）"));
        }
    }
    let b = battery();
    let min = cfg.int("MIN_BATTERY");
    if min > 0 && !b.plugged && b.capacity.is_some_and(|c| c < min) {
        return Err(format!("电量 {}% 低于 {min}%", b.capacity.unwrap_or(0)));
    }
    Ok(())
}

pub fn check_guards(cfg: &Config, out: &Path, elapsed: Duration, paused: Option<&str>) -> Guard {
    if module_disabled() {
        return Guard::Stop("disabled", "模块已停用".into());
    }
    let mh = cfg.int("MAX_HOURS");
    if mh > 0 && elapsed >= Duration::from_secs(mh as u64 * 3600) {
        return Guard::Stop("max_hours", format!("已连续录音 {mh} 小时（MAX_HOURS）"));
    }
    if let Some(mb) = free_mb(out) {
        if mb < cfg.int("MIN_FREE_MB") as u64 {
            return Guard::Stop("storage", format!("剩余空间仅 {mb} MB"));
        }
    }
    let b = battery();
    let min = cfg.int("MIN_BATTERY");
    if min > 0 && !b.plugged {
        if let Some(c) = b.capacity.filter(|&c| c < min) {
            return Guard::Stop("battery", format!("电量 {c}%，未插电"));
        }
    }
    let maxt = cfg.int("MAX_TEMP_C") as f64;
    if maxt > 0.0 {
        if let Some(t) = b.temp_c {
            if t > maxt && paused.is_none() {
                return Guard::Pause("thermal", format!("电池 {t:.1}°C"));
            }
            if paused == Some("thermal") && t <= maxt - 3.0 {
                return Guard::Resume;
            }
        }
    }
    if cfg.flag("PAUSE_ON_MIC_BLOCK") {
        let blocked = paths::mic_flag().exists();
        if blocked && paused.is_none() {
            return Guard::Pause("privacy", "Assistant 麦克风断流已开启".into());
        }
        if !blocked && paused == Some("privacy") {
            return Guard::Resume;
        }
    }
    if paused == Some("privacy") && !cfg.flag("PAUSE_ON_MIC_BLOCK") {
        return Guard::Resume;
    }
    Guard::Ok
}

fn meta_json(cfg: &Config, src: &dyn Source) -> String {
    Obj::new()
        .str("preset", cfg.text("PRESET"))
        .int("buffer_ms", cfg.int("BUFFER_MS"))
        .int("wake_ms", cfg.int("WAKE_MS"))
        .float("vad_start", cfg.float("VAD_START"), 2)
        .float("vad_end", cfg.float("VAD_END"), 2)
        .int("pre_roll_ms", cfg.int("PRE_ROLL_MS"))
        .int("hangover_ms", cfg.int("HANGOVER_MS"))
        .raw("source", &src.info_json())
        .build()
}

fn run(cfg: Config, sh: &Shared) {
    let session_ms = now_ms();
    let session = file_stamp(session_ms).1;
    let out = PathBuf::from(cfg.text("OUT_DIR"));

    for l in storage::recover(&out) {
        crate::info!("{l}");
    }
    let removed = storage::cleanup(&out, cfg.int("RETAIN_DAYS"));
    if removed > 0 {
        crate::info!("RETAIN_DAYS: removed {removed} old day folder(s)");
    }
    if let Err(e) = storage::prepare_out_dir(&out, cfg.flag("NOMEDIA")) {
        return fail_start(
            sh,
            "storage_error",
            format!("无法创建录音目录 {}：{e}", out.display()),
        );
    }

    let buffer_ms = cfg.int("BUFFER_MS") as u64;
    let preset = cfg.text("PRESET").to_string();
    let first = match audio::open(&preset, buffer_ms) {
        Ok(s) => s,
        Err(e) => return fail_start(sh, "open_error", format!("无法打开麦克风：{e}")),
    };
    let (engine, vad_warn) = vad::make(cfg.text("VAD"), &paths::tenvad_lib());
    let vad_name = engine.name();
    let params = StoreParams::from_config(
        &cfg,
        session.clone(),
        vad_name.clone(),
        meta_json(&cfg, first.as_ref()),
    );
    let store = match Storage::new(params) {
        Ok(s) => s,
        Err(e) => return fail_start(sh, "error", format!("编码器初始化失败：{e}")),
    };
    let mut pl = Pipeline::new(engine, store, pipeline::Params::from_config(&cfg));
    let wake = Duration::from_millis(
        (cfg.int("WAKE_MS") as u64)
            .min(first.capacity_ms() / 3)
            .max(50),
    );
    let stall = (wake * 4).max(Duration::from_secs(3));
    crate::info!(
        "recording: session {session} vad={vad_name} wake={}ms {}",
        wake.as_millis(),
        first.info_text()
    );
    if let Some(w) = &vad_warn {
        crate::warn!("{w}");
    }
    let stream_text = first.info_text();
    sh.update(|s| {
        s.state = RecState::Recording;
        s.sub = "";
        s.reason.clear();
        s.warn = vad_warn.clone().unwrap_or_default();
        s.vad = vad_name.clone();
        s.preset = preset.clone();
        s.stream = stream_text;
    });
    pl.sink.event(
        "start",
        &format!("preset={preset} vad={vad_name}"),
        now_ms(),
    );

    let mut src: Option<Box<dyn Source>> = Some(first);
    let mut buf: Vec<i16> = Vec::with_capacity((buffer_ms * 16 * 2) as usize);
    let mut paused: Option<String> = None;
    let mut backoff = 0usize;
    let mut next_open = Instant::now();
    let mut last_data = Instant::now();
    let mut ok_since = Instant::now();
    let mut next_guard = Instant::now() + GUARD_EVERY;
    let started = Instant::now();
    let mut stop_reason = "user".to_string();
    let mut stop_warn = String::new();

    loop {
        // ---- commands
        let c = sh.take_ctl();
        if c.stop {
            break;
        }
        if c.recheck {
            next_guard = Instant::now();
        }
        for (wall, note) in c.marks {
            pl.sink.mark(&note, wall);
        }
        if let Some(r) = c.pause {
            if paused.is_none() {
                pause(sh, &mut pl, &mut src, &r, "");
                paused = Some(r);
            }
        }
        if c.resume && paused.is_some() {
            resume(sh, &mut pl, paused.take().unwrap_or_default());
            next_open = Instant::now();
        }

        // ---- capture
        if paused.is_none() {
            if src.is_none() && Instant::now() >= next_open {
                match audio::open(&preset, buffer_ms) {
                    Ok(s) => {
                        crate::info!("microphone reopened: {}", s.info_text());
                        pl.sink.event("reconnected", &s.info_text(), now_ms());
                        let text = s.info_text();
                        src = Some(s);
                        ok_since = Instant::now();
                        last_data = Instant::now();
                        sh.update(|st| {
                            st.sub = "";
                            st.stream = text;
                            if st.warn.starts_with("麦克风") {
                                st.warn.clear();
                            }
                        });
                    }
                    Err(e) => {
                        let wait = BACKOFF[backoff.min(BACKOFF.len() - 1)];
                        backoff += 1;
                        next_open = Instant::now() + Duration::from_secs(wait);
                        crate::warn!("reopen failed ({e}), retry in {wait}s");
                        sh.update(|st| {
                            st.sub = "reconnecting";
                            st.warn = format!("麦克风重连中：{e}");
                        });
                    }
                }
            }
            let mut broken: Option<String> = None;
            if let Some(s) = src.as_mut() {
                buf.clear();
                match s.read_available(&mut buf) {
                    Ok(n) if n > 0 => {
                        pl.push(&buf, now_ms());
                        last_data = Instant::now();
                        if ok_since.elapsed() > Duration::from_secs(60) {
                            backoff = 0;
                        }
                    }
                    Ok(_) => {
                        if last_data.elapsed() > stall {
                            broken = Some(format!("{} ms 无数据", last_data.elapsed().as_millis()));
                        }
                    }
                    Err(e) => broken = Some(e),
                }
            }
            if let Some(why) = broken {
                crate::warn!("capture broken: {why}");
                pl.discontinuity();
                pl.sink.event("disconnected", &why, now_ms());
                src = None;
                next_open =
                    Instant::now() + Duration::from_secs(BACKOFF[backoff.min(BACKOFF.len() - 1)]);
                backoff += 1;
                sh.update(|st| {
                    st.sub = "reconnecting";
                    st.warn = format!("麦克风断开：{why}");
                });
            }
            for sig in pl.take_signals() {
                match sig {
                    Signal::Silenced(w) => {
                        crate::info!("input silenced (all-zero samples)");
                        pl.sink.event("silenced", "all_zero_samples", w);
                        let live = sh.config();
                        if live.flag("PAUSE_ON_MIC_BLOCK") && paths::mic_flag().exists() {
                            pause(
                                sh,
                                &mut pl,
                                &mut src,
                                "privacy",
                                "Assistant 麦克风断流已开启",
                            );
                            paused = Some("privacy".into());
                            next_guard = Instant::now() + GUARD_EVERY_PAUSED;
                        } else {
                            sh.update(|st| st.sub = "silenced");
                        }
                    }
                    Signal::Restored(w) => {
                        crate::info!("input restored");
                        pl.sink.event("restored", "", w);
                        sh.update(|st| {
                            if st.sub == "silenced" {
                                st.sub = "";
                            }
                        });
                    }
                }
            }
        }

        // ---- write errors end the session
        if let Some(e) = pl.sink.error.clone() {
            stop_reason = "storage_error".into();
            stop_warn = format!("写入失败：{e}");
            break;
        }

        // ---- guards
        if Instant::now() >= next_guard {
            let live = sh.config();
            match check_guards(&live, &out, started.elapsed(), paused.as_deref()) {
                Guard::Ok => {}
                Guard::Stop(r, msg) => {
                    crate::info!("guard stop: {r} ({msg})");
                    stop_reason = r.into();
                    stop_warn = msg;
                    break;
                }
                Guard::Pause(r, msg) => {
                    crate::info!("guard pause: {r} ({msg})");
                    pause(sh, &mut pl, &mut src, r, &msg);
                    paused = Some(r.into());
                }
                Guard::Resume => {
                    crate::info!("guard resume");
                    resume(sh, &mut pl, paused.take().unwrap_or_default());
                    next_open = Instant::now();
                }
            }
            next_guard = Instant::now()
                + if paused.is_some() {
                    GUARD_EVERY_PAUSED
                } else {
                    GUARD_EVERY
                };
        }

        // ---- flush + counters (no push)
        pl.sink.maybe_flush(false);
        pl.sink.refresh_stats();
        let st = pl.sink.stats.clone();
        let speaking = pl.in_speech();
        let xr = src.as_ref().map(|s| s.xruns()).unwrap_or(0);
        sh.update_quiet(|s| {
            s.speech_ms = st.speech_ms;
            s.segments = st.segments;
            s.files = st.files;
            s.bytes = st.bytes;
            s.marks = st.marks;
            s.file = st.current.clone();
            s.speaking = speaking;
            s.xruns = xr;
        });

        // ---- sleep
        let now = Instant::now();
        let timeout = if paused.is_some() {
            next_guard.saturating_duration_since(now)
        } else if src.is_none() {
            next_open.min(next_guard).saturating_duration_since(now)
        } else {
            wake
        };
        sh.wait_ctl(timeout.max(Duration::from_millis(20)));
    }

    // ---- shutdown: drain what is left, close the file
    if let Some(s) = src.as_mut() {
        buf.clear();
        if s.read_available(&mut buf).is_ok() && !buf.is_empty() {
            pl.push(&buf, now_ms());
        }
    }
    drop(src);
    pl.discontinuity();
    let end = now_ms();
    pl.sink.event("stop", &stop_reason, end);
    pl.sink.finish(&stop_reason, end);
    let st = pl.sink.stats.clone();
    crate::info!(
        "stopped ({stop_reason}): {} segments, {} s speech, {} file(s), {} bytes; vad calls {} / hops {}",
        st.segments,
        st.speech_ms / 1000,
        st.files,
        st.bytes,
        pl.counters.vad_calls,
        pl.counters.hops
    );
    sh.update(|s| {
        s.state = RecState::Idle;
        s.sub = "";
        s.speaking = false;
        s.reason = stop_reason;
        s.warn = stop_warn;
        s.speech_ms = st.speech_ms;
        s.segments = st.segments;
        s.files = st.files;
        s.bytes = st.bytes;
        s.marks = st.marks;
        s.file.clear();
    });
}

fn pause(
    sh: &Shared,
    pl: &mut Pipeline<Storage>,
    src: &mut Option<Box<dyn Source>>,
    reason: &str,
    msg: &str,
) {
    pl.discontinuity();
    *src = None; // closing the stream is what saves power
    pl.sink.event("paused", reason, now_ms());
    pl.sink.maybe_flush(true);
    sh.update(|s| {
        s.state = RecState::Paused;
        s.sub = "";
        s.speaking = false;
        s.reason = reason.into();
        s.warn = msg.into();
    });
}

fn resume(sh: &Shared, pl: &mut Pipeline<Storage>, from: String) {
    pl.sink.event("resumed", &from, now_ms());
    sh.update(|s| {
        s.state = RecState::Recording;
        s.reason.clear();
        s.warn.clear();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guards_pause_and_resume_on_mic_flag() {
        let dir = std::env::temp_dir().join(format!("recctl-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let flag = dir.join("mic");
        std::env::set_var("RECCTL_MIC_FLAG", &flag);
        std::env::set_var("RECCTL_MODDIR", dir.join("mod"));
        let mut cfg = Config::default();
        cfg.set("MIN_BATTERY", "0").unwrap();
        cfg.set("MAX_TEMP_C", "0").unwrap();
        cfg.set("MIN_FREE_MB", "0").unwrap();
        assert_eq!(check_guards(&cfg, &dir, Duration::ZERO, None), Guard::Ok);
        std::fs::write(&flag, "1").unwrap();
        assert!(matches!(
            check_guards(&cfg, &dir, Duration::ZERO, None),
            Guard::Pause("privacy", _)
        ));
        assert!(preflight(&cfg).is_err());
        std::fs::remove_file(&flag).unwrap();
        assert_eq!(
            check_guards(&cfg, &dir, Duration::ZERO, Some("privacy")),
            Guard::Resume
        );
        assert_eq!(
            check_guards(&cfg, &dir, Duration::ZERO, Some("user")),
            Guard::Ok
        );
        assert!(matches!(
            check_guards(&cfg, &dir, Duration::from_secs(13 * 3600), None),
            Guard::Stop("max_hours", _)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
