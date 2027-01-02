//! Delay (`native.fx.delay`): stereo, ping-pong, tape (wow + saturation), multitap
//! (16 taps with time/gain/pan) and reverse (segments, latency reported).
//! Time in ms or tempo-synced; feedback bounded below unity with a soft clip;
//! damping low-pass and high-pass in the feedback path.

use crate::common::{Params, Preset, TAIL_DB};
use rawdawg_dsp::delayline::LongDelayLine;
use rawdawg_dsp::math::{db_to_lin, decay_frames, fast_tanh, lin_to_db};
use rawdawg_dsp::processor::{PrepareError, PrepareSpec, ProcessContext, Processor, Tail};
use rawdawg_types::events::EventKind;
use rawdawg_types::params::{ParamCategory, ParamMapping, ParamUnit};
use rawdawg_types::{ParamDescriptor, ParamId};

pub const TYPE_ID: &str = "native.fx.delay";
pub const DISPLAY_NAME: &str = "Delay";
pub const STATE_VERSION: u32 = 1;
/// The longest of the Time knob.
pub const MAX_TIME_MS: f32 = 2000.0;
/// The longest synced time: 1/1 at the slowest tempo, 20 BPM.
pub const MAX_SYNC_MS: f32 = 12_000.0;
/// The latest tap, in times the base time.
pub const MAX_TAP_RATIO: f32 = 4.0;
pub const MAX_TAPS: usize = 16;
pub const MAX_FEEDBACK: f32 = 0.98;

pub const P_MODE: u32 = 1;
pub const P_TIME: u32 = 2;
pub const P_SYNC: u32 = 3;
pub const P_FEEDBACK: u32 = 4;
pub const P_MIX: u32 = 5;
pub const P_DAMP: u32 = 6;
pub const P_HIGHPASS: u32 = 7;
pub const P_OFFSET: u32 = 8;
pub const P_WOW_RATE: u32 = 9;
pub const P_WOW_DEPTH: u32 = 10;
pub const P_DRIVE: u32 = 11;
pub const P_WIDTH: u32 = 12;
/// Multitap: `tap_param(t, T_*)`.
pub const T_ON: u32 = 0;
pub const T_TIME: u32 = 1;
pub const T_GAIN: u32 = 2;
pub const T_PAN: u32 = 3;
pub const fn tap_param(tap: usize, offset: u32) -> u32 {
    100 + tap as u32 * 4 + offset
}

pub const MODE_LABELS: [&str; 5] = ["Stereo", "Ping-pong", "Tape", "Multitap", "Reverse"];
/// Sync divisions in quarter notes: off, 1/32, 1/16T, 1/16, 1/8T, 1/16., 1/8, 1/4T, 1/8., 1/4, 1/2T, 1/4., 1/2, 1/1.
pub const SYNC_LABELS: [&str; 14] = ["Off (ms)", "1/32", "1/16T", "1/16", "1/8T", "1/16.", "1/8", "1/4T", "1/8.", "1/4", "1/2T", "1/4.", "1/2", "1/1"];
pub const SYNC_QUARTERS: [f32; 14] = [0.0, 0.125, 1.0 / 6.0, 0.25, 1.0 / 3.0, 0.375, 0.5, 2.0 / 3.0, 0.75, 1.0, 4.0 / 3.0, 1.5, 2.0, 4.0];

macro_rules! descriptors {
    ($($t:expr),*) => {
        [
            ParamDescriptor::continuous(P_MODE, "mode", "Mode", ParamUnit::None, ParamMapping::Discrete { steps: 5 }, 0.0, ParamCategory::Topology).stepped().with_labels(&MODE_LABELS),
            ParamDescriptor::continuous(P_TIME, "time", "Time", ParamUnit::Milliseconds, ParamMapping::Log { min: 1.0, max: 2000.0 }, 0.7598, ParamCategory::Effects).with_smoothing(60.0),
            ParamDescriptor::continuous(P_SYNC, "sync", "Sync", ParamUnit::None, ParamMapping::Discrete { steps: 14 }, 0.0, ParamCategory::Effects).stepped().with_labels(&SYNC_LABELS),
            ParamDescriptor::continuous(P_FEEDBACK, "feedback", "Feedback", ParamUnit::Percent, ParamMapping::Linear { min: 0.0, max: 98.0 }, 0.4, ParamCategory::Effects).with_smoothing(20.0),
            ParamDescriptor::continuous(P_MIX, "mix", "Mix", ParamUnit::Percent, ParamMapping::Linear { min: 0.0, max: 100.0 }, 0.35, ParamCategory::Mix).with_smoothing(20.0),
            ParamDescriptor::continuous(P_DAMP, "damp", "Damping", ParamUnit::Hertz, ParamMapping::Log { min: 500.0, max: 20_000.0 }, 0.7, ParamCategory::Effects).with_smoothing(30.0),
            ParamDescriptor::continuous(P_HIGHPASS, "highpass", "Low cut", ParamUnit::Hertz, ParamMapping::Log { min: 20.0, max: 2000.0 }, 0.3, ParamCategory::Effects).with_smoothing(30.0),
            ParamDescriptor::continuous(P_OFFSET, "offset", "L/R offset", ParamUnit::Percent, ParamMapping::Linear { min: -50.0, max: 50.0 }, 0.5, ParamCategory::Effects).with_smoothing(60.0),
            ParamDescriptor::continuous(P_WOW_RATE, "wow_rate", "Wow rate", ParamUnit::Hertz, ParamMapping::Log { min: 0.05, max: 8.0 }, 0.4, ParamCategory::Modulation),
            ParamDescriptor::continuous(P_WOW_DEPTH, "wow_depth", "Wow depth", ParamUnit::Milliseconds, ParamMapping::Linear { min: 0.0, max: 10.0 }, 0.15, ParamCategory::Modulation).with_smoothing(50.0),
            ParamDescriptor::continuous(P_DRIVE, "drive", "Tape drive", ParamUnit::Decibel, ParamMapping::Linear { min: 0.0, max: 24.0 }, 0.25, ParamCategory::Effects).with_smoothing(20.0),
            ParamDescriptor::continuous(P_WIDTH, "width", "Width", ParamUnit::Percent, ParamMapping::Linear { min: 0.0, max: 100.0 }, 1.0, ParamCategory::Mix).with_smoothing(20.0),
            $(
                ParamDescriptor::continuous(tap_param($t, T_ON), concat!("tap", $t, ".on"), concat!("Tap ", $t, " on"), ParamUnit::None, ParamMapping::Toggle, if $t < 4 { 1.0 } else { 0.0 }, ParamCategory::Effects).stepped(),
                ParamDescriptor::continuous(tap_param($t, T_TIME), concat!("tap", $t, ".time"), concat!("Tap ", $t, " time"), ParamUnit::Ratio, ParamMapping::Linear { min: 0.0, max: 4.0 }, ($t as f32 + 1.0) / 16.0, ParamCategory::Effects).with_smoothing(60.0),
                ParamDescriptor::continuous(tap_param($t, T_GAIN), concat!("tap", $t, ".gain"), concat!("Tap ", $t, " gain"), ParamUnit::Decibel, ParamMapping::Linear { min: -48.0, max: 6.0 }, (48.0 - 3.0 * $t as f32) / 54.0, ParamCategory::Effects).with_smoothing(20.0),
                ParamDescriptor::continuous(tap_param($t, T_PAN), concat!("tap", $t, ".pan"), concat!("Tap ", $t, " pan"), ParamUnit::None, ParamMapping::Linear { min: -1.0, max: 1.0 }, if $t % 2 == 0 { 0.3 } else { 0.7 }, ParamCategory::Effects).with_smoothing(20.0),
            )*
        ]
    };
}
pub static DESCRIPTORS: [ParamDescriptor; 12 + MAX_TAPS * 4] = descriptors!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);

pub static PRESETS: [Preset; 7] = [
    Preset { name: "Slapback", description: "Stereo 110 ms, little feedback", values: &[("mode", 0.0), ("time", 110.0), ("feedback", 12.0), ("mix", 30.0), ("offset", 8.0)] },
    Preset { name: "Dotted eighth", description: "Synced 1/8. with damping", values: &[("mode", 0.0), ("sync", 8.0), ("feedback", 45.0), ("mix", 35.0), ("damp", 4000.0)] },
    Preset { name: "Ping-pong 1/4", description: "Alternating left/right quarter notes", values: &[("mode", 1.0), ("sync", 9.0), ("feedback", 55.0), ("mix", 40.0)] },
    Preset {
        name: "Tape wobble",
        description: "Tape mode with wow and saturation, dark repeats",
        values: &[("mode", 2.0), ("time", 380.0), ("feedback", 60.0), ("mix", 35.0), ("damp", 2500.0), ("wow_rate", 0.6), ("wow_depth", 3.0), ("drive", 9.0)],
    },
    Preset {
        name: "Multitap rhythm",
        description: "Four taps at 1/4, 1/2, 3/4 and 1× the time, panned",
        values: &[
            ("mode", 3.0),
            ("time", 600.0),
            ("feedback", 20.0),
            ("mix", 40.0),
            ("tap0.time", 0.25),
            ("tap1.time", 0.5),
            ("tap2.time", 0.75),
            ("tap3.time", 1.0),
            ("tap0.gain", -2.0),
            ("tap1.gain", -5.0),
            ("tap2.gain", -8.0),
            ("tap3.gain", -11.0),
        ],
    },
    Preset { name: "Reverse 1/2", description: "Half-bar segments played backwards", values: &[("mode", 4.0), ("sync", 12.0), ("feedback", 0.0), ("mix", 50.0)] },
    Preset {
        name: "Dub throw",
        description: "Long feedback, heavy damping and drive",
        values: &[("mode", 1.0), ("time", 500.0), ("feedback", 80.0), ("mix", 45.0), ("damp", 1500.0), ("drive", 6.0)],
    },
];

struct Channel {
    line: LongDelayLine,
    damp_z: f32,
    hp_z: f32,
}

pub struct Delay {
    params: Params,
    sr: f32,
    ch: [Channel; 2],
    /// Current (smoothed) delay times in samples.
    time_smp: [f64; 2],
    wow_phase: f32,
    // reverse mode: a segment's length, the place in it, and whether there is one before it to play
    seg_len: usize,
    seg_pos: usize,
    seg_ready: bool,
    latency: u32,
    /// The host's tempo in the last block: a synced delay's echoes last as long as it says.
    tempo: f64,
}

impl Default for Delay {
    fn default() -> Self {
        Self::new()
    }
}

fn new_channel(cap: usize) -> Channel {
    Channel { line: LongDelayLine::new(cap), damp_z: 0.0, hp_z: 0.0 }
}

impl Delay {
    pub fn new() -> Self {
        Self {
            params: Params::new(&DESCRIPTORS),
            sr: 48_000.0,
            ch: [new_channel(0), new_channel(0)],
            time_smp: [24_000.0; 2],
            wow_phase: 0.0,
            seg_len: 1,
            seg_pos: 0,
            seg_ready: false,
            latency: 0,
            tempo: 120.0,
        }
    }

    pub fn mode(&self) -> usize {
        self.params.as_index(P_MODE).min(4)
    }

    /// Base delay time in ms for the current settings and tempo.
    pub fn base_time_ms(&self, tempo_bpm: f64) -> f32 {
        let sync = self.params.as_index(P_SYNC);
        if sync > 0 && sync < SYNC_QUARTERS.len() {
            let beat_ms = 60_000.0 / tempo_bpm.clamp(20.0, 400.0) as f32;
            (beat_ms * SYNC_QUARTERS[sync]).clamp(1.0, MAX_SYNC_MS)
        } else {
            self.params.phys(P_TIME).clamp(1.0, MAX_TIME_MS)
        }
    }

    /// The length of a reverse segment of `ms`, in samples.
    fn segment(&self, ms: f32) -> usize {
        ((ms / 1000.0 * self.sr) as usize).max(32)
    }

    fn configure_reverse(&mut self, tempo_bpm: f64) {
        let len = self.segment(self.base_time_ms(tempo_bpm));
        if len != self.seg_len {
            self.seg_len = len;
            self.seg_pos = 0;
            self.seg_ready = false;
        }
        self.latency = if self.mode() == 4 { self.seg_len as u32 } else { 0 };
    }

    /// Tap definitions (on, time ratio, gain dB, pan) for the UI.
    pub fn taps(&self) -> [(bool, f32, f32, f32); MAX_TAPS] {
        let mut out = [(false, 0.0f32, 0.0f32, 0.0f32); MAX_TAPS];
        for (t, o) in out.iter_mut().enumerate() {
            *o = (self.params.as_bool(tap_param(t, T_ON)), self.params.phys(tap_param(t, T_TIME)), self.params.phys(tap_param(t, T_GAIN)), self.params.phys(tap_param(t, T_PAN)));
        }
        out
    }
}

impl Processor for Delay {
    fn type_id(&self) -> &'static str {
        TYPE_ID
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn descriptors(&self) -> &'static [ParamDescriptor] {
        &DESCRIPTORS
    }
    fn prepare(&mut self, spec: &PrepareSpec) -> Result<(), PrepareError> {
        if !spec.is_valid() {
            return Err(PrepareError::UnsupportedSampleRate);
        }
        self.sr = spec.sample_rate as f32;
        self.params.set_sample_rate(self.sr);
        // the left line holds the latest tap; both hold two reverse segments, which is more than the
        // L/R offset and the wow need
        let longest = |rounds: f32| (MAX_SYNC_MS / 1000.0 * self.sr * rounds) as usize + 64;
        self.ch = [new_channel(longest(MAX_TAP_RATIO)), new_channel(longest(2.0))];
        self.seg_len = 0;
        self.configure_reverse(120.0);
        self.reset();
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let frames = ctx.audio.frames;
        for ev in ctx.events {
            if let EventKind::Param { id, value } = ev.kind {
                self.params.set(id, value);
            }
        }
        ctx.audio.copy_input_to_output();
        if ctx.audio.outputs.len() < 2 {
            return;
        }
        let tempo = ctx.transport.tempo_bpm;
        self.tempo = tempo;
        let mode = self.mode();
        let base_ms = if self.params.as_index(P_SYNC) > 0 { self.base_time_ms(tempo) } else { self.params.phys_smoothed(P_TIME, frames).clamp(1.0, MAX_TIME_MS) };
        let fb = (self.params.phys_smoothed(P_FEEDBACK, frames) / 100.0).clamp(0.0, MAX_FEEDBACK);
        let mix = (self.params.phys_smoothed(P_MIX, frames) / 100.0).clamp(0.0, 1.0);
        let damp_hz = self.params.phys_smoothed(P_DAMP, frames);
        let hp_hz = self.params.phys_smoothed(P_HIGHPASS, frames);
        let offset = self.params.phys_smoothed(P_OFFSET, frames) / 100.0;
        let width = (self.params.phys_smoothed(P_WIDTH, frames) / 100.0).clamp(0.0, 1.0);
        let drive = db_to_lin(self.params.phys_smoothed(P_DRIVE, frames)).max(1.0);
        let wow_rate = self.params.phys(P_WOW_RATE);
        let wow_depth = self.params.phys_smoothed(P_WOW_DEPTH, frames);
        let damp_c = 1.0 - (-std::f32::consts::TAU * damp_hz / self.sr).exp();
        let hp_c = 1.0 - (-std::f32::consts::TAU * hp_hz / self.sr).exp();
        let base_smp = f64::from(base_ms) / 1000.0 * f64::from(self.sr);
        let (first, rest) = ctx.audio.outputs.split_at_mut(1);
        let (l, r) = (&mut first[0][..frames], &mut rest[0][..frames]);
        let inputs = ctx.audio.inputs;
        if mode == 4 {
            // reverse: play the previous segment backwards while recording the current one
            if self.segment(base_ms) != self.seg_len {
                self.configure_reverse(tempo);
            }
            for i in 0..frames {
                let (xl, xr) = (inputs[0][i], inputs[1][i]);
                // this segment moves on by a sample while the one before it is read back by one
                let back = 2 * self.seg_pos;
                let (wl, wr) = if self.seg_ready { (self.ch[0].line.read(back), self.ch[1].line.read(back)) } else { (0.0, 0.0) };
                // feedback: the reversed output re-enters the segment
                self.ch[0].line.push(xl + wl * fb);
                self.ch[1].line.push(xr + wr * fb);
                self.seg_pos += 1;
                if self.seg_pos >= self.seg_len {
                    self.seg_pos = 0;
                    self.seg_ready = true;
                }
                l[i] = xl + (wl - xl) * mix;
                r[i] = xr + (wr - xr) * mix;
            }
            return;
        }
        // the lines hold no segment: Reverse starts with one when it is chosen again
        self.seg_pos = 0;
        self.seg_ready = false;
        let wow_inc = wow_rate / self.sr;
        let time_c = 1.0 - (-1.0 / (0.02 * f64::from(self.sr))).exp(); // 20 ms glide on time changes
        // positive offset delays the right channel, negative the left
        let target_l = (base_smp * f64::from(1.0 + (-offset).max(0.0))).max(1.0);
        let target_r = (base_smp * f64::from(1.0 + offset.max(0.0))).max(1.0);
        let mut tap_gains: [(f64, f32, f32); MAX_TAPS] = [(1.0, 0.0, 0.0); MAX_TAPS];
        let mut n_taps = 0usize;
        if mode == 3 {
            for t in self.taps().iter().filter(|t| t.0) {
                let (pl, pr) = rawdawg_types::units::Pan(f64::from(t.3)).equal_power_gains();
                tap_gains[n_taps] = ((f64::from(t.1) * base_smp).max(1.0), db_to_lin(t.2) * pl * std::f32::consts::SQRT_2, db_to_lin(t.2) * pr * std::f32::consts::SQRT_2);
                n_taps += 1;
            }
        }
        for i in 0..frames {
            let (xl, xr) = (inputs[0][i], inputs[1][i]);
            self.time_smp[0] += time_c * (target_l - self.time_smp[0]);
            self.time_smp[1] += time_c * (target_r - self.time_smp[1]);
            let mut wow = 0.0f64;
            if mode == 2 {
                self.wow_phase = (self.wow_phase + wow_inc).fract();
                wow = f64::from((self.wow_phase * std::f32::consts::TAU).sin() * wow_depth / 1000.0 * self.sr);
            }
            // a line is read before this sample goes into it: its latest is one sample old already
            let echo = |line: &LongDelayLine, time: f64| line.read_frac(time - 1.0);
            let (dl, dr) = match mode {
                3 => {
                    let mut al = 0.0;
                    let mut ar = 0.0;
                    for (t, gl, gr) in &tap_gains[..n_taps] {
                        let v = echo(&self.ch[0].line, *t);
                        al += v * gl;
                        ar += v * gr;
                    }
                    (al, ar)
                }
                _ => (echo(&self.ch[0].line, self.time_smp[0] + wow), echo(&self.ch[1].line, self.time_smp[1] + wow)),
            };
            // feedback path: damping low-pass, low cut, bounded gain with a soft clip
            let (fl, fr) = match mode {
                1 => (dr, dl), // ping-pong crosses
                3 => {
                    let f = echo(&self.ch[0].line, self.time_smp[0]);
                    (f, f)
                }
                _ => (dl, dr),
            };
            let mut wet_in_l = fl * fb;
            let mut wet_in_r = fr * fb;
            for (c, v) in [(0usize, &mut wet_in_l), (1, &mut wet_in_r)] {
                let ch = &mut self.ch[c];
                ch.damp_z += damp_c * (*v - ch.damp_z);
                let lp = ch.damp_z;
                ch.hp_z += hp_c * (lp - ch.hp_z);
                *v = lp - ch.hp_z;
            }
            if mode == 2 {
                // no gain for quiet sounds: in the loop it would add to the feedback, and the echoes
                // would never fade (issue #189)
                wet_in_l = fast_tanh(wet_in_l * drive) / drive;
                wet_in_r = fast_tanh(wet_in_r * drive) / drive;
            } else {
                wet_in_l = fast_tanh(wet_in_l);
                wet_in_r = fast_tanh(wet_in_r);
            }
            match mode {
                1 => {
                    let mono = 0.5 * (xl + xr);
                    self.ch[0].line.push(mono + wet_in_l);
                    self.ch[1].line.push(wet_in_r);
                }
                3 => {
                    let mono = 0.5 * (xl + xr);
                    self.ch[0].line.push(mono + wet_in_l);
                    self.ch[1].line.push(0.0);
                }
                _ => {
                    self.ch[0].line.push(xl + wet_in_l);
                    self.ch[1].line.push(xr + wet_in_r);
                }
            }
            // width on the wet signal
            let mid = 0.5 * (dl + dr);
            let side = 0.5 * (dl - dr) * width;
            let (wl, wr) = (mid + side, mid - side);
            l[i] = xl + (wl - xl) * mix;
            r[i] = xr + (wr - xr) * mix;
        }
    }
    fn reset(&mut self) {
        for c in &mut self.ch {
            c.line.reset();
            c.damp_z = 0.0;
            c.hp_z = 0.0;
        }
        self.wow_phase = 0.0;
        self.seg_pos = 0;
        self.seg_ready = false;
        self.params.snap_all();
        let t = f64::from(self.params.phys(P_TIME) / 1000.0 * self.sr);
        self.time_smp = [t, t];
    }
    fn latency_frames(&self) -> u32 {
        self.latency
    }
    fn tail(&self) -> Tail {
        let mode = self.mode();
        let fb = self.params.phys(P_FEEDBACK) / 100.0;
        if fb >= 0.97 {
            return Tail::Unknown;
        }
        let ms = |ms: f32| ms / 1000.0 * self.sr;
        let base = ms(self.base_time_ms(self.tempo));
        // one round of the loop, and the last echo it is heard through
        let (round, out, boost_db) = match mode {
            3 => {
                let on = || self.taps().into_iter().filter(|t| t.0);
                let gain: f32 = on().map(|t| db_to_lin(t.2) * std::f32::consts::SQRT_2).sum();
                // the loop is read from the left line, which a negative offset makes longer
                let round = base * (1.0 + (-self.params.phys(P_OFFSET) / 100.0).max(0.0));
                (round, on().map(|t| t.1 * base).fold(0.0, f32::max), lin_to_db(gain).max(0.0))
            }
            // a segment is heard after it ends, backwards: its start comes last
            4 => (base, 2.0 * base, 0.0),
            _ => {
                let offset = 1.0 + self.params.phys(P_OFFSET).abs() / 100.0;
                let wow = if mode == 2 { ms(self.params.phys(P_WOW_DEPTH)) } else { 0.0 };
                let echo = base * offset + wow;
                (echo, echo, 0.0)
            }
        };
        // while the input lasts, its echoes add up, in all but the reverse mode no louder than the
        // soft clip lets them
        let sum_db = -lin_to_db(1.0 - fb);
        let db = TAIL_DB + boost_db + if mode == 4 { sum_db } else { sum_db.min(6.0) };
        // the damping delays every round a little, and the low cut rings once
        let filter = |hz: f32, frames: f32| if fb > 0.0 { frames / std::f32::consts::TAU / hz * self.sr } else { 0.0 };
        let round = round + filter(self.params.phys(P_DAMP), 1.0);
        let low_cut = filter(self.params.phys(P_HIGHPASS), db * std::f32::consts::LN_10 / 20.0);
        Tail::Frames((round * decay_frames(fb, db).ceil() + out + low_cut) as u32 + 64)
    }
    fn param(&self, id: ParamId) -> Option<f32> {
        self.params.param(id)
    }
    fn set_param(&mut self, id: ParamId, normalized: f32) -> bool {
        let ok = self.params.set(id, normalized);
        if ok && (id.0 == P_MODE || id.0 == P_SYNC || id.0 == P_TIME) {
            self.configure_reverse(120.0);
        }
        ok
    }
    fn save_state(&self) -> Vec<u8> {
        self.params.save(STATE_VERSION)
    }
    fn load_state(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.params.load(bytes, STATE_VERSION)?;
        self.seg_len = 0;
        self.configure_reverse(120.0);
        let t = f64::from(self.params.phys(P_TIME) / 1000.0 * self.sr);
        self.time_smp = [t, t];
        Ok(())
    }
}
