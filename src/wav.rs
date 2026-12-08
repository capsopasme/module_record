//! 16-bit PCM WAV read/write (test input for `encode`/`segments`, raw dump for `probe`).

use std::io::{self, Write};
use std::path::Path;

pub struct Wav {
    pub rate: u32,
    pub channels: u16,
    pub samples: Vec<i16>,
}

pub fn read(path: &Path) -> Result<Wav, String> {
    let d = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if d.len() < 12 || &d[0..4] != b"RIFF" || &d[8..12] != b"WAVE" {
        return Err("不是 WAV 文件".into());
    }
    let mut pos = 12;
    let (mut rate, mut ch, mut bits, mut fmt_ok) = (0u32, 0u16, 0u16, false);
    while pos + 8 <= d.len() {
        let id = &d[pos..pos + 4];
        let len = u32::from_le_bytes(d[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body = pos + 8;
        let end = (body + len).min(d.len());
        if id == b"fmt " && len >= 16 {
            let tag = u16::from_le_bytes([d[body], d[body + 1]]);
            ch = u16::from_le_bytes([d[body + 2], d[body + 3]]);
            rate = u32::from_le_bytes(d[body + 4..body + 8].try_into().unwrap());
            bits = u16::from_le_bytes([d[body + 14], d[body + 15]]);
            fmt_ok = tag == 1 || tag == 0xFFFE;
        } else if id == b"data" {
            if !fmt_ok || bits != 16 {
                return Err("只支持 16-bit PCM".into());
            }
            let samples = d[body..end]
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]))
                .collect();
            return Ok(Wav {
                rate,
                channels: ch,
                samples,
            });
        }
        pos = body + len + (len & 1);
    }
    Err("WAV 缺少 data 块".into())
}

/// Mono 16 kHz input as required by the pipeline.
pub fn read_16k_mono(path: &Path) -> Result<Vec<i16>, String> {
    let w = read(path)?;
    if w.rate != 16_000 || w.channels != 1 {
        return Err(format!(
            "需要 16 kHz 单声道（实际 {} Hz / {} 声道）；可先转换：ffmpeg -i in -ar 16000 -ac 1 out.wav",
            w.rate, w.channels
        ));
    }
    Ok(w.samples)
}

pub fn write_mono16(path: &Path, rate: u32, samples: &[i16]) -> io::Result<()> {
    let mut f = io::BufWriter::new(std::fs::File::create(path)?);
    let data_len = (samples.len() * 2) as u32;
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_len).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&rate.to_le_bytes())?;
    f.write_all(&(rate * 2).to_le_bytes())?;
    f.write_all(&2u16.to_le_bytes())?;
    f.write_all(&16u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    for s in samples {
        f.write_all(&s.to_le_bytes())?;
    }
    f.flush()
}

#[cfg(test)]
mod tests {
    #[test]
    fn roundtrip() {
        let p = std::env::temp_dir().join(format!("recctl-wav-{}.wav", std::process::id()));
        let s: Vec<i16> = (0..1000).map(|i| (i * 31 % 2000) as i16 - 1000).collect();
        super::write_mono16(&p, 16000, &s).unwrap();
        assert_eq!(super::read_16k_mono(&p).unwrap(), s);
        let _ = std::fs::remove_file(&p);
    }
}
