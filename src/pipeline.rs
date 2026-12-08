//! Hop-by-hop processing: zero-signal detection → (optional) level gate → VAD → hysteresis
//! segmenter (pre-roll / min-speech / hangover) → a `Sink` that encodes and stores.
//!
//! Everything here is deterministic and clock-free (wall times are passed in), so the same code
//! runs live, on a WAV file (`recctl encode`) and in tests.

use crate::vad::{level, VadEngine, HOP, HOP_MS};
use std::collections::VecDeque;

pub trait Sink {
    /// A speech segment starts; its first sample was captured at `wall_ms`.
    fn begin(&mut self, wall_ms: i64);
    /// Segment audio (16 kHz mono), in order.
    fn audio(&mut self, samples: &[i16]);
    /// The segment ends; its last sample was captured just before `wall_end_ms`.
    fn end(&mut self, wall_end_ms: i64, avg_prob: f32, peak_dbfs: f32);
}

#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub start: f32,
    pub end: f32,
    pub min_speech_hops: usize,
    pub pre_roll_hops: usize,
    pub hangover_hops: usize,
    /// skip VAD inference while silent and below this level (None = off)
    pub gate_dbfs: Option<f32>,
    /// all-zero samples for this many hops → `silenced`
    pub zero_hops: usize,
}

impl Params {
    pub fn from_config(c: &crate::config::Config) -> Params {
        let hops = |ms: i64| ((ms + HOP_MS - 1) / HOP_MS).max(0) as usize;
        let continuous = c.text("VAD") == "continuous";
        let gate = c.int("GATE_DBFS");
        Params {
            start: c.float("VAD_START") as f32,
            end: c.float("VAD_END") as f32,
            min_speech_hops: if continuous {
                1
            } else {
                hops(c.int("MIN_SPEECH_MS")).max(1)
            },
            pre_roll_hops: if continuous {
                0
            } else {
                hops(c.int("PRE_ROLL_MS"))
            },
            hangover_hops: hops(c.int("HANGOVER_MS")).max(1),
            gate_dbfs: if continuous || gate == 0 {
                None
            } else {
                Some(gate as f32)
            },
            zero_hops: hops(2000),
        }
    }
}

/// Probabilities that hover between the thresholds may keep a candidate open this long.
const PENDING_CAP_HOPS: usize = 2000 / HOP_MS as usize;
/// Hops replayed into a cold VAD before it is trusted again (~256 ms).
const WARMUP_HOPS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Silence,
    Pending,
    Speech,
    Hangover,
}

struct HopRec {
    s: [i16; HOP],
    wall_ms: i64,
    prob: f32,
    db: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// input became all-zero (muted by policy, privacy toggle, call) at wall time
    Silenced(i64),
    /// real signal again
    Restored(i64),
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Counters {
    pub hops: u64,
    pub vad_calls: u64,
    pub gated: u64,
    pub segments: u64,
}

pub struct Pipeline<S: Sink> {
    vad: Box<dyn VadEngine>,
    pub sink: S,
    p: Params,
    carry: Vec<i16>,
    state: State,
    ring: VecDeque<HopRec>,
    pending_hops: usize,
    pending_above: usize,
    silent_hops: usize,
    vad_cold: bool,
    zero_run: usize,
    silenced: bool,
    signals: Vec<Signal>,
    seg_prob: f64,
    seg_hops: u64,
    seg_peak: f32,
    last_end_ms: i64,
    pub counters: Counters,
}

impl<S: Sink> Pipeline<S> {
    pub fn new(vad: Box<dyn VadEngine>, sink: S, p: Params) -> Self {
        Pipeline {
            vad,
            sink,
            p,
            carry: Vec::with_capacity(HOP),
            state: State::Silence,
            ring: VecDeque::with_capacity(p.pre_roll_hops + PENDING_CAP_HOPS + 2),
            pending_hops: 0,
            pending_above: 0,
            silent_hops: 0,
            vad_cold: true,
            zero_run: 0,
            silenced: false,
            signals: Vec::new(),
            seg_prob: 0.0,
            seg_hops: 0,
            seg_peak: f32::NEG_INFINITY,
            last_end_ms: 0,
            counters: Counters::default(),
        }
    }

    pub fn vad_name(&self) -> String {
        self.vad.name()
    }

    pub fn in_speech(&self) -> bool {
        matches!(self.state, State::Speech | State::Hangover)
    }

    #[cfg(test)]
    pub fn silenced(&self) -> bool {
        self.silenced
    }

    pub fn take_signals(&mut self) -> Vec<Signal> {
        std::mem::take(&mut self.signals)
    }

    /// Feeds captured samples; `wall_end_ms` = capture time of the sample after the last one.
    pub fn push(&mut self, samples: &[i16], wall_end_ms: i64) {
        let total = self.carry.len() + samples.len();
        let first_ms = wall_end_ms - (total as i64 * 1000) / 16_000;
        let mut offset = 0usize; // in the virtual buffer carry ++ samples
        let mut hop = [0i16; HOP];
        let mut src = samples;
        if !self.carry.is_empty() {
            let need = HOP - self.carry.len();
            if src.len() < need {
                self.carry.extend_from_slice(src);
                return;
            }
            hop[..self.carry.len()].copy_from_slice(&self.carry);
            hop[self.carry.len()..].copy_from_slice(&src[..need]);
            src = &src[need..];
            self.carry.clear();
            self.hop(&hop, first_ms);
            offset += HOP;
        }
        let mut chunks = src.chunks_exact(HOP);
        for c in &mut chunks {
            hop.copy_from_slice(c);
            self.hop(&hop, first_ms + (offset as i64 * 1000) / 16_000);
            offset += HOP;
        }
        self.carry.extend_from_slice(chunks.remainder());
    }

    fn hop(&mut self, s: &[i16; HOP], wall_ms: i64) {
        self.counters.hops += 1;
        let (db, peak) = level(s);

        if peak == 0 {
            self.zero_run += 1;
            if !self.silenced && self.zero_run >= self.p.zero_hops {
                self.silenced = true;
                self.signals.push(Signal::Silenced(wall_ms));
            }
        } else {
            if self.silenced {
                self.silenced = false;
                self.signals.push(Signal::Restored(wall_ms));
            }
            self.zero_run = 0;
        }

        let quiet = self.state == State::Silence && self.p.gate_dbfs.is_some_and(|g| db < g);
        let prob = if quiet {
            self.vad_cold = true;
            self.counters.gated += 1;
            0.0
        } else {
            if self.vad_cold {
                // re-prime the recurrent state with the recent (quiet) context
                let n = self.ring.len().min(WARMUP_HOPS);
                for i in self.ring.len() - n..self.ring.len() {
                    let h = self.ring[i].s;
                    self.vad.prob(&h);
                    self.counters.vad_calls += 1;
                }
                self.vad_cold = false;
            }
            self.counters.vad_calls += 1;
            self.vad.prob(s)
        };

        let rec = HopRec {
            s: *s,
            wall_ms,
            prob,
            db,
        };
        let end_ms = wall_ms + HOP_MS;
        match self.state {
            State::Silence => {
                self.ring.push_back(rec);
                if prob >= self.p.start {
                    self.state = State::Pending;
                    self.pending_hops = 1;
                    self.pending_above = 1;
                    if self.pending_above >= self.p.min_speech_hops {
                        self.promote();
                    }
                } else {
                    self.trim_ring(self.p.pre_roll_hops.max(WARMUP_HOPS));
                }
            }
            State::Pending => {
                self.ring.push_back(rec);
                self.pending_hops += 1;
                if prob >= self.p.start {
                    self.pending_above += 1;
                }
                if self.pending_above >= self.p.min_speech_hops {
                    self.promote();
                } else if prob < self.p.end || self.pending_hops > PENDING_CAP_HOPS {
                    self.state = State::Silence;
                    self.trim_ring(self.p.pre_roll_hops.max(WARMUP_HOPS));
                }
            }
            State::Speech | State::Hangover => {
                self.emit(&rec);
                if prob >= self.p.end {
                    self.state = State::Speech;
                    self.silent_hops = 0;
                } else {
                    self.state = State::Hangover;
                    self.silent_hops += 1;
                    if self.silent_hops >= self.p.hangover_hops {
                        self.finish_segment(end_ms);
                    }
                }
            }
        }
        self.last_end_ms = end_ms;
    }

    fn trim_ring(&mut self, keep: usize) {
        while self.ring.len() > keep {
            self.ring.pop_front();
        }
    }

    fn promote(&mut self) {
        let keep = (self.p.pre_roll_hops + self.pending_hops).min(self.ring.len());
        self.trim_ring(keep);
        let start = self
            .ring
            .front()
            .map(|h| h.wall_ms)
            .unwrap_or(self.last_end_ms);
        self.sink.begin(start);
        self.seg_prob = 0.0;
        self.seg_hops = 0;
        self.seg_peak = f32::NEG_INFINITY;
        let hops: Vec<HopRec> = self.ring.drain(..).collect();
        for h in &hops {
            self.emit(h);
        }
        self.state = State::Speech;
        self.silent_hops = 0;
    }

    fn emit(&mut self, h: &HopRec) {
        self.sink.audio(&h.s);
        self.seg_prob += h.prob as f64;
        self.seg_hops += 1;
        self.seg_peak = self.seg_peak.max(h.db);
    }

    fn finish_segment(&mut self, end_ms: i64) {
        let avg = if self.seg_hops > 0 {
            (self.seg_prob / self.seg_hops as f64) as f32
        } else {
            0.0
        };
        self.sink.end(end_ms, avg, self.seg_peak);
        self.counters.segments += 1;
        self.state = State::Silence;
        self.silent_hops = 0;
        self.ring.clear();
    }

    /// The capture stream broke (reconnect, pause): end an open segment and forget context.
    pub fn discontinuity(&mut self) {
        if self.in_speech() {
            let end = self.last_end_ms;
            self.finish_segment(end);
        }
        self.state = State::Silence;
        self.ring.clear();
        self.carry.clear();
        self.pending_hops = 0;
        self.pending_above = 0;
        self.vad_cold = true;
        self.zero_run = 0;
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Returns scripted probabilities: hop i → script[i].
    pub struct Scripted(pub Vec<f32>, pub usize);
    impl VadEngine for Scripted {
        fn prob(&mut self, _hop: &[i16]) -> f32 {
            let p = self.0.get(self.1).copied().unwrap_or(0.0);
            self.1 += 1;
            p
        }
        fn name(&self) -> String {
            "scripted".into()
        }
    }

    #[derive(Default)]
    pub struct Rec {
        pub segs: Vec<(i64, i64, usize)>, // (start, end, samples)
        cur: Option<(i64, usize)>,
    }
    impl Sink for Rec {
        fn begin(&mut self, w: i64) {
            assert!(self.cur.is_none());
            self.cur = Some((w, 0));
        }
        fn audio(&mut self, s: &[i16]) {
            self.cur.as_mut().unwrap().1 += s.len();
        }
        fn end(&mut self, w: i64, _p: f32, _d: f32) {
            let (s, n) = self.cur.take().unwrap();
            self.segs.push((s, w, n));
        }
    }

    fn params() -> Params {
        Params {
            start: 0.5,
            end: 0.3,
            min_speech_hops: 3,
            pre_roll_hops: 2,
            hangover_hops: 4,
            gate_dbfs: None,
            zero_hops: 125,
        }
    }

    fn noise() -> Vec<i16> {
        (0..HOP).map(|i| ((i * 7919) % 200) as i16 - 100).collect()
    }

    fn run(script: Vec<f32>, p: Params) -> Rec {
        let n = script.len();
        let mut pl = Pipeline::new(Box::new(Scripted(script, 0)), Rec::default(), p);
        let hop = noise();
        for i in 0..n {
            pl.push(&hop, (i as i64 + 1) * 16);
        }
        pl.discontinuity();
        pl.sink
    }

    #[test]
    fn preroll_min_speech_hangover() {
        // silence ×10, speech ×6, silence ×10
        let mut s = vec![0.0; 10];
        s.extend([0.9; 6]);
        s.extend([0.0; 10]);
        let r = run(s, params());
        assert_eq!(r.segs.len(), 1);
        let (start, end, n) = r.segs[0];
        // 2 hops pre-roll before hop 10
        assert_eq!(start, 8 * 16);
        // speech ends after hop 15; 4 hops hangover → ends at end of hop 19
        assert_eq!(end, 20 * 16);
        assert_eq!(n, 12 * HOP);
    }

    #[test]
    fn short_blip_is_ignored_and_dips_survive() {
        let mut s = vec![0.0; 5];
        s.extend([0.9, 0.9]); // 2 hops < min 3
        s.extend([0.0; 10]);
        s.extend([0.9, 0.4, 0.9, 0.9]); // dip between thresholds keeps the candidate
        s.extend([0.2; 3]); // shorter than hangover
        s.extend([0.9; 2]);
        s.extend([0.0; 10]);
        let r = run(s, params());
        assert_eq!(r.segs.len(), 1, "{:?}", r.segs);
        assert_eq!(r.segs[0].0, 15 * 16);
    }

    #[test]
    fn split_pushes_equal_whole_pushes() {
        let mut script = vec![0.0; 20];
        script.extend([0.95; 30]);
        script.extend([0.0; 20]);
        let n = script.len();
        let mut pl = Pipeline::new(
            Box::new(Scripted(script.clone(), 0)),
            Rec::default(),
            params(),
        );
        let all: Vec<i16> = (0..n).flat_map(|_| noise()).collect();
        let mut pos = 0;
        let mut t = 0i64;
        for (k, step) in [100usize, 1, 255, 513, 7, 4000].iter().cycle().enumerate() {
            if pos >= all.len() || k > 10_000 {
                break;
            }
            let e = (pos + step).min(all.len());
            t = (e as i64 * 1000) / 16000;
            pl.push(&all[pos..e], t);
            pos = e;
        }
        let _ = t;
        pl.discontinuity();
        let whole = run(script, params());
        assert_eq!(pl.sink.segs.len(), whole.segs.len());
        assert_eq!(pl.sink.segs[0].2, whole.segs[0].2);
        assert!((pl.sink.segs[0].0 - whole.segs[0].0).abs() <= 1);
    }

    #[test]
    fn gate_skips_inference_and_zero_detection() {
        let mut p = params();
        p.gate_dbfs = Some(-50.0);
        p.zero_hops = 10;
        let mut pl = Pipeline::new(Box::new(Scripted(vec![0.0; 1000], 0)), Rec::default(), p);
        let zeros = [0i16; HOP];
        for i in 0..20 {
            pl.push(&zeros, i * 16);
        }
        assert!(pl.silenced());
        assert_eq!(pl.counters.vad_calls, 0);
        assert_eq!(pl.take_signals().len(), 1);
        let loud: Vec<i16> = (0..HOP)
            .map(|i| ((i as f32 * 0.2).sin() * 8000.0) as i16)
            .collect();
        pl.push(&loud, 400);
        assert!(!pl.silenced());
        assert!(matches!(pl.take_signals()[0], Signal::Restored(_)));
        // warm-up replays the ring (≤ 16 hops) plus the current hop
        assert!(pl.counters.vad_calls >= 2 && pl.counters.vad_calls <= 17);
    }

    #[test]
    fn discontinuity_closes_open_segment() {
        let mut pl = Pipeline::new(
            Box::new(Scripted(vec![0.9; 100], 0)),
            Rec::default(),
            params(),
        );
        for i in 0..10 {
            pl.push(&noise(), (i + 1) * 16);
        }
        assert!(pl.in_speech());
        pl.discontinuity();
        assert_eq!(pl.sink.segs.len(), 1);
        assert!(!pl.in_speech());
    }
}
