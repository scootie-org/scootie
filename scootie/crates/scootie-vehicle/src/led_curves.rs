//! The LED fade/cue curve files, ported from `vehicle-service/internal/led/`.
//!
//! The PWM kernel module and the DBC blinker mirror share these files. Fades are
//! little-endian `u16` samples of the 12000-count duty period at 4 ms per
//! sample; cues are 4-byte actions (`led index | action type | u16 LE value`).
//! Only what the DBC mirror needs is ported: the sample lookup and the first
//! fade a cue references, plus the curve library that loads both directories.
//! Cue/fade timing for the PWM driver itself lives in [`crate::hw::pwm`].

use std::collections::BTreeMap;
use std::path::Path;

use crate::hw::pwm::{CUES_DIR, FADES_DIR};

/// Curve samples use this duty-cycle range (`PWMPeriod`).
pub const PWM_PERIOD: u16 = 12_000;
/// Curves are sampled at 4 ms intervals (`SampleRate = 250`).
pub const SAMPLE_MS: u64 = 4;

const ACTION_FADE: u8 = 0;
const ACTION_DUTY: u8 = 1;
const MAX_LEDS: u8 = 8;

/// One decoded fade: raw duty samples plus the index/name from its filename.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fade {
    pub index: i32,
    pub name: String,
    pub samples: Vec<u16>,
}

impl Fade {
    pub fn load(path: &Path) -> Result<Fade, String> {
        let data = std::fs::read(path)
            .map_err(|e| format!("failed to read fade {}: {e}", path.display()))?;
        if data.len() % 2 != 0 {
            return Err(format!(
                "invalid fade {}: odd number of bytes",
                path.display()
            ));
        }
        let samples = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let stem = file_stem(path);
        Ok(Fade {
            index: extract_index("fade", stem),
            name: extract_name("fade", stem),
            samples,
        })
    }

    #[cfg(test)]
    pub fn duration_ms(&self) -> u64 {
        self.samples.len() as u64 * SAMPLE_MS
    }

    /// The sampled duty normalised to `[0, 1]`, clamped to the curve
    /// (`Fade.DutyAt`).
    pub fn duty_at(&self, t_ms: u64) -> f64 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let mut index = (t_ms / SAMPLE_MS) as usize;
        if index >= self.samples.len() {
            index = self.samples.len() - 1;
        }
        f64::from(self.samples[index]) / f64::from(PWM_PERIOD)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CueAction {
    pub led_index: u8,
    pub action_type: u8,
    pub fade_index: u16,
    pub duty_cycle: f64,
}

/// One parsed cue (`Cue.Actions`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cue {
    pub index: i32,
    pub name: String,
    pub actions: Vec<CueAction>,
}

impl Cue {
    pub fn load(path: &Path) -> Result<Cue, String> {
        let data = std::fs::read(path)
            .map_err(|e| format!("failed to read cue {}: {e}", path.display()))?;
        if data.len() % 4 != 0 {
            return Err(format!(
                "invalid cue {}: size not multiple of 4 bytes",
                path.display()
            ));
        }
        let mut actions = Vec::with_capacity(data.len() / 4);
        for (i, buf) in data.as_chunks::<4>().0.iter().enumerate() {
            let led_index = buf[0] & 0x1f;
            let action_type = buf[1] & 0x0f;
            let value = u16::from_le_bytes([buf[2], buf[3]]);
            if led_index >= MAX_LEDS {
                return Err(format!("invalid LED index {led_index} in action {i}"));
            }
            let action = match action_type {
                ACTION_FADE => CueAction {
                    led_index,
                    action_type,
                    fade_index: value,
                    duty_cycle: 0.0,
                },
                ACTION_DUTY => CueAction {
                    led_index,
                    action_type,
                    fade_index: 0,
                    duty_cycle: f64::from(value) / f64::from(PWM_PERIOD),
                },
                other => return Err(format!("invalid action type {other} in action {i}")),
            };
            actions.push(action);
        }
        let stem = file_stem(path);
        Ok(Cue {
            index: extract_index("cue", stem),
            name: extract_name("cue", stem),
            actions,
        })
    }

    /// The first fade action the cue references (`runBlinker`'s scan).
    pub fn first_fade_index(&self) -> Option<u16> {
        self.actions
            .iter()
            .find(|a| a.action_type == ACTION_FADE)
            .map(|a| a.fade_index)
    }
}

/// The loaded fade/cue set. Loading is best-effort: a missing directory or an
/// unreadable file is logged and the rest still loads.
#[derive(Clone, Debug, Default)]
pub struct CurveLibrary {
    pub fades: BTreeMap<i32, Fade>,
    pub cues: BTreeMap<i32, Cue>,
}

impl CurveLibrary {
    pub fn load_default() -> CurveLibrary {
        CurveLibrary::load_from_dirs(Path::new(FADES_DIR), Path::new(CUES_DIR))
    }

    pub fn load_from_dirs(fades_dir: &Path, cues_dir: &Path) -> CurveLibrary {
        let mut lib = CurveLibrary::default();
        match std::fs::read_dir(fades_dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    if entry.path().is_dir() {
                        continue;
                    }
                    match Fade::load(&entry.path()) {
                        Ok(fade) if fade.index >= 0 => {
                            lib.fades.insert(fade.index, fade);
                        }
                        Ok(_) => log::warn!("fade {} has no index", entry.path().display()),
                        Err(e) => log::warn!("{e}"),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                log::warn!("fades directory does not exist: {}", fades_dir.display());
            }
            Err(e) => log::warn!("failed to read {}: {e}", fades_dir.display()),
        }
        match std::fs::read_dir(cues_dir) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    if entry.path().is_dir() {
                        continue;
                    }
                    match Cue::load(&entry.path()) {
                        Ok(cue) if cue.index >= 0 => {
                            lib.cues.insert(cue.index, cue);
                        }
                        Ok(_) => log::warn!("cue {} has no index", entry.path().display()),
                        Err(e) => log::warn!("{e}"),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                log::warn!("cues directory does not exist: {}", cues_dir.display());
            }
            Err(e) => log::warn!("failed to read {}: {e}", cues_dir.display()),
        }
        lib
    }

    #[cfg(test)]
    pub fn get_fade(&self, index: i32) -> Option<&Fade> {
        self.fades.get(&index)
    }

    #[cfg(test)]
    pub fn get_cue(&self, index: i32) -> Option<&Cue> {
        self.cues.get(&index)
    }

    /// The fade behind cue `cue`'s first fade action, if both are loaded.
    pub fn first_fade_for_cue(&self, cue: i32) -> Option<&Fade> {
        let cue = self.cues.get(&cue)?;
        let index = cue.first_fade_index()?;
        self.fades.get(&i32::from(index))
    }
}

/// The DBC mirror's gamma: the LP5562 is much brighter than the front lamp, so
/// squaring the normalised duty (`(duty * duty * 255.0) as u8`) keeps it
/// visibly dark through the early rise and late fall.
pub fn gamma_brightness(duty: f64) -> u8 {
    let duty = duty.clamp(0.0, 1.0);
    (duty * duty * 255.0) as u8
}

fn file_stem(path: &Path) -> &str {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
}

fn extract_index(prefix: &str, stem: &str) -> i32 {
    let rest = match stem.strip_prefix(prefix) {
        Some(rest) => rest,
        None => return -1,
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(-1)
}

fn extract_name(prefix: &str, stem: &str) -> String {
    match stem.strip_prefix(prefix) {
        Some(rest) => match rest.split_once('_') {
            Some((_, name)) => name.to_string(),
            None => stem.to_string(),
        },
        None => stem.to_string(),
    }
}

#[cfg(test)]
#[path = "../tests/unit/led_curves.rs"]
mod tests;
