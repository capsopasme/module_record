//! The framework bridge: a small Java program (bridge/MicBridge.java → $MODDIR/lib/micbridge.dex)
//! started with app_process as a child of the daemon, only while the cut-off is on.
//!
//! It is the only part that talks to system_server. It holds no policy and keeps no state:
//!   stdout (events)  ready sdk=N mode_cb=0|1 fgs_cb=0|1
//!                    st <mode> <muted 0|1> [uid,source,silenced,device,session,pkg]… [m:<uid>]…
//!                    locked 0|1 | locked err <msg>
//!                    log <text> | err <text>
//!   stdin (actions)  mute 0|1   lock 0|1   sync   quit
//! `st` is a full snapshot (audio mode, the HAL's real mute state, active recordings, and as
//! `m:<uid>` the uids holding a microphone-type foreground service), sent on every recording /
//! mode / foreground-service callback and after each action. The mute "lock" is an AppOps user
//! restriction on MUTE_MICROPHONE held by a binder token of the bridge: nobody else can unmute
//! while it is held, and it goes away by itself when the bridge process dies. When its stdin
//! closes (daemon gone) the bridge lifts the lock, unmutes and exits: every failure ends with the
//! microphone working, never stuck muted.

use super::policy::Rec;
use crate::paths;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

pub const MAIN_CLASS: &str = "io.github.capsopasme.recctl.MicBridge";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Ready(String),
    State {
        mode: i32,
        muted: bool,
        recs: Vec<Rec>,
        /// uids with a microphone-type foreground service
        mic_fgs: Vec<u32>,
    },
    Locked(Result<bool, String>),
    /// ack of "mute N": what the HAL reports right after it (`muted N H`, or `muted N err …`)
    Muted {
        on: bool,
        hal: Result<bool, String>,
    },
    Log(String),
    Err(String),
}

pub fn parse_line(line: &str) -> Option<Event> {
    let (head, rest) = line.split_once(' ').unwrap_or((line, ""));
    match head {
        "ready" => Some(Event::Ready(rest.to_string())),
        "st" => {
            let mut it = rest.split(' ').filter(|s| !s.is_empty());
            let mode = it.next()?.parse().ok()?;
            let muted = it.next()? == "1";
            let mut recs = Vec::new();
            let mut mic_fgs = Vec::new();
            for e in it {
                if let Some(u) = e.strip_prefix("m:") {
                    if let Ok(u) = u.parse::<u32>() {
                        mic_fgs.push(u);
                    }
                    continue;
                }
                let f: Vec<&str> = e.splitn(6, ',').collect();
                if f.len() < 5 {
                    continue;
                }
                let Ok(uid) = f[0].parse::<i64>() else {
                    continue;
                };
                if uid < 0 {
                    continue;
                }
                recs.push(Rec {
                    uid: uid as u32,
                    source: f[1].parse().unwrap_or(-1),
                    silenced: f[2] == "1",
                    device: f[3].parse().unwrap_or(0),
                    session: f[4].parse().unwrap_or(0),
                    pkg: f.get(5).copied().unwrap_or("").to_string(),
                });
            }
            Some(Event::State {
                mode,
                muted,
                recs,
                mic_fgs,
            })
        }
        "locked" => Some(Event::Locked(match rest {
            "1" => Ok(true),
            "0" => Ok(false),
            r => Err(r.strip_prefix("err ").unwrap_or(r).to_string()),
        })),
        "muted" => {
            let (on, hal) = rest.split_once(' ')?;
            Some(Event::Muted {
                on: on == "1",
                hal: match hal {
                    "1" => Ok(true),
                    "0" => Ok(false),
                    h => Err(h.strip_prefix("err ").unwrap_or(h).to_string()),
                },
            })
        }
        "log" => Some(Event::Log(rest.to_string())),
        "err" => Some(Event::Err(rest.to_string())),
        _ => None,
    }
}

/// Environment app_process needs. KernelSU starts service.sh with init's environment, but a
/// daemon restarted from an app's `su` may lack it: then it comes from the file init itself
/// loads (derive_classpath, Android 12+).
fn java_env(cmd: &mut Command) {
    let have = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    for (k, v) in [
        ("ANDROID_ROOT", "/system"),
        ("ANDROID_DATA", "/data"),
        ("ANDROID_ART_ROOT", "/apex/com.android.art"),
        ("ANDROID_I18N_ROOT", "/apex/com.android.i18n"),
        ("ANDROID_TZDATA_ROOT", "/apex/com.android.tzdata"),
    ] {
        if !have(k) {
            cmd.env(k, v);
        }
    }
    if !have("BOOTCLASSPATH") {
        let text = std::fs::read_to_string("/data/system/environ/classpath").unwrap_or_default();
        for l in text.lines() {
            let mut f = l.split_whitespace();
            if let (Some("export"), Some(k), Some(v)) = (f.next(), f.next(), f.next()) {
                if !have(k) {
                    cmd.env(k, v);
                }
            }
        }
    }
}

/// The command that runs the bridge with `args`: app_process, or RECCTL_BRIDGE_CMD (tests).
pub fn command(args: &[&str]) -> Result<Command, String> {
    if let Some(fake) = std::env::var_os("RECCTL_BRIDGE_CMD").filter(|v| !v.is_empty()) {
        let mut c = Command::new(fake);
        c.args(args);
        crate::sys::ignore_sigpipe_on_exec(&mut c);
        return Ok(c);
    }
    let dex = paths::bridge_dex();
    if !dex.exists() {
        return Err(format!("缺少 {}", dex.display()));
    }
    let app_process = ["/system/bin/app_process64", "/system/bin/app_process"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
        .ok_or("没有 app_process")?;
    let mut c = Command::new(app_process);
    java_env(&mut c);
    crate::sys::ignore_sigpipe_on_exec(&mut c);
    c.env("CLASSPATH", &dex)
        .arg("/system/bin")
        .arg("--nice-name=recctl_mic")
        .arg(MAIN_CLASS)
        .args(args);
    Ok(c)
}

pub struct Bridge {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    buf: Vec<u8>,
    pub started: Instant,
    pub ready: bool,
}

impl Bridge {
    pub fn spawn() -> Result<Bridge, String> {
        let mut c = command(&["serve"])?;
        let err = std::fs::File::create(paths::data_dir().join("micbridge.err"))
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        let mut child = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(err)
            .spawn()
            .map_err(|e| format!("启动 app_process 失败：{e}"))?;
        // same standing as the daemon: the LMK must not pick it before ordinary apps
        let _ = std::fs::write(format!("/proc/{}/oom_score_adj", child.id()), "-300");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or("no stdout")?;
        Ok(Bridge {
            child,
            stdin,
            stdout,
            buf: Vec::with_capacity(4096),
            started: Instant::now(),
            ready: false,
        })
    }

    pub fn fd(&self) -> RawFd {
        self.stdout.as_raw_fd()
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn send(&mut self, line: &str) -> io::Result<()> {
        let s = self
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        s.write_all(line.as_bytes())?;
        s.write_all(b"\n")?;
        s.flush()
    }

    /// After poll() said readable: one read, complete lines out. Ok(false) = EOF (exited).
    pub fn read_lines(&mut self, out: &mut Vec<String>) -> io::Result<bool> {
        let mut tmp = [0u8; 4096];
        let n = match self.stdout.read(&mut tmp) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(true),
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Ok(false);
        }
        self.buf.extend_from_slice(&tmp[..n]);
        while let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            out.push(
                String::from_utf8_lossy(&line[..line.len() - 1])
                    .trim_end()
                    .to_string(),
            );
        }
        if self.buf.len() > 256 * 1024 {
            self.buf.clear(); // runaway line: drop it rather than grow
        }
        Ok(true)
    }

    /// Closes stdin (the bridge lifts the lock, unmutes, exits) and reaps it; kills after `grace`.
    /// Returns true if it exited by itself.
    pub fn stop(mut self, grace: Duration) -> bool {
        self.stdin.take();
        let t = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) if t.elapsed() < grace => std::thread::sleep(Duration::from_millis(20)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return false;
                }
            }
        }
    }

    /// Reaps a bridge whose stdout reached EOF. Exit status for the log.
    pub fn reap(mut self) -> String {
        self.stdin.take();
        let t = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(s)) => return s.to_string(),
                Ok(None) if t.elapsed() < Duration::from_secs(2) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return "killed (no exit after EOF)".into();
                }
            }
        }
    }
}

/// Diagnostics (`recctl mic probe`): the bridge's view of mode, mute and recordings, once.
pub fn probe() -> Result<String, String> {
    let o = command(&["probe"])?
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
    if !o.status.success() {
        s.push_str(&String::from_utf8_lossy(&o.stderr));
        return Err(s);
    }
    Ok(s)
}

/// One-shot: a fresh bridge process that only unmutes (after the bridge failed for good, so the
/// microphone is certainly not left muted). Blocking, at most `limit`.
pub fn unmute_once(limit: Duration) -> Result<String, String> {
    let mut c = command(&["unmute"])?;
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let t = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if t.elapsed() < limit => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("超时".into());
            }
        }
    }
    let o = child.wait_with_output().map_err(|e| e.to_string())?;
    let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if o.status.success() {
        Ok(s)
    } else {
        Err(if s.is_empty() {
            o.status.to_string()
        } else {
            s
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events() {
        assert_eq!(
            parse_line("ready sdk=36 mode_cb=1"),
            Some(Event::Ready("sdk=36 mode_cb=1".into()))
        );
        match parse_line(
            "st 3 1 10123,7,0,7,425,com.tencent.mm 0,6,0,15,9,- -1,1,0,0,0,x bad m:10123 m:x",
        )
        .unwrap()
        {
            Event::State {
                mode,
                muted,
                recs,
                mic_fgs,
            } => {
                assert_eq!(mic_fgs, vec![10123]);
                assert_eq!(mode, 3);
                assert!(muted);
                assert_eq!(recs.len(), 2);
                assert_eq!(recs[0].uid, 10123);
                assert_eq!(recs[0].source, 7);
                assert_eq!(recs[0].device, 7);
                assert_eq!(recs[0].pkg, "com.tencent.mm");
                assert_eq!(recs[1].uid, 0);
            }
            e => panic!("{e:?}"),
        }
        assert_eq!(
            parse_line("st 0 0"),
            Some(Event::State {
                mode: 0,
                muted: false,
                recs: vec![],
                mic_fgs: vec![]
            })
        );
        assert_eq!(parse_line("locked 1"), Some(Event::Locked(Ok(true))));
        assert_eq!(
            parse_line("locked err SecurityException"),
            Some(Event::Locked(Err("SecurityException".into())))
        );
        assert_eq!(
            parse_line("muted 1 1"),
            Some(Event::Muted {
                on: true,
                hal: Ok(true)
            })
        );
        assert_eq!(
            parse_line("muted 0 err DeadObjectException"),
            Some(Event::Muted {
                on: false,
                hal: Err("DeadObjectException".into())
            })
        );
        assert_eq!(parse_line("st x"), None);
        assert_eq!(parse_line("garbage"), None);
    }
}
