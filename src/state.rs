//! State shared by the control thread (socket), the recorder thread and the notifier.

use crate::config::Config;
use crate::notify::{Note, Notifier};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RecState {
    #[default]
    Idle,
    Starting,
    Recording,
    Paused,
}

impl RecState {
    pub fn as_str(self) -> &'static str {
        match self {
            RecState::Idle => "idle",
            RecState::Starting => "starting",
            RecState::Recording => "recording",
            RecState::Paused => "paused",
        }
    }
}

/// The microphone cut-off as the mic thread last published it (see mic/mod.rs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MicView {
    /// the cut-off is wanted (flag file present)
    pub shield: bool,
    /// off | starting | closed | open | fail
    pub state: &'static str,
    /// open: call | voip:<pkg> | ime:<pkg>; fail: why
    pub why: String,
    /// the framework bridge runs and is ready
    pub bridge: bool,
    pub warn: String,
    pub tripwire: bool,
    /// recordings kept closed since the cut-off went on (counter: not pushed by itself)
    pub blocked: u32,
    /// codec captures with no recording visible to Android (counter)
    pub hidden: u32,
}

impl MicView {
    fn signature(&self) -> (bool, &'static str, String, bool, String, bool) {
        (
            self.shield,
            self.state,
            self.why.clone(),
            self.bridge,
            self.warn.clone(),
            self.tripwire,
        )
    }
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub state: RecState,
    /// "", "silenced" (input all zero), "reconnecting"
    pub sub: &'static str,
    /// why paused / why the last session stopped: user thermal privacy battery storage
    /// max_hours disabled storage_error open_error error
    pub reason: String,
    pub warn: String,
    pub speaking: bool,
    pub started_ms: i64,
    pub started_boot_ms: i64,
    pub speech_ms: u64,
    pub segments: u64,
    pub files: u32,
    pub bytes: u64,
    pub marks: u32,
    pub file: String,
    pub vad: String,
    pub preset: String,
    pub stream: String,
    pub xruns: i32,
    pub mic: MicView,
}

impl Status {
    /// Fields whose change is pushed to Assistant / module.prop (never counters).
    #[allow(clippy::type_complexity)]
    fn signature(
        &self,
    ) -> (
        RecState,
        &'static str,
        String,
        String,
        (bool, &'static str, String, bool, String, bool),
    ) {
        (
            self.state,
            self.sub,
            self.reason.clone(),
            self.warn.clone(),
            self.mic.signature(),
        )
    }
}

#[derive(Default)]
pub struct Ctl {
    pub stop: bool,
    pub pause: Option<String>,
    pub resume: bool,
    pub marks: Vec<(i64, String)>,
    /// run the guards now (Assistant flips the microphone cut-off flag)
    pub recheck: bool,
}

impl Ctl {
    fn pending(&self) -> bool {
        self.stop || self.pause.is_some() || self.resume || self.recheck || !self.marks.is_empty()
    }
}

pub struct Shared {
    pub status: Mutex<Status>,
    pub status_cv: Condvar,
    pub ctl: Mutex<Ctl>,
    pub ctl_cv: Condvar,
    pub cfg: Mutex<Config>,
    pub notifier: Notifier,
}

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    pub fn new(cfg: Config, notifier: Notifier) -> Shared {
        Shared {
            status: Mutex::new(Status::default()),
            status_cv: Condvar::new(),
            ctl: Mutex::new(Ctl::default()),
            ctl_cv: Condvar::new(),
            cfg: Mutex::new(cfg),
            notifier,
        }
    }

    pub fn snapshot(&self) -> Status {
        lock(&self.status).clone()
    }

    pub fn config(&self) -> Config {
        lock(&self.cfg).clone()
    }

    /// Changes the status; pushes it when state/sub/reason/warn changed.
    pub fn update(&self, f: impl FnOnce(&mut Status)) {
        let snap = {
            let mut s = lock(&self.status);
            let before = s.signature();
            f(&mut s);
            s.warn = s.warn.replace(['\n', '\r'], " ");
            if s.signature() == before {
                return;
            }
            s.clone()
        };
        self.status_cv.notify_all();
        self.publish_snapshot(&snap);
    }

    /// Changes counters only (no push).
    pub fn update_quiet(&self, f: impl FnOnce(&mut Status)) {
        f(&mut lock(&self.status));
    }

    pub fn publish(&self) {
        let snap = self.snapshot();
        self.publish_snapshot(&snap);
    }

    fn publish_snapshot(&self, s: &Status) {
        let cfg = self.config();
        self.notifier.send(Note {
            kv: crate::daemon::status_kv(s, &cfg),
            desc: crate::notify::describe(s),
            broadcast: cfg.flag("NOTIFY"),
        });
    }

    pub fn send_ctl(&self, f: impl FnOnce(&mut Ctl)) {
        f(&mut lock(&self.ctl));
        self.ctl_cv.notify_all();
    }

    pub fn take_ctl(&self) -> Ctl {
        std::mem::take(&mut *lock(&self.ctl))
    }

    /// Recorder sleep: returns early when a command arrives.
    pub fn wait_ctl(&self, timeout: Duration) {
        let g = lock(&self.ctl);
        let _ = self.ctl_cv.wait_timeout_while(g, timeout, |c| !c.pending());
    }
}
