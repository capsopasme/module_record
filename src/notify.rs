//! State pushes, off the audio path: a single thread that (1) rewrites the description line of
//! module.prop so the KernelSU manager shows the state, and (2) sends Assistant an explicit
//! broadcast — same shape as ChgCtl's:
//!   cmd activity broadcast -n io.github.capsopasme.assistant/.record.RecordStateReceiver
//!       -a io.github.capsopasme.assistant.action.RECCTL_STATE --es status "key=value lines"
//! Pushes happen only on state changes; a burst collapses to the newest. `cmd` runs as a child
//! with a 3 s limit, so a stuck system_server can never block recording.

use crate::paths;
use crate::state::{RecState, Status};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub struct Note {
    pub kv: String,
    pub desc: String,
    pub broadcast: bool,
}

pub struct Notifier {
    tx: mpsc::Sender<Note>,
    moddir: PathBuf,
}

const BASE_DESC: &str =
    "低功耗人声录音：AAudio 批量采集 · TEN VAD · Opus 16 kHz，只存人声并附时间戳索引";

impl Notifier {
    pub fn spawn(moddir: PathBuf) -> Notifier {
        let (tx, rx) = mpsc::channel::<Note>();
        let dir = moddir.clone();
        let _ = std::thread::Builder::new()
            .name("notify".into())
            .spawn(move || {
                while let Ok(mut n) = rx.recv() {
                    while let Ok(newer) = rx.try_recv() {
                        n = newer;
                    }
                    deliver(&dir, &n);
                }
            });
        Notifier { tx, moddir }
    }

    pub fn send(&self, n: Note) {
        let _ = self.tx.send(n);
    }

    /// Synchronous delivery (daemon exit, when the thread may not get to run).
    pub fn send_now(&self, n: Note) {
        deliver(&self.moddir, &n);
    }
}

fn deliver(moddir: &Path, n: &Note) {
    set_description(moddir, &n.desc);
    if n.broadcast {
        broadcast(&n.kv);
    }
}

/// "call" → "通话", "voip:com.tencent.mm" → "网络通话 com.tencent.mm", "ime:x" → "语音输入 x".
pub fn mic_why_text(why: &str) -> String {
    match why.split_once(':') {
        _ if why == "call" => "通话".into(),
        Some(("voip", p)) => format!("网络通话 {p}"),
        Some(("ime", p)) if p.starts_with("io.github.capsopasme.assistant") => "助手听写".into(),
        Some(("ime", p)) => format!("语音输入 {p}"),
        _ => why.to_string(),
    }
}

/// One line for the KernelSU manager: the cut-off (when on), then the recorder.
pub fn describe(s: &Status) -> String {
    let rec = describe_rec(s);
    let mic = match s.mic.state {
        _ if !s.mic.shield => return rec,
        "closed" => "🛡 麦克风已断流".to_string(),
        "open" => format!("🎙 麦克风放行（{}）", mic_why_text(&s.mic.why)),
        "fail" => "⚠️ 麦克风断流未生效".to_string(),
        _ => "🛡 麦克风断流启动中".to_string(),
    };
    format!("{mic} · {rec}")
}

fn describe_rec(s: &Status) -> String {
    let reason = reason_text(&s.reason);
    match s.state {
        RecState::Recording if s.sub == "silenced" => {
            "⚠️ 录音中但输入被静音（通话/占用/断流）".to_string()
        }
        RecState::Recording if s.sub == "reconnecting" => "⚠️ 录音中·麦克风重连中".to_string(),
        RecState::Recording | RecState::Starting => {
            let t = crate::sys::local_time(s.started_ms / 1000);
            format!("🔴 录音中（{:02}:{:02} 开始）", t.hour, t.min)
        }
        RecState::Paused => format!("⏸ 已暂停：{reason}"),
        RecState::Idle if !s.reason.is_empty() && s.reason != "user" => {
            format!("⏹ 已停止：{reason}")
        }
        RecState::Idle => "⏹ 空闲".to_string(),
    }
}

pub fn reason_text(r: &str) -> &str {
    match r {
        "user" => "手动",
        "thermal" => "电池温度过高",
        "privacy" => "麦克风已断流",
        "battery" => "电量低",
        "storage" => "存储空间不足",
        "storage_error" => "写入失败",
        "max_hours" => "达到最长时长",
        "disabled" => "模块已停用",
        "open_error" => "无法打开麦克风",
        "error" => "内部错误",
        "quit" => "守护进程退出",
        "" => "",
        other => other,
    }
}

pub fn set_description(moddir: &Path, state: &str) {
    let prop = moddir.join("module.prop");
    let Ok(text) = std::fs::read_to_string(&prop) else {
        return;
    };
    let line = format!("description={state} | {BASE_DESC}");
    let mut out = String::with_capacity(text.len() + 64);
    let mut found = false;
    for l in text.lines() {
        if l.starts_with("description=") {
            if l == line {
                return;
            }
            out.push_str(&line);
            found = true;
        } else {
            out.push_str(l);
        }
        out.push('\n');
    }
    if !found {
        out.push_str(&line);
        out.push('\n');
    }
    let tmp = prop.with_extension("prop.tmp");
    if std::fs::write(&tmp, out).is_ok() {
        let _ = std::fs::rename(&tmp, &prop);
    }
}

fn broadcast(kv: &str) {
    let cmd = Path::new("/system/bin/cmd");
    if !cmd.exists() {
        return;
    }
    let child = Command::new(cmd)
        .args([
            "activity",
            "broadcast",
            "--user",
            "0",
            "-n",
            paths::NOTIFY_COMPONENT,
            "-a",
            paths::NOTIFY_ACTION,
        ])
        .args(["-f", "0x10000000", "--es", "status", kv])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return };
    let t = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if t.elapsed() < Duration::from_secs(3) => {
                std::thread::sleep(Duration::from_millis(50))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                crate::warn!("broadcast timed out");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_description_only() {
        let d = std::env::temp_dir().join(format!("recctl-prop-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("module.prop"),
            "id=recctl\nname=X\ndescription=old\nversion=v1\n",
        )
        .unwrap();
        set_description(&d, "⏹ 空闲");
        let t = std::fs::read_to_string(d.join("module.prop")).unwrap();
        assert_eq!(
            t,
            format!("id=recctl\nname=X\ndescription=⏹ 空闲 | {BASE_DESC}\nversion=v1\n")
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
