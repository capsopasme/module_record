//! When the microphone may be live while the cut-off is on. Pure: the inputs are the audio mode
//! and the active recordings the framework reports, plus the clock; no I/O, so every rule is
//! unit-tested on the host.
//!
//! Open (system microphone mute lifted) only for:
//!
//! - a phone call: audio mode IN_CALL / CALL_REDIRECT, on any route (earpiece, speaker,
//!   Bluetooth, USB). RINGTONE and CALL_SCREENING (AI call answering) stay closed.
//! - a VoIP call: mode IN_COMMUNICATION / COMMUNICATION_REDIRECT *and* an app from MIC_CALL_APPS
//!   either records (not silenced) or holds a microphone-type foreground service. The service is
//!   what an app starts for a call (Android 14+ requires it for background capture): WeChat starts
//!   it as soon as it dials, but opens its recorder only once the other side answers and checks
//!   the system mute before that ("麦克风处于静音状态") — so the window opens while it rings.
//!   Voice messages (recorded in NORMAL mode, played without a microphone service) stay closed.
//!   When the app's recording and service stop while the mode is still a call mode (route
//!   change, codec restart) the window is held for VOIP_HOLD; when the mode drops back to NORMAL
//!   it closes at once.
//! - a voice input method: an app from MIC_IME_APPS records (not silenced); held IME_HOLD after
//!   its recording stops (stop/start between sentences), at most MIC_IME_MAX_S per continuous
//!   dictation, then closed until it stops. Assistant's dictation is in that list too: it only
//!   records while it listens, and by itself refuses to on the lock screen.
//!
//! Everything else stays closed: other apps, system components, recctl's own recorder.

use std::collections::HashSet;
use std::time::{Duration, Instant};

pub const MODE_RINGTONE: i32 = 1;
pub const MODE_IN_CALL: i32 = 2;
pub const MODE_IN_COMMUNICATION: i32 = 3;
pub const MODE_CALL_SCREENING: i32 = 4;
pub const MODE_CALL_REDIRECT: i32 = 5;
pub const MODE_COMMUNICATION_REDIRECT: i32 = 6;

pub const VOIP_HOLD: Duration = Duration::from_millis(1500);
pub const IME_HOLD: Duration = Duration::from_millis(1000);

/// One active recording (android.media.AudioRecordingConfiguration).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rec {
    pub uid: u32,
    /// MediaRecorder.AudioSource (1 MIC, 6 VOICE_RECOGNITION, 7 VOICE_COMMUNICATION, 1999 HOTWORD…)
    pub source: i32,
    /// silenced by the audio policy (concurrent capture): gets no audio anyway
    pub silenced: bool,
    /// AudioDeviceInfo type of the input device, 0 = unknown
    pub device: i32,
    pub session: i32,
    pub pkg: String,
}

pub fn app_id(uid: u32) -> u32 {
    uid % 100_000
}

/// The allow lists, resolved to app ids (the same for every user: main, work profile, clones).
#[derive(Clone, Debug, Default)]
pub struct Lists {
    pub call_apps: HashSet<u32>,
    pub ime_apps: HashSet<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Why {
    Off,
    Closed,
    Call,
    Voip(u32),
    Ime(u32),
}

impl Why {
    pub fn open(&self) -> bool {
        !matches!(self, Why::Closed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub why: Why,
    /// re-evaluate at this time even without new events (a hold or cap runs out)
    pub wake: Option<Instant>,
}

#[derive(Debug, Default)]
pub struct Gate {
    last: Option<Why>,
    voip_until: Option<Instant>,
    voip_uid: u32,
    ime_until: Option<Instant>,
    ime_uid: u32,
    ime_since: Option<Instant>,
    ime_capped: bool,
}

fn is_call_mode(mode: i32) -> bool {
    mode == MODE_IN_CALL || mode == MODE_CALL_REDIRECT
}

fn is_comm_mode(mode: i32) -> bool {
    mode == MODE_IN_COMMUNICATION || mode == MODE_COMMUNICATION_REDIRECT
}

pub fn mode_name(mode: i32) -> &'static str {
    match mode {
        0 => "NORMAL",
        MODE_RINGTONE => "RINGTONE",
        MODE_IN_CALL => "IN_CALL",
        MODE_IN_COMMUNICATION => "IN_COMMUNICATION",
        MODE_CALL_SCREENING => "CALL_SCREENING",
        MODE_CALL_REDIRECT => "CALL_REDIRECT",
        MODE_COMMUNICATION_REDIRECT => "COMMUNICATION_REDIRECT",
        _ => "?",
    }
}

impl Gate {
    pub fn reset(&mut self) {
        *self = Gate::default();
    }

    /// `mic_fgs`: uids holding a microphone-type foreground service.
    #[allow(clippy::too_many_arguments)]
    pub fn decide(
        &mut self,
        wanted: bool,
        mode: i32,
        recs: &[Rec],
        mic_fgs: &[u32],
        lists: &Lists,
        ime_max: Duration,
        now: Instant,
    ) -> Decision {
        let d = self.decide_inner(wanted, mode, recs, mic_fgs, lists, ime_max, now);
        self.last = Some(d.why.clone());
        d
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_inner(
        &mut self,
        wanted: bool,
        mode: i32,
        recs: &[Rec],
        mic_fgs: &[u32],
        lists: &Lists,
        ime_max: Duration,
        now: Instant,
    ) -> Decision {
        if !wanted {
            self.reset();
            return Decision {
                why: Why::Off,
                wake: None,
            };
        }
        let mut wake: Option<Instant> = None;
        let mut soonest = |t: Instant| {
            wake = Some(wake.map_or(t, |w: Instant| w.min(t)));
        };
        let live = |set: &HashSet<u32>| {
            recs.iter()
                .find(|r| !r.silenced && set.contains(&app_id(r.uid)))
                .map(|r| r.uid)
        };

        // ---- IME bookkeeping runs first, so its cap and hold keep counting during a call
        let ime_open = match live(&lists.ime_apps) {
            Some(uid) => {
                self.ime_until = None;
                self.ime_uid = uid;
                let since = *self.ime_since.get_or_insert(now);
                if !self.ime_capped && now.duration_since(since) >= ime_max {
                    self.ime_capped = true;
                    crate::info!(
                        "mic: voice input over {} s, closing until it stops",
                        ime_max.as_secs()
                    );
                }
                if self.ime_capped {
                    None
                } else {
                    soonest(since + ime_max);
                    Some(uid)
                }
            }
            None => {
                if matches!(self.last, Some(Why::Ime(_))) && self.ime_until.is_none() {
                    self.ime_until = Some(now + IME_HOLD);
                }
                match self.ime_until {
                    Some(t) if now < t && !self.ime_capped => {
                        soonest(t);
                        Some(self.ime_uid)
                    }
                    _ => {
                        self.ime_until = None;
                        self.ime_since = None;
                        self.ime_capped = false;
                        None
                    }
                }
            }
        };

        // ---- calls
        if is_call_mode(mode) {
            self.voip_until = None;
            return Decision {
                why: Why::Call,
                wake,
            };
        }
        if is_comm_mode(mode) {
            let in_call = live(&lists.call_apps).or_else(|| {
                mic_fgs
                    .iter()
                    .copied()
                    .find(|u| lists.call_apps.contains(&app_id(*u)))
            });
            if let Some(uid) = in_call {
                self.voip_until = None;
                self.voip_uid = uid;
                return Decision {
                    why: Why::Voip(uid),
                    wake,
                };
            }
            if matches!(self.last, Some(Why::Voip(_))) && self.voip_until.is_none() {
                self.voip_until = Some(now + VOIP_HOLD);
            }
            if let Some(t) = self.voip_until {
                if now < t {
                    soonest(t);
                    return Decision {
                        why: Why::Voip(self.voip_uid),
                        wake,
                    };
                }
            }
        }
        self.voip_until = None;

        if let Some(uid) = ime_open {
            return Decision {
                why: Why::Ime(uid),
                wake,
            };
        }
        Decision {
            why: Why::Closed,
            wake,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WX: u32 = 10_123;
    const IME: u32 = 10_321;
    const OTHER: u32 = 10_500;

    fn lists() -> Lists {
        Lists {
            call_apps: [WX].into_iter().collect(),
            ime_apps: [IME].into_iter().collect(),
        }
    }

    fn rec(uid: u32, source: i32) -> Rec {
        Rec {
            uid,
            source,
            silenced: false,
            device: 15,
            session: 1,
            pkg: String::new(),
        }
    }

    const MAX: Duration = Duration::from_secs(180);

    #[test]
    fn off_and_closed() {
        let mut g = Gate::default();
        let t = Instant::now();
        assert_eq!(g.decide(false, 2, &[], &[], &lists(), MAX, t).why, Why::Off);
        assert_eq!(
            g.decide(true, 0, &[], &[], &lists(), MAX, t).why,
            Why::Closed
        );
        // a random app or a system component recording: closed
        let r = [rec(OTHER, 1), rec(1000, 6), rec(0, 6)];
        assert_eq!(
            g.decide(true, 0, &r, &[], &lists(), MAX, t).why,
            Why::Closed
        );
    }

    #[test]
    fn phone_call_only_when_in_call() {
        let mut g = Gate::default();
        let t = Instant::now();
        assert_eq!(
            g.decide(true, MODE_RINGTONE, &[], &[], &lists(), MAX, t)
                .why,
            Why::Closed
        );
        assert_eq!(
            g.decide(
                true,
                MODE_CALL_SCREENING,
                &[rec(1000, 7)],
                &[],
                &lists(),
                MAX,
                t
            )
            .why,
            Why::Closed
        );
        assert_eq!(
            g.decide(true, MODE_IN_CALL, &[], &[], &lists(), MAX, t).why,
            Why::Call
        );
        assert_eq!(
            g.decide(true, MODE_CALL_REDIRECT, &[], &[], &lists(), MAX, t)
                .why,
            Why::Call
        );
        // hang up: closed at once, no hold
        let d = g.decide(true, 0, &[], &[], &lists(), MAX, t);
        assert_eq!(d.why, Why::Closed);
        assert_eq!(d.wake, None);
    }

    #[test]
    fn voip_needs_mode_and_allowed_app() {
        let mut g = Gate::default();
        let t = Instant::now();
        // voice message: NORMAL mode → closed
        assert_eq!(
            g.decide(true, 0, &[rec(WX, 1)], &[], &lists(), MAX, t).why,
            Why::Closed
        );
        // other app in communication mode → closed
        assert_eq!(
            g.decide(true, 3, &[rec(OTHER, 7)], &[], &lists(), MAX, t)
                .why,
            Why::Closed
        );
        // silenced recording does not count
        let mut s = rec(WX, 7);
        s.silenced = true;
        assert_eq!(
            g.decide(true, 3, &[s], &[], &lists(), MAX, t).why,
            Why::Closed
        );
        // WeChat call, also as a clone (user 999)
        assert_eq!(
            g.decide(true, 3, &[rec(WX, 7)], &[], &lists(), MAX, t).why,
            Why::Voip(WX)
        );
        let clone = 99_900_000 + WX;
        assert_eq!(
            g.decide(true, 3, &[rec(clone, 7)], &[], &lists(), MAX, t)
                .why,
            Why::Voip(clone)
        );
    }

    #[test]
    fn voip_microphone_service_opens_before_recording() {
        let mut g = Gate::default();
        let t = Instant::now();
        // WeChat dialing: communication mode + its microphone service, no recorder yet
        assert_eq!(
            g.decide(true, 3, &[], &[WX], &lists(), MAX, t).why,
            Why::Voip(WX)
        );
        // clone (user 999) too
        let clone = 99_900_000 + WX;
        let mut g2 = Gate::default();
        assert_eq!(
            g2.decide(true, 3, &[], &[clone], &lists(), MAX, t).why,
            Why::Voip(clone)
        );
        // answered: its recording takes over
        assert_eq!(
            g.decide(true, 3, &[rec(WX, 7)], &[WX], &lists(), MAX, t)
                .why,
            Why::Voip(WX)
        );
        // a microphone service in NORMAL mode (no call): closed
        let mut g3 = Gate::default();
        assert_eq!(
            g3.decide(true, 0, &[], &[WX], &lists(), MAX, t).why,
            Why::Closed
        );
        // another app's microphone service in communication mode: closed
        assert_eq!(
            g3.decide(true, 3, &[], &[OTHER], &lists(), MAX, t).why,
            Why::Closed
        );
        // hung up: service gone and mode NORMAL → closed at once
        let d = g.decide(true, 0, &[], &[], &lists(), MAX, t + Duration::from_secs(5));
        assert_eq!(d.why, Why::Closed);
        assert_eq!(d.wake, None);
    }

    #[test]
    fn voip_hold_only_while_mode_stays() {
        let mut g = Gate::default();
        let t = Instant::now();
        g.decide(true, 3, &[rec(WX, 7)], &[], &lists(), MAX, t);
        // recording restarts (route change): held
        let d = g.decide(
            true,
            3,
            &[],
            &[],
            &lists(),
            MAX,
            t + Duration::from_millis(100),
        );
        assert_eq!(d.why, Why::Voip(WX));
        assert_eq!(d.wake, Some(t + Duration::from_millis(100) + VOIP_HOLD));
        let d = g.decide(
            true,
            3,
            &[],
            &[],
            &lists(),
            MAX,
            t + Duration::from_millis(1700),
        );
        assert_eq!(d.why, Why::Closed);
        // back, then the call ends (mode NORMAL): closed immediately
        g.decide(
            true,
            3,
            &[rec(WX, 7)],
            &[],
            &lists(),
            MAX,
            t + Duration::from_secs(2),
        );
        let d = g.decide(true, 0, &[], &[], &lists(), MAX, t + Duration::from_secs(3));
        assert_eq!(d.why, Why::Closed);
        assert_eq!(d.wake, None);
    }

    #[test]
    fn ime_window_hold_and_cap() {
        let mut g = Gate::default();
        let t = Instant::now();
        let d = g.decide(true, 0, &[rec(IME, 6)], &[], &lists(), MAX, t);
        assert_eq!(d.why, Why::Ime(IME));
        assert_eq!(d.wake, Some(t + MAX));
        // between sentences
        let d = g.decide(true, 0, &[], &[], &lists(), MAX, t + Duration::from_secs(5));
        assert_eq!(d.why, Why::Ime(IME));
        let d = g.decide(
            true,
            0,
            &[rec(IME, 6)],
            &[],
            &lists(),
            MAX,
            t + Duration::from_millis(5500),
        );
        assert_eq!(d.why, Why::Ime(IME));
        // over the cap: closed while it keeps recording
        let d = g.decide(
            true,
            0,
            &[rec(IME, 6)],
            &[],
            &lists(),
            MAX,
            t + Duration::from_secs(181),
        );
        assert_eq!(d.why, Why::Closed);
        let d = g.decide(
            true,
            0,
            &[rec(IME, 6)],
            &[],
            &lists(),
            MAX,
            t + Duration::from_secs(200),
        );
        assert_eq!(d.why, Why::Closed);
        // stops, then a new dictation gets a fresh window
        let d = g.decide(
            true,
            0,
            &[],
            &[],
            &lists(),
            MAX,
            t + Duration::from_secs(201),
        );
        assert_eq!(d.why, Why::Closed);
        let d = g.decide(
            true,
            0,
            &[rec(IME, 6)],
            &[],
            &lists(),
            MAX,
            t + Duration::from_secs(202),
        );
        assert_eq!(d.why, Why::Ime(IME));
    }

    #[test]
    fn ime_hold_expires() {
        let mut g = Gate::default();
        let t = Instant::now();
        g.decide(true, 0, &[rec(IME, 6)], &[], &lists(), MAX, t);
        let d = g.decide(
            true,
            0,
            &[],
            &[],
            &lists(),
            MAX,
            t + Duration::from_millis(200),
        );
        assert_eq!(d.why, Why::Ime(IME));
        assert_eq!(d.wake, Some(t + Duration::from_millis(200) + IME_HOLD));
        let d = g.decide(
            true,
            0,
            &[],
            &[],
            &lists(),
            MAX,
            t + Duration::from_millis(1300),
        );
        assert_eq!(d.why, Why::Closed);
        assert_eq!(d.wake, None);
    }

    #[test]
    fn call_wins_over_ime() {
        let mut g = Gate::default();
        let t = Instant::now();
        g.decide(true, 0, &[rec(IME, 6)], &[], &lists(), MAX, t);
        assert_eq!(
            g.decide(true, 2, &[rec(IME, 6)], &[], &lists(), MAX, t).why,
            Why::Call
        );
        // empty lists: nothing but phone calls opens
        let empty = Lists::default();
        let mut g = Gate::default();
        assert_eq!(
            g.decide(true, 3, &[rec(WX, 7), rec(IME, 6)], &[], &empty, MAX, t)
                .why,
            Why::Closed
        );
        assert_eq!(g.decide(true, 2, &[], &[], &empty, MAX, t).why, Why::Call);
    }
}
