//! Fixed locations. Each can be overridden through an environment variable, which the host
//! integration tests use to run the daemon without root paths.

use std::path::PathBuf;

pub const MODID: &str = "recctl";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// key=value / JSON status protocol spoken by the CLI and the broadcast
pub const PROTO: u32 = 1;

/// Assistant (capsopasme/Assistant) receives state pushes with this component and action.
pub const NOTIFY_COMPONENT: &str = "io.github.capsopasme.assistant/.record.RecordStateReceiver";
pub const NOTIFY_ACTION: &str = "io.github.capsopasme.assistant.action.RECCTL_STATE";

fn env_path(key: &str, default: &str) -> PathBuf {
    match std::env::var_os(key) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from(default),
    }
}

pub fn moddir() -> PathBuf {
    env_path("RECCTL_MODDIR", "/data/adb/modules/recctl")
}
pub fn data_dir() -> PathBuf {
    env_path("RECCTL_DATA_DIR", "/data/adb/recctl")
}
/// tmpfs, root-only (0700): socket, lock, pid
pub fn run_dir() -> PathBuf {
    env_path("RECCTL_RUN_DIR", "/dev/recctl")
}
pub fn sock() -> PathBuf {
    run_dir().join("sock")
}
pub fn lock_file() -> PathBuf {
    run_dir().join("daemon.lock")
}
pub fn pid_file() -> PathBuf {
    run_dir().join("daemon.pid")
}
pub fn config_file() -> PathBuf {
    data_dir().join("config.conf")
}
pub fn log_file() -> PathBuf {
    data_dir().join("recctl.log")
}
/// Written by Assistant's PrivacyGuard while its microphone cut-off is on.
pub fn mic_flag() -> PathBuf {
    env_path("RECCTL_MIC_FLAG", "/data/adb/assistant/privacy/mic")
}

/// $MODDIR/lib/libten_vad.so next to the binary ($MODDIR/bin/recctl).
pub fn tenvad_lib() -> PathBuf {
    if let Some(p) = std::env::var_os("RECCTL_TENVAD") {
        return PathBuf::from(p);
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| moddir().join("bin").join(MODID));
    exe.parent()
        .and_then(|d| d.parent())
        .map(|d| d.join("lib").join("libten_vad.so"))
        .unwrap_or_else(|| moddir().join("lib/libten_vad.so"))
}

/// Test hook: feed this WAV (16 kHz mono s16) in real time instead of the microphone.
pub fn test_wav() -> Option<PathBuf> {
    std::env::var_os("RECCTL_TEST_WAV").map(PathBuf::from)
}
