//! The synth's arpeggiator (SYN-11, ADR 0020): between the events a [`Synth`](crate::Synth) gets
//! and its voices. While on, it holds the keys played and starts notes of its own, one step at a
//! time: on the song's grid while the transport moves ([`TransportView::segments`]), on a free
//! clock at the current tempo while it stands still. While off, every event passes as it comes
//! and it only notes which keys are down, so switching on can take them over. The behaviour is
//! specified in `docs/plans/arpeggiator.md`, "Behaviour".
//!
//! It hands each event to the synth in time order ([`Out`]). The synth owns its voices, so the
//! arpeggiator owes releases for its own notes only.
//!
//! Time inside it is its own clock: frames played since it was built, carried across patch
//! changes. Gates and the free clock are measured on it, so a loop wrap or a seek never shortens
//! a note. Grid lines are counted from the song's start and each is converted to a frame once, so
//! the output does not depend on how blocks are cut.
//!
//! Real-time: [`Arp::run`] allocates nothing, takes no lock, and takes at most one step a frame.

use rawdawg_dsp::processor::{ArpRelease, ArpReleaseBy, PressId, TransportSegment, TransportView};
use rawdawg_types::events::{EventKind, EventSource, PITCH_NOTE_ID, TimedEvent, release_addresses};
use rawdawg_types::params::{ParamCategory, ParamDescriptor, ParamMapping, ParamUnit};
use rawdawg_types::units::PPQ;
use serde::{Deserialize, Serialize};

/// Highest octave range.
pub const MAX_OCTAVES: u8 = 4;
/// Shortest gate, as a fraction of the step.
pub const MIN_GATE: f32 = 0.05;
/// Key presses held at once; one more is refused and counted.
pub const MAX_PRESSES: usize = 128;
/// Distinct pitches arpeggiated; a press of one more is refused and counted.
pub const MAX_PITCHES: usize = 32;
/// Notes of its own sounding at once; a further one ends the earliest first.
pub const MAX_PENDING: usize = 128;
/// The presses let go on one frame an arpeggiator remembers for a take's unlatch on it: only a
/// press it held when the frame began is remembered, and it held at most [`MAX_PRESSES`].
const JUST_UP: usize = MAX_PRESSES;
/// What the release messages of a block did, press by press: two messages' worth.
const RELEASE_LOG: usize = 2 * (MAX_PRESSES + MAX_PENDING);

/// The arpeggiator's parameters of `native.synth`. IDs are permanent once released.
pub const P_ON: u32 = 60;
pub const P_MODE: u32 = 61;
pub const P_RATE: u32 = 62;
pub const P_OCTAVES: u32 = 63;
pub const P_GATE: u32 = 64;
pub const P_LATCH: u32 = 65;

/// In what order the held keys play.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Up,
    Down,
    UpDown,
    DownUp,
    AsPlayed,
    Random,
    Chord,
}

impl Mode {
    pub const ALL: [Mode; 7] = [Mode::Up, Mode::Down, Mode::UpDown, Mode::DownUp, Mode::AsPlayed, Mode::Random, Mode::Chord];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }

    pub fn label(self) -> &'static str {
        MODE_LABELS[self.index()]
    }

    /// Down and Down-up start at the top.
    pub fn starts_descending(self) -> bool {
        matches!(self, Mode::Down | Mode::DownUp)
    }
}

/// How long each step lasts, as a note value (D dotted, T triplet). Every rate is a whole
/// number of ticks at PPQ 960.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rate {
    #[serde(rename = "1/1")]
    Whole,
    #[serde(rename = "1/2")]
    Half,
    #[serde(rename = "1/4D")]
    QuarterDotted,
    #[serde(rename = "1/2T")]
    HalfTriplet,
    #[serde(rename = "1/4")]
    Quarter,
    #[serde(rename = "1/8D")]
    EighthDotted,
    #[serde(rename = "1/4T")]
    QuarterTriplet,
    #[serde(rename = "1/8")]
    Eighth,
    #[serde(rename = "1/16D")]
    SixteenthDotted,
    #[serde(rename = "1/8T")]
    EighthTriplet,
    #[serde(rename = "1/16")]
    Sixteenth,
    #[serde(rename = "1/16T")]
    SixteenthTriplet,
    #[serde(rename = "1/32")]
    ThirtySecond,
    #[serde(rename = "1/32T")]
    ThirtySecondTriplet,
}

impl Rate {
    /// Longest first, as the Rate list shows them.
    pub const ALL: [Rate; 14] = [
        Rate::Whole,
        Rate::Half,
        Rate::QuarterDotted,
        Rate::HalfTriplet,
        Rate::Quarter,
        Rate::EighthDotted,
        Rate::QuarterTriplet,
        Rate::Eighth,
        Rate::SixteenthDotted,
        Rate::EighthTriplet,
        Rate::Sixteenth,
        Rate::SixteenthTriplet,
        Rate::ThirtySecond,
        Rate::ThirtySecondTriplet,
    ];
    const TICKS: [i64; 14] = [3840, 1920, 1440, 1280, 960, 720, 640, 480, 360, 320, 240, 160, 120, 80];
    /// The shortest step, in ticks (1/32T).
    pub const MIN_TICKS: i64 = 80;

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|r| *r == self).unwrap_or(0)
    }

    /// Length of one step in ticks (PPQ 960).
    pub fn ticks(self) -> i64 {
        Self::TICKS[self.index()]
    }

    pub fn label(self) -> &'static str {
        RATE_LABELS[self.index()]
    }
}

pub const MODE_LABELS: &[&str] = &["Up", "Down", "Up-down", "Down-up", "As played", "Random", "Chord"];
pub const RATE_LABELS: &[&str] = &["1/1", "1/2", "1/4D", "1/2T", "1/4", "1/8D", "1/4T", "1/8", "1/16D", "1/8T", "1/16", "1/16T", "1/32", "1/32T"];

/// Their descriptors, in ID order.
pub const DESCRIPTORS: [ParamDescriptor; 6] = [
    ParamDescriptor::continuous(P_ON, "arp.on", "Arp On", ParamUnit::None, ParamMapping::Toggle, 0.0, ParamCategory::Topology).stepped(),
    ParamDescriptor::continuous(P_MODE, "arp.mode", "Arp Mode", ParamUnit::None, ParamMapping::Discrete { steps: 7 }, 0.0, ParamCategory::Topology)
        .stepped()
        .with_labels(MODE_LABELS),
    ParamDescriptor::continuous(P_RATE, "arp.rate", "Arp Rate", ParamUnit::None, ParamMapping::Discrete { steps: 14 }, 10.0 / 13.0, ParamCategory::Topology)
        .stepped()
        .with_labels(RATE_LABELS),
    ParamDescriptor::continuous(P_OCTAVES, "arp.octaves", "Arp Octaves", ParamUnit::None, ParamMapping::Discrete { steps: 4 }, 0.0, ParamCategory::Topology)
        .stepped()
        .with_display_offset(1),
    ParamDescriptor::continuous(P_GATE, "arp.gate", "Arp Gate", ParamUnit::Percent, ParamMapping::Linear { min: 0.05, max: 1.0 }, 0.45 / 0.95, ParamCategory::Topology)
        .with_smoothing(0.0),
    ParamDescriptor::continuous(P_LATCH, "arp.latch", "Arp Latch", ParamUnit::None, ParamMapping::Toggle, 0.0, ParamCategory::Topology).stepped(),
];

/// What the arpeggiator does: part of the patch ([`crate::Patch::arp`]), with enums as stable
/// strings. A patch without it plays with the arpeggiator off.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArpSettings {
    pub on: bool,
    pub mode: Mode,
    pub rate: Rate,
    /// 1–4.
    pub octaves: u8,
    /// Fraction of the step a note lasts, [`MIN_GATE`]–1.
    pub gate: f32,
    pub latch: bool,
}

impl Default for ArpSettings {
    fn default() -> Self {
        Self { on: false, mode: Mode::Up, rate: Rate::Sixteenth, octaves: 1, gate: 0.5, latch: false }
    }
}

impl ArpSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Refuse values a stored state may not hold (never clamped silently).
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=MAX_OCTAVES).contains(&self.octaves) {
            return Err(format!("arpeggiator octaves {} is outside 1–{MAX_OCTAVES}", self.octaves));
        }
        if !self.gate.is_finite() || !(MIN_GATE..=1.0).contains(&self.gate) {
            return Err(format!("arpeggiator gate {} is outside {MIN_GATE}–1", self.gate));
        }
        Ok(())
    }

    /// The normalized value of a parameter.
    pub fn normalized(&self, id: u32) -> Option<f32> {
        let d = DESCRIPTORS.iter().find(|d| d.id.0 == id)?;
        let phys = match id {
            P_ON => f64::from(u8::from(self.on)),
            P_MODE => self.mode.index() as f64,
            P_RATE => self.rate.index() as f64,
            P_OCTAVES => f64::from(self.octaves.clamp(1, MAX_OCTAVES) - 1),
            P_GATE => f64::from(self.gate),
            P_LATCH => f64::from(u8::from(self.latch)),
            _ => return None,
        };
        Some(d.to_normalized(phys))
    }

    /// Set a parameter from its normalized value (clamped by the descriptor's mapping).
    pub fn set_normalized(&mut self, id: u32, normalized: f32) -> bool {
        let Some(d) = DESCRIPTORS.iter().find(|d| d.id.0 == id) else { return false };
        let phys = d.to_physical(normalized);
        match id {
            P_ON => self.on = phys >= 0.5,
            P_MODE => self.mode = Mode::ALL[(phys as usize).min(Mode::ALL.len() - 1)],
            P_RATE => self.rate = Rate::ALL[(phys as usize).min(Rate::ALL.len() - 1)],
            P_OCTAVES => self.octaves = (phys as u8).min(MAX_OCTAVES - 1) + 1,
            // to 0.1 % steps, so the default reads back exactly as 50 %
            P_GATE => self.gate = (((phys * 1000.0).round() / 1000.0) as f32).clamp(MIN_GATE, 1.0),
            P_LATCH => self.latch = phys >= 0.5,
            _ => return false,
        }
        true
    }
}

/// What the arpeggiator hands the synth, in time order.
pub(crate) enum Out<'a> {
    /// An event of the block, as it came.
    Pass(&'a TimedEvent),
    /// The sustain pedal of a MIDI channel, as the synth's voices should have it from now on.
    Pedal { channel: u8, source: EventSource, down: bool },
    /// It takes over: every note played directly ends.
    EndDirect,
    /// A note of its own starts, for the press `from` (on the same MIDI channel), at the press's
    /// per-note `volume` when it has one (a VST3 silent attack's 0: the step starts silent).
    Start { channel: u8, id: u32, pitch: u8, velocity: f32, volume: Option<f32>, from: Address },
    /// A note of its own ends.
    End { channel: u8, id: u32, pitch: u8 },
    /// A note of its own is cut at once (its key was choked).
    Choke { channel: u8, id: u32, pitch: u8 },
    /// A choke `by` on MIDI `channel` came: its notes played for the presses it addresses that
    /// are past their gate, sounding their release, are cut at once too (review 6366749168).
    CutReleased { channel: u8, by: Address },
}

/// A press as a release addresses it: its source, note id and key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Address {
    pub source: EventSource,
    pub note_id: u32,
    pub pitch: u8,
}

/// A key press.
#[derive(Clone, Copy, Debug)]
struct Press {
    source: EventSource,
    note_id: u32,
    pitch: u8,
    channel: u8,
    velocity: f32,
    /// The key is down (else the pedal or Latch keeps it).
    held: bool,
    order: u64,
    /// Its per-note volume, the last a volume expression gave it: each step it plays starts at it.
    volume: Option<f32>,
    /// A take's unlatch of the frame being played addresses it: whether it keeps the press
    /// ([`Arp::settle_presses`]).
    unlatch: Option<bool>,
}

/// A note of its own sounding, and the frame of its clock it ends at.
#[derive(Clone, Copy, Debug)]
struct Pending {
    at: i64,
    source: EventSource,
    channel: u8,
    id: u32,
    pitch: u8,
    /// The key it plays (`pitch` is that key's, octaves up), and the note id of the press that
    /// played it: a choke of that press cuts it, also once the press is up (review 6365867980).
    key: u8,
    key_id: u32,
}

/// The free clock, while the song stands still: a time of its own in quarter notes that goes on
/// at the tempo (and along the tempo ramp) the song stands still at, so steps follow the tempo
/// curve however blocks are cut (review 6365867980). A step sounds each time it reaches `next`.
#[derive(Clone, Copy, Debug)]
struct Free {
    /// Its time at the start of the span being played.
    pos: f64,
    /// When the next step sounds.
    next: f64,
    /// When the last step sounded.
    last: Option<f64>,
}

/// The grid: the next line to step on (its number, in steps of the rate from the song's start),
/// and the song position its run is expected at next.
#[derive(Clone, Copy, Debug)]
struct Grid {
    next: i64,
    expected_quarters: f64,
}

#[derive(Clone, Copy, Debug, Default)]
struct Position {
    last: Option<u8>,
    descending: bool,
    /// As played: (octave, first press order) of the last step.
    last_played: Option<(u8, u64)>,
    chord_octave: u8,
}

/// A stretch of one block: `start..end`, with the transport segment over it (`None`: the song
/// position stands still).
#[derive(Clone, Copy)]
struct Span {
    start: u32,
    end: u32,
    segment: Option<TransportSegment>,
    sample_rate: f64,
    /// Tempo while the position stands still, at the span's start, and its change a frame.
    tempo_bpm: f64,
    tempo_ramp: f64,
}

impl Span {
    /// Frames a tick lasts at block offset `f` (the free clock's while the song stands still).
    fn frames_per_tick(&self, f: u32) -> f64 {
        let bpm = self.segment.map_or(self.tempo_bpm, |s| s.tempo_after(f64::from(f) - f64::from(s.offset)));
        60.0 * self.sample_rate / (bpm.max(1.0) * PPQ as f64)
    }

    /// The song position at block offset `f`, in ticks (with a fraction).
    fn tick(&self, s: &TransportSegment, f: u32) -> f64 {
        (s.position_quarters + s.quarters_after(f64::from(f) - f64::from(s.offset), self.sample_rate)) * PPQ as f64
    }

    /// The block offset of song tick `tick`, rounded once to the nearest frame, halves up as the
    /// tempo map rounds them. Exact halves are common (1/32T at 44.1 kHz), and positions that
    /// travelled through a host or another block carry a little noise: `NOISE` keeps them on the
    /// same side however blocks are cut. May be outside the span; `None` when a tempo ramping
    /// down never gets there.
    fn frame(&self, s: &TransportSegment, tick: f64) -> Option<i64> {
        const NOISE: f64 = 2e-5;
        let d = s.frames_to(tick / PPQ as f64 - s.position_quarters, self.sample_rate)?;
        Some((f64::from(s.offset) + d + 0.5 + NOISE).floor().clamp(i64::MIN as f64 / 2.0, i64::MAX as f64 / 2.0) as i64)
    }
}

pub(crate) struct Arp {
    /// What it plays with now. The patch holds what was set; a difference is taken on at the start
    /// of the next block, as parameter changes there.
    settings: ArpSettings,
    /// Keys held or kept, dense, at most [`MAX_PRESSES`] (preallocated).
    keys: Vec<Press>,
    order: u64,
    /// The player's sustain pedal per MIDI channel: who pressed it, while down (ADR 0012).
    pedal: [Option<EventSource>; 16],
    /// The pedal the synth's voices were last given.
    given_pedal: [Option<EventSource>; 16],
    pending: [Option<Pending>; MAX_PENDING],
    n_pending: usize,
    pos: Position,
    rng: u64,
    chords: u64,
    next_id: u32,
    /// Its clock: frames played before this block.
    now: i64,
    last_step: Option<i64>,
    free: Option<Free>,
    grid: Option<Grid>,
    chord_start_now: bool,
    settle_now: bool,
    refused: u64,
    /// What the All Notes Off, cancellations and panics of the block did ([`Self::releases`]).
    releases: [Option<ArpRelease>; RELEASE_LOG],
    n_releases: usize,
    releases_lost: u64,
    /// The presses key-ups let go on the frame being played, with that frame (`now` frames): a
    /// take's unlatch that keeps one, on that frame, brings it back ([`Self::settle_presses`]),
    /// which empties them. Only presses held when the frame began: at most [`MAX_PRESSES`].
    just_up: [Option<(i64, Press)>; JUST_UP],
    /// The press order before the frame being played: a press of a higher order was pressed on
    /// it.
    frame_order: u64,
    /// A key-up or a take's unlatch of the frame being played is not settled yet
    /// ([`Self::settle_presses`]).
    unsettled: bool,
}

/// Whether a release from `source` on MIDI `channel` addresses the press `k`: by its note id, or
/// (a pitch id) by its key, as the synth's voices are addressed ([`crate::registry::NoteKey::ended_by`]).
fn addressed(k: &Press, source: EventSource, channel: u8, note_id: u32, pitch: u8) -> bool {
    k.source == source && k.channel == channel & 15 && release_addresses(note_id, pitch, k.note_id, k.pitch)
}

/// Whether per-note expression from `source` on MIDI `channel` for `note_id` reaches the press
/// `k`, as it reaches the synth's voices (`synth::addresses`): by its id, or a pitch id by its key.
fn expressed(k: &Press, source: EventSource, channel: u8, note_id: u32) -> bool {
    use rawdawg_types::events::PITCH_ATTACK_SERIAL;
    k.source == source
        && if note_id & PITCH_NOTE_ID == 0 || note_id & PITCH_ATTACK_SERIAL != 0 {
            k.note_id == note_id && (note_id & PITCH_NOTE_ID == 0 || k.channel == channel & 15)
        } else {
            k.channel == channel & 15 && u32::from(k.pitch) == note_id & 0x7F
        }
}

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

impl Arp {
    pub(crate) fn new(settings: ArpSettings) -> Self {
        Self {
            settings,
            keys: Vec::with_capacity(MAX_PRESSES),
            order: 0,
            pedal: [None; 16],
            given_pedal: [None; 16],
            pending: [None; MAX_PENDING],
            n_pending: 0,
            pos: Position::default(),
            rng: 1,
            chords: 0,
            next_id: 1,
            now: 0,
            last_step: None,
            free: None,
            grid: None,
            chord_start_now: false,
            settle_now: false,
            refused: 0,
            releases: [None; RELEASE_LOG],
            n_releases: 0,
            releases_lost: 0,
            just_up: [None; JUST_UP],
            frame_order: 0,
            unsettled: false,
        }
    }

    /// Whether it has anything to do besides passing events on: it is on, or a note of its own
    /// still sounds.
    pub(crate) fn is_active(&self) -> bool {
        self.settings.on || self.n_pending > 0
    }

    /// Whether it holds a key (down, or kept by the pedal or Latch).
    pub(crate) fn holds_keys(&self) -> bool {
        !self.keys.is_empty()
    }

    /// Presses refused: beyond [`MAX_PRESSES`], or [`MAX_PITCHES`] distinct pitches.
    pub(crate) fn refused(&self) -> u64 {
        self.refused
    }

    /// Forget every key, pedal and note (the synth silenced its voices). The settings stay.
    pub(crate) fn reset(&mut self) {
        self.clear();
        self.given_pedal = [None; 16];
    }

    /// It goes on in a synth that starts silent: the notes it had sounding are gone, and that
    /// synth's pedals are up. While off that is how the synth has always started, and the pedal
    /// waits for the player's next move.
    pub(crate) fn voices_gone(&mut self) {
        self.pending = [None; MAX_PENDING];
        self.n_pending = 0;
        self.given_pedal = if self.settings.on { [None; 16] } else { self.pedal };
    }

    /// Play one block: `events` are the block's, sorted, every frame below `frames`; `settings`
    /// are the patch's. Everything the synth's voices get goes through `out`, with its frame.
    pub(crate) fn run(&mut self, events: &[TimedEvent], settings: ArpSettings, frames: u32, transport: &TransportView<'_>, sample_rate: f64, out: &mut dyn FnMut(u32, Out<'_>)) {
        if frames == 0 {
            return;
        }
        if settings != self.settings {
            // set outside `process` (a host's flush, another patch): as changes at the first
            // frame, together with the block's own parameter values that lead it (an edit while
            // automation holds the arpeggiator on brings the stored Off and the automated On at
            // once: no switch). Not one after a note there: a note a plugin kept from a skipped
            // block, played first, goes before it (review 6405732212)
            let mut s = settings;
            for e in events.iter().take_while(|e| e.frame == 0 && matches!(e.kind, EventKind::Param { .. })) {
                if let EventKind::Param { id, value } = e.kind {
                    s.set_normalized(id.0, value);
                }
            }
            self.apply_settings(s, 0, out);
        }
        let mut next = 0usize;
        let mut start = 0u32;
        let mut segments = transport.segments.iter().peekable();
        while start < frames {
            let segment = segments.next_if(|s| s.offset <= start).copied();
            // (a segment later than `start` leaves the stretch before it standing still)
            let end = segments.peek().map_or(frames, |s| s.offset.min(frames));
            if end > start {
                // a stretch that stands still keeps the tempo it was given there, for the free clock
                let tempo_bpm = segment.map_or(transport.tempo_bpm, |s| s.tempo_after(f64::from(start) - f64::from(s.offset)));
                let tempo_ramp = segment.map_or(0.0, |s| s.tempo_ramp);
                let span = Span { start, end, segment: segment.filter(|s| s.moving), sample_rate, tempo_bpm, tempo_ramp };
                let from = next;
                while next < events.len() && (events[next].frame < end || end == frames) {
                    next += 1;
                }
                self.run_span(&events[from..next], &span, out);
                start = end;
            }
        }
        self.now += i64::from(frames);
    }

    fn run_span(&mut self, events: &[TimedEvent], span: &Span, out: &mut dyn FnMut(u32, Out<'_>)) {
        self.begin_span(span);
        let last = span.end - 1;
        let mut i = 0usize;
        let mut from = span.start;
        while from < span.end {
            let at_event = events.get(i).map(|e| e.frame.clamp(span.start, last));
            // a chord or a switch the settings brought at the block's start
            let at_start = (self.chord_start_now || self.settle_now).then_some(from);
            let Some(f) = [at_event, self.next_end(from), self.next_step(from, span), at_start].into_iter().flatten().min() else { break };
            // time only moves forward (bounded work)
            let f = f.max(from);
            if f >= span.end {
                break;
            }
            // the frame's events in their order; what its releases did to the presses is settled
            // before each attack and at its end
            self.frame_order = self.order;
            while i < events.len() && events[i].frame.min(last) <= f {
                self.take(&events[i], f, span, out);
                i += 1;
            }
            self.settle_presses(f);
            self.settle_pedals(f, out);
            self.end_due(f, out);
            if self.settings.on && !self.keys.is_empty() && (self.chord_start_now || self.next_step(f, span) == Some(f)) {
                self.step(f, span, out);
            }
            self.chord_start_now = false;
            from = f + 1;
        }
        self.end_span(span);
    }

    // ---- the clock ----

    /// A step's length in frames at the tempo at block offset `f`.
    fn step_frames_at(&self, span: &Span, f: u32) -> f64 {
        (self.settings.rate.ticks() as f64 * span.frames_per_tick(f)).max(1.0)
    }

    fn begin_span(&mut self, span: &Span) {
        if let Some(s) = span.segment {
            self.free = None;
            // a position that goes on from the last one keeps its next line, so each line steps
            // exactly once though a host reports it a little off from block to block; after a
            // start, a seek or a loop wrap (a tick at least) the next line is the first from here
            let goes_on = self.grid.is_some_and(|g| ((s.position_quarters - g.expected_quarters) * PPQ as f64).abs() < 0.5);
            if !goes_on {
                self.grid = Some(Grid { next: self.first_line(&s, span, span.start), expected_quarters: s.position_quarters });
            }
        } else {
            let was_moving = self.grid.take().is_some();
            let playing = self.settings.on && !self.keys.is_empty();
            if was_moving || (playing && self.free.is_none()) {
                // stopped with keys held: go on from the last step, a step on at this tempo
                let since = self.last_step.map_or(0.0, |l| (self.now + i64::from(span.start) - l) as f64 * span.tempo_bpm / (60.0 * span.sample_rate));
                let first = if self.last_step.is_some() { self.step_quarters() } else { since };
                self.free = playing.then_some(Free { pos: since, next: first, last: self.last_step.map(|_| 0.0) });
            }
        }
    }

    fn end_span(&mut self, span: &Span) {
        if let (Some(g), Some(s)) = (self.grid.as_mut(), span.segment) {
            g.expected_quarters = span.tick(&s, span.end) / PPQ as f64;
        }
        if span.segment.is_none()
            && let Some(fr) = self.free.as_mut()
        {
            fr.pos += Self::free_clock(span, fr).quarters_after(f64::from(span.end - span.start), span.sample_rate);
        }
    }

    /// A step in quarter notes.
    fn step_quarters(&self) -> f64 {
        self.settings.rate.ticks() as f64 / PPQ as f64
    }

    /// The free clock over a span the song stands still in, as a song moving from its time.
    fn free_clock(span: &Span, fr: &Free) -> TransportSegment {
        TransportSegment { tempo_ramp: span.tempo_ramp, ..TransportSegment::moving(span.start, fr.pos, span.tempo_bpm) }
    }

    /// The free clock's time at block offset `f` of a span the song stands still in.
    fn free_time(span: &Span, fr: &Free, f: u32) -> f64 {
        span.tick(&Self::free_clock(span, fr), f) / PPQ as f64
    }

    /// The first grid line at or after block offset `from`.
    fn first_line(&self, s: &TransportSegment, span: &Span, from: u32) -> i64 {
        let l = self.settings.rate.ticks();
        let mut line = (span.tick(s, from) / l as f64).floor() as i64;
        // (at most two steps: the floor, and a line that rounds back onto `from`)
        while span.frame(s, (line * l) as f64).is_some_and(|x| x < i64::from(from)) {
            line += 1;
        }
        line
    }

    /// The block offset of the next step at or after `from`, if one falls in this span.
    fn next_step(&self, from: u32, span: &Span) -> Option<u32> {
        if !self.settings.on || self.keys.is_empty() {
            return None;
        }
        let at = match (span.segment, self.grid) {
            (Some(s), Some(g)) => span.frame(&s, (g.next * self.settings.rate.ticks()) as f64)?,
            _ => {
                let fr = self.free?;
                span.frame(&Self::free_clock(span, &fr), fr.next * PPQ as f64)?
            }
        };
        let at = at.max(i64::from(from));
        (at < i64::from(span.end)).then_some(at as u32)
    }

    /// The frame the next of its own notes ends at (which may be past the span).
    fn next_end(&self, from: u32) -> Option<u32> {
        if self.n_pending == 0 {
            return None;
        }
        let at = self.pending.iter().flatten().map(|p| p.at).min()?;
        Some((at - self.now).clamp(i64::from(from), i64::from(u32::MAX)) as u32)
    }

    // ---- input ----

    fn take(&mut self, ev: &TimedEvent, f: u32, span: &Span, out: &mut dyn FnMut(u32, Out<'_>)) {
        let on = self.settings.on;
        if !ev.kind.is_valid() || ev.channel > 15 {
            // (the synth refuses and counts it)
            return out(f, Out::Pass(ev));
        }
        let ch = usize::from(ev.channel);
        match ev.kind {
            EventKind::NoteOn { note_id, pitch, velocity } => {
                // the releases before it settled first: it is admitted, and starts a chord or
                // joins one, against the presses that stay (a take gives a tick's key-ups,
                // pedal and unlatches before its attacks)
                self.settle_presses(f);
                if on {
                    self.latch_new_chord();
                    let was_empty = self.keys.is_empty();
                    if self.press(ev, note_id, pitch, velocity) && was_empty {
                        self.chord_start(span);
                    }
                } else {
                    self.press(ev, note_id, pitch, velocity);
                    out(f, Out::Pass(ev));
                }
            }
            EventKind::NoteChoke { note_id, pitch } => {
                // the key goes, the pedal and Latch keeping it or not, and the notes of it are cut
                let at = |k: &Press| addressed(k, ev.source, ev.channel, note_id, pitch);
                self.keys.retain(|k| !at(k));
                // the notes it plays, whether the press is still there or not
                self.choke_notes(f, |p| p.source == ev.source && p.channel == ev.channel && release_addresses(note_id, pitch, p.key_id, p.key), out);
                // and those past their gate, still sounding their release
                out(f, Out::CutReleased { channel: ev.channel, by: Address { source: ev.source, note_id, pitch } });
                // and the notes of the press played directly, on or off: one played before it was
                // switched on still sounds its release (review 6421392492)
                out(f, Out::Pass(ev));
            }
            EventKind::NoteUnlatch { note_id, pitch, keep, end_steps } => {
                // what its sender's All Notes Off, its cancellation or a panic did to the press:
                // the steps of it sounding end (released) if any did, and, unless the pedal kept
                // it, the press, its key up, leaves the latch (reviews 6417011446, 6418551113,
                // 6426295402). Whether it stays is settled before the next attack and at the
                // frame's end ([`Self::settle_presses`]): its key-up and the pedal's events on the
                // tick come in an order of the scheduler's, not the player's (reviews 6418077480,
                // 6421392492, 6426266594). Each press it addresses, still here or let go on this
                // frame, carries it until then (one it does not address, a press refused, has
                // nothing to settle)
                let at = self.now + i64::from(f);
                let mark = |k: &mut Press| {
                    if addressed(k, ev.source, ev.channel, note_id, pitch) {
                        // (two on one press: it leaves)
                        k.unlatch = Some(k.unlatch.unwrap_or(true) && keep);
                    }
                };
                self.keys.iter_mut().for_each(mark);
                self.just_up.iter_mut().flatten().filter(|(when, _)| *when == at).for_each(|(_, k)| mark(k));
                self.unsettled = true;
                if end_steps {
                    self.end_notes(f, |p| p.source == ev.source && p.channel == ev.channel && p.key_id == note_id && p.key == pitch, out);
                }
            }
            EventKind::NoteOff { note_id, pitch } if rawdawg_types::events::releases_every_match(note_id, pitch) => {
                // every press it matches comes up: of the key (a CLAP host's note-off without a
                // note id), or of the note id on any key (one without a key, review 6426105508:
                // a CLAP address matches every value of a field it leaves open)
                for i in (0..self.keys.len()).rev() {
                    if self.keys[i].held && addressed(&self.keys[i], ev.source, ev.channel, note_id, pitch) {
                        self.key_up(i, f);
                    }
                }
                if !on {
                    out(f, Out::Pass(ev));
                }
            }
            EventKind::NoteOff { note_id, pitch } => {
                if let Some(i) = self.find_held(ev.source, ev.channel, note_id, pitch) {
                    self.key_up(i, f);
                }
                // while on, no key sounds directly. While off, a key-up of one pressed while on
                // passes too: no voice has its key
                if !on {
                    out(f, Out::Pass(ev));
                }
            }
            EventKind::Control { cc: 64, value } => {
                self.pedal[ch] = (value >= 0.5).then_some(ev.source);
                if value < 0.5 {
                    self.lift_pedal(ch);
                }
                if !on {
                    self.given_pedal[ch] = self.pedal[ch];
                    out(f, Out::Pass(ev));
                }
            }
            EventKind::Control { cc: 121, .. } => {
                // Reset All Controllers lifts the pedal too
                self.pedal[ch] = None;
                self.given_pedal[ch] = None;
                self.lift_pedal(ch);
                out(f, Out::Pass(ev));
            }
            EventKind::Control { cc: 123, .. } => {
                // the sender's keys on that MIDI channel come up and the notes of them end,
                // latched ones too (it is what many hosts send at a panic). The pedal keeps them,
                // as it keeps a note played directly
                let pedal = self.pedal[ch].is_some();
                let by = ArpReleaseBy::AllNotesOff { source: ev.source, channel: ch as u8 };
                self.log_releases(
                    f,
                    by,
                    |k| k.source == ev.source && usize::from(k.channel) == ch,
                    |_| !pedal,
                    |_| pedal,
                    |p| p.source == ev.source && usize::from(p.channel) == ch,
                );
                self.end_notes(f, |p| p.source == ev.source && usize::from(p.channel) == ch, out);
                self.keys.retain_mut(|k| {
                    let addressed = k.source == ev.source && usize::from(k.channel) == ch;
                    k.held &= !addressed;
                    !addressed || pedal
                });
                out(f, Out::Pass(ev));
            }
            EventKind::Control { cc: 120, .. } => {
                // All Sound Off silences the MIDI channel, every sender's notes on it (as the
                // synth and the rack's note stage take it, ADR 0019): every key there goes,
                // latched or kept by the pedal, and its notes end, so none starts again at the
                // next step (review 6404702383). The controllers keep their values: the pedal
                // stays down for the keys played after it
                self.end_notes(f, |p| usize::from(p.channel) == ch, out);
                self.keys.retain(|k| usize::from(k.channel) != ch);
                out(f, Out::Pass(ev));
            }
            EventKind::AllNotesOff { source: Some(s) } => {
                let pedal = self.pedal;
                self.log_releases(f, ArpReleaseBy::Cancel(s), |k| k.source == s, |_| true, |c| pedal[usize::from(c & 15)].is_some_and(|by| by != s), |p| p.source == s);
                self.end_notes(f, |p| p.source == s, out);
                self.keys.retain(|k| k.source != s);
                for ch in 0..16 {
                    if self.pedal[ch] == Some(s) {
                        self.pedal[ch] = None;
                        self.lift_pedal(ch);
                    }
                    if self.given_pedal[ch] == Some(s) {
                        self.given_pedal[ch] = None;
                    }
                }
                out(f, Out::Pass(ev));
            }
            EventKind::AllNotesOff { source: None } | EventKind::Reset => {
                // a panic ends every note, latched chords included: the synth ends its voices
                if matches!(ev.kind, EventKind::AllNotesOff { .. }) {
                    self.log_releases(f, ArpReleaseBy::Panic, |_| true, |_| true, |_| false, |_| true);
                }
                self.end_notes(f, |_| true, out);
                self.reset();
                out(f, Out::Pass(ev));
            }
            EventKind::NoteExpression { note_id, expression: rawdawg_types::events::NoteExpression::Volume, value } => {
                // a press's volume is part of how it sounds: each step it plays starts at it (a
                // VST3 silent attack is a volume of 0 right after it: its steps are silent).
                // While off it passes, for the voice the key plays
                // (a key down: one let go keeps the volume it had, whatever a reused id gets later)
                for k in self.keys.iter_mut().filter(|k| k.held && expressed(k, ev.source, ev.channel, note_id)) {
                    k.volume = Some(value);
                }
                if !on {
                    out(f, Out::Pass(ev));
                }
            }
            // other per-note expression of a held key has no note of its own to shape
            EventKind::NotePressure { .. } | EventKind::NoteExpression { .. } if on => {}
            EventKind::Param { id, value } => {
                let mut s = self.settings;
                if s.set_normalized(id.0, value) {
                    self.apply_settings_at(s, f, span, out);
                }
                // (the patch keeps the value)
                out(f, Out::Pass(ev));
            }
            _ => out(f, Out::Pass(ev)),
        }
    }

    fn has_pitch(&self, pitch: u8) -> bool {
        self.keys.iter().any(|p| p.pitch == pitch)
    }

    fn pitches(&self) -> u128 {
        self.keys.iter().fold(0u128, |acc, p| acc | (1u128 << (p.pitch & 127)))
    }

    /// Note a key press (never allocates).
    fn press(&mut self, ev: &TimedEvent, note_id: u32, pitch: u8, velocity: f32) -> bool {
        let pitch = pitch & 127;
        let full = self.keys.len() >= MAX_PRESSES || (!self.has_pitch(pitch) && self.pitches().count_ones() as usize >= MAX_PITCHES);
        if full {
            // (while off it plays directly: nothing is lost)
            self.refused += u64::from(self.settings.on);
            return false;
        }
        self.order += 1;
        self.keys.push(Press { source: ev.source, note_id, pitch, channel: ev.channel & 15, velocity, held: true, order: self.order, volume: None, unlatch: None });
        true
    }

    /// The earliest held key a note-off of `source` addresses (by note id, or by pitch for a
    /// note known only by its pitch).
    fn find_held(&self, source: EventSource, channel: u8, note_id: u32, pitch: u8) -> Option<usize> {
        self.keys.iter().enumerate().filter(|(_, p)| p.held && addressed(p, source, channel, note_id, pitch)).min_by_key(|(_, p)| p.order).map(|(i, _)| i)
    }

    /// A key came up at `f`: the pedal of its MIDI channel or Latch (while on) may keep it. One
    /// that goes is remembered for the rest of its frame ([`Self::just_up`]).
    fn key_up(&mut self, i: usize, f: u32) {
        if self.pedal[usize::from(self.keys[i].channel)].is_some() || (self.settings.on && self.settings.latch) {
            self.keys[i].held = false;
        } else {
            let mut k = self.keys.swap_remove(i);
            k.held = false;
            // (not one pressed on this frame: no take's unlatch keeps a press of its own frame,
            // so the frame's places, one for each press held when it began, are enough)
            let at = self.now + i64::from(f);
            if k.order <= self.frame_order
                && let Some(slot) = self.just_up.iter_mut().find(|j| j.is_none_or(|(when, _)| when != at))
            {
                *slot = Some((at, k));
                self.unsettled = true;
            }
        }
    }

    /// Settle what frame `f`'s releases so far did to the presses: before an attack, and once its
    /// events are in. A take's unlatch that keeps its press brings it back, its key up, if its
    /// key-up let it go on this frame and the pedal is down now (the pedal that kept it live, not
    /// lifted after it on the same tick); one that does not takes the press, its key up, from
    /// the latch and the pedal (a pedal pressed after it on the tick keeps nothing of it). A take
    /// gives a tick's key-ups, pedal and unlatches before its attacks, so within one tick the
    /// press follows the pedal there (an accepted limitation of ADR 0020), and an attack meets
    /// the presses that stay: admitted within the caps they leave, joining a press kept.
    fn settle_presses(&mut self, f: u32) {
        if !std::mem::take(&mut self.unsettled) {
            return;
        }
        let at = self.now + i64::from(f);
        let pedal = self.pedal;
        for i in 0..JUST_UP {
            if let Some((when, mut k)) = self.just_up[i]
                && when == at
            {
                self.just_up[i] = None;
                if k.unlatch == Some(true) && pedal[usize::from(k.channel)].is_some() {
                    // (within the caps: an attack before its unlatch on the frame came first)
                    if self.keys.len() < MAX_PRESSES && (self.has_pitch(k.pitch) || (self.pitches().count_ones() as usize) < MAX_PITCHES) {
                        k.unlatch = None;
                        self.keys.push(k);
                    } else {
                        self.refused += u64::from(self.settings.on);
                    }
                }
            }
        }
        self.keys.retain(|k| k.held || k.unlatch != Some(false));
        for k in &mut self.keys {
            k.unlatch = None;
        }
    }

    fn lift_pedal(&mut self, ch: usize) {
        if !(self.settings.on && self.settings.latch) {
            self.keys.retain(|k| k.held || usize::from(k.channel) != ch);
        }
    }

    /// Drop keys only Latch keeps (released, their pedal up).
    fn drop_latched(&mut self) {
        let pedal = self.pedal;
        self.keys.retain(|k| k.held || pedal[usize::from(k.channel)].is_some());
    }

    /// With Latch on, a key pressed once every key is up starts a new chord.
    fn latch_new_chord(&mut self) {
        if self.settings.latch && !self.keys.iter().any(|p| p.held) {
            self.drop_latched();
        }
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.just_up = [None; JUST_UP];
        self.unsettled = false;
        self.pedal = [None; 16];
        self.pending = [None; MAX_PENDING];
        self.n_pending = 0;
        self.pos = Position::default();
        self.free = None;
        self.last_step = None;
        self.chord_start_now = false;
        self.settle_now = false;
    }

    // ---- settings ----

    /// Settings that came between blocks, taken on at the block's first frame: a chord they start
    /// is stepped once the block's clock is known.
    fn apply_settings(&mut self, s: ArpSettings, f: u32, out: &mut dyn FnMut(u32, Out<'_>)) {
        let old = self.settings;
        self.change(s, f, out);
        if s.rate != old.rate {
            // the grid is found again at the first span. The free clock goes on from the time it
            // has counted (each stretch at its own tempo), as a change inside `process` does: the
            // next step is one new step after the last (review 6404863106: rebuilt from the last
            // step at the tempo of now, a write outside `process` moved the step a host's
            // change at the same sample does not)
            self.grid = None;
            if let Some(mut fr) = self.free {
                let now = fr.pos;
                fr.next = fr.last.map_or(now + self.step_quarters(), |l| (l + self.step_quarters()).max(now));
                self.free = Some(fr);
            }
        }
        if s.on && !old.on && !self.keys.is_empty() {
            self.chord_start_now = true;
            self.free = None;
            self.grid = None;
            self.pos = Position { descending: s.mode.starts_descending(), ..Position::default() };
            self.last_step = None;
        }
    }

    fn apply_settings_at(&mut self, s: ArpSettings, f: u32, span: &Span, out: &mut dyn FnMut(u32, Out<'_>)) {
        let old = self.settings;
        self.change(s, f, out);
        if s.rate != old.rate {
            // the sounding step keeps its gate; the next one is the new rate's first line from
            // here, or one new step after the last on the free clock
            if let Some(seg) = span.segment {
                let next = self.first_line(&seg, span, f);
                if let Some(g) = self.grid.as_mut() {
                    g.next = next;
                }
            } else if let Some(mut fr) = self.free {
                let now = Self::free_time(span, &fr, f);
                fr.next = fr.last.map_or(now + self.step_quarters(), |l| (l + self.step_quarters()).max(now));
                self.free = Some(fr);
            }
        }
        if s.on && !old.on && !self.keys.is_empty() {
            self.chord_start(span);
        }
    }

    /// Take on `s`, and end what a switch ends.
    fn change(&mut self, s: ArpSettings, f: u32, out: &mut dyn FnMut(u32, Out<'_>)) {
        let old = self.settings;
        self.settings = s;
        if s.mode != old.mode {
            self.pos.descending = s.mode.starts_descending();
        }
        if old.latch && old.on && !(s.latch && s.on) {
            self.drop_latched();
        }
        if s.on != old.on {
            // the pedal is settled once the frame's events are in
            self.settle_now = true;
            if s.on {
                out(f, Out::EndDirect);
            } else {
                // keys still held stay silent until pressed again (no retroactive attack)
                self.end_notes(f, |_| true, out);
                self.pos = Position::default();
                self.free = None;
                self.last_step = None;
            }
        }
    }

    /// Bring the synth's pedals to what they should be: up while on (the keys are held here), the
    /// player's while off.
    fn settle_pedals(&mut self, f: u32, out: &mut dyn FnMut(u32, Out<'_>)) {
        self.settle_now = false;
        for ch in 0..16 {
            let want = if self.settings.on { None } else { self.pedal[ch] };
            let given = self.given_pedal[ch];
            if given.is_some() != want.is_some()
                && let Some(source) = want.or(given)
            {
                out(f, Out::Pedal { channel: ch as u8, source, down: want.is_some() });
            }
            self.given_pedal[ch] = want;
        }
    }

    // ---- steps ----

    /// The set of keys went from empty to not empty (or the switch found some held): the first
    /// step sounds at this frame, and the next on the grid line after the one nearest to it.
    fn chord_start(&mut self, span: &Span) {
        self.pos = Position { descending: self.settings.mode.starts_descending(), ..Position::default() };
        self.chord_start_now = true;
        if span.segment.is_none() {
            // (the step sounds now: `step` counts from here)
            self.free.get_or_insert(Free { pos: 0.0, next: 0.0, last: None });
        }
    }

    fn step(&mut self, f: u32, span: &Span, out: &mut dyn FnMut(u32, Out<'_>)) {
        let c = self.now + i64::from(f);
        if self.chord_start_now {
            // (Random repeats for a chord started at the same tick, so loops and exports repeat)
            let seed = match &span.segment {
                Some(s) => 0x5EED_0000_0000_0001 ^ ((span.tick(s, f) + 1e-3).floor() as i64 as u64),
                None => {
                    self.chords += 1;
                    0xF4EE_0000_0000_0002 ^ self.chords.wrapping_mul(0x9E37_79B9_7F4A_7C15)
                }
            };
            self.rng = splitmix(seed) | 1;
        }
        let length = match (span.segment, self.grid) {
            (Some(s), Some(g)) => {
                let l = self.settings.rate.ticks();
                let line = if self.chord_start_now {
                    // the line nearest the key press (on a tie, the earlier one), so a chord a
                    // little early or late does not flam
                    ((span.tick(&s, f) / l as f64) - 0.5 - 1e-9).ceil() as i64
                } else {
                    g.next
                };
                self.grid = Some(Grid { next: line + 1, ..g });
                // (a tempo ramping down that never gets to the next line: a step at this tempo)
                let next = span.frame(&s, ((line + 1) * l) as f64);
                next.map_or(self.step_frames_at(span, f) as i64, |x| x - i64::from(f)).max(1)
            }
            _ => {
                let Some(mut fr) = self.free else { return };
                let now = Self::free_time(span, &fr, f);
                // on time, the step counts from where it was due (each rounded once, nothing adds
                // up); a chord's first, or one the clock fell behind (a rate change), from now
                let frame_q = Self::free_clock(span, &fr).tempo_after(f64::from(f - span.start)) / (60.0 * span.sample_rate);
                let base = if self.chord_start_now || (now - fr.next).abs() > frame_q { now } else { fr.next };
                fr.last = Some(base);
                fr.next = base + self.step_quarters();
                self.free = Some(fr);
                let next = span.frame(&Self::free_clock(span, &fr), fr.next * PPQ as f64);
                // to the next step's frame, rounded as that step is (a full gate ends on it)
                next.map_or(self.step_frames_at(span, f) as i64, |x| x - i64::from(f)).max(1)
            }
        };
        let gate = ((f64::from(self.settings.gate) * length as f64).round() as i64).max(1);
        self.last_step = Some(c);
        let octaves = self.settings.octaves.clamp(1, MAX_OCTAVES);
        match self.settings.mode {
            Mode::Chord => {
                let o = self.pos.chord_octave % octaves;
                let mut keys = self.pitches();
                while keys != 0 {
                    let pitch = keys.trailing_zeros() as u8;
                    keys &= keys - 1;
                    if pitch + 12 * o <= 127 {
                        self.play(f, pitch + 12 * o, pitch, gate, out);
                    }
                }
                self.pos.chord_octave = (o + 1) % octaves;
            }
            Mode::AsPlayed => {
                if let Some((o, order, pitch)) = self.next_as_played(octaves) {
                    self.pos.last_played = Some((o, order));
                    self.play(f, pitch + 12 * o, pitch, gate, out);
                }
            }
            mode => {
                let v = self.next_value(mode, self.values(octaves));
                self.pos.last = Some(v);
                if let Some(pitch) = (0..octaves).filter_map(|o| v.checked_sub(12 * o)).find(|p| self.has_pitch(*p)) {
                    self.play(f, v, pitch, gate, out);
                }
            }
        }
    }

    /// Every held pitch transposed by 0 … octaves−1 octaves, at most 127.
    fn values(&self, octaves: u8) -> u128 {
        let keys = self.pitches();
        (0..octaves).fold(0u128, |acc, o| acc | keys.checked_shl(12 * u32::from(o)).unwrap_or(0))
    }

    fn next_value(&mut self, mode: Mode, values: u128) -> u8 {
        let min = values.trailing_zeros() as u8;
        let max = (127 - values.leading_zeros()) as u8;
        let above = |l: u8| if l >= 127 { 0 } else { values & (!0u128 << (l + 1)) };
        let below = |l: u8| values & ((1u128 << l) - 1);
        let lowest = |m: u128| m.trailing_zeros() as u8;
        let highest = |m: u128| (127 - m.leading_zeros()) as u8;
        match (mode, self.pos.last) {
            (Mode::Random, _) => {
                self.rng ^= self.rng << 13;
                self.rng ^= self.rng >> 7;
                self.rng ^= self.rng << 17;
                let mut k = (self.rng % u64::from(values.count_ones())) as u32;
                let mut m = values;
                while k > 0 {
                    m &= m - 1;
                    k -= 1;
                }
                lowest(m)
            }
            (Mode::Down | Mode::DownUp, None) => {
                self.pos.descending = true;
                max
            }
            (_, None) => {
                self.pos.descending = false;
                min
            }
            (Mode::Up, Some(l)) => {
                let a = above(l);
                if a != 0 { lowest(a) } else { min }
            }
            (Mode::Down, Some(l)) => {
                let b = below(l);
                if b != 0 { highest(b) } else { max }
            }
            (_, Some(l)) => {
                // Up-down and Down-up: turn at either end, the turning point once
                if !self.pos.descending {
                    let a = above(l);
                    if a != 0 {
                        return lowest(a);
                    }
                    self.pos.descending = true;
                    let b = below(l);
                    if b != 0 { highest(b) } else { min }
                } else {
                    let b = below(l);
                    if b != 0 {
                        return highest(b);
                    }
                    self.pos.descending = false;
                    let a = above(l);
                    if a != 0 { lowest(a) } else { max }
                }
            }
        }
    }

    /// As played: keys in the order first pressed, octave by octave; the next after the last.
    fn next_as_played(&self, octaves: u8) -> Option<(u8, u64, u8)> {
        let mut first = [u64::MAX; 128];
        for p in self.keys.iter() {
            let slot = &mut first[usize::from(p.pitch)];
            *slot = (*slot).min(p.order);
        }
        let mut next: Option<(u8, u64, u8)> = None;
        let mut lowest: Option<(u8, u64, u8)> = None;
        for o in 0..octaves {
            for (pitch, &order) in first.iter().enumerate() {
                if order == u64::MAX || pitch + 12 * usize::from(o) > 127 {
                    continue;
                }
                let cand = (o, order, pitch as u8);
                if lowest.is_none_or(|l| (cand.0, cand.1) < (l.0, l.1)) {
                    lowest = Some(cand);
                }
                if self.pos.last_played.is_none_or(|lp| (cand.0, cand.1) > lp) && next.is_none_or(|n| (cand.0, cand.1) < (n.0, n.1)) {
                    next = Some(cand);
                }
            }
        }
        next.or(lowest)
    }

    /// Start a note of `value` for the key `pitch` (its latest press gives source, MIDI channel
    /// and velocity), to end after `gate` frames.
    fn play(&mut self, f: u32, value: u8, pitch: u8, gate: i64, out: &mut dyn FnMut(u32, Out<'_>)) {
        let Some(p) = self.keys.iter().filter(|p| p.pitch == pitch).max_by_key(|p| p.order).copied() else { return };
        if self.n_pending == MAX_PENDING
            && let Some(earliest) = self.pending.iter().flatten().map(|q| (q.at, q.id)).min()
        {
            // full (only after repeated re-alignments): the earliest ends now
            self.end_notes(f, |q| (q.at, q.id) == earliest, out);
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1) & !PITCH_NOTE_ID;
        out(f, Out::Start { channel: p.channel, id, pitch: value, velocity: p.velocity, volume: p.volume, from: Address { source: p.source, note_id: p.note_id, pitch: p.pitch } });
        if let Some(slot) = self.pending.iter_mut().find(|s| s.is_none()) {
            *slot = Some(Pending { at: self.now + i64::from(f) + gate, source: p.source, channel: p.channel, id, pitch: value, key: p.pitch, key_id: p.note_id });
            self.n_pending += 1;
        }
    }

    fn end_due(&mut self, f: u32, out: &mut dyn FnMut(u32, Out<'_>)) {
        let c = self.now + i64::from(f);
        self.end_notes(f, |p| p.at <= c, out);
    }

    /// Cut its notes `which` selects, at `f`.
    fn choke_notes(&mut self, f: u32, which: impl Fn(&Pending) -> bool, out: &mut dyn FnMut(u32, Out<'_>)) {
        for slot in &mut self.pending {
            if let Some(p) = slot.filter(|p| which(p)) {
                *slot = None;
                self.n_pending -= 1;
                out(f, Out::Choke { channel: p.channel, id: p.id, pitch: p.pitch });
            }
        }
    }

    /// What the All Notes Off, cancellations and panics of the last block run did, in order.
    pub(crate) fn releases(&self, each: &mut dyn FnMut(ArpRelease)) {
        for r in self.releases[..self.n_releases].iter().flatten() {
            each(*r);
        }
    }

    pub(crate) fn clear_releases(&mut self) {
        self.n_releases = 0;
        self.releases_lost = 0;
    }

    /// Note what the message `by` at `f` does, before it does it, to each press `key` selects
    /// and to the presses gone already whose steps sounding `step` selects: a held key it lets
    /// go (every message does: its key-up, there; review 6420913777), the steps it ends (a step
    /// whose gate ends at `f` is over), and a press it takes (`removes`) where something would
    /// have kept it otherwise: its key up already, Latch, or a pedal still down on its channel
    /// after the message (`pedal_after`), the arpeggiator on or off. Bounded, no allocation;
    /// what does not fit is counted ([`Self::releases_lost`]).
    fn log_releases(
        &mut self,
        f: u32,
        by: ArpReleaseBy,
        key: impl Fn(&Press) -> bool,
        removes: impl Fn(&Press) -> bool,
        pedal_after: impl Fn(u8) -> bool,
        step: impl Fn(&Pending) -> bool,
    ) {
        let id = |k: &Press| PressId { source: k.source, channel: k.channel, note_id: k.note_id, key: k.pitch };
        let owner = |p: &Pending| PressId { source: p.source, channel: p.channel, note_id: p.key_id, key: p.key };
        let at = self.now + i64::from(f);
        let step = |p: &Pending| p.at > at && step(p);
        let latch = self.settings.on && self.settings.latch;
        let (keys, pending, sounding) = (&self.keys, &self.pending, self.n_pending > 0);
        let (log, n, lost) = (&mut self.releases, &mut self.n_releases, &mut self.releases_lost);
        let mut push = |press: PressId, key_up: bool, steps: bool, took: bool, kept: bool| match log.get_mut(*n) {
            Some(slot) => {
                *slot = Some(ArpRelease { frame: f, by, press, key_up, steps, took, kept });
                *n += 1;
            }
            None => *lost += 1,
        };
        for k in keys.iter().filter(|k| key(k)) {
            let removed = removes(k);
            let took = removed && (!k.held || latch || pedal_after(k.channel));
            let steps = sounding && pending.iter().flatten().any(|p| step(p) && owner(p) == id(k));
            if k.held || took || steps {
                push(id(k), k.held, steps, took, !removed);
            }
        }
        if !sounding {
            return;
        }
        for (i, p) in pending.iter().enumerate() {
            let Some(p) = p.as_ref().filter(|p| step(p)) else { continue };
            let gone = !keys.iter().any(|k| key(k) && id(k) == owner(p));
            if gone && !pending[..i].iter().flatten().any(|q| step(q) && owner(q) == owner(p)) {
                push(owner(p), false, true, false, false);
            }
        }
    }

    /// Entries the log had no room for since the last [`Self::clear_releases`].
    pub(crate) fn releases_lost(&self) -> u64 {
        self.releases_lost
    }

    /// End its notes `which` selects, at `f`.
    fn end_notes(&mut self, f: u32, which: impl Fn(&Pending) -> bool, out: &mut dyn FnMut(u32, Out<'_>)) {
        if self.n_pending == 0 {
            return;
        }
        for slot in &mut self.pending {
            if let Some(p) = slot.filter(|p| which(p)) {
                *slot = None;
                self.n_pending -= 1;
                out(f, Out::End { channel: p.channel, id: p.id, pitch: p.pitch });
            }
        }
    }
}

#[cfg(test)]
mod tests;
