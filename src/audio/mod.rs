//! Capture sources: AAudio on the phone, a real-time WAV player for host tests.

pub mod aaudio;

use std::path::Path;
use std::time::{Duration, Instant};

pub trait Source: Send {
    /// Appends everything captured since the last call; never blocks.
    fn read_available(&mut self, out: &mut Vec<i16>) -> Result<usize, String>;
    fn capacity_ms(&self) -> u64;
    fn xruns(&self) -> i32;
    fn info_text(&self) -> String;
    fn info_json(&self) -> String;
}

impl Source for aaudio::AAudioSource {
    fn read_available(&mut self, out: &mut Vec<i16>) -> Result<usize, String> {
        aaudio::AAudioSource::read_available(self, out)
    }
    fn capacity_ms(&self) -> u64 {
        (self.info.capacity.max(0) as u64) * 1000 / 16_000
    }
    fn xruns(&self) -> i32 {
        aaudio::AAudioSource::xruns(self)
    }
    fn info_text(&self) -> String {
        self.info.text()
    }
    fn info_json(&self) -> String {
        self.info.json()
    }
}

/// Plays a WAV in (optionally accelerated) real time, looping. RECCTL_TEST_WAV / _SPEED.
/// The recorder timestamps each batch by back-dating from "now" at 16 kHz, which is exact for
/// a real microphone; with SPEED > 1 the wall times in the .jsonl are therefore meaningless.
pub struct WavClock {
    samples: Vec<i16>,
    pos: usize,
    started: Instant,
    delivered: u64,
    speed: f64,
    capacity: u64,
    dropped: i32,
}

impl WavClock {
    pub fn open(path: &Path, buffer_ms: u64) -> Result<WavClock, String> {
        let samples = crate::wav::read_16k_mono(path)?;
        if samples.is_empty() {
            return Err("empty WAV".into());
        }
        let speed = std::env::var("RECCTL_TEST_SPEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1.0f64);
        Ok(WavClock {
            samples,
            pos: 0,
            started: Instant::now(),
            delivered: 0,
            speed: speed.max(0.01),
            capacity: buffer_ms * 16,
            dropped: 0,
        })
    }
}

impl Source for WavClock {
    fn read_available(&mut self, out: &mut Vec<i16>) -> Result<usize, String> {
        let due = (self.started.elapsed().as_secs_f64() * self.speed * 16_000.0) as u64;
        let mut n = due.saturating_sub(self.delivered);
        if n > self.capacity {
            // like a real overrun: the oldest audio is gone
            self.delivered += n - self.capacity;
            self.pos = (self.pos + (n - self.capacity) as usize) % self.samples.len();
            n = self.capacity;
            self.dropped += 1;
        }
        for _ in 0..n {
            out.push(self.samples[self.pos]);
            self.pos = (self.pos + 1) % self.samples.len();
        }
        self.delivered += n;
        Ok(n as usize)
    }
    fn capacity_ms(&self) -> u64 {
        self.capacity / 16
    }
    fn xruns(&self) -> i32 {
        self.dropped
    }
    fn info_text(&self) -> String {
        format!("test-wav speed={} cap={}", self.speed, self.capacity)
    }
    fn info_json(&self) -> String {
        crate::json::Obj::new()
            .str("api", "test-wav")
            .float("speed", self.speed, 2)
            .build()
    }
}

/// Opens the configured source: the test WAV if RECCTL_TEST_WAV is set, else AAudio.
pub fn open(preset: &str, buffer_ms: u64) -> Result<Box<dyn Source>, String> {
    if let Some(p) = crate::paths::test_wav() {
        return Ok(Box::new(WavClock::open(&p, buffer_ms)?));
    }
    let cap = (buffer_ms * 16) as i32;
    Ok(Box::new(aaudio::AAudioSource::open(
        aaudio::preset_id(preset),
        cap,
    )?))
}

/// `recctl probe`: open the microphone the same way the recorder does, capture for a few
/// seconds with the same sleep-and-drain loop, and report what the system actually gave us.
pub fn probe(
    preset: &str,
    buffer_ms: u64,
    wake_ms: u64,
    secs: u64,
    wav_out: Option<&Path>,
) -> (bool, String) {
    let mut r = String::new();
    let ctx = std::fs::read_to_string("/proc/self/attr/current").unwrap_or_default();
    r.push_str(&format!(
        "uid={} selinux={}\n",
        crate::sys::uid(),
        ctx.trim_end_matches(['\0', '\n'])
    ));
    r.push_str(&format!(
        "mic_cutoff_flag={}\n",
        crate::paths::mic_flag().exists() as i32
    ));
    let t0 = Instant::now();
    let mut src = match open(preset, buffer_ms) {
        Ok(s) => s,
        Err(e) => {
            r.push_str(&format!("open=FAIL {e}\nverdict=打开失败：{e}\n"));
            return (false, r);
        }
    };
    r.push_str(&format!(
        "open=OK {} ms\nstream={}\n",
        t0.elapsed().as_millis(),
        src.info_text()
    ));
    let wake = wake_ms.min(src.capacity_ms() / 3).max(20);
    let mut buf: Vec<i16> = Vec::with_capacity((secs * 16_000 + 32_000) as usize);
    let start = Instant::now();
    let mut wakes = 0u32;
    let mut err = None;
    while start.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_millis(wake));
        wakes += 1;
        if let Err(e) = src.read_available(&mut buf) {
            err = Some(e);
            break;
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let expected = (elapsed * 16_000.0) as u64;
    let got = buf.len() as u64;
    let (mut sum, mut peak, mut zero_hops, mut hops) = (0f64, 0i32, 0u64, 0u64);
    for h in buf.chunks_exact(crate::vad::HOP) {
        let (db, pk) = crate::vad::level(h);
        hops += 1;
        if pk == 0 {
            zero_hops += 1;
        } else {
            sum += 10f64.powf(db as f64 / 10.0);
        }
        peak = peak.max(pk);
    }
    let avg_db = if hops > zero_hops {
        10.0 * (sum / (hops - zero_hops) as f64).log10()
    } else {
        f64::NEG_INFINITY
    };
    r.push_str(&format!(
        "wake_ms={wake} wakes={wakes} frames={got} expected={expected} ({:.0}%) xruns={}\n",
        if expected > 0 {
            got as f64 * 100.0 / expected as f64
        } else {
            0.0
        },
        src.xruns()
    ));
    r.push_str(&format!(
        "level_avg_dbfs={avg_db:.1} peak_dbfs={:.1} zero_hops={:.0}%\n",
        if peak > 0 {
            20.0 * (peak as f64 / 32768.0).log10()
        } else {
            f64::NEG_INFINITY
        },
        if hops > 0 {
            zero_hops as f64 * 100.0 / hops as f64
        } else {
            100.0
        }
    ));
    if let Some(p) = wav_out {
        match crate::wav::write_mono16(p, 16_000, &buf) {
            Ok(()) => r.push_str(&format!("wav={}\n", p.display())),
            Err(e) => r.push_str(&format!("wav=FAIL {e}\n")),
        }
    }
    let ok;
    let verdict = if let Some(e) = err {
        ok = false;
        format!("采集中断：{e}")
    } else if got < expected / 2 {
        ok = false;
        "数据不足一半：流被节流或断开".to_string()
    } else if hops > 0 && zero_hops == hops {
        ok = false;
        "全部为零：被系统静音（麦克风断流 / 通话 / 音频策略）".to_string()
    } else {
        ok = true;
        "正常：能以 root 读到真实麦克风数据".to_string()
    };
    r.push_str(&format!("verdict={verdict}\n"));
    (ok, r)
}
