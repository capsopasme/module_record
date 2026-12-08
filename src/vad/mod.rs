//! Voice activity engines. All work on 256-sample hops (16 ms @ 16 kHz) — TEN VAD's larger
//! hop, ~37 % fewer inference calls than 160.

pub mod energy;
pub mod tenvad;

pub const HOP: usize = 256;
pub const HOP_MS: i64 = 16;

pub trait VadEngine: Send {
    /// Speech probability 0..1 for one hop.
    fn prob(&mut self, hop: &[i16]) -> f32;
    fn name(&self) -> String;
}

/// `VAD=continuous`: everything is speech (the encoder's DTX handles silence).
pub struct AlwaysOn;
impl VadEngine for AlwaysOn {
    fn prob(&mut self, _hop: &[i16]) -> f32 {
        1.0
    }
    fn name(&self) -> String {
        "continuous".into()
    }
}

/// (level in dBFS, max |sample|) of a hop, integer accumulation (auto-vectorized).
pub fn level(hop: &[i16]) -> (f32, i32) {
    let mut sum: i64 = 0;
    let mut peak: i32 = 0;
    for &s in hop {
        let v = s as i32;
        sum += (v * v) as i64;
        peak = peak.max(v.abs());
    }
    if sum == 0 {
        return (f32::NEG_INFINITY, peak);
    }
    let mean = sum as f64 / hop.len() as f64;
    ((10.0 * (mean / (32768.0 * 32768.0)).log10()) as f32, peak)
}

/// Builds the engine for a VAD mode. Falls back to the energy detector (with a warning) when
/// TEN VAD cannot be loaded, so a missing library never stops recording.
pub fn make(mode: &str, tenvad_lib: &std::path::Path) -> (Box<dyn VadEngine>, Option<String>) {
    match mode {
        "continuous" => (Box::new(AlwaysOn), None),
        "energy" => (Box::new(energy::EnergyVad::new()), None),
        _ => match tenvad::TenVad::new(tenvad_lib) {
            Ok(v) => (Box::new(v), None),
            Err(e) => (
                Box::new(energy::EnergyVad::new()),
                Some(format!("TEN VAD 不可用（{e}），已改用能量检测")),
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels() {
        assert_eq!(level(&[0; HOP]).0, f32::NEG_INFINITY);
        let full = [i16::MAX; HOP];
        assert!(level(&full).0 > -0.01);
        let quiet: Vec<i16> = (0..HOP)
            .map(|i| if i % 2 == 0 { 33 } else { -33 })
            .collect();
        let (db, pk) = level(&quiet);
        assert!((db - -59.9).abs() < 0.2, "{db}");
        assert_eq!(pk, 33);
    }
}
