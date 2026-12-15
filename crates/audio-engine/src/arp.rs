//! The channel note stage (CORE-09, ADR 0018): every rack channel's events reach its instrument
//! through it, with or without an arpeggiator. It owns note admission and releases: one ledger
//! of keys, each forwarded (the instrument got its attack and the stage owes its one release) or
//! taken (the arpeggiator holds it). It sends an attack only with its release owned, every
//! release it owes exactly once, and no release of an attack the instrument did not get
//! (`docs/plans/arpeggiator.md`, "The channel note stage", invariants N1–N6).
//!
//! Arpeggiation is a transformation inside it: while on, the stage holds the keys played on its
//! channel and sends the instrument notes of its own, one step at a time: on the song's grid
//! while the transport plays, on a free clock at the tempo at the playhead while it is stopped.
//! While off (or with no arpeggiator), it passes the events on as they come. The behaviour is
//! specified in the plan's "Behaviour"; its numbered invariants are what the tests check.
//!
//! Time inside the stage is its own clock: frames it has processed since it was built, carried
//! across plan swaps ([`Arp::migrate_from`](Processor::migrate_from)). Gates and the free clock
//! are measured on it, so a loop wrap or a seek never shortens a note. Grid lines are project
//! ticks, converted to frames once through the tempo map, so the output does not depend on the
//! block size.
//!
//! Real-time: [`Arp::run`] allocates nothing, takes no lock and does bounded work; its buffers
//! are sized by [`Arp::prepare_for`] off the audio thread.

use rawdawg_dsp::processor::{PrepareError, PrepareSpec, ProcessContext, Processor};
use rawdawg_transport::TempoMap;
pub use rawdawg_types::arp::*;
use rawdawg_types::events::{EventKind, EventSource, PITCH_NOTE_ID, TimedEvent, WRITTEN_NOTE_ID, sort_delivery_with};
use rawdawg_types::params::{ParamDescriptor, ParamId};
use rawdawg_types::units::{PPQ, SampleRate, Tick};

/// The channel's admission limit: keys the stage holds at once (every source and MIDI channel
/// together). An attack beyond it is refused and counted, and its key-up dropped.
pub const LEDGER_KEYS: usize = 512;
/// Distinct pitches the arpeggiator plays; a press of one more while on is refused and counted.
pub const MAX_KEYS: usize = 32;
/// Notes of its own a stage has sounding at once (their note-offs pending); a further one ends
/// the earliest first.
pub const MAX_PENDING: usize = 128;
/// Frames of one block at which the arpeggiator's timing may change (On or Off, or the Rate): a
/// change at a further frame waits for the next block (counted). Each such frame adds at most one
/// grid step (a Rate change re-aligns the grid) or one chord start; the envelope within which the
/// stage's output does not depend on the block partition.
pub const SWITCHES_PER_BLOCK: usize = 16;
/// Input events a stage built through [`Processor::prepare`] is sized for (the engine's default
/// event stage per channel and block).
pub const DEFAULT_INPUT_CAPACITY: usize = 4096;
/// The shortest step: 1/32T at the fastest tempo (400 BPM, 150 000 µs a quarter), in seconds.
const MIN_STEP_SECONDS: f64 = Rate::MIN_TICKS as f64 / PPQ as f64 * 0.15;
/// The stage's own note ids stay below this: in a hosted plugin's 24-bit note-id space
/// (`host_note_id`) they never meet a written-out note's, which keeps its mark in bit 23, nor a
/// scheduled key's or written note's, whose ids start here (review 6318754212).
const GENERATED_ID_LIMIT: u32 = rawdawg_types::events::SCHEDULED_NOTE_ID_BASE;

/// Parse and validate a stored state (`Instance.state`); missing fields take their defaults.
pub fn parse_settings(bytes: &[u8]) -> Result<ArpSettings, String> {
    let s: ArpSettings = serde_json::from_slice(bytes).map_err(|e| format!("arpeggiator state: {e}"))?;
    s.validate()?;
    Ok(s)
}

/// Where the transport is during one block, as the engine plays it (`Engine::block_map`): the
/// block's first span of the song from `first_start` for `first_len` frames, then (after a loop
/// wrap inside the block) spans of `loop_len` frames from `loop_start`. A block the transport
/// does not play has no span; its playhead is `first_start`.
#[derive(Clone, Copy, Debug)]
pub struct StepClock<'a> {
    pub frames: u32,
    pub playing: bool,
    pub first_start: i64,
    pub first_len: u32,
    pub loop_start: i64,
    pub loop_len: u32,
    /// The tempo map of the mode playing (Pattern mode: the pattern tempo).
    pub tempo: &'a TempoMap,
    pub rate: SampleRate,
}

impl<'a> StepClock<'a> {
    /// A block the transport does not play, with the playhead at `position`.
    pub fn stopped(frames: u32, position: i64, tempo: &'a TempoMap, rate: SampleRate) -> Self {
        Self { frames, playing: false, first_start: position, first_len: 0, loop_start: 0, loop_len: 0, tempo, rate }
    }

    /// A block the transport plays straight through from `start`.
    pub fn playing(frames: u32, start: i64, tempo: &'a TempoMap, rate: SampleRate) -> Self {
        Self { frames, playing: true, first_start: start, first_len: frames, loop_start: 0, loop_len: 0, tempo, rate }
    }

    fn span_at(&self, offset: u32) -> Option<Span> {
        if !self.playing || offset >= self.frames {
            return None;
        }
        if offset < self.first_len || self.loop_len == 0 {
            let end = if self.loop_len == 0 { self.frames } else { self.first_len };
            return Some(Span { start: 0, end, proj: self.first_start, index: 0 });
        }
        let j = (offset - self.first_len) / self.loop_len;
        let start = self.first_len + j * self.loop_len;
        Some(Span { start, end: (start + self.loop_len).min(self.frames), proj: self.loop_start, index: u64::from(j) + 1 })
    }

    /// The project frame the playhead is on at `offset` (`None` while stopped).
    fn project_frame(&self, offset: u32) -> Option<i64> {
        self.span_at(offset).map(|s| s.proj + i64::from(offset - s.start))
    }

    /// Frames per tick at the playhead (the free clock's tempo).
    fn frames_per_tick(&self) -> f64 {
        let tick = self.tempo.tick_at_frame(self.first_start.max(0), self.rate);
        let us = f64::from(self.tempo.tempo_at(tick).0);
        us / PPQ as f64 / 1_000_000.0 * self.rate.as_f64()
    }
}

#[derive(Clone, Copy, Debug)]
struct Span {
    start: u32,
    end: u32,
    proj: i64,
    index: u64,
}

/// A key in the ledger.
#[derive(Clone, Copy, Debug)]
struct Press {
    source: EventSource,
    note_id: u32,
    pitch: u8,
    channel: u8,
    velocity: f32,
    /// The key is down (else the pedal or Latch keeps it).
    held: bool,
    /// Its attack went to the instrument (pressed while off) and the stage owes its one release:
    /// at its key-up, or when the stage gives the key up. False once that release is sent.
    forwarded: bool,
    /// A step Arpeggiate wrote out: always forwarded, never one of the arpeggiator's keys (it
    /// plays as it is, on or off), and its release owed here as any other's (review 6355865288).
    written: bool,
    order: u64,
}

/// Whether an event of `source` with `note_id` is a step Arpeggiate wrote out (the schedule's).
fn is_written(source: EventSource, note_id: u32) -> bool {
    source == EventSource::Transport && note_id & WRITTEN_NOTE_ID != 0 && note_id & PITCH_NOTE_ID == 0
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    at: i64,
    source: EventSource,
    channel: u8,
    note_id: u32,
    pitch: u8,
}

/// The free clock: step `n` of the chord sounds at `anchor + round(n · step_frames)`.
#[derive(Clone, Copy, Debug)]
struct Free {
    anchor: i64,
    n: u64,
    step_frames: f64,
}

/// Grid lines of the run `run` before the stage clock `due` belong to a chord's first step.
#[derive(Clone, Copy, Debug)]
struct Skip {
    due: i64,
    run: u64,
}

#[derive(Clone, Copy, Debug)]
struct GridLine {
    offset: u32,
    tick: i64,
    run: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct Position {
    last: Option<u8>,
    descending: bool,
    /// As played: (octave, first press order) of the last step.
    last_played: Option<(u8, u64)>,
    chord_octave: u8,
}

/// One channel's note stage (with its arpeggiator).
pub struct Arp {
    settings: ArpSettings,
    /// Settings to take on at the start of the next block, as if their parameters changed there.
    queued: Option<ArpSettings>,
    /// The release ledger: every key held or kept, dense, at most [`LEDGER_KEYS`] (preallocated).
    keys: Vec<Press>,
    /// Of the keys, how many are written-out steps (the rest are the arpeggiator's pool).
    n_written: usize,
    order: u64,
    /// The sustain pedal per MIDI channel: who pressed it, while down.
    pedal: [Option<EventSource>; 16],
    pending: [Option<Pending>; MAX_PENDING],
    n_pending: usize,
    pos: Position,
    rng: u64,
    chords: u64,
    next_id: u32,
    now: i64,
    last_step: Option<i64>,
    free: Option<Free>,
    skip: Option<Skip>,
    /// The search for the next grid line: searched from, and what it found.
    grid: Option<(u32, Option<GridLine>)>,
    run_base: u64,
    last_run: u64,
    last_proj_end: Option<i64>,
    was_playing: bool,
    frames_per_tick: f64,
    chord_start_now: bool,
    steps_this_block: u32,
    max_steps_per_block: u32,
    /// Frames of this block at which On, Off or the Rate changed ([`SWITCHES_PER_BLOCK`]), and the
    /// last of them: changes at one frame settle the pedals, start a chord and re-align the grid
    /// once.
    switches_this_block: usize,
    last_switch_frame: Option<u32>,
    /// The output of [`Self::run`] (a stage run by the engine borrows the engine's, shared by
    /// every channel: [`Self::run_into`]).
    out: Vec<TimedEvent>,
    scratch: Vec<TimedEvent>,
    dropped_keys: u64,
    dropped_steps: u64,
    overflows: u64,
    /// Of the above, how many were already reported ([`Arp::take_unreported`]).
    reported: (u64, u64, u64),
    /// Notes of its own the stage has sent (Arpeggiate tells an arpeggiator that played nothing).
    generated: u64,
    /// The instrument's sustain pedal per MIDI channel, as the stage last passed or sent it (who
    /// pressed it, while down). Settled once per frame: up while on, the player's while off.
    inst_pedal: [Option<EventSource>; 16],
    /// Settle the pedals (and step a chord started before the loop) at the next frame looked at.
    settle_now: bool,
    /// The instrument takes All Notes Off (CC 123) as its sender's release, all together
    /// (`Processor::takes_sender_all_notes_off`: the native instruments): passed, not expanded.
    sender_all_notes_off: bool,
    /// The keys a group of releases gives up, by press (preallocated, [`LEDGER_KEYS`]).
    group: Vec<(u64, u16)>,
}

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// The most grid steps one block of `max_frames` can hold at `sample_rate` (the shortest rate at
/// the fastest tempo, and a chord start on each side).
fn max_steps(max_frames: usize, sample_rate: f64) -> u32 {
    let min_step = (MIN_STEP_SECONDS * sample_rate).floor().max(1.0);
    (max_frames as f64 / min_step).ceil() as u32 + 2
}

impl Arp {
    /// A stage with these settings and no buffers: call [`Self::prepare_ledger`] or
    /// [`Self::prepare_for`] before running it.
    pub fn new(settings: ArpSettings) -> Self {
        Self {
            settings,
            queued: None,
            keys: Vec::new(),
            n_written: 0,
            order: 0,
            pedal: [None; 16],
            pending: [None; MAX_PENDING],
            n_pending: 0,
            pos: Position::default(),
            rng: 1,
            chords: 0,
            next_id: 1,
            now: 0,
            last_step: None,
            free: None,
            skip: None,
            grid: None,
            run_base: 0,
            last_run: 0,
            last_proj_end: None,
            was_playing: false,
            frames_per_tick: 0.0,
            chord_start_now: false,
            steps_this_block: 0,
            max_steps_per_block: 0,
            switches_this_block: 0,
            last_switch_frame: None,
            out: Vec::new(),
            scratch: Vec::new(),
            dropped_keys: 0,
            dropped_steps: 0,
            overflows: 0,
            reported: (0, 0, 0),
            generated: 0,
            inst_pedal: [None; 16],
            settle_now: false,
            sender_all_notes_off: false,
            group: Vec::new(),
        }
    }

    /// What the instrument this stage feeds takes: `true` when it releases a sender's notes on a
    /// MIDI channel together at its All Notes Off (`Processor::takes_sender_all_notes_off`). The
    /// engine sets it before each block, from the instrument that block plays (RT-safe).
    pub fn set_sender_all_notes_off(&mut self, takes: bool) {
        self.sender_all_notes_off = takes;
    }

    /// The most events [`Self::run`] sends in one block, for a channel whose event stage holds
    /// `input_capacity`, blocks up to `max_frames` and this sample rate (the plan's "output
    /// budget"): each input event once; two more for each note-on (the release the stage owes
    /// when it gives the key up, or while on the chord-start note it starts and that note's
    /// note-off); a release for each key and note of its own carried in; each grid step's notes
    /// and their note-offs; a lift for each pedal carried in down (a cancellation lifts its
    /// source's); and each change of timing's pedal events and chord start or extra step. Within
    /// [`SWITCHES_PER_BLOCK`] changes of timing a block nothing is refused for room.
    pub fn delivery_bound(input_capacity: usize, max_frames: usize, sample_rate: f64) -> usize {
        3 * input_capacity + LEDGER_KEYS + MAX_PENDING + 16 + 2 * MAX_KEYS * max_steps(max_frames, sample_rate) as usize + SWITCHES_PER_BLOCK * (16 + 2 * MAX_KEYS)
    }

    /// Give the stage its ledger and step bound for blocks up to `max_frames` at this sample
    /// rate (non-RT: allocates). Enough for [`Self::run_into`], which writes into buffers the
    /// caller lends.
    pub fn prepare_ledger(&mut self, max_frames: usize, sample_rate: f64) {
        // the grid's own steps, and one more for each change of timing a block takes
        self.max_steps_per_block = max_steps(max_frames, sample_rate) + SWITCHES_PER_BLOCK as u32;
        if self.keys.capacity() < LEDGER_KEYS {
            self.keys = Vec::with_capacity(LEDGER_KEYS);
        }
        if self.group.capacity() < LEDGER_KEYS {
            self.group = Vec::with_capacity(LEDGER_KEYS);
        }
    }

    /// [`Self::prepare_ledger`] and buffers of its own for [`Self::run`], sized for
    /// `input_capacity` events a block ([`Self::delivery_bound`]) (non-RT: allocates).
    pub fn prepare_for(&mut self, input_capacity: usize, max_frames: usize, sample_rate: f64) {
        self.prepare_ledger(max_frames, sample_rate);
        let capacity = Self::delivery_bound(input_capacity, max_frames, sample_rate);
        self.out = Vec::with_capacity(capacity);
        self.scratch = Vec::with_capacity(capacity);
    }

    pub fn settings(&self) -> ArpSettings {
        self.settings
    }

    /// Change the settings outright (non-RT, for an instance that plays nothing: a mirror or a
    /// stage being built).
    pub fn set_settings(&mut self, settings: ArpSettings) {
        self.settings = settings;
    }

    /// Take on `settings` at the start of the next block, as if each changed parameter changed
    /// there (switching on or off ends and starts notes as a parameter change does).
    pub fn queue_settings(&mut self, settings: ArpSettings) {
        self.queued = Some(settings);
    }

    /// Key presses refused: beyond the ledger ([`LEDGER_KEYS`]) or, while on, beyond
    /// [`MAX_KEYS`] distinct pitches.
    pub fn dropped_keys(&self) -> u64 {
        self.dropped_keys
    }

    /// Grid steps not played because a block held more than the prepared bound (very short loops).
    pub fn dropped_steps(&self) -> u64 {
        self.dropped_steps
    }

    /// Switches put off to the next block (past [`SWITCHES_PER_BLOCK`]), and anything the output
    /// had no room for (zero while the bound holds).
    pub fn overflows(&self) -> u64 {
        self.overflows
    }

    /// Dropped keys, dropped steps and overflows since the last call (for the engine's status).
    pub fn take_unreported(&mut self) -> (u64, u64, u64) {
        let (k, s, o) = self.reported;
        self.reported = (self.dropped_keys, self.dropped_steps, self.overflows);
        (self.dropped_keys - k, self.dropped_steps - s, self.overflows - o)
    }

    /// Keys in the ledger (held, or kept by the pedal or Latch).
    pub fn keys_held(&self) -> usize {
        self.keys.len()
    }

    /// Bytes a channel's stage holds besides itself: its ledger (the engine's shared output
    /// buffers aside). For the memory benchmark.
    pub const fn ledger_bytes() -> usize {
        LEDGER_KEYS * std::mem::size_of::<Press>()
    }

    /// [`Self::run`] writing into `out`, with `scratch` for its sort: buffers the caller lends,
    /// each with room for [`Self::delivery_bound`] events (the engine shares one pair across its
    /// channels, which run one after another). Allocates nothing.
    pub fn run_into(&mut self, input: &[TimedEvent], params: &[TimedEvent], clock: &StepClock<'_>, out: &mut Vec<TimedEvent>, scratch: &mut Vec<TimedEvent>) {
        std::mem::swap(&mut self.out, out);
        std::mem::swap(&mut self.scratch, scratch);
        self.run(input, params, clock);
        std::mem::swap(&mut self.out, out);
        std::mem::swap(&mut self.scratch, scratch);
    }

    /// Run one block: `input` is the channel's staged events and `params` the arpeggiator's own
    /// parameter events (each sorted by frame, every frame below `clock.frames`). Returns what
    /// the instrument gets, in delivery order (by frame and kind, then as the stage sent them).
    pub fn run(&mut self, input: &[TimedEvent], params: &[TimedEvent], clock: &StepClock<'_>) -> &[TimedEvent] {
        self.out.clear();
        let frames = clock.frames;
        if frames == 0 {
            return &self.out;
        }
        self.begin_block(clock);
        if let Some(s) = self.queued.take() {
            self.apply_settings(s, 0, clock);
            self.settle_now = true;
        }
        let last = frames - 1;
        let (mut ii, mut pi) = (0usize, 0usize);
        let mut from = 0u32;
        loop {
            let f_in = input.get(ii).map(|e| e.frame.min(last));
            let f_par = params.get(pi).map(|e| e.frame.min(last));
            let f_off = self.next_off(from);
            let f_step = self.next_step(from, clock);
            // a chord started before the loop (settings queued by a plan swap switched it on at
            // the block's start) steps there, also while playing between grid lines, and the
            // pedals settle there
            let f_start = (self.chord_start_now || self.settle_now).then_some(from);
            let Some(f) = [f_in, f_par, f_off, f_step, f_start].into_iter().flatten().min() else { break };
            // time only moves forward, whatever a tempo map's rounding gives (bounded work)
            let f = f.max(from);
            if f >= frames {
                break;
            }
            while pi < params.len() && params[pi].frame.min(last) <= f {
                let ev = params[pi];
                pi += 1;
                self.apply_param(ev, f, clock);
            }
            while ii < input.len() && input[ii].frame.min(last) <= f {
                let ev = input[ii];
                ii += 1;
                self.take(ev, f, clock);
            }
            // the instrument's pedal, once the frame's switches and inputs are in
            self.settle_pedals(f);
            self.settle_now = false;
            self.emit_due_offs(f);
            if self.settings.on && !self.pool_empty() && (self.chord_start_now || self.next_step(f, clock) == Some(f)) {
                self.step(f, clock);
            }
            self.chord_start_now = false;
            from = f + 1;
            if from >= frames {
                break;
            }
        }
        self.end_block(clock);
        // in delivery order: the order the stage sent them in, within a frame and kind
        sort_delivery_with(&mut self.out, &mut self.scratch);
        &self.out
    }

    /// Bring the instrument's sustain pedal on every MIDI channel to what it should be: up while
    /// on (the stage holds the keys), the player's while off. Called once a frame's switches and
    /// inputs are in, so a switch and a pedal event of one frame settle to their result whatever
    /// order the sort gives them.
    fn settle_pedals(&mut self, f: u32) {
        for ch in 0..16 {
            let want = if self.settings.on { None } else { self.pedal[ch] };
            match (self.inst_pedal[ch], want) {
                (Some(s), None) => {
                    self.emit(TimedEvent::new(f, s, ch as u8, EventKind::Control { cc: 64, value: 0.0 }));
                    self.inst_pedal[ch] = None;
                }
                (None, Some(s)) => {
                    self.emit(TimedEvent::new(f, s, ch as u8, EventKind::Control { cc: 64, value: 1.0 }));
                    self.inst_pedal[ch] = Some(s);
                }
                _ => {}
            }
        }
    }

    fn begin_block(&mut self, clock: &StepClock<'_>) {
        self.switches_this_block = 0;
        self.last_switch_frame = None;
        self.grid = None;
        self.steps_this_block = 0;
        self.chord_start_now = false;
        if clock.playing {
            let continuous = self.was_playing && clock.first_len > 0 && self.last_proj_end == Some(clock.first_start);
            self.run_base = if continuous { self.last_run } else { self.last_run + 1 };
            self.free = None;
        } else {
            self.frames_per_tick = clock.frames_per_tick();
            let step_frames = self.step_frames();
            let active = self.settings.on && !self.pool_empty();
            if self.was_playing || (active && self.free.is_none()) {
                // stopped with keys held: go on from the last step on the free clock
                self.free = active.then(|| Free { anchor: self.last_step.unwrap_or(self.now), n: u64::from(self.last_step.is_some()), step_frames });
            } else if let Some(fr) = self.free
                && fr.step_frames != step_frames
            {
                // the tempo changed: the next step is one new step after the last
                self.free = Some(Free { anchor: self.last_step.unwrap_or(self.now), n: 1, step_frames });
            }
        }
    }

    fn end_block(&mut self, clock: &StepClock<'_>) {
        if clock.playing {
            if let Some(s) = clock.span_at(clock.frames - 1) {
                self.last_run = self.run_base + s.index;
                self.last_proj_end = Some(s.proj + i64::from(s.end - s.start));
            }
        } else {
            self.last_proj_end = None;
        }
        self.was_playing = clock.playing;
        self.now += i64::from(clock.frames);
    }

    fn step_frames(&self) -> f64 {
        (self.settings.rate.ticks() as f64 * self.frames_per_tick).max(1.0)
    }

    fn emit(&mut self, ev: TimedEvent) {
        debug_assert!(self.out.len() < self.out.capacity(), "note stage output exceeds its delivery bound");
        if self.out.len() < self.out.capacity() {
            self.out.push(ev);
        } else {
            self.overflows += 1;
        }
    }

    // ---- input ----

    fn take(&mut self, mut ev: TimedEvent, f: u32, clock: &StepClock<'_>) {
        ev.frame = f;
        let on = self.settings.on;
        let ch = usize::from(ev.channel & 15);
        // a step Arpeggiate wrote out plays as it is, whether the arpeggiator is on or off: a
        // forwarded key the arpeggiator never steps, whose one release the stage owes as any
        // other's: at the schedule's note-off, or when the stage gives it up (a panic of the
        // channel, a cancellation, CC 123; review 6355865288). The schedule's note-off of a key
        // given up finds none (N3)
        match ev.kind {
            EventKind::NoteOn { note_id, pitch, velocity } if is_written(ev.source, note_id) => {
                if self.add_key(&ev, note_id, pitch, velocity, true) {
                    self.emit(ev);
                }
                return;
            }
            EventKind::NoteOff { note_id, pitch } if is_written(ev.source, note_id) => {
                if let Some(i) = self.find_held(ev.source, note_id, pitch) {
                    self.give_up(i, f);
                    self.remove_key(i);
                }
                return;
            }
            _ => {}
        }
        match ev.kind {
            EventKind::NoteOn { note_id, pitch, velocity } => {
                if on {
                    self.latch_new_chord();
                    let was_empty = self.pool_empty();
                    if self.add_key(&ev, note_id, pitch, velocity, false) && was_empty {
                        self.chord_start(f, clock);
                    }
                } else if self.add_key(&ev, note_id, pitch, velocity, true) {
                    self.emit(ev);
                }
                // a refused attack (counted) is never sent, and its key-up finds no key (N1, N3)
            }
            EventKind::NoteOff { note_id, pitch } => {
                if let Some(i) = self.find_held(ev.source, note_id, pitch) {
                    if self.keys[i].forwarded {
                        self.emit(ev);
                        self.keys[i].forwarded = false;
                    }
                    self.release_key(i);
                }
                // a key-up of no key in the ledger (refused, taken, or already ended): the
                // instrument has no note of it, and in a plugin that addresses notes by key it
                // could end another (N3)
            }
            EventKind::Control { cc: 64, value } => {
                if value >= 0.5 {
                    self.pedal[ch] = Some(ev.source);
                } else {
                    self.pedal[ch] = None;
                    self.lift_pedal(ch);
                }
                if !on {
                    self.emit(ev);
                    self.inst_pedal[ch] = self.pedal[ch];
                }
            }
            EventKind::Control { cc: 121, .. } => {
                // Reset All Controllers lifts the instrument's pedal too
                self.pedal[ch] = None;
                self.lift_pedal(ch);
                self.emit(ev);
                self.inst_pedal[ch] = None;
            }
            EventKind::Control { cc: cc @ (120 | 123), .. } => {
                // the sender's keys on that MIDI channel come up, and the stage's notes of the
                // sender there end too
                let source = ev.source;
                let mine = move |k: &Press| k.held && k.source == source && usize::from(k.channel) == ch;
                let theirs = move |p: &Pending| p.source == source && usize::from(p.channel) == ch;
                if cc == 123 && self.sender_all_notes_off {
                    // an instrument that takes the sender's All Notes Off lets them go together,
                    // as one release (a mono patch keeps the pitch it would: one note-off after
                    // another would hand the voice back to a key on its way up, review
                    // 6359260330): the controller is their release, owed here no more
                    for k in self.keys.iter_mut().filter(|k| mine(k)) {
                        k.forwarded = false;
                    }
                    self.drop_pending(theirs);
                    self.emit(ev);
                } else {
                    // otherwise each key the instrument got ends with its own note-off, oldest
                    // press first (a hosted VST3 plugin takes no controller, N2; a CLAP plugin
                    // would take CC 123 for every source's notes on the channel, review
                    // 6355865288), before the controller (a hosted plugin without a MIDI input
                    // never sees it)
                    self.give_up_in_order(f, mine);
                    self.end_pending(f, theirs);
                    // All Sound Off silences the channel, every source's voices, in the native
                    // instruments as in a plugin: it passes. All Notes Off is the sender's, and
                    // those releases are all of it: it stays here
                    if cc == 120 {
                        self.emit(ev);
                    }
                }
                for i in (0..self.keys.len()).rev() {
                    if mine(&self.keys[i]) {
                        self.release_key(i);
                    }
                }
            }
            EventKind::AllNotesOff { source: Some(s) } => {
                // the source's keys go, each key the instrument got with its own note-off (CLAP
                // and VST3 cannot be told one source's all-notes-off, so the adapters drop it),
                // and so do the stage's notes of it; passed while off. The pedals that source
                // pressed on the instrument are lifted with their own CC 64 (a note already
                // released under one would sound on in a plugin that drops the all-notes-off,
                // review 6337249090)
                self.end_pending(f, |p| p.source == s);
                self.cancel_source(s, f);
                if !on {
                    self.emit(ev);
                }
                for ch in 0..16 {
                    if self.inst_pedal[ch] == Some(s) {
                        self.emit(TimedEvent::new(f, s, ch as u8, EventKind::Control { cc: 64, value: 0.0 }));
                        self.inst_pedal[ch] = None;
                    }
                }
            }
            EventKind::AllNotesOff { source: None } | EventKind::Reset => {
                // a panic: every note the stage owes a release ends with its own note-off on its
                // MIDI channel first (a hosted VST3 plugin takes no all-notes-off, a CLAP plugin
                // only on the event's channel), then the event passes and the instrument lifts
                // every pedal
                self.end_pending(f, |_| true);
                self.give_up_in_order(f, |_| true);
                self.clear_all();
                self.emit(ev);
                // and every pedal it passed down is lifted with its own CC 64 (a hosted CLAP
                // plugin is told nothing more of a panic, review 6346498604)
                for ch in 0..16 {
                    if let Some(s) = self.inst_pedal[ch].take() {
                        self.emit(TimedEvent::new(f, s, ch as u8, EventKind::Control { cc: 64, value: 0.0 }));
                    }
                }
            }
            EventKind::NotePressure { .. } | EventKind::NoteExpression { .. } if on => {}
            _ => self.emit(ev),
        }
    }

    /// The stage gives key `i` up: if the instrument got its attack, its one release goes now (N2).
    fn give_up(&mut self, i: usize, f: u32) {
        let k = self.keys[i];
        if k.forwarded {
            self.emit(TimedEvent::note_off(f, k.source, k.channel, k.note_id, k.pitch));
            self.keys[i].forwarded = false;
        }
    }

    /// The stage gives up every key `which` selects: the releases it owes go oldest press first,
    /// as the keys would have come up together (a mono instrument, which plays the last key
    /// still held, then ends where a release of them all at once leaves it, not on a key on its
    /// way up, review 6359260330). Bounded, allocation-free: the ledger's keys are at most the
    /// prepared `group`'s room (an unprepared stage gives them up in ledger order).
    fn give_up_in_order(&mut self, f: u32, which: impl Fn(&Press) -> bool) {
        self.group.clear();
        for (i, k) in self.keys.iter().enumerate() {
            if k.forwarded && which(k) && self.group.len() < self.group.capacity() {
                self.group.push((k.order, i as u16));
            }
        }
        self.group.sort_unstable();
        for j in 0..self.group.len() {
            let i = usize::from(self.group[j].1);
            self.give_up(i, f);
        }
        // (any left: never, with the ledger prepared; still each its one release)
        for i in 0..self.keys.len() {
            if self.keys[i].forwarded && which(&self.keys[i]) {
                self.give_up(i, f);
            }
        }
    }

    /// Whether the arpeggiator has no key (the ledger may still hold written-out steps).
    fn pool_empty(&self) -> bool {
        self.keys.len() == self.n_written
    }

    fn has_pitch(&self, pitch: u8) -> bool {
        self.keys.iter().any(|p| !p.written && p.pitch == pitch)
    }

    fn pitches(&self) -> u128 {
        self.keys.iter().filter(|p| !p.written).fold(0u128, |acc, p| acc | (1u128 << (p.pitch & 127)))
    }

    /// Enter a key in the ledger: refused (counted) when it is full, or while on, for a pitch
    /// beyond the arpeggiator's [`MAX_KEYS`]. Never allocates (the ledger is preallocated).
    fn add_key(&mut self, ev: &TimedEvent, note_id: u32, pitch: u8, velocity: f32, forwarded: bool) -> bool {
        if !forwarded && !self.has_pitch(pitch & 127) && self.pitches().count_ones() as usize >= MAX_KEYS {
            self.dropped_keys += 1;
            return false;
        }
        if self.keys.len() >= LEDGER_KEYS.min(self.keys.capacity()) {
            self.dropped_keys += 1;
            return false;
        }
        self.order += 1;
        let written = is_written(ev.source, note_id);
        self.n_written += usize::from(written);
        self.keys.push(Press { source: ev.source, note_id, pitch: pitch & 127, channel: ev.channel & 15, velocity, held: true, forwarded, written, order: self.order });
        true
    }

    /// The earliest held key a note-off of `source` addresses (by note id, or by pitch for a
    /// note known only by its pitch).
    fn find_held(&self, source: EventSource, note_id: u32, pitch: u8) -> Option<usize> {
        let by_pitch = note_id & PITCH_NOTE_ID != 0;
        let mut best: Option<(usize, u64)> = None;
        for (i, p) in self.keys.iter().enumerate() {
            if p.held && p.source == source && (if by_pitch { p.pitch == pitch } else { p.note_id == note_id }) && best.is_none_or(|(_, o)| p.order < o) {
                best = Some((i, p.order));
            }
        }
        best.map(|(i, _)| i)
    }

    /// Remove key `i` (the last key takes its place).
    fn remove_key(&mut self, i: usize) {
        self.n_written -= usize::from(self.keys[i].written);
        self.keys.swap_remove(i);
    }

    /// A key came up: the pedal of its MIDI channel or Latch (while on) may keep it (a written
    /// step is no key of the arpeggiator's: it goes).
    fn release_key(&mut self, i: usize) {
        let p = self.keys[i];
        let keep = !p.written && (self.pedal[usize::from(p.channel)].is_some() || (self.settings.on && self.settings.latch));
        if keep {
            self.keys[i].held = false;
        } else {
            self.remove_key(i);
        }
    }

    fn lift_pedal(&mut self, ch: usize) {
        let latched = self.settings.on && self.settings.latch;
        if latched {
            return;
        }
        for i in (0..self.keys.len()).rev() {
            if !self.keys[i].held && usize::from(self.keys[i].channel) == ch {
                self.remove_key(i);
            }
        }
    }

    /// Drop keys only Latch keeps (released, their pedal up).
    fn drop_latched(&mut self) {
        for i in (0..self.keys.len()).rev() {
            let p = self.keys[i];
            if !p.held && self.pedal[usize::from(p.channel)].is_none() {
                self.remove_key(i);
            }
        }
    }

    /// With Latch on, a key pressed once every key is up starts a new chord.
    fn latch_new_chord(&mut self) {
        if self.settings.latch && !self.keys.iter().any(|p| p.held && !p.written) {
            self.drop_latched();
        }
    }

    /// End our sounding notes `which` selects, at `f`.
    fn end_pending(&mut self, f: u32, which: impl Fn(&Pending) -> bool) {
        if self.n_pending == 0 {
            return;
        }
        for i in 0..MAX_PENDING {
            if let Some(p) = self.pending[i]
                && which(&p)
            {
                self.pending[i] = None;
                self.n_pending -= 1;
                self.emit(TimedEvent::note_off(f, p.source, p.channel, p.note_id, p.pitch));
            }
        }
    }

    /// Forget our sounding notes `which` selects: the instrument ends them itself (they are of a
    /// sender whose All Notes Off it takes).
    fn drop_pending(&mut self, which: impl Fn(&Pending) -> bool) {
        for i in 0..MAX_PENDING {
            if self.pending[i].as_ref().is_some_and(&which) {
                self.pending[i] = None;
                self.n_pending -= 1;
            }
        }
    }

    /// A source is cancelled: its keys go, each the instrument got with its own note-off.
    fn cancel_source(&mut self, s: EventSource, f: u32) {
        self.give_up_in_order(f, |k| k.source == s);
        for i in (0..self.keys.len()).rev() {
            if self.keys[i].source == s {
                self.remove_key(i);
            }
        }
        for ch in 0..16 {
            if self.pedal[ch] == Some(s) {
                self.pedal[ch] = None;
                self.lift_pedal(ch);
            }
        }
    }

    fn clear_all(&mut self) {
        self.keys.clear();
        self.n_written = 0;
        self.pedal = [None; 16];
        self.pending = [None; MAX_PENDING];
        self.n_pending = 0;
        self.pos = Position::default();
        self.free = None;
        self.skip = None;
    }

    // ---- parameters ----

    fn apply_param(&mut self, ev: TimedEvent, f: u32, clock: &StepClock<'_>) {
        let EventKind::Param { id, value } = ev.kind else { return };
        if let Some(q) = self.queued.as_mut() {
            // a switch put off to the next block: what follows it waits with it
            q.set_normalized(id.0, value);
            return;
        }
        let mut s = self.settings;
        if s.set_normalized(id.0, value) {
            self.apply_settings(s, f, clock);
        }
    }

    fn apply_settings(&mut self, s: ArpSettings, f: u32, clock: &StepClock<'_>) {
        let old = self.settings;
        if (s.on != old.on || s.rate != old.rate) && self.last_switch_frame != Some(f) {
            if self.switches_this_block >= SWITCHES_PER_BLOCK {
                // past the envelope: this change of timing, and every change after it, waits for
                // the next block (counted); releases never wait
                self.overflows += 1;
                self.queued = Some(s);
                return;
            }
            self.switches_this_block += 1;
            self.last_switch_frame = Some(f);
        }
        self.settings.mode = s.mode;
        if s.mode != old.mode {
            self.pos.descending = s.mode.starts_descending();
        }
        self.settings.octaves = s.octaves.clamp(1, MAX_OCTAVES);
        self.settings.gate = s.gate.clamp(MIN_GATE, 1.0);
        if s.rate != old.rate {
            self.settings.rate = s.rate;
            self.rate_changed(f);
        }
        if s.latch != old.latch {
            self.settings.latch = s.latch;
            if !s.latch && old.on {
                self.drop_latched();
            }
        }
        if s.on != old.on {
            if s.on {
                self.switch_on(f, clock);
            } else {
                self.switch_off(f);
            }
        }
    }

    fn rate_changed(&mut self, f: u32) {
        self.grid = None;
        self.skip = None;
        if self.free.is_some() {
            let anchor = self.last_step.unwrap_or(self.now + i64::from(f));
            self.free = Some(Free { anchor, n: 1, step_frames: self.step_frames() });
        }
    }

    fn switch_on(&mut self, f: u32, clock: &StepClock<'_>) {
        self.settings.on = true;
        // the notes sounding directly end, each with its own release (the written steps play on:
        // the arpeggiator takes none of them); the stage keeps the pedal from now on
        self.give_up_in_order(f, |k| !k.written);
        // (the instrument's pedal is lifted once the frame's inputs are in: `settle_pedals`)
        self.settle_now = true;
        if !self.pool_empty() {
            self.chord_start(f, clock);
        }
    }

    fn switch_off(&mut self, f: u32) {
        for i in 0..MAX_PENDING {
            if let Some(p) = self.pending[i].take() {
                self.emit(TimedEvent::note_off(f, p.source, p.channel, p.note_id, p.pitch));
            }
        }
        self.n_pending = 0;
        if self.settings.latch {
            self.drop_latched();
        }
        self.settings.on = false;
        // the instrument's pedal follows the player's again once the frame's inputs are in
        // (`settle_pedals`), so a pedal event of the same frame is not overtaken
        self.settle_now = true;
        self.pos = Position::default();
        self.free = None;
        self.skip = None;
    }

    // ---- time ----

    fn next_off(&self, from: u32) -> Option<u32> {
        if self.n_pending == 0 {
            return None;
        }
        let at = self.pending.iter().flatten().map(|p| p.at).min()?;
        Some((at - self.now).max(i64::from(from)).min(i64::from(u32::MAX)) as u32)
    }

    fn emit_due_offs(&mut self, f: u32) {
        if self.n_pending == 0 {
            return;
        }
        let c = self.now + i64::from(f);
        for i in 0..MAX_PENDING {
            if let Some(p) = self.pending[i]
                && p.at <= c
            {
                self.pending[i] = None;
                self.n_pending -= 1;
                self.emit(TimedEvent::note_off(f, p.source, p.channel, p.note_id, p.pitch));
            }
        }
    }

    fn run_of(&self, span_index: u64) -> u64 {
        self.run_base + span_index
    }

    /// The first grid line at or after block offset `from`.
    fn grid_from(&mut self, from: u32, clock: &StepClock<'_>) -> Option<GridLine> {
        if let Some((searched, found)) = self.grid
            && searched <= from
            && found.is_none_or(|g| g.offset >= from)
        {
            return found;
        }
        let l = self.settings.rate.ticks();
        let mut o = from;
        let mut found = None;
        while o < clock.frames {
            let Some(s) = clock.span_at(o) else { break };
            let x = s.proj + i64::from(o - s.start);
            let span_end = s.proj + i64::from(s.end - s.start);
            let t = clock.tempo.first_tick_at_or_after_frame(x.max(0), clock.rate).0.max(0);
            let tick = (t + l - 1) / l * l;
            // never before the position searched from (the tempo map promises it; the stage's
            // loops rely on it to move on)
            let frame = clock.tempo.tick_to_frame(Tick(tick), clock.rate).max(x);
            if frame < span_end {
                found = Some(GridLine { offset: s.start + (frame - s.proj) as u32, tick, run: self.run_of(s.index) });
                break;
            }
            o = s.end;
        }
        self.grid = Some((from, found));
        found
    }

    /// The block offset of the next step at or after `from`, if one falls in this block.
    fn next_step(&mut self, mut from: u32, clock: &StepClock<'_>) -> Option<u32> {
        if !self.settings.on || self.pool_empty() {
            return None;
        }
        if clock.playing {
            loop {
                let g = self.grid_from(from, clock)?;
                if let Some(sk) = self.skip
                    && g.run == sk.run
                    && self.now + i64::from(g.offset) < sk.due
                {
                    from = g.offset + 1;
                    continue;
                }
                return Some(g.offset);
            }
        }
        let fr = self.free?;
        let due = fr.anchor + (fr.n as f64 * fr.step_frames).round() as i64;
        let offset = (due - self.now).max(i64::from(from));
        (offset < i64::from(clock.frames)).then_some(offset as u32)
    }

    fn chord_start(&mut self, f: u32, clock: &StepClock<'_>) {
        self.pos = Position { descending: self.settings.mode.starts_descending(), ..Position::default() };
        self.chord_start_now = true;
        let seed = match clock.project_frame(f) {
            Some(p) => 0x5EED_0000_0000_0001 ^ (clock.tempo.tick_at_frame(p, clock.rate).0 as u64),
            None => {
                self.chords += 1;
                0xF4EE_0000_0000_0002 ^ self.chords.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            }
        };
        self.rng = splitmix(seed) | 1;
        if !clock.playing {
            self.free = Some(Free { anchor: self.now + i64::from(f), n: 0, step_frames: self.step_frames() });
        }
    }

    fn step(&mut self, f: u32, clock: &StepClock<'_>) {
        let chord_start = self.chord_start_now;
        if !chord_start {
            if self.steps_this_block >= self.max_steps_per_block {
                self.dropped_steps += 1;
                return;
            }
            self.steps_this_block += 1;
        }
        let c = self.now + i64::from(f);
        let length = if clock.playing {
            let Some(p) = clock.project_frame(f) else { return };
            let l = self.settings.rate.ticks();
            let slot = if chord_start {
                // the grid line nearest the key press (on a tie, the earlier one)
                let t = clock.tempo.frame_to_tick_f64(p, clock.rate);
                ((t / l as f64) - 0.5).ceil().max(0.0) as i64 * l
            } else {
                match self.grid {
                    Some((_, Some(g))) if g.offset == f => g.tick,
                    _ => clock.tempo.tick_at_frame(p, clock.rate).0 / l * l,
                }
            };
            let next = clock.tempo.tick_to_frame(Tick(slot + l), clock.rate);
            if chord_start && let Some(s) = clock.span_at(f) {
                self.skip = Some(Skip { due: c + (next - p), run: self.run_of(s.index) });
            }
            (next - p).max(1) as f64
        } else {
            let Some(mut fr) = self.free else { return };
            let due = fr.anchor + (fr.n as f64 * fr.step_frames).round() as i64;
            if due < c {
                // the free clock fell behind (a tempo or rate change): count from here
                fr.anchor = c;
                fr.n = 0;
            }
            fr.n += 1;
            self.free = Some(fr);
            // to the next step's frame, rounded as that step is (a full gate ends on it exactly)
            let next = fr.anchor + (fr.n as f64 * fr.step_frames).round() as i64;
            (next - c).max(1) as f64
        };
        let gate_frames = ((f64::from(self.settings.gate) * length).round() as i64).max(1);
        self.last_step = Some(c);
        let octaves = self.settings.octaves.clamp(1, MAX_OCTAVES);
        match self.settings.mode {
            Mode::Chord => {
                let o = self.pos.chord_octave % octaves;
                let mut keys = self.pitches();
                let mut played = 0;
                while keys != 0 && played < MAX_KEYS {
                    let pitch = keys.trailing_zeros() as u8;
                    keys &= keys - 1;
                    let v = u16::from(pitch) + 12 * u16::from(o);
                    if v <= 127 {
                        self.play(f, c, v as u8, pitch, gate_frames);
                    }
                    played += 1;
                }
                self.pos.chord_octave = (o + 1) % octaves;
            }
            Mode::AsPlayed => {
                if let Some((o, order, pitch)) = self.next_as_played(octaves) {
                    self.pos.last_played = Some((o, order));
                    self.play(f, c, pitch + 12 * o, pitch, gate_frames);
                }
            }
            mode => {
                let values = self.values(octaves);
                if values == 0 {
                    return;
                }
                let v = self.next_value(mode, values);
                self.pos.last = Some(v);
                if let Some(pitch) = (0..octaves).map(|o| i16::from(v) - 12 * i16::from(o)).find(|p| (0..=127).contains(p) && self.has_pitch(*p as u8)) {
                    self.play(f, c, v, pitch as u8, gate_frames);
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
        for p in self.keys.iter().filter(|p| !p.written) {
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
    /// and velocity) and schedule its note-off.
    fn play(&mut self, f: u32, c: i64, value: u8, pitch: u8, gate_frames: i64) {
        let Some(p) = self.keys.iter().filter(|p| !p.written && p.pitch == pitch).max_by_key(|p| p.order).copied() else { return };
        if self.n_pending == MAX_PENDING {
            // full (only after repeated re-alignments): end the earliest note now
            if let Some(i) = (0..MAX_PENDING).min_by_key(|&i| self.pending[i].map_or(i64::MAX, |q| q.at))
                && let Some(q) = self.pending[i].take()
            {
                self.n_pending -= 1;
                self.emit(TimedEvent::note_off(f, q.source, q.channel, q.note_id, q.pitch));
            }
        }
        let id = self.next_id;
        self.next_id = if id + 1 >= GENERATED_ID_LIMIT { 1 } else { id + 1 };
        self.emit(TimedEvent::note_on(f, p.source, p.channel, id, value, p.velocity));
        self.generated += 1;
        if let Some(slot) = self.pending.iter().position(Option::is_none) {
            self.pending[slot] = Some(Pending { at: c + gate_frames, source: p.source, channel: p.channel, note_id: id, pitch: value });
            self.n_pending += 1;
        }
    }

    /// Take over the live state of `old` (a plan swap): keys, pedals, position, clock and the
    /// notes still to end, keeping this stage's buffers. With `adopt_own_settings`, this
    /// stage's settings are queued, so a change between the two applies at the next block as a
    /// parameter change does; without, it plays on with `old`'s (and what `old` had queued).
    pub fn take_live_state(&mut self, old: &mut Arp, adopt_own_settings: bool) {
        // this stage's settings (the new plan's) win over any the old one still had queued
        self.queued = if adopt_own_settings { Some(self.settings) } else { old.queued };
        old.queued = None;
        self.settings = old.settings;
        // the ledger moves whole (both preallocated: no allocation)
        std::mem::swap(&mut self.keys, &mut old.keys);
        old.keys.clear();
        self.n_written = std::mem::take(&mut old.n_written);
        // (the instrument it feeds, until the engine says otherwise at the next block)
        self.sender_all_notes_off = old.sender_all_notes_off;
        self.order = old.order;
        std::mem::swap(&mut self.pedal, &mut old.pedal);
        self.inst_pedal = old.inst_pedal;
        self.generated = old.generated;
        std::mem::swap(&mut self.pending, &mut old.pending);
        self.n_pending = std::mem::take(&mut old.n_pending);
        self.pos = old.pos;
        self.rng = old.rng;
        self.chords = old.chords;
        self.next_id = old.next_id;
        self.now = old.now;
        self.last_step = old.last_step;
        self.free = old.free;
        self.skip = old.skip;
        self.last_run = old.last_run;
        self.last_proj_end = old.last_proj_end;
        self.was_playing = old.was_playing;
        self.frames_per_tick = old.frames_per_tick;
        self.dropped_keys = old.dropped_keys;
        self.dropped_steps = old.dropped_steps;
        self.overflows = old.overflows;
        self.reported = old.reported;
    }
}

/// A note to arpeggiate, or one step written out ([`arpeggiate`]): ticks, pitch, velocity and
/// MIDI channel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WrittenNote {
    pub tick: i64,
    pub duration: i64,
    pub pitch: u8,
    pub velocity: f32,
    pub channel: u8,
}

/// The arpeggio of `notes`, written out: the steps the stage plays them as with `settings`
/// (from tick 0, once, at the tempo map `tempo`, up to `length` ticks). See [`write_out`].
pub fn arpeggiate(notes: &[WrittenNote], settings: ArpSettings, tempo: &TempoMap, rate: SampleRate, length: i64) -> Vec<WrittenNote> {
    let mut input: Vec<(i64, TimedEvent)> = Vec::with_capacity(notes.len() * 2);
    for (i, n) in notes.iter().enumerate() {
        let id = i as u32 + 1;
        let on = tempo.tick_to_frame(Tick(n.tick), rate);
        let off = tempo.tick_to_frame(Tick((n.tick + n.duration.max(1)).min(length)), rate).max(on + 1);
        input.push((on, TimedEvent::note_on(0, EventSource::Transport, n.channel & 15, id, n.pitch & 127, n.velocity)));
        input.push((off, TimedEvent::note_off(0, EventSource::Transport, n.channel & 15, id, n.pitch & 127)));
    }
    write_out(input, Vec::new(), settings, tempo, rate, length, usize::MAX).notes
}

/// What the stage plays of a pattern's channel, written out as notes (the piano roll's
/// Arpeggiate, CORE-09): the notes `chosen` picks of the channel's lane (never one written out
/// before: those play as they are), with every controller of the lane (the sustain pedal holds
/// keys in the stage) and the pattern's automation of the arpeggiator, played once from the
/// pattern's start at its tempo, as Pattern mode schedules them, through a stage with the
/// stored settings and the event budget of playback. At most `max_notes` are written (what the
/// lane has room for). `Err` names why nothing is written: no such pattern or channel, no
/// arpeggiator, an arpeggiator that plays nothing of these notes, more notes than `max_notes`,
/// a pattern (before or after the edit) denser than playback takes in a block of any size cut
/// anywhere, across its channels and its loop (so playback could differ), or an arpeggio the
/// stage could not write out whole. Off the audio thread (allocates).
pub fn arpeggiate_pattern(
    project: &rawdawg_project::Project,
    pattern_id: rawdawg_types::PatternId,
    channel_id: rawdawg_types::ChannelId,
    chosen: &dyn Fn(&rawdawg_project::Note) -> bool,
    max_notes: usize,
) -> Result<Vec<WrittenNote>, String> {
    let pattern = project.pattern(pattern_id).ok_or("no such pattern")?;
    let ci = project.channels.iter().position(|c| c.id == channel_id).ok_or("no such channel")?;
    let arp = project.channels[ci].arpeggiator.as_deref().ok_or("this channel has no arpeggiator")?;
    let settings = if arp.state.is_null() { ArpSettings::default() } else { serde_json::from_value(arp.state.clone()).map_err(|e| e.to_string())? };
    // the lane with only the chosen notes: the schedule then holds exactly what the stage takes
    let mut only = project.clone();
    if let Some(lane) = only.pattern_mut(pattern_id).and_then(|p| p.lanes.iter_mut().find(|l| l.channel_id == channel_id)) {
        lane.notes.retain(|n| !n.arpeggiated && chosen(n));
    }
    let tempo = project.tempo_map().map_err(|e| e.to_string())?;
    let rate = project.sample_rate_hz;
    let schedule = crate::schedule::Schedule::for_pattern(&only, pattern_id, &tempo, rate);
    let slot = crate::plan::slot_layout(&only).iter().position(|id| *id == arp.id).map(|i| i as u16);
    let ch = ci as u16;
    // Playback takes at most so many of a block's scheduled events (the rest it drops or puts
    // off), in blocks of any size up to its largest and cut anywhere, the pattern looping: where
    // the pattern could hold more within a block, what plays depends on the blocks and could
    // differ from what is written, so nothing is (review 6317460712: every window, across the
    // loop, not the blocks the conversion happens to run)
    let limits = rawdawg_types::limits::EngineLimits::DEFAULT;
    let block = i64::from(limits.max_block_frames);
    let full = crate::schedule::Schedule::for_pattern(project, pattern_id, &tempo, rate);
    let period = full.loop_end_frame.max(1);
    let controllers = Looped::new(full.controllers.iter().map(|c| c.frame), period);
    if controllers.most_within(block) > crate::engine::MAX_CONTROLLERS_PER_BLOCK {
        return Err(format!("the pattern has more recorded controllers at once than playback takes in a block ({})", crate::engine::MAX_CONTROLLERS_PER_BLOCK));
    }
    // the channel's stage, less what a restore writes there (at Play, a seek, a loop or an edit
    // while playing: in any block): the lane's controllers, the instrument's automated values
    let reserve = restore_writes(&full, ch) + chased_params(&full, ch);
    let stage = (limits.max_scheduled_events_per_block as usize).saturating_sub(reserve);
    let own = slot.map_or(0, |s| (limits.max_scheduled_events_per_block as usize).saturating_sub(chased_params(&full, s)));
    let automation = Looped::new(schedule.params.iter().filter(|p| Some(p.slot) == slot).map(|p| p.frame), period);
    if channel_events(&full, ch, period).most_within(block) > stage || automation.most_within(block) > own {
        return Err(format!("the channel has more events at once than playback takes in a block ({stage})"));
    }
    // the scheduler keeps a place for each note sounding, every channel's: a key that finds none
    // never reaches the stage
    if !pool_has_room(&full.notes, period, block, schedule.notes.iter().filter(|n| n.channel_index == ch).map(|n| n.on_frame)) {
        return Err(format!("the pattern has more notes sounding at once across its channels than playback keeps ({})", crate::engine::MAX_ACTIVE_SCHEDULED));
    }
    // and the channel's note stage a key for each, among every note the channel plays (the steps
    // written out before and the notes not chosen take theirs too): a key it could refuse would
    // be missing from the arpeggio playback plays, not from the one written without them (review
    // 6359260330)
    let latch = settings.latch || full.params.iter().any(|p| Some(p.slot) == slot && p.id.0 == rawdawg_types::arp::P_LATCH);
    if !ledger_has_room(&full, ch, period, block, latch, schedule.notes.iter().filter(|n| n.channel_index == ch).map(|n| n.on_frame)) {
        return Err(format!("the channel has more notes at once than its note stage keeps ({LEDGER_KEYS}): playback could leave out some of these keys"));
    }
    let mut input: Vec<(i64, TimedEvent)> = Vec::new();
    for n in schedule.notes.iter().filter(|n| n.channel_index == ch) {
        input.push((n.on_frame, TimedEvent::note_on(0, EventSource::Transport, n.midi_channel, n.id, n.pitch, n.velocity)));
        input.push((n.off_frame, TimedEvent::note_off(0, EventSource::Transport, n.midi_channel, n.id, n.pitch)));
    }
    for c in schedule.controllers.iter().filter(|c| c.channel_index == ch) {
        input.push((c.frame, c.event(0)));
    }
    // the instrument's automation reaches the stage with the channel's events and passes on, as
    // in playback: it takes room there
    for p in schedule.params.iter().filter(|p| p.slot == ch) {
        input.push((p.frame, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: p.id, value: p.value })));
    }
    let params: Vec<(i64, TimedEvent)> = schedule
        .params
        .iter()
        .filter(|p| Some(p.slot) == slot)
        .map(|p| (p.frame, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: p.id, value: p.value })))
        .collect();
    // Pattern mode plays the pattern at the tempo at tick 0
    let constant = TempoMap::constant(tempo.tempo_at(Tick::ZERO));
    let out = write_out(input, params, settings, &constant, rate, pattern.length_ticks.0, max_notes);
    if out.notes.len() > max_notes {
        return Err(format!("it would write more notes than the lane has room for ({max_notes})"));
    }
    if out.lost > 0 {
        return Err(format!("{} of its steps or notes would not fit (too many at once to write out whole)", out.lost));
    }
    if out.generated == 0 {
        return Err("the arpeggiator plays nothing of these notes (it is off for them)".into());
    }
    // (the stage never refuses for room within its envelope, so playback plays these steps in
    // any partition of its blocks: the plan's invariant N5)
    // and the pattern as it will be, the written notes in place of the keys, plays them all
    let mut after = project.clone();
    if let Some(lane) = after.pattern_mut(pattern_id).and_then(|p| p.lanes.iter_mut().find(|l| l.channel_id == channel_id)) {
        lane.notes.retain(|n| n.arpeggiated || !chosen(n));
        lane.notes.extend(out.notes.iter().map(|w| rawdawg_project::Note {
            id: rawdawg_types::NoteId::new(),
            tick: Tick(w.tick),
            duration_ticks: Tick(w.duration),
            pitch: w.pitch,
            velocity: w.velocity,
            channel: w.channel,
            arpeggiated: true,
        }));
    }
    let written = crate::schedule::Schedule::for_pattern(&after, pattern_id, &tempo, rate);
    if channel_events(&written, ch, period).most_within(block) > stage {
        return Err(format!("written out, its notes would put more events at once on the channel than playback takes in a block ({stage})"));
    }
    if !pool_has_room(&written.notes, period, block, written.notes.iter().filter(|n| n.channel_index == ch && n.written).map(|n| n.on_frame)) {
        return Err(format!(
            "written out, its notes would sound with more notes at once across the pattern's channels than playback keeps ({})",
            crate::engine::MAX_ACTIVE_SCHEDULED
        ));
    }
    if !ledger_has_room(&written, ch, period, block, latch, written.notes.iter().filter(|n| n.channel_index == ch && n.written).map(|n| n.on_frame)) {
        return Err(format!("written out, its notes would sound with more notes at once on the channel than its note stage keeps ({LEDGER_KEYS})"));
    }
    Ok(out.notes)
}

/// The frames of a pattern that loops every `period` frames: one pass's, ascending, each in
/// `[0, period)` (a later one is where the loop ends: its last frame).
struct Looped {
    frames: Vec<i64>,
    period: i64,
}

impl Looped {
    fn new(frames: impl Iterator<Item = i64>, period: i64) -> Self {
        let mut frames: Vec<i64> = frames.map(|f| f.clamp(0, period - 1)).collect();
        frames.sort_unstable();
        Self { frames, period }
    }

    /// Every pass's frames before `t`, counted from a fixed origin (only differences mean anything).
    fn below(&self, t: i64) -> i64 {
        t.div_euclid(self.period) * self.frames.len() as i64 + self.frames.partition_point(|f| *f < t.rem_euclid(self.period)) as i64
    }

    /// How many of every pass's frames fall in `[a, b)`.
    fn count(&self, a: i64, b: i64) -> usize {
        (self.below(b) - self.below(a)).max(0) as usize
    }

    /// The most within any `span` frames, across the loop.
    fn most_within(&self, span: i64) -> usize {
        self.frames.iter().map(|&f| self.count(f, f + span)).max().unwrap_or(0)
    }
}

/// Every event the scheduler stages on channel `ch` of a pattern looping every `period`: its
/// notes' starts and ends (those that start in the pattern), its controllers, its instrument's
/// automation.
fn channel_events(sched: &crate::schedule::Schedule, ch: u16, period: i64) -> Looped {
    let notes = sched.notes.iter().filter(|n| n.channel_index == ch && n.on_frame < period).flat_map(|n| [n.on_frame, n.off_frame]);
    let controllers = sched.controllers.iter().filter(|c| c.channel_index == ch).map(|c| c.frame);
    let params = sched.params.iter().filter(|p| p.slot == ch).map(|p| p.frame);
    Looped::new(notes.chain(controllers).chain(params), period)
}

/// The most a restore of the recorded controllers writes on channel `ch` in a block: a value a
/// controller, the defaults of a reset (at most [`crate::schedule::MAX_CHASED_CONTROLLERS`]).
fn restore_writes(sched: &crate::schedule::Schedule, ch: u16) -> usize {
    let writes: usize = sched.controller_chase_keys.iter().take(crate::schedule::MAX_CHASED_CONTROLLERS).filter(|k| k.0 == ch).map(|k| if k.2 == 121 { 8 } else { 1 }).sum();
    writes.min(crate::schedule::MAX_CHASED_CONTROLLERS)
}

/// The most values of automation a restore writes into `slot`'s stage in a block: one per
/// parameter of it automated in the pattern (the scheduler restores 64 at most).
fn chased_params(sched: &crate::schedule::Schedule, slot: u16) -> usize {
    let mut ids: Vec<u32> = sched.params.iter().filter(|p| p.slot == slot).map(|p| p.id.0).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.len().min(crate::engine::CHASED_PARAMS)
}

/// Whether the scheduler finds a place in its pool of sounding notes (every channel's,
/// [`crate::engine::MAX_ACTIVE_SCHEDULED`]) for a note at each of `starts`, however playback
/// cuts its blocks: fewer other notes of `notes` (every pass's, a pass's ending at the loop) can
/// hold one then. A note holds its place from its block until its release is staged, at most a
/// block after the one it ends in: so the others counted start before a block after it and end
/// after two blocks before it.
fn pool_has_room(notes: &[crate::schedule::ScheduledNote], period: i64, block: i64, mut starts: impl Iterator<Item = i64>) -> bool {
    let playing = || notes.iter().filter(|n| n.on_frame < period);
    let ons = Looped::new(playing().map(|n| n.on_frame), period);
    let ends = Looped::new(playing().map(|n| n.off_frame.min(period - 1).max(n.on_frame)), period);
    // (each note ends at or after it starts: the ones ended by then started by then too; the
    // note itself is one of them)
    starts.all(|at| ons.below(at + block) - ends.below(at - 2 * block) <= crate::engine::MAX_ACTIVE_SCHEDULED as i64)
}

/// Whether channel `ch`'s note stage finds a key in its ledger ([`LEDGER_KEYS`]) for a note at
/// each of `starts` (in a pattern `sched` looping every `period`), however playback cuts its
/// blocks: every note of the channel holds a key from its attack to its release, the release
/// counted a block late as in [`pool_has_room`] (where the scheduler owes it), notes of one frame
/// all before it, and a note not written out for the rest of the pass when the lane presses the
/// sustain pedal or `latch` (the arpeggiator's Latch, stored on or automated) may keep its key.
fn ledger_has_room(sched: &crate::schedule::Schedule, ch: u16, period: i64, block: i64, latch: bool, mut starts: impl Iterator<Item = i64>) -> bool {
    let pedal = sched.controllers.iter().any(|c| c.channel_index == ch && matches!(c.event(0).kind, EventKind::Control { cc: 64, value } if value >= 0.5));
    let kept = pedal || latch;
    let notes = || sched.notes.iter().filter(|n| n.channel_index == ch && n.on_frame < period);
    let ons = Looped::new(notes().map(|n| n.on_frame), period);
    let ends = Looped::new(notes().map(|n| if kept && !n.written { period - 1 } else { n.off_frame.min(period - 1).max(n.on_frame) }), period);
    starts.all(|at| at >= period || ons.below(at + 1) - ends.below(at - 2 * block) <= LEDGER_KEYS as i64)
}

/// What [`write_out`] wrote, what the stage refused or dropped (steps past a block's bound,
/// switches put off), and how many notes of its own it sent.
struct WriteOut {
    notes: Vec<WrittenNote>,
    lost: u64,
    generated: u64,
}

/// Run `input` and the arpeggiator's `params` (absolute frames) through a stage with
/// `settings`, the transport playing from tick 0 at `tempo` up to `length` ticks, and write the
/// notes it sends out: each on its frame's tick, its end rounded to the nearest tick (at least
/// one tick long). At `length` the stage is switched off, which ends the notes still sounding
/// there (a written note ends at the pattern's end at the latest). The stage gets the event
/// budget of a channel in playback (at least [`DEFAULT_INPUT_CAPACITY`] a block, more if a block
/// of `input` holds more); also returns how many steps and notes it refused or dropped for lack
/// of room (zero when the result is whole), and how many notes of its own it sent. It stops once
/// more than `max_notes` are written.
fn write_out(
    mut input: Vec<(i64, TimedEvent)>,
    mut params: Vec<(i64, TimedEvent)>,
    settings: ArpSettings,
    tempo: &TempoMap,
    rate: SampleRate,
    length: i64,
    max_notes: usize,
) -> WriteOut {
    // playback's largest block: where a block's room runs short, it does no later than there
    const BLOCK: u32 = rawdawg_types::limits::EngineLimits::DEFAULT.max_block_frames;
    let end = tempo.tick_to_frame(Tick(length.max(1)), rate).max(1);
    input.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.schedule_cmp(&b.1)));
    params.sort_by_key(|p| p.0);
    let busiest = {
        let mut counts = std::collections::HashMap::<i64, usize>::new();
        for (frame, _) in input.iter().chain(params.iter()) {
            *counts.entry(frame.div_euclid(i64::from(BLOCK))).or_default() += 1;
        }
        counts.into_values().max().unwrap_or(0)
    };
    // (the stage sends a note-off for every note an All Notes Off ends: that is where it ends,
    // written out; the written step, a key of the stage in playback, ends there again)
    let mut arp = Arp::new(settings);
    arp.prepare_for(DEFAULT_INPUT_CAPACITY.max(busiest), BLOCK as usize, rate.as_f64());

    let mut started: Vec<((EventSource, u8, u32), i64, TimedEvent)> = Vec::new();
    let mut written: Vec<(i64, i64, TimedEvent)> = Vec::new();
    let (mut at, mut next, mut next_param) = (0i64, 0usize, 0usize);
    let (mut block, mut block_params): (Vec<TimedEvent>, Vec<TimedEvent>) = (Vec::new(), Vec::new());
    loop {
        let playing = at < end;
        // no step can come before the next input, parameter or note-off (off, or no key): the
        // span up to it is one quiet block, however long (a short note in a long pattern costs a
        // few blocks, not one per 4096 frames)
        // Blocks stay aligned to multiples of BLOCK: the stage's room is counted per block, so a
        // block holding events must be the one playback's largest block would be
        let quiet = !arp.settings.on || arp.keys.is_empty();
        let block_end = ((at.div_euclid(i64::from(BLOCK)) + 1) * i64::from(BLOCK)).min(end);
        let n = if !playing {
            1
        } else if quiet && arp.queued.is_none() {
            let next_in = input.get(next).map_or(end, |e| e.0);
            let next_param = params.get(next_param).map_or(end, |e| e.0);
            let next_off = if arp.n_pending > 0 { arp.pending.iter().flatten().map(|p| p.at - arp.now + at).min().unwrap_or(end) } else { end };
            let until = next_in.min(next_param).min(next_off).min(end);
            // the whole blocks before the one `until` falls in hold nothing: one quiet block
            let quiet_to = (until.div_euclid(i64::from(BLOCK)) * i64::from(BLOCK)).min(at + i64::from(u32::MAX >> 1) / i64::from(BLOCK) * i64::from(BLOCK));
            if quiet_to > at { (quiet_to - at) as u32 } else { (block_end - at) as u32 }
        } else {
            (block_end - at) as u32
        };
        block.clear();
        block_params.clear();
        while playing && next < input.len() && input[next].0 < at + i64::from(n) {
            block.push(TimedEvent { frame: (input[next].0 - at).max(0) as u32, ..input[next].1 });
            next += 1;
        }
        while playing && next_param < params.len() && params[next_param].0 < at + i64::from(n) {
            block_params.push(TimedEvent { frame: (params[next_param].0 - at).max(0) as u32, ..params[next_param].1 });
            next_param += 1;
        }
        if !playing {
            arp.queue_settings(ArpSettings { on: false, ..arp.settings });
        }
        let clock = if playing { StepClock::playing(n, at, tempo, rate) } else { StepClock::stopped(n, at, tempo, rate) };
        for e in arp.run(&block, &block_params, &clock) {
            let frame = at + i64::from(e.frame);
            match e.kind {
                EventKind::NoteOn { note_id, .. } => started.push(((e.source, e.channel, note_id), frame, *e)),
                EventKind::NoteOff { note_id, .. } => {
                    if let Some(k) = started.iter().position(|(key, _, _)| *key == (e.source, e.channel, note_id)) {
                        let (_, on, ev) = started.swap_remove(k);
                        written.push((on, frame, ev));
                    }
                }
                _ => {}
            }
        }
        if !playing || written.len() > max_notes {
            break;
        }
        at += i64::from(n);
    }
    // notes passed on that nothing ended before the pattern's end (the stage was off there)
    written.extend(started.into_iter().map(|(_, on, ev)| (on, end, ev)));
    let (lost, generated) = (arp.overflows() + arp.dropped_steps(), arp.generated);
    written.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.schedule_cmp(&b.2)));
    let tick_of = |frame: i64| tempo.first_tick_at_or_after_frame(frame, rate).0;
    let notes = written
        .into_iter()
        .filter(|(on, _, _)| *on < end)
        .filter_map(|(on, off, ev)| {
            let EventKind::NoteOn { pitch, velocity, .. } = ev.kind else { return None };
            let tick = tick_of(on).min(length - 1);
            let off_tick = (tempo.frame_to_tick_f64(off, rate).round() as i64).min(length);
            Some(WrittenNote { tick, duration: (off_tick - tick).max(1), pitch, velocity, channel: ev.channel })
        })
        .collect();
    WriteOut { notes, lost, generated }
}

impl Processor for Arp {
    fn type_id(&self) -> &'static str {
        TYPE_ID
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn migrate_from(&mut self, old: &mut dyn Processor) {
        if let Some(old) = old.as_any_mut().downcast_mut::<Arp>() {
            self.take_live_state(old, true);
        }
    }
    fn descriptors(&self) -> &'static [ParamDescriptor] {
        &DESCRIPTORS
    }
    fn prepare(&mut self, spec: &PrepareSpec) -> Result<(), PrepareError> {
        if !spec.is_valid() {
            return Err(PrepareError::UnsupportedSampleRate);
        }
        self.prepare_for(DEFAULT_INPUT_CAPACITY, spec.max_frames, spec.sample_rate);
        Ok(())
    }
    /// Never called by the engine: the arpeggiator changes events, not audio ([`Arp::run`]).
    fn process(&mut self, _ctx: &mut ProcessContext<'_>) {}
    fn reset(&mut self) {
        self.clear_all();
    }
    fn param(&self, id: ParamId) -> Option<f32> {
        self.settings.normalized(id.0)
    }
    fn set_param(&mut self, id: ParamId, normalized: f32) -> bool {
        self.settings.set_normalized(id.0, normalized)
    }
    fn save_state(&self) -> Vec<u8> {
        serde_json::to_vec(&self.settings).unwrap_or_default()
    }
    fn load_state(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.settings = parse_settings(bytes)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
