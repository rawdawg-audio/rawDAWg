//! The velocity adjustment of a MIDI input device (ADR 0023): a multiplier or a fixed velocity,
//! applied to each note-on once, on the device's own thread, before anything else sees it.

use std::num::NonZeroU8;
use std::sync::atomic::{AtomicU32, Ordering};

/// How a device's note-on velocities are adjusted. Always valid: [`VelocityAdjust::new`] is the
/// only way to make one from outside values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VelocityAdjust {
    /// The multiplier in hundredths (25–400).
    percent: u16,
    fixed: Option<NonZeroU8>,
}

impl Default for VelocityAdjust {
    fn default() -> Self {
        Self { percent: 100, fixed: None }
    }
}

impl VelocityAdjust {
    pub const MIN_MULTIPLIER: f32 = 0.25;
    pub const MAX_MULTIPLIER: f32 = 4.0;

    /// Any input becomes a valid setting: the multiplier is rounded to 0.01 and kept within
    /// 0.25–4.00 (1.00 when it is not a number), a fixed velocity of 0 is none, one above 127
    /// is 127.
    pub fn new(multiplier: f32, fixed: Option<u8>) -> Self {
        let multiplier = if multiplier.is_finite() { multiplier.clamp(Self::MIN_MULTIPLIER, Self::MAX_MULTIPLIER) } else { 1.0 };
        Self { percent: (multiplier * 100.0).round() as u16, fixed: fixed.and_then(|v| NonZeroU8::new(v.min(127))) }
    }

    pub fn multiplier(self) -> f32 {
        f32::from(self.percent) / 100.0
    }

    pub fn fixed(self) -> Option<u8> {
        self.fixed.map(NonZeroU8::get)
    }

    pub fn is_default(self) -> bool {
        self == Self::default()
    }

    /// The velocity (1–127) a note-on of velocity `raw` (1–127) gets: the fixed one, else `raw`
    /// times the multiplier, to the nearest (halves up), never 0 and never above 127.
    pub fn apply(self, raw: u8) -> u8 {
        match self.fixed {
            Some(v) => v.get(),
            None => ((u32::from(raw) * u32::from(self.percent) + 50) / 100).clamp(1, 127) as u8,
        }
    }

    fn pack(self) -> u32 {
        u32::from(self.percent) | u32::from(self.fixed.map_or(0, NonZeroU8::get)) << 16
    }

    fn unpack(word: u32) -> Self {
        Self { percent: word as u16, fixed: NonZeroU8::new((word >> 16) as u8) }
    }
}

/// A device's setting and its last note, shared by the UI (which sets and shows them) and the
/// device's thread (which applies the setting). No lock: the whole setting is one word, so a
/// note never reads a multiplier of one setting and a fixed velocity of another.
#[derive(Debug)]
pub(crate) struct VelocityCell {
    setting: AtomicU32,
    /// `raw << 8 | adjusted` of the last note-on, 0 before the first.
    last: AtomicU32,
}

impl Default for VelocityCell {
    fn default() -> Self {
        Self { setting: AtomicU32::new(VelocityAdjust::default().pack()), last: AtomicU32::new(0) }
    }
}

impl VelocityCell {
    pub fn set(&self, adjust: VelocityAdjust) {
        self.setting.store(adjust.pack(), Ordering::Relaxed);
    }

    pub fn get(&self) -> VelocityAdjust {
        VelocityAdjust::unpack(self.setting.load(Ordering::Relaxed))
    }

    /// The last note-on's velocity as received and as adjusted.
    pub fn last(&self) -> Option<(u8, u8)> {
        let word = self.last.load(Ordering::Relaxed);
        (word != 0).then_some(((word >> 8) as u8, word as u8))
    }

    /// The adjusted velocity of one note-on, noted for the monitor. `velocity` is the parser's
    /// (`raw / 127`), and is returned as it came when the setting leaves it alone.
    pub fn adjust(&self, velocity: f32) -> f32 {
        let raw = (velocity * 127.0).round().clamp(1.0, 127.0) as u8;
        let adjusted = self.get().apply(raw);
        self.last.store(u32::from(raw) << 8 | u32::from(adjusted), Ordering::Relaxed);
        if adjusted == raw { velocity } else { f32::from(adjusted) / 127.0 }
    }
}

/// What identifies a device for its velocity setting: its name. On Linux midir ends a port's
/// name with its ALSA address (`"Keys:Keys MIDI 1 24:0"`), which follows the order devices were
/// plugged in, so it is left out.
pub(crate) fn device_key(name: &str) -> &str {
    if cfg!(target_os = "linux") { without_alsa_address(name) } else { name }
}

fn without_alsa_address(name: &str) -> &str {
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match name.rsplit_once(' ') {
        Some((rest, address)) if address.split_once(':').is_some_and(|(client, port)| number(client) && number(port)) => rest,
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_multiplier_scales_rounds_and_saturates() {
        for (raw, multiplier, want) in [(40, 2.0, 80), (100, 2.0, 127), (3, 0.5, 2), (1, 0.25, 1), (127, 0.25, 32), (64, 1.0, 64), (127, 4.0, 127)] {
            assert_eq!(VelocityAdjust::new(multiplier, None).apply(raw), want, "{raw} at {multiplier}×");
        }
        for percent in 25..=400u16 {
            let adjust = VelocityAdjust::new(f32::from(percent) / 100.0, None);
            assert_eq!(adjust.percent, percent, "every 0.01 step is kept");
            for raw in 1..=127u8 {
                assert!((1..=127).contains(&adjust.apply(raw)), "{raw} at {percent} %");
            }
        }
        assert!((1..=127u8).all(|raw| VelocityAdjust::default().apply(raw) == raw), "1.00× changes nothing");
    }

    #[test]
    fn a_fixed_velocity_replaces_every_note_on_velocity() {
        for multiplier in [0.25, 1.0, 4.0] {
            for fixed in [1, 100, 127] {
                let adjust = VelocityAdjust::new(multiplier, Some(fixed));
                assert!((1..=127).all(|raw| adjust.apply(raw) == fixed), "fixed {fixed} at {multiplier}×");
            }
        }
    }

    #[test]
    fn any_stored_setting_becomes_a_valid_one() {
        let made = |multiplier, fixed| {
            let a = VelocityAdjust::new(multiplier, fixed);
            (a.multiplier(), a.fixed())
        };
        assert_eq!(made(f32::NAN, Some(0)), (1.0, None));
        assert_eq!(made(f32::INFINITY, None), (1.0, None));
        assert_eq!(made(0.0, Some(200)), (0.25, Some(127)));
        assert_eq!(made(-3.0, None), (0.25, None));
        assert_eq!(made(99.0, Some(1)), (4.0, Some(1)));
    }

    #[test]
    fn the_cell_keeps_the_whole_setting_and_the_last_note() {
        let cell = VelocityCell::default();
        assert!(cell.get().is_default());
        assert_eq!(cell.last(), None, "no note yet");
        for adjust in [VelocityAdjust::new(4.0, Some(127)), VelocityAdjust::new(0.25, Some(1)), VelocityAdjust::new(2.0, None)] {
            cell.set(adjust);
            assert_eq!(cell.get(), adjust);
        }
        assert_eq!(cell.adjust(40.0 / 127.0), 80.0 / 127.0);
        assert_eq!(cell.last(), Some((40, 80)));
    }

    #[test]
    fn the_device_key_drops_the_alsa_address_and_nothing_else() {
        assert_eq!(without_alsa_address("microKEY2:microKEY2 MIDI 1 24:0"), "microKEY2:microKEY2 MIDI 1");
        assert_eq!(without_alsa_address("microKEY2:microKEY2 MIDI 1 128:12"), "microKEY2:microKEY2 MIDI 1");
        for name in ["microKEY2", "Launchkey 49", "Keys: 24", "Keys 24:", "Keys :0", "Keys a:0", "24:0", ""] {
            assert_eq!(without_alsa_address(name), name);
        }
        let named = device_key("Keys 24:0");
        assert_eq!(named, if cfg!(target_os = "linux") { "Keys" } else { "Keys 24:0" });
    }
}
