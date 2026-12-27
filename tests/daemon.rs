//! End-to-end: real daemon process, real socket, real CLI, a WAV played 10× faster than real
//! time instead of the microphone (RECCTL_TEST_WAV), energy VAD (no external library).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_recctl");

struct Env {
    root: PathBuf,
}

impl Env {
    fn new(name: &str) -> Env {
        let root = std::env::temp_dir().join(format!("recctl-it-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("mod")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(
            root.join("mod/module.prop"),
            "id=recctl\nname=RecCtl\ndescription=x\n",
        )
        .unwrap();
        write_wav(&root.join("in.wav"));
        write_fake_bridge(&root);
        let out = root.join("out");
        std::fs::write(
            root.join("data/config.conf"),
            format!(
                "VAD=energy\nBUFFER_MS=8000\nWAKE_MS=100\nNOTIFY=0\nCPU=all\nNICE=0\nMIN_BATTERY=0\nMAX_TEMP_C=0\nMIN_FREE_MB=0\nOUT_DIR={}\n",
                out.display()
            ),
        )
        .unwrap();
        Env { root }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(EXE);
        c.args(args)
            .env("RECCTL_MODDIR", self.root.join("mod"))
            .env("RECCTL_DATA_DIR", self.root.join("data"))
            .env("RECCTL_RUN_DIR", self.root.join("run"))
            .env("RECCTL_MIC_FLAG", self.root.join("micflag"))
            .env("RECCTL_MIC_LEGACY", self.root.join("legacy-mic"))
            .env("RECCTL_BRIDGE_CMD", self.root.join("fakebridge.py"))
            .env("RECCTL_PACKAGES_LIST", self.root.join("packages.list"))
            .env("RECCTL_USER_DE", self.root.join("user_de"))
            .env("RECCTL_SND_DIR", self.root.join("nosnd"))
            .env("RECCTL_TENVAD", self.root.join("none.so"))
            .env("RECCTL_TEST_WAV", self.root.join("in.wav"))
            .env("RECCTL_TEST_SPEED", "10");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(
            o.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn kv(&self, key: &str) -> String {
        let s = String::from_utf8_lossy(&self.run(&["status", "--kv"]).stdout).into_owned();
        s.lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .unwrap_or("")
            .to_string()
    }

    #[allow(clippy::zombie_processes)] // callers wait() after `quit`
    fn daemon(&self) -> Child {
        let child = self
            .cmd(&["daemon", "--foreground"])
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(5) {
            if self.run(&["ping"]).status.success() {
                return child;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("daemon did not come up");
    }

    /// module.prop is rewritten by the notifier thread, asynchronously.
    fn wait_prop(&self, needle: &str) {
        let t = Instant::now();
        loop {
            let p = std::fs::read_to_string(self.root.join("mod/module.prop")).unwrap_or_default();
            if p.contains(needle) {
                return;
            }
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "module.prop never showed {needle:?}: {p}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn files(&self, ext: &str) -> Vec<PathBuf> {
        let mut v = Vec::new();
        let out = self.root.join("out");
        for d in std::fs::read_dir(&out).into_iter().flatten().flatten() {
            if d.path().is_dir() {
                for f in std::fs::read_dir(d.path()).unwrap().flatten() {
                    if f.path().to_string_lossy().ends_with(ext) {
                        v.push(f.path());
                    }
                }
            }
        }
        v.sort();
        v
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // a failed assertion must not leave a daemon (and its bridge) running
        if let Ok(pid) = std::fs::read_to_string(self.root.join("run/daemon.pid")) {
            let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// 60 s: alternating 3 s of -60 dBFS noise and 2 s of loud voiced-like sound.
fn write_wav(p: &Path) {
    let mut s: Vec<i16> = Vec::new();
    let mut seed = 1u32;
    let mut rnd = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 16) as f32 / 32768.0 - 1.0
    };
    for block in 0..12 {
        for i in 0..48_000 {
            let _ = i;
            s.push((rnd() * 30.0) as i16);
        }
        for i in 0..32_000 {
            let t = i as f32 / 16_000.0;
            let f0 = 140.0 + 20.0 * (t * 3.0 + block as f32).sin();
            let v = (0..8)
                .map(|h| {
                    (2.0 * std::f32::consts::PI * f0 * (h + 1) as f32 * t).sin() / (h + 1) as f32
                })
                .sum::<f32>();
            s.push((v * 4000.0 + rnd() * 300.0) as i16);
        }
    }
    let mut b = Vec::new();
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + s.len() as u32 * 2).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&16_000u32.to_le_bytes());
    b.extend_from_slice(&32_000u32.to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&(s.len() as u32 * 2).to_le_bytes());
    for x in s {
        b.extend_from_slice(&x.to_le_bytes());
    }
    std::fs::write(p, b).unwrap();
}

#[test]
fn full_session() {
    let e = Env::new("session");
    // CLI without daemon
    assert_eq!(e.run(&["status"]).status.code(), Some(3));
    assert_eq!(e.ok(&["get", "vad"]).trim(), "energy");

    let mut d = e.daemon();
    assert_eq!(e.kv("state"), "idle");
    e.wait_prop("description=⏹ 空闲");

    // privacy flag blocks a start
    std::fs::write(e.root.join("micflag"), "1").unwrap();
    let o = e.run(&["start"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("断流"));
    std::fs::remove_file(e.root.join("micflag")).unwrap();

    let s = e.ok(&["start"]);
    assert!(s.contains("录音中"), "{s}");
    assert_eq!(e.kv("state"), "recording");
    std::thread::sleep(Duration::from_millis(1500)); // 15 s of audio
    e.ok(&["mark", "会议开始"]);
    assert!(e.ok(&["pause"]).contains("已暂停"));
    assert_eq!(e.kv("reason"), "user");
    assert!(e.ok(&["start"]).contains("录音中")); // start while paused = resume
    std::thread::sleep(Duration::from_millis(1500));

    // Assistant turns the microphone cut-off on, then off again
    std::fs::write(e.root.join("micflag"), "1").unwrap();
    e.ok(&["recheck"]);
    assert_eq!(e.kv("state"), "paused");
    assert_eq!(e.kv("reason"), "privacy");
    e.wait_prop("麦克风已断流");
    assert_eq!(e.run(&["resume"]).status.code(), Some(1));
    std::fs::remove_file(e.root.join("micflag")).unwrap();
    e.ok(&["recheck"]);
    assert_eq!(e.kv("state"), "recording");
    std::thread::sleep(Duration::from_millis(500));

    // live config change
    assert!(e.ok(&["set", "MAX_HOURS", "2"]).contains("MAX_HOURS=2"));
    assert!(e
        .ok(&["set", "BITRATE_KBPS", "24"])
        .contains("下次开始录音时生效"));
    assert_eq!(e.run(&["set", "VAD", "bogus"]).status.code(), Some(1));
    assert!(std::fs::read_to_string(e.root.join("data/config.conf"))
        .unwrap()
        .contains("MAX_HOURS=2"));

    let s = e.ok(&["stop"]);
    assert!(s.contains("空闲"), "{s}");
    assert_eq!(e.kv("state"), "idle");
    assert!(e.files(".part").is_empty());
    let opus = e.files(".opus");
    assert_eq!(opus.len(), 1, "{opus:?}");
    let jsonl = std::fs::read_to_string(opus[0].with_extension("jsonl")).unwrap();
    let speech = jsonl
        .lines()
        .filter(|l| l.contains("\"type\":\"speech\""))
        .count();
    assert!(speech >= 4, "{jsonl}");
    assert!(jsonl.contains("\"note\":\"会议开始\""), "{jsonl}");
    assert!(
        jsonl.contains("\"kind\":\"paused\"") && jsonl.contains("\"kind\":\"resumed\""),
        "{jsonl}"
    );
    assert!(jsonl.contains("\"detail\":\"privacy\""), "{jsonl}");
    assert!(jsonl.lines().last().unwrap().contains("\"type\":\"end\""));
    assert!(e.root.join("out/.nomedia").exists());
    assert!(e.ok(&["list"]).contains(".opus"));

    // toggle twice
    assert!(e.ok(&["toggle"]).contains("录音中"));
    std::thread::sleep(Duration::from_millis(600));
    assert!(e.ok(&["toggle"]).contains("空闲"));

    // quit
    e.ok(&["quit"]);
    let t = Instant::now();
    while d.try_wait().unwrap().is_none() {
        assert!(t.elapsed() < Duration::from_secs(5), "daemon did not exit");
        std::thread::sleep(Duration::from_millis(50));
    }
    e.wait_prop("守护进程未运行");
    assert_eq!(e.run(&["status"]).status.code(), Some(3));
}

#[test]
fn sigterm_finalizes_and_cli_respawns_daemon() {
    let e = Env::new("sigterm");
    // `start` brings up a daemon by itself when none runs
    assert!(e.ok(&["start"]).contains("录音中"));
    std::thread::sleep(Duration::from_millis(1200));
    let pid = std::fs::read_to_string(e.root.join("run/daemon.pid"))
        .unwrap()
        .trim()
        .to_string();
    assert!(Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap()
        .success());
    let t = Instant::now();
    while e.root.join("run/daemon.pid").exists() {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "daemon did not exit on SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(e.files(".part").is_empty());
    let opus = e.files(".opus");
    assert_eq!(opus.len(), 1);
    let jsonl = std::fs::read_to_string(opus[0].with_extension("jsonl")).unwrap();
    assert!(
        jsonl.lines().last().unwrap().contains("\"type\":\"end\""),
        "{jsonl}"
    );
    // a second daemon refuses to run while one holds the lock
    let mut d = e.daemon();
    let o = e.run(&["daemon", "--foreground"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("已在运行"));
    // restart replaces the running daemon
    assert!(e.ok(&["restart"]).contains("已重启"));
    let _ = d.wait();
    assert_eq!(e.kv("state"), "idle");
    e.ok(&["quit"]);
}

/// Stands in for the Java bridge: speaks the same line protocol, logs every action it receives
/// to bridge.log, and takes scripted framework changes (audio mode, recordings, crash) from the
/// FIFO bridge.ctl.
fn write_fake_bridge(root: &Path) {
    let script = format!(
        r#"#!/usr/bin/env python3
import os, select, sys
root = {root:?}
log = open(os.path.join(root, "bridge.log"), "a", buffering=1)
fifo = os.path.join(root, "bridge.ctl")
if not os.path.exists(fifo):
    os.mkfifo(fifo)
rfd = os.open(fifo, os.O_RDONLY | os.O_NONBLOCK)
keep = os.open(fifo, os.O_WRONLY)
mode, muted, recs = 0, 0, ""
def st():
    print("st %d %d %s" % (mode, muted, recs), flush=True)
log.write("START\n")
print("ready sdk=0 mode_cb=1", flush=True)
st()
def command(line):
    global muted
    log.write(line + "\n")
    if line in ("mute 1", "mute 0"):
        muted = int(line[-1])
        print("muted %s %d" % (line[-1], muted), flush=True)
        st()
    elif line.startswith("lock "):
        print("locked " + line[-1], flush=True)
    elif line == "sync":
        st()
buf = b""
inbuf = b""
while True:
    r, _, _ = select.select([0, rfd], [], [])
    if 0 in r:
        data = os.read(0, 4096)
        if not data:
            log.write("EOF\n")
            sys.exit(0)
        inbuf += data
        while b"\n" in inbuf:
            l, inbuf = inbuf.split(b"\n", 1)
            command(l.decode().strip())
    if rfd in r:
        buf += os.read(rfd, 4096)
        while b"\n" in buf:
            l, buf = buf.split(b"\n", 1)
            l = l.decode().strip()
            if l == "die":
                log.write("DIE\n")
                os._exit(1)
            k, _, v = l.partition(" ")
            if k == "mode":
                mode = int(v)
            elif k == "recs":
                recs = v
            st()
"#,
        root = root.to_string_lossy()
    );
    let p = root.join("fakebridge.py");
    std::fs::write(&p, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        root.join("packages.list"),
        "com.tencent.mm 10123 0 /data/user/0/com.tencent.mm default 3002 0 1\n\
         io.github.capsopasme.audioinput 10321 0 /data/user/0/x default 3002 0 1\n\
         io.github.capsopasme.assistant 10888 0 /data/user/0/z default 3002 0 1\n\
         com.example.spy 10500 0 /data/user/0/y default 3002 0 1\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("user_de/0")).unwrap();
}

impl Env {
    fn ctl(&self, line: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(self.root.join("bridge.ctl"))
            .unwrap();
        writeln!(f, "{line}").unwrap();
    }

    fn bridge_log(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("bridge.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    /// The bridge log ends with `tail` (the bridge writes asynchronously to our reads).
    fn wait_log_tail(&self, tail: &[&str]) {
        let t = Instant::now();
        loop {
            let log = self.bridge_log();
            if log.len() >= tail.len() && log[log.len() - tail.len()..] == *tail {
                return;
            }
            assert!(
                t.elapsed() < Duration::from_secs(8),
                "bridge log does not end with {tail:?}: {log:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_kv(&self, key: &str, want: &str) {
        let t = Instant::now();
        loop {
            let v = self.kv(key);
            if v == want {
                return;
            }
            assert!(
                t.elapsed() < Duration::from_secs(8),
                "{key}={v:?}, expected {want:?}; bridge log: {:?}",
                self.bridge_log()
            );
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}

#[test]
fn mic_gate_follows_calls() {
    let e = Env::new("micgate");
    let mut d = e.daemon();
    assert_eq!(e.kv("mic"), "off");
    assert_eq!(e.kv("mic_proto"), "1");

    // on: returns once the (fake) HAL reports muted
    let s = e.ok(&["mic", "on", "--kv"]);
    assert!(s.contains("mic=closed"), "{s}");
    assert!(e.root.join("micflag").exists());
    e.wait_log_tail(&["START", "mute 1", "lock 1"]);
    e.wait_prop("麦克风已断流");

    // a phone call opens it (unlock first, then unmute); hanging up closes it at once
    e.ctl("mode 1");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(e.kv("mic"), "closed"); // ringing stays closed
    e.ctl("mode 2");
    e.wait_kv("mic", "open");
    assert_eq!(e.kv("mic_why"), "call");
    e.wait_log_tail(&["lock 0", "mute 0"]);
    e.ctl("mode 0");
    e.wait_kv("mic", "closed");

    // WeChat voice message (NORMAL mode) stays closed and is counted; a WeChat call opens
    e.ctl("recs 10123,1,0,15,7,com.tencent.mm");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.kv("mic"), "closed");
    assert_eq!(e.kv("mic_blocked_n"), "1");
    e.ctl("mode 3");
    e.ctl("recs 10123,7,0,7,8,com.tencent.mm");
    e.wait_kv("mic", "open");
    assert_eq!(e.kv("mic_why"), "voip:com.tencent.mm");
    e.ctl("mode 0");
    e.ctl("recs ");
    e.wait_kv("mic", "closed");

    // WeChat dialing: communication mode + its microphone foreground service, no recorder yet →
    // open (it checks the mute before the other side answers); another app's service does not
    // count; hanging up closes
    e.ctl("recs m:10500");
    e.ctl("mode 3");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.kv("mic"), "closed");
    e.ctl("recs m:10500 m:10123");
    e.wait_kv("mic", "open");
    assert_eq!(e.kv("mic_why"), "voip:com.tencent.mm");
    e.ctl("recs ");
    e.ctl("mode 0");
    e.wait_kv("mic", "closed");
    // WeChat reinstalled while the cut-off is on (e.g. the Play build over the domestic one):
    // new uid, picked up from packages.list without toggling the cut-off
    std::fs::write(
        e.root.join("packages.list"),
        "com.tencent.mm 10777 0 /data/user/0/com.tencent.mm default 3002 0 1\n\
         io.github.capsopasme.audioinput 10321 0 /data/user/0/x default 3002 0 1\n\
         com.example.spy 10500 0 /data/user/0/y default 3002 0 1\n",
    )
    .unwrap();
    e.ctl("mode 3");
    e.ctl("recs m:10777");
    e.wait_kv("mic", "open");
    assert_eq!(e.kv("mic_why"), "voip:com.tencent.mm");
    e.ctl("recs ");
    e.ctl("mode 0");
    e.wait_kv("mic", "closed");
    // a communication-mode episode that never opened leaves one line in the log
    e.ctl("mode 3");
    std::thread::sleep(Duration::from_millis(200));
    e.ctl("mode 0");
    let t = Instant::now();
    while !e.ok(&["log", "5"]).contains("no allowed call app") {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "{}",
            e.ok(&["log", "10"])
        );
        std::thread::sleep(Duration::from_millis(30));
    }

    // another app recording while closed: re-muted, counted
    let before = e.bridge_log().len();
    e.ctl("recs 10500,1,0,15,9,com.example.spy");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.kv("mic"), "closed");
    assert_eq!(e.kv("mic_blocked_n"), "2");
    let t = Instant::now();
    while !e.bridge_log()[before..].contains(&"mute 1".to_string()) {
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", e.bridge_log());
        std::thread::sleep(Duration::from_millis(20));
    }

    // the voice input method gets a window while it records
    e.ctl("recs 10321,6,0,15,10,io.github.capsopasme.audioinput");
    e.wait_kv("mic", "open");
    assert_eq!(e.kv("mic_why"), "ime:io.github.capsopasme.audioinput");
    e.ctl("recs ");
    e.wait_kv("mic", "closed"); // after the 1 s hold

    // bridge crash: restarted and closed again; nothing else to do
    e.ctl("die");
    std::thread::sleep(Duration::from_millis(300));
    e.wait_kv("mic", "closed");
    assert_eq!(e.bridge_log().iter().filter(|l| *l == "START").count(), 2);

    // off: unlock, unmute, the bridge sees EOF; flag gone
    let s = e.ok(&["mic", "off", "--kv"]);
    assert!(s.contains("mic=off"), "{s}");
    assert!(!e.root.join("micflag").exists());
    e.wait_log_tail(&["lock 0", "mute 0", "EOF"]);

    // on survives a daemon restart (flag), and daemon exit releases the microphone
    e.ok(&["mic", "on"]);
    e.ok(&["quit"]);
    let t = Instant::now();
    while d.try_wait().unwrap().is_none() {
        assert!(t.elapsed() < Duration::from_secs(10), "daemon did not exit");
        std::thread::sleep(Duration::from_millis(50));
    }
    e.wait_log_tail(&["EOF"]);
    assert!(e.root.join("micflag").exists());
    let mut d = e.daemon();
    e.wait_kv("mic", "closed");
    e.ok(&["mic", "off"]);
    e.ok(&["quit"]);
    let _ = d.wait();
}

/// The settings file of an existing installation holds every value, so the new default alone would
/// not let Assistant's dictation through. Upgrades once; what the user changes afterwards stays.
#[test]
fn assistant_dictation_after_an_update() {
    const OLD: &str = "io.github.capsopasme.audioinput,org.fcitx.fcitx5.android";
    const DICTATING: &str = "recs 10888,6,0,15,20,io.github.capsopasme.assistant";
    let e = Env::new("assistant");
    let conf = e.root.join("data/config.conf");
    let mut text = std::fs::read_to_string(&conf).unwrap();
    text.push_str(&format!("MIC_IME_APPS={OLD}\n"));
    std::fs::write(&conf, &text).unwrap();

    let mut d = e.daemon();
    assert_eq!(
        e.ok(&["get", "MIC_IME_APPS"]).trim(),
        format!("{OLD},io.github.capsopasme.assistant")
    );
    assert!(std::fs::read_to_string(&conf)
        .unwrap()
        .contains("capsopasme.assistant\n"));

    // open only while it records: not by being allowed, and 1 s after it stops at the latest
    e.ok(&["mic", "on"]);
    assert_eq!(e.kv("mic"), "closed");
    e.ctl(DICTATING);
    e.wait_kv("mic", "open");
    assert_eq!(e.kv("mic_why"), "ime:io.github.capsopasme.assistant");
    // the module's own recorder stays out meanwhile
    assert_eq!(e.kv("mic_blocked"), "1");
    // another app that goes on recording doesn't keep it open
    e.ctl(&format!("{DICTATING} 10500,1,0,15,9,com.example.spy"));
    e.ctl("recs 10500,1,0,15,9,com.example.spy");
    e.wait_kv("mic", "closed");
    e.ctl("recs ");

    // the user takes it out again: at once, and for good
    e.ok(&["set", "MIC_IME_APPS", OLD]);
    e.ctl(DICTATING);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.kv("mic"), "closed");
    e.ctl("recs ");
    e.ok(&["quit"]);
    d.wait().unwrap();
    let mut d = e.daemon();
    assert_eq!(e.ok(&["get", "MIC_IME_APPS"]).trim(), OLD);
    e.ok(&["mic", "off"]);
    e.ok(&["quit"]);
    let _ = d.wait();
}

/// A daemon from before 1.1, as it answers on the socket: ping, status, quit; anything newer is
/// an unknown command. Holds the daemon lock like the real one.
fn spawn_old_daemon(e: &Env, state: &str) -> Child {
    let script = r#"
import fcntl, os, socket, sys
run, state = sys.argv[1], sys.argv[2]
os.makedirs(run, mode=0o700, exist_ok=True)
lock = open(os.path.join(run, "daemon.lock"), "a")
# waits: a daemon that just quit takes its socket away a moment before it lets go of the lock
fcntl.flock(lock, fcntl.LOCK_EX)
path = os.path.join(run, "sock")
if os.path.exists(path):
    os.unlink(path)
srv = socket.socket(socket.AF_UNIX)
srv.bind(path)
srv.listen(4)
while True:
    c, _ = srv.accept()
    cmd = c.makefile().readline().strip()
    if cmd == "ping":
        c.sendall(b"OK\nrecctl 1.0.0 proto=1 pid=%d\n" % os.getpid())
    elif cmd == "status":
        c.sendall(("OK\nv=1\ndaemon=1\nstate=%s\nversion=1.0.0\n" % state).encode())
    elif cmd == "quit":
        c.sendall("OK\n守护进程退出\n".encode())
        c.close()
        os.unlink(path)
        sys.exit(0)
    else:
        c.sendall(("ERR 未知命令：%s\n" % cmd.split(" ")[0]).encode())
    c.close()
"#;
    let child = Command::new("python3")
        .args(["-c", script])
        .arg(e.root.join("run"))
        .arg(state)
        .spawn()
        .unwrap();
    let t = Instant::now();
    while !e.run(&["ping"]).status.success() {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "old daemon did not come up"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    child
}

#[test]
fn a_daemon_from_before_1_1_is_replaced() {
    let e = Env::new("upgrade");

    // recording: left alone, with a reason
    let mut old = spawn_old_daemon(&e, "recording");
    let o = e.run(&["mic", "on", "--kv"]);
    assert_eq!(o.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("正在录音"),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(old.try_wait().unwrap().is_none());
    // its status carries the module's version next to its own
    let s = e.ok(&["status", "--kv"]);
    assert!(
        s.contains("version=1.0.0") && s.contains(&format!("cli={}", env!("CARGO_PKG_VERSION"))),
        "{s}"
    );
    // off: nothing of the cut-off runs in an old daemon; the flag goes, the block says so
    let s = e.ok(&["mic", "off", "--kv"]);
    assert!(
        s.contains("daemon=1") && s.contains("mic_shield=0") && s.contains("mic=off"),
        "{s}"
    );

    // restart: an old daemon has no "restart"; it is quit and the current one started
    let s = e.ok(&["restart"]);
    assert!(s.contains("已重启"), "{s}");
    assert!(old.wait().unwrap().success());
    assert_eq!(e.kv("version"), env!("CARGO_PKG_VERSION"));
    e.ok(&["quit"]);
    assert!(wait_gone(&e));

    // idle: mic on switches it over by itself and the cut-off goes on
    let mut old = spawn_old_daemon(&e, "idle");
    let o = e.run(&["mic", "on", "--kv"]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        o.status.success(),
        "{out}{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(out.contains("mic=closed"), "{out}");
    assert!(old.wait().unwrap().success());
    assert_eq!(e.kv("version"), env!("CARGO_PKG_VERSION"));
    e.ok(&["mic", "off"]);
    e.ok(&["quit"]);
    assert!(wait_gone(&e));
}

fn wait_gone(e: &Env) -> bool {
    let t = Instant::now();
    while e.root.join("run/daemon.pid").exists() || e.root.join("run/sock").exists() {
        if t.elapsed() > Duration::from_secs(10) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}
