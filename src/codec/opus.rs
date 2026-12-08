//! libopus encoder (static, fixed-point build) — 16 kHz mono SILK wideband speech.

use std::ffi::{c_char, c_int};

#[repr(C)]
struct OpusEncoderRaw {
    _p: [u8; 0],
}

extern "C" {
    fn opus_encoder_create(
        fs: i32,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut OpusEncoderRaw;
    fn opus_encode(
        st: *mut OpusEncoderRaw,
        pcm: *const i16,
        frame_size: c_int,
        data: *mut u8,
        max: i32,
    ) -> i32;
    fn opus_encoder_destroy(st: *mut OpusEncoderRaw);
    fn opus_encoder_ctl(st: *mut OpusEncoderRaw, request: c_int, ...) -> c_int;
    fn opus_get_version_string() -> *const c_char;
    fn opus_strerror(error: c_int) -> *const c_char;
}

const OPUS_APPLICATION_VOIP: c_int = 2048;
const OPUS_SET_BITRATE: c_int = 4002;
const OPUS_SET_MAX_BANDWIDTH: c_int = 4004;
const OPUS_SET_VBR: c_int = 4006;
const OPUS_SET_COMPLEXITY: c_int = 4010;
const OPUS_SET_INBAND_FEC: c_int = 4012;
const OPUS_SET_PACKET_LOSS_PERC: c_int = 4014;
const OPUS_SET_DTX: c_int = 4016;
const OPUS_SET_VBR_CONSTRAINT: c_int = 4020;
const OPUS_SET_SIGNAL: c_int = 4024;
const OPUS_GET_LOOKAHEAD: c_int = 4027;
const OPUS_SET_LSB_DEPTH: c_int = 4036;
const OPUS_BANDWIDTH_WIDEBAND: c_int = 1103;
const OPUS_SIGNAL_VOICE: c_int = 3001;

pub const RATE: u32 = 16_000;

#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub bitrate: i32,
    pub complexity: i32,
    pub frame_ms: u32,
    pub dtx: bool,
}

pub struct Encoder {
    st: *mut OpusEncoderRaw,
    frame: usize,
    /// encoder delay in 16 kHz samples
    pub lookahead: u32,
    out: Vec<u8>,
}

unsafe impl Send for Encoder {}

pub fn version() -> String {
    unsafe { crate::sys::c_str(opus_get_version_string()) }
}

fn err(code: c_int) -> String {
    unsafe { crate::sys::c_str(opus_strerror(code)) }
}

impl Encoder {
    pub fn new(p: Params) -> Result<Encoder, String> {
        if ![20, 40, 60].contains(&p.frame_ms) {
            return Err(format!("unsupported frame {} ms", p.frame_ms));
        }
        let mut e: c_int = 0;
        let st = unsafe { opus_encoder_create(RATE as i32, 1, OPUS_APPLICATION_VOIP, &mut e) };
        if st.is_null() || e != 0 {
            return Err(format!("opus_encoder_create: {}", err(e)));
        }
        let mut enc = Encoder {
            st,
            frame: (RATE * p.frame_ms / 1000) as usize,
            lookahead: 0,
            out: vec![0; 4000],
        };
        let set = |req: c_int, v: c_int| -> Result<(), String> {
            let r = unsafe { opus_encoder_ctl(st, req, v) };
            if r != 0 {
                Err(format!("opus ctl {req}: {}", err(r)))
            } else {
                Ok(())
            }
        };
        set(OPUS_SET_BITRATE, p.bitrate)?;
        set(OPUS_SET_VBR, 1)?;
        set(OPUS_SET_VBR_CONSTRAINT, 0)?;
        set(OPUS_SET_COMPLEXITY, p.complexity)?;
        set(OPUS_SET_SIGNAL, OPUS_SIGNAL_VOICE)?;
        set(OPUS_SET_MAX_BANDWIDTH, OPUS_BANDWIDTH_WIDEBAND)?;
        set(OPUS_SET_INBAND_FEC, 0)?;
        set(OPUS_SET_PACKET_LOSS_PERC, 0)?;
        set(OPUS_SET_DTX, p.dtx as c_int)?;
        set(OPUS_SET_LSB_DEPTH, 16)?;
        let mut la: i32 = 0;
        let r = unsafe { opus_encoder_ctl(st, OPUS_GET_LOOKAHEAD, &mut la as *mut i32) };
        if r != 0 {
            return Err(format!("opus lookahead: {}", err(r)));
        }
        enc.lookahead = la.max(0) as u32;
        Ok(enc)
    }

    /// Samples per frame at 16 kHz.
    pub fn frame_samples(&self) -> usize {
        self.frame
    }

    /// RFC 7845 pre-skip (48 kHz samples).
    pub fn pre_skip(&self) -> u16 {
        (self.lookahead * 3).min(u16::MAX as u32) as u16
    }

    pub fn encode(&mut self, pcm: &[i16]) -> Result<&[u8], String> {
        assert_eq!(pcm.len(), self.frame);
        let n = unsafe {
            opus_encode(
                self.st,
                pcm.as_ptr(),
                self.frame as c_int,
                self.out.as_mut_ptr(),
                self.out.len() as i32,
            )
        };
        if n < 0 {
            return Err(format!("opus_encode: {}", err(n)));
        }
        Ok(&self.out[..n as usize])
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { opus_encoder_destroy(self.st) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_speech_like_signal() {
        let mut e = Encoder::new(Params {
            bitrate: 20_000,
            complexity: 3,
            frame_ms: 60,
            dtx: false,
        })
        .unwrap();
        assert_eq!(e.frame_samples(), 960);
        assert!(
            e.lookahead > 0 && e.lookahead < 400,
            "lookahead {}",
            e.lookahead
        );
        assert!(version().starts_with("libopus"));
        let mut total = 0;
        for f in 0..50 {
            let pcm: Vec<i16> = (0..960)
                .map(|i| {
                    let t = (f * 960 + i) as f32 / 16000.0;
                    ((t * 220.0 * std::f32::consts::TAU).sin() * 6000.0
                        + (t * 1330.0 * std::f32::consts::TAU).sin() * 2000.0)
                        as i16
                })
                .collect();
            total += e.encode(&pcm).unwrap().len();
        }
        // 3 s at 20 kbps ≈ 7.5 KB
        assert!(total > 3_000 && total < 15_000, "{total} bytes");
    }
}
