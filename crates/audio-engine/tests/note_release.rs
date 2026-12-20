//! Note release ownership through the engine (CORE-09, T-NOTE, ADR 0019): the scheduler attacks
//! only notes it can release, and every channel's note stage gives each attack its instrument got
//! exactly one release, through panics, edits while playing, moved racks and overflow. A probe
//! wraps each channel's instrument and logs every event it receives, so a test sees both what
//! the instrument was told and what it sounded like.

use rawdawg_audio_engine::commands::EngineCommand;
use rawdawg_audio_engine::engine::{Engine, EngineHandle};
use rawdawg_audio_engine::plan::compile;
use rawdawg_dsp::processor::{PrepareError, PrepareSpec, ProcessContext, Processor};
use rawdawg_project::{Command, History, Instance, Note, Project};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::{SampleRate, Tick};
use rawdawg_types::{InstanceId, NoteId, ParamDescriptor, ParamId};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

const SR: SampleRate = SampleRate(48_000);
/// A bar of 4/4 at 120 BPM and 48 kHz.
const BAR: u64 = 96_000;

type Log = Arc<Mutex<Vec<(usize, u64, TimedEvent)>>>;

/// Logs the events its instrument gets (channel index, absolute frame, event), then lets it play.
struct Probe {
    inner: Box<dyn Processor>,
    channel: usize,
    log: Log,
    at: Arc<AtomicU64>,
    /// Whether it says it takes a sender's All Notes Off (CC 123) as their release: `false`
    /// unless a test sets it, so the probe is fed as a hosted plugin is (each note its own
    /// note-off), what the VST3 model below checks.
    takes_cc_123: bool,
    /// Whether it passes on its instrument's ending every note at a hard release
    /// (`silences_at_hard_releases`): `false` unless the rig is native, so the probe is fed as a
    /// hosted plugin is (a note's choke kept through a release it may never get).
    native: bool,
}

impl Processor for Probe {
    fn type_id(&self) -> &'static str {
        // the instrument's own: an unchanged instrument carries over with its probe on a swap
        Processor::type_id(self.inner.as_ref())
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn migrate_from(&mut self, old: &mut dyn Processor) {
        self.inner.migrate_from(old);
    }
    fn descriptors(&self) -> &'static [ParamDescriptor] {
        self.inner.descriptors()
    }
    fn prepare(&mut self, spec: &PrepareSpec) -> Result<(), PrepareError> {
        self.inner.prepare(spec)
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let at = self.at.load(Ordering::Relaxed);
        let mut log = self.log.lock().unwrap();
        for e in ctx.events {
            log.push((self.channel, at + u64::from(e.frame), TimedEvent { frame: 0, ..*e }));
        }
        drop(log);
        self.inner.process(ctx);
    }
    fn reset(&mut self) {
        self.inner.reset();
    }
    fn takes_sender_all_notes_off(&self) -> bool {
        self.takes_cc_123
    }
    fn addresses_notes_by_id(&self) -> bool {
        self.inner.addresses_notes_by_id()
    }
    fn takes_note_wildcards(&self) -> bool {
        self.inner.takes_note_wildcards()
    }
    fn silences_at_hard_releases(&self) -> bool {
        self.native && self.inner.silences_at_hard_releases()
    }
    fn active_voices(&self) -> u32 {
        self.inner.active_voices()
    }
    fn param(&self, id: ParamId) -> Option<f32> {
        self.inner.param(id)
    }
    fn set_param(&mut self, id: ParamId, v: f32) -> bool {
        self.inner.set_param(id, v)
    }
    fn save_state(&self) -> Vec<u8> {
        self.inner.save_state()
    }
    fn load_state(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.inner.load_state(bytes)
    }
}

/// Holds an instrument's place for the moment it is wrapped.
struct Placeholder;

impl Processor for Placeholder {
    fn type_id(&self) -> &'static str {
        "test.placeholder"
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn descriptors(&self) -> &'static [ParamDescriptor] {
        &[]
    }
    fn prepare(&mut self, _spec: &PrepareSpec) -> Result<(), PrepareError> {
        Ok(())
    }
    fn process(&mut self, _ctx: &mut ProcessContext<'_>) {}
    fn reset(&mut self) {}
    fn param(&self, _id: ParamId) -> Option<f32> {
        None
    }
    fn set_param(&mut self, _id: ParamId, _v: f32) -> bool {
        false
    }
    fn save_state(&self) -> Vec<u8> {
        Vec::new()
    }
    fn load_state(&mut self, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

/// An engine playing a project, with every instrument probed.
struct Rig {
    engine: Engine,
    handle: EngineHandle,
    log: Log,
    at: Arc<AtomicU64>,
    live: HashMap<InstanceId, u64>,
    revision: u64,
    max_frames: usize,
    left: Vec<f32>,
    limits: EngineLimits,
    /// The probes pass on their native instruments' hard releases ([`Probe::native`]).
    native: bool,
}

impl Rig {
    fn new(p: &Project, max_frames: usize) -> Self {
        Self::with_limits(p, max_frames, EngineLimits::DEFAULT)
    }

    fn with_limits(p: &Project, max_frames: usize, limits: EngineLimits) -> Self {
        let (engine, handle) = Engine::new(SR, max_frames, &limits);
        let mut rig = Rig { engine, handle, log: Arc::default(), at: Arc::default(), live: HashMap::new(), revision: 0, max_frames, left: Vec::new(), limits, native: false };
        rig.install(p);
        rig
    }

    /// A rig whose probes pass on their native instruments' hard releases.
    fn native(p: &Project, max_frames: usize) -> Self {
        let (engine, handle) = Engine::new(SR, max_frames, &EngineLimits::DEFAULT);
        let mut rig = Rig {
            engine,
            handle,
            log: Arc::default(),
            at: Arc::default(),
            live: HashMap::new(),
            revision: 0,
            max_frames,
            left: Vec::new(),
            limits: EngineLimits::DEFAULT,
            native: true,
        };
        rig.install(p);
        rig
    }

    /// Compile `p` against what plays and swap it in at the next block, as the app does.
    fn install(&mut self, p: &Project) {
        self.revision += 1;
        let out = compile(p, self.revision, self.max_frames, &self.limits, &self.live, &rawdawg_audio_engine::NoAssets).unwrap();
        self.live = out.fingerprints.clone();
        drop(self.engine.install_plan(out.plan));
        for (ci, ch) in self.engine.plan_mut().channels.iter_mut().enumerate() {
            if !ch.processor.as_any_mut().is::<Probe>() {
                let inner = std::mem::replace(&mut ch.processor, Box::new(Placeholder));
                ch.processor = Box::new(Probe { inner, channel: ci, log: self.log.clone(), at: self.at.clone(), takes_cc_123: false, native: self.native });
            }
        }
    }

    fn send(&mut self, c: EngineCommand) {
        self.handle.send(c).unwrap();
    }

    fn block(&mut self, n: usize) {
        let mut l = vec![0.0f32; n];
        let mut r = vec![0.0f32; n];
        self.at.store(self.left.len() as u64, Ordering::Relaxed);
        self.engine.render_block(&mut l, &mut r);
        self.left.extend_from_slice(&l);
    }

    /// Render up to `total` frames in blocks of the sizes `sizes` gives.
    fn run_to(&mut self, total: u64, sizes: &mut dyn FnMut() -> usize) {
        while (self.left.len() as u64) < total {
            let n = sizes().clamp(1, self.max_frames).min((total - self.left.len() as u64) as usize);
            self.block(n);
        }
    }

    fn events(&self, channel: usize) -> Vec<(u64, TimedEvent)> {
        self.log.lock().unwrap().iter().filter(|(c, _, _)| *c == channel).map(|(_, t, e)| (*t, *e)).collect()
    }

    fn ons(&self, channel: usize) -> Vec<(u64, u8)> {
        self.events(channel)
            .into_iter()
            .filter_map(|(t, e)| match e.kind {
                EventKind::NoteOn { pitch, .. } => Some((t, pitch)),
                _ => None,
            })
            .collect()
    }
}

/// The default project (one synth, one bar of 4/4 at 120 BPM, looping) with `notes` (tick,
/// length, pitch) on its channel.
fn project(notes: &[(i64, i64, u8)]) -> Project {
    let mut p = Project::new_default("t", serde_json::json!({}));
    for &(tick, dur, pitch) in notes {
        p.patterns[0].lanes[0].notes.push(Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(tick),
            duration_ticks: Tick(dur),
            pitch,
            velocity: 0.8,
            channel: 0,
        });
    }
    rawdawg_project::validate(&p).unwrap();
    p
}

/// Notes sounding, by (source, id), with their pitch.
type Sounding = BTreeMap<(EventSource, u32), u8>;

/// What an instrument does with the events it gets: notes sounding by (source, id), and the
/// faults: a note-off of no note sounding, a note-on of an id already sounding.
#[derive(Default)]
struct Instrument {
    sounding: BTreeMap<(EventSource, u32), u8>,
    stray_offs: Vec<(u64, TimedEvent)>,
    reused: Vec<(u64, TimedEvent)>,
}

impl Instrument {
    fn play(events: &[(u64, TimedEvent)]) -> Self {
        let mut m = Instrument::default();
        // the notes an all-notes-off ended, and when: the note stage's own release of each (a
        // hosted plugin acts on that one) follows at the same frame, after it in schedule order
        let mut ended: Option<(u64, Sounding)> = None;
        for &(t, e) in events {
            match e.kind {
                EventKind::NoteOn { note_id, pitch, .. } => {
                    if m.sounding.insert((e.source, note_id), pitch).is_some() {
                        m.reused.push((t, e));
                    }
                }
                EventKind::NoteOff { note_id, .. } => {
                    let after_all_off = ended.as_mut().is_some_and(|(at, gone)| *at == t && gone.remove(&(e.source, note_id)).is_some());
                    if m.sounding.remove(&(e.source, note_id)).is_none() && !after_all_off {
                        m.stray_offs.push((t, e));
                    }
                }
                EventKind::AllNotesOff { source } => {
                    let gone: Sounding = m.sounding.iter().filter(|((src, _), _)| source.is_none_or(|s| *src == s)).map(|(k, v)| (*k, *v)).collect();
                    m.sounding.retain(|(src, _), _| source.is_some_and(|s| *src != s));
                    ended = Some((t, gone));
                }
                EventKind::Reset => m.sounding.clear(),
                _ => {}
            }
        }
        m
    }

    fn assert_clean(&self, what: &str) {
        assert!(self.stray_offs.is_empty(), "{what}: note-offs of no sounding note: {:?}", self.stray_offs);
        assert!(self.reused.is_empty(), "{what}: ids reused while sounding: {:?}", self.reused);
    }
}

/// Pattern notes and live input from two sources, with the pedal.
fn busy(rig: &mut Rig, size: usize) {
    let ch = rig.engine.plan().channels[0].id;
    rig.send(EngineCommand::Play);
    let live = |rig: &mut Rig, at: u64, e: TimedEvent| rig.send(EngineCommand::LiveAt { channel: ch, event: e, stream_frame: at });
    live(rig, 1000, TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 72, 0.7));
    live(rig, 1500, TimedEvent::new(0, EventSource::MidiDevice(1), 0, EventKind::Control { cc: 64, value: 1.0 }));
    live(rig, 2000, TimedEvent::note_on(0, EventSource::MidiDevice(1), 0, 7, 48, 0.9));
    live(rig, 30_000, TimedEvent::note_off(0, EventSource::MidiDevice(1), 0, 7, 48));
    live(rig, 40_000, TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 1, 72));
    live(rig, 50_000, TimedEvent::new(0, EventSource::MidiDevice(1), 0, EventKind::PitchBend { value: 0.25 }));
    live(rig, 60_000, TimedEvent::new(0, EventSource::MidiDevice(1), 0, EventKind::Control { cc: 64, value: 0.0 }));
    rig.run_to(2 * BAR + 777, &mut || size);
}

#[test]
fn the_scheduler_attacks_a_note_only_with_its_release_owned() {
    // review 6317198777: 2049 notes start in one block and end in a later one, on five racks (each
    // rack's note stage keeps 512 keys): the scheduler keeps 2048 releases for later, so the
    // 2049th attack is refused (counted), and a panic releases every note it did attack (a VST3
    // plugin takes no all-notes-off)
    let mut p = project(&[]);
    for _ in 0..4 {
        let c = rawdawg_project::Channel {
            id: rawdawg_types::ChannelId::new(),
            name: "more".into(),
            instrument: Instance::native(rawdawg_types::ids::native_types::SYNTH, serde_json::json!({})),
            ..p.channels[0].clone()
        };
        p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: c.id, notes: vec![], controllers: vec![] });
        p.channels.push(c);
    }
    for k in 0..2049usize {
        let note = Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(0),
            duration_ticks: Tick(3000),
            pitch: (k % 128) as u8,
            velocity: 0.8,
            channel: ((k / 128) % 16) as u8,
        };
        p.patterns[0].lanes[k % 5].notes.push(note);
    }
    rawdawg_project::validate(&p).unwrap();
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(10_000, &mut || 256);
    let attacked: usize = (0..5).map(|c| rig.ons(c).len()).sum();
    assert_eq!(attacked, 2048, "an attack with no release owned is refused");
    assert!(rig.engine.status().dropped_events.get() >= 1, "and counted");
    let panic = rig.left.len() as u64;
    rig.send(EngineCommand::Panic { source: None });
    rig.run_to(panic + 4096, &mut || 256);
    let released: usize = (0..5).map(|c| rig.events(c).iter().filter(|(t, e)| *t >= panic && matches!(e.kind, EventKind::NoteOff { .. })).count()).sum();
    assert_eq!(released, attacked, "every attack gets its own release at the panic");
    for c in 0..5 {
        as_vst3(&rig, c).assert_clean(&format!("rack {c}"));
    }
}

#[test]
fn a_rack_plays_at_most_its_ledgers_notes_at_once_and_a_panic_releases_each_once() {
    // 513 scheduled notes
    // sounding at once on one rack, the 513th is refused (counted), never sent; a panic gives
    // each of the 512 its own release, and the schedule's own note-offs, later, reach nothing
    let mut p = project(&[]);
    p.patterns[0].lanes[0].notes = (0..513usize)
        .map(|k| Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(0),
            duration_ticks: Tick(3000),
            pitch: (k % 128) as u8,
            velocity: 0.8,
            channel: (k / 128) as u8,
        })
        .collect();
    rawdawg_project::validate(&p).unwrap();
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(10_000, &mut || 256);
    assert_eq!(rig.ons(0).len(), 512, "the ledger's 512 keys");
    assert!(rig.engine.status().dropped_events.get() >= 1, "the refused one counted");
    let panic = rig.left.len() as u64;
    rig.send(EngineCommand::Panic { source: None });
    rig.run_to(panic + 96_000, &mut || 256);
    let offs: Vec<u64> = rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. })).map(|(t, _)| *t).collect();
    assert_eq!(offs.len(), 512, "one release each, none for the refused attack");
    assert!(offs.iter().all(|t| (panic..panic + 256).contains(t)), "all at the panic");
    as_vst3(&rig, 0).assert_clean("the rack");
}

#[test]
fn a_panic_of_one_rack_releases_its_notes_once_and_leaves_other_racks_playing() {
    // review 6355865288 (1): rack A plays three notes, rack B a long one; a panic of rack A alone
    // (an all-notes-off sent to it live) gives each of A's notes still sounding its own release
    // there (a hosted plugin acts on that one), and none again at its scheduled end; B's note
    // plays to its own end
    {
        let what = "a panic of rack A";
        let p = two_racks();
        let a = p.channels[0].id;
        let mut rig = Rig::new(&p, 256);
        rig.send(EngineCommand::Play);
        rig.run_to(20_000, &mut || 256);
        let panic = rig.left.len() as u64;
        rig.send(EngineCommand::Live { channel: a, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None }) });
        // (past every scheduled end, tick 3000, before the pattern's next pass at tick 3840)
        rig.run_to(90_000, &mut || 256);
        let at_panic = rig.events(0).iter().filter(|(t, e)| (panic..panic + 256).contains(t) && matches!(e.kind, EventKind::NoteOff { .. })).count();
        assert_eq!(at_panic, 3, "{what}: each of its three notes released there");
        let vst3 = as_vst3(&rig, 0);
        vst3.assert_clean(&format!("{what}, rack A"));
        assert!(vst3.sounding.is_empty(), "{what}: nothing of rack A sounds on in a plugin that takes no all-notes-off: {:?}", vst3.sounding);
        assert!(rig.events(0).iter().all(|(t, e)| *t < panic + 256 || !matches!(e.kind, EventKind::NoteOff { .. })), "{what}: no release of rack A after the panic's block");
        let b_offs: Vec<u64> = rig.events(1).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. })).map(|(t, _)| *t).collect();
        assert_eq!(b_offs.len(), 1, "{what}: rack B's note released once");
        assert!(b_offs[0] > panic + 40_000, "{what}: at its own end ({}), not at rack A's panic ({panic})", b_offs[0]);
        as_vst3(&rig, 1).assert_clean(&format!("{what}, rack B"));
    }
}

/// Rack A (the default synth, row 0) with a note that ends at tick 960 and two that sound past
/// tick 1600; rack B (a synth, row 1) with a note that sounds past it too.
fn two_racks() -> Project {
    let note = |tick: i64, dur: i64, pitch: u8| Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(tick),
        duration_ticks: Tick(dur),
        pitch,
        velocity: 0.8,
        channel: 0,
    };
    let mut p = project(&[]);
    p.patterns[0].lanes[0].notes = vec![note(0, 960, 60), note(0, 3000, 64), note(0, 3000, 67)];
    let b = rawdawg_project::Channel {
        id: rawdawg_types::ChannelId::new(),
        name: "B".into(),
        color: None,
        instrument: Instance::native(rawdawg_types::ids::native_types::SYNTH, serde_json::json!({})),
        gain_db: rawdawg_types::units::Db::UNITY,
        pan: rawdawg_types::units::Pan::CENTER,
        mute: false,
        solo: false,
        mixer_id: p.channels[0].mixer_id,
    };
    p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: b.id, notes: vec![note(0, 3000, 48)], controllers: vec![] });
    p.channels.push(b);
    rawdawg_project::validate(&p).unwrap();
    p
}

/// What instrument `probe` (by the row it was built at) did with its events as a VST3 plugin
/// does: it takes no all-notes-off, so only each note's own note-off ends it.
fn as_vst3(rig: &Rig, probe: usize) -> Instrument {
    let events: Vec<(u64, TimedEvent)> = rig.events(probe).into_iter().filter(|(_, e)| !matches!(e.kind, EventKind::AllNotesOff { .. } | EventKind::Reset)).collect();
    Instrument::play(&events)
}

#[test]
fn a_moved_rack_gets_its_own_note_offs_and_a_removed_ones_go_to_no_other() {
    // review 6317460712 (1): rack A moves below rack B (or is removed) while its notes sound; a
    // key ends at its time after that, and a panic ends the rest. Each note-off reaches the
    // instrument (and note stage) that started the note, which as a VST3 plugin takes no
    // all-notes-off: nothing is left sounding and no instrument gets another one's note-off
    {
        for remove in [false, true] {
            let what = if remove { "removed" } else { "moved" };
            let mut p = two_racks();
            let a = p.channels[0].id;
            let mut rig = Rig::new(&p, 256);
            rig.send(EngineCommand::Play);
            rig.run_to(10_000, &mut || 256);
            let edit = if remove { Command::RemoveChannel { id: a } } else { Command::MoveChannel { id: a, to_index: 1 } };
            History::new().apply(&mut p, edit).unwrap();
            rig.install(&p);
            rig.run_to(40_000, &mut || 256);
            rig.send(EngineCommand::Panic { source: None });
            rig.run_to(44_096, &mut || 256);
            let b = as_vst3(&rig, 1);
            b.assert_clean(&format!("{what}: rack B"));
            assert!(b.sounding.is_empty(), "{what}: rack B's key ended: {:?}", b.sounding);
            if !remove {
                let a = as_vst3(&rig, 0);
                a.assert_clean(&format!("{what}: rack A"));
                assert!(a.sounding.is_empty(), "{what}: every note of rack A ended by its own note-off: {:?}", a.sounding);
                let ends: Vec<u64> = rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { pitch: 60, .. })).map(|(t, _)| *t).collect();
                assert_eq!(ends, [24_000], "{what}: the note that ends at tick 960 ends there, in its new row");
            }
        }
    }
}

#[test]
fn an_edit_while_playing_never_gives_a_sounding_notes_id_to_another() {
    // review 6318754212 (1): two C4s on one MIDI channel, ticks 0–2000 and 300–2600. The first
    // is deleted while it sounds, before the second starts: the edited schedule's first note is
    // the second one. Each attack keeps its own id, so the first's release at tick 2000 ends
    // the first and the second plays to tick 2600
    {
        {
            let what = "an edit while playing";
            let c4 = |tick: i64, end: i64| Note {
                unlatch_keeps: false,
                unlatch_spares_steps: false,
                unlatch: None,
                order: None,
                choke: None,
                id: NoteId::new(),
                tick: Tick(tick),
                duration_ticks: Tick(end - tick),
                pitch: 60,
                velocity: 0.8,
                channel: 0,
            };
            let mut p = project(&[]);
            p.patterns[0].lanes[0].notes = vec![c4(0, 2000), c4(300, 2600)];
            rawdawg_project::validate(&p).unwrap();
            let mut rig = Rig::new(&p, 256);
            rig.send(EngineCommand::Play);
            rig.run_to(5_000, &mut || 256);
            p.patterns[0].lanes[0].notes.remove(0);
            rig.install(&p);
            rig.run_to(70_000, &mut || 256);
            let events = rig.events(0);
            let model = Instrument::play(&events);
            model.assert_clean(what);
            assert!(model.sounding.is_empty(), "{what}: both ended: {:?}", model.sounding);
            let id_at = |frame: u64, on: bool| {
                events.iter().find_map(|(t, e)| match e.kind {
                    EventKind::NoteOn { note_id, .. } if on && *t == frame => Some(note_id),
                    EventKind::NoteOff { note_id, .. } if !on && *t == frame => Some(note_id),
                    _ => None,
                })
            };
            let (first, second) = (id_at(0, true).expect("first attack"), id_at(7_500, true).expect("second attack"));
            assert_ne!(first, second, "{what}: the second attack has an id of its own");
            assert_eq!(id_at(50_000, false), Some(first), "{what}: the first's release at tick 2000 ends the first");
            assert_eq!(id_at(65_000, false), Some(second), "{what}: the second plays to tick 2600");
        }
    }
}

/// Send `events` live to channel `ch`, 128 a block (the engine holds 256 live events at most; a
/// source flooding it past that is cancelled).
fn send_live(rig: &mut Rig, ch: rawdawg_types::ChannelId, events: impl IntoIterator<Item = TimedEvent>) {
    for (k, event) in events.into_iter().enumerate() {
        rig.send(EngineCommand::Live { channel: ch, event });
        if k % 128 == 127 {
            let at = rig.left.len() as u64;
            rig.run_to(at + 256, &mut || 256);
        }
    }
}

#[test]
fn a_rack_refuses_live_keys_beyond_its_ledger_and_releases_the_rest_once() {
    // reviews 6324898078, 6325258161, 6325509934: 513 live keys over five MIDI channels. The 513th
    // is refused (counted) and neither it nor its key-up reaches the instrument; a plan swap
    // while they sound ends nothing; every other key-up ends its note
    let n = rawdawg_audio_engine::note_stage::LEDGER_KEYS as u32 + 1;
    let key = |k: u32| ((k / 128) as u8, k + 1, (k % 128) as u8);
    let mut p = project(&[]);
    let ch = p.channels[0].id;
    let src = EventSource::MidiDevice(1);
    let mut rig = Rig::new(&p, 256);
    send_live(&mut rig, ch, (0..n).map(|k| TimedEvent::note_on(0, src, key(k).0, key(k).1, key(k).2, 0.05)));
    rig.run_to(10_000, &mut || 256);
    assert_eq!(rig.ons(0).len(), n as usize - 1, "every key but the 513th plays");
    assert!(rig.engine.status().dropped_events.get() >= 1, "the refused key is counted");
    p.channels[0].gain_db = rawdawg_types::units::Db(-3.0);
    rig.install(&p);
    rig.run_to(20_000, &mut || 256);
    assert!(!rig.events(0).iter().any(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. } | EventKind::AllNotesOff { .. })), "the swap ends nothing");
    let up = rig.left.len() as u64;
    send_live(&mut rig, ch, (0..n).map(|k| TimedEvent::note_off(0, src, key(k).0, key(k).1, key(k).2)));
    rig.run_to(up + BAR, &mut || 256);
    let model = Instrument::play(&rig.events(0));
    model.assert_clean("overflow");
    assert!(model.sounding.is_empty(), "{:?}", model.sounding);
    assert!(
        !rig.events(0).iter().any(|(_, e)| matches!(e.kind, EventKind::NoteOn { note_id, .. } | EventKind::NoteOff { note_id, .. } if note_id == n)),
        "the 513th never reaches the instrument"
    );
    assert_eq!(rawdawg_dsp::math::peak(&rig.left[(up + BAR / 2) as usize..]), 0.0, "the synth falls silent");
}

#[test]
fn the_instrument_gets_the_same_events_and_sound_at_any_block_size() {
    let p = project(&[(0, 960, 60), (480, 960, 64), (1920, 480, 67)]);
    let play = |size: usize| {
        let mut rig = Rig::new(&p, 1024);
        busy(&mut rig, size);
        (rig.events(0), rig.left)
    };
    let reference = play(256);
    assert!(reference.0.len() >= 20);
    for size in [64, 1000] {
        let got = play(size);
        assert_eq!(got.0, reference.0, "blocks of {size}: the same events");
        assert!(got.1 == reference.1, "blocks of {size}: the same sound, bit for bit");
    }
}

#[test]
fn a_full_ledger_and_its_panic_allocate_nothing_in_the_audio_path() {
    let p = project(&[]);
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p, 256);
    let src = EventSource::MidiDevice(1);
    send_live(&mut rig, ch, (0..512u32).map(|k| TimedEvent::note_on(0, src, (k / 128) as u8, k + 1, (k % 128) as u8, 0.05)));
    rig.run_to(5_000, &mut || 256);
    // (the probe logs, which allocates: measured without it)
    let node = &mut rig.engine.plan_mut().channels[0].processor;
    let probe = std::mem::replace(node, Box::new(Placeholder));
    rig.send(EngineCommand::Panic { source: None });
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let ((), allocs) = measure_rt(|| {
        for _ in 0..4 {
            rig.engine.render_block(&mut l, &mut r);
        }
    });
    assert_eq!(allocs, 0);
    assert_eq!(rig.engine.plan().channels[0].notes.keys_held(), 0, "the panic gave every key up");
    rig.engine.plan_mut().channels[0].processor = probe;
}

#[test]
fn a_senders_all_notes_off_reaches_an_instrument_that_takes_it_and_becomes_note_offs_for_another() {
    // review 6359260330 (1): the engine tells each channel's note stage what its instrument
    // takes, every block. A native synth takes a sender's CC 123 as one release of its notes on
    // that MIDI channel: it gets the CC 123 and no note-off of the stage's for those keys; an
    // instrument that does not (a hosted plugin) gets a note-off for each, oldest press first,
    // and no CC 123
    let p = project(&[]);
    let mut probe = Rig::new(&p, 256);
    assert!(probe.engine.plan_mut().channels[0].processor.as_any_mut().downcast_mut::<Probe>().unwrap().inner.takes_sender_all_notes_off(), "the native synth takes it");
    for takes in [true, false] {
        let mut rig = Rig::new(&p, 256);
        rig.engine.plan_mut().channels[0].processor.as_any_mut().downcast_mut::<Probe>().unwrap().takes_cc_123 = takes;
        let ch = p.channels[0].id;
        let dev = EventSource::MidiDevice(0);
        rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, dev, 0, 1, 60, 0.8) });
        rig.run_to(1024, &mut || 256);
        rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, dev, 0, 2, 64, 0.8) });
        rig.run_to(2048, &mut || 256);
        rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::new(0, dev, 0, EventKind::Control { cc: 123, value: 0.0 }) });
        rig.run_to(3072, &mut || 256);
        rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_off(0, dev, 0, 1, 60) });
        rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_off(0, dev, 0, 2, 64) });
        rig.run_to(8192, &mut || 256);
        let ends: Vec<EventKind> =
            rig.events(0).into_iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. } | EventKind::Control { cc: 123, .. })).map(|(_, e)| e.kind).collect();
        if takes {
            assert!(matches!(ends.as_slice(), [EventKind::Control { cc: 123, .. }]), "the CC 123 alone: {ends:?}");
        } else {
            assert!(matches!(ends.as_slice(), [EventKind::NoteOff { pitch: 60, .. }, EventKind::NoteOff { pitch: 64, .. }]), "C4's note-off, then E4's: {ends:?}");
        }
    }
}

/// Rack A and three more play 2048 long notes from tick 12 (frame 300) to tick 3012, 512 each,
/// the k-th on MIDI channel `(k / 128) % 16`: every place the scheduler has. A fifth rack has a
/// note at tick 1000 (frame 25 000) for 500 ticks, which finds a place only once some are freed.
fn five_racks() -> Project {
    racks_after(0)
}

/// [`five_racks`] after `empty` racks with no notes: rack A is rack `empty`, the fifth rack is
/// rack `empty + 4`.
fn racks_after(empty: usize) -> Project {
    let mut p = project(&[]);
    for _ in 0..4 + empty {
        let c = rawdawg_project::Channel {
            id: rawdawg_types::ChannelId::new(),
            name: "more".into(),
            instrument: Instance::native(rawdawg_types::ids::native_types::SYNTH, serde_json::json!({})),
            ..p.channels[0].clone()
        };
        p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: c.id, notes: vec![], controllers: vec![] });
        p.channels.push(c);
    }
    for k in 0..2048usize {
        let note = Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(12),
            duration_ticks: Tick(3000),
            pitch: (k % 128) as u8,
            velocity: 0.8,
            channel: ((k / 128) % 16) as u8,
        };
        p.patterns[0].lanes[empty + k % 4].notes.push(note);
    }
    // the fifth rack's note: tick 1000 (frame 25 000) for 500 ticks, over several blocks
    p.patterns[0].lanes[empty + 4].notes.push(Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(1000),
        duration_ticks: Tick(500),
        pitch: 72,
        velocity: 0.8,
        channel: 0,
    });
    rawdawg_project::validate(&p).unwrap();
    p
}

#[test]
fn a_panic_of_one_rack_frees_its_notes_places_for_the_schedule_at_once() {
    // review 6359260330 (3): 2048 long notes over four racks (512 each, from tick 12, frame 300)
    // fill the scheduler's places; rack A's panic (an all-notes-off sent to it alone) ends its
    // 512 at once, so a long note on a fifth rack, after the panic but before their scheduled
    // ends, finds a place and plays (each of A's notes released once, at the panic). The panic
    // comes later, or timed in the very block that attacks A's notes, after them
    let p = five_racks();
    let a = p.channels[0].id;
    let all_notes_off = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None });
    for panic in [None, Some(false), Some(true)] {
        let what = format!("panic {panic:?} (timed in the attacks' block: Some(true))");
        let mut rig = Rig::new(&p, 256);
        rig.send(EngineCommand::Play);
        if panic == Some(true) {
            // in the block of frames 256 to 512, after the attacks at frame 300
            rig.send(EngineCommand::LiveAt { channel: a, event: all_notes_off, stream_frame: 400 });
        }
        rig.run_to(10_000, &mut || 256);
        assert_eq!((0..4).map(|c| rig.ons(c).len()).sum::<usize>(), 2048, "{what}: every place taken");
        let at = if panic == Some(true) { 400 } else { rig.left.len() as u64 };
        if panic == Some(false) {
            rig.send(EngineCommand::Live { channel: a, event: all_notes_off });
        }
        // (before every scheduled end, tick 3012 = frame 75 300)
        rig.run_to(60_000, &mut || 256);
        let fifth = rig.ons(4);
        if panic.is_none() {
            assert!(fifth.is_empty(), "without the panic every place is still taken: {fifth:?}");
            continue;
        }
        assert_eq!(fifth.len(), 1, "{what}: the fifth rack's note finds a place A's notes left: {fifth:?}");
        assert!((25_000..25_256).contains(&fifth[0].0), "{what}: at its time: {fifth:?}");
        let offs: Vec<u64> = rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. })).map(|(t, _)| *t).collect();
        assert_eq!(offs.len(), 512, "{what}: each of A's notes released once");
        assert!(offs.iter().all(|t| (at..at + 256).contains(t)), "{what}: at the panic ({at}): {:?}", &offs[..4]);
        rig.run_to(100_000, &mut || 256);
        assert_eq!(rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. })).count(), 512, "{what}: and never again");
        assert!(
            rig.events(4).iter().any(|(t, e)| matches!(e.kind, EventKind::NoteOff { .. }) && (37_000..37_756).contains(t)),
            "{what}: the fifth rack's note ends at its own end"
        );
        for c in 0..5 {
            as_vst3(&rig, c).assert_clean(&format!("{what}, rack {c}"));
        }
    }
}

#[test]
fn a_timed_panic_of_one_rack_ends_only_what_sounds_at_its_frame_and_only_while_it_stands() {
    // review 6360404367: notes around a rack-local all-notes-off timed for frame 25 800 (offset
    // 200 of the block from 25 600): a note carried in that ends at 25 650, one attacked and
    // released before the panic (25 625 to 25 675), one attacked before it at 25 700 and due to
    // end at 30 700, and one from 22 500 to 32 500. (1) The panic stands: the first two end at
    // their own frames, the last two at the panic, once. (2) A panic of the whole graph, or a
    // rack panic at the block's first frame, takes the timed one away: what sounds at 25 600
    // ends there, and the notes attacked after it end at their own frames (25 675 and 30 700).
    // The same at any block size.
    let p = project(&[(1000, 26, 60), (1025, 2, 62), (1028, 200, 64), (900, 400, 67)]);
    let rack = p.channels[0].id;
    let timed = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None });
    let run = |size: usize, purge: Option<bool>| {
        let mut rig = Rig::new(&p, 256);
        rig.send(EngineCommand::Play);
        rig.run_to(25_600, &mut || size);
        rig.send(EngineCommand::LiveAt { channel: rack, event: timed, stream_frame: 25_800 });
        match purge {
            Some(false) => rig.send(EngineCommand::Panic { source: None }),
            Some(true) => rig.send(EngineCommand::Live { channel: rack, event: TimedEvent::new(0, EventSource::Preview, 0, EventKind::AllNotesOff { source: None }) }),
            None => {}
        }
        rig.run_to(40_000, &mut || size);
        rig.events(0)
            .into_iter()
            .filter_map(|(t, e)| match e.kind {
                EventKind::NoteOn { pitch, .. } if t >= 25_600 => Some((t, true, pitch)),
                EventKind::NoteOff { pitch, .. } => Some((t, false, pitch)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let sorted = |mut v: Vec<(u64, bool, u8)>| {
        v.sort();
        v
    };
    let stands = sorted(run(256, None));
    assert_eq!(
        stands,
        sorted(vec![(25_625, true, 62), (25_650, false, 60), (25_675, false, 62), (25_700, true, 64), (25_800, false, 64), (25_800, false, 67)]),
        "the panic stands"
    );
    for purge in [Some(false), Some(true)] {
        let got = sorted(run(256, purge));
        assert_eq!(
            got,
            sorted(vec![(25_600, false, 60), (25_600, false, 67), (25_625, true, 62), (25_675, false, 62), (25_700, true, 64), (30_700, false, 64)]),
            "the timed panic taken away ({purge:?}: by a second rack panic: true)"
        );
    }
    for purge in [None, Some(false), Some(true)] {
        let at_256 = sorted(run(256, purge));
        for size in [128, 64] {
            assert_eq!(sorted(run(size, purge)), at_256, "{purge:?}: blocks of {size} as of 256");
        }
    }
}

#[test]
fn a_replaced_instrument_gets_no_release_of_a_note_it_never_started() {
    // review 6365105478 (1): a long sequenced C4 sounds on a rack whose instrument is then
    // replaced (or rebuilt); a live C4 is held on the same MIDI channel. The sequenced note's
    // release belonged to the instrument that got its attack, which is gone: none reaches the
    // new one, which (a plugin that takes only MIDI) would take it for the live C4. The live C4
    // ends at its own key-up, once. A reordered rack keeps its instrument and its releases
    // (`a_moved_rack_gets_its_own_note_offs_and_a_removed_ones_go_to_no_other`)
    for rebuild in [false, true] {
        let what = if rebuild { "rebuilt" } else { "replaced" };
        let mut p = project(&[(0, 3000, 60)]);
        let ch = p.channels[0].id;
        let mut rig = Rig::new(&p, 256);
        rig.send(EngineCommand::Play);
        rig.run_to(10_000, &mut || 256);
        assert_eq!(rig.ons(0), [(0, 60)], "{what}: the sequenced C4 sounds");
        if rebuild {
            // the same instrument with another stored state: built afresh, nothing carried
            p.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { name: "rebuilt".into(), ..Default::default() }).unwrap();
        } else {
            let instance = Instance::native(rawdawg_types::ids::native_types::SYNTH, serde_json::json!({}));
            History::new().apply(&mut p, Command::SetInstrument { channel_id: ch, instance }).unwrap();
        }
        rig.install(&p);
        rig.run_to(10_240, &mut || 256);
        let swapped = rig.left.len() as u64;
        let key = |rig: &mut Rig, at: u64, e: TimedEvent| rig.send(EngineCommand::LiveAt { channel: ch, event: e, stream_frame: at });
        let dev = EventSource::MidiDevice(0);
        key(&mut rig, 20_000, TimedEvent::note_on(0, dev, 0, 9, 60, 0.8));
        key(&mut rig, 90_000, TimedEvent::note_off(0, dev, 0, 9, 60));
        // (the pattern's bar loops at 96 000)
        rig.run_to(95_000, &mut || 256);
        // what the new instrument got for C4 on MIDI channel 0, as a plugin that takes only MIDI
        // sees it: by key and channel, whoever sent it
        let c4: Vec<(u64, &str)> = rig
            .events(0)
            .into_iter()
            .filter(|(t, e)| *t >= swapped && e.channel == 0)
            .filter_map(|(t, e)| match e.kind {
                EventKind::NoteOn { pitch: 60, .. } => Some((t, "on")),
                EventKind::NoteOff { pitch: 60, .. } => Some((t, "off")),
                _ => None,
            })
            .collect();
        assert_eq!(c4, [(20_000, "on"), (90_000, "off")], "{what}: the live C4 plays to its own key-up, and nothing else ends it");
    }
}

/// A synth parameter to stage changes of (voice mode, at its default: poly).
fn voice_mode(value: f32) -> TimedEvent {
    TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: ParamId(rawdawg_synthesizer::params::VOICE_MODE), value })
}

#[test]
fn a_panic_reaches_a_full_rack_in_its_own_block() {
    // review 6365889652 (1): a rack whose stage takes 16 events a block plays 16 long sequenced
    // notes and a live key; in one block 16 parameter changes fill its stage (a cancellation
    // keeps them), then Panic. The panic has a place of its own: it reaches the rack in that
    // block, and the rack's note stage releases every note there, the live key's included. The
    // schedule's own releases would have filled the stage before it, putting it off a block
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let p = project(&(0..16u8).map(|k| (0, 3000, 48 + k)).collect::<Vec<_>>());
    let ch = p.channels[0].id;
    let mut rig = Rig::with_limits(&p, 256, limits);
    rig.send(EngineCommand::Play);
    rig.run_to(2_048, &mut || 256);
    assert_eq!(rig.ons(0).len(), 16, "the 16 sequenced notes sound");
    rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 72, 0.8) });
    rig.run_to(4_096, &mut || 256);
    let panic = rig.left.len() as u64;
    for _ in 0..16 {
        rig.send(EngineCommand::Live { channel: ch, event: voice_mode(0.0) });
    }
    rig.send(EngineCommand::Panic { source: None });
    rig.run_to(panic + 256, &mut || 256);
    let events = rig.events(0);
    assert!(events.iter().any(|(t, e)| *t == panic && matches!(e.kind, EventKind::AllNotesOff { source: None })), "the panic reaches the rack in its own block");
    let ended: Vec<u8> = events
        .iter()
        .filter(|(t, _)| *t == panic)
        .filter_map(|(_, e)| match e.kind {
            EventKind::NoteOff { pitch, .. } => Some(pitch),
            _ => None,
        })
        .collect();
    assert_eq!(ended.len(), 17, "every note ends at the panic, the live key's included: {ended:?}");
    assert!(ended.contains(&72));
    rig.run_to(panic + 96_000, &mut || 256);
    as_vst3(&rig, 0).assert_clean("the rack");
}

#[test]
fn a_hold_pedals_lift_that_meets_a_full_stage_is_owed_not_dropped() {
    // review 6365889652 (3): a device holds sostenuto (CC 66, or hold 2, CC 69) over a released
    // C4; in one block 16 controllers of its fill the rack's stage, then it lifts the pedal. The
    // lift is a release: owed to the next block, never dropped, so a plugin that takes the
    // pedal lets C4 go
    for cc in [64u8, 66, 69] {
        let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
        let p = project(&[]);
        let ch = p.channels[0].id;
        let mut rig = Rig::with_limits(&p, 256, limits);
        let dev = EventSource::MidiDevice(0);
        let live = |rig: &mut Rig, e: TimedEvent| rig.send(EngineCommand::Live { channel: ch, event: e });
        live(&mut rig, TimedEvent::new(0, dev, 0, EventKind::Control { cc, value: 1.0 }));
        live(&mut rig, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8));
        rig.run_to(1_024, &mut || 256);
        live(&mut rig, TimedEvent::note_off(0, dev, 0, 1, 60));
        rig.run_to(2_048, &mut || 256);
        for k in 0..16 {
            live(&mut rig, TimedEvent::new(0, dev, 0, EventKind::Control { cc: 1, value: k as f32 / 16.0 }));
        }
        live(&mut rig, TimedEvent::new(0, dev, 0, EventKind::Control { cc, value: 0.0 }));
        rig.run_to(4_096, &mut || 256);
        let lifts = rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::Control { cc: c, value } if c == cc && value < 0.5)).count();
        assert_eq!(lifts, 1, "CC {cc}: the lift reaches the instrument");
    }
}

#[test]
fn a_panic_of_the_whole_graph_stands_through_a_racks_own_panic_later_in_its_block() {
    // review 6366759220 (1): a sequenced C4 and a device's live C5 sound; in one block a panic
    // of the whole graph and a rack panic timed 64 frames into it, in either order. The panic
    // of the whole graph ends both at the block's first frame: the rack panic later in the
    // block does not take it away (it did, and both played on to frame 64), and one sent before
    // it is covered by it
    for graph_first in [true, false] {
        let what = if graph_first { "graph panic first" } else { "rack panic first" };
        let p = project(&[(0, 3000, 60)]);
        let ch = p.channels[0].id;
        let mut rig = Rig::new(&p, 256);
        rig.send(EngineCommand::Play);
        rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 72, 0.8) });
        rig.run_to(4_096, &mut || 256);
        let panic = rig.left.len() as u64;
        let rack = EngineCommand::LiveAt { channel: ch, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None }), stream_frame: panic + 64 };
        if graph_first {
            rig.send(EngineCommand::Panic { source: None });
            rig.send(rack);
        } else {
            rig.send(rack);
            rig.send(EngineCommand::Panic { source: None });
        }
        rig.run_to(panic + 256, &mut || 256);
        let events = rig.events(0);
        assert!(events.iter().any(|(t, e)| *t == panic && matches!(e.kind, EventKind::AllNotesOff { source: None })), "{what}: the panic reaches the rack at its frame");
        let mut ended: Vec<(u64, u8)> = events
            .iter()
            .filter_map(|(t, e)| match e.kind {
                EventKind::NoteOff { pitch, .. } => Some((*t, pitch)),
                _ => None,
            })
            .collect();
        ended.sort();
        assert_eq!(ended, [(panic, 60), (panic, 72)], "{what}: both notes end at the panic, once");
        rig.run_to(panic + 96_000, &mut || 256);
        as_vst3(&rig, 0).assert_clean(what);
    }
}

/// The frames the rack's instrument got All Sound Off (CC 120) at.
fn sound_offs(rig: &Rig) -> Vec<u64> {
    rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::Control { cc: 120, .. })).map(|(t, _)| *t).collect()
}

/// The frames the rack's instrument got a note-on of `pitch` at.
fn attacks(rig: &Rig, pitch: u8) -> Vec<u64> {
    rig.ons(0).into_iter().filter(|(_, k)| *k == pitch).map(|(t, _)| t).collect()
}

#[test]
fn all_sound_off_that_meets_a_full_stage_is_owed_to_its_rack() {
    // review 6366759220 (2): device A holds C4; in one block 16 controllers of device B fill
    // the rack's stage, then B sends All Sound Off (CC 120) and A presses E4. The CC 120 ends
    // every sender's notes on its MIDI channel, A's C4 included: it is owed to the rack, first
    // in the next block, never dropped (it was). A's E4, sent after it, waits behind it (it
    // was dropped, the stage being full) and plays
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let p = project(&[]);
    let ch = p.channels[0].id;
    let mut rig = Rig::with_limits(&p, 256, limits);
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let live = |rig: &mut Rig, e: TimedEvent| rig.send(EngineCommand::Live { channel: ch, event: e });
    live(&mut rig, TimedEvent::note_on(0, a, 0, 1, 60, 0.8));
    rig.run_to(2_048, &mut || 256);
    for k in 0..16 {
        live(&mut rig, TimedEvent::new(0, b, 0, EventKind::Control { cc: 1, value: k as f32 / 16.0 }));
    }
    live(&mut rig, TimedEvent::new(0, b, 0, EventKind::Control { cc: 120, value: 0.0 }));
    live(&mut rig, TimedEvent::note_on(0, a, 0, 2, 64, 0.8));
    rig.run_to(4_096, &mut || 256);
    assert_eq!(sound_offs(&rig), [2_304], "the CC 120 reaches the rack, first in the next block");
    assert_eq!(attacks(&rig, 64), [2_304], "A's E4 waits behind it and plays");
    let e4 = rig.events(0).iter().position(|(_, e)| matches!(e.kind, EventKind::NoteOn { pitch: 64, .. })).unwrap();
    let off = rig.events(0).iter().position(|(_, e)| matches!(e.kind, EventKind::Control { cc: 120, .. })).unwrap();
    assert!(off < e4, "after the CC 120, which does not end it");
    assert!(rig.left[3_840..].iter().any(|s| s.abs() > 0.001), "E4 sounds");
    // the ledger gave A's C4 up at the CC 120, with its own note-off there: its key-up later
    // reaches no one, E4's does
    live(&mut rig, TimedEvent::note_off(0, a, 0, 1, 60));
    live(&mut rig, TimedEvent::note_off(0, a, 0, 2, 64));
    rig.run_to(5_120, &mut || 256);
    let offs: Vec<(u64, u8)> = rig
        .events(0)
        .iter()
        .filter_map(|(t, e)| match e.kind {
            EventKind::NoteOff { pitch, .. } => Some((*t, pitch)),
            _ => None,
        })
        .collect();
    assert!(offs.len() == 2 && offs[0] == (2_304, 60) && offs[1].0 >= 4_096 && offs[1].1 == 64, "C4 ends at the CC 120, E4 at its key-up: {offs:?}");
}

#[test]
fn all_sound_off_stays_when_its_sender_goes_away_before_it_plays() {
    // review 6366759220 (2): device A holds C4; device B sends All Sound Off (CC 120) timed 128
    // frames into this block (or 1 024: a later block), then B goes away (a cancellation of B),
    // then B (back) presses D4. The cancellation ends B's notes only; the CC 120 ends A's C4
    // too: it stays (it was purged with B's input, leaving C4 sounding). D4, sent after the
    // cancellation, waits for the CC 120 it kept, so it is not ended by it
    for later in [128u64, 1_024] {
        let p = project(&[]);
        let ch = p.channels[0].id;
        let mut rig = Rig::new(&p, 256);
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, a, 0, 1, 60, 0.8) });
        rig.run_to(4_096, &mut || 256);
        let at = rig.left.len() as u64 + later;
        rig.send(EngineCommand::LiveAt { channel: ch, event: TimedEvent::new(0, b, 0, EventKind::Control { cc: 120, value: 0.0 }), stream_frame: at });
        rig.send(EngineCommand::Panic { source: Some(b) });
        rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, b, 0, 2, 62, 0.8) });
        rig.run_to(8_192, &mut || 256);
        assert_eq!(sound_offs(&rig), [at], "+{later}: the CC 120 plays at its frame");
        let d4 = attacks(&rig, 62);
        assert!(d4.len() == 1 && d4[0] >= at, "+{later}: D4 plays once, from the CC 120 on: {d4:?}");
        let e = rig.events(0);
        let off = e.iter().position(|(_, e)| matches!(e.kind, EventKind::Control { cc: 120, .. })).unwrap();
        let on = e.iter().position(|(_, e)| matches!(e.kind, EventKind::NoteOn { pitch: 62, .. })).unwrap();
        assert!(off < on, "+{later}: after the CC 120");
        assert!(rig.left[7_936..].iter().any(|s| s.abs() > 0.001), "+{later}: D4 sounds");
    }
}

#[test]
fn all_sound_off_that_meets_a_full_hold_is_owed_to_its_rack() {
    // review 6366759220 (2): device A holds C4; the engine's hold of timed input is full with
    // controllers due later when device B sends All Sound Off (CC 120) due at 2 000. The CC 120 is
    // owed to its rack instead of dropped, and ends A's C4 in the next block. Review 6381624428
    // (1): B holds D4 on the other rack, and a third device fills the hold. B is not cancelled for
    // it (which ended B's notes on every rack): D4 sounds on to B's own key-up. Of A's keys held
    // for later, E4 due at 1 500, which the CC 120 would have ended at its frame, never starts (it
    // would start after the CC 120 moved before it, and sound on); G4 due at 2 500, after it,
    // plays at its time
    let p = two_racks();
    let (ch, other) = (p.channels[0].id, p.channels[1].id);
    let mut rig = Rig::new(&p, 256);
    let (a, b, c) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1), EventSource::MidiDevice(2));
    rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, a, 0, 1, 60, 0.8) });
    rig.send(EngineCommand::Live { channel: other, event: TimedEvent::note_on(0, b, 0, 9, 62, 0.8) });
    rig.run_to(1_024, &mut || 256);
    rig.send(EngineCommand::LiveAt { channel: ch, event: TimedEvent::note_on(0, a, 0, 2, 64, 0.8), stream_frame: 1_500 });
    rig.send(EngineCommand::LiveAt { channel: ch, event: TimedEvent::note_on(0, a, 0, 3, 67, 0.8), stream_frame: 2_500 });
    for k in 0..rawdawg_audio_engine::engine::MAX_PENDING_LIVE - 2 {
        rig.send(EngineCommand::LiveAt { channel: ch, event: TimedEvent::new(0, c, 0, EventKind::Control { cc: 1, value: 0.5 }), stream_frame: 50_000 + k as u64 });
    }
    rig.send(EngineCommand::LiveAt { channel: ch, event: TimedEvent::new(0, b, 0, EventKind::Control { cc: 120, value: 0.0 }), stream_frame: 2_000 });
    rig.run_to(3_072, &mut || 256);
    rig.send(EngineCommand::Live { channel: other, event: TimedEvent::note_off(0, b, 0, 9, 62) });
    rig.run_to(4_096, &mut || 256);
    assert_eq!(sound_offs(&rig), [1_280], "the CC 120 reaches the rack, first in the next block");
    let c4: Vec<u64> = rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { pitch: 60, .. })).map(|(t, _)| *t).collect();
    assert_eq!(c4, [1_280], "A's C4 ends there");
    assert_eq!(attacks(&rig, 64), [0u64; 0], "A's E4, due before the CC 120, never starts");
    assert_eq!(attacks(&rig, 67), [2_500], "A's G4, due after it, plays at its time");
    let d4: Vec<u64> = rig.events(1).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { pitch: 62, .. })).map(|(t, _)| *t).collect();
    assert_eq!(d4, [3_072], "B's D4 on the other rack ends at B's own key-up only");
}

#[test]
fn all_sound_off_frees_its_midi_channels_places_for_the_schedule() {
    // review 6378680775 (3): 2048 long notes fill the scheduler's places (rack A has 32 of them
    // on MIDI channel 0); a device sends All Sound Off (CC 120) on MIDI channel 0 to rack A. Its
    // note stage gives up every key of that MIDI channel, the schedule's included, so the
    // schedule lets go of those 32 at once: the fifth rack's later note finds a place and plays
    // (it was skipped, the pool still full). A's notes on the other MIDI channels keep their
    // releases, at their own ends
    let p = five_racks();
    let a = p.channels[0].id;
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(10_000, &mut || 256);
    assert_eq!((0..4).map(|c| rig.ons(c).len()).sum::<usize>(), 2048, "every place taken");
    let at = rig.left.len() as u64;
    rig.send(EngineCommand::Live { channel: a, event: TimedEvent::new(0, EventSource::MidiDevice(1), 0, EventKind::Control { cc: 120, value: 0.0 }) });
    rig.run_to(60_000, &mut || 256);
    let fifth = rig.ons(4);
    assert!(fifth.len() == 1 && (25_000..25_256).contains(&fifth[0].0), "the fifth rack's note finds a place at its time: {fifth:?}");
    rig.run_to(100_000, &mut || 256);
    let offs =
        |midi: bool| -> Vec<u64> { rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. }) && (e.channel == 0) == midi).map(|(t, _)| *t).collect() };
    let ch0 = offs(true);
    assert!(ch0.len() == 32 && ch0.iter().all(|t| *t == at), "MIDI channel 0's notes end at the CC 120, once: {} {:?}", ch0.len(), &ch0[..ch0.len().min(4)]);
    let rest = offs(false);
    assert!(
        rest.len() == 480 && rest.iter().all(|t| (75_000..76_000).contains(t)),
        "the other MIDI channels' at their own ends, once: {} {:?}",
        rest.len(),
        &rest[..rest.len().min(4)]
    );
    for c in 0..5 {
        as_vst3(&rig, c).assert_clean(&format!("rack {c}"));
    }
}

#[test]
fn a_recorded_all_sound_off_is_never_lost_for_room() {
    // review 6378680775 (2): a pattern records four sustain switches and then All Sound Off (CC
    // 120) on MIDI channel 0, all at tick 100 (frame 2 500); a device holds C4 there. With a
    // 16-event stage the switches take the recorded controllers' quarter of it: the CC 120 still
    // plays at its frame (it was refused, and no restore brings an action back, so C4 sounded
    // on). With the stage full (16 live controllers in that block) it is owed to the rack,
    // first in the next block. Either way C4 ends at it
    use rawdawg_project::{ControllerEvent, ControllerKind};
    for full in [false, true] {
        let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
        let mut p = project(&[]);
        let ctl = |cc: u8, value: f32| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(100), channel: 0, kind: ControllerKind::Cc { cc, value } };
        p.patterns[0].lanes[0].controllers = vec![ctl(64, 1.0), ctl(64, 0.0), ctl(64, 1.0), ctl(64, 0.0), ctl(120, 0.0)];
        rawdawg_project::validate(&p).unwrap();
        let ch = p.channels[0].id;
        let mut rig = Rig::with_limits(&p, 256, limits);
        rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 60, 0.8) });
        rig.send(EngineCommand::Play);
        rig.run_to(2_304, &mut || 256);
        if full {
            for k in 0..16 {
                rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::new(0, EventSource::MidiDevice(1), 1, EventKind::Control { cc: 1, value: k as f32 / 16.0 }) });
            }
        }
        rig.run_to(4_096, &mut || 256);
        let expected = if full { 2_560 } else { 2_500 };
        assert_eq!(sound_offs(&rig), [expected], "full {full}: the CC 120 plays");
        let c4: Vec<u64> = rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { pitch: 60, .. })).map(|(t, _)| *t).collect();
        assert_eq!(c4, [expected], "full {full}: the device's C4 ends at it");
    }
}

#[test]
fn all_sound_off_frees_places_for_a_later_attack_in_its_own_block() {
    // review 6379441534 (3): with the pool full (2048 long notes), All Sound Off (CC 120) on rack
    // A's MIDI channel 0 at frame 24 960, and the fifth rack's note due at 25 000: the CC 120 ends
    // 32 of A's notes before the attack, so the attack finds a place, in one block of 24 832 to
    // 25 088 as when a block boundary at 24 992 parts them (it was refused in the one block: the
    // places were freed only once the block's events were final). A CC 120 at 25 050, after the
    // attack, frees nothing for it: those notes still sound at 25 000, also when another CC 120
    // before the attack (to the fifth rack, which has no note to free yet) has the admission look
    // at the block's releases
    let p = five_racks();
    let a = p.channels[0].id;
    let fifth_rack = p.channels[4].id;
    let sound_off = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Control { cc: 120, value: 0.0 });
    for (at, split, earlier) in [(24_960u64, false, false), (24_960, true, false), (25_050, false, false), (25_050, false, true)] {
        let mut rig = Rig::new(&p, 256);
        rig.send(EngineCommand::Play);
        rig.run_to(24_832, &mut || 256);
        rig.send(EngineCommand::LiveAt { channel: a, event: sound_off, stream_frame: at });
        if earlier {
            // (from another sender: one sender's events keep their order)
            let other = TimedEvent { source: EventSource::MidiDevice(5), ..sound_off };
            rig.send(EngineCommand::LiveAt { channel: fifth_rack, event: other, stream_frame: 24_960 });
        }
        if split {
            rig.run_to(24_992, &mut || 256);
        }
        rig.run_to(30_000, &mut || 256);
        assert_eq!(sound_offs(&rig), [at], "the CC 120 at {at}");
        let fifth = rig.ons(4);
        if at < 25_000 {
            assert_eq!(fifth.len(), 1, "CC 120 at {at}, split {split}: the fifth rack's note finds a place: {fifth:?}");
            assert!((25_000..25_256).contains(&fifth[0].0), "at its time: {fifth:?}");
        } else {
            assert!(fifth.is_empty(), "CC 120 after the attack (one before it elsewhere: {earlier}): no place freed for it yet: {fifth:?}");
        }
        rig.run_to(100_000, &mut || 256);
        for c in 0..5 {
            as_vst3(&rig, c).assert_clean(&format!("CC 120 at {at}, split {split}, rack {c}"));
        }
    }
}

#[test]
fn all_sound_off_on_more_racks_than_a_block_remembered_frees_every_racks_places() {
    // review 6381333743 (3): 64 racks with no notes, then the four racks whose 2048 long notes
    // fill the scheduler's places, then the fifth rack with its later note. All Sound Off (CC
    // 120) on MIDI channel 0 reaches the 64 empty racks and rack A in one block: recorded at tick
    // 500, all at frame 12 500, or sent live by one device, one frame after another from 10 240
    // (its events keep their order). A is the 65th rack with a release in that block, and the
    // schedule lets go of its 32 notes on MIDI channel 0 too, so the fifth rack's note, blocks
    // later, finds a place and plays (a block remembered 64 racks: A's notes kept their places to
    // their ends, and the note was skipped)
    use rawdawg_project::{ControllerEvent, ControllerKind};
    for recorded in [false, true] {
        let mut p = racks_after(64);
        if recorded {
            for lane in &mut p.patterns[0].lanes[..=64] {
                lane.controllers.push(ControllerEvent {
                    id: rawdawg_types::ControllerEventId::new(),
                    tick: Tick(500),
                    channel: 0,
                    kind: ControllerKind::Cc { cc: 120, value: 0.0 },
                });
            }
            rawdawg_project::validate(&p).unwrap();
        }
        let racks: Vec<rawdawg_types::ChannelId> = p.channels.iter().map(|c| c.id).collect();
        let mut rig = Rig::new(&p, 256);
        rig.send(EngineCommand::Play);
        rig.run_to(10_240, &mut || 256);
        assert_eq!((64..68).map(|c| rig.ons(c).len()).sum::<usize>(), 2048, "recorded {recorded}: every place taken");
        if !recorded {
            for &rack in &racks[..=64] {
                rig.send(EngineCommand::Live { channel: rack, event: TimedEvent::new(0, EventSource::MidiDevice(1), 0, EventKind::Control { cc: 120, value: 0.0 }) });
            }
        }
        rig.run_to(60_000, &mut || 256);
        let sound_off = |rack: usize| -> Vec<u64> { rig.events(rack).iter().filter(|(_, e)| matches!(e.kind, EventKind::Control { cc: 120, .. })).map(|(t, _)| *t).collect() };
        let at = sound_off(64);
        assert!(at.len() == 1 && if recorded { at[0] == 12_500 } else { (10_240..10_496).contains(&at[0]) }, "recorded {recorded}: the CC 120 reaches rack A: {at:?}");
        let at = at[0];
        for rack in 0..64 {
            let offs = sound_off(rack);
            assert!(offs.len() == 1 && offs[0] <= at && offs[0] / 256 == at / 256, "recorded {recorded}: rack {rack}'s CC 120, in A's block, not after A's: {offs:?}");
        }
        let fifth = rig.ons(68);
        assert!(fifth.len() == 1 && (25_000..25_256).contains(&fifth[0].0), "recorded {recorded}: the fifth rack's note finds a place at its time: {fifth:?}");
        rig.run_to(100_000, &mut || 256);
        let ch0: Vec<u64> = rig.events(64).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. }) && e.channel == 0).map(|(t, _)| *t).collect();
        assert!(
            ch0.len() == 32 && ch0.iter().all(|t| *t == at),
            "recorded {recorded}: A's notes on MIDI channel 0 end at the CC 120, once: {} {:?}",
            ch0.len(),
            &ch0[..ch0.len().min(4)]
        );
        for c in 64..69 {
            as_vst3(&rig, c).assert_clean(&format!("recorded {recorded}, rack {c}"));
        }
    }
}

#[test]
fn a_recorded_all_notes_off_frees_the_transports_places_for_the_schedule() {
    // review 6381624428 (3): with the pool full (2048 long notes), one All Notes Off (CC 123)
    // recorded on rack A's MIDI channel 0 at tick 500 (frame 12 500). It is the transport's: rack
    // A's note stage releases the transport's 32 notes on that MIDI channel there, and the
    // schedule lets go of the same 32, so the fifth rack's note at tick 1000 finds a place (the
    // schedule kept them to their ends, and the note was skipped). A device's CC 123 there ends
    // the device's notes only: the schedule's keep sounding and keep their places
    use rawdawg_project::{ControllerEvent, ControllerKind};
    for recorded in [true, false] {
        let mut p = five_racks();
        if recorded {
            p.patterns[0].lanes[0].controllers.push(ControllerEvent {
                id: rawdawg_types::ControllerEventId::new(),
                tick: Tick(500),
                channel: 0,
                kind: ControllerKind::Cc { cc: 123, value: 0.0 },
            });
            rawdawg_project::validate(&p).unwrap();
        }
        let a = p.channels[0].id;
        let mut rig = Rig::new(&p, 256);
        rig.send(EngineCommand::Play);
        rig.run_to(12_288, &mut || 256);
        assert_eq!((0..4).map(|c| rig.ons(c).len()).sum::<usize>(), 2048, "recorded {recorded}: every place taken");
        if !recorded {
            rig.send(EngineCommand::Live { channel: a, event: TimedEvent::new(0, EventSource::MidiDevice(1), 0, EventKind::Control { cc: 123, value: 0.0 }) });
        }
        rig.run_to(60_000, &mut || 256);
        let fifth = rig.ons(4);
        rig.run_to(100_000, &mut || 256);
        let ch0: Vec<u64> = rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. }) && e.channel == 0).map(|(t, _)| *t).collect();
        if recorded {
            assert!(fifth.len() == 1 && (25_000..25_256).contains(&fifth[0].0), "the fifth rack's note finds a place at its time: {fifth:?}");
            assert!(ch0.len() == 32 && ch0.iter().all(|t| *t == 12_500), "A's notes on MIDI channel 0 end at the CC 123, once: {} {:?}", ch0.len(), &ch0[..ch0.len().min(4)]);
        } else {
            assert!(fifth.is_empty(), "a device's CC 123 frees none of the schedule's places: {fifth:?}");
            assert!(
                ch0.len() == 32 && ch0.iter().all(|t| (75_000..76_000).contains(t)),
                "the schedule's notes end at their own ends: {} {:?}",
                ch0.len(),
                &ch0[..ch0.len().min(4)]
            );
        }
        for c in 0..5 {
            as_vst3(&rig, c).assert_clean(&format!("recorded {recorded}, rack {c}"));
        }
    }
}

#[test]
fn a_recorded_all_notes_off_is_never_lost_for_room_or_budget() {
    // review 6381624428 (1): a long sequenced C4, then All Notes Off (CC 123) recorded on its MIDI
    // channel at tick 100 (frame 2 500), after other recorded controllers at that tick. It is the
    // transport's release of its notes there, an action no restore brings back: it plays at its
    // frame and ends C4 there, once (C4 sounded to its end, tick 3000):
    // - "quota": a 16-event stage, four pedal switches first taking the recorded controllers'
    //   quarter of it;
    // - "full": the same, the stage full besides (16 live controllers in that block): it is owed
    //   to the rack, first in the next block;
    // - "budget": 300 pedal switches first, past the block's controller budget (256).
    use rawdawg_project::{ControllerEvent, ControllerKind};
    for case in ["quota", "full", "budget"] {
        let limits = if case == "budget" { EngineLimits::DEFAULT } else { EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT } };
        let mut p = project(&[(0, 3000, 60)]);
        let ctl = |cc: u8, value: f32| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(100), channel: 0, kind: ControllerKind::Cc { cc, value } };
        let switches = if case == "budget" { 300 } else { 4 };
        p.patterns[0].lanes[0].controllers = (0..switches).map(|k| ctl(64, if k % 2 == 0 { 1.0 } else { 0.0 })).chain([ctl(123, 0.0)]).collect();
        rawdawg_project::validate(&p).unwrap();
        let ch = p.channels[0].id;
        let mut rig = Rig::with_limits(&p, 256, limits);
        rig.send(EngineCommand::Play);
        rig.run_to(2_304, &mut || 256);
        if case == "full" {
            for k in 0..16 {
                rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::new(0, EventSource::MidiDevice(1), 1, EventKind::Control { cc: 1, value: k as f32 / 16.0 }) });
            }
        }
        rig.run_to(80_000, &mut || 256);
        let expected = if case == "full" { 2_560 } else { 2_500 };
        let c4: Vec<u64> = rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { pitch: 60, .. })).map(|(t, _)| *t).collect();
        assert_eq!(c4, [expected], "{case}: the CC 123 ends the sequenced C4 at its frame, once");
    }
}

#[test]
fn an_owed_recorded_release_goes_only_to_the_instrument_it_was_for() {
    // review 6381624428 (2): a long sequenced C4; All Sound Off (CC 120) recorded at tick 100
    // (frame 2 500) meets a full 16-event stage (16 live controllers in its block) and is owed to
    // the rack, for the next block. Before that block the rack's instrument is replaced, with no
    // command in between: the debt was the old instrument's, which took its notes along; the new
    // one gets no CC 120 (it got the old one's: the command count it was owed at is the one the
    // replacement was built at). An instrument that carries over gets it, first in the next block
    use rawdawg_project::{ControllerEvent, ControllerKind};
    for replaced in [false, true] {
        let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
        let mut p = project(&[(0, 3000, 60)]);
        p.patterns[0].lanes[0].controllers =
            vec![ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(100), channel: 0, kind: ControllerKind::Cc { cc: 120, value: 0.0 } }];
        rawdawg_project::validate(&p).unwrap();
        let ch = p.channels[0].id;
        let mut rig = Rig::with_limits(&p, 256, limits);
        rig.send(EngineCommand::Play);
        rig.run_to(2_304, &mut || 256);
        for k in 0..16 {
            rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::new(0, EventSource::MidiDevice(1), 1, EventKind::Control { cc: 1, value: k as f32 / 16.0 }) });
        }
        rig.run_to(2_560, &mut || 256);
        assert_eq!(sound_offs(&rig), [0u64; 0], "replaced {replaced}: the CC 120 is owed, not played in its block");
        if replaced {
            let instance = Instance::native(rawdawg_types::ids::native_types::SYNTH, serde_json::json!({}));
            History::new().apply(&mut p, Command::SetInstrument { channel_id: ch, instance }).unwrap();
        }
        rig.install(&p);
        rig.run_to(4_096, &mut || 256);
        let expected: &[u64] = if replaced { &[] } else { &[2_560] };
        assert_eq!(sound_offs(&rig), expected, "replaced {replaced}: the owed CC 120 reaches only the instrument it was owed to");
    }
}

#[test]
fn a_release_after_a_loop_wrap_frees_places_for_a_later_attack_in_its_block() {
    // review 6381624428 (3): the schedule's admission indexes the block's releases once, when an
    // attack first finds the pool full; a release the schedule stages after that, in the same
    // block, joins the index. Four racks fill the pool at every pass of the one-bar loop (2048
    // notes from tick 0 to the loop's end, 32 of them on rack A's MIDI channel 0; 32 more on a
    // sixth rack from tick 200). In the 352-frame block from 95 744 the loop wraps at 96 000:
    // before the wrap a device's All Sound Off (CC 120) to an empty rack, then the fifth rack's
    // attack at tick 3835, refused (the pool is full); after it a recorded CC 120 on rack A's MIDI
    // channel 0 at tick 2, after the pass's 2048 attacks at tick 0, then the fifth rack's attack
    // at tick 3. The CC 120 ends 32 of them before it: the attack finds a place, in that block
    // (the index lacked the release staged after it was made, and the attack was refused)
    use rawdawg_project::{ControllerEvent, ControllerKind};
    let mut p = racks_after(0);
    for _ in 0..2 {
        let c = rawdawg_project::Channel {
            id: rawdawg_types::ChannelId::new(),
            name: "more".into(),
            instrument: Instance::native(rawdawg_types::ids::native_types::SYNTH, serde_json::json!({})),
            ..p.channels[0].clone()
        };
        p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: c.id, notes: vec![], controllers: vec![] });
        p.channels.push(c);
    }
    let note = |tick: i64, dur: i64, pitch: u8, channel: u8| Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(tick),
        duration_ticks: Tick(dur),
        pitch,
        velocity: 0.8,
        channel,
    };
    for lane in &mut p.patterns[0].lanes[..4] {
        for n in &mut lane.notes {
            n.tick = Tick(0);
            n.duration_ticks = Tick(3840);
        }
    }
    p.patterns[0].lanes[4].notes = vec![note(3835, 5, 72, 0), note(3, 100, 74, 0)];
    p.patterns[0].lanes[5].notes = (0..32).map(|k| note(200, 3640, k as u8, 1)).collect();
    p.patterns[0].lanes[0].controllers =
        vec![ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(2), channel: 0, kind: ControllerKind::Cc { cc: 120, value: 0.0 } }];
    rawdawg_project::validate(&p).unwrap();
    let empty = p.channels[6].id;
    let mut rig = Rig::new(&p, 512);
    rig.send(EngineCommand::Play);
    rig.send(EngineCommand::LiveAt { channel: empty, event: TimedEvent::new(0, EventSource::MidiDevice(1), 0, EventKind::Control { cc: 120, value: 0.0 }), stream_frame: 95_760 });
    rig.run_to(96_448, &mut || 352);
    let fifth = rig.ons(4);
    assert!(fifth.contains(&(75, 74)), "the first pass's attack at tick 3 plays: {fifth:?}");
    assert!(!fifth.iter().any(|&(_, k)| k == 72), "the attack at tick 3835 is refused, the pool full: {fifth:?}");
    assert!(fifth.contains(&(96_075, 74)), "after the wrap, the attack at tick 3 finds a place in its block: {fifth:?}");
}

#[test]
fn a_release_of_the_transports_notes_frees_their_places_for_the_schedule() {
    // review 6382386841 (1): with the pool full (2048 long notes on four racks), a panic of the
    // transport's notes (`Panic { source: Some(Transport) }`) ends them on every rack; the
    // schedule lets go of them with it, so the fifth rack's note at frame 25 000 finds a place
    // and plays (they kept their places to their scheduled ends, and it was skipped)
    let p = five_racks();
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(10_240, &mut || 256);
    assert_eq!((0..4).map(|c| rig.ons(c).len()).sum::<usize>(), 2048, "every place taken");
    rig.send(EngineCommand::Panic { source: Some(EventSource::Transport) });
    rig.run_to(30_000, &mut || 256);
    let fifth = rig.ons(4);
    assert!(fifth.len() == 1 && (25_000..25_256).contains(&fifth[0].0), "the fifth rack's note finds a place at its time: {fifth:?}");
    rig.run_to(100_000, &mut || 256);
    for c in 0..5 {
        as_vst3(&rig, c).assert_clean(&format!("rack {c}"));
    }
}

#[test]
fn a_rack_past_its_ledger_leaves_the_pool_to_the_other_racks() {
    // review 6382386841 (2): 2048 long notes on one rack (every key of every MIDI channel, from
    // tick 0 for 3000 ticks): its ledger takes 512 and refuses the rest, and the schedule lets go
    // of the refused ones (their releases go nowhere), so another rack's long note at tick 100
    // (frame 2 500) finds a place and plays (the refused notes kept their places to their ends,
    // and it was skipped)
    let mut p = project(&[]);
    let c = rawdawg_project::Channel {
        id: rawdawg_types::ChannelId::new(),
        name: "B".into(),
        instrument: Instance::native(rawdawg_types::ids::native_types::SYNTH, serde_json::json!({})),
        ..p.channels[0].clone()
    };
    p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: c.id, notes: vec![], controllers: vec![] });
    p.channels.push(c);
    p.patterns[0].lanes[0].notes = (0..2048usize)
        .map(|k| Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(0),
            duration_ticks: Tick(3000),
            pitch: (k % 128) as u8,
            velocity: 0.8,
            channel: (k / 128) as u8,
        })
        .collect();
    p.patterns[0].lanes[1].notes = vec![Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(100),
        duration_ticks: Tick(1000),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    }];
    rawdawg_project::validate(&p).unwrap();
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(10_000, &mut || 256);
    assert_eq!(rig.ons(0).len(), 512, "the first rack's ledger takes 512 keys");
    assert_eq!(rig.ons(1), [(2_500, 60)], "the other rack's note finds a place at its time");
    rig.run_to(100_000, &mut || 256);
    for c in 0..2 {
        as_vst3(&rig, c).assert_clean(&format!("rack {c}"));
    }
}

#[test]
fn a_refused_attacks_put_off_release_never_takes_a_later_attacks_place() {
    // review 6382623717 (1): a rack whose stage takes 16 events a block holds 512 live keys, its
    // ledger full. In one block 15 parameter changes and a short sequenced attack at tick 400
    // (frame 10 000) that ends in that block: the attack takes the stage's last place, its release
    // is put off to the next block, and the ledger refuses the attack. In the next block one live
    // key-up frees a key, 14 parameter changes, and a sequenced attack at tick 412 (frame 10 300):
    // the refused attack's release is let go before the releases put off are retried, so the
    // attack has the stage's last place and plays (the obsolete release took it, and the attack
    // was dropped although the ledger had room)
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let p = project(&[(400, 1, 100), (412, 1000, 101)]);
    let ch = p.channels[0].id;
    let mut rig = Rig::with_limits(&p, 256, limits);
    let dev = EventSource::MidiDevice(0);
    let key = |k: usize| ((k / 128) as u8 + 1, (k % 128) as u8);
    let sequenced = |rig: &Rig| -> Vec<(u64, u8)> {
        rig.events(0)
            .into_iter()
            .filter_map(|(t, e)| match e.kind {
                EventKind::NoteOn { pitch, .. } if e.source == EventSource::Transport => Some((t, pitch)),
                _ => None,
            })
            .collect()
    };
    rig.send(EngineCommand::Play);
    for block in 0..32 {
        for k in block * 16..block * 16 + 16 {
            let (channel, pitch) = key(k);
            rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, dev, channel, k as u32 + 1, pitch, 0.8) });
        }
        rig.run_to((block as u64 + 1) * 256, &mut || 256);
    }
    assert_eq!(rig.ons(0).len(), 512, "the 512 live keys sound: the ledger is full");
    rig.run_to(9_984, &mut || 256);
    for _ in 0..15 {
        rig.send(EngineCommand::Live { channel: ch, event: voice_mode(0.0) });
    }
    rig.run_to(10_240, &mut || 256);
    assert_eq!(sequenced(&rig), [], "the attack at tick 400 is refused, the ledger full");
    let (channel, pitch) = key(0);
    rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_off(0, dev, channel, 1, pitch) });
    for _ in 0..14 {
        rig.send(EngineCommand::Live { channel: ch, event: voice_mode(0.0) });
    }
    rig.run_to(10_496, &mut || 256);
    assert_eq!(sequenced(&rig), [(10_300, 101)], "the attack at tick 412 plays at its frame");
}

#[test]
fn a_note_is_admitted_only_with_a_place_for_every_end_it_owes() {
    // review 6406164792 (3): every place of the pool taken (2048 long notes on four racks); a
    // short note on the fifth rack whose key-up falls in its attack's block and whose recorded
    // choke comes 600 ticks later. Its key-up would fit, its choke would not: it is not admitted
    // (an attack without its choke would leave a Latch playing). With places free it plays, and
    // its choke comes at its time
    let mut p = five_racks();
    let fifth = p.patterns[0].lanes[4].notes[0].id;
    for n in p.patterns[0].lanes[4].notes.iter_mut().filter(|n| n.id == fifth) {
        // (tick 1000 is frame 25 000, in the block of frames 24 832 to 25 088: its key-up at
        // frame 25 050 falls in that block too)
        n.duration_ticks = Tick(2);
        n.choke = Some(Tick(600));
    }
    rawdawg_project::validate(&p).unwrap();
    let chokes = |rig: &Rig| rig.events(4).into_iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteChoke { .. })).map(|(t, _)| t).collect::<Vec<u64>>();
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(60_000, &mut || 256);
    assert_eq!((0..4).map(|c| rig.ons(c).len()).sum::<usize>(), 2048, "every place taken");
    assert!(rig.ons(4).is_empty() && chokes(&rig).is_empty(), "the note that could not keep its choke is not played: {:?} {:?}", rig.ons(4), chokes(&rig));
    // places free: it plays, released in its block, choked at tick 1600 (frame 40 000)
    for lane in 0..4 {
        p.patterns[0].lanes[lane].notes.clear();
    }
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(60_000, &mut || 256);
    assert_eq!(rig.ons(4).len(), 1);
    assert_eq!(chokes(&rig), [40_000], "the choke at its time");
}

#[test]
fn a_notes_owed_choke_comes_at_its_time_whatever_release_came_between() {
    // reviews 6406164792 and 6415184228: C4 released at tick 10 and choked at tick 400 (frame
    // 10 000); a recorded All Sound Off (CC 120) or All Notes Off (CC 123), or a cancellation of
    // the transport, at tick 100 ends its key, but an arpeggiator may keep it (the pedal), or the
    // instrument never got that release (a hosted plugin): the choke still comes, at its time
    use rawdawg_project::{ControllerEvent, ControllerKind};
    // (the key up before the release, at tick 10, or still down at it, to tick 200)
    for (between, key_up) in [("CC 120", 10), ("CC 123", 10), ("cancellation", 10), ("CC 120", 200), ("cancellation", 200)] {
        let mut p = project(&[(0, key_up, 60)]);
        p.patterns[0].lanes[0].notes[0].choke = Some(Tick(400));
        let cc = match between {
            "CC 120" => Some(120u8),
            "CC 123" => Some(123),
            _ => None,
        };
        p.patterns[0].lanes[0].controllers = cc
            .map(|cc| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(100), channel: 0, kind: ControllerKind::Cc { cc, value: 0.0 } })
            .into_iter()
            .collect();
        rawdawg_project::validate(&p).unwrap();
        // a hosted instrument (which may never get the release) keeps the choke; a native one,
        // which All Sound Off silences, needs it after All Notes Off (the pedal keeps the key)
        // and after a cancellation (which releases the voice: the choke cuts its tail), reviews
        // 6415820971 and its adversarial pass
        for (native, block) in [(false, 256), (false, 64), (true, 256), (true, 64)] {
            let mut rig = if native { Rig::native(&p, block) } else { Rig::new(&p, block) };
            rig.send(EngineCommand::Play);
            if cc.is_none() {
                rig.run_to(2500, &mut || block);
                rig.send(EngineCommand::Panic { source: Some(EventSource::Transport) });
            }
            rig.run_to(20_000, &mut || block);
            let chokes: Vec<u64> = rig.events(0).into_iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteChoke { .. })).map(|(t, _)| t).collect();
            let kept = !native || between != "CC 120";
            assert_eq!(chokes, if kept { vec![10_000] } else { vec![] }, "{between}, key-up at {key_up}, native {native}, blocks of {block}");
            // one release of the key, from the schedule or the stage, never a second
            let offs = rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. })).count();
            assert_eq!(offs, 1, "{between}, key-up at {key_up}, native {native}, blocks of {block}: one release");
        }
    }
}

#[test]
fn a_note_ended_early_gets_its_key_up_and_its_choke() {
    // review 6415184228's adversarial pass: C4 to tick 200, choked at tick 400; Stop at tick 100
    // ends it early: its key-up and its choke come at the stop (a hosted plugin, told no stop,
    // would keep its arpeggio otherwise)
    let mut p = project(&[(0, 200, 60)]);
    p.patterns[0].lanes[0].notes[0].choke = Some(Tick(400));
    rawdawg_project::validate(&p).unwrap();
    let ends = |rig: &Rig| {
        rig.events(0)
            .into_iter()
            .filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. } | EventKind::NoteChoke { .. }))
            .map(|(t, e)| (t, matches!(e.kind, EventKind::NoteChoke { .. })))
            .collect::<Vec<_>>()
    };
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(2560, &mut || 256);
    rig.send(EngineCommand::Stop);
    rig.run_to(20_000, &mut || 256);
    assert_eq!(ends(&rig), [(2560, false), (2560, true)], "at the stop: the key-up, then the choke");
}

#[test]
fn notes_a_native_all_sound_off_silenced_free_their_places_whatever_chokes_they_owed() {
    // review 6415820971 (2): 2048 long notes on four native racks, each released at tick 1012
    // and to be choked at tick 3000, fill the pool; All Sound Off (CC 120) on every MIDI channel
    // of those racks at tick 1500 silences them: their places are free, and the fifth rack's long
    // note at tick 2000 plays. On instruments that may never get it (hosted), the notes keep
    // their chokes and places: the fifth note finds none
    use rawdawg_project::{ControllerEvent, ControllerKind};
    let mut p = five_racks();
    for lane in 0..4 {
        for n in p.patterns[0].lanes[lane].notes.iter_mut() {
            n.duration_ticks = Tick(1000);
            n.choke = Some(Tick(2988));
        }
        p.patterns[0].lanes[lane].controllers = (0..16u8)
            .map(|ch| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(1500), channel: ch, kind: ControllerKind::Cc { cc: 120, value: 0.0 } })
            .collect();
    }
    let fifth = p.patterns[0].lanes[4].notes[0].id;
    for n in p.patterns[0].lanes[4].notes.iter_mut().filter(|n| n.id == fifth) {
        n.tick = Tick(2000);
        n.duration_ticks = Tick(500);
    }
    rawdawg_project::validate(&p).unwrap();
    for native in [true, false] {
        let mut rig = if native { Rig::native(&p, 256) } else { Rig::new(&p, 256) };
        rig.send(EngineCommand::Play);
        rig.run_to(70_000, &mut || 256);
        assert_eq!((0..4).map(|c| rig.ons(c).len()).sum::<usize>(), 2048, "native {native}: every place taken");
        let fifth = rig.ons(4);
        if native {
            assert_eq!(fifth.len(), 1, "native: the fifth rack's note finds a place the silenced notes left: {fifth:?}");
            assert!((50_000..50_256).contains(&fifth[0].0), "at its time: {fifth:?}");
        } else {
            assert!(fifth.is_empty(), "hosted: the notes keep their chokes and places: {fifth:?}");
        }
    }
}

#[test]
fn a_racks_own_all_notes_off_later_in_its_block_leaves_a_cancellation_of_every_rack_at_its_frame() {
    // review 6421349038: three racks, stages of 16 events; device A holds C4 on racks 1 and 3. A
    // is cancelled, at once or owed (rack 2's block filled by device B's 16 pitch bends first);
    // in the block it is staged on every rack, a rack-local All Notes Off of every source is
    // timed 64 frames into rack 1. A's C4 ends at the cancellation's frame on both racks, as the
    // take hears it: the rack-local release does not take the cancellation away there
    use rawdawg_audio_engine::Recorded;
    for owed in [false, true] {
        let what = if owed { "owed" } else { "at once" };
        let mut p = project(&[]);
        for name in ["Second", "Third"] {
            let mut c = p.channels[0].clone();
            c.id = rawdawg_types::ChannelId::new();
            c.instrument.id = InstanceId::new();
            c.name = name.into();
            p.channels.push(c);
        }
        rawdawg_project::validate(&p).unwrap();
        let (ch1, ch2, ch3) = (p.channels[0].id, p.channels[1].id, p.channels[2].id);
        let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
        let mut rig = Rig::with_limits(&p, 256, limits);
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        rig.send(EngineCommand::SetRecording(true));
        rig.send(EngineCommand::Play);
        rig.send(EngineCommand::Live { channel: ch1, event: TimedEvent::note_on(0, a, 0, 1, 60, 0.8) });
        rig.send(EngineCommand::Live { channel: ch3, event: TimedEvent::note_on(0, a, 0, 2, 60, 0.8) });
        rig.run_to(4_096, &mut || 256);
        let mut live = rig.handle.take_live_input().expect("live input");
        if owed {
            for _ in 0..16 {
                assert!(live.send_event(ch2, TimedEvent::new(0, b, 0, EventKind::PitchBend { value: 0.0 }), 0));
            }
        }
        assert!(live.send_cancel(a));
        let staged = if owed { 4_096 + 256 } else { 4_096 };
        if owed {
            rig.run_to(staged, &mut || 256);
        }
        assert!(live.send_event(ch1, TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None }), staged + 64));
        rig.run_to(staged + 512, &mut || 256);
        for rack in [0, 2] {
            let ended: Vec<u64> = rig.events(rack).iter().filter(|(_, e)| e.source == a && matches!(e.kind, EventKind::NoteOff { pitch: 60, .. })).map(|(t, _)| *t).collect();
            assert_eq!(ended, [staged], "{what}: rack {rack}'s C4 ends at the cancellation");
        }
        let echoed: Vec<i64> = std::iter::from_fn(|| rig.handle.poll_record())
            .filter_map(|r| match r {
                Recorded::Event(ev) if matches!(ev.event.kind, EventKind::AllNotesOff { source: Some(s) } if s == a) => Some(ev.clock),
                _ => None,
            })
            .collect();
        assert_eq!(echoed, [staged as i64], "{what}: the take hears it there");
    }
}
