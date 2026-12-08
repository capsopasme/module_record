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
