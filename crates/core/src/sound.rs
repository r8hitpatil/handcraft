//! Tiny synthesized sound cues, rendered as in-memory WAV files.
//!
//! No audio assets ship with the app and no audio library is needed: each cue is a few
//! milliseconds of shaped sine waves, written as a 16-bit mono PCM WAV that the OS can play.

use std::f32::consts::TAU;
use std::sync::{OnceLock, RwLock};

/// Output sample rate in hertz.
pub const SAMPLE_RATE: u32 = 22_050;

/// Base pitches (Hz) used for the fix cue; the pitch rises with the number of fixes.
const FIX_BASES: [f32; 4] = [880.0, 932.0, 988.0, 1_047.0];

/// A sound the app can play.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cue {
    /// A soft thread tick (the stitch starting).
    Tick,
    /// Two rising notes; `fixes` nudges the pitch up (1 = lowest, 4 or more = highest).
    Fix {
        /// Number of fixes in the edit.
        fixes: usize,
    },
    /// The tick, played backwards.
    Undo,
    /// A single soft note for gentle notices.
    Soft,
    /// One low soft note for errors.
    Error,
    /// Soft UI button click (~25 ms 2 kHz tick).
    UiClick,
    /// Soft two-tone glass tab switch (1.2 kHz -> 1.8 kHz, 60 ms).
    UiTab,
    /// Soft toggle blip (rising on `true`, falling on `false`, 40 ms).
    UiToggle {
        /// Toggle state.
        on: bool,
    },
    /// Almost silent 8 ms hover tick.
    UiHover,
    /// Soft filtered noise whoosh (120 ms) for dialogs and popup.
    UiOpen,
}

/// Maps the preference volume (0-100) to a linear amplitude (0.0-0.5).
pub fn amplitude(volume_percent: u8) -> f32 {
    let v = f32::from(volume_percent.min(100)) / 100.0;
    v * v * 0.5
}

fn envelope(i: usize, len: usize) -> f32 {
    let attack = (SAMPLE_RATE as f32 * 0.004) as usize;
    let t = i as f32 / len as f32;
    let a = if i < attack {
        i as f32 / attack.max(1) as f32
    } else {
        1.0
    };
    a * (-5.0 * t).exp() * (1.0 - t)
}

fn sine(freq: f32, i: usize) -> f32 {
    (TAU * freq * i as f32 / SAMPLE_RATE as f32).sin()
}

fn samples_for_ms(ms: u32) -> usize {
    (SAMPLE_RATE as usize * ms as usize) / 1000
}

fn tick_samples() -> Vec<f32> {
    let len = samples_for_ms(28);
    // A deterministic noise source keeps the tick identical on every play.
    let mut seed: u32 = 0x9E37_79B9;
    (0..len)
        .map(|i| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (seed >> 16) as f32 / 32_768.0 - 1.0;
            envelope(i, len) * (0.7 * sine(1_800.0, i) + 0.3 * noise)
        })
        .collect()
}

fn note(freq: f32, ms: u32) -> Vec<f32> {
    let len = samples_for_ms(ms);
    (0..len)
        .map(|i| envelope(i, len) * (sine(freq, i) + 0.25 * sine(freq * 2.0, i)))
        .collect()
}

fn fix_samples(fixes: usize) -> Vec<f32> {
    let base = FIX_BASES[fixes.saturating_sub(1).min(FIX_BASES.len() - 1)];
    let mut out = note(base, 80);
    out.extend(note(base * 1.5, 80));
    out
}

fn ui_click_samples() -> Vec<f32> {
    let len = samples_for_ms(25);
    (0..len)
        .map(|i| {
            let t = i as f32 / len as f32;
            let env = (-12.0 * t).exp() * (1.0 - t);
            env * 0.45 * sine(2_000.0, i)
        })
        .collect()
}

fn ui_tab_samples() -> Vec<f32> {
    let half = samples_for_ms(30);
    let mut out = Vec::with_capacity(half * 2);
    for i in 0..half {
        let t = i as f32 / half as f32;
        out.push((-6.0 * t).exp() * 0.4 * sine(1_200.0, i));
    }
    for i in 0..half {
        let t = i as f32 / half as f32;
        out.push((-6.0 * t).exp() * (1.0 - t) * 0.4 * sine(1_800.0, i));
    }
    out
}

fn ui_toggle_samples(on: bool) -> Vec<f32> {
    let len = samples_for_ms(40);
    let (f0, f1) = if on { (680.0, 1_020.0) } else { (960.0, 560.0) };
    let mut phase = 0.0f32;
    (0..len)
        .map(|i| {
            let t = i as f32 / len as f32;
            let freq = f0 + (f1 - f0) * t;
            phase += TAU * freq / SAMPLE_RATE as f32;
            envelope(i, len) * 0.4 * phase.sin()
        })
        .collect()
}

fn ui_hover_samples() -> Vec<f32> {
    let len = samples_for_ms(8);
    (0..len)
        .map(|i| {
            let t = i as f32 / len as f32;
            (1.0 - t) * 0.14 * sine(2_600.0, i)
        })
        .collect()
}

fn ui_open_samples() -> Vec<f32> {
    let len = samples_for_ms(120);
    let mut seed: u32 = 0x517C_C1B7;
    let mut lp = 0.0f32;
    (0..len)
        .map(|i| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (seed >> 16) as f32 / 32_768.0 - 1.0;
            // One-pole low-pass filter for a soft air whoosh.
            lp += 0.12 * (noise - lp);
            let t = i as f32 / len as f32;
            let bell = (std::f32::consts::PI * t).sin();
            bell * (1.0 - t * 0.5) * 0.45 * lp
        })
        .collect()
}

/// Renders `cue` at `volume_percent` (0-100) as a complete WAV file.
pub fn render(cue: Cue, volume_percent: u8) -> Vec<u8> {
    let samples = match cue {
        Cue::Tick => tick_samples(),
        Cue::Fix { fixes } => fix_samples(fixes),
        Cue::Undo => {
            let mut s = tick_samples();
            s.reverse();
            s
        }
        Cue::Soft => note(660.0, 70),
        Cue::Error => note(220.0, 120),
        Cue::UiClick => ui_click_samples(),
        Cue::UiTab => ui_tab_samples(),
        Cue::UiToggle { on } => ui_toggle_samples(on),
        Cue::UiHover => ui_hover_samples(),
        Cue::UiOpen => ui_open_samples(),
    };
    let amp = amplitude(volume_percent);
    let pcm: Vec<i16> = samples
        .iter()
        .map(|s| (s.clamp(-1.0, 1.0) * amp * f32::from(i16::MAX)) as i16)
        .collect();
    wav(&pcm)
}

struct UiWavBank {
    volume: u8,
    click: Vec<u8>,
    tab: Vec<u8>,
    toggle_on: Vec<u8>,
    toggle_off: Vec<u8>,
    hover: Vec<u8>,
    open: Vec<u8>,
}

impl UiWavBank {
    fn build(volume: u8) -> Self {
        Self {
            volume,
            click: render(Cue::UiClick, volume),
            tab: render(Cue::UiTab, volume),
            toggle_on: render(Cue::UiToggle { on: true }, volume),
            toggle_off: render(Cue::UiToggle { on: false }, volume),
            hover: render(Cue::UiHover, volume),
            open: render(Cue::UiOpen, volume),
        }
    }

    fn get(&self, cue: Cue) -> Option<&[u8]> {
        match cue {
            Cue::UiClick => Some(&self.click),
            Cue::UiTab => Some(&self.tab),
            Cue::UiToggle { on: true } => Some(&self.toggle_on),
            Cue::UiToggle { on: false } => Some(&self.toggle_off),
            Cue::UiHover => Some(&self.hover),
            Cue::UiOpen => Some(&self.open),
            _ => None,
        }
    }
}

static UI_BANK: OnceLock<RwLock<UiWavBank>> = OnceLock::new();

/// Returns a pre-rendered WAV buffer for UI cues (`UiClick`, `UiTab`, `UiToggle`, `UiHover`, `UiOpen`).
///
/// Re-renders only when `volume_percent` changes; repeated clicks return from memory in < 1 ms.
pub fn cached_ui_wav(cue: Cue, volume_percent: u8) -> Vec<u8> {
    let lock = UI_BANK.get_or_init(|| RwLock::new(UiWavBank::build(volume_percent)));
    if let Ok(guard) = lock.read()
        && guard.volume == volume_percent
        && let Some(bytes) = guard.get(cue)
    {
        return bytes.to_vec();
    }
    if let Ok(mut guard) = lock.write() {
        if guard.volume != volume_percent {
            *guard = UiWavBank::build(volume_percent);
        }
        if let Some(bytes) = guard.get(cue) {
            return bytes.to_vec();
        }
    }
    render(cue, volume_percent)
}

fn wav(pcm: &[i16]) -> Vec<u8> {
    let data_len = (pcm.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + pcm.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in pcm {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Limits how often sounds play.
#[derive(Debug, Default)]
pub struct SoundGate {
    last: Option<std::time::Instant>,
    recent: std::collections::VecDeque<std::time::Instant>,
}

impl SoundGate {
    /// Minimum gap between any two sounds.
    pub const MIN_GAP: std::time::Duration = std::time::Duration::from_millis(250);
    /// Most automatic sounds per minute.
    pub const MAX_PER_MINUTE: usize = 6;

    /// Returns `true` (and records the play) when a sound may play now.
    pub fn allow(&mut self, now: std::time::Instant, automatic: bool) -> bool {
        if let Some(last) = self.last
            && now.duration_since(last) < Self::MIN_GAP
        {
            return false;
        }
        if automatic {
            let minute = std::time::Duration::from_secs(60);
            while let Some(front) = self.recent.front() {
                if now.duration_since(*front) > minute {
                    self.recent.pop_front();
                } else {
                    break;
                }
            }
            if self.recent.len() >= Self::MAX_PER_MINUTE {
                return false;
            }
            self.recent.push_back(now);
        }
        self.last = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn data(wav: &[u8]) -> Vec<i16> {
        wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect()
    }

    #[test]
    fn wav_header_is_valid() {
        let w = render(Cue::Fix { fixes: 1 }, 50);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(&w[8..12], b"WAVE");
        let declared = u32::from_le_bytes([w[40], w[41], w[42], w[43]]) as usize;
        assert_eq!(declared, w.len() - 44);
    }

    #[test]
    fn cue_lengths_match_the_spec() {
        let ms = |w: &[u8]| (data(w).len() * 1000).div_ceil(SAMPLE_RATE as usize);
        assert_eq!(ms(&render(Cue::Tick, 50)), 28);
        assert_eq!(ms(&render(Cue::Fix { fixes: 1 }, 50)), 160);
        assert_eq!(ms(&render(Cue::Soft, 50)), 70);
    }

    #[test]
    fn undo_is_the_tick_reversed() {
        let mut tick = data(&render(Cue::Tick, 50));
        tick.reverse();
        assert_eq!(tick, data(&render(Cue::Undo, 50)));
    }

    #[test]
    fn volume_scales_amplitude_and_zero_is_silent() {
        let peak = |v: u8| {
            data(&render(Cue::Soft, v))
                .iter()
                .map(|s| s.unsigned_abs())
                .max()
                .unwrap_or(0)
        };
        assert_eq!(peak(0), 0);
        assert!(peak(100) > peak(50));
        assert!(f32::from(peak(100)) <= 0.5 * f32::from(i16::MAX) + 1.0);
    }

    #[test]
    fn more_fixes_raise_the_pitch() {
        let zero_crossings = |fixes| {
            let d = data(&render(Cue::Fix { fixes }, 100));
            d.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count()
        };
        assert!(zero_crossings(4) > zero_crossings(1));
    }

    #[test]
    fn gate_enforces_gap_and_per_minute_cap() {
        let mut g = SoundGate::default();
        let t0 = Instant::now();
        assert!(g.allow(t0, true));
        assert!(!g.allow(t0 + Duration::from_millis(100), true));
        for i in 1..SoundGate::MAX_PER_MINUTE {
            assert!(g.allow(t0 + Duration::from_secs(i as u64), true));
        }
        assert!(!g.allow(t0 + Duration::from_secs(10), true));
        assert!(g.allow(t0 + Duration::from_secs(10), false));
        assert!(g.allow(t0 + Duration::from_secs(70), true));
    }
}
