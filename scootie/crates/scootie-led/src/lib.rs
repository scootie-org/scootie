//! Shared blinker LED curve data and sampling.
//!
//! The hardware LEDs play `fade10-blink` through cue 10/11/12 once per
//! [`BLINK_CYCLE_MS`] cycle. The DBC mirror and the dashboard indicator
//! animation both derive their brightness from the same embedded samples so
//! they stay in phase without reading `/usr/share/led-curves` (which is not
//! installed on the DBC image).

/// Blinker cycle duration in milliseconds.
pub const BLINK_CYCLE_MS: u64 = 800;

/// Curve sample interval in milliseconds (250 Hz), matching the PWM kernel.
pub const BLINK_SAMPLE_MS: u64 = 4;

/// PWM duty-cycle period represented by one `u16` curve sample.
pub const BLINK_PERIOD: u16 = 12_000;

/// The shipped `fade10-blink` curve: 126 little-endian `u16` duty samples
/// (252 bytes), 4 ms per sample, falling to zero after 504 ms and staying dark
/// for the rest of the 800 ms cycle.
pub const BLINK_FADE10: [u16; 126] = [
    0, 384, 768, 1152, 1536, 1920, 2304, 2688, 3072, 3455, 3840, 4224, 4608, 4992, 5376, 5760,
    6144, 6528, 6911, 7226, 7337, 7447, 7557, 7666, 7776, 7886, 7995, 8105, 8215, 8325, 8434, 8544,
    8654, 8763, 8873, 8983, 9093, 9202, 9312, 9422, 9531, 9641, 9751, 9861, 9970, 10080, 10190,
    10299, 10409, 10519, 10629, 10738, 10848, 10958, 11067, 11177, 11287, 11397, 11506, 11616,
    11726, 11835, 11945, 11889, 11835, 11726, 11616, 11506, 11397, 11287, 11177, 11067, 10958,
    10848, 10738, 10629, 10519, 10409, 10299, 10190, 10080, 9970, 9861, 9751, 9641, 9531, 9422,
    9312, 9202, 9093, 8983, 8873, 8763, 8654, 8544, 8434, 8325, 8215, 8105, 7995, 7886, 7776, 7666,
    7557, 7447, 7337, 7226, 6911, 6528, 6144, 5760, 5376, 4992, 4608, 4224, 3840, 3455, 3072, 2688,
    2304, 1920, 1536, 1152, 768, 384, 0,
];

/// Normalised linear duty (`0.0..=1.0`) at `phase_ms` within the blinker cycle.
///
/// The phase is reduced modulo [`BLINK_CYCLE_MS`]. Samples past the end of the
/// curve clamp to the last sample (zero), so the blinker is dark from 504 ms
/// through the end of the 800 ms cycle.
pub fn blink_duty(phase_ms: u64) -> f32 {
    let phase = phase_ms % BLINK_CYCLE_MS;
    let index = ((phase / BLINK_SAMPLE_MS) as usize).min(BLINK_FADE10.len() - 1);
    f32::from(BLINK_FADE10[index]) / f32::from(BLINK_PERIOD)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn curve_spans_the_expected_duration_and_ends_dark() {
        assert_eq!(BLINK_FADE10.len(), 126);
        assert_eq!(BLINK_FADE10.len() as u64 * BLINK_SAMPLE_MS, 504);
        assert_eq!(BLINK_FADE10[0], 0);
        assert_eq!(BLINK_FADE10[62], 11_945);
        assert_eq!(*BLINK_FADE10.last().unwrap(), 0);
        assert_eq!(blink_duty(0), 0.0);
        assert!((blink_duty(248) - 11_945.0 / 12_000.0).abs() < 1e-6);
        assert_eq!(blink_duty(504), 0.0);
        assert_eq!(blink_duty(799), 0.0);
        assert_eq!(blink_duty(800), blink_duty(0));
        assert_eq!(blink_duty(1600 + 248), blink_duty(248));
    }

    /// Drift check against the recipe's shipped curve when the monorepo
    /// checkout is present; Yocto builds the `scootie` workspace standalone
    /// without `meta-scootie`, so absence is not a failure.
    #[test]
    fn embedded_curve_matches_shipped_fade_when_present() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../meta-scootie/recipes-core/led-curves/files/fades/fade10-blink");
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        assert_eq!(bytes.len(), BLINK_FADE10.len() * 2);
        let samples: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        assert_eq!(samples.as_slice(), &BLINK_FADE10);
    }
}
