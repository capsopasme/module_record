//! Speech segments → Opus in Ogg files + a JSON-lines index with wall-clock times.
//!
//! Layout: OUT_DIR/2026-12-08/20261208_140211.opus + .jsonl (".part" while being written).
//! Within a file only speech is kept; consecutive segments are separated by GAP_MS of silence.
//! A new file starts after SPLIT_SILENCE_MIN of silence, at local midnight, or when the current
//! one reaches MAX_FILE_MIN of audio / MAX_FILE_MB.
//!
//! Files are written directly on the lower file system (/data/media/0, not the /sdcard FUSE
//! view: no MediaProvider wake-ups per write) with the owner and mode of their parent directory,
//! so file managers and MTP see them like any other file.

use crate::codec::ogg::{self, OggWriter};
use crate::codec::opus::{self, Encoder};
use crate::json::Obj;
use crate::pipeline::Sink;
use crate::timefmt::{self, iso};
use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

const RATE: u64 = 16_000;
const MAX_PENDING_LINES: usize = 200;
const FLUSH_BYTES: usize = 128 * 1024;

#[derive(Clone, Debug)]
pub struct StoreParams {
    pub out_dir: PathBuf,
    pub split_silence_ms: i64,
    pub max_file_samples: u64,
    pub max_file_bytes: u64,
    pub flush_ms: u64,
    pub gap_samples: usize,
    pub opus: opus::Params,
    pub session: String,
    pub vad_name: String,
    /// extra JSON object stored in each file's first line (capture parameters etc.)
    pub meta_json: String,
}

impl StoreParams {
    pub fn from_config(
        c: &crate::config::Config,
        session: String,
        vad_name: String,
        meta_json: String,
    ) -> Self {
        StoreParams {
            out_dir: PathBuf::from(c.text("OUT_DIR")),
            split_silence_ms: c.int("SPLIT_SILENCE_MIN") * 60_000,
            max_file_samples: c.int("MAX_FILE_MIN") as u64 * 60 * RATE,
            max_file_bytes: c.int("MAX_FILE_MB") as u64 * 1024 * 1024,
            flush_ms: c.int("FLUSH_S") as u64 * 1000,
            gap_samples: (c.int("GAP_MS") as u64 * RATE / 1000) as usize,
            opus: opus::Params {
                bitrate: c.int("BITRATE_KBPS") as i32 * 1000,
                complexity: c.int("COMPLEXITY") as i32,
                frame_ms: c.int("FRAME_MS") as u32,
                dtx: c.text("VAD") == "continuous",
            },
            session,
            vad_name,
            meta_json,
        }
    }
}

#[derive(Default, Clone, Debug)]
pub struct StoreStats {
    pub files: u32,
    pub bytes: u64,
    pub speech_ms: u64,
    pub segments: u64,
    pub marks: u32,
    pub current: String,
}

struct OpenFile {
    base: PathBuf,
    ogg: OggWriter,
    jsonl: File,
    jbuf: String,
    /// 16 kHz samples encoded into this file (incl. gaps and padding)
    samples: u64,
    day: u32,
    segs: u32,
    next_day_check: u64,
}

struct Seg {
    wall_start: i64,
    audio_start: u64,
    gap_before: Option<i64>,
    seq: u32,
    continued: bool,
}

pub struct Storage {
    p: StoreParams,
    enc: Encoder,
    frame: usize,
    fifo: Vec<i16>,
    file: Option<OpenFile>,
    seg: Option<Seg>,
    last_end_ms: Option<i64>,
    pending: Vec<String>,
    closed_bytes: u64,
    dirty_since: Option<Instant>,
    owner: Option<(u32, u32)>,
    pub stats: StoreStats,
    /// first write error; the recorder stops on it
    pub error: Option<String>,
    pub closed: Vec<PathBuf>,
}

impl Storage {
    pub fn new(p: StoreParams) -> Result<Storage, String> {
        let enc = Encoder::new(p.opus)?;
        let frame = enc.frame_samples();
        let owner = owner_of(&p.out_dir);
        Ok(Storage {
            p,
            enc,
            frame,
            fifo: Vec::with_capacity(2048),
            file: None,
            seg: None,
            last_end_ms: None,
            pending: Vec::new(),
            closed_bytes: 0,
            dirty_since: None,
            owner,
            stats: StoreStats::default(),
            error: None,
            closed: Vec::new(),
        })
    }

    fn fail(&mut self, what: &str, e: impl std::fmt::Display) {
        if self.error.is_none() {
            let msg = format!("{what}: {e}");
            crate::error!("storage {msg}");
            self.error = Some(msg);
        }
    }

    pub fn refresh_stats(&mut self) {
        self.stats.bytes =
            self.closed_bytes + self.file.as_ref().map(|f| f.ogg.bytes()).unwrap_or(0);
    }

    fn unique_base(dir: &Path, stamp: &str) -> PathBuf {
        let mut n = 1;
        loop {
            let name = if n == 1 {
                stamp.to_string()
            } else {
                format!("{stamp}_{n}")
            };
            let b = dir.join(&name);
            let taken = ["opus", "opus.part", "jsonl", "jsonl.part"]
                .iter()
                .any(|e| b.with_extension(e).exists());
            if !taken {
                return b;
            }
            n += 1;
        }
    }

    fn open_file(&mut self, wall: i64) -> io::Result<()> {
        let (day, stamp) = timefmt::file_stamp(wall);
        let dir = self.p.out_dir.join(&day);
        ensure_dir(&dir)?;
        let base = Self::unique_base(&dir, &stamp);
        let opus_path = base.with_extension("opus.part");
        let tags = ogg::opus_tags(
            &opus::version(),
            &[
                format!("ENCODER=recctl {}", crate::paths::VERSION),
                format!("RECCTL_START={}", iso(wall)),
                format!("RECCTL_SESSION={}", self.p.session),
            ],
        );
        let serial = (wall as u32) ^ std::process::id().rotate_left(16);
        let og = OggWriter::create(
            &opus_path,
            serial,
            &ogg::opus_head(self.enc.pre_skip(), RATE as u32),
            &tags,
        )?;
        let jpath = base.with_extension("jsonl.part");
        let jsonl = File::options().write(true).create_new(true).open(&jpath)?;
        self.apply_owner(&opus_path);
        self.apply_owner(&jpath);
        let mut jbuf = Obj::new()
            .str("type", "file")
            .int("v", 1)
            .str("recctl", crate::paths::VERSION)
            .str("session", &self.p.session)
            .str("start", &iso(wall))
            .int("rate", RATE as i64)
            .int("bitrate", self.p.opus.bitrate as i64)
            .int("frame_ms", self.p.opus.frame_ms as i64)
            .int("complexity", self.p.opus.complexity as i64)
            .int("pre_skip", self.enc.pre_skip() as i64)
            .str("vad", &self.p.vad_name)
            .int("gap_ms", (self.p.gap_samples as u64 * 1000 / RATE) as i64)
            .raw(
                "capture",
                if self.p.meta_json.is_empty() {
                    "{}"
                } else {
                    &self.p.meta_json
                },
            )
            .build();
        jbuf.push('\n');
        for l in self.pending.drain(..) {
            jbuf.push_str(&l);
            jbuf.push('\n');
        }
        self.stats.files += 1;
        // the final name; while recording the file on disk carries an extra ".part"
        self.stats.current = base.with_extension("opus").to_string_lossy().into_owned();
        crate::info!("new file {}", base.display());
        self.file = Some(OpenFile {
            base,
            ogg: og,
            jsonl,
            jbuf,
            samples: 0,
            day: timefmt::day_key(wall),
            segs: 0,
            next_day_check: 60 * RATE,
        });
        self.mark_dirty();
        Ok(())
    }

    fn apply_owner(&self, path: &Path) {
        if let Some((u, g)) = self.owner {
            let _ = std::os::unix::fs::chown(path, Some(u), Some(g));
        }
        let _ = fs::set_permissions(path, Permissions::from_mode(0o664));
    }

    fn close_file(&mut self, reason: &str, wall: i64) {
        let Some(mut f) = self.file.take() else {
            return;
        };
        let end = Obj::new()
            .str("type", "end")
            .str("wall", &iso(wall))
            .str("reason", reason)
            .int("audio_ms", (f.samples * 1000 / RATE) as i64)
            .int("segments", f.segs as i64)
            .build();
        f.jbuf.push_str(&end);
        f.jbuf.push('\n');
        let bytes = f.ogg.bytes();
        let r = f.ogg.finalize().and_then(|_| {
            f.jsonl.write_all(f.jbuf.as_bytes())?;
            f.jsonl.sync_all()
        });
        if let Err(e) = r {
            self.fail("finalize", e);
        }
        for (from, to) in [("opus.part", "opus"), ("jsonl.part", "jsonl")] {
            if let Err(e) = fs::rename(f.base.with_extension(from), f.base.with_extension(to)) {
                self.fail("rename", e);
            }
        }
        self.closed_bytes += bytes;
        self.closed.push(f.base.with_extension("opus"));
        self.stats.current.clear();
        self.dirty_since = None;
        crate::info!(
            "closed {} ({reason}, {} s audio)",
            f.base.display(),
            f.samples / RATE
        );
    }

    fn mark_dirty(&mut self) {
        if self.dirty_since.is_none() {
            self.dirty_since = Some(Instant::now());
        }
    }

    fn encode_frames(&mut self) {
        while self.fifo.len() >= self.frame && self.error.is_none() {
            let r = self.enc.encode(&self.fifo[..self.frame]);
            match r {
                Ok(pkt) => {
                    if let Some(f) = self.file.as_mut() {
                        f.ogg.add_packet(pkt, self.frame as u64 * 3);
                        f.samples += self.frame as u64;
                    }
                }
                Err(e) => {
                    self.fail("encode", e);
                    return;
                }
            }
            self.fifo.drain(..self.frame);
            self.mark_dirty();
            if self.seg.is_some() {
                self.check_split();
            }
        }
    }

    /// Long continuous speech: rotate mid-segment at a frame boundary.
    fn check_split(&mut self) {
        let (Some(f), Some(s)) = (self.file.as_mut(), self.seg.as_ref()) else {
            return;
        };
        let seg_samples = f.samples - s.audio_start;
        let now = s.wall_start + (seg_samples * 1000 / RATE) as i64;
        let mut reason = None;
        if f.samples >= self.p.max_file_samples {
            reason = Some("max_len");
        } else if f.ogg.bytes() >= self.p.max_file_bytes {
            reason = Some("max_size");
        } else if f.samples >= f.next_day_check {
            f.next_day_check = f.samples + 60 * RATE;
            if timefmt::day_key(now) != f.day {
                reason = Some("day");
            }
        }
        let Some(reason) = reason else { return };
        self.write_seg_record(now, f64::NAN, f32::NAN, 0);
        self.close_file(reason, now);
        if let Err(e) = self.open_file(now) {
            self.fail("open", e);
            return;
        }
        let f = self.file.as_mut().unwrap();
        f.segs += 1;
        self.seg = Some(Seg {
            wall_start: now,
            audio_start: 0,
            gap_before: Some(0),
            seq: f.segs,
            continued: true,
        });
    }

    /// Writes the record of the open segment and clears it. `extra` = samples still in the FIFO.
    fn write_seg_record(&mut self, wall_end: i64, avg_prob: f64, peak: f32, extra: u64) {
        let (Some(f), Some(s)) = (self.file.as_mut(), self.seg.take()) else {
            return;
        };
        let audio_end = f.samples + extra;
        let mut o = Obj::new()
            .str("type", "speech")
            .int("seq", s.seq as i64)
            .str("wall_start", &iso(s.wall_start))
            .str("wall_end", &iso(wall_end))
            .int("audio_start_ms", (s.audio_start * 1000 / RATE) as i64)
            .int("audio_end_ms", (audio_end * 1000 / RATE) as i64);
        o = match s.gap_before {
            Some(g) => o.int("gap_before_ms", g),
            None => o.null("gap_before_ms"),
        };
        o = o
            .float("avg_prob", avg_prob, 3)
            .float("peak_dbfs", peak as f64, 1);
        if s.continued {
            o = o.int("continued", 1);
        }
        f.jbuf.push_str(&o.build());
        f.jbuf.push('\n');
        self.stats.speech_ms += (audio_end - s.audio_start) * 1000 / RATE;
    }

    fn push_line(&mut self, line: String) {
        if let Some(f) = self.file.as_mut() {
            f.jbuf.push_str(&line);
            f.jbuf.push('\n');
            self.mark_dirty();
        } else if self.pending.len() < MAX_PENDING_LINES {
            self.pending.push(line);
        }
    }

    pub fn event(&mut self, kind: &str, detail: &str, wall: i64) {
        let l = Obj::new()
            .str("type", "event")
            .str("wall", &iso(wall))
            .str("kind", kind)
            .str("detail", detail)
            .build();
        self.push_line(l);
    }

    pub fn mark(&mut self, note: &str, wall: i64) {
        let audio = self.file.as_ref().map(|f| {
            f.samples
                + if self.seg.is_some() {
                    self.fifo.len() as u64
                } else {
                    0
                }
        });
        let mut o = Obj::new().str("type", "mark").str("wall", &iso(wall));
        o = match audio {
            Some(a) => o.int("audio_ms", (a * 1000 / RATE) as i64),
            None => o.null("audio_ms"),
        };
        self.push_line(o.str("note", note).build());
        self.stats.marks += 1;
    }

    /// Writes buffered data when it has waited FLUSH_S, exceeds 128 KiB, or `force`.
    pub fn maybe_flush(&mut self, force: bool) {
        let Some(since) = self.dirty_since else {
            return;
        };
        let Some(f) = self.file.as_mut() else {
            self.dirty_since = None;
            return;
        };
        let due = force
            || since.elapsed().as_millis() as u64 >= self.p.flush_ms
            || f.ogg.buffered() + f.jbuf.len() >= FLUSH_BYTES;
        if !due {
            return;
        }
        let r = f.ogg.flush(true).and_then(|_| {
            if !f.jbuf.is_empty() {
                f.jsonl.write_all(f.jbuf.as_bytes())?;
                f.jbuf.clear();
                f.jsonl.sync_data()?;
            }
            Ok(())
        });
        self.dirty_since = None;
        if let Err(e) = r {
            self.fail("write", e);
        }
    }

    /// Ends the session: closes the open file.
    pub fn finish(&mut self, reason: &str, wall: i64) {
        if self.seg.is_some() {
            self.end(wall, f32::NAN, f32::NAN);
        }
        self.close_file(reason, wall);
        self.refresh_stats();
    }
}

impl Sink for Storage {
    fn begin(&mut self, wall: i64) {
        if self.error.is_some() {
            return;
        }
        let gap = self.last_end_ms.map(|e| (wall - e).max(0));
        if let Some(f) = &self.file {
            let reason =
                if self.p.split_silence_ms > 0 && gap.unwrap_or(0) >= self.p.split_silence_ms {
                    Some("silence")
                } else if timefmt::day_key(wall) != f.day {
                    Some("day")
                } else if f.samples >= self.p.max_file_samples {
                    Some("max_len")
                } else if f.ogg.bytes() >= self.p.max_file_bytes {
                    Some("max_size")
                } else {
                    None
                };
            if let Some(r) = reason {
                let at = self.last_end_ms.unwrap_or(wall);
                self.close_file(r, at);
            }
        }
        if self.file.is_none() {
            if let Err(e) = self.open_file(wall) {
                self.fail("open", e);
                return;
            }
        } else if self.p.gap_samples > 0 {
            let frames = self.p.gap_samples.div_ceil(self.frame);
            self.fifo.resize(self.fifo.len() + frames * self.frame, 0);
            self.encode_frames();
        }
        let f = self.file.as_mut().unwrap();
        f.segs += 1;
        let seg = Seg {
            wall_start: wall,
            audio_start: f.samples,
            gap_before: gap,
            seq: f.segs,
            continued: false,
        };
        self.seg = Some(seg);
    }

    fn audio(&mut self, samples: &[i16]) {
        if self.seg.is_none() || self.error.is_some() {
            return;
        }
        self.fifo.extend_from_slice(samples);
        self.encode_frames();
    }

    fn end(&mut self, wall_end: i64, avg_prob: f32, peak: f32) {
        if self.seg.is_none() {
            return;
        }
        let real = self.fifo.len() as u64;
        self.write_seg_record(wall_end, avg_prob as f64, peak, real);
        self.stats.segments += 1;
        if !self.fifo.is_empty() {
            let pad = self.frame - self.fifo.len() % self.frame;
            if pad < self.frame {
                self.fifo.resize(self.fifo.len() + pad, 0);
            }
            self.encode_frames();
        }
        self.last_end_ms = Some(wall_end);
        self.refresh_stats();
    }
}

// ---------------------------------------------------------------------------------------------

/// uid/gid of the nearest existing ancestor (new dirs and files copy it).
fn owner_of(path: &Path) -> Option<(u32, u32)> {
    let mut p = Some(path);
    while let Some(d) = p {
        if let Ok(m) = fs::metadata(d) {
            return Some((m.uid(), m.gid()));
        }
        p = d.parent();
    }
    None
}

/// mkdir -p where every new directory copies its parent's owner and mode.
pub fn ensure_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no parent"))?;
    ensure_dir(parent)?;
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e),
    }
    if let Ok(m) = fs::metadata(parent) {
        let _ = std::os::unix::fs::chown(path, Some(m.uid()), Some(m.gid()));
        let _ = fs::set_permissions(path, Permissions::from_mode(m.mode() & 0o7777));
    }
    Ok(())
}

/// Creates OUT_DIR and applies NOMEDIA.
pub fn prepare_out_dir(out: &Path, nomedia: bool) -> io::Result<()> {
    ensure_dir(out)?;
    let nm = out.join(".nomedia");
    if nomedia && !nm.exists() {
        File::create(&nm)?;
        if let Ok(m) = fs::metadata(out) {
            let _ = std::os::unix::fs::chown(&nm, Some(m.uid()), Some(m.gid()));
        }
        let _ = fs::set_permissions(&nm, Permissions::from_mode(0o664));
    } else if !nomedia && nm.exists() {
        fs::remove_file(&nm)?;
    }
    Ok(())
}

fn date_dirs(out: &Path) -> Vec<(u32, PathBuf)> {
    let mut v = Vec::new();
    let Ok(rd) = fs::read_dir(out) else { return v };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let b = name.as_bytes();
        if b.len() == 10 && b[4] == b'-' && b[7] == b'-' {
            let digits: String = name.chars().filter(|c| c.is_ascii_digit()).collect();
            if digits.len() == 8 && e.path().is_dir() {
                if let Ok(k) = digits.parse() {
                    v.push((k, e.path()));
                }
            }
        }
    }
    v.sort();
    v
}

/// Finishes files a crash left as .part. Returns one log line per file.
pub fn recover(out: &Path) -> Vec<String> {
    let mut log = Vec::new();
    for (_, dir) in date_dirs(out) {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let mut parts: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().ends_with(".opus.part"))
            .collect();
        parts.sort();
        for opus_part in parts {
            let s = opus_part.to_string_lossy();
            let base = PathBuf::from(&s[..s.len() - ".opus.part".len()]);
            let jpart = base.with_extension("jsonl.part");
            match ogg::repair(&opus_part) {
                Ok(r) if r.audio_pages == 0 => {
                    let _ = fs::remove_file(&opus_part);
                    let _ = fs::remove_file(&jpart);
                    log.push(format!("removed empty {}", opus_part.display()));
                }
                Ok(r) => {
                    let _ = fs::rename(&opus_part, base.with_extension("opus"));
                    let _ = fix_jsonl(&jpart, &r);
                    let _ = fs::rename(&jpart, base.with_extension("jsonl"));
                    log.push(format!(
                        "recovered {} ({} s, cut {} B)",
                        base.with_extension("opus").display(),
                        r.granule / 48_000,
                        r.truncated_bytes
                    ));
                }
                Err(e) => log.push(format!("cannot repair {}: {e}", opus_part.display())),
            }
        }
    }
    log
}

fn fix_jsonl(path: &Path, r: &ogg::Repair) -> io::Result<()> {
    let mut data = fs::read(path)?;
    if let Some(i) = data.iter().rposition(|&b| b == b'\n') {
        data.truncate(i + 1);
    } else {
        data.clear();
    }
    let line = Obj::new()
        .str("type", "recovered")
        .str("wall", &iso(timefmt::now_ms()))
        .int("audio_ms", (r.granule / 48) as i64)
        .str(
            "detail",
            "守护进程异常退出，文件已在下次启动时修复；最后一次落盘之后的音频丢失",
        )
        .build();
    data.extend_from_slice(line.as_bytes());
    data.push(b'\n');
    fs::write(path, data)
}

/// Deletes date directories older than `days` (RETAIN_DAYS). Returns how many were removed.
pub fn cleanup(out: &Path, days: i64) -> usize {
    if days <= 0 {
        return 0;
    }
    let cutoff = timefmt::day_key(timefmt::now_ms() - days * 86_400_000);
    let mut n = 0;
    for (k, dir) in date_dirs(out) {
        if k < cutoff && fs::remove_dir_all(&dir).is_ok() {
            n += 1;
        }
    }
    n
}

/// Newest recordings first: (path, bytes, duration ms).
pub fn list(out: &Path, n: usize) -> Vec<(PathBuf, u64, Option<u64>)> {
    let mut v = Vec::new();
    for (_, dir) in date_dirs(out).into_iter().rev() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let s = p.to_string_lossy();
                s.ends_with(".opus") || s.ends_with(".opus.part")
            })
            .collect();
        files.sort();
        for p in files.into_iter().rev() {
            let size = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            let pre = 312; // only for display; exact pre-skip is in the .jsonl
            let d = ogg::duration_ms(&p, pre);
            v.push((p, size, d));
            if v.len() >= n {
                return v;
            }
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::Sink;

    pub fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("recctl-st-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn params(dir: &Path) -> StoreParams {
        StoreParams {
            out_dir: dir.to_path_buf(),
            split_silence_ms: 15 * 60_000,
            max_file_samples: 60 * 60 * RATE,
            max_file_bytes: 22 << 20,
            flush_ms: 60_000,
            gap_samples: 4800,
            opus: opus::Params {
                bitrate: 20_000,
                complexity: 3,
                frame_ms: 60,
                dtx: false,
            },
            session: "test".into(),
            vad_name: "scripted".into(),
            meta_json: "{\"x\":1}".into(),
        }
    }

    fn tone(n: usize, f: f32) -> Vec<i16> {
        (0..n)
            .map(|i| ((i as f32 / 16000.0 * f * std::f32::consts::TAU).sin() * 7000.0) as i16)
            .collect()
    }

    #[test]
    fn segments_gaps_rotation_and_index() {
        let dir = tmpdir("a");
        prepare_out_dir(&dir, true).unwrap();
        let mut st = Storage::new(params(&dir)).unwrap();
        let t0 = 1_765_000_000_000i64; // fixed wall clock
                                       // seg 1: 1.0 s at t0
        st.begin(t0);
        st.audio(&tone(16_000, 300.0));
        st.end(t0 + 1000, 0.9, -10.0);
        // seg 2: 0.5 s, 10 s later (same file, gap padding)
        st.begin(t0 + 11_000);
        st.audio(&tone(8_000, 500.0));
        st.mark("note \"1\"", t0 + 11_200);
        st.end(t0 + 11_500, 0.8, -12.0);
        // seg 3: 20 min later → new file
        st.begin(t0 + 20 * 60_000);
        st.audio(&tone(4_000, 700.0));
        st.end(t0 + 20 * 60_000 + 250, 0.7, -14.0);
        st.event("silenced", "all_zero", t0 + 21 * 60_000);
        st.finish("stop", t0 + 21 * 60_000);
        assert!(st.error.is_none(), "{:?}", st.error);
        assert_eq!(st.closed.len(), 2);
        assert_eq!(st.stats.segments, 3);
        assert_eq!(st.stats.speech_ms, 1000 + 500 + 250);
        assert!(dir.join(".nomedia").exists());

        let j1 = fs::read_to_string(st.closed[0].with_extension("jsonl")).unwrap();
        let lines: Vec<&str> = j1.lines().collect();
        assert!(
            lines[0].contains("\"type\":\"file\"") && lines[0].contains("\"capture\":{\"x\":1}")
        );
        assert!(
            lines[1].contains("\"audio_start_ms\":0") && lines[1].contains("\"audio_end_ms\":1000")
        );
        // mark inside seg 2: 1.32 s + 0.5 s of segment audio so far
        assert!(lines[2].contains("\"type\":\"mark\"") && lines[2].contains("note \\\"1\\\""));
        assert!(lines[2].contains("\"audio_ms\":1820"), "{}", lines[2]);
        // seg 2 starts after 1.0 s audio + 20 ms padding to 1.02 s (frame) + 300 ms gap
        assert!(lines[3].contains("\"audio_start_ms\":1320"), "{}", lines[3]);
        assert!(lines[3].contains("\"audio_end_ms\":1820"), "{}", lines[3]);
        assert!(lines[3].contains("\"gap_before_ms\":10000"));
        assert!(
            lines[4].contains("\"type\":\"end\"") && lines[4].contains("\"reason\":\"silence\"")
        );
        let j2 = fs::read_to_string(st.closed[1].with_extension("jsonl")).unwrap();
        assert!(j2.contains("\"kind\":\"silenced\""));

        // the .opus parses, ends with EOS, and its duration matches the encoded audio
        let data = fs::read(&st.closed[0]).unwrap();
        let pages = ogg::scan(&data);
        assert_eq!(pages.iter().map(|p| p.len).sum::<usize>(), data.len());
        assert_eq!(pages.last().unwrap().flags & ogg::FLAG_EOS, ogg::FLAG_EOS);
        // 1.02 + 0.3 + 0.54 = 1.86 s = 31 frames of 60 ms
        assert_eq!(pages.last().unwrap().granule, 31 * 2880);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_speech_splits_mid_segment() {
        let dir = tmpdir("b");
        let mut p = params(&dir);
        p.max_file_samples = 5 * RATE; // 5 s
        let mut st = Storage::new(p).unwrap();
        let t0 = 1_765_000_000_000i64;
        st.begin(t0);
        for _ in 0..12 {
            st.audio(&tone(16_000, 440.0));
        }
        st.end(t0 + 12_000, 0.9, -9.0);
        st.finish("stop", t0 + 12_000);
        assert!(st.error.is_none());
        assert_eq!(st.closed.len(), 3, "{:?}", st.closed);
        let j2 = fs::read_to_string(st.closed[1].with_extension("jsonl")).unwrap();
        assert!(j2.contains("\"continued\":1"));
        assert_eq!(st.stats.speech_ms, 12_000);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_recovery() {
        let dir = tmpdir("c");
        let mut p = params(&dir);
        p.flush_ms = 0;
        let mut st = Storage::new(p).unwrap();
        let t0 = 1_765_000_000_000i64;
        st.begin(t0);
        st.audio(&tone(32_000, 300.0));
        st.maybe_flush(false);
        st.audio(&tone(16_000, 300.0)); // buffered only: lost in the "crash"
        let base = st.file.as_ref().unwrap().base.clone();
        // simulate SIGKILL: forget without finalizing, append a torn half page and a partial line
        std::mem::forget(st);
        let part = base.with_extension("opus.part");
        let mut f = fs::OpenOptions::new().append(true).open(&part).unwrap();
        f.write_all(b"OggS\0\0garbage").unwrap();
        let mut j = fs::OpenOptions::new()
            .append(true)
            .open(base.with_extension("jsonl.part"))
            .unwrap();
        j.write_all(b"{\"type\":\"spe").unwrap();
        let log = recover(&dir);
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].starts_with("recovered"));
        let data = fs::read(base.with_extension("opus")).unwrap();
        let pages = ogg::scan(&data);
        assert_eq!(pages.iter().map(|p| p.len).sum::<usize>(), data.len());
        assert_eq!(pages.last().unwrap().flags & ogg::FLAG_EOS, ogg::FLAG_EOS);
        // 32 000 samples → 33 whole 60 ms frames were flushed; the rest died with the "crash"
        assert_eq!(pages.last().unwrap().granule, 33 * 2880);
        let jl = fs::read_to_string(base.with_extension("jsonl")).unwrap();
        assert!(jl
            .lines()
            .last()
            .unwrap()
            .contains("\"type\":\"recovered\""));
        assert!(jl.lines().all(|l| l.starts_with('{') && l.ends_with('}')));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_dir_copies_parent_mode() {
        let dir = tmpdir("d");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o2771)).unwrap();
        let sub = dir.join("x/y");
        ensure_dir(&sub).unwrap();
        assert_eq!(fs::metadata(dir.join("x")).unwrap().mode() & 0o7777, 0o2771);
        assert_eq!(fs::metadata(&sub).unwrap().mode() & 0o7777, 0o2771);
        let _ = fs::remove_dir_all(&dir);
    }
}
