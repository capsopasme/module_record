//! Minimal RFC 7845 Ogg Opus writer + crash repair.
//!
//! - Pages are built in RAM and only written by `flush()`, so the flash wakes at most once per
//!   flush interval and never while it is silent.
//! - Every flushed page is complete, so a file cut by SIGKILL or power loss decodes up to the
//!   last flush; `repair()` truncates a torn tail and sets the EOS flag afterwards.
//! - Granule positions always count 48 kHz samples (RFC 7845 §4), whatever the input rate.

use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut j = 0;
        while j < 8 {
            r = if r & 0x8000_0000 != 0 {
                (r << 1) ^ 0x04c1_1db7
            } else {
                r << 1
            };
            j += 1;
        }
        t[i] = r;
        i += 1;
    }
    t
}
static CRC: [u32; 256] = crc_table();

/// Ogg's CRC-32: polynomial 0x04c11db7, init 0, not reflected, no final xor.
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0u32;
    for &b in data {
        c = (c << 8) ^ CRC[((c >> 24) as u8 ^ b) as usize];
    }
    c
}

pub const FLAG_BOS: u8 = 0x02;
pub const FLAG_EOS: u8 = 0x04;

/// Builds one page holding whole packets (`lacing` already computed for them).
fn build_page(
    flags: u8,
    granule: u64,
    serial: u32,
    seq: u32,
    lacing: &[u8],
    body: &[u8],
) -> Vec<u8> {
    debug_assert!(lacing.len() <= 255);
    let mut p = Vec::with_capacity(27 + lacing.len() + body.len());
    p.extend_from_slice(b"OggS");
    p.push(0);
    p.push(flags);
    p.extend_from_slice(&granule.to_le_bytes());
    p.extend_from_slice(&serial.to_le_bytes());
    p.extend_from_slice(&seq.to_le_bytes());
    p.extend_from_slice(&[0, 0, 0, 0]);
    p.push(lacing.len() as u8);
    p.extend_from_slice(lacing);
    p.extend_from_slice(body);
    let c = crc32(&p);
    p[22..26].copy_from_slice(&c.to_le_bytes());
    p
}

fn lacing_for(len: usize, out: &mut Vec<u8>) {
    let mut n = len;
    while n >= 255 {
        out.push(255);
        n -= 255;
    }
    out.push(n as u8);
}

/// OpusHead (RFC 7845 §5.1), mono, mapping family 0.
pub fn opus_head(pre_skip: u16, input_rate: u32) -> Vec<u8> {
    let mut h = Vec::with_capacity(19);
    h.extend_from_slice(b"OpusHead");
    h.push(1); // version
    h.push(1); // channels
    h.extend_from_slice(&pre_skip.to_le_bytes());
    h.extend_from_slice(&input_rate.to_le_bytes());
    h.extend_from_slice(&0i16.to_le_bytes()); // output gain
    h.push(0); // mapping family
    h
}

/// OpusTags (RFC 7845 §5.2).
pub fn opus_tags(vendor: &str, comments: &[String]) -> Vec<u8> {
    let mut t = Vec::new();
    t.extend_from_slice(b"OpusTags");
    t.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    t.extend_from_slice(vendor.as_bytes());
    t.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for c in comments {
        t.extend_from_slice(&(c.len() as u32).to_le_bytes());
        t.extend_from_slice(c.as_bytes());
    }
    t
}

pub struct OggWriter {
    file: File,
    serial: u32,
    seq: u32,
    /// 48 kHz samples of all packets added so far
    granule: u64,
    // packets waiting for the current page
    body: Vec<u8>,
    lacing: Vec<u8>,
    npk: usize,
    page_start_granule: u64,
    // pages built but not yet written
    out: Vec<u8>,
    written: u64,
    /// most recent audio page: (file offset, bytes) — patched with EOS on finalize
    last_page: Option<(u64, Vec<u8>)>,
}

/// About one second of 60 ms packets per page: fine seek granularity, ~1 % overhead.
const PAGE_MAX_DURATION_48K: u64 = 48_000;
const PAGE_MAX_BODY: usize = 8 * 1024;

impl OggWriter {
    /// Creates the file and writes (and syncs) the two header pages at once, so even a file
    /// cut right after creation is recognizable as Ogg Opus.
    pub fn create(path: &Path, serial: u32, head: &[u8], tags: &[u8]) -> io::Result<OggWriter> {
        let file = File::options().write(true).create_new(true).open(path)?;
        let mut w = OggWriter {
            file,
            serial,
            seq: 0,
            granule: 0,
            body: Vec::with_capacity(PAGE_MAX_BODY),
            lacing: Vec::with_capacity(255),
            npk: 0,
            page_start_granule: 0,
            out: Vec::with_capacity(64 * 1024),
            written: 0,
            last_page: None,
        };
        let mut lac = Vec::new();
        lacing_for(head.len(), &mut lac);
        let p = build_page(FLAG_BOS, 0, serial, w.seq, &lac, head);
        w.seq += 1;
        w.out.extend_from_slice(&p);
        // OpusTags may span pages in theory; ours is a few hundred bytes.
        lac.clear();
        lacing_for(tags.len(), &mut lac);
        if lac.len() > 255 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "OpusTags too large",
            ));
        }
        let p = build_page(0, 0, serial, w.seq, &lac, tags);
        w.seq += 1;
        w.out.extend_from_slice(&p);
        w.flush(true)?;
        Ok(w)
    }

    /// Queues one Opus packet carrying `samples48` 48 kHz samples.
    pub fn add_packet(&mut self, pkt: &[u8], samples48: u64) {
        let need = pkt.len() / 255 + 1;
        if self.npk > 0 && self.lacing.len() + need > 255 {
            self.close_page(0);
        }
        lacing_for(pkt.len(), &mut self.lacing);
        self.body.extend_from_slice(pkt);
        self.npk += 1;
        self.granule += samples48;
        if self.granule - self.page_start_granule >= PAGE_MAX_DURATION_48K
            || self.body.len() >= PAGE_MAX_BODY
        {
            self.close_page(0);
        }
    }

    fn close_page(&mut self, flags: u8) {
        if self.npk == 0 {
            return;
        }
        let p = build_page(
            flags,
            self.granule,
            self.serial,
            self.seq,
            &self.lacing,
            &self.body,
        );
        self.seq += 1;
        let off = self.written + self.out.len() as u64;
        self.out.extend_from_slice(&p);
        self.last_page = Some((off, p));
        self.body.clear();
        self.lacing.clear();
        self.npk = 0;
        self.page_start_granule = self.granule;
    }

    /// Bytes in the file plus bytes still in RAM.
    pub fn bytes(&self) -> u64 {
        self.written + self.out.len() as u64 + self.body.len() as u64
    }

    /// Bytes not yet on disk.
    pub fn buffered(&self) -> usize {
        self.out.len() + self.body.len()
    }

    /// Closes the open page and writes everything buffered. `sync` = fdatasync afterwards.
    pub fn flush(&mut self, sync: bool) -> io::Result<()> {
        self.close_page(0);
        if !self.out.is_empty() {
            self.file.write_all(&self.out)?;
            self.written += self.out.len() as u64;
            self.out.clear();
            if sync {
                self.file.sync_data()?;
            }
        }
        Ok(())
    }

    /// Marks the last page EOS, writes and syncs. Returns the final granule position.
    pub fn finalize(mut self) -> io::Result<u64> {
        if self.npk > 0 {
            self.close_page(FLAG_EOS);
        } else if let Some((off, mut page)) = self.last_page.take() {
            page[5] |= FLAG_EOS;
            page[22..26].copy_from_slice(&[0; 4]);
            let c = crc32(&page);
            page[22..26].copy_from_slice(&c.to_le_bytes());
            if off >= self.written {
                let i = (off - self.written) as usize;
                self.out[i..i + page.len()].copy_from_slice(&page);
            } else {
                self.file.write_all_at(&page, off)?;
            }
        }
        self.flush(false)?;
        self.file.sync_all()?;
        Ok(self.granule)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageInfo {
    pub offset: usize,
    pub len: usize,
    pub flags: u8,
    pub granule: u64,
}

/// Walks pages from the start while they are complete and their CRC matches.
pub fn scan(data: &[u8]) -> Vec<PageInfo> {
    let mut pages = Vec::new();
    let mut pos = 0usize;
    while pos + 27 <= data.len() {
        let h = &data[pos..];
        if &h[0..4] != b"OggS" || h[4] != 0 {
            break;
        }
        let nseg = h[26] as usize;
        if pos + 27 + nseg > data.len() {
            break;
        }
        let body: usize = h[27..27 + nseg].iter().map(|&b| b as usize).sum();
        let len = 27 + nseg + body;
        if pos + len > data.len() {
            break;
        }
        let stored = u32::from_le_bytes([h[22], h[23], h[24], h[25]]);
        let mut copy = data[pos..pos + len].to_vec();
        copy[22..26].copy_from_slice(&[0; 4]);
        if crc32(&copy) != stored {
            break;
        }
        let granule = u64::from_le_bytes(h[6..14].try_into().unwrap());
        pages.push(PageInfo {
            offset: pos,
            len,
            flags: h[5],
            granule,
        });
        pos += len;
    }
    pages
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Repair {
    /// audio pages kept (header pages excluded)
    pub audio_pages: usize,
    pub truncated_bytes: u64,
    pub granule: u64,
    pub eos_added: bool,
}

/// Repairs an Ogg Opus file left open by a crash: cuts a torn tail and sets EOS on the last
/// page. A file without a single audio page is reported with `audio_pages == 0`.
pub fn repair(path: &Path) -> io::Result<Repair> {
    let data = std::fs::read(path)?;
    let pages = scan(&data);
    let mut r = Repair::default();
    let end = pages.last().map(|p| p.offset + p.len).unwrap_or(0);
    r.truncated_bytes = (data.len() - end) as u64;
    r.audio_pages = pages.len().saturating_sub(2);
    if r.audio_pages == 0 {
        return Ok(r);
    }
    let f = File::options().write(true).open(path)?;
    if r.truncated_bytes > 0 {
        f.set_len(end as u64)?;
    }
    let last = *pages.last().unwrap();
    r.granule = last.granule;
    if last.flags & FLAG_EOS == 0 {
        let mut page = data[last.offset..last.offset + last.len].to_vec();
        page[5] |= FLAG_EOS;
        page[22..26].copy_from_slice(&[0; 4]);
        let c = crc32(&page);
        page[22..26].copy_from_slice(&c.to_le_bytes());
        f.write_all_at(&page, last.offset as u64)?;
        r.eos_added = true;
    }
    f.sync_all()?;
    Ok(r)
}

/// Playback duration in ms from the last page in the file (reads only the tail).
pub fn duration_ms(path: &Path, pre_skip: u64) -> Option<u64> {
    let f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let tail = len.min(64 * 1024);
    let mut buf = vec![0u8; tail as usize];
    f.read_exact_at(&mut buf, len - tail).ok()?;
    let mut best = None;
    let mut i = 0;
    while i + 27 <= buf.len() {
        if &buf[i..i + 4] == b"OggS" {
            if let Some(p) = scan(&buf[i..]).last() {
                best = Some(p.granule);
                i += p.offset + p.len;
                continue;
            }
        }
        i += 1;
    }
    best.map(|g| g.saturating_sub(pre_skip) / 48)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("recctl-ogg-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&d);
        d
    }

    /// Cross-check our CRC against libogg's ogg_page_checksum_set (host has libogg.so.0).
    #[test]
    fn crc_matches_libogg() {
        let Ok(lib) = crate::sys::Lib::open("libogg.so.0") else {
            eprintln!("libogg not available, skipped");
            return;
        };
        #[repr(C)]
        struct OggPage {
            header: *mut u8,
            header_len: std::ffi::c_long,
            body: *mut u8,
            body_len: std::ffi::c_long,
        }
        type Set = unsafe extern "C" fn(*mut OggPage);
        let set: Set = unsafe { lib.sym("ogg_page_checksum_set") }.unwrap();
        for n in [0usize, 1, 17, 254, 255, 256, 1000] {
            let body: Vec<u8> = (0..n).map(|i| (i * 7 + 3) as u8).collect();
            let mut lac = Vec::new();
            lacing_for(n, &mut lac);
            let page = build_page(0, 12345, 0xdead_beef, 7, &lac, &body);
            let hl = 27 + lac.len();
            let mut copy = page.clone();
            let (h, b) = copy.split_at_mut(hl);
            let mut op = OggPage {
                header: h.as_mut_ptr(),
                header_len: hl as _,
                body: b.as_mut_ptr(),
                body_len: n as _,
            };
            unsafe { set(&mut op) };
            assert_eq!(&copy[22..26], &page[22..26], "len {n}");
        }
    }

    #[test]
    fn write_scan_and_repair() {
        let p = tmp("a.opus");
        let head = opus_head(312, 16000);
        let tags = opus_tags("test", &["A=b".into()]);
        let mut w = OggWriter::create(&p, 42, &head, &tags).unwrap();
        for i in 0..100u32 {
            let pkt = vec![(i % 251) as u8; 40 + (i as usize % 300)];
            w.add_packet(&pkt, 2880);
            if i == 50 {
                w.flush(true).unwrap();
            }
        }
        let g = w.finalize().unwrap();
        assert_eq!(g, 288_000);
        let data = std::fs::read(&p).unwrap();
        let pages = scan(&data);
        assert_eq!(pages.iter().map(|p| p.len).sum::<usize>(), data.len());
        assert_eq!(pages[0].flags & FLAG_BOS, FLAG_BOS);
        assert_eq!(pages.last().unwrap().flags & FLAG_EOS, FLAG_EOS);
        assert_eq!(pages.last().unwrap().granule, 288_000);
        assert_eq!(duration_ms(&p, 312), Some((288_000 - 312) / 48));

        // torn tail: cut in the middle of the last page and drop its EOS
        let cut = pages[pages.len() - 1].offset + 10;
        std::fs::write(&p, &data[..cut]).unwrap();
        let r = repair(&p).unwrap();
        assert!(r.eos_added);
        assert_eq!(r.truncated_bytes, 10);
        assert_eq!(r.granule, pages[pages.len() - 2].granule);
        let fixed = std::fs::read(&p).unwrap();
        let fp = scan(&fixed);
        assert_eq!(fp.iter().map(|p| p.len).sum::<usize>(), fixed.len());
        assert_eq!(fp.last().unwrap().flags & FLAG_EOS, FLAG_EOS);

        // header-only file
        let q = tmp("b.opus");
        let w = OggWriter::create(&q, 1, &head, &tags).unwrap();
        drop(w);
        assert_eq!(repair(&q).unwrap().audio_pages, 0);
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(&q);
    }

    #[test]
    fn finalize_patches_flushed_last_page() {
        let p = tmp("c.opus");
        let mut w = OggWriter::create(&p, 9, &opus_head(0, 16000), &opus_tags("v", &[])).unwrap();
        w.add_packet(&[1, 2, 3], 2880);
        w.flush(true).unwrap();
        w.finalize().unwrap();
        let data = std::fs::read(&p).unwrap();
        let pages = scan(&data);
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[2].flags & FLAG_EOS, FLAG_EOS);
        let _ = std::fs::remove_file(&p);
    }
}
