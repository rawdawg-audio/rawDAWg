//! Native processing contract shared by the app, offline renderer and plugin
//! adapters (PLUGIN_API.md §1).

use crate::buffer::{AudioBlock, BusLayout};
use rawdawg_types::ParamDescriptor;
use rawdawg_types::events::{EventSource, TimedEvent};
use serde::{Deserialize, Serialize};

/// Non-RT preparation parameters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PrepareSpec {
    pub sample_rate: f64,
    /// Maximum `frames` any later `process` call will pass.
    pub max_frames: usize,
    pub layout: BusLayout,
    /// Maximum events any later `process` call passes (`ProcessContext::events`): what the
    /// engine's stage delivers to one processor in a block for its configured event budget
    /// (`rawdawg_audio_engine::engine::delivery_bound`, ADR 0019). A processor that translates
    /// events for another format sizes its lists to it, so none is cut off (review 6384937060).
    pub max_events: usize,
}

impl PrepareSpec {
    /// A spec for the default event budget ([`rawdawg_types::limits::MAX_BLOCK_EVENTS`]).
    pub fn new(sample_rate: f64, max_frames: usize, layout: BusLayout) -> Self {
        Self { sample_rate, max_frames, layout, max_events: rawdawg_types::limits::MAX_BLOCK_EVENTS }
    }
    /// The same spec for a block of at most `max_events` events.
    pub fn with_max_events(self, max_events: usize) -> Self {
        Self { max_events, ..self }
    }
    pub fn is_valid(&self) -> bool {
        self.sample_rate.is_finite() && self.sample_rate >= 8000.0 && self.sample_rate <= 384_000.0 && self.max_frames >= 1 && self.max_frames <= 65_536
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrepareError {
    #[error("unsupported sample rate")]
    UnsupportedSampleRate,
    #[error("unsupported bus layout")]
    UnsupportedLayout,
    #[error("block size too large (max {max})")]
    BlockTooLarge { max: usize },
    #[error("resource budget exceeded: {0}")]
    BudgetExceeded(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
}

/// A stretch of one block over which the song position moves, or stands still, at one tempo or
/// one tempo ramp. A loop wrap, a jump, a stop or a start, and a tempo change each start another.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransportSegment {
    /// The block frame it starts at; it lasts to the next segment or the block's end.
    pub offset: u32,
    /// Whether the song position moves (playing, its position known). While it stands still,
    /// `position_quarters` means nothing.
    pub moving: bool,
    /// Song position at `offset`, in quarter notes (negative in a host's pre-roll).
    pub position_quarters: f64,
    /// Tempo at `offset`.
    pub tempo_bpm: f64,
    /// How much the tempo changes each frame, in BPM (a CLAP host's `tempo_inc`); 0 for a steady
    /// tempo.
    pub tempo_ramp: f64,
}

impl TransportSegment {
    /// The song moving from `position_quarters` at a steady tempo.
    pub fn moving(offset: u32, position_quarters: f64, tempo_bpm: f64) -> Self {
        Self { offset, moving: true, position_quarters, tempo_bpm, tempo_ramp: 0.0 }
    }

    /// The song standing still, at `tempo_bpm`.
    pub fn still(offset: u32, tempo_bpm: f64) -> Self {
        Self { offset, moving: false, position_quarters: 0.0, tempo_bpm, tempo_ramp: 0.0 }
    }

    /// The tempo `frames` after `offset`.
    pub fn tempo_after(&self, frames: f64) -> f64 {
        self.tempo_bpm + self.tempo_ramp * frames
    }

    /// Quarter notes the song moves in the `frames` after `offset` (the tempo's integral).
    pub fn quarters_after(&self, frames: f64, sample_rate: f64) -> f64 {
        if !self.moving {
            return 0.0;
        }
        (self.tempo_bpm * frames + 0.5 * self.tempo_ramp * frames * frames) / (60.0 * sample_rate)
    }

    /// Frames after `offset` at which the song has moved `quarters` (negative: before it);
    /// `None` when it never gets there (standing still, or a tempo ramping down first).
    pub fn frames_to(&self, quarters: f64, sample_rate: f64) -> Option<f64> {
        if !self.moving {
            return None;
        }
        // the root of ramp/2·d² + tempo·d − 60·rate·quarters, in the form that stays exact for
        // a ramp of zero
        let k = 60.0 * sample_rate * quarters;
        let disc = self.tempo_bpm * self.tempo_bpm + 2.0 * self.tempo_ramp * k;
        let denom = self.tempo_bpm + disc.max(0.0).sqrt();
        (disc >= 0.0 && denom > 0.0).then(|| 2.0 * k / denom)
    }

    /// The stretch as seen from block frame `frame`, where it is already under way.
    fn from(&self, frame: u32, sample_rate: f64) -> Self {
        let frames = f64::from(frame) - f64::from(self.offset);
        Self { offset: frame, position_quarters: self.position_quarters + self.quarters_after(frames, sample_rate), tempo_bpm: self.tempo_after(frames), ..*self }
    }

    /// The part `start..end` of a block's `segments`, with offsets from `start`, into `out` (what
    /// a block split into several `process` calls gives each). Pushes no more than `out` has room
    /// for.
    pub fn part(segments: &[Self], start: u32, end: u32, sample_rate: f64, out: &mut Vec<Self>) {
        out.clear();
        for (i, s) in segments.iter().enumerate() {
            let until = segments.get(i + 1).map_or(end, |n| n.offset.min(end));
            let from = s.offset.max(start);
            if from < until && out.len() < out.capacity() {
                out.push(Self { offset: from - start, ..s.from(from, sample_rate) });
            }
        }
    }
}

/// Transport information visible to processors during `process`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransportView<'a> {
    pub playing: bool,
    /// Absolute frame of the first sample in this block (may be negative during count-in).
    pub block_start_frame: i64,
    pub tempo_bpm: f64,
    /// Musical position of the block start in quarter notes (fractional).
    pub position_quarters: f64,
    pub meter_numerator: u8,
    pub meter_denominator: u8,
    pub sample_rate: f64,
    /// Where the song position goes during the block, in order of offset. Empty while it stands
    /// still (stopped, counting in) and where a host reports nothing; a block whose first segment
    /// starts later stands still until then, at `tempo_bpm`. A host that stops inside a block
    /// gives a segment that stands still from there.
    pub segments: &'a [TransportSegment],
}

impl TransportView<'_> {
    /// The view `frames` later in the block, without its segments: what a hosted plugin is told
    /// when a block is split into several `process` calls.
    pub fn advanced(&self, frames: usize) -> TransportView<'static> {
        let mut t = TransportView { segments: &[], ..*self };
        if self.playing && self.sample_rate > 0.0 {
            t.block_start_frame += frames as i64;
            let here = TransportSegment::moving(0, self.position_quarters, self.tempo_bpm);
            let under_way = self.segments.iter().rev().find(|s| s.offset as usize <= frames).unwrap_or(&here);
            let now = under_way.from(frames as u32, self.sample_rate);
            (t.position_quarters, t.tempo_bpm) = (now.position_quarters, now.tempo_bpm);
        }
        t
    }

    pub fn stopped(sample_rate: f64) -> Self {
        Self { playing: false, block_start_frame: 0, tempo_bpm: 120.0, position_quarters: 0.0, meter_numerator: 4, meter_denominator: 4, sample_rate, segments: &[] }
    }
}

/// Everything a processor sees during one bounded `process` call.
pub struct ProcessContext<'a> {
    pub audio: AudioBlock<'a>,
    /// Sorted by `frame`; every `frame < audio.frames`.
    pub events: &'a [TimedEvent],
    pub transport: &'a TransportView<'a>,
}

/// Tail length after input stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tail {
    /// No tail (e.g. gain).
    None,
    /// Finite tail in frames.
    Frames(u32),
    /// Depends on state in a way that cannot be bounded (e.g. feedback near unity).
    Unknown,
    /// Produces output indefinitely (e.g. generator, freeze).
    Infinite,
}

/// An instrument's arpeggiator as it plays ([`Processor::arpeggiator`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArpState {
    /// It arpeggiates.
    pub on: bool,
    /// It keeps released keys (Latch).
    pub latch: bool,
    /// The presses that own the steps sounding (a step is its press's to its gate, whether the
    /// key is up and nothing keeps the press or not): an All Notes Off or a panic ends those of
    /// the presses it addresses (review 6419341296).
    pub owners: PressSet,
}

impl ArpState {
    /// Either's: one of two instruments arpeggiates, one latches, the owners of both's steps.
    pub fn or(self, other: ArpState) -> ArpState {
        ArpState { on: self.on || other.on, latch: self.latch || other.latch, owners: self.owners.union(other.owners) }
    }
}

/// A set of key presses, each named by its sender, MIDI channel, note id and key, kept in 256
/// bits (four per press): a press put in is always found; one that was not is found rarely (with
/// four presses in, about once in 70 000; with eight, once in 5 000), never missed. Fixed size, it goes anywhere a value
/// can, the audio thread included.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PressSet([u64; 4]);

impl PressSet {
    fn bits(source: EventSource, channel: u8, note_id: u32, key: u8) -> [usize; 4] {
        let who: u64 = match source {
            EventSource::Transport => 0,
            EventSource::TypingKeyboard => 1,
            EventSource::Mouse => 2,
            EventSource::Preview => 3,
            EventSource::Host => 4,
            EventSource::MidiDevice(i) => 5 + u64::from(i),
        };
        // (splitmix64 of the packed press)
        let mut x = (who << 44) ^ (u64::from(channel & 15) << 40) ^ (u64::from(key & 127) << 32) ^ u64::from(note_id);
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^= x >> 31;
        [(x & 255) as usize, ((x >> 8) & 255) as usize, ((x >> 16) & 255) as usize, ((x >> 24) & 255) as usize]
    }

    /// Put in the press of `key` with `note_id`, by `source` on MIDI `channel`.
    pub fn insert(&mut self, source: EventSource, channel: u8, note_id: u32, key: u8) {
        for b in Self::bits(source, channel, note_id, key) {
            self.0[b / 64] |= 1 << (b % 64);
        }
    }

    /// Whether the press is in (rarely, one that was not).
    pub fn contains(&self, source: EventSource, channel: u8, note_id: u32, key: u8) -> bool {
        Self::bits(source, channel, note_id, key).iter().all(|&b| self.0[b / 64] & (1 << (b % 64)) != 0)
    }

    /// The presses of both.
    pub fn union(self, other: PressSet) -> PressSet {
        PressSet([self.0[0] | other.0[0], self.0[1] | other.0[1], self.0[2] | other.0[2], self.0[3] | other.0[3]])
    }

    pub fn is_empty(&self) -> bool {
        self.0 == [0; 4]
    }
}

/// The native processor contract.
///
/// `prepare` is non-RT and may allocate. `process`, `reset`, `latency_frames`
/// and `tail` are RT-safe: bounded, allocation-free, never panicking on valid
/// input. State save/load and descriptors are non-RT.
pub trait Processor: Send + std::any::Any {
    /// Stable type identifier (`native.synth`, `native.fx.reverb`, ...).
    fn type_id(&self) -> &'static str;
    /// Downcast support for state migration between instances of the same type.
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
    /// RT-safe, bounded: take over live state (voices, queues, tables) from `old`,
    /// an instance of the same type prepared with the same spec. Default: nothing.
    fn migrate_from(&mut self, _old: &mut dyn Processor) {}
    /// RT-safe, bounded: `old` is this instrument before its sound was replaced (another preset, a
    /// structural edit), and this instance starts silent. Take over what is the player's rather
    /// than the sound's: the keys an arpeggiator holds. `true` when it took some: the channel's
    /// note stage and scheduled notes then go on with this instance, so their releases reach it.
    /// Default: nothing, `false`.
    fn keep_playing_from(&mut self, _old: &mut dyn Processor) -> bool {
        false
    }
    /// `true` when the live audio state lives outside the plan and follows the main-thread
    /// instance regardless of the project's stored state (hosted plugins): the compiler then
    /// always migrates such a node instead of restarting it. Default: `false`.
    fn carries_live_state(&self) -> bool {
        false
    }
    /// Parameter catalog (static, no allocation).
    fn descriptors(&self) -> &'static [ParamDescriptor];
    fn prepare(&mut self, spec: &PrepareSpec) -> Result<(), PrepareError>;
    fn process(&mut self, ctx: &mut ProcessContext<'_>);
    fn reset(&mut self);
    fn latency_frames(&self) -> u32 {
        0
    }
    fn tail(&self) -> Tail {
        Tail::None
    }
    /// `true` when the instrument takes All Notes Off (CC 123) as the release of the notes its
    /// sender plays on that MIDI channel, all at once (the native instruments). The channel's
    /// note stage then passes it, so the instrument lets the notes go together, as one release
    /// (a mono patch keeps the pitch it would). `false` (hosted plugins: CLAP and VST3 take it
    /// for every source's notes on the channel, or not at all): the stage sends each of those
    /// notes its own note-off instead. Default: `false`.
    fn takes_sender_all_notes_off(&self) -> bool {
        false
    }
    /// `true` when the instrument tells notes apart by sender and note id, whatever their key: a
    /// choke of a note whose key is up already reaches that note alone (the native instruments,
    /// a hosted CLAP plugin that takes CLAP notes). `false` (one that takes notes by key, MIDI):
    /// the channel's note stage sends it no such choke, which would end whatever sounds on that
    /// key. Default: `false`.
    fn addresses_notes_by_id(&self) -> bool {
        false
    }
    /// `true` when the instrument takes a release of every note on a key (`any_note_id`) for its
    /// sender's notes on that key and MIDI channel, whether their keys are down or not (the
    /// native instruments). The channel's note stage then passes such a release on whole;
    /// otherwise it sends one for each key it holds there. Default: `false`.
    fn takes_note_wildcards(&self) -> bool {
        false
    }
    /// `true` when the instrument itself silences every note that All Sound Off on its MIDI
    /// channel or a reset reaches, voices, release tails and an arpeggiator's latched keys (the
    /// native instruments): the schedule then lets go of a note whose key such a release ended,
    /// its owed choke included, freeing its place. `false` (hosted plugins: a CLAP plugin that
    /// takes CLAP notes is told no All Sound Off): the note keeps its choke to its time.
    /// Default: `false`.
    fn silences_at_hard_releases(&self) -> bool {
        false
    }
    /// Its arpeggiator as the blocks processed so far left it (settings applied: automation,
    /// writes): on, latching, and its steps sounding. A take reads it at an All Notes Off or a
    /// panic, before the block that takes the message, to keep what the arpeggiator did there
    /// (review 6418551113). Default: none, off.
    fn arpeggiator(&self) -> ArpState {
        ArpState::default()
    }
    /// Number of currently sounding voices (instruments), for status display.
    fn active_voices(&self) -> u32 {
        0
    }
    /// Optional meter values (gain reduction in dB, correlation, …) read by the UI
    /// off-thread; `None` when the index is not provided.
    fn meter(&self, _index: usize) -> Option<f32> {
        None
    }
    /// Current normalized value of a parameter (non-RT query).
    fn param(&self, id: rawdawg_types::ParamId) -> Option<f32>;
    /// Display text the processor itself supplies for `normalized` (non-RT, main thread).
    /// Hosted plugins answer with their own formatting; `None` means the caller formats
    /// with the descriptor ([`display_value`]). Default: `None`.
    fn param_text(&self, _id: rawdawg_types::ParamId, _normalized: f32) -> Option<String> {
        None
    }
    /// Set the base normalized value of a parameter (non-RT path; the RT path
    /// uses `EventKind::Param` events).
    fn set_param(&mut self, id: rawdawg_types::ParamId, normalized: f32) -> bool;
    /// Serialize state (non-RT). Versioned opaque bytes (JSON for native).
    fn save_state(&self) -> Vec<u8>;
    /// Restore state (non-RT). Invalid state leaves current state untouched.
    fn load_state(&mut self, bytes: &[u8]) -> Result<(), String>;
}

/// Readout for a parameter value: the processor's own text when it supplies one (hosted
/// plugins), otherwise the descriptor's formatting.
pub fn display_value(p: &dyn Processor, d: &ParamDescriptor, normalized: f32) -> String {
    p.param_text(d.id, normalized).unwrap_or_else(|| d.format(normalized))
}

/// Make text from untrusted code safe to show in one label: control characters become
/// spaces, surrounding whitespace is trimmed, and at most `max_chars` characters are kept
/// (an ellipsis marks the cut). Empty results are `None`.
pub fn sanitize_display_text(text: &str, max_chars: usize) -> Option<String> {
    let cleaned: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let t = cleaned.trim();
    if t.is_empty() {
        return None;
    }
    if t.chars().count() <= max_chars {
        return Some(t.to_owned());
    }
    let mut cut: String = t.chars().take(max_chars.saturating_sub(1)).collect();
    cut.push('…');
    Some(cut)
}

/// Helper: find the descriptor for an id in a static slice.
pub fn find_descriptor(descs: &'static [ParamDescriptor], id: rawdawg_types::ParamId) -> Option<&'static ParamDescriptor> {
    descs.iter().find(|d| d.id == id)
}

#[cfg(test)]
mod tests {
    use super::sanitize_display_text;

    #[test]
    fn display_text_from_plugins_is_cleaned_and_bounded() {
        assert_eq!(sanitize_display_text("  -6.0 dB ", 32).as_deref(), Some("-6.0 dB"));
        assert_eq!(sanitize_display_text("a\nb\tc\u{7}", 32).as_deref(), Some("a b c"));
        assert_eq!(sanitize_display_text(" \n\t", 32), None);
        assert_eq!(sanitize_display_text("", 32), None);
        let long = "x".repeat(100);
        let cut = sanitize_display_text(&long, 10).unwrap();
        assert_eq!(cut.chars().count(), 10);
        assert!(cut.ends_with('…'));
        // multi-byte characters are cut on character boundaries
        assert_eq!(sanitize_display_text("ééééé", 3).as_deref(), Some("éé…"));
    }
}
