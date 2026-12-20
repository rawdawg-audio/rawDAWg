//! Note identity, source isolation and sustain bookkeeping (ARCHITECTURE.md §4).

use rawdawg_types::events::EventSource;

/// Number of distinct source slots tracked for sustain/isolation.
pub const SOURCE_SLOTS: usize = 32;

/// The slot of the notes the arpeggiator plays: no input's, so its notes never share a key with
/// one played directly.
pub const ARP_SLOT: u8 = SOURCE_SLOTS as u8;

/// Map an [`EventSource`] onto a bounded slot index.
pub fn source_slot(src: EventSource) -> u8 {
    match src {
        EventSource::Transport => 0,
        EventSource::TypingKeyboard => 1,
        EventSource::Mouse => 2,
        EventSource::Preview => 3,
        EventSource::Host => 4,
        EventSource::MidiDevice(n) => 5 + (n % (SOURCE_SLOTS as u16 - 5)) as u8,
    }
}

/// The press an arpeggiator's note is played for, exactly: its sender (not its slot: two MIDI
/// devices share a slot, review 6421392492), MIDI channel, note id and key.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Origin {
    pub source: rawdawg_types::events::EventSource,
    pub channel: u8,
    pub note_id: u32,
    pub pitch: u8,
}

impl Origin {
    /// Whether a release (or choke) `by` of its sender on its MIDI channel ends it: with its note
    /// id, or (`by` known only by its key) with its key.
    pub fn ended_by(&self, by: &Origin) -> bool {
        self.source == by.source && self.channel == by.channel && rawdawg_types::events::release_addresses(by.note_id, by.pitch, self.note_id, self.pitch)
    }
}

/// Identity of a sounding note.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct NoteKey {
    pub source: u8,
    pub channel: u8,
    pub note_id: u32,
    pub pitch: u8,
}

impl NoteKey {
    /// Whether a release (or choke) `by` ends this note: one of its source on its MIDI channel,
    /// with its note id, or (`by` known only by its key) with its key
    /// ([`rawdawg_types::events::release_addresses`]).
    pub fn ended_by(&self, by: &NoteKey) -> bool {
        self.source == by.source && self.channel == by.channel && rawdawg_types::events::release_addresses(by.note_id, by.pitch, self.note_id, self.pitch)
    }
}

/// The sustain pedal of each MIDI channel (ADR 0012): one per channel, as a MIDI instrument
/// has, whichever input presses it; the last to press or lift it decides. It remembers who
/// pressed it, so the cancellation of that source lifts it.
#[derive(Clone, Debug)]
pub struct SustainTable {
    /// The source that pressed each channel's pedal, exactly (not its slot: two MIDI devices may
    /// share one, review 6426266594), `None` while it is up.
    down: [Option<EventSource>; 16],
}

impl Default for SustainTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SustainTable {
    pub fn new() -> Self {
        Self { down: [None; 16] }
    }
    /// `source` pressed (`down`) or lifted the pedal of `channel`.
    pub fn set(&mut self, source: EventSource, channel: u8, down: bool) {
        self.down[usize::from(channel) % 16] = down.then_some(source);
    }
    pub fn is_down(&self, channel: u8) -> bool {
        self.down[usize::from(channel) % 16].is_some()
    }
    pub fn clear(&mut self) {
        self.down = [None; 16];
    }
    /// Lift the pedals a cancellation of `source` ends: those it pressed (every live source's
    /// when `None`: a panic of everything leaves the pedal a playing pattern pressed, the
    /// transport plays on and nothing would put it back down). Returns the channels lifted,
    /// one bit each.
    pub fn cancel(&mut self, source: Option<EventSource>) -> u16 {
        let mut lifted = 0u16;
        for (ch, down) in self.down.iter_mut().enumerate() {
            let ends = match (*down, source) {
                (Some(by), Some(s)) => by == s,
                (Some(by), None) => by != EventSource::Transport,
                (None, _) => false,
            };
            if ends {
                *down = None;
                lifted |= 1 << ch;
            }
        }
        lifted
    }
}

/// Bounded last-note-priority stack for mono modes: each key with its velocity and what the
/// instrument keeps of the note while another holds the voice (`T`: the synth keeps its
/// expression, review 6386807115).
#[derive(Clone, Debug)]
pub struct HeldNotes<T: Copy = ()> {
    keys: [Option<(NoteKey, f32, T)>; 32],
    len: usize,
}

impl<T: Copy + Default> Default for HeldNotes<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy + Default> HeldNotes<T> {
    pub fn new() -> Self {
        Self { keys: [None; 32], len: 0 }
    }
    pub fn clear(&mut self) {
        self.len = 0;
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn push(&mut self, key: NoteKey, velocity: f32) {
        self.push_with(key, velocity, T::default());
    }
    /// [`Self::push`] with what the instrument keeps of the note.
    pub fn push_with(&mut self, key: NoteKey, velocity: f32, kept: T) {
        self.push_with_if(key, velocity, kept, |_| true);
    }
    /// [`Self::push_with`], replacing only a held `key` whose kept state `same` accepts (another
    /// sender's press on a shared voice slot stays held, review 6421546961's adversarial pass).
    pub fn push_with_if(&mut self, key: NoteKey, velocity: f32, kept: T, same: impl Fn(&T) -> bool) {
        let mut i = 0;
        while i < self.len {
            if self.keys[i].is_some_and(|(k, _, t)| k == key && same(&t)) {
                self.keys.copy_within(i + 1..self.len, i);
                self.len -= 1;
                continue;
            }
            i += 1;
        }
        if self.len == self.keys.len() {
            // drop the oldest to stay bounded
            self.keys.copy_within(1.., 0);
            self.len -= 1;
        }
        self.keys[self.len] = Some((key, velocity, kept));
        self.len += 1;
    }
    /// Remove every key a release `by` ends ([`NoteKey::ended_by`]).
    pub fn remove_ended_by(&mut self, by: NoteKey) {
        self.remove_ended_by_if(by, |_| true);
    }
    /// [`Self::remove_ended_by`], of the keys whose kept state `also` accepts.
    pub fn remove_ended_by_if(&mut self, by: NoteKey, also: impl Fn(&T) -> bool) {
        let mut i = 0;
        while i < self.len {
            if self.keys[i].is_some_and(|(k, _, kept)| k.ended_by(&by) && also(&kept)) {
                self.keys.copy_within(i + 1..self.len, i);
                self.len -= 1;
                continue;
            }
            i += 1;
        }
    }
    pub fn remove(&mut self, key: NoteKey) -> bool {
        let mut i = 0;
        let mut removed = false;
        while i < self.len {
            if let Some((k, _, _)) = self.keys[i]
                && k == key
            {
                self.keys.copy_within(i + 1..self.len, i);
                self.len -= 1;
                removed = true;
                continue;
            }
            i += 1;
        }
        removed
    }
    /// Remove every note of a source on one MIDI channel (All Notes Off on that channel).
    pub fn remove_source_channel(&mut self, source: u8, channel: u8) {
        self.remove_source_channel_if(source, channel, |_| true);
    }
    /// [`Self::remove_source_channel`], of the notes whose kept state `also` accepts.
    pub fn remove_source_channel_if(&mut self, source: u8, channel: u8, also: impl Fn(&T) -> bool) {
        let mut i = 0;
        while i < self.len {
            if let Some((k, _, kept)) = self.keys[i]
                && k.source == source
                && k.channel == channel
                && also(&kept)
            {
                self.keys.copy_within(i + 1..self.len, i);
                self.len -= 1;
                continue;
            }
            i += 1;
        }
    }
    /// Remove every note of a MIDI channel (All Sound Off on that channel).
    pub fn remove_channel(&mut self, channel: u8) {
        let mut i = 0;
        while i < self.len {
            if let Some((k, _, _)) = self.keys[i]
                && k.channel == channel
            {
                self.keys.copy_within(i + 1..self.len, i);
                self.len -= 1;
                continue;
            }
            i += 1;
        }
    }
    /// Remove every note from a source (device disconnect / focus loss).
    pub fn remove_source(&mut self, source: u8) {
        self.remove_source_if(source, |_| true);
    }
    /// [`Self::remove_source`], of the notes whose kept state `also` accepts.
    pub fn remove_source_if(&mut self, source: u8, also: impl Fn(&T) -> bool) {
        let mut i = 0;
        while i < self.len {
            if let Some((k, _, kept)) = self.keys[i]
                && k.source == source
                && also(&kept)
            {
                self.keys.copy_within(i + 1..self.len, i);
                self.len -= 1;
                continue;
            }
            i += 1;
        }
    }
    pub fn top(&self) -> Option<(NoteKey, f32)> {
        self.top_with().map(|(k, v, _)| (k, v))
    }
    /// [`Self::top`] with what the instrument kept of the note.
    pub fn top_with(&self) -> Option<(NoteKey, f32, T)> {
        if self.len == 0 { None } else { self.keys[self.len - 1] }
    }
    /// Each held note's key and what the instrument keeps of it, to update.
    pub fn for_each_kept(&mut self, mut f: impl FnMut(NoteKey, &mut T)) {
        for (k, _, kept) in self.keys[..self.len].iter_mut().flatten() {
            f(*k, kept);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: u32) -> NoteKey {
        NoteKey { source: 1, channel: 0, note_id: id, pitch: 60 }
    }

    #[test]
    fn held_notes_last_priority() {
        let mut h = HeldNotes::<()>::new();
        h.push(key(1), 0.5);
        h.push(key(2), 0.6);
        h.push(key(3), 0.7);
        assert_eq!(h.top().unwrap().0, key(3));
        assert!(h.remove(key(3)));
        assert_eq!(h.top().unwrap().0, key(2));
        assert!(h.remove(key(1)));
        assert_eq!(h.top().unwrap().0, key(2));
        assert!(!h.remove(key(9)));
        h.remove(key(2));
        assert!(h.is_empty());
    }

    #[test]
    fn held_notes_bounded() {
        let mut h = HeldNotes::<()>::new();
        for i in 0..100 {
            h.push(key(i), 0.5);
        }
        assert_eq!(h.top().unwrap().0, key(99));
        h.remove_source(1);
        assert!(h.is_empty());
    }

    #[test]
    fn one_pedal_per_channel_and_a_cancellation_lifts_the_pedal_its_source_pressed() {
        let (a, b, t) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1), EventSource::Transport);
        let mut s = SustainTable::new();
        s.set(a, 3, true);
        assert!(s.is_down(3) && !s.is_down(4), "per channel");
        s.set(b, 3, false);
        assert!(!s.is_down(3), "any input's pedal-up lifts it: one pedal");
        s.set(a, 3, true);
        s.set(t, 4, true);
        assert_eq!(s.cancel(Some(b)), 0, "b pressed none");
        assert_eq!(s.cancel(None), 1 << 3, "a panic lifts the live inputs' pedals, not the transport's");
        assert!(s.is_down(4));
        assert_eq!(s.cancel(Some(t)), 1 << 4);
        s.set(a, 3, true);
        s.clear();
        assert!(!s.is_down(3));
    }

    #[test]
    fn source_slots_are_bounded() {
        for n in 0..1000u16 {
            assert!((source_slot(EventSource::MidiDevice(n)) as usize) < SOURCE_SLOTS);
        }
        assert_ne!(source_slot(EventSource::TypingKeyboard), source_slot(EventSource::Transport));
    }
}
