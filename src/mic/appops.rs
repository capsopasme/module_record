//! Per-package AppOps (`cmd appops`) for the two cases the system microphone mute cannot reach:
//!
//!   deny — MIC_DENY_APPS (voice wake-up): audio captured after a hotword comes from the
//!          sound-trigger session and skips the HAL's mute, so these apps get RECORD_AUDIO /
//!          RECORD_AUDIO_HOTWORD = ignore for as long as the cut-off is on.
//!   usb  — a capture on a USB microphone goes through the USB audio HAL, which has no mute: while
//!          closed, the app recording from it gets RECORD_AUDIO = ignore (AudioFlinger then feeds it
//!          silence) until the window opens or the cut-off is lifted.
//!
//! The package mode before the change is written to a snapshot file first (fsync), so every change
//! is undone exactly — also after a crash or a reboot (`recctl mic off`, or the daemon at start
//! when the cut-off is no longer on). Only package modes are touched, never uid modes (those belong
//! to the permission controller). Runs on its own thread: `cmd` takes ~50 ms and must never hold up
//! the gate (a call has to be let through at once).

use crate::paths;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const DENY_OPS: &[&str] = &["RECORD_AUDIO", "RECORD_AUDIO_HOTWORD"];

pub enum Job {
    /// apply "deny" to these packages (all users that have them); restore deny entries of
    /// packages no longer listed
    Deny(Vec<String>),
    /// silence one package in one user (USB capture while closed)
    Usb {
        user: u32,
        pkg: String,
    },
    Restore(&'static str),
    RestoreAll,
}

pub struct AppOps {
    tx: mpsc::Sender<Job>,
}

impl AppOps {
    pub fn spawn() -> AppOps {
        let (tx, rx) = mpsc::channel::<Job>();
        let _ = std::thread::Builder::new()
            .name("mic-appops".into())
            .spawn(move || {
                while let Ok(j) = rx.recv() {
                    run(j);
                }
            });
        AppOps { tx }
    }

    pub fn send(&self, j: Job) {
        let _ = self.tx.send(j);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub tag: String,
    pub user: u32,
    pub pkg: String,
    pub op: String,
    pub mode: String,
}

pub fn parse_snapshot(text: &str) -> Vec<Entry> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() != 5 {
                return None;
            }
            Some(Entry {
                tag: f[0].into(),
                user: f[1].parse().ok()?,
                pkg: f[2].into(),
                op: f[3].into(),
                mode: f[4].into(),
            })
        })
        .collect()
}

fn snapshot_path() -> PathBuf {
    paths::data_dir().join("mic_appops")
}

fn read_snapshot() -> Vec<Entry> {
    parse_snapshot(&std::fs::read_to_string(snapshot_path()).unwrap_or_default())
}

fn write_snapshot(list: &[Entry]) {
    let p = snapshot_path();
    if list.is_empty() {
        let _ = std::fs::remove_file(&p);
        return;
    }
    let text: String = list
        .iter()
        .map(|e| format!("{} {} {} {} {}\n", e.tag, e.user, e.pkg, e.op, e.mode))
        .collect();
    let tmp = p.with_extension("tmp");
    let ok = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &p)
    })();
    if let Err(e) = ok {
        crate::warn!("mic: cannot write {}: {e}", p.display());
    }
}

/// Does the snapshot hold anything (something to restore)?
pub fn pending() -> bool {
    !read_snapshot().is_empty()
}

/// Package mode from `cmd appops get --user U PKG OP`. None: unknown op / package / no cmd.
pub fn parse_mode(out: &str, op: &str) -> Option<String> {
    if out.contains("Unknown operation") || out.contains("Unknown package") {
        return None;
    }
    let prefix = format!("{op}: ");
    for l in out.lines() {
        let l = l.trim();
        if let Some(rest) = l.strip_prefix(&prefix) {
            let m: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect();
            if !m.is_empty() {
                return Some(m);
            }
        }
    }
    // "No operations." or only a "Uid mode:" line: the package mode is the op's default
    Some("allow".into())
}

fn cmd_bin() -> Option<&'static Path> {
    let p = Path::new("/system/bin/cmd");
    p.exists().then_some(p)
}

/// Runs `cmd appops …` with a 5 s limit. Some(stdout+stderr) when it ran.
fn appops(args: &[&str]) -> Option<(bool, String)> {
    let bin = cmd_bin()?;
    let mut child = Command::new(bin)
        .arg("appops")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let t = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if t.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                crate::warn!("mic: cmd appops {} timed out", args.join(" "));
                return None;
            }
        }
    }
    let o = child.wait_with_output().ok()?;
    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&o.stderr));
    Some((o.status.success(), s))
}

fn get_mode(user: u32, pkg: &str, op: &str) -> Option<String> {
    let u = user.to_string();
    let (_, out) = appops(&["get", "--user", &u, pkg, op])?;
    parse_mode(&out, op)
}

fn set_mode(user: u32, pkg: &str, op: &str, mode: &str) -> bool {
    let u = user.to_string();
    match appops(&["set", "--user", &u, pkg, op, mode]) {
        Some((true, _)) => true,
        Some((false, out)) => {
            crate::warn!(
                "mic: appops set {pkg}@{user} {op} {mode}: {}",
                out.trim().lines().next().unwrap_or("")
            );
            false
        }
        None => false,
    }
}

/// Snapshot (once) then set ignore. The original mode stays in the snapshot until restored.
fn silence(list: &mut Vec<Entry>, tag: &str, user: u32, pkg: &str, op: &str) {
    let known = list
        .iter()
        .any(|e| e.user == user && e.pkg == pkg && e.op == op);
    if !known {
        let Some(mode) = get_mode(user, pkg, op) else {
            return; // op not on this build, or no such package
        };
        if mode == "ignore" || mode == "deny" {
            return; // already off: nothing to do, nothing to restore
        }
        list.push(Entry {
            tag: tag.into(),
            user,
            pkg: pkg.into(),
            op: op.into(),
            mode,
        });
        write_snapshot(list);
    }
    if set_mode(user, pkg, op, "ignore") {
        crate::info!("mic: {pkg}@{user} {op} → ignore ({tag})");
    }
}

fn restore_where(list: &mut Vec<Entry>, keep: impl Fn(&Entry) -> bool) {
    let mut left = Vec::new();
    for e in list.drain(..) {
        if keep(&e) {
            left.push(e);
            continue;
        }
        if set_mode(e.user, &e.pkg, &e.op, &e.mode) || cmd_bin().is_none() {
            crate::info!("mic: {}@{} {} → {} (restored)", e.pkg, e.user, e.op, e.mode);
        } else {
            left.push(e); // keep it, retried at the next restore
        }
    }
    *list = left;
    write_snapshot(list);
}

fn run(j: Job) {
    let mut list = read_snapshot();
    match j {
        Job::Deny(pkgs) => {
            restore_where(&mut list, |e| e.tag != "deny" || pkgs.contains(&e.pkg));
            for p in &pkgs {
                for u in super::pkgs::users_with(p) {
                    for op in DENY_OPS {
                        silence(&mut list, "deny", u, p, op);
                    }
                }
            }
        }
        Job::Usb { user, pkg } => silence(&mut list, "usb", user, &pkg, "RECORD_AUDIO"),
        Job::Restore(tag) => restore_where(&mut list, |e| e.tag != tag),
        Job::RestoreAll => restore_where(&mut list, |_| false),
    }
}

/// Synchronous restore of everything (CLI `mic restore-appops`, uninstall).
pub fn restore_all_now() -> usize {
    let mut list = read_snapshot();
    let n = list.len();
    restore_where(&mut list, |_| false);
    n - list.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_mode_parsing() {
        assert_eq!(
            parse_mode(
                "Uid mode: RECORD_AUDIO: foreground\nRECORD_AUDIO: allow; time=+1d2h ago; duration=+5s\n",
                "RECORD_AUDIO"
            )
            .as_deref(),
            Some("allow")
        );
        assert_eq!(
            parse_mode("RECORD_AUDIO: ignore\n", "RECORD_AUDIO").as_deref(),
            Some("ignore")
        );
        assert_eq!(
            parse_mode("No operations.\n", "RECORD_AUDIO_HOTWORD").as_deref(),
            Some("allow")
        );
        assert_eq!(
            parse_mode("Uid mode: RECORD_AUDIO: foreground\n", "RECORD_AUDIO").as_deref(),
            Some("allow")
        );
        assert_eq!(
            parse_mode(
                "Error: Unknown operation string: RECEIVE_AMBIENT_TRIGGER_AUDIO",
                "RECEIVE_AMBIENT_TRIGGER_AUDIO"
            ),
            None
        );
        // RECORD_AUDIO must not match RECORD_AUDIO_HOTWORD's line
        assert_eq!(
            parse_mode("RECORD_AUDIO_HOTWORD: ignore\n", "RECORD_AUDIO").as_deref(),
            Some("allow")
        );
    }

    #[test]
    fn snapshot_roundtrip() {
        let t = "deny 0 com.miui.voicetrigger RECORD_AUDIO allow\nusb 10 x.y RECORD_AUDIO foreground\nbad\n";
        let l = parse_snapshot(t);
        assert_eq!(l.len(), 2);
        assert_eq!(l[1].user, 10);
        assert_eq!(l[1].mode, "foreground");
    }
}
