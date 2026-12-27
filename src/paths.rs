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
/// Settings revision reached (see config::REVISION); absent before 1.1.3
pub fn config_rev() -> PathBuf {
    data_dir().join("config.rev")
}
pub fn log_file() -> PathBuf {
    data_dir().join("recctl.log")
}
/// Present while the microphone cut-off is on (`recctl mic on`). Read at daemon start, and by the
/// recorder's guards (PAUSE_ON_MIC_BLOCK).
pub fn mic_flag() -> PathBuf {
    env_path("RECCTL_MIC_FLAG", "/data/adb/recctl/mic_shield")
}
/// Where Assistant kept the flag before recctl owned the cut-off (taken over once).
pub fn mic_legacy_flag() -> PathBuf {
    env_path("RECCTL_MIC_LEGACY", "/data/adb/assistant/privacy/mic")
}

/// The framework bridge, $MODDIR/lib/micbridge.dex next to the binary.
pub fn bridge_dex() -> PathBuf {
    if let Some(p) = std::env::var_os("RECCTL_BRIDGE_DEX") {
        return PathBuf::from(p);
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| moddir().join("bin").join(MODID));
    exe.parent()
        .and_then(|d| d.parent())
        .map(|d| d.join("lib").join("micbridge.dex"))
        .unwrap_or_else(|| moddir().join("lib/micbridge.dex"))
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
