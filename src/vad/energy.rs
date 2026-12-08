//! Fallback detector: level above an adaptive noise floor. Much less selective than TEN VAD
//! (any loud sound counts), but it never misses speech that is clearly above the room noise.

use super::{level, VadEngine};

pub struct EnergyVad {
    floor_db: f32,
}

impl EnergyVad {
    pub fn new() -> Self {
        EnergyVad { floor_db: -60.0 }
    }
}

impl Default for EnergyVad {
    fn default() -> Self {
        Self::new()
    }
}

impl VadEngine for EnergyVad {
    fn prob(&mut self, hop: &[i16]) -> f32 {
        let (db, _) = level(hop);
        let db = db.max(-96.0);
        // floor follows quiet levels quickly (down) and loud ones slowly (~0.6 dB/s up)
        if db < self.floor_db {
            self.floor_db += (db - self.floor_db) * 0.2;
        } else {
            self.floor_db += 0.01;
        }
        self.floor_db = self.floor_db.clamp(-90.0, -25.0);
        let above = db - self.floor_db.max(-70.0);
        // ≤ 6 dB above floor → 0, ≥ 16 dB → 1
        ((above - 6.0) / 10.0).clamp(0.0, 1.0)
    }

    fn name(&self) -> String {
        "energy".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_loud_against_quiet() {
        let mut v = EnergyVad::new();
        let quiet: Vec<i16> = (0..256).map(|i| ((i * 37 % 41) as i16 - 20) * 2).collect();
        for _ in 0..200 {
            assert!(v.prob(&quiet) < 0.2);
        }
        let loud: Vec<i16> = (0..256)
            .map(|i| ((i as f32 * 0.3).sin() * 5000.0) as i16)
            .collect();
        assert!(v.prob(&loud) > 0.9);
    }
}
