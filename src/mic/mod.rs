//! Microphone cut-off ("mic gate"): keeps the system microphone muted while the cut-off is on,
//! and lifts it only for phone calls, VoIP calls of allowed apps and allowed voice input methods
//! (see policy.rs).
//!
//! The mute itself is the framework's: AudioService → AudioFlinger → the vendor audio HAL, which
//! on SM8550 (AudioReach) zeroes capture inside the DSP graph (verified: a 12 s recording made
//! while muted is exactly 0). That covers every client of the audio HAL, system components
//! included, and the call uplink — while playback is untouched.
//!
//! Layers, all owned by one thread ("mic") that sleeps in poll():
//!   bridge    Java child process (app_process) for the framework calls and callbacks; runs only
//!             while the cut-off is on. Lock = AppOps restriction nobody else can lift.
//!   policy    pure decision from audio mode + active recordings.
//!   tripwire  codec capture-path switches (ALSA control events): re-asserts the mute on every
//!             capture start (covers MMAP streams, which the HAL only mutes on a later call), and
//!             logs captures Android does not know about.
//!   appops    voice wake-up apps denied while on; USB-microphone captures silenced while closed.
//!
//! Fail-open by construction: the lock dies with the bridge; the bridge unmutes when the daemon
//! goes away; a bridge that keeps dying is replaced by a one-shot "unmute" and the state shows
//! the failure. Nothing is persisted in the framework: a reboot without this daemon leaves the
//! microphone working.

pub mod appops;
pub mod bridge;
pub mod pkgs;
pub mod policy;
pub mod tripwire;

use crate::paths;
use crate::state::{MicView, Shared};
use appops::{AppOps, Job};
use bridge::{Bridge, Event};
use policy::{Lists, Rec, Why};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const READY_TIMEOUT: Duration = Duration::from_secs(120);
const FAIL_WINDOW: Duration = Duration::from_secs(60);
const FAIL_LIMIT: usize = 3;
const TRIP_CHECK: Duration = Duration::from_millis(1500);
const MUTE_RETRIES: u32 = 3;

/// AudioDeviceInfo.TYPE_USB_DEVICE / TYPE_USB_ACCESSORY / TYPE_USB_HEADSET
fn is_usb(device: i32) -> bool {
    matches!(device, 11 | 12 | 22)
}

pub fn source_name(s: i32) -> &'static str {
    match s {
        0 => "DEFAULT",
        1 => "MIC",
        2 => "VOICE_UPLINK",
        3 => "VOICE_DOWNLINK",
        4 => "VOICE_CALL",
        5 => "CAMCORDER",
        6 => "VOICE_RECOGNITION",
        7 => "VOICE_COMMUNICATION",
        8 => "REMOTE_SUBMIX",
        9 => "UNPROCESSED",
        10 => "VOICE_PERFORMANCE",
        1997 => "ECHO_REFERENCE",
        1998 => "RADIO_TUNER",
        1999 => "HOTWORD",
        2000 => "ULTRASOUND",
        _ => "?",
    }
}

enum Cmd {
    Set(bool, mpsc::Sender<()>),
    Sync,
    Reload,
    Quit(mpsc::Sender<()>),
}

/// Handle owned by the daemon's control thread.
pub struct Gate {
    tx: mpsc::Sender<Cmd>,
    wake: UnixStream,
}

impl Gate {
    pub fn spawn(sh: Arc<Shared>) -> std::io::Result<Gate> {
        let (wake, wake_rx) = UnixStream::pair()?;
        wake_rx.set_nonblocking(true)?;
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("mic".into())
            .spawn(move || Worker::new(sh, rx, wake_rx).run())?;
        Ok(Gate { tx, wake })
    }

    fn send(&self, c: Cmd) {
        if self.tx.send(c).is_ok() {
            let _ = (&self.wake).write_all(&[1]);
        }
    }

    /// Switches the cut-off; waits until it has taken effect (mute confirmed by the HAL, or a
    /// window open), failed, or `timeout`. Returns false on timeout.
    pub fn set(&self, on: bool, timeout: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        self.send(Cmd::Set(on, tx));
        rx.recv_timeout(timeout).is_ok()
    }

    pub fn sync(&self) {
        self.send(Cmd::Sync);
    }

    /// Config changed (allow lists, deny list, tripwire).
    pub fn reload(&self) {
        self.send(Cmd::Reload);
    }

    /// Daemon exit: the bridge lifts its lock and unmutes; the cut-off stays wanted (flag kept)
    /// and is applied again by the next daemon.
    pub fn quit(&self, timeout: Duration) {
        let (tx, rx) = mpsc::channel();
        self.send(Cmd::Quit(tx));
        let _ = rx.recv_timeout(timeout);
    }
}

fn write_flag(on: bool) {
    let p = paths::mic_flag();
    if on {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = p.with_extension("tmp");
        if let Err(e) = std::fs::write(&tmp, "1\n").and_then(|_| std::fs::rename(&tmp, &p)) {
            crate::warn!("mic: cannot write {}: {e}", p.display());
        }
    } else if let Err(e) = std::fs::remove_file(&p) {
        if e.kind() != std::io::ErrorKind::NotFound {
            crate::warn!("mic: cannot remove {}: {e}", p.display());
        }
    }
}

/// Assistant ≤ 2026-12 kept the cut-off flag in its own directory (and drove AOSP's sensor
/// privacy, which HyperOS ignores). Take it over once.
fn migrate_legacy_flag() {
    let legacy = paths::mic_legacy_flag();
    if legacy.exists() {
        if !paths::mic_flag().exists() {
            write_flag(true);
            crate::info!("mic: took over the cut-off flag from {}", legacy.display());
        }
        let _ = std::fs::remove_file(&legacy);
    }
}

struct Worker {
    sh: Arc<Shared>,
    rx: mpsc::Receiver<Cmd>,
    wake_rx: UnixStream,
    appops: AppOps,
    wanted: bool,
    bridge: Option<Bridge>,
    trip: Option<Tripwire>,
    trip_err: String,
    // framework view (from the bridge)
    mode: i32,
    muted: Option<bool>,
    recs: Vec<Rec>,
    /// uids holding a microphone-type foreground service
    mic_fgs: Vec<u32>,
    /// during a communication-mode episode: whether it opened (for a diagnostic when it never did)
    comm_opened: Option<bool>,
    // policy
    gate: policy::Gate,
    lists: Lists,
    pk: pkgs::Packages,
    /// packages.list mtime when `pk` was read
    pk_stamp: Option<std::time::SystemTime>,
    /// allow-listed packages last reported as not installed
    missing_logged: Vec<String>,
    ime_max: Duration,
    why: Why,
    wake_at: Option<Instant>,
    /// what the bridge was told: Some(true) open, Some(false) closed (mute + lock)
    applied: Option<bool>,
    locked: bool,
    /// a "mute 1" was sent and no bridge has undone it since: whoever tears down must unmute
    maybe_muted: bool,
    mute_retries: u32,
    /// "mute" commands sent and not yet acknowledged: state lines meanwhile may predate them
    mute_inflight: u32,
    // failures
    failures: Vec<Instant>,
    restart_at: Option<Instant>,
    failed: Option<String>,
    warn: String,
    // audit
    seen: HashSet<(u32, i32, i32)>,
    blocked: u32,
    hidden: u32,
    trip_check_at: Option<Instant>,
    trip_warned: bool,
    usb_silenced: HashSet<(u32, String)>,
    waiters: Vec<(mpsc::Sender<()>, Instant)>,
}

use tripwire::Tripwire;

impl Worker {
    fn new(sh: Arc<Shared>, rx: mpsc::Receiver<Cmd>, wake_rx: UnixStream) -> Worker {
        Worker {
            sh,
            rx,
            wake_rx,
            appops: AppOps::spawn(),
            wanted: false,
            bridge: None,
            trip: None,
            trip_err: String::new(),
            mode: -1,
            muted: None,
            recs: Vec::new(),
            mic_fgs: Vec::new(),
            comm_opened: None,
            gate: policy::Gate::default(),
            lists: Lists::default(),
            pk: pkgs::Packages::default(),
            pk_stamp: None,
            missing_logged: Vec::new(),
            ime_max: Duration::from_secs(180),
            why: Why::Off,
            wake_at: None,
            applied: None,
            locked: false,
            maybe_muted: false,
            mute_retries: 0,
            mute_inflight: 0,
            failures: Vec::new(),
            restart_at: None,
            failed: None,
            warn: String::new(),
            seen: HashSet::new(),
            blocked: 0,
            hidden: 0,
            trip_check_at: None,
            trip_warned: false,
            usb_silenced: HashSet::new(),
            waiters: Vec::new(),
        }
    }

    fn cfg_lists(&self) -> (Vec<String>, Vec<String>, Vec<String>) {
        let c = self.sh.config();
        (
            pkgs::split(c.text("MIC_CALL_APPS")),
            pkgs::split(c.text("MIC_IME_APPS")),
            pkgs::split(c.text("MIC_DENY_APPS")),
        )
    }

    fn load_config(&mut self) {
        let (call, ime, _) = self.cfg_lists();
        self.pk_stamp = pkgs::stamp();
        self.pk = pkgs::load();
        self.lists = Lists {
            call_apps: self.pk.app_ids(&call),
            ime_apps: self.pk.app_ids(&ime),
        };
        self.ime_max = Duration::from_secs(self.sh.config().int("MIC_IME_MAX_S").max(1) as u64);
        let missing: Vec<String> = call
            .iter()
            .chain(ime.iter())
            .filter(|n| !self.pk.by_name.contains_key(*n))
            .cloned()
            .collect();
        // once per change, not on every re-read after an app update
        if !self.pk.by_name.is_empty() && missing != self.missing_logged {
            if !missing.is_empty() {
                crate::info!("mic: not installed (ignored): {}", missing.join(", "));
            }
            self.missing_logged = missing;
        }
    }

    /// A reinstalled call app or input method has a new uid: re-read the lists when
    /// packages.list changed. Called on new recordings, microphone services and mode changes
    /// only (a stat, no periodic work).
    fn refresh_packages(&mut self) {
        let stamp = pkgs::stamp();
        if stamp.is_some() && stamp != self.pk_stamp {
            self.load_config();
        }
    }

    fn run(mut self) {
        // the control path of calls must not queue behind recording work
        let _ = crate::sys::set_nice(0);
        migrate_legacy_flag();
        self.wanted = paths::mic_flag().exists();
        if self.wanted {
            crate::info!("mic: cut-off is on, engaging");
            self.engage();
        } else if appops::pending() {
            self.appops.send(Job::RestoreAll);
        }
        self.publish();

        loop {
            let now = Instant::now();
            let timeout = [
                self.wake_at,
                self.restart_at,
                self.trip_check_at,
                self.waiters.iter().map(|w| w.1).min(),
                self.bridge
                    .as_ref()
                    .filter(|b| !b.ready)
                    .map(|b| b.started + READY_TIMEOUT),
            ]
            .into_iter()
            .flatten()
            .min()
            .map(|t| t.saturating_duration_since(now).as_millis().min(60_000) as i32 + 1)
            .unwrap_or(-1);

            let mut fds = vec![crate::sys::PollFd {
                fd: self.wake_rx.as_raw_fd(),
                events: crate::sys::POLLIN,
                revents: 0,
            }];
            let bi = self.bridge.as_ref().map(|b| {
                fds.push(crate::sys::PollFd {
                    fd: b.fd(),
                    events: crate::sys::POLLIN,
                    revents: 0,
                });
                fds.len() - 1
            });
            let ti = self.trip.as_ref().map(|t| {
                fds.push(crate::sys::PollFd {
                    fd: t.fd(),
                    events: crate::sys::POLLIN,
                    revents: 0,
                });
                fds.len() - 1
            });
            match crate::sys::poll_fds(&mut fds, timeout) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    crate::error!("mic: poll: {e}");
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            }

            if fds[0].revents != 0 {
                let mut b = [0u8; 64];
                while matches!((&self.wake_rx).read(&mut b), Ok(n) if n > 0) {}
                while let Ok(c) = self.rx.try_recv() {
                    if let Cmd::Quit(reply) = c {
                        crate::info!("mic: daemon exit");
                        self.disengage(false);
                        self.publish();
                        let _ = reply.send(());
                        for (w, _) in self.waiters.drain(..) {
                            let _ = w.send(());
                        }
                        return;
                    }
                    self.command(c);
                }
            }
            if let Some(i) = bi {
                if fds[i].revents != 0 {
                    self.read_bridge();
                }
            }
            if let Some(i) = ti {
                const POLLERR_HUP_NVAL: i16 = 0x8 | 0x10 | 0x20;
                if fds[i].revents & POLLERR_HUP_NVAL != 0 {
                    crate::warn!("mic: tripwire device error, closed");
                    self.trip = None;
                } else if fds[i].revents != 0 {
                    let changed = self.trip.as_mut().is_some_and(|t| t.drain());
                    if changed {
                        self.on_trip();
                    }
                }
            }
            self.timers();
            self.evaluate();
            self.settle_waiters();
        }
    }

    fn command(&mut self, c: Cmd) {
        match c {
            Cmd::Set(on, reply) => {
                self.waiters
                    .push((reply, Instant::now() + Duration::from_secs(15)));
                if on {
                    write_flag(true);
                    if !self.wanted || self.failed.is_some() {
                        crate::info!("mic: cut-off on");
                        self.disengage(false);
                        self.wanted = true;
                        self.engage();
                    }
                } else {
                    write_flag(false);
                    if self.wanted {
                        crate::info!("mic: cut-off off");
                        self.wanted = false;
                        self.disengage(true);
                    }
                }
                // a recording in progress pauses / resumes now, not at its next guard tick
                self.sh.send_ctl(|c| c.recheck = true);
            }
            Cmd::Sync => {
                if let Some(b) = self.bridge.as_mut() {
                    let _ = b.send("sync");
                }
            }
            Cmd::Reload => {
                if self.wanted {
                    self.load_config();
                    let (_, _, deny) = self.cfg_lists();
                    self.appops.send(Job::Deny(deny));
                    self.set_tripwire();
                }
            }
            Cmd::Quit(_) => unreachable!(),
        }
    }

    fn set_tripwire(&mut self) {
        let want = self.wanted && self.sh.config().flag("MIC_TRIPWIRE");
        if want && self.trip.is_none() {
            match Tripwire::open() {
                Ok(t) => {
                    crate::info!("mic: tripwire on {} capture switches", t.watched_count());
                    self.trip_err.clear();
                    self.trip = Some(t);
                }
                Err(e) => {
                    if self.trip_err != e {
                        crate::warn!("mic: tripwire unavailable: {e}");
                    }
                    self.trip_err = e;
                }
            }
        } else if !want && self.trip.is_some() {
            if let Some(t) = self.trip.take() {
                crate::info!("mic: tripwire off ({} events)", t.events);
            }
        }
    }

    fn engage(&mut self) {
        self.failed = None;
        self.warn.clear();
        self.failures.clear();
        self.restart_at = None;
        self.blocked = 0;
        self.hidden = 0;
        self.load_config();
        let (_, _, deny) = self.cfg_lists();
        // stale USB silencing from a previous daemon: undo, it is re-applied if still needed
        self.appops.send(Job::Restore("usb"));
        self.appops.send(Job::Deny(deny));
        self.set_tripwire();
        self.start_bridge();
    }

    /// Stops the bridge (it lifts the lock and unmutes) and the tripwire. `restore`: the cut-off
    /// is being switched off, undo the AppOps changes too.
    fn disengage(&mut self, restore: bool) {
        let mut need_unmute = self.maybe_muted;
        if let Some(mut b) = self.bridge.take() {
            let ready = b.ready;
            if ready {
                let _ = b.send("lock 0");
                let _ = b.send("mute 0");
            }
            // a ready bridge that exits by itself has unmuted on its way out
            if b.stop(Duration::from_secs(3)) {
                if ready {
                    need_unmute = false;
                }
            } else {
                crate::warn!("mic: bridge did not exit, killed");
            }
        }
        if need_unmute {
            match bridge::unmute_once(Duration::from_secs(10)) {
                Ok(_) => crate::info!("mic: one-shot unmute done"),
                Err(e) => crate::error!("mic: one-shot unmute failed: {e}"),
            }
        }
        self.maybe_muted = false;
        self.trip = None;
        self.gate.reset();
        self.applied = None;
        self.locked = false;
        self.mode = -1;
        self.muted = None;
        self.mute_inflight = 0;
        self.recs.clear();
        self.mic_fgs.clear();
        self.comm_opened = None;
        self.seen.clear();
        self.wake_at = None;
        self.restart_at = None;
        self.trip_check_at = None;
        self.usb_silenced.clear();
        self.why = Why::Off;
        if restore {
            self.failed = None;
            self.warn.clear();
            self.appops.send(Job::RestoreAll);
        }
    }

    fn start_bridge(&mut self) {
        match Bridge::spawn() {
            Ok(b) => {
                crate::info!("mic: bridge started, pid {}", b.pid());
                self.bridge = Some(b);
            }
            Err(e) => self.fail(&e),
        }
    }

    /// Gives up until the next `mic on` / daemon start, making sure nothing stays muted.
    fn fail(&mut self, why: &str) {
        crate::error!("mic: cut-off not in effect: {why}");
        if let Some(b) = self.bridge.take() {
            b.stop(Duration::from_secs(2));
        }
        if self.maybe_muted {
            match bridge::unmute_once(Duration::from_secs(10)) {
                Ok(_) => crate::info!("mic: one-shot unmute done"),
                Err(e) => crate::error!("mic: one-shot unmute failed: {e}"),
            }
            self.maybe_muted = false;
        }
        self.trip = None;
        self.applied = None;
        self.locked = false;
        self.muted = None;
        self.mute_inflight = 0;
        self.restart_at = None;
        self.failed = Some(why.to_string());
    }

    fn read_bridge(&mut self) {
        let mut lines = Vec::new();
        let alive = match self.bridge.as_mut() {
            Some(b) => b.read_lines(&mut lines).unwrap_or(false),
            None => return,
        };
        for l in lines {
            match bridge::parse_line(&l) {
                Some(ev) => self.on_event(ev),
                None => crate::warn!("mic: bridge said {l:?}"),
            }
        }
        if !alive {
            let Some(b) = self.bridge.take() else { return };
            let ready = b.ready;
            let status = b.reap();
            self.bridge_gone(&format!(
                "{}{status}",
                if ready { "" } else { "before ready, " }
            ));
        }
    }

    fn bridge_gone(&mut self, status: &str) {
        crate::warn!(
            "mic: bridge exited ({status}); stderr in {}",
            paths::data_dir().join("micbridge.err").display()
        );
        // the framework mute set by the bridge stays in effect meanwhile: nothing leaks
        self.applied = None;
        self.locked = false;
        self.muted = None;
        self.mute_inflight = 0;
        self.recs.clear();
        self.mic_fgs.clear();
        if !self.wanted {
            return;
        }
        let now = Instant::now();
        self.failures
            .retain(|t| now.duration_since(*t) < FAIL_WINDOW);
        self.failures.push(now);
        if self.failures.len() >= FAIL_LIMIT {
            self.fail("桥接进程反复退出");
        } else {
            let wait = if self.failures.len() == 1 { 1 } else { 3 };
            self.restart_at = Some(now + Duration::from_secs(wait));
        }
    }

    fn timers(&mut self) {
        let now = Instant::now();
        if self.restart_at.is_some_and(|t| now >= t) {
            self.restart_at = None;
            if self.wanted && self.bridge.is_none() && self.failed.is_none() {
                self.start_bridge();
            }
        }
        if self
            .bridge
            .as_ref()
            .is_some_and(|b| !b.ready && now.duration_since(b.started) > READY_TIMEOUT)
        {
            if let Some(b) = self.bridge.take() {
                b.stop(Duration::from_millis(500));
            }
            self.bridge_gone("no ready within 120 s");
        }
        if self.trip_check_at.is_some_and(|t| now >= t) {
            self.trip_check_at = None;
            self.check_hidden_capture();
        }
    }

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Ready(info) => {
                crate::info!("mic: bridge ready ({info})");
                if let Some(b) = self.bridge.as_mut() {
                    b.ready = true;
                }
                self.applied = None;
            }
            Event::State {
                mode,
                muted,
                recs,
                mic_fgs,
            } => self.on_state(mode, muted, recs, mic_fgs),
            Event::Muted { on, hal } => {
                self.mute_inflight = self.mute_inflight.saturating_sub(1);
                match hal {
                    Ok(m) => {
                        self.muted = Some(m);
                        if on {
                            self.check_mute(m);
                        } else if !m && self.applied == Some(true) {
                            self.maybe_muted = false;
                        }
                    }
                    Err(e) => {
                        crate::warn!("mic: mute {} failed: {e}", on as u8);
                        if on {
                            self.check_mute(false);
                        }
                    }
                }
                self.publish();
            }
            Event::Locked(Ok(v)) => self.locked = v,
            Event::Locked(Err(e)) => {
                crate::warn!("mic: lock not available ({e}); mute is re-asserted instead");
                self.locked = false;
            }
            Event::Log(s) => crate::info!("mic bridge: {s}"),
            Event::Err(s) => crate::warn!("mic bridge: {s}"),
        }
    }

    fn on_state(&mut self, mode: i32, muted: bool, recs: Vec<Rec>, mic_fgs: Vec<u32>) {
        if mode != self.mode && self.mode != -1 {
            crate::info!("mic: audio mode {}", policy::mode_name(mode));
        }
        let comm =
            mode == policy::MODE_IN_COMMUNICATION || mode == policy::MODE_COMMUNICATION_REDIRECT;
        match (comm, self.comm_opened) {
            (true, None) => self.comm_opened = Some(false),
            (false, Some(false)) => {
                // a VoIP call by an app that is not in MIC_CALL_APPS, or one that neither recorded
                // nor held a microphone service: worth one line when a call "does not work"
                crate::info!("mic: communication mode ended, no allowed call app was seen in it");
                self.comm_opened = None;
            }
            (false, Some(true)) => self.comm_opened = None,
            _ => {}
        }
        let mode_changed = mode != self.mode;
        let fgs_changed = mic_fgs != self.mic_fgs;
        self.mode = mode;
        self.mic_fgs = mic_fgs;
        // a state line read before the ack of a mute command may have been taken before it
        let current = self.mute_inflight == 0;
        if current {
            self.muted = Some(muted);
        }
        let keys: HashSet<(u32, i32, i32)> =
            recs.iter().map(|r| (r.uid, r.session, r.source)).collect();
        let fresh: Vec<Rec> = recs
            .iter()
            .filter(|r| !self.seen.contains(&(r.uid, r.session, r.source)))
            .cloned()
            .collect();
        self.recs = recs;
        self.seen = keys;
        if !fresh.is_empty() || mode_changed || fgs_changed {
            self.refresh_packages();
        }
        self.evaluate();

        if self.applied != Some(false) {
            if current && !muted && self.applied == Some(true) {
                self.maybe_muted = false;
            }
            return;
        }
        // ---- closed
        let mut reassert = false;
        for r in &fresh {
            reassert = true;
            if r.uid == 0 && r.pkg.is_empty() {
                continue; // a root process (recctl's own probe): no app to name
            }
            self.blocked += 1;
            crate::info!(
                "mic: kept closed for {} ({}, device {}{})",
                self.pk.label(r.uid, &r.pkg),
                source_name(r.source),
                r.device,
                if r.silenced { ", silenced" } else { "" }
            );
        }
        if reassert {
            // a new recording: MMAP streams opened after the mute are not muted by the HAL
            self.send_mute(true);
        } else if current && self.mute_inflight == 0 {
            // (evaluate() above may just have sent the mute this state line predates)
            self.check_mute(muted);
        }
        // USB microphones: the USB audio HAL has no mute → silence that app in AudioFlinger
        let usb: Vec<(u32, String)> = self
            .recs
            .iter()
            .filter(|r| is_usb(r.device) && !r.silenced && r.uid % 100_000 >= 10_000)
            .filter_map(|r| {
                let pkg = if r.pkg.is_empty() || r.pkg == "-" {
                    self.pk.name_of(r.uid)?.to_string()
                } else {
                    r.pkg.clone()
                };
                Some((r.uid / 100_000, pkg))
            })
            .collect();
        for (user, pkg) in usb {
            if self.usb_silenced.insert((user, pkg.clone())) {
                crate::info!("mic: {pkg}@{user} records from a USB microphone: silencing it");
                self.appops.send(Job::Usb { user, pkg });
            }
        }
    }

    fn on_trip(&mut self) {
        let Some(t) = self.trip.as_ref() else { return };
        if !t.active() {
            self.trip_check_at = None;
            self.trip_warned = false;
            return;
        }
        if self.applied == Some(false) {
            self.send_mute(true);
            if let Some(b) = self.bridge.as_mut() {
                let _ = b.send("sync");
            }
            if self.trip_check_at.is_none() && !self.trip_warned {
                self.trip_check_at = Some(Instant::now() + TRIP_CHECK);
            }
        }
    }

    /// The codec's capture path has been on for a while, the window is closed, and Android shows
    /// no recording at all: something captures below AudioFlinger. Only reported (once per
    /// episode): the HAL mute does not reach a capture that bypasses the HAL.
    fn check_hidden_capture(&mut self) {
        let Some(t) = self.trip.as_ref() else { return };
        if t.active() && self.applied == Some(false) && self.mode == 0 && self.recs.is_empty() {
            self.trip_warned = true;
            self.hidden += 1;
            crate::warn!(
                "mic: codec capture path on ({}) with no recording visible to Android",
                t.active_names().join(", ")
            );
        }
    }

    fn evaluate(&mut self) {
        let ready = self.bridge.as_ref().is_some_and(|b| b.ready);
        if self.wanted && self.failed.is_none() && ready {
            let d = self.gate.decide(
                true,
                self.mode,
                &self.recs,
                &self.mic_fgs,
                &self.lists,
                self.ime_max,
                Instant::now(),
            );
            self.wake_at = d.wake;
            if matches!(d.why, Why::Voip(_)) && self.comm_opened.is_some() {
                self.comm_opened = Some(true);
            }
            if d.why != self.why {
                match &d.why {
                    Why::Closed => crate::info!("mic: closed"),
                    w => crate::info!("mic: open ({})", self.why_text(w)),
                }
                self.why = d.why.clone();
            }
            let open = d.why.open();
            if self.applied != Some(open) {
                // open: unlock before unmuting (the lock refuses the unmute); closed: the reverse
                if open {
                    self.send_raw("lock 0");
                    self.send_mute(false);
                } else {
                    self.send_mute(true);
                    self.send_raw("lock 1");
                }
                if open && !self.usb_silenced.is_empty() {
                    self.usb_silenced.clear();
                    self.appops.send(Job::Restore("usb"));
                }
                self.applied = Some(open);
            }
        } else {
            self.wake_at = None;
        }
        self.publish();
    }

    fn send_raw(&mut self, line: &str) -> bool {
        let Some(b) = self.bridge.as_mut() else {
            return false;
        };
        match b.send(line) {
            Ok(()) => true,
            Err(e) => {
                // the bridge is going away; its exit is handled when its stdout closes
                crate::warn!("mic: bridge write: {e}");
                false
            }
        }
    }

    fn send_mute(&mut self, on: bool) {
        if on {
            self.maybe_muted = true;
        }
        if self.send_raw(if on { "mute 1" } else { "mute 0" }) {
            self.mute_inflight += 1;
        }
    }

    /// The HAL's answer while the window should be closed.
    fn check_mute(&mut self, muted: bool) {
        if self.applied != Some(false) {
            return;
        }
        if muted {
            self.mute_retries = 0;
            if self.warn.starts_with("静音") {
                self.warn.clear();
            }
        } else if self.mute_retries < MUTE_RETRIES {
            self.mute_retries += 1;
            self.send_mute(true);
        } else if self.mute_retries == MUTE_RETRIES {
            self.mute_retries += 1;
            crate::error!("mic: the HAL keeps reporting unmuted after {MUTE_RETRIES} attempts");
            self.warn = "静音未生效（HAL 报告未静音）".into();
        }
    }

    fn why_text(&self, w: &Why) -> String {
        match w {
            Why::Off | Why::Closed => String::new(),
            Why::Call => "call".into(),
            Why::Voip(uid) => format!("voip:{}", self.pk.label(*uid, "")),
            Why::Ime(uid) => format!("ime:{}", self.pk.label(*uid, "")),
        }
    }

    fn view(&self) -> MicView {
        let ready = self.bridge.as_ref().is_some_and(|b| b.ready);
        let (state, why) = if !self.wanted {
            ("off", String::new())
        } else if let Some(f) = &self.failed {
            ("fail", f.clone())
        } else if !ready || self.applied.is_none() {
            ("starting", String::new())
        } else if self.applied == Some(true) {
            ("open", self.why_text(&self.why))
        } else {
            ("closed", String::new())
        };
        MicView {
            shield: self.wanted,
            state,
            why,
            bridge: ready,
            warn: self.warn.clone(),
            tripwire: self.trip.is_some(),
            blocked: self.blocked,
            hidden: self.hidden,
        }
    }

    fn publish(&self) {
        let v = self.view();
        self.sh.update(|s| s.mic = v);
    }

    fn settled(&self) -> bool {
        if !self.wanted || self.failed.is_some() {
            return self.bridge.is_none();
        }
        match self.applied {
            Some(true) => true,
            Some(false) => self.muted == Some(true),
            None => false,
        }
    }

    fn settle_waiters(&mut self) {
        if self.waiters.is_empty() {
            return;
        }
        let now = Instant::now();
        let settled = self.settled();
        self.waiters.retain(|(w, until)| {
            if settled || now >= *until {
                let _ = w.send(());
                false
            } else {
                true
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_types() {
        assert!(is_usb(22) && is_usb(11) && is_usb(12));
        assert!(!is_usb(15) && !is_usb(7) && !is_usb(0));
        assert_eq!(source_name(7), "VOICE_COMMUNICATION");
    }
}
