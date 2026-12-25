//! Live note/controller recording (IO-03): collects events the engine actually
//! applied (with their project frames) into a take, maps frames to pattern
//! ticks through the capture tempo map, and turns the take into notes and
//! controller events. Raw timing is preserved; quantization is a separate,
//! explicit step.

use crate::commands::RecordedEvent;
use rawdawg_project::{ControllerEvent, ControllerKind, Note};
use rawdawg_transport::TempoMap;
use rawdawg_types::events::{EventKind, EventSource};
use rawdawg_types::units::{SampleRate, Tick};
use rawdawg_types::{ChannelId, ControllerEventId, NoteId, PatternId};

/// A note held in a take: who played it and its note id, its frame, its transport clock, pitch,
/// velocity and MIDI channel.
#[derive(Clone, Copy, Debug)]
struct HeldNote {
    /// The take's count of presses when it was pressed (`Note::order`).
    order: u32,
    source: EventSource,
    note_id: u32,
    frame: i64,
    clock: i64,
    pitch: u8,
    velocity: f32,
    channel: u8,
}

/// A recording in progress.
#[derive(Debug)]
pub struct Take {
    pub pattern: PatternId,
    pub channel: ChannelId,
    /// Pattern length in ticks (recording wraps inside it in pattern mode).
    pub length_ticks: i64,
    /// Song mode: the bar where recording started. Ticks stay absolute while the take records
    /// (a loop can bring the playhead back before this bar); [`Self::song_origin`] makes them
    /// relative to the clip's start when the take is committed.
    pub origin_tick: i64,
    pub wrap: bool,
    tempo: TempoMap,
    rate: SampleRate,
    /// Latency compensation subtracted from every event (frames).
    offset_frames: i64,
    /// How late the performer heard the song and its clicks ([`Self::heard_late`]), and what the
    /// transport clock is ahead of the playhead by until the take's first loop wrap.
    heard_late: i64,
    first_pass: i64,
    /// Notes held, in the order they were pressed (a release ends the notes the rack's note
    /// stage ends: `note_stage::release_reaches`).
    open: Vec<HeldNote>,
    /// Notes ended by their key-up, with their place in `notes`: a choke of one that comes later
    /// (its release still sounding, or an arpeggiator's Latch keeping it) is saved with it
    /// (`Note::choke`, review 6405732212).
    ended: Vec<(HeldNote, usize)>,
    /// Presses so far ([`HeldNote::order`]).
    presses: u32,
    pub notes: Vec<Note>,
    pub controllers: Vec<ControllerEvent>,
    pub late_events: u32,
    /// The sustain pedal of each MIDI channel as the instruments keep it (one per channel, ADR
    /// 0012): the source that pressed it, `None` while it is up.
    pedals: [Option<EventSource>; 16],
}

impl Take {
    #[allow(clippy::too_many_arguments, reason = "constructor mirrors the take's fields")]
    pub fn new(pattern: PatternId, channel: ChannelId, length_ticks: i64, origin_tick: i64, wrap: bool, tempo: TempoMap, rate: SampleRate, offset_ms: f32) -> Self {
        let offset_frames = (offset_ms as f64 * rate.as_f64() / 1000.0).round() as i64;
        Self {
            pattern,
            channel,
            length_ticks: length_ticks.max(1),
            origin_tick,
            wrap,
            tempo,
            rate,
            offset_frames,
            heard_late: 0,
            first_pass: 0,
            open: Vec::new(),
            ended: Vec::new(),
            presses: 0,
            notes: Vec::new(),
            controllers: Vec::new(),
            late_events: 0,
            pedals: [None; 16],
        }
    }

    /// The song this take is played to is heard `frames` late (its effects' latency): what is
    /// played goes that much earlier, to what it was played to. The recording started at project
    /// frame `frame`, transport clock `clock`.
    pub fn heard_late(&mut self, frames: i64, frame: i64, clock: i64) {
        self.heard_late = frames.max(0);
        self.first_pass = clock - frame;
    }

    /// Where the song was heard to be when `ev` was played: after a loop wrap the end of the
    /// pattern is still heard for a while. Before the take's start, its start.
    fn heard_at(&self, ev: &RecordedEvent) -> i64 {
        let at = ev.frame - self.heard_late;
        if at >= 0 || !self.wrap || ev.clock - ev.frame <= self.first_pass {
            return at.max(0);
        }
        at.rem_euclid(self.tempo.tick_to_frame(Tick(self.length_ticks), self.rate).max(1))
    }

    /// The tick a performed frame is saved at: on the sample-rounded timeline the schedule
    /// replays (`TempoMap::tick_at_frame`), so it replays on the frame it was played on.
    fn tick_of(&self, frame: i64) -> i64 {
        let t = self.tick_of_unwrapped(frame);
        if self.wrap { t.rem_euclid(self.length_ticks) } else { t.max(0) }
    }

    /// Feed what the engine recorded for this take (its events and what release messages did in
    /// the arpeggiator; a start and an end are the reader's). Returns true when it changed the
    /// take.
    pub fn read(&mut self, r: crate::Recorded) -> bool {
        match r {
            crate::Recorded::Event(ev) => self.push(ev),
            crate::Recorded::ArpRelease { clock, press, key_up, steps, took, kept } => self.arp_release(clock, press, key_up, steps, took, kept),
            crate::Recorded::Start { .. } | crate::Recorded::End { .. } => false,
        }
    }

    /// What an All Notes Off, a cancellation or a panic did in the arpeggiator to `press` at
    /// transport clock `clock`, as the engine told it, in time order with the events (reviews
    /// 6420564261 to 6426105508): its key let go (`key_up`: the press's note, still open, ends
    /// there: a cancellation a rack took a block before its echo, or before a note-off later in
    /// the block, ends it where the rack did), its steps ended (`steps`), the press taken from
    /// what would have kept it (`took`), and whether the press is still there after it (`kept`:
    /// the pedal kept it). The press's note (the one last pressed, ended) keeps an unlatch at
    /// `clock` (`Note::unlatch`; when the take wraps, not past the pattern's end) where the
    /// message changed something replay must repeat: steps ended, a press taken, or a key let go
    /// that the pedal kept (replay lets the key go before the pedal it heard on that tick): the
    /// steps enter their release if any did (else `Note::unlatch_spares_steps`), and the press
    /// stays when `kept` (`Note::unlatch_keeps`), else it leaves. A note keeps one: the first, or a later one that took the press from the
    /// latch. Whether any of it changed the take.
    pub fn arp_release(&mut self, clock: i64, press: rawdawg_dsp::processor::PressId, key_up: bool, steps: bool, took: bool, kept: bool) -> bool {
        let its = |n: &HeldNote| n.source == press.source && n.channel == press.channel & 15 && n.note_id == press.note_id && n.pitch == press.key;
        let mut changed = false;
        if key_up && let Some(i) = self.open.iter().position(its) {
            let n = self.open.remove(i);
            self.close(n, clock);
            changed = true;
        }
        if !(steps || took || (key_up && kept)) {
            return changed;
        }
        let Some((n, at)) = self.ended.iter().copied().filter(|(n, _)| its(n)).max_by_key(|(n, _)| n.order) else { return changed };
        self.unlatch(n, at, clock, kept, steps) || changed
    }

    /// The note of `n` (at `at` in `notes`) keeps an unlatch at transport clock `clock` (`keep`:
    /// the press stays; `steps`: steps of it ended), as [`Self::arp_release`] says.
    fn unlatch(&mut self, n: HeldNote, at: usize, clock: i64, keep: bool, steps: bool) -> bool {
        let after = (self.tick_of_unwrapped(n.frame + (clock - n.clock).max(0)) - self.tick_of_unwrapped(n.frame)).max(1);
        let fits = !self.wrap || self.tick_of(n.frame) + after <= self.length_ticks;
        let open = |note: &&mut Note| note.unlatch.is_none() || (note.unlatch_keeps && !keep);
        match self.notes.get_mut(at).filter(open) {
            Some(note) if fits => {
                note.unlatch = Some(Tick(after.max(note.duration_ticks.0)));
                note.unlatch_keeps = keep;
                note.unlatch_spares_steps = !steps;
                true
            }
            _ => false,
        }
    }

    /// Feed one applied event. Returns true when it changed the take.
    pub fn push(&mut self, ev: RecordedEvent) -> bool {
        let frame = self.heard_at(&ev);
        let e = ev.event;
        // mouse/preview auditions are not performances
        if matches!(e.source, EventSource::Mouse | EventSource::Preview) {
            return false;
        }
        match e.kind {
            EventKind::NoteOn { note_id, pitch, velocity } => {
                self.presses = self.presses.wrapping_add(1);
                self.open.push(HeldNote { order: self.presses, source: e.source, note_id, frame, clock: ev.clock, pitch, velocity, channel: e.channel & 15 });
                true
            }
            // a release or a choke ends the notes the rack ends, as it addresses them: the
            // earliest it reaches, or every one for a release of every note on a key. One the
            // rack takes for no note (a choke of another key under a note's id) ends none here
            // either, and the note lasts to its own key-up (review 6405504064)
            EventKind::NoteOff { note_id, pitch } | EventKind::NoteChoke { note_id, pitch } => {
                let choke = matches!(e.kind, EventKind::NoteChoke { .. });
                let reaches = |n: &HeldNote| n.source == e.source && n.channel == e.channel & 15 && crate::note_stage::release_reaches(note_id, pitch, n.note_id, n.pitch);
                let wildcard = rawdawg_types::events::releases_every_match(note_id, pitch);
                let mut ended = false;
                let mut i = 0;
                while i < self.open.len() {
                    if reaches(&self.open[i]) {
                        let n = self.open.remove(i);
                        self.end(n, ev.clock, choke);
                        ended = true;
                        if !wildcard {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                // a choke of a note whose key is up already cuts what still sounds of it, as the
                // rack passes it to a native instrument (by a note id of its own when no held
                // note took it; every note on its key, held or not): the note keeps it (review
                // 6405732212)
                if choke && ((!ended && note_id & rawdawg_types::events::PITCH_NOTE_ID == 0) || wildcard) {
                    let by = |n: &HeldNote| n.source == e.source && n.channel == e.channel & 15 && rawdawg_types::events::release_addresses(note_id, pitch, n.note_id, n.pitch);
                    return self.choke_ended(ev.clock, by) || ended;
                }
                ended
            }
            EventKind::AllNotesOff { source } => {
                let theirs = |n: &HeldNote| source.is_none_or(|src| src == n.source);
                // (what it did in the arpeggiator comes with the block, `Self::arp_release`)
                self.close_all(ev.clock, theirs);
                // the engine's cancellation lifts the pedals the source pressed in the instruments
                // too: the take keeps that lift as a pedal-up, or its pedal-down would hold the
                // notes played after it in replay (review 6164276117). A take records only live
                // sources: a cancellation of every source lifts all the pedals it saw pressed
                for ch in 0..16u8 {
                    if self.pedals[usize::from(ch)].is_some_and(|by| source.is_none_or(|s| s == by)) {
                        self.pedals[usize::from(ch)] = None;
                        self.controller(frame, ch, ControllerKind::Cc { cc: 64, value: 0.0 });
                    }
                }
                !self.open.is_empty()
            }
            // All Notes Off (CC 123) is a note off for each note this source holds on that MIDI
            // channel (MIDI 1.0): they end here, as the instrument ended them (a recorded pedal
            // holds them in playback as it held them live). The message itself is not kept: a
            // take replays with one source, so it would also end the notes another device played
            // on that channel, which it never addressed (review 6163609630)
            EventKind::Control { cc: 123, .. } => {
                let ch = e.channel & 15;
                let mine = |n: &HeldNote| n.source == e.source && n.channel == ch;
                // (in an arpeggiator it ends the steps of its sender's presses on the channel, and,
                // the pedal up, takes them from the latch: each note keeps what it did to its press,
                // `Self::arp_release`, not the message; reviews 6417011446 to 6420769437)
                self.close_all(ev.clock, mine)
            }
            // the sustain pedal, one per MIDI channel as the instruments keep it (ADR 0012; a
            // Reset All Controllers lifts it): kept as played, with who pressed it
            EventKind::Control { cc: cc @ (64 | 121), value } => {
                self.pedals[usize::from(e.channel.min(15))] = (cc == 64 && value >= 0.5).then_some(e.source);
                self.controller(frame, e.channel, ControllerKind::Cc { cc, value })
            }
            EventKind::Control { cc, value } => self.controller(frame, e.channel, ControllerKind::Cc { cc, value }),
            EventKind::PitchBend { value } => self.controller(frame, e.channel, ControllerKind::PitchBend { value }),
            EventKind::ChannelPressure { value } => self.controller(frame, e.channel, ControllerKind::ChannelPressure { value }),
            _ => false,
        }
    }

    fn controller(&mut self, frame: i64, channel: u8, kind: ControllerKind) -> bool {
        let tick = self.tick_of(frame);
        // a sustain pedal the live route also lifted on a channel selected before reaches the
        // take twice (every channel's live events are recorded): the pedal is a level, so the
        // value it already has at this tick changes nothing and is kept once. Only the latest
        // event that set the pedal counts: down, up, down within one tick keeps all three, and
        // a Reset All Controllers (CC 121) lifts it, so a press after one is kept
        if matches!(kind, ControllerKind::Cc { cc: 64, .. })
            && self
                .controllers
                .iter()
                .rev()
                .take_while(|c| c.tick.0 == tick)
                .find(|c| c.channel == channel.min(15) && matches!(c.kind, ControllerKind::Cc { cc: 64 | 121, .. }))
                .is_some_and(|c| c.kind == kind)
        {
            return false;
        }
        self.controllers.push(ControllerEvent { id: ControllerEventId::new(), tick: Tick(tick), channel: channel.min(15), kind });
        true
    }

    /// The held note `n` ends at transport clock `off_clock` (the playhead's frames jump back at
    /// a loop wrap; the clock does not): by its key-up, or (`choke`) by a choke, which the note
    /// keeps (at its end).
    fn end(&mut self, n: HeldNote, off_clock: i64, choke: bool) {
        let on_tick = self.tick_of(n.frame);
        let dur = self.duration(n.frame, off_clock - n.clock);
        if !choke {
            self.ended.push((n, self.notes.len()));
        }
        let note = Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: Some(n.order),
            choke: choke.then_some(Tick(dur)),
            id: NoteId::new(),
            tick: Tick(on_tick),
            duration_ticks: Tick(dur),
            pitch: n.pitch,
            velocity: kept_velocity(n.velocity),
            channel: n.channel.min(15),
        };
        self.notes.push(note);
    }

    /// The held note `n` ends at transport clock `off_clock` by its key-up.
    fn close(&mut self, n: HeldNote, off_clock: i64) {
        self.end(n, off_clock, false);
    }

    /// A choke at transport clock `clock` of the notes `which` selects among those ended by their
    /// key-up: each keeps it, after its end (within the pattern when the take wraps). Whether any
    /// did.
    fn choke_ended(&mut self, clock: i64, which: impl Fn(&HeldNote) -> bool) -> bool {
        let mut any = false;
        let mut i = 0;
        while i < self.ended.len() {
            let (n, at) = self.ended[i];
            if which(&n) {
                // (when the take wraps, a choke past the pattern's end, a later pass, cannot be
                // told: the note keeps none, and goes from the list)
                let after = (self.tick_of_unwrapped(n.frame + (clock - n.clock).max(0)) - self.tick_of_unwrapped(n.frame)).max(1);
                let fits = !self.wrap || self.tick_of(n.frame) + after <= self.length_ticks;
                if fits && let Some(note) = self.notes.get_mut(at) {
                    note.choke = Some(Tick(after.max(note.duration_ticks.0)));
                    any = true;
                }
                self.ended.swap_remove(i);
            } else {
                i += 1;
            }
        }
        any
    }

    /// Every held note `which` selects ends at `off_clock`, in the order they were pressed.
    /// Whether any did.
    fn close_all(&mut self, off_clock: i64, which: impl Fn(&HeldNote) -> bool) -> bool {
        let mut closed = false;
        let mut i = 0;
        while i < self.open.len() {
            if which(&self.open[i]) {
                let n = self.open.remove(i);
                self.close(n, off_clock);
                closed = true;
            } else {
                i += 1;
            }
        }
        closed
    }

    /// The length in ticks of a note that began at `on_frame` and lasted `held` frames of the
    /// transport clock.
    fn duration(&self, on_frame: i64, held: i64) -> i64 {
        let on_tick = self.tick_of(on_frame);
        let raw_dur = (self.tick_of_unwrapped(on_frame + held.max(0)) - self.tick_of_unwrapped(on_frame)).max(1);
        // a note reaching past the pattern end is truncated there (the loop retriggers it)
        if self.wrap { raw_dur.min(self.length_ticks - on_tick).max(1) } else { raw_dur }
    }

    fn tick_of_unwrapped(&self, frame: i64) -> i64 {
        self.tempo.tick_at_frame((frame - self.offset_frames).max(0), self.rate).0
    }

    /// Notes still held, as (tick, pitch) for display.
    pub fn open_notes(&self) -> Vec<(i64, u8)> {
        self.open.iter().map(|n| (self.tick_of(n.frame), n.pitch)).collect()
    }

    /// Close everything still open at transport clock `clock` (recording stopped; the
    /// clock the engine published with its last block, [`crate::EngineStatus::transport_clock`]).
    pub fn finish(&mut self, clock: i64) {
        self.close_all(clock, |_| true);
    }

    /// Song mode, once finished: make the take's ticks relative to the start of the clip that
    /// will hold it, and return that start. It is the bar where recording started, or the
    /// earlier bar of its earliest event (played after a loop wrap back before it): no event
    /// is moved. `bar` is the bar length in ticks.
    pub fn song_origin(&mut self, bar: i64) -> i64 {
        let bar = bar.max(1);
        let earliest = self.notes.iter().map(|n| n.tick.0).chain(self.controllers.iter().map(|c| c.tick.0)).min().unwrap_or(self.origin_tick);
        let origin = self.origin_tick.min(earliest.div_euclid(bar) * bar);
        for n in &mut self.notes {
            n.tick.0 -= origin;
        }
        for c in &mut self.controllers {
            c.tick.0 -= origin;
        }
        self.origin_tick = origin;
        origin
    }

    pub fn is_empty(&self) -> bool {
        self.notes.is_empty() && self.controllers.is_empty() && self.open.is_empty()
    }
}

/// The velocity a take keeps: the one played, whatever it is above 0 (a MIDI velocity of 1 is
/// 1/127). A note needs one above 0; one played without it gets the lowest MIDI has.
fn kept_velocity(played: f32) -> f32 {
    if played > 0.0 { played.min(1.0) } else { 1.0 / 127.0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawdawg_types::events::TimedEvent;
    use rawdawg_types::units::UsPerQuarter;

    fn take(wrap: bool, offset_ms: f32) -> Take {
        Take::new(PatternId::new(), ChannelId::new(), 3840, 0, wrap, TempoMap::constant(UsPerQuarter(500_000)), SampleRate(48_000), offset_ms)
    }
    fn on(frame: i64, id: u32, pitch: u8) -> RecordedEvent {
        RecordedEvent { frame, clock: frame, event: TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, id, pitch, 0.9) }
    }
    fn off(frame: i64, id: u32, pitch: u8) -> RecordedEvent {
        RecordedEvent { frame, clock: frame, event: TimedEvent::note_off(0, EventSource::MidiDevice(0), 0, id, pitch) }
    }

    #[test]
    fn frames_map_to_ticks_through_the_tempo_map_and_raw_timing_is_kept() {
        let mut t = take(false, 0.0);
        // 120 BPM: 24 000 frames per beat (960 ticks) → 25 frames per tick
        t.push(on(24_000 + 250, 1, 60));
        t.push(off(24_000 + 250 + 12_000, 1, 60));
        assert_eq!(t.notes.len(), 1);
        assert_eq!(t.notes[0].tick.0, 970, "off-grid timing preserved (not snapped)");
        assert_eq!(t.notes[0].duration_ticks.0, 480);
        assert_eq!(t.notes[0].pitch, 60);
    }

    #[test]
    fn a_take_played_to_a_song_heard_late_goes_where_it_was_heard() {
        // 1 000 frames (40 ticks) late, a one-bar pattern of 96 000 frames, three passes
        let mut t = take(true, 0.0);
        t.heard_late(1000, 0, 500);
        let play = |t: &mut Take, id: u32, clock: i64| {
            for (on, clock) in [(true, clock), (false, clock + 2500)] {
                let ev = if on { TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, id, 60, 0.9) } else { TimedEvent::note_off(0, EventSource::MidiDevice(0), 0, id, 60) };
                t.push(RecordedEvent { frame: clock.rem_euclid(96_000), clock: clock + 500, event: ev });
            }
        };
        // to beat 2; ahead of the first downbeat (nothing was before it); to the second pass's
        // downbeat; to the last sixteenth of the second pass, heard after the third began
        for (id, clock) in [(1, 25_000), (2, 750), (3, 97_000), (4, 192_000 - 100 + 1000)] {
            play(&mut t, id, clock);
        }
        assert_eq!(t.notes.iter().map(|n| n.tick.0).collect::<Vec<_>>(), [960, 0, 0, 3836]);
        assert_eq!(t.notes[..3].iter().map(|n| n.duration_ticks.0).collect::<Vec<_>>(), [100; 3], "as long as they were held");
        // a song take does not wrap: what came before its start goes to it
        let mut t = take(false, 0.0);
        t.heard_late(1000, 0, 0);
        t.push(on(400, 1, 60));
        t.push(on(25_000, 2, 62));
        t.finish(30_000);
        let mut ticks: Vec<_> = t.notes.iter().map(|n| n.tick.0).collect();
        ticks.sort();
        assert_eq!(ticks, [0, 960]);
    }

    #[test]
    fn a_take_keeps_every_midi_velocity_as_it_was_played() {
        for v in 1..=127u8 {
            let played = f32::from(v) / 127.0;
            let mut t = take(false, 0.0);
            t.push(RecordedEvent { frame: 0, clock: 0, event: TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 60, played) });
            t.push(off(2_500, 1, 60));
            assert_eq!(t.notes[0].velocity, played, "velocity {v}");
        }
        // what no note may hold (a project refuses it) becomes the nearest one it may
        assert_eq!([0.0, -1.0, f32::NAN, 1.5].map(kept_velocity), [1.0 / 127.0, 1.0 / 127.0, 1.0 / 127.0, 1.0]);
    }

    #[test]
    fn a_song_take_starts_at_its_start_bar_or_the_earlier_bar_of_its_earliest_event() {
        let song = |origin: i64| Take::new(PatternId::new(), ChannelId::new(), i64::MAX / 4, origin, false, TempoMap::constant(UsPerQuarter(500_000)), SampleRate(48_000), 0.0);
        // started in bar 3 (tick 7 680), played in bar 4: the clip starts at bar 3, as before
        let mut t = song(7680);
        t.push(on(25 * 12_000, 1, 60));
        t.push(off(25 * 12_480, 1, 60));
        assert_eq!(t.song_origin(3840), 7680);
        assert_eq!((t.notes[0].tick.0, t.notes[0].duration_ticks.0), (12_000 - 7680, 480));
        // a loop brought the playhead back to bar 2: nothing is clamped onto bar 3
        let mut t = song(7680);
        t.push(on(25 * 8_000, 1, 60));
        t.push(off(25 * 8_100, 1, 60));
        t.push(on(25 * 3_900, 2, 62));
        t.push(off(25 * 4_000, 2, 62));
        assert_eq!(t.song_origin(3840), 3840);
        let ticks: Vec<_> = t.notes.iter().map(|n| n.tick.0 + 3840).collect();
        assert_eq!(ticks, [8_000, 3_900], "each note where it sounded");
    }

    #[test]
    fn pattern_mode_wraps_at_the_loop_and_truncates_crossing_notes() {
        let mut t = take(true, 0.0);
        // one bar = 96 000 frames; a note starting in the second pass at beat 1 lands at tick 0..
        t.push(on(96_000 + 24_000, 1, 64));
        t.push(off(96_000 + 36_000, 1, 64));
        assert_eq!(t.notes[0].tick.0, 960);
        assert_eq!(t.notes[0].duration_ticks.0, 480);
        // a note crossing the loop end is cut at the end of the pattern
        t.push(on(90_000, 2, 67));
        t.push(off(100_000, 2, 67));
        assert_eq!(t.notes[1].tick.0, 3600);
        assert_eq!(t.notes[1].duration_ticks.0, 240);
    }

    #[test]
    fn a_note_held_across_the_loop_wrap_is_measured_on_the_transport_clock() {
        // the engine's frames are the playhead's: back to 0 at the wrap of a one-bar loop
        // (96 000 frames); its clock goes on. Measured on the frames, a note held across the
        // wrap came out one tick long, from a note-off or from the end of the take alike
        let ev = |frame: i64, clock: i64, event: TimedEvent| RecordedEvent { frame, clock, event };
        let src = EventSource::MidiDevice(0);
        let mut t = take(true, 0.0);
        t.push(ev(90_000, 90_000, TimedEvent::note_on(0, src, 0, 1, 60, 0.9)));
        t.push(ev(4_000, 100_000, TimedEvent::note_off(0, src, 0, 1, 60)));
        assert_eq!((t.notes[0].tick.0, t.notes[0].duration_ticks.0), (3600, 240), "cut at the pattern end, as a note reaching past it");
        // held for more than a whole pass: still cut at the pattern end (the playhead's frames
        // would have measured 24 000 frames)
        t.push(ev(24_000, 120_000, TimedEvent::note_on(0, src, 0, 2, 62, 0.9)));
        t.push(ev(48_000, 240_000, TimedEvent::note_off(0, src, 0, 2, 62)));
        assert_eq!((t.notes[1].tick.0, t.notes[1].duration_ticks.0), (960, 2880));
        // a take that ends just after a wrap (audio stopped or reopened) ends on the clock too
        t.push(ev(90_000, 300_000, TimedEvent::note_on(0, src, 0, 3, 64, 0.9)));
        t.finish(310_000);
        assert_eq!((t.notes[2].tick.0, t.notes[2].duration_ticks.0), (3600, 240));
        // a song take (no wrap) keeps the whole duration the clock measured
        let mut t = take(false, 0.0);
        t.push(ev(90_000, 90_000, TimedEvent::note_on(0, src, 0, 1, 60, 0.9)));
        t.push(ev(4_000, 100_000, TimedEvent::note_off(0, src, 0, 1, 60)));
        assert_eq!(t.notes[0].duration_ticks.0, 400);
    }

    #[test]
    fn offset_compensation_and_finish_close_open_notes() {
        let mut t = take(false, 10.0); // 10 ms = 480 frames earlier
        t.push(on(24_000 + 480, 1, 60));
        assert_eq!(t.open_notes(), vec![(960, 60)]);
        t.finish(24_000 + 480 + 2_400);
        assert_eq!(t.notes[0].tick.0, 960);
        assert_eq!(t.notes[0].duration_ticks.0, 96);
        assert!(t.open_notes().is_empty());
        // controllers are kept as raw events
        let mut t = take(false, 0.0);
        t.push(RecordedEvent { frame: 1_000, clock: 1_000, event: TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Control { cc: 1, value: 0.5 }) });
        t.push(RecordedEvent { frame: 2_000, clock: 2_000, event: TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::PitchBend { value: -0.25 }) });
        assert_eq!(t.controllers.len(), 2);
        assert_eq!(t.controllers[0].tick.0, 40);
        assert!(matches!(t.controllers[1].kind, ControllerKind::PitchBend { value } if (value + 0.25).abs() < 1e-6));
    }

    #[test]
    fn all_notes_off_ends_the_notes_its_source_holds_on_its_channel() {
        // MIDI 1.0: All Notes Off (CC 123) is a note off for every note on its channel. The take
        // kept them open until the keys came up, longer than they sounded. A device holds notes on
        // channels 0 and 1, another device one on channel 0; CC 123 from the first on channel 0
        // ends only its note there. The message is not kept (a take replays with one source: it
        // would end the other device's note too, review 6163609630)
        let mut t = take(false, 0.0);
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let ev = |frame: i64, event: TimedEvent| RecordedEvent { frame, clock: frame, event };
        t.push(ev(0, TimedEvent::note_on(0, a, 0, 1, 60, 0.9)));
        t.push(ev(0, TimedEvent::note_on(0, a, 1, 2, 64, 0.9)));
        t.push(ev(0, TimedEvent::note_on(0, b, 0, 3, 67, 0.9)));
        t.push(ev(2_400, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 })));
        assert_eq!(t.notes.iter().map(|n| (n.pitch, n.duration_ticks.0)).collect::<Vec<_>>(), vec![(60, 96)]);
        let mut open: Vec<_> = t.open_notes().into_iter().map(|(_, p)| p).collect();
        open.sort();
        assert_eq!(open, vec![64, 67]);
        assert!(t.controllers.is_empty(), "not kept: {:?}", t.controllers);
        // the key coming up later changes nothing
        assert!(!t.push(ev(4_800, TimedEvent::note_off(0, a, 0, 1, 60))));
        assert_eq!(t.notes.len(), 1);
    }

    #[test]
    fn an_all_notes_off_or_a_panic_is_kept_as_the_arpeggiator_did_it() {
        // reviews 6418551113 to 6420564261: a note held at an All Notes Off or a panic ends there;
        // its note keeps what the message did to its press in the arpeggiator, as the engine
        // told it with the block (after the message; or before its echo, a cancellation one rack
        // took while another was full, review 6420769437: the open note keeps it for its end):
        // nothing told, nothing kept (an arpeggiator off, or no step of it sounding); the press
        // taken, an unlatch; the press kept by the pedal, its steps ended, an unlatch that keeps
        // the press
        use rawdawg_dsp::processor::PressId;
        let a = EventSource::MidiDevice(0);
        let cc = |cc: u8, value: f32| TimedEvent::new(0, a, 0, EventKind::Control { cc, value });
        let panic = TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None });
        let ev = |frame: i64, event: TimedEvent| RecordedEvent { frame, clock: frame, event };
        let c4 = PressId { source: a, channel: 0, note_id: 1, key: 60 };
        for (action, told, kept) in
            [(cc(123, 0.0), None, None), (cc(123, 0.0), Some(true), Some(false)), (cc(123, 0.0), Some(false), Some(true)), (panic, None, None), (panic, Some(true), Some(false))]
        {
            for told_first in [false, true] {
                let mut t = take(false, 0.0);
                t.push(ev(0, TimedEvent::note_on(0, a, 0, 1, 60, 0.9)));
                // (the held key let go; taken from Latch, or kept by the pedal, its steps ended)
                let tell = |t: &mut Take, clock, took: bool| t.arp_release(clock, c4, true, true, took, !took);
                if told_first && let Some(took) = told {
                    tell(&mut t, 2_300, took);
                }
                t.push(ev(2_400, action));
                if !told_first && let Some(took) = told {
                    tell(&mut t, 2_400, took);
                }
                // (a key let go before the echo: its note ends there, at 2300)
                let end = if told_first && told.is_some() { 92 } else { 96 };
                let n = &t.notes[0];
                assert_eq!((t.notes.len(), n.duration_ticks.0), (1, end), "{action:?}, told {told:?}, first {told_first}: the note ends there");
                assert_eq!(n.unlatch.map(|u| (u, n.unlatch_keeps)), kept.map(|k| (Tick(end), k)), "{action:?}, told {told:?}, first {told_first}");
            }
        }
    }

    #[test]
    fn an_all_notes_off_reaches_the_presses_the_arpeggiator_released() {
        // reviews 6419341296 to 6420769437: C4 twice (ids 1 and 2), E4 and D4 by one device, G4
        // by another, each let go before the device's All Notes Off. The engine tells what the
        // message did: it ended the steps of the first C4 and of D4 (the second C4 owned no step),
        // and of a press from before the take. The take reaches the first C4 and D4 only
        use rawdawg_dsp::processor::PressId;
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let mut t = take(false, 0.0);
        let plain = |frame: i64, event: TimedEvent| RecordedEvent { frame, clock: frame, event };
        for (frame, src, id, pitch) in [(0, a, 1, 60), (1_200, a, 2, 60), (2_400, a, 3, 64), (3_000, b, 4, 67), (6_000, a, 5, 62)] {
            t.push(plain(frame, TimedEvent::note_on(0, src, 0, id, pitch, 0.9)));
            t.push(plain(frame + 600, TimedEvent::note_off(0, src, 0, id, pitch)));
        }
        let press = |source, note_id, key| PressId { source, channel: 0, note_id, key };
        t.push(plain(7_200, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 })));
        for (src, id, pitch) in [(a, 1, 60), (a, 5, 62), (a, 99, 70)] {
            t.arp_release(7_200, press(src, id, pitch), false, true, false, false);
        }
        let unlatched: Vec<_> = t.notes.iter().map(|n| (n.tick.0, n.pitch, n.unlatch.is_some())).collect();
        assert_eq!(unlatched, [(0, 60, true), (48, 60, false), (96, 64, false), (120, 67, false), (240, 62, true)]);
    }

    #[test]
    fn a_note_keeps_the_first_unlatch_or_a_later_one_taking_its_press() {
        // review 6418551113's adversarial pass: the pedal down. A note from 0 to 1200 frames; two
        // All Notes Off under the pedal (at 2400 and 3600) end its steps and keep its press: the
        // note keeps the first; its device's cancellation at 4800 then takes the press: the note
        // keeps that one in its place, the press leaving there
        use rawdawg_dsp::processor::PressId;
        let a = EventSource::MidiDevice(0);
        let ev = |frame: i64, event: TimedEvent| RecordedEvent { frame, clock: frame, event };
        let cc = |cc: u8, value: f32| TimedEvent::new(0, a, 0, EventKind::Control { cc, value });
        let c4 = PressId { source: a, channel: 0, note_id: 1, key: 60 };
        let mut t = take(false, 0.0);
        t.push(ev(0, cc(64, 1.0)));
        t.push(ev(0, TimedEvent::note_on(0, a, 0, 1, 60, 0.9)));
        t.push(ev(1_200, TimedEvent::note_off(0, a, 0, 1, 60)));
        let unlatch = |t: &Take| t.notes[0].unlatch.map(|u| (u.0, t.notes[0].unlatch_keeps));
        t.push(ev(2_400, cc(123, 0.0)));
        t.arp_release(2_400, c4, false, true, false, true);
        assert_eq!(unlatch(&t), Some((96, true)), "the first All Notes Off under the pedal");
        t.push(ev(3_600, cc(123, 0.0)));
        t.arp_release(3_600, c4, false, true, false, true);
        assert_eq!(unlatch(&t), Some((96, true)), "a second changes nothing");
        t.push(ev(4_800, TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) })));
        t.arp_release(4_800, c4, false, true, true, false);
        assert_eq!(unlatch(&t), Some((192, false)), "the cancellation takes the press");
        t.push(ev(6_000, TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })));
        t.arp_release(6_000, c4, false, true, true, false);
        assert_eq!(unlatch(&t), Some((192, false)), "and nothing comes after that");
    }

    #[test]
    fn a_sustain_pedal_level_repeated_at_one_tick_is_kept_once() {
        // independent review of 6163609630: the live route lifts a pedal on the channel it went
        // down on and on the selected one; the recorder sees both and kept two pedal-ups
        let mut t = take(false, 0.0);
        let src = EventSource::MidiDevice(0);
        let cc = |cc, value| TimedEvent::new(0, src, 0, EventKind::Control { cc, value });
        let ev = |frame: i64, event: TimedEvent| RecordedEvent { frame, clock: frame, event };
        t.push(ev(1_000, cc(64, 1.0)));
        t.push(ev(2_000, cc(64, 0.0)));
        assert!(!t.push(ev(2_000, cc(64, 0.0))), "the same level at the same tick: once");
        t.push(ev(2_000, cc(1, 0.5)));
        t.push(ev(2_000, cc(1, 0.5)));
        t.push(ev(3_000, cc(64, 0.0)));
        // down, up, down within one tick: every change kept, the pedal ends down
        t.push(ev(4_000, cc(64, 1.0)));
        t.push(ev(4_001, cc(64, 0.0)));
        t.push(ev(4_002, cc(64, 1.0)));
        // down, Reset All Controllers (which lifts it), down within one tick (review
        // 6163823108): the press after the reset is kept, the pedal ends down
        t.push(ev(5_000, cc(64, 1.0)));
        t.push(ev(5_001, cc(121, 0.0)));
        t.push(ev(5_002, cc(64, 1.0)));
        let kept: Vec<_> = t.controllers.iter().map(|c| (c.tick.0, c.kind)).collect();
        let k = |cc, value| ControllerKind::Cc { cc, value };
        assert_eq!(
            kept,
            vec![
                (40, k(64, 1.0)),
                (80, k(64, 0.0)),
                (80, k(1, 0.5)),
                (80, k(1, 0.5)),
                (120, k(64, 0.0)),
                (160, k(64, 1.0)),
                (160, k(64, 0.0)),
                (160, k(64, 1.0)),
                (200, k(64, 1.0)),
                (200, k(121, 0.0)),
                (200, k(64, 1.0))
            ],
            "other controllers and later pedals as played"
        );
    }

    #[test]
    fn the_take_keeps_the_pedal_as_played_and_a_cancellation_lifts_the_pedal_its_device_pressed() {
        // ADR 0012: one pedal per MIDI channel, whoever presses it, live and in replay, so the
        // take keeps the pedal as played. The engine's cancellation of a device lifts the
        // pedal it pressed (review 6164276117); a pedal another device pressed after it, or on
        // another channel, stays (review 6164383209)
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let ev = |frame: i64, event: TimedEvent| RecordedEvent { frame, clock: frame, event };
        let cc = |src, ch, cc, value| TimedEvent::new(0, src, ch, EventKind::Control { cc, value });
        let cancel = |src| TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) });
        let k = |cc, value| ControllerKind::Cc { cc, value };
        let mut t = take(false, 0.0);
        t.push(ev(0, cc(b, 0, 64, 1.0)));
        t.push(ev(1_000, cc(a, 0, 64, 1.0)));
        t.push(ev(2_000, TimedEvent::note_on(0, a, 0, 1, 60, 0.9)));
        t.push(ev(3_000, TimedEvent::note_off(0, a, 0, 1, 60)));
        // B is cancelled: A pressed the pedal last, it stays down
        t.push(ev(4_000, cancel(b)));
        t.push(ev(5_000, cc(b, 1, 64, 1.0)));
        // A is cancelled: its pedal on channel 0 lifts, B's on channel 1 stays
        t.push(ev(6_000, cancel(a)));
        // a pedal already lifted is not lifted again
        t.push(ev(7_000, cc(b, 1, 121, 0.0)));
        t.push(ev(8_000, cancel(b)));
        t.finish(10_000);
        assert_eq!(t.notes.iter().map(|n| (n.tick.0, n.duration_ticks.0)).collect::<Vec<_>>(), vec![(80, 40)], "the note as played");
        assert_eq!(
            t.controllers.iter().map(|c| (c.tick.0, c.channel, c.kind)).collect::<Vec<_>>(),
            vec![(0, 0, k(64, 1.0)), (40, 0, k(64, 1.0)), (200, 1, k(64, 1.0)), (240, 0, k(64, 0.0)), (280, 1, k(121, 0.0))],
        );
    }

    /// A note as (start frame, pitch, end frame).
    type Span = (i64, u8, i64);

    /// The notes a take keeps of `played` (frame, event) and the ends the rack's note stage
    /// gives the same performance, by start.
    fn take_and_rack(played: &[(i64, TimedEvent)]) -> (Vec<Span>, Vec<Span>) {
        let mut t = take(false, 0.0);
        for &(frame, event) in played {
            t.push(RecordedEvent { frame, clock: frame, event });
        }
        t.finish(48_000);
        let mut took: Vec<Span> = t.notes.iter().map(|n| (n.tick.0 * 25, n.pitch, (n.tick.0 + n.duration_ticks.0) * 25)).collect();
        took.sort_by_key(|n| (n.0, n.1));
        let mut stage = crate::note_stage::NoteStage::new();
        let input: Vec<TimedEvent> = played.iter().map(|&(f, e)| TimedEvent { frame: f as u32, ..e }).collect();
        let mut out = Vec::with_capacity(crate::note_stage::NoteStage::delivery_bound(input.len()));
        stage.run_into(&input, true, &mut out);
        let mut starts: Vec<(u32, i64, u8)> = Vec::new();
        let mut played_out = Vec::new();
        for e in &out {
            match e.kind {
                EventKind::NoteOn { note_id, pitch, .. } => starts.push((note_id, i64::from(e.frame), pitch)),
                EventKind::NoteOff { note_id, pitch } | EventKind::NoteChoke { note_id, pitch } => {
                    if let Some(i) = starts.iter().position(|s| s.0 == note_id && s.2 == pitch) {
                        let s = starts.remove(i);
                        played_out.push((s.1, s.2, i64::from(e.frame)));
                    }
                }
                _ => {}
            }
        }
        played_out.extend(starts.iter().map(|s| (s.1, s.2, 48_000)));
        played_out.sort_by_key(|n| (n.0, n.1));
        (took, played_out)
    }

    #[test]
    fn a_take_ends_its_notes_where_the_rack_ends_them() {
        // review 6405504064 (4): a choke of D4 under C4's id ends nothing, C4 lasts to its key-up;
        // a choke of every note on C4 ends both presses there; a repeated MIDI key keeps both
        // presses, and its key-up ends the earliest
        let src = EventSource::MidiDevice(0);
        let at = |f: i64, kind: EventKind| (f, TimedEvent::new(0, src, 0, kind));
        let on = |f: i64, id: u32, pitch: u8| (f, TimedEvent::note_on(0, src, 0, id, pitch, 0.9));
        let off = |f: i64, id: u32, pitch: u8| (f, TimedEvent::note_off(0, src, 0, id, pitch));
        let wrong_key = [on(0, 42, 60), at(1000, EventKind::NoteChoke { note_id: 42, pitch: 62 }), off(5000, 42, 60)];
        let any = rawdawg_types::events::any_note_id(60);
        let wildcard =
            [on(0, 1, 60), on(100, 2, 60), on(200, 3, 62), at(1000, EventKind::NoteChoke { note_id: any, pitch: 60 }), off(5000, 1, 60), off(5000, 2, 60), off(5000, 3, 62)];
        let pid = rawdawg_types::events::pitch_note_id(60);
        let repeated = [on(0, pid, 60), on(100, pid, 60), off(1000, pid, 60), off(5000, pid, 60)];
        for (name, played, want) in [
            ("wrong key", &wrong_key[..], vec![(0, 60, 5000)]),
            ("wildcard", &wildcard[..], vec![(0, 60, 1000), (100, 60, 1000), (200, 62, 5000)]),
            ("repeated", &repeated[..], vec![(0, 60, 1000), (100, 60, 5000)]),
        ] {
            let (took, rack) = take_and_rack(played);
            assert_eq!(rack, want, "{name}: the rack");
            assert_eq!(took, want, "{name}: the take");
        }
    }

    #[test]
    fn a_choke_is_saved_with_the_notes_it_cut() {
        // the adversarial pass on review 6405732212: a choke of every note on C4 ends the held C4
        // (id 1) and cuts the released one (id 2) too, as a native instrument does
        let src = EventSource::MidiDevice(0);
        let any = rawdawg_types::events::any_note_id(60);
        let choke = |frame: i64, note_id: u32| RecordedEvent { frame, clock: frame, event: TimedEvent::new(0, src, 0, EventKind::NoteChoke { note_id, pitch: 60 }) };
        let mut t = take(false, 0.0);
        t.push(on(0, 2, 60));
        t.push(off(1000, 2, 60));
        t.push(on(2000, 1, 60));
        t.push(choke(5000, any));
        t.finish(48_000);
        let mut notes: Vec<(i64, i64, Option<i64>)> = t.notes.iter().map(|n| (n.tick.0, n.duration_ticks.0, n.choke.map(|c| c.0))).collect();
        notes.sort();
        assert_eq!(notes, [(0, 40, Some(200)), (80, 120, Some(120))]);
        // a take that wraps cannot tell a choke on a later pass: the note keeps none
        let mut t = take(true, 0.0);
        t.push(on(0, 3, 60));
        t.push(off(1000, 3, 60));
        t.push(choke(100_000, 3));
        assert_eq!(t.notes[0].choke, None);
        // within the pass it is kept
        let mut t = take(true, 0.0);
        t.push(on(0, 3, 60));
        t.push(off(1000, 3, 60));
        t.push(choke(5000, 3));
        assert_eq!(t.notes[0].choke, Some(Tick(200)));
    }
}
