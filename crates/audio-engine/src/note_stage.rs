//! The channel note stage (CORE-09, ADR 0019): every rack channel's events reach its instrument
//! through it. It owns note admission and releases in one ledger of keys:
//!
//! - **N1, admission.** An attack is sent only with its release owned: a key in the ledger. One it
//!   cannot own is refused and counted, never sent.
//! - **N2, one release each.** Every attack sent gets exactly one release: at its key-up, or when
//!   the stage gives the key up (CC 120 on its MIDI channel, from any sender; its sender's CC 123
//!   there; its source's cancellation; a panic). Keys given up together go oldest press first, where the event that
//!   gave them up stands among the events of its frame. A hold pedal it passed down (sustain,
//!   sostenuto, hold 2) it lifts itself at its source's cancellation and at a panic.
//! - **N3, no foreign release.** A key-up with no key in the ledger (refused, or already ended)
//!   never reaches the instrument: in a plugin that addresses notes by key it could end another.
//!   One that matches a key reaches it as that key's release, by the key's own id.
//! - **N4, otherwise as they come.** Every other event passes unchanged and in order: the stage
//!   never reorders, so a release it sends takes the place of what caused it (review 6365105478:
//!   a pedal pressed before a CC 123 of the same frame holds its notes, one pressed after does
//!   not, for a hosted plugin as for a native instrument).
//! - **N5, bounded.** A block of `I` input events gives at most [`NoteStage::delivery_bound`].
//! - **N6, carried.** A plan swap carries the stage by channel id.
//!
//! Real-time: [`NoteStage::run_into`] allocates nothing, takes no lock and does bounded work.

use rawdawg_types::events::{EventKind, EventSource, PITCH_NOTE_ID, TimedEvent, is_any_note_id, release_addresses};

/// The channel's admission limit: keys sounding at once, every source and MIDI channel together.
pub const LEDGER_KEYS: usize = 512;

/// Attacks of the transport a stage refused that it remembers until the scheduler takes them
/// ([`NoteStage::refused_transport_attack`]): the scheduler's pool holds 2048 notes, so a block
/// refuses at most that many of its attacks that keep a place in it.
pub const REFUSED_TRANSPORT_IDS: usize = 2048;

/// The hold pedals a note stage keeps track of, by MIDI controller: sustain (64), sostenuto (66)
/// and hold 2 (69). Each holds a released note on in an instrument that takes it, a hosted plugin
/// that takes MIDI included, so the stage lifts the ones it passed down when their presser goes
/// (review 6365105478).
pub const HOLD_PEDALS: [u8; 3] = [64, 66, 69];

/// The hold pedals Reset All Controllers (CC 121) lifts in an instrument (MIDI RP-015: sustain
/// and sostenuto, not hold 2). A pedal it may have left down stays in the stage's books: a lift
/// too many is harmless, one too few leaves a note sounding.
const RESET_PEDALS: [u8; 2] = [64, 66];

/// Whether `kind` lifts a hold pedal ([`HOLD_PEDALS`]): a release, which a full stage must owe,
/// never drop, and a cancellation must keep (review 6365889652).
pub fn lifts_hold_pedal(kind: &EventKind) -> bool {
    matches!(kind, EventKind::Control { cc, value } if HOLD_PEDALS.contains(cc) && *value < 0.5)
}

/// Whether a release or choke `(note_id, pitch)` from a key's own sender on its own MIDI channel
/// reaches the key pressed as `(key_id, key_pitch)`, as a rack takes it (the stage, and a take
/// recording what the rack plays, read this one definition, review 6405504064): a key-up known
/// only by its pitch (MIDI) by its pitch, whatever id the key has; any other as the instrument
/// takes it (`release_addresses`: by its id, on its key unless it gives `ANY_KEY`; every note on
/// its key for `any_note_id`). Of the keys it reaches, a release of every note on a key
/// ([`is_any_note_id`]) ends them all, any other the earliest pressed.
pub fn release_reaches(note_id: u32, pitch: u8, key_id: u32, key_pitch: u8) -> bool {
    if note_id & PITCH_NOTE_ID != 0 && !is_any_note_id(note_id) { key_pitch == pitch } else { release_addresses(note_id, pitch, key_id, key_pitch) }
}

/// The keys an event releases all of in a channel's ledger: the stage's give-up and the
/// scheduler's retirement of the notes it ends read this one definition (review 6381624428: the
/// scheduler kept the notes a recorded All Notes Off ended).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Released {
    /// Every key: a panic of every source, a reset.
    Every,
    /// Every key of one source: its all-notes-off (a cancellation, a device gone).
    Source(EventSource),
    /// Every key of one MIDI channel, every source's: All Sound Off (CC 120).
    Channel(u8),
    /// The keys of one source on one MIDI channel: its All Notes Off (CC 123).
    SourceChannel(EventSource, u8),
}

impl Released {
    /// The keys `ev` releases all of, if any.
    pub fn by(ev: &TimedEvent) -> Option<Self> {
        match ev.kind {
            EventKind::AllNotesOff { source: None } | EventKind::Reset => Some(Self::Every),
            EventKind::AllNotesOff { source: Some(s) } => Some(Self::Source(s)),
            EventKind::Control { cc: 120, .. } => Some(Self::Channel(ev.channel & 15)),
            EventKind::Control { cc: 123, .. } => Some(Self::SourceChannel(ev.source, ev.channel & 15)),
            _ => None,
        }
    }

    /// Whether it releases a key of `source` on MIDI `channel`.
    pub fn contains(self, source: EventSource, channel: u8) -> bool {
        match self {
            Self::Every => true,
            Self::Source(s) => s == source,
            Self::Channel(c) => c == channel & 15,
            Self::SourceChannel(s, c) => s == source && c == channel & 15,
        }
    }

    /// The MIDI channel it is limited to, if any.
    pub fn midi_channel(self) -> Option<u8> {
        match self {
            Self::Every | Self::Source(_) => None,
            Self::Channel(c) | Self::SourceChannel(_, c) => Some(c),
        }
    }
}

/// A key the instrument got the attack of, and the stage owes one release.
#[derive(Clone, Copy, Debug)]
struct Key {
    source: EventSource,
    note_id: u32,
    pitch: u8,
    channel: u8,
    order: u64,
}

/// One channel's note stage.
pub struct NoteStage {
    /// The release ledger: at most [`LEDGER_KEYS`], dense, preallocated.
    keys: Vec<Key>,
    order: u64,
    /// Who pressed each of the instrument's hold pedals ([`HOLD_PEDALS`]) on each MIDI channel,
    /// while down.
    pedal: [[Option<EventSource>; 16]; HOLD_PEDALS.len()],
    /// The keys a group of releases gives up, by press (preallocated, [`LEDGER_KEYS`]).
    group: Vec<(u64, u16)>,
    refused: u64,
    reported: u64,
    /// The note ids of the transport's attacks refused since the scheduler last looked, sorted
    /// once it looks (preallocated, [`REFUSED_TRANSPORT_IDS`]): the scheduler frees their places
    /// (review 6382386841: a refused attack kept its place to its end, so one rack past its
    /// ledger left the whole pool full).
    refused_transport: Vec<u32>,
    /// The instrument tells notes apart by sender and note id, whatever their key
    /// ([`NoteStage::set_receiver_keeps_note_ids`]).
    receiver_keeps_note_ids: bool,
    /// The instrument takes a release of every note on a key itself
    /// ([`NoteStage::set_receiver_takes_wildcards`]).
    receiver_takes_wildcards: bool,
}

impl Default for NoteStage {
    fn default() -> Self {
        Self::new()
    }
}

impl NoteStage {
    /// A stage with its ledger (non-RT: allocates).
    pub fn new() -> Self {
        Self {
            keys: Vec::with_capacity(LEDGER_KEYS),
            order: 0,
            pedal: [[None; 16]; HOLD_PEDALS.len()],
            group: Vec::with_capacity(LEDGER_KEYS),
            refused: 0,
            reported: 0,
            refused_transport: Vec::with_capacity(REFUSED_TRANSPORT_IDS),
            receiver_keeps_note_ids: false,
            receiver_takes_wildcards: false,
        }
    }

    /// The most events [`Self::run_into`] sends for `input` events: each once; one more for each
    /// attack (the release of a key given up) or pedal press (its lift), each of which is an input
    /// event itself; and the releases and lifts of what was carried in (every key, every hold
    /// pedal on every MIDI channel).
    pub const fn delivery_bound(input: usize) -> usize {
        2 * input + LEDGER_KEYS + 16 * HOLD_PEDALS.len()
    }

    /// Attacks refused: the ledger was full.
    pub fn refused(&self) -> u64 {
        self.refused
    }

    /// Attacks refused since the last call (for the engine's status).
    pub fn take_refused(&mut self) -> u64 {
        let n = self.refused - self.reported;
        self.reported = self.refused;
        n
    }

    /// Whether the stage refused an attack of the transport since [`Self::forget_refused_transport`];
    /// sorts their ids for [`Self::refused_transport_attack`] (in place, no allocation).
    pub fn sort_refused_transport(&mut self) -> bool {
        self.refused_transport.sort_unstable();
        !self.refused_transport.is_empty()
    }

    /// Whether the transport's attack `note_id` was refused here (after
    /// [`Self::sort_refused_transport`]).
    pub fn refused_transport_attack(&self, note_id: u32) -> bool {
        self.refused_transport.binary_search(&note_id).is_ok()
    }

    /// The scheduler has freed the places of the refused attacks.
    pub fn forget_refused_transport(&mut self) {
        self.refused_transport.clear();
    }

    /// Keys in the ledger.
    pub fn keys_held(&self) -> usize {
        self.keys.len()
    }

    /// Bytes a stage allocates (the engine's shared output buffers aside), for the benchmark.
    pub const fn ledger_bytes() -> usize {
        LEDGER_KEYS * (std::mem::size_of::<Key>() + std::mem::size_of::<(u64, u16)>()) + REFUSED_TRANSPORT_IDS * std::mem::size_of::<u32>()
    }

    /// Run one block: `input` is the channel's staged events, sorted (by frame, then as the
    /// engine orders them). What the instrument gets is left in `out`, a buffer the caller lends
    /// with room for [`Self::delivery_bound`]: the input's order, unchanged, with each release or
    /// lift the stage sends itself in the place of the event that caused it, at its frame (N4).
    /// `sender_all_notes_off` is what the instrument takes
    /// (`Processor::takes_sender_all_notes_off`).
    /// Whether the instrument behind the stage tells notes apart by sender and note id, whatever
    /// their key (`Processor::addresses_notes_by_id`): only such a one gets a choke of a note
    /// whose key is up already. One that takes notes by key alone (MIDI) would take it for
    /// whatever note sounds on that key, another sender's included (review 6404863106).
    pub fn set_receiver_keeps_note_ids(&mut self, kept: bool) {
        self.receiver_keeps_note_ids = kept;
    }

    /// Whether the instrument behind the stage takes a release of every note on a key
    /// (`any_note_id`) for its sender's notes there, held or not (`Processor::takes_note_wildcards`):
    /// such a one gets it whole, also for notes whose keys are up (an arpeggiator's latched key, a
    /// release still sounding); any other gets one for each key the stage holds there
    /// (review 6405504064).
    pub fn set_receiver_takes_wildcards(&mut self, takes: bool) {
        self.receiver_takes_wildcards = takes;
    }

    pub fn run_into(&mut self, input: &[TimedEvent], sender_all_notes_off: bool, out: &mut Vec<TimedEvent>) {
        debug_assert!(input.windows(2).all(|w| w[0].frame <= w[1].frame), "a note stage's input is sorted by frame");
        out.clear();
        for ev in input {
            self.take(*ev, sender_all_notes_off, out);
        }
    }

    fn take(&mut self, ev: TimedEvent, sender_all_notes_off: bool, out: &mut Vec<TimedEvent>) {
        let ch = ev.channel & 15;
        match ev.kind {
            EventKind::NoteOn { note_id, pitch, .. } => {
                if self.keys.len() >= LEDGER_KEYS.min(self.keys.capacity()) {
                    self.refused += 1;
                    if ev.source == EventSource::Transport && self.refused_transport.len() < self.refused_transport.capacity() {
                        self.refused_transport.push(note_id);
                    }
                    return;
                }
                self.order += 1;
                self.keys.push(Key { source: ev.source, note_id, pitch: pitch & 127, channel: ch, order: self.order });
                emit(out, ev);
            }
            EventKind::NoteOff { note_id, pitch } | EventKind::NoteChoke { note_id, pitch } => {
                // the release (or choke: it ends the key as a release does, at once, and reaches
                // the instrument as the choke it is, release and all) of the keys it addresses,
                // each by its own id. A key-up known only by its pitch ends the one key the ledger
                // matched, not every note on that key and channel (CLAP would take its pitch id
                // as a wildcard, ending another sender's note there; a VST3 adapter, which
                // releases the id it attacked, would find none: review 6378680775). One with an
                // id ends the key of that id on its key, as the instrument would take it; one of
                // every note on a key (`any_note_id`) every press there (review 6404863106)
                let choke = matches!(ev.kind, EventKind::NoteChoke { .. });
                let end = |k: &Key| {
                    let kind = if choke { EventKind::NoteChoke { note_id: k.note_id, pitch: k.pitch } } else { EventKind::NoteOff { note_id: k.note_id, pitch: k.pitch } };
                    TimedEvent::new(ev.frame, k.source, k.channel, kind)
                };
                if rawdawg_types::events::releases_every_match(note_id, pitch) {
                    let every = |k: &Key| k.source == ev.source && k.channel == ch && release_reaches(note_id, pitch, k.note_id, k.pitch);
                    // a choke of a note id of its own on any key names that note alone, whatever
                    // happened to its key, for an instrument that keeps ids: it goes as it came
                    // (as one on its key does below), to the notes whose keys are up too
                    let by_its_id = choke && note_id & PITCH_NOTE_ID == 0 && self.receiver_keeps_note_ids;
                    if self.receiver_takes_wildcards || by_its_id {
                        // the instrument ends them all, and its notes there whose keys are up
                        self.keys.retain(|k| !every(k));
                        emit(out, ev);
                    } else {
                        self.end_group(every, end, out);
                    }
                } else if let Some(i) = self.find(ev.source, ch, note_id, pitch) {
                    let k = self.keys.swap_remove(i);
                    emit(out, end(&k));
                } else if choke && note_id & PITCH_NOTE_ID == 0 && self.receiver_keeps_note_ids {
                    // its key is up already: the note may still sound (its release) or play on
                    // (an arpeggiator's latched key). A note id of its own names that note alone,
                    // whatever has happened to its key, for an instrument that keeps ids: the
                    // choke goes as it came (review 6404702383). One known only by its pitch could
                    // name another attack on that key, and an instrument that takes notes by key
                    // would cut whatever sounds there: it goes nowhere (review 6404863106)
                    emit(out, ev);
                }
            }
            EventKind::Control { cc: cc @ (64 | 66 | 69), value } => {
                if let Some(p) = HOLD_PEDALS.iter().position(|&h| h == cc) {
                    self.pedal[p][usize::from(ch)] = (value >= 0.5).then_some(ev.source);
                }
                emit(out, ev);
            }
            EventKind::Control { cc: 121, .. } => {
                // Reset All Controllers lifts the instrument's sustain and sostenuto pedals too
                for (p, &h) in HOLD_PEDALS.iter().enumerate() {
                    if RESET_PEDALS.contains(&h) {
                        self.pedal[p][usize::from(ch)] = None;
                    }
                }
                emit(out, ev);
            }
            EventKind::Control { cc: cc @ (120 | 123), .. } => {
                let Some(released) = Released::by(&ev) else { return };
                let mine = |k: &Key| released.contains(k.source, k.channel);
                if cc == 123 && sender_all_notes_off {
                    // the instrument lets them go together, as one release (a mono patch keeps
                    // the pitch it would, review 6359260330): the controller is their release
                    self.keys.retain(|k| !mine(k));
                    emit(out, ev);
                    return;
                }
                // otherwise each key ends with its own note-off (a hosted VST3 plugin takes no
                // controller; a CLAP plugin would take CC 123 for every source's notes on the
                // channel, review 6355865288). All Sound Off silences the channel, every source's
                // voices, in the native instruments as in a plugin that takes MIDI: every key of
                // the channel leaves the ledger with its own note-off (an instrument that takes
                // no controller ends them so), and the controller passes. A key-up of one of them
                // later reaches nothing, where it would end another note on that key (review
                // 6365889652). All Notes Off is the sender's, and those releases are all of it:
                // it stays here
                self.give_up(ev.frame, mine, out);
                if cc == 120 {
                    emit(out, ev);
                }
            }
            EventKind::AllNotesOff { source: Some(s) } => {
                // CLAP and VST3 cannot be told one source's all-notes-off, so the adapters drop
                // it: its keys end with their own note-offs, and its pedals with their own lifts
                // (a note released under one would sound on, review 6337249090). The
                // all-notes-off first, its releases and lifts right after it
                emit(out, ev);
                let released = Released::Source(s);
                self.give_up(ev.frame, |k| released.contains(k.source, k.channel), out);
                self.lift(ev.frame, |p| p == s, out);
            }
            EventKind::AllNotesOff { source: None } | EventKind::Reset => {
                emit(out, ev);
                self.give_up(ev.frame, |_| true, out);
                self.lift(ev.frame, |_| true, out);
            }
            _ => emit(out, ev),
        }
    }

    /// The earliest key a note-off of `source` on MIDI `channel` addresses: by its note id, or by
    /// its pitch for a note known only by its pitch. A note is its channel's, as the instrument
    /// that plays it has it: C4 released on channel 2 never ends channel 1's (review 6365021479).
    /// The key a release `(note_id, pitch)` ends, the earliest pressed of those it addresses
    /// ([`release_reaches`]).
    fn find(&self, source: EventSource, channel: u8, note_id: u32, pitch: u8) -> Option<usize> {
        let addressed = |k: &Key| k.source == source && k.channel == channel && release_reaches(note_id, pitch, k.note_id, k.pitch);
        self.keys.iter().enumerate().filter(|(_, k)| addressed(k)).min_by_key(|(_, k)| k.order).map(|(i, _)| i)
    }

    /// Give up every key `which` selects: their note-offs go oldest press first, as the keys
    /// would have come up together (a mono instrument, which plays the last key still held, then
    /// ends where one release of them all leaves it, review 6359260330).
    fn give_up(&mut self, frame: u32, which: impl Fn(&Key) -> bool, out: &mut Vec<TimedEvent>) {
        self.end_group(which, |k| TimedEvent::note_off(frame, k.source, k.channel, k.note_id, k.pitch), out);
    }

    /// End every key `which` selects with `end` (its release or choke), oldest press first.
    fn end_group(&mut self, which: impl Fn(&Key) -> bool, end: impl Fn(&Key) -> TimedEvent, out: &mut Vec<TimedEvent>) {
        self.group.clear();
        // (the ledger never holds more than `group` has room for)
        self.group.extend(self.keys.iter().enumerate().filter(|(_, k)| which(k)).map(|(i, k)| (k.order, i as u16)));
        self.group.sort_unstable();
        for &(_, i) in &self.group {
            emit(out, end(&self.keys[usize::from(i)]));
        }
        self.keys.retain(|k| !which(k));
    }

    /// Lift every hold pedal the stage passed down whose presser `which` selects.
    fn lift(&mut self, frame: u32, which: impl Fn(EventSource) -> bool, out: &mut Vec<TimedEvent>) {
        for (pedal, &cc) in self.pedal.iter_mut().zip(&HOLD_PEDALS) {
            for ch in 0..16u8 {
                let p = &mut pedal[usize::from(ch)];
                if let Some(s) = p.filter(|s| which(*s)) {
                    *p = None;
                    emit(out, TimedEvent::new(frame, s, ch, EventKind::Control { cc, value: 0.0 }));
                }
            }
        }
    }

    /// Take over the state of `old` (a plan swap). Both ledgers are preallocated: no allocation.
    pub fn migrate_from(&mut self, old: &mut NoteStage) {
        std::mem::swap(self, old);
    }
}

fn emit(out: &mut Vec<TimedEvent>, ev: TimedEvent) {
    debug_assert!(out.len() < out.capacity(), "note stage output exceeds its delivery bound");
    if out.len() < out.capacity() {
        out.push(ev);
    }
}

#[cfg(test)]
mod tests;
