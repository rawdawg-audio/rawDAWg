//! Immutable timed events exchanged between sequencer, input adapters and processors.
//!
//! Ordering within a block follows ARCHITECTURE.md §4: frame offset first,
//! then kind rank (reset/all-notes-off, note-off, controller/parameter,
//! note-on), then deterministic source/ID order.

use crate::params::ParamId;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// Identifies where an event came from so that releases never cross sources.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub enum EventSource {
    /// Scheduled from the transport (pattern/song playback).
    Transport,
    /// Live typing keyboard.
    TypingKeyboard,
    /// Live mouse audition (piano ruler, on-screen keyboard).
    Mouse,
    /// Physical MIDI input device, identified by a small stable index.
    MidiDevice(u16),
    /// Internal preview (browser/evolution audition).
    Preview,
    /// Plugin host adapter (events supplied by an external host).
    Host,
}

/// Kinds of timed events.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum EventKind {
    /// Hard reset of the receiving processor (all voices off immediately).
    Reset,
    /// Release every voice belonging to the given source (or all when `None`).
    AllNotesOff {
        source: Option<EventSource>,
    },
    NoteOff {
        note_id: u32,
        pitch: u8,
    },
    /// The note ends at once, with no release (a CLAP host's `NOTE_CHOKE`): addressed as a
    /// note-off is, by its note id or (a pitch id) by its key on its channel.
    NoteChoke {
        note_id: u32,
        pitch: u8,
    },
    /// What its sender's All Notes Off or cancellation, or a panic, did to a press in an
    /// arpeggiator: the steps of it sounding end (with their release) when `end_steps`, and the
    /// press leaves the latch, unless `keep` (an All Notes Off under the pedal, which keeps the
    /// press): whether it stays is settled once its frame's events are in, by the pedal then
    /// (review 6426266594). Nothing is cut, and nothing else hears it: a take keeps it where such
    /// an action reached a press the arpeggiator held, latched or kept by the pedal (reviews
    /// 6417011446, 6418551113). Addressed by the press's note id and key.
    NoteUnlatch {
        note_id: u32,
        pitch: u8,
        keep: bool,
        end_steps: bool,
    },
    /// Controller change, value normalized to [0,1] (MIDI 0..127 maps linearly).
    Control {
        cc: u8,
        value: f32,
    },
    /// Pitch bend in [-1, 1].
    PitchBend {
        value: f32,
    },
    /// Channel pressure (aftertouch) in [0, 1].
    ChannelPressure {
        value: f32,
    },
    /// Polyphonic pressure for one note in [0, 1].
    NotePressure {
        note_id: u32,
        value: f32,
    },
    /// Per-note expression (CLAP-style) in the given expression's documented range.
    NoteExpression {
        note_id: u32,
        expression: NoteExpression,
        value: f32,
    },
    /// Normalized parameter change ([0,1]) for a processor parameter.
    Param {
        id: ParamId,
        value: f32,
    },
    /// Parameter modulation offset added to the base value (normalized).
    ParamMod {
        id: ParamId,
        amount: f32,
    },
    NoteOn {
        note_id: u32,
        pitch: u8,
        velocity: f32,
    },
}

/// Per-note expressions with CLAP's value ranges.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum NoteExpression {
    /// Linear gain 0..4 (1 = unchanged).
    Volume,
    /// 0 = left, 0.5 = centre, 1 = right.
    Pan,
    /// Semitones, −120..120.
    Tuning,
    /// Vibrato depth 0..1.
    Vibrato,
    /// Gain 0..1 (like MIDI CC 11).
    Expression,
    /// Brightness 0..1 (0.5 neutral; like MIDI CC 74).
    Brightness,
    /// Pressure 0..1.
    Pressure,
}

impl NoteExpression {
    pub const ALL: [NoteExpression; 7] = [
        NoteExpression::Volume,
        NoteExpression::Pan,
        NoteExpression::Tuning,
        NoteExpression::Vibrato,
        NoteExpression::Expression,
        NoteExpression::Brightness,
        NoteExpression::Pressure,
    ];
}

/// Flag on a note id that means "the note at this pitch", for hosts and MIDI streams that send
/// no note ids; the low 7 bits hold the pitch.
pub const PITCH_NOTE_ID: u32 = 0x8000_0000;

/// The serial of [`pitch_attack_id`] that names no attack: under it a release's (or choke's) id
/// means "every note on this key" ([`any_note_id`]). Attack ids use 1..=0xFF_FFFE.
pub const ANY_ATTACK_SERIAL: u32 = 0xFF_FFFF;

/// A release's (or choke's) note id meaning "every note on this key", whatever id it started
/// with (a CLAP host's `note_id = -1` beside a key on a note-off or choke). A MIDI note-off, a
/// plain pitch id, ends the notes started under that id alone: one press, never a note with an
/// id of its own on that key (review 6366749168).
pub fn any_note_id(pitch: u8) -> u32 {
    pitch_attack_id(pitch, ANY_ATTACK_SERIAL)
}

/// Whether `note_id` is a release's "every note on this key" ([`any_note_id`]).
pub fn is_any_note_id(note_id: u32) -> bool {
    note_id & PITCH_NOTE_ID != 0 && note_id & PITCH_ATTACK_SERIAL == PITCH_ATTACK_SERIAL
}

/// A release's (or choke's) pitch meaning "on any key" (a CLAP host's `key = -1` beside a note id).
pub const ANY_KEY: u8 = u8::MAX;

/// Whether a release or choke `(note_id, pitch)` from a note's own source on its own MIDI channel
/// ends the note started as `(started_id, started_pitch)`: every note on its key for
/// [`any_note_id`]; otherwise the note started under that very id (a pitch id is an id too: a
/// MIDI note-off ends a MIDI attack, not a note with an id of its own on that key), on its key
/// unless the release gives [`ANY_KEY`].
pub fn release_addresses(note_id: u32, pitch: u8, started_id: u32, started_pitch: u8) -> bool {
    if is_any_note_id(note_id) { pitch == ANY_KEY || started_pitch == pitch } else { started_id == note_id && (pitch == ANY_KEY || started_pitch == pitch) }
}

/// Whether a release or choke `(note_id, pitch)` may match more than one note of its sender:
/// every note on a key ([`any_note_id`]), every note with an id on any key ([`ANY_KEY`]), or,
/// both open, every note of its sender on its MIDI channel (a CLAP address matches every value of
/// a field it leaves open, review 6426105508). Every receiver ends all it matches; any other
/// release ends one note, the earliest (MIDI's key-up), review 6426295402.
pub fn releases_every_match(note_id: u32, pitch: u8) -> bool {
    is_any_note_id(note_id) || pitch == ANY_KEY
}

/// The note id for a note known only by its pitch.
pub fn pitch_note_id(pitch: u8) -> u32 {
    u32::from(pitch & 0x7F) | PITCH_NOTE_ID
}

/// The bits of a pitch id ([`PITCH_NOTE_ID`]) that name one attack at that pitch: zero in a
/// plain pitch id, which names every note at the pitch.
pub const PITCH_ATTACK_SERIAL: u32 = 0x7FFF_FF80;

/// The id of one attack known only by its pitch, `serial` (1..=0xFF_FFFE; 0xFF_FFFF is
/// [`ANY_ATTACK_SERIAL`]) telling it from the
/// other attacks at that pitch: still a pitch id (the low 7 bits hold the pitch), but an event
/// under it addresses that attack alone, where a plain pitch id addresses every note at the
/// pitch (review 6403223557: an exported VST3 plugin's silent note-on without a host id muted
/// another note at its pitch).
pub fn pitch_attack_id(pitch: u8, serial: u32) -> u32 {
    pitch_note_id(pitch) | ((serial << 7) & PITCH_ATTACK_SERIAL)
}

/// The id a note of `source` gets in a hosted plugin (31 bits), the same for its note-on, its
/// expressions and its release. A plugin is told no source, and every MIDI device numbers its
/// notes from 1: two keyboards playing one key would otherwise give the plugin one note, and
/// ending one keyboard would release the other's. The source takes the top 7 bits (MIDI
/// devices beyond 121 share a tag; tag [`PITCH_HOST_TAG`] is kept for the ids hosting adapters
/// give attacks known only by their pitch), the note id the low 24 (it wraps after 16 million
/// notes of one source). A pitch id (a note without an id) is kept as it is: it is addressed by
/// its key.
pub fn host_note_id(source: EventSource, note_id: u32) -> u32 {
    if note_id & PITCH_NOTE_ID != 0 {
        return note_id;
    }
    let tag: u32 = match source {
        EventSource::Transport => 0,
        EventSource::TypingKeyboard => 1,
        EventSource::Mouse => 2,
        EventSource::Preview => 3,
        EventSource::Host => 4,
        EventSource::MidiDevice(n) => 5 + u32::from(n) % 122,
    };
    (tag << 24) | (note_id & 0x00FF_FFFF)
}

/// The source tag of [`host_note_id`] that no source has: a hosting adapter gives an attack
/// known only by its pitch an id of its own under it (`(PITCH_HOST_TAG << 24) | serial`), so a
/// plugin that addresses notes by id ends that note alone at its release (review 6379441534: a
/// pitch id is a wildcard there, which ended every note on that key, another sender's too).
pub const PITCH_HOST_TAG: u32 = 127;

impl EventKind {
    /// Rank used for deterministic tie-breaking at equal frame offsets.
    pub fn rank(&self) -> u8 {
        match self {
            EventKind::Reset => 0,
            EventKind::AllNotesOff { .. } => 1,
            EventKind::NoteOff { .. } | EventKind::NoteChoke { .. } => 2,
            EventKind::NoteUnlatch { .. }
            | EventKind::Control { .. }
            | EventKind::PitchBend { .. }
            | EventKind::ChannelPressure { .. }
            | EventKind::NotePressure { .. }
            | EventKind::NoteExpression { .. }
            | EventKind::Param { .. }
            | EventKind::ParamMod { .. } => 3,
            EventKind::NoteOn { .. } => 4,
        }
    }

    pub fn is_note_on(&self) -> bool {
        matches!(self, EventKind::NoteOn { .. })
    }
    pub fn is_note_off(&self) -> bool {
        matches!(self, EventKind::NoteOff { .. })
    }
    /// Validate value ranges and finiteness.
    pub fn is_valid(&self) -> bool {
        fn unit(v: f32) -> bool {
            v.is_finite() && (0.0..=1.0).contains(&v)
        }
        match self {
            EventKind::Reset | EventKind::AllNotesOff { .. } => true,
            EventKind::NoteOff { pitch, .. } | EventKind::NoteChoke { pitch, .. } => *pitch <= 127 || *pitch == ANY_KEY,
            EventKind::NoteUnlatch { pitch, .. } => *pitch <= 127,
            // velocity 0 is an attack (CLAP defines a note-on of velocity 0 as one, review
            // 6385876717); a MIDI note-on of velocity 0, a release, is a note-off by then
            // ([`midi_message_to_kind`])
            EventKind::NoteOn { pitch, velocity, .. } => *pitch <= 127 && unit(*velocity),
            EventKind::Control { cc, value } => *cc <= 127 && unit(*value),
            EventKind::PitchBend { value } => value.is_finite() && (-1.0..=1.0).contains(value),
            EventKind::ChannelPressure { value } => unit(*value),
            EventKind::NotePressure { value, .. } => unit(*value),
            EventKind::NoteExpression { value, .. } => value.is_finite(),
            EventKind::Param { value, .. } => unit(*value),
            EventKind::ParamMod { amount, .. } => amount.is_finite() && (-1.0..=1.0).contains(amount),
        }
    }
}

/// An event scheduled at a sample offset inside the current processing block.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct TimedEvent {
    /// Offset in frames from the block start; always `< frames`.
    pub frame: u32,
    pub source: EventSource,
    /// MIDI channel 0..=15.
    pub channel: u8,
    pub kind: EventKind,
}

impl TimedEvent {
    pub fn new(frame: u32, source: EventSource, channel: u8, kind: EventKind) -> Self {
        Self { frame, source, channel, kind }
    }

    pub fn note_on(frame: u32, source: EventSource, channel: u8, note_id: u32, pitch: u8, velocity: f32) -> Self {
        Self::new(frame, source, channel, EventKind::NoteOn { note_id, pitch, velocity })
    }

    pub fn note_off(frame: u32, source: EventSource, channel: u8, note_id: u32, pitch: u8) -> Self {
        Self::new(frame, source, channel, EventKind::NoteOff { note_id, pitch })
    }

    /// Deterministic order: frame, then kind rank, then source, channel and note/param id.
    /// Events equal under it (two writes of one parameter at one frame) are kept in arrival
    /// order by the stable sorts above. MIDI controls (CC, bend, pressure) of one source and
    /// channel at one frame are equal under it, so they reach the processor as they were sent
    /// or recorded: an (N)RPN select before its data entry, a pedal lift before a press.
    pub fn schedule_cmp(&self, other: &Self) -> Ordering {
        // (the transport's attacks of a frame by attack id alone, whatever their MIDI channel: the
        // order the schedule made them in, press order first, review 6417011446)
        let transport_attack = |e: &Self| e.source == EventSource::Transport && matches!(e.kind, EventKind::NoteOn { .. });
        let channel = |e: &Self| if transport_attack(e) { 0 } else { e.channel };
        self.frame
            .cmp(&other.frame)
            .then_with(|| self.kind.rank().cmp(&other.kind.rank()))
            .then_with(|| self.source.cmp(&other.source))
            .then_with(|| channel(self).cmp(&channel(other)))
            .then_with(|| self.secondary_key().cmp(&other.secondary_key()))
            .then_with(|| self.channel.cmp(&other.channel))
    }

    /// Delivery order, what an exported plugin plays a host's events in: by frame, parameter
    /// values first (VST3 hands them over apart from the events, so their place among a frame's
    /// notes is unknown: a note of that frame starts with the value), and nothing else. With a
    /// stable sort every other event keeps the host's order: a host sends in causal order (a
    /// pedal pressed before an All Notes Off holds its notes, one pressed after does not, review
    /// 6365105478; a pedal lift, then a press, review 6346498604), and sorting by kind or source
    /// could deliver them the other way round.
    pub fn delivery_cmp(&self, other: &Self) -> Ordering {
        let value_first = |e: &Self| !matches!(e.kind, EventKind::Param { .. } | EventKind::ParamMod { .. });
        self.frame.cmp(&other.frame).then_with(|| value_first(self).cmp(&value_first(other)))
    }

    fn secondary_key(&self) -> u64 {
        match self.kind {
            // the transport's attacks in the order the schedule made them (their ids increase in
            // its order, press order first: an arpeggiator playing As Played hears them so,
            // review 6417011446)
            EventKind::NoteOn { note_id, .. } if self.source == EventSource::Transport => u64::from(note_id),
            EventKind::NoteOn { note_id, pitch, .. } | EventKind::NoteOff { note_id, pitch } | EventKind::NoteChoke { note_id, pitch } => {
                (u64::from(pitch) << 32) | u64::from(note_id)
            }
            EventKind::NotePressure { note_id, .. } | EventKind::NoteExpression { note_id, .. } => u64::from(note_id),
            EventKind::Param { id, .. } | EventKind::ParamMod { id, .. } => u64::from(id.0),
            _ => 0,
        }
    }

    pub fn is_valid(&self, frames: u32) -> bool {
        self.frame < frames && self.channel <= 15 && self.kind.is_valid()
    }
}

/// Sort a block of events into schedule order (stable, deterministic). Allocates scratch space
/// for more than a handful of events: off the audio thread only; the engine uses
/// [`sort_events_with`].
pub fn sort_events(events: &mut [TimedEvent]) {
    events.sort_by(TimedEvent::schedule_cmp);
}

/// Runs sorted by insertion before merging.
const SORT_RUN: usize = 16;

/// [`sort_events`] without allocating: a stable merge sort through `scratch`, whose capacity
/// must be prepared (at least `events.len()`, as the engine does per channel). Events equal in
/// schedule order keep their arrival order (two writes of one parameter at one frame: the later
/// one wins). If `scratch` is too small it sorts by insertion instead (still stable, still no
/// allocation, slower).
pub fn sort_events_with(events: &mut [TimedEvent], scratch: &mut Vec<TimedEvent>) {
    sort_events_by_with(events, scratch, TimedEvent::schedule_cmp);
}

/// [`sort_events_with`] in delivery order ([`TimedEvent::delivery_cmp`]): by frame, parameter
/// values first, every other event of a frame in the order it came in.
pub fn sort_delivery_with(events: &mut [TimedEvent], scratch: &mut Vec<TimedEvent>) {
    sort_events_by_with(events, scratch, TimedEvent::delivery_cmp);
}

/// A stable merge sort through `scratch` by `cmp` (see [`sort_events_with`]).
fn sort_events_by_with(events: &mut [TimedEvent], scratch: &mut Vec<TimedEvent>, cmp: fn(&TimedEvent, &TimedEvent) -> Ordering) {
    let n = events.len();
    for run in events.chunks_mut(SORT_RUN) {
        insertion_sort(run, cmp);
    }
    if n <= SORT_RUN {
        return;
    }
    if scratch.capacity() < n {
        insertion_sort(events, cmp);
        return;
    }
    scratch.clear();
    scratch.extend_from_slice(events);
    let mut width = SORT_RUN;
    let mut in_events = true;
    while width < n {
        if in_events {
            merge_pass(events, scratch, width, cmp);
        } else {
            merge_pass(scratch, events, width, cmp);
        }
        in_events = !in_events;
        width *= 2;
    }
    if !in_events {
        events.copy_from_slice(scratch);
    }
}

fn insertion_sort(v: &mut [TimedEvent], cmp: fn(&TimedEvent, &TimedEvent) -> Ordering) {
    for i in 1..v.len() {
        let mut j = i;
        while j > 0 && cmp(&v[j], &v[j - 1]) == Ordering::Less {
            v.swap(j, j - 1);
            j -= 1;
        }
    }
}

/// Merge adjacent sorted runs of `width` from `src` into `dst` (same length), stably.
fn merge_pass(src: &[TimedEvent], dst: &mut [TimedEvent], width: usize, cmp: fn(&TimedEvent, &TimedEvent) -> Ordering) {
    let n = src.len();
    let mut start = 0;
    while start < n {
        let mid = (start + width).min(n);
        let end = (start + 2 * width).min(n);
        let (mut i, mut j, mut k) = (start, mid, start);
        while i < mid && j < end {
            // the right run's event goes first only when strictly earlier: equal ones keep order
            if cmp(&src[j], &src[i]) == Ordering::Less {
                dst[k] = src[j];
                j += 1;
            } else {
                dst[k] = src[i];
                i += 1;
            }
            k += 1;
        }
        dst[k..k + (mid - i)].copy_from_slice(&src[i..mid]);
        k += mid - i;
        dst[k..k + (end - j)].copy_from_slice(&src[j..end]);
        start = end;
    }
}

/// Normalize a MIDI 1.0 byte triple into an [`EventKind`] (velocity-0 note-on → note-off).
/// `note_id` is assigned by the caller's note registry.
pub fn midi_message_to_kind(status: u8, data1: u8, data2: u8, note_id: u32) -> Option<EventKind> {
    // data bytes are 7-bit: mask before interpreting, so a malformed 0x80 velocity byte is a
    // note-off (velocity 0) and never a silent note-on
    let (data1, data2) = (data1 & 0x7F, data2 & 0x7F);
    match status & 0xF0 {
        0x90 if data2 == 0 => Some(EventKind::NoteOff { note_id, pitch: data1 }),
        0x90 => Some(EventKind::NoteOn { note_id, pitch: data1, velocity: f32::from(data2) / 127.0 }),
        0x80 => Some(EventKind::NoteOff { note_id, pitch: data1 & 0x7F }),
        0xB0 => Some(EventKind::Control { cc: data1 & 0x7F, value: f32::from(data2 & 0x7F) / 127.0 }),
        0xE0 => {
            let raw = (u16::from(data2 & 0x7F) << 7) | u16::from(data1 & 0x7F);
            let v = (f32::from(raw) - 8192.0) / 8192.0;
            Some(EventKind::PitchBend { value: v.clamp(-1.0, 1.0) })
        }
        0xD0 => Some(EventKind::ChannelPressure { value: f32::from(data1 & 0x7F) / 127.0 }),
        0xA0 => Some(EventKind::NotePressure { note_id, value: f32::from(data2 & 0x7F) / 127.0 }),
        _ => None,
    }
}

/// A pitch bend (-1.0..=1.0, as [`EventKind::PitchBend`] carries it: `(raw - 8192) / 8192`)
/// as MIDI's 14-bit value: 8192 is the centre, 0..=16383 the range. The inverse of the input's
/// decoding for every value a device can send (-8192..=8191 steps).
pub fn bend_to_midi(value: f32) -> u16 {
    ((value.clamp(-1.0, 1.0) * 8192.0).round() + 8192.0).clamp(0.0, 16383.0) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pitch_bend_goes_back_to_the_14_bit_value_it_came_from() {
        // every value a device can send, decoded as the input does and encoded again. The
        // hosted CLAP adapter scaled by 8191.5 and sent every upward bend one step low
        for raw in 0..=16383u16 {
            let value = (f32::from(raw) - 8192.0) / 8192.0;
            assert_eq!(bend_to_midi(value), raw);
        }
        assert_eq!((bend_to_midi(0.0), bend_to_midi(1.0), bend_to_midi(-1.0), bend_to_midi(7.0)), (8192, 16383, 0, 16383), "centre, and the ends clamped");
    }

    #[test]
    fn a_hosted_plugin_tells_two_sources_notes_apart_and_keeps_key_only_notes() {
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        assert_ne!(host_note_id(a, 1), host_note_id(b, 1), "two keyboards' first notes are two notes");
        assert_eq!(host_note_id(a, 1), host_note_id(a, 1), "a note keeps its id from note-on to release");
        assert_ne!(host_note_id(a, 1), host_note_id(a, 2));
        assert!(host_note_id(EventSource::MidiDevice(u16::MAX), 0x00FF_FFFF) <= 0x7FFF_FFFF, "31 bits");
        assert_eq!(host_note_id(EventSource::Transport, 7), 7, "sequenced notes keep their ids");
        assert_eq!(host_note_id(a, pitch_note_id(60)), pitch_note_id(60), "a note without an id stays addressed by its key");
    }

    /// A block of events with many ties under the schedule order, in a mixed arrival order.
    fn tied_block(n: u32) -> Vec<TimedEvent> {
        let mut rng = 0x9E37_79B9u32;
        (0..n)
            .map(|k| {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                let frame = rng % 9;
                let src = if rng & 0x100 == 0 { EventSource::MidiDevice(1) } else { EventSource::TypingKeyboard };
                match rng % 6 {
                    0 => TimedEvent::new(frame, src, 0, EventKind::Param { id: ParamId(3), value: (k % 100) as f32 / 100.0 }),
                    1 => TimedEvent::new(frame, src, 0, EventKind::Control { cc: 7, value: (k % 128) as f32 / 127.0 }),
                    2 => TimedEvent::new(frame, src, 0, EventKind::PitchBend { value: 0.0 }),
                    3 => TimedEvent::note_on(frame, src, 0, k, 60, 0.5),
                    4 => TimedEvent::note_off(frame, src, 0, k, 60),
                    _ => TimedEvent::new(frame, src, 0, EventKind::AllNotesOff { source: Some(src) }),
                }
            })
            .collect()
    }

    #[test]
    fn the_allocation_free_sort_keeps_arrival_order_among_equal_events() {
        // the review's case: two writes of one parameter at one frame, the later one lower.
        // It must apply last, as the stable sort always made it.
        let src = EventSource::Transport;
        let write = |value: f32| TimedEvent::new(5, src, 0, EventKind::Param { id: ParamId(1), value });
        let mut evs = vec![TimedEvent::note_on(0, src, 0, 1, 60, 0.5), write(0.8), write(0.1)];
        // room for the largest block below, so every size takes the merge path
        let mut scratch = Vec::with_capacity(1024);
        sort_events_with(&mut evs, &mut scratch);
        assert_eq!(evs[2], write(0.1), "the later write wins");
        // and the same as the standard stable sort on every size around the run and merge widths
        for n in [0u32, 1, 15, 16, 17, 31, 33, 100, 257, 1000] {
            let block = tied_block(n);
            let mut expected = block.clone();
            expected.sort_by(TimedEvent::schedule_cmp);
            let mut got = block.clone();
            sort_events_with(&mut got, &mut scratch);
            assert_eq!(got, expected, "{n} events");
            // without room in the scratch it falls back to a stable insertion sort
            let mut tight = block.clone();
            sort_events_with(&mut tight, &mut Vec::new());
            assert_eq!(tight, expected, "{n} events, no scratch");
        }
        // the scratch is not grown: what was prepared is all it uses
        let cap = scratch.capacity();
        let mut big = tied_block(1000);
        sort_events_with(&mut big, &mut scratch);
        assert_eq!(scratch.capacity(), cap);
    }

    #[test]
    fn schedule_order_puts_offs_before_ons_at_same_frame() {
        let on = TimedEvent::note_on(10, EventSource::Transport, 0, 1, 60, 0.5);
        let off = TimedEvent::note_off(10, EventSource::Transport, 0, 2, 60);
        let cc = TimedEvent::new(10, EventSource::Transport, 0, EventKind::Control { cc: 1, value: 0.2 });
        let early_on = TimedEvent::note_on(3, EventSource::Transport, 0, 9, 72, 1.0);
        let reset = TimedEvent::new(10, EventSource::Transport, 0, EventKind::Reset);
        let mut evs = vec![on, cc, off, early_on, reset];
        sort_events(&mut evs);
        assert_eq!(evs[0], early_on);
        assert_eq!(evs[1], reset);
        assert_eq!(evs[2], off);
        assert_eq!(evs[3], cc);
        assert_eq!(evs[4], on);
    }

    #[test]
    fn same_pitch_note_ons_order_by_source_then_id() {
        let a = TimedEvent::note_on(0, EventSource::MidiDevice(1), 0, 7, 60, 0.5);
        let b = TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 9, 60, 0.5);
        let c = TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 3, 60, 0.5);
        let mut evs = vec![a, b, c];
        sort_events(&mut evs);
        assert_eq!(evs, vec![c, b, a]);
    }

    #[test]
    fn midi_velocity_zero_is_note_off() {
        assert_eq!(midi_message_to_kind(0x90, 60, 0, 5), Some(EventKind::NoteOff { note_id: 5, pitch: 60 }));
        assert!(matches!(midi_message_to_kind(0x91, 60, 127, 5), Some(EventKind::NoteOn { pitch: 60, velocity, .. }) if (velocity - 1.0).abs() < 1e-6));
        assert!(matches!(midi_message_to_kind(0xE0, 0x00, 0x40, 0), Some(EventKind::PitchBend { value }) if value.abs() < 1e-6));
        assert!(matches!(midi_message_to_kind(0xE0, 0x7F, 0x7F, 0), Some(EventKind::PitchBend { value }) if (value - 1.0).abs() < 1e-3));
        assert!(matches!(midi_message_to_kind(0xE0, 0x00, 0x00, 0), Some(EventKind::PitchBend { value }) if (value + 1.0).abs() < 1e-6));
        assert_eq!(midi_message_to_kind(0xF8, 0, 0, 0), None);
        // fuzz regression: a velocity byte with the high bit set masks to 0 → note-off
        assert_eq!(midi_message_to_kind(0x90, 0x80, 0x80, 3), Some(EventKind::NoteOff { note_id: 3, pitch: 0 }));
    }

    #[test]
    fn validation_rejects_out_of_range() {
        assert!(!TimedEvent::note_on(0, EventSource::Transport, 16, 0, 60, 0.5).is_valid(64));
        assert!(!TimedEvent::note_on(64, EventSource::Transport, 0, 0, 60, 0.5).is_valid(64));
        assert!(TimedEvent::note_on(0, EventSource::Transport, 0, 0, 60, 0.0).is_valid(64), "velocity 0 is an attack");
        assert!(!TimedEvent::note_on(0, EventSource::Transport, 0, 0, 60, -0.1).is_valid(64));
        assert!(!TimedEvent::note_on(0, EventSource::Transport, 0, 0, 60, f32::NAN).is_valid(64));
        assert!(!TimedEvent::note_on(0, EventSource::Transport, 0, 0, 128, 0.5).is_valid(64));
        assert!(!TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(1), value: f32::NAN }).is_valid(64));
        assert!(TimedEvent::note_on(63, EventSource::Transport, 15, 0, 127, 1.0).is_valid(64));
    }
}
