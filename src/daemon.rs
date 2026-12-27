//! The daemon: started by service.sh at boot, idle until told to record.
//!
//! The main thread blocks in poll(listener, signalfd, -1): no timers, no wake-ups while idle.
//! Requests are one line over a root-only Unix socket; replies are "OK\n<body>" or "ERR <msg>\n".
//! Commands are handled inline — the slowest (start/stop) wait a few seconds for the recorder
//! thread, which is fine for a control plane with one human user.

use crate::config::{self, Config};
use crate::notify::{Note, Notifier};
use crate::state::{lock, RecState, Shared, Status};
use crate::sys::{self, PollFd, POLLIN};
use crate::timefmt::{hms, iso, now_ms};
use crate::{mic, paths, power, recorder};
use std::fs::{OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const AUTOSTART_GIVE_UP: Duration = Duration::from_secs(30 * 60);
const AUTOSTART_POLL_MS: i32 = 15_000;

fn kv(o: &mut String, k: &str, v: impl std::fmt::Display) {
    let v = v.to_string();
    o.push_str(k);
    o.push('=');
    o.push_str(&v.replace(['\n', '\r'], " "));
    o.push('\n');
}

/// The status block shared by `recctl status --kv`, the socket and the broadcast to Assistant.
pub fn status_kv(s: &Status, cfg: &Config) -> String {
    let elapsed = if s.state != RecState::Idle && s.started_boot_ms > 0 {
        ((sys::boottime_ms() - s.started_boot_ms).max(0) / 1000) as u64
    } else {
        0
    };
    let mut o = String::with_capacity(512);
    kv(&mut o, "v", paths::PROTO);
    kv(&mut o, "daemon", 1);
    kv(&mut o, "state", s.state.as_str());
    kv(&mut o, "sub", s.sub);
    kv(&mut o, "reason", &s.reason);
    kv(&mut o, "warn", &s.warn);
    kv(&mut o, "speaking", s.speaking as i32);
    kv(
        &mut o,
        "started",
        if s.started_ms > 0 {
            iso(s.started_ms)
        } else {
            String::new()
        },
    );
    kv(&mut o, "started_ms", s.started_ms);
    kv(&mut o, "elapsed_s", elapsed);
    kv(&mut o, "speech_s", s.speech_ms / 1000);
    kv(&mut o, "segments", s.segments);
    kv(&mut o, "files", s.files);
    kv(&mut o, "bytes", s.bytes);
    kv(&mut o, "marks", s.marks);
    kv(&mut o, "file", &s.file);
    kv(&mut o, "out_dir", cfg.text("OUT_DIR"));
    kv(&mut o, "vad", &s.vad);
    kv(&mut o, "preset", &s.preset);
    kv(&mut o, "xruns", s.xruns);
    kv(&mut o, "mic_blocked", paths::mic_flag().exists() as i32);
    // microphone cut-off (mic gate); mic_proto marks a recctl that has it
    kv(&mut o, "mic_proto", 1);
    kv(&mut o, "mic_shield", s.mic.shield as i32);
    kv(
        &mut o,
        "mic",
        if s.mic.state.is_empty() {
            "off"
        } else {
            s.mic.state
        },
    );
    kv(&mut o, "mic_why", &s.mic.why);
    kv(&mut o, "mic_bridge", s.mic.bridge as i32);
    kv(&mut o, "mic_tripwire", s.mic.tripwire as i32);
    kv(&mut o, "mic_warn", &s.mic.warn);
    kv(&mut o, "mic_blocked_n", s.mic.blocked);
    kv(&mut o, "mic_hidden_n", s.mic.hidden);
    kv(&mut o, "autostart", cfg.flag("AUTOSTART") as i32);
    kv(&mut o, "version", paths::VERSION);
    kv(&mut o, "ts", now_ms());
    o
}

struct Daemon {
    sh: Arc<Shared>,
    rec: Option<JoinHandle<()>>,
    mic: Option<mic::Gate>,
    quit: bool,
    /// exit code: 0 = quit, 75 = restart (service.sh starts a new daemon at once)
    exit_code: i32,
    autostart: Option<Instant>,
    autostart_logged: bool,
}

impl Daemon {
    fn status(&self) -> String {
        status_kv(&self.sh.snapshot(), &self.sh.config())
    }

    fn reap(&mut self) {
        if self.rec.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(h) = self.rec.take() {
                let _ = h.join();
            }
        }
    }

    fn wait_for(&self, timeout: Duration, mut done: impl FnMut(&Status) -> bool) -> Status {
        let g = lock(&self.sh.status);
        let (g, _) = self
            .sh
            .status_cv
            .wait_timeout_while(g, timeout, |s| !done(s))
            .unwrap_or_else(|e| e.into_inner());
        g.clone()
    }

    fn start(&mut self) -> Result<String, String> {
        self.reap();
        match self.sh.snapshot().state {
            RecState::Recording | RecState::Starting => return Ok(self.status()),
            RecState::Paused => return self.resume(),
            RecState::Idle => {}
        }
        if self.rec.is_some() {
            return Err("上一次录音仍在收尾，请稍后再试".into());
        }
        let cfg = self.sh.config();
        recorder::preflight(&cfg)?;
        let _ = self.sh.take_ctl();
        self.sh.update(|s| {
            *s = Status {
                state: RecState::Starting,
                started_ms: now_ms(),
                started_boot_ms: sys::boottime_ms(),
                mic: s.mic.clone(),
                ..Status::default()
            }
        });
        match recorder::spawn(cfg, self.sh.clone()) {
            Ok(h) => self.rec = Some(h),
            Err(e) => {
                self.sh.update(|s| {
                    s.state = RecState::Idle;
                    s.reason = "error".into();
                    s.warn = format!("无法创建录音线程：{e}");
                });
                return Err(format!("无法创建录音线程：{e}"));
            }
        }
        let s = self.wait_for(Duration::from_secs(10), |s| s.state != RecState::Starting);
        if s.state == RecState::Idle {
            self.reap();
            return Err(if s.warn.is_empty() {
                "录音未能开始".into()
            } else {
                s.warn
            });
        }
        Ok(self.status())
    }

    fn stop(&mut self) -> Result<String, String> {
        if self.sh.snapshot().state != RecState::Idle || self.rec.is_some() {
            self.sh.send_ctl(|c| c.stop = true);
            let s = self.wait_for(Duration::from_secs(20), |s| s.state == RecState::Idle);
            if s.state != RecState::Idle {
                return Err("录音线程未在 20 秒内结束".into());
            }
            if let Some(h) = self.rec.take() {
                let _ = h.join(); // it is past its last statement
            }
        }
        Ok(self.status())
    }

    fn pause(&mut self) -> Result<String, String> {
        match self.sh.snapshot().state {
            RecState::Recording | RecState::Starting => {
                self.sh.send_ctl(|c| c.pause = Some("user".into()));
                self.wait_for(Duration::from_secs(5), |s| {
                    s.state != RecState::Recording && s.state != RecState::Starting
                });
                Ok(self.status())
            }
            RecState::Paused => Ok(self.status()),
            RecState::Idle => Err("未在录音".into()),
        }
    }

    fn resume(&mut self) -> Result<String, String> {
        match self.sh.snapshot().state {
            RecState::Paused => {
                let cfg = self.sh.config();
                if cfg.flag("PAUSE_ON_MIC_BLOCK") && paths::mic_flag().exists() {
                    return Err("麦克风断流已开启，请先解除（recctl mic off 或 Assistant）".into());
                }
                self.sh.send_ctl(|c| c.resume = true);
                self.wait_for(Duration::from_secs(5), |s| s.state != RecState::Paused);
                Ok(self.status())
            }
            RecState::Idle => Err("未在录音".into()),
            _ => Ok(self.status()),
        }
    }

    fn mark(&mut self, note: &str) -> Result<String, String> {
        if self.sh.snapshot().state == RecState::Idle {
            return Err("未在录音".into());
        }
        let note: String = note.chars().filter(|c| !c.is_control()).take(200).collect();
        let wall = now_ms();
        self.sh.send_ctl(|c| c.marks.push((wall, note)));
        Ok(format!("已标记 {}\n", iso(wall)))
    }

    fn set(&mut self, arg: &str) -> Result<String, String> {
        let (key, value) = arg.split_once(' ').ok_or("用法：set KEY VALUE")?;
        let key = key.trim().to_ascii_uppercase();
        let mut cfg = self.sh.config();
        let v = cfg.set(&key, value.trim())?;
        cfg.save(&paths::config_file())
            .map_err(|e| format!("保存配置失败：{e}"))?;
        *lock(&self.sh.cfg) = cfg;
        crate::info!("config: {key}={v}");
        if key.starts_with("MIC_") {
            if let Some(m) = &self.mic {
                m.reload();
            }
        }
        let busy = self.sh.snapshot().state != RecState::Idle;
        let note = if key == "CPU" || key == "NICE" {
            "（重启守护进程后生效）"
        } else if busy && !config::is_live(&key) {
            "（下次开始录音时生效）"
        } else {
            ""
        };
        Ok(format!("{key}={v}{note}\n"))
    }

    fn reload(&mut self) -> String {
        let (cfg, warns) = Config::load(&paths::config_file());
        for w in &warns {
            crate::warn!("config: {w}");
        }
        *lock(&self.sh.cfg) = cfg;
        crate::info!("config reloaded");
        if let Some(m) = &self.mic {
            m.reload();
        }
        let mut out = String::from("已重新载入配置\n");
        for w in warns {
            out.push_str(&w);
            out.push('\n');
        }
        out
    }

    /// `mic on|off|status|sync`: the microphone cut-off. on/off wait until it has taken effect
    /// (mute confirmed by the HAL) or failed, at most 15 s, then reply with the status block.
    fn mic(&mut self, arg: &str) -> Result<String, String> {
        let m = self.mic.as_ref().ok_or("麦克风断流线程未运行")?;
        match arg {
            "on" | "off" => {
                if !m.set(arg == "on", Duration::from_secs(16)) {
                    crate::warn!("mic {arg}: not settled within 16 s");
                }
                let s = self.sh.snapshot();
                if arg == "on" && s.mic.state == "fail" {
                    return Err(format!("麦克风断流未生效：{}", s.mic.why));
                }
                Ok(self.status())
            }
            "" | "status" => Ok(self.status()),
            "sync" => {
                m.sync();
                Ok(self.status())
            }
            other => Err(format!("用法：mic on|off|status（不认识 {other}）")),
        }
    }

    fn handle(&mut self, line: &str) -> Result<String, String> {
        let line = line.trim_end_matches(['\r', '\n']);
        let (cmd, arg) = match line.split_once(' ') {
            Some((c, a)) => (c, a.trim()),
            None => (line, ""),
        };
        match cmd {
            "ping" => Ok(format!(
                "recctl {} proto={} pid={}\n",
                paths::VERSION,
                paths::PROTO,
                std::process::id()
            )),
            "status" => Ok(self.status()),
            "start" => self.start(),
            "stop" => self.stop(),
            "toggle" => {
                if self.sh.snapshot().state == RecState::Idle {
                    self.start()
                } else {
                    self.stop()
                }
            }
            "pause" => self.pause(),
            "resume" => self.resume(),
            "mark" => self.mark(arg),
            "get" => {
                let cfg = self.sh.config();
                cfg.get(&arg.to_ascii_uppercase())
                    .map(|v| format!("{v}\n"))
                    .ok_or_else(|| format!("未知配置项：{arg}"))
            }
            "set" => self.set(arg),
            "recheck" => {
                let before = self.sh.snapshot().state;
                if before != RecState::Idle {
                    self.sh.send_ctl(|c| c.recheck = true);
                    self.wait_for(Duration::from_secs(1), |s| s.state != before);
                }
                Ok(self.status())
            }
            "config" => Ok(self.sh.config().dump()),
            "reload" => Ok(self.reload()),
            "mic" => self.mic(arg),
            "quit" => {
                let r = self.stop();
                self.quit = true;
                r.map(|_| "守护进程退出\n".to_string())
            }
            "restart" => {
                let r = self.stop();
                self.quit = true;
                // under service.sh exit 75 = start me again; a daemon started by hand just quits
                // and the CLI starts the new one
                let supervised = std::env::var_os("RECCTL_SUPERVISED").is_some();
                if supervised {
                    self.exit_code = 75;
                }
                r.map(|_| {
                    if supervised {
                        "守护进程重启（service.sh 负责拉起）\n".to_string()
                    } else {
                        "守护进程退出\n".to_string()
                    }
                })
            }
            "" => Err("空命令".into()),
            other => Err(format!("未知命令：{other}")),
        }
    }

    fn serve(&mut self, s: UnixStream) {
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        if BufReader::new((&s).take(8192))
            .read_line(&mut line)
            .is_err()
            || line.is_empty()
        {
            return;
        }
        let reply = match self.handle(&line) {
            Ok(body) if body.ends_with('\n') || body.is_empty() => format!("OK\n{body}"),
            Ok(body) => format!("OK\n{body}\n"),
            Err(e) => format!("ERR {}\n", e.replace(['\n', '\r'], " ")),
        };
        let _ = (&s).write_all(reply.as_bytes());
    }

    fn tick_autostart(&mut self) {
        let Some(since) = self.autostart else { return };
        if self.sh.snapshot().state != RecState::Idle {
            self.autostart = None;
            return;
        }
        if since.elapsed() > AUTOSTART_GIVE_UP {
            crate::warn!("autostart: storage still locked after 30 min, giving up");
            self.autostart = None;
            return;
        }
        let out = self.sh.config().text("OUT_DIR").to_string();
        if !recorder::boot_completed() || !recorder::storage_ready(Path::new(&out)) {
            if !self.autostart_logged {
                crate::info!("autostart: waiting for boot / first unlock");
                self.autostart_logged = true;
            }
            return;
        }
        self.autostart = None;
        match self.start() {
            Ok(_) => crate::info!("autostart: recording"),
            Err(e) => crate::warn!("autostart failed: {e}"),
        }
    }
}

fn make_private_dir(p: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(p)?;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))
}

/// Writes the default config on first start, and applies the changes of newer settings revisions
/// to an existing one, once.
fn bring_up_to_date(cfg: &mut Config, path: &Path) {
    let rev_file = paths::config_rev();
    let rev = std::fs::read_to_string(&rev_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(1);
    let fresh = !path.exists();
    if !fresh && rev >= config::REVISION {
        return;
    }
    let before = cfg.clone();
    if !fresh {
        for n in cfg.migrate(rev) {
            crate::info!("config: {n}");
        }
    }
    if fresh || *cfg != before {
        if let Err(e) = cfg.save(path) {
            // in effect for this run; tried again at the next start (no revision written)
            crate::warn!("cannot write config: {e}");
            return;
        }
    }
    if let Err(e) = std::fs::write(&rev_file, format!("{}\n", config::REVISION)) {
        crate::warn!("cannot write {}: {e}", rev_file.display());
    }
}

pub fn run(foreground: bool) -> i32 {
    if !foreground {
        let _ = sys::new_session();
    }
    let run_dir = paths::run_dir();
    if let Err(e) = make_private_dir(&run_dir).and_then(|_| make_private_dir(&paths::data_dir())) {
        eprintln!("recctl: 无法创建运行目录：{e}");
        return 1;
    }
    let lock_f = match OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths::lock_file())
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("recctl: {e}");
            return 1;
        }
    };
    match lock_f.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            eprintln!("recctl: 守护进程已在运行");
            return 0;
        }
        Err(TryLockError::Error(e)) => {
            eprintln!("recctl: lock: {e}");
            return 1;
        }
    }
    crate::log::init(paths::log_file(), foreground);
    crate::info!(
        "daemon {} start, pid {}",
        paths::VERSION,
        std::process::id()
    );
    if let Some(m) = power::leave_app_cgroup() {
        crate::info!("{m}");
    }
    let _ = std::fs::write(paths::pid_file(), format!("{}\n", std::process::id()));

    let cfg_path = paths::config_file();
    let (mut cfg, warns) = Config::load(&cfg_path);
    for w in &warns {
        crate::warn!("config: {w}");
    }
    bring_up_to_date(&mut cfg, &cfg_path);
    crate::info!("{}", power::apply(&cfg));

    // block the signals before any thread exists, so all threads inherit the mask
    let mut sigs = match sys::signal_fd(&[sys::SIGTERM, sys::SIGINT, sys::SIGHUP]) {
        Ok(f) => f,
        Err(e) => {
            crate::error!("signalfd: {e}");
            return 1;
        }
    };
    let sock = paths::sock();
    let _ = std::fs::remove_file(&sock);
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            crate::error!("bind {}: {e}", sock.display());
            return 1;
        }
    };
    let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
    let _ = listener.set_nonblocking(true);

    let autostart = cfg.flag("AUTOSTART");
    let sh = Arc::new(Shared::new(cfg, Notifier::spawn(paths::moddir())));
    sh.publish();
    let gate = match mic::Gate::spawn(sh.clone()) {
        Ok(g) => Some(g),
        Err(e) => {
            crate::error!("mic thread: {e}");
            None
        }
    };
    let mut d = Daemon {
        sh: sh.clone(),
        rec: None,
        mic: gate,
        quit: false,
        exit_code: 0,
        autostart: autostart.then(Instant::now),
        autostart_logged: false,
    };
    d.tick_autostart();

    while !d.quit {
        let mut fds = [
            PollFd {
                fd: listener.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            },
            PollFd {
                fd: sigs.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            },
        ];
        let timeout = if d.autostart.is_some() {
            AUTOSTART_POLL_MS
        } else {
            -1
        };
        match sys::poll_fds(&mut fds, timeout) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                crate::error!("poll: {e}");
                break;
            }
        }
        if fds[1].revents != 0 {
            while let Some(sig) = sys::read_signal(&mut sigs) {
                if sig == sys::SIGHUP {
                    d.reload();
                } else {
                    crate::info!("signal {sig}: shutting down");
                    d.quit = true;
                }
            }
        }
        if fds[0].revents != 0 {
            loop {
                match listener.accept() {
                    Ok((s, _)) => {
                        let _ = s.set_nonblocking(false);
                        d.serve(s);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        crate::warn!("accept: {e}");
                        break;
                    }
                }
            }
        }
        d.reap();
        d.tick_autostart();
    }

    if let Err(e) = d.stop() {
        crate::error!("{e}");
    }
    if let Some(m) = d.mic.take() {
        m.quit(Duration::from_secs(8));
    }
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_file(paths::pid_file());
    let cfg = sh.config();
    let mut last = sh.snapshot();
    last.reason = "quit".into();
    let kv = status_kv(&last, &cfg).replace("daemon=1\n", "daemon=0\n");
    sh.notifier.send_now(Note {
        kv,
        desc: "⏹ 守护进程未运行".into(),
        broadcast: cfg.flag("NOTIFY"),
    });
    crate::info!("daemon exit");
    d.exit_code
}

/// Human-readable form of a status block (CLI).
pub fn describe_kv(kvs: &str) -> String {
    let get = |k: &str| {
        kvs.lines()
            .find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix('=')))
            .unwrap_or("")
            .to_string()
    };
    let n = |k: &str| get(k).parse::<u64>().unwrap_or(0);
    let state = get("state");
    let mut o = String::new();
    let head = match state.as_str() {
        "recording" => {
            let sub = match get("sub").as_str() {
                "silenced" => "（输入被静音）",
                "reconnecting" => "（麦克风重连中）",
                _ => "",
            };
            format!(
                "录音中{sub}，{} 开始，已 {}",
                get("started").get(11..16).unwrap_or("?"),
                hms(n("elapsed_s"))
            )
        }
        "starting" => "正在开始".into(),
        "paused" => format!("已暂停：{}", crate::notify::reason_text(&get("reason"))),
        _ => {
            let r = get("reason");
            if r.is_empty() || r == "user" {
                "空闲".into()
            } else {
                format!("空闲（上次停止：{}）", crate::notify::reason_text(&r))
            }
        }
    };
    o.push_str(&format!("状态：{head}\n"));
    if state != "idle" || n("files") > 0 {
        o.push_str(&format!(
            "人声：{} · {} 段 · {} 个文件 · {:.1} MB · 标记 {}\n",
            hms(n("speech_s")),
            n("segments"),
            n("files"),
            n("bytes") as f64 / 1_048_576.0,
            n("marks")
        ));
    }
    let f = get("file");
    if !f.is_empty() {
        o.push_str(&format!("当前文件：{f}\n"));
    }
    if state != "idle" {
        o.push_str(&format!(
            "VAD：{} · 预设 {} · xrun {}\n",
            get("vad"),
            get("preset"),
            n("xruns")
        ));
    }
    o.push_str(&format!("目录：{}\n", get("out_dir")));
    if get("mic_blocked") == "1" || get("mic_shield") == "1" {
        let why = get("mic_why");
        let line = match get("mic").as_str() {
            "closed" => "已断开".to_string(),
            "open" => format!("放行中（{}）", crate::notify::mic_why_text(&why)),
            "starting" => "启动中".to_string(),
            "fail" => format!("⚠ 未生效：{why}"),
            _ => "开启".to_string(),
        };
        o.push_str(&format!(
            "麦克风断流：{line} · 已拦截 {} 次录音{}\n",
            n("mic_blocked_n"),
            if get("mic_tripwire") == "1" {
                " · codec 绊线开启"
            } else {
                ""
            }
        ));
        if n("mic_hidden_n") > 0 {
            o.push_str(&format!(
                "⚠ codec 采集通路打开但系统里没有录音：{} 次（详见 recctl log）\n",
                n("mic_hidden_n")
            ));
        }
        let w = get("mic_warn");
        if !w.is_empty() {
            o.push_str(&format!("麦克风断流提示：{w}\n"));
        }
    }
    let w = get("warn");
    if !w.is_empty() {
        o.push_str(&format!("提示：{w}\n"));
    }
    o
}
