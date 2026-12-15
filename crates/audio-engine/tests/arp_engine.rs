//! T-ARP through the engine (`docs/plans/arpeggiator.md`, tests A3, A4, A9, A13, A14, A16,
//! A19, A20 and invariant 1): a project's channel arpeggiator, played by the real engine and the
//! native synth. A probe wraps each channel's instrument and logs every event it receives, so a
//! test sees both what the instrument was told and what it sounded like.

use rawdawg_audio_engine::commands::EngineCommand;
use rawdawg_audio_engine::engine::{Engine, EngineHandle};
use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
use rawdawg_audio_engine::plan::compile;
use rawdawg_dsp::processor::{PrepareError, PrepareSpec, ProcessContext, Processor};
use rawdawg_project::{Command, History, Instance, Note, Project};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_types::arp::{self, ArpSettings, Mode, Rate};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::{SampleRate, Tick, UsPerQuarter};
use rawdawg_types::{InstanceId, NoteId, ParamDescriptor, ParamId};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

const SR: SampleRate = SampleRate(48_000);
/// One sixteenth at 120 BPM and 48 kHz.
const STEP: u64 = 6000;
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
}

impl Rig {
    fn new(p: &Project, max_frames: usize) -> Self {
        let (engine, handle) = Engine::new(SR, max_frames, &EngineLimits::DEFAULT);
        let mut rig = Rig { engine, handle, log: Arc::default(), at: Arc::default(), live: HashMap::new(), revision: 0, max_frames, left: Vec::new() };
        rig.install(p);
        rig
    }

    /// Compile `p` against what plays and swap it in at the next block, as the app does.
    fn install(&mut self, p: &Project) {
        self.revision += 1;
        let out = compile(p, self.revision, self.max_frames, &EngineLimits::DEFAULT, &self.live, &rawdawg_audio_engine::NoAssets).unwrap();
        self.live = out.fingerprints.clone();
        drop(self.engine.install_plan(out.plan));
        for (ci, ch) in self.engine.plan_mut().channels.iter_mut().enumerate() {
            if !ch.processor.as_any_mut().is::<Probe>() {
                let inner = std::mem::replace(&mut ch.processor, Box::new(Placeholder));
                ch.processor = Box::new(Probe { inner, channel: ci, log: self.log.clone(), at: self.at.clone(), takes_cc_123: false });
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

fn arp_instance(s: ArpSettings) -> Instance {
    Instance::native(arp::TYPE_ID, serde_json::to_value(s).unwrap())
}

fn on_with(mode: Mode) -> ArpSettings {
    ArpSettings { on: true, mode, ..ArpSettings::default() }
}

/// The default project (one synth, one bar of 4/4 at 120 BPM, looping) with `notes` (tick,
/// length, pitch) on its channel and the arpeggiator `arp`.
fn project(arp: Option<ArpSettings>, notes: &[(i64, i64, u8)]) -> Project {
    let mut p = Project::new_default("t", serde_json::json!({}));
    for &(tick, dur, pitch) in notes {
        p.patterns[0].lanes[0].notes.push(Note { id: NoteId::new(), tick: Tick(tick), duration_ticks: Tick(dur), pitch, velocity: 0.8, channel: 0, arpeggiated: false });
    }
    p.channels[0].arpeggiator = arp.map(|s| Box::new(arp_instance(s)));
    rawdawg_project::validate(&p).unwrap();
    p
}

const CEG_BAR: [(i64, i64, u8); 3] = [(0, 3840, 60), (0, 3840, 64), (0, 3840, 67)];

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

// ---- A3, A16: the grid, and the export equals playback ----

#[test]
fn an_arpeggiated_chord_plays_its_steps_on_the_grid_and_the_export_equals_playback() {
    let p = project(Some(on_with(Mode::Up)), &CEG_BAR);
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(BAR, &mut || 256);
    let expected: Vec<(u64, u8)> = (0..16).map(|k| (k * STEP, [60, 64, 67][k as usize % 3])).collect();
    assert_eq!(rig.ons(0), expected, "a sixteenth each, Up, from the bar's first frame");
    let offs: Vec<u64> = rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. })).map(|(t, _)| *t).collect();
    assert_eq!(offs, (0..16).map(|k| k * STEP + STEP / 2).collect::<Vec<_>>(), "each lasts half its step");
    assert!(rig.left.iter().any(|s| s.abs() > 0.01), "the synth sounds");
    // the export renders the same bar through the same stage, bit for bit
    let (l, _, stats) = render_project(&p, &OfflineOptions { tail_seconds: 0.0, ..Default::default() }).unwrap();
    assert_eq!(l.len() as u64, BAR);
    assert!(l == rig.left[..BAR as usize], "export equals playback");
    assert_eq!(stats.dropped_events, 0);
}

#[test]
fn in_song_mode_the_steps_follow_the_tempo_map_across_its_changes_and_the_export_equals_playback() {
    use rawdawg_audio_engine::commands::TransportMode;
    let mut p = project(Some(on_with(Mode::DownUp)), &CEG_BAR);
    let track = rawdawg_project::Track { id: rawdawg_types::TrackId::new(), name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None };
    let tid = track.id;
    p.tracks.push(track);
    p.clips.push(rawdawg_project::Clip {
        id: rawdawg_types::ClipId::new(),
        track_id: tid,
        start_tick: Tick(0),
        length_ticks: Tick(3 * 3840),
        muted: false,
        content: rawdawg_project::ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: true },
    });
    // 120 → 97 BPM a dotted quarter in, → 400 BPM an eighth into bar 3
    p.tempo.push(rawdawg_project::TempoPoint { tick: Tick(1440), us_per_quarter: UsPerQuarter(618_557) });
    p.tempo.push(rawdawg_project::TempoPoint { tick: Tick(2 * 3840 + 480), us_per_quarter: UsPerQuarter(150_000) });
    rawdawg_project::validate(&p).unwrap();
    let tempo = p.tempo_map().unwrap();
    let end = tempo.tick_to_frame(Tick(3 * 3840), SR) as u64;
    let mut rig = Rig::new(&p, 512);
    rig.send(EngineCommand::SetMode(TransportMode::Song));
    rig.send(EngineCommand::Play);
    rig.run_to(end, &mut || 512);
    let frames: Vec<u64> = rig.ons(0).into_iter().map(|(t, _)| t).collect();
    let grid: Vec<u64> = (0..48).map(|k| tempo.tick_to_frame(Tick(k * 240), SR) as u64).collect();
    assert_eq!(frames, grid, "every step on the tempo map's frame of its grid line");
    let (l, _, _) = render_project(&p, &OfflineOptions { mode: TransportMode::Song, block_frames: 512, tail_seconds: 0.0, ..Default::default() }).unwrap();
    assert_eq!(l.len() as u64, end);
    assert!(l == rig.left[..end as usize], "export equals playback");
}

// ---- invariant 1: absent or off changes nothing ----

/// Pattern notes and live input from two sources, with the pedal.
fn busy(rig: &mut Rig) {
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
    rig.run_to(2 * BAR + 777, &mut || 256);
}

#[test]
fn without_an_arpeggiator_or_with_it_off_the_instrument_gets_what_it_did_before() {
    let base = project(None, &[(0, 960, 60), (480, 960, 64), (1920, 480, 67)]);
    let mut off = base.clone();
    off.channels[0].arpeggiator = Some(Box::new(arp_instance(ArpSettings { mode: Mode::Random, rate: Rate::Eighth, octaves: 3, ..ArpSettings::default() })));
    let mut a = Rig::new(&base, 256);
    busy(&mut a);
    let mut b = Rig::new(&off, 256);
    busy(&mut b);
    assert!(a.events(0).len() > 10);
    assert_eq!(a.events(0), b.events(0), "the same events, in the same order");
    assert!(a.left == b.left, "the same sound, bit for bit");
}

// ---- A4: block sizes ----

#[test]
fn the_instrument_gets_the_same_notes_and_sound_at_any_block_size() {
    // 97 BPM: a 1/16T step is 4948.45… frames, so a rounding that depended on block starts would show
    let mut p = project(
        Some(ArpSettings { mode: Mode::UpDown, rate: Rate::SixteenthTriplet, octaves: 2, gate: 0.7, ..on_with(Mode::UpDown) }),
        &[(0, 2000, 60), (100, 1500, 64), (1900, 1200, 67), (2900, 900, 71)],
    );
    p.tempo[0].us_per_quarter = UsPerQuarter(618_557);
    let bar = rawdawg_transport::TempoMap::constant(UsPerQuarter(618_557)).tick_to_frame(Tick(3840), SR) as u64;
    type Heard = (Vec<(u64, TimedEvent)>, Vec<f32>);
    let mut reference: Option<Heard> = None;
    let mut rng = 7u64;
    let sizes: [&mut dyn FnMut() -> usize; 5] = [&mut || 64, &mut || 256, &mut || 1000, &mut || 4096, &mut move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        1 + (rng % 4096) as usize
    }];
    for sizes in sizes {
        let mut rig = Rig::new(&p, 4096);
        let ch = p.channels[0].id;
        rig.send(EngineCommand::LiveAt { channel: ch, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 55, 0.6), stream_frame: 33_333 });
        rig.send(EngineCommand::LiveAt { channel: ch, event: TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 1, 55), stream_frame: 99_999 });
        rig.send(EngineCommand::Play);
        rig.run_to(3 * bar, sizes);
        let got = (rig.events(0), rig.left.clone());
        assert!(got.0.iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOn { .. })).count() > 40);
        match &reference {
            None => reference = Some(got),
            Some(r) => {
                assert_eq!(got.0, r.0, "the same events");
                assert!(got.1 == r.1, "the same sound, bit for bit");
            }
        }
    }
}

// ---- A9: sources ----

#[test]
fn a_cancelled_source_loses_its_keys_while_the_others_play_on_and_panic_stops_all() {
    let p = project(Some(on_with(Mode::Up)), &[]);
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p, 256);
    let key = |src, id, pitch| EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, src, 0, id, pitch, 0.8) };
    rig.send(key(EventSource::TypingKeyboard, 1, 60));
    rig.send(key(EventSource::MidiDevice(1), 2, 64));
    rig.send(key(EventSource::MidiDevice(1), 3, 67));
    rig.run_to(4 * STEP, &mut || 256);
    let heard = |rig: &Rig, from: u64| rig.ons(0).into_iter().filter(|(t, _)| *t >= from).map(|(_, p)| p).collect::<Vec<_>>();
    assert_eq!(heard(&rig, 0), [60, 64, 67, 60], "stopped: the free clock, a sixteenth at the tempo");
    // the device goes away: its keys go, the typing keyboard's arpeggiates on
    rig.send(EngineCommand::Panic { source: Some(EventSource::MidiDevice(1)) });
    let cut = rig.left.len() as u64;
    rig.run_to(cut + 4 * STEP, &mut || 256);
    let after = heard(&rig, cut);
    assert!(after.len() >= 3 && after.iter().all(|p| *p == 60), "{after:?}");
    // Stop drops the pattern's keys and keeps the live ones
    let mut with_pattern = project(Some(on_with(Mode::Up)), &[(0, 3840, 48)]);
    with_pattern.patterns[0].length_ticks = Tick(3840 * 4);
    let mut rig2 = Rig::new(&with_pattern, 256);
    rig2.send(EngineCommand::Live { channel: with_pattern.channels[0].id, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 72, 0.8) });
    rig2.send(EngineCommand::Play);
    rig2.run_to(BAR / 2, &mut || 256);
    assert!(heard(&rig2, 0).contains(&48) && heard(&rig2, 0).contains(&72));
    rig2.send(EngineCommand::Stop);
    let stop = rig2.left.len() as u64;
    rig2.run_to(stop + BAR / 2, &mut || 256);
    let after_stop = heard(&rig2, stop + 1);
    assert!(!after_stop.is_empty() && after_stop.iter().all(|p| *p == 72), "only the live key after Stop: {after_stop:?}");
    // a panic of every source stops every arpeggio, and every note it started ends
    rig2.send(EngineCommand::Panic { source: None });
    let panic = rig2.left.len() as u64;
    rig2.run_to(panic + BAR, &mut || 256);
    assert!(heard(&rig2, panic + 1).is_empty(), "silent after the panic");
    let model = Instrument::play(&rig2.events(0));
    model.assert_clean("sources");
    assert!(model.sounding.is_empty(), "nothing left sounding: {:?}", model.sounding);
    assert!(rawdawg_dsp::math::peak(&rig2.left[(panic + BAR / 2) as usize..]) == 0.0, "the synth falls silent");
}

// ---- A14: edits while playing ----

fn swapped_run(base: &Project, swap: Option<&Project>, at: u64, total: u64) -> Rig {
    let mut rig = Rig::new(base, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(at, &mut || 256);
    if let Some(p) = swap {
        rig.install(p);
    }
    rig.run_to(total, &mut || 256);
    rig
}

#[test]
fn edits_while_playing_carry_the_arpeggio_on() {
    let base = project(Some(ArpSettings { latch: true, octaves: 2, ..on_with(Mode::Up) }), &[(0, 240, 60), (0, 240, 64), (0, 240, 67)]);
    // the pattern's chord is short: Latch keeps it; the swap falls mid-cycle, mid-note
    let at = 5 * STEP + STEP / 4;
    let total = 2 * BAR;
    let plain = swapped_run(&base, None, at, total);
    assert!(plain.ons(0).len() > 20);
    let mut fader = base.clone();
    fader.channels[0].gain_db = rawdawg_types::units::Db(-6.0);
    let mut preset = base.clone();
    let patch = rawdawg_synthesizer::Patch { name: "Other".into(), master_db: -3.0, ..rawdawg_synthesizer::Patch::default() };
    preset.channels[0].instrument.state = serde_json::to_value(patch).unwrap();
    let mut insert = base.clone();
    let strip = insert.channels[0].mixer_id;
    insert.mixer.channels.iter_mut().find(|m| m.id == strip).unwrap().inserts.push(Instance::native("native.fx.eq", serde_json::json!({})));
    for (what, p) in [("a fader move", &fader), ("an instrument preset", &preset), ("an insert added", &insert)] {
        rawdawg_project::validate(p).unwrap();
        let run = swapped_run(&base, Some(p), at, total);
        assert_eq!(run.events(0), plain.events(0), "{what}: the instrument gets what it would have without the edit");
    }
    // a rate change applies from the next step, without restarting the cycle
    let mut eighths = base.clone();
    let mut s: ArpSettings = serde_json::from_value(eighths.channels[0].arpeggiator.as_ref().unwrap().state.clone()).unwrap();
    s.rate = Rate::Eighth;
    eighths.channels[0].arpeggiator.as_mut().unwrap().state = serde_json::to_value(s).unwrap();
    let run = swapped_run(&base, Some(&eighths), at, total);
    let ons = run.ons(0);
    let before: Vec<_> = ons.iter().filter(|(t, _)| *t < at).copied().collect();
    assert_eq!(before, plain.ons(0).into_iter().filter(|(t, _)| *t < at).collect::<Vec<_>>());
    let after: Vec<_> = ons.iter().filter(|(t, _)| *t >= at).copied().collect();
    // C E G C' E' G' played (steps 0–5); the cycle goes on with C, on the first eighth after the change
    assert_eq!(after[0], (6 * STEP, 60), "the next step on the first eighth after the change, on with the cycle");
    assert!(after.windows(2).all(|w| w[1].0 - w[0].0 == 2 * STEP), "then every eighth: {after:?}");
    assert_eq!(after.iter().take(4).map(|(_, p)| *p).collect::<Vec<_>>(), [60, 64, 67, 72]);
    // undo of the arpeggiator's creation while it plays: its notes end, none is stuck
    let mut removed = base.clone();
    removed.channels[0].arpeggiator = None;
    let run = swapped_run(&base, Some(&removed), at, total);
    let model = Instrument::play(&run.events(0));
    model.assert_clean("removed");
    assert!(model.sounding.is_empty(), "the arpeggio's notes ended: {:?}", model.sounding);
    let later: Vec<(u64, u8)> = run.ons(0).into_iter().filter(|(t, _)| *t >= at).collect();
    assert_eq!(later, [(BAR, 60), (BAR, 64), (BAR, 67)], "no step after the removal: the pattern's chord plays as written at the next pass");
}

#[test]
fn a_setting_changed_live_survives_an_unrelated_edit() {
    let base = project(Some(on_with(Mode::Up)), &CEG_BAR);
    let arp_id = base.channels[0].arpeggiator.as_ref().unwrap().id;
    let mut rig = Rig::new(&base, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(2 * STEP + 10, &mut || 256);
    // a drag on Rate, not committed to the project yet
    let eighth = ArpSettings { rate: Rate::Eighth, ..ArpSettings::default() }.normalized(arp::P_RATE).unwrap();
    rig.send(EngineCommand::Param { instance: arp_id, id: ParamId(arp::P_RATE), value: eighth });
    rig.run_to(4 * STEP + 10, &mut || 256);
    let mut fader = base.clone();
    fader.channels[0].gain_db = rawdawg_types::units::Db(-6.0);
    rig.install(&fader);
    rig.run_to(BAR - 1, &mut || 256);
    let frames: Vec<u64> = rig.ons(0).into_iter().map(|(t, _)| t).collect();
    assert_eq!(frames, [0, STEP, 2 * STEP, 4 * STEP, 6 * STEP, 8 * STEP, 10 * STEP, 12 * STEP, 14 * STEP], "eighths from the change on, also after the swap");
}

#[test]
fn an_arpeggiator_created_while_keys_are_held_takes_them_over() {
    let without = project(None, &[]);
    let ch = without.channels[0].id;
    let mut rig = Rig::new(&without, 256);
    for (id, pitch) in [(1, 60), (2, 64), (3, 67)] {
        rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, id, pitch, 0.8) });
    }
    rig.run_to(10_000, &mut || 256);
    assert_eq!(rig.ons(0).len(), 3, "three direct notes");
    // the first change on the strip: an arpeggiator, switched on
    let mut with = without.clone();
    with.channels[0].arpeggiator = Some(Box::new(arp_instance(on_with(Mode::Down))));
    rig.install(&with);
    let switch = rig.left.len() as u64;
    rig.run_to(switch + 3 * STEP + 10, &mut || 256);
    let at_switch: Vec<EventKind> = rig.events(0).iter().filter(|(t, _)| *t == switch).map(|(_, e)| e.kind).collect();
    assert_eq!(at_switch.iter().filter(|k| matches!(k, EventKind::NoteOff { .. })).count(), 3, "the direct notes end at the switch: {at_switch:?}");
    assert_eq!(rig.ons(0).into_iter().filter(|(t, _)| *t >= switch).collect::<Vec<_>>(), [(switch, 67), (switch + STEP, 64), (switch + 2 * STEP, 60), (switch + 3 * STEP, 67)]);
    // the keys come up: no note-off of a direct note again, and the arpeggio stops
    for (id, pitch) in [(1, 60), (2, 64), (3, 67)] {
        rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, id, pitch) });
    }
    let up = rig.left.len() as u64;
    rig.run_to(up + BAR, &mut || 256);
    assert!(rig.ons(0).iter().all(|(t, _)| *t < up));
    let model = Instrument::play(&rig.events(0));
    model.assert_clean("created while held");
    assert!(model.sounding.is_empty(), "{:?}", model.sounding);
}

// ---- A19: Random repeats where it should ----

#[test]
fn random_repeats_for_every_export_and_every_pass_of_the_loop() {
    let p = project(Some(ArpSettings { octaves: 3, ..on_with(Mode::Random) }), &CEG_BAR);
    let mut a = Rig::new(&p, 256);
    a.send(EngineCommand::Play);
    a.run_to(3 * BAR, &mut || 256);
    let ons = a.ons(0);
    let pass = |k: u64| ons.iter().filter(|(t, _)| (k * BAR..(k + 1) * BAR).contains(t)).map(|(t, p)| (t - k * BAR, *p)).collect::<Vec<_>>();
    assert_eq!(pass(0).len(), 16);
    assert_eq!(pass(1), pass(0), "the loop's second pass plays what the first did");
    assert_eq!(pass(2), pass(0));
    assert!(pass(0).iter().map(|(_, p)| *p).collect::<std::collections::BTreeSet<_>>().len() > 3, "random over the held keys and octaves");
    let (x, _, _) = render_project(&p, &OfflineOptions { tail_seconds: 0.5, ..Default::default() }).unwrap();
    let (y, _, _) = render_project(&p, &OfflineOptions { tail_seconds: 0.5, ..Default::default() }).unwrap();
    assert!(x == y, "two exports are identical");
}

// ---- A20: automation of the arpeggiator's parameters ----

#[test]
fn rate_automation_changes_the_step_length_from_its_point_on() {
    use rawdawg_project::{AutomationCurve, AutomationPoint, AutomationTarget, Interpolation};
    use rawdawg_types::{CurveId, PointId};
    let mut p = project(Some(on_with(Mode::Up)), &[]);
    p.patterns[0].length_ticks = Tick(7680);
    for pitch in [60, 64, 67] {
        p.patterns[0].lanes[0].notes.push(Note { id: NoteId::new(), tick: Tick(0), duration_ticks: Tick(7680), pitch, velocity: 0.8, channel: 0, arpeggiated: false });
    }
    let norm = |r: Rate| ArpSettings { rate: r, ..ArpSettings::default() }.normalized(arp::P_RATE).unwrap();
    let point = |t: i64, v: f32| AutomationPoint { id: PointId::new(), tick: Tick(t), value: v, interpolation: Interpolation::Step };
    p.automation.push(AutomationCurve {
        id: CurveId::new(),
        name: "rate".into(),
        target: AutomationTarget { instance_id: p.channels[0].arpeggiator.as_ref().unwrap().id, param_id: arp::P_RATE },
        points: vec![point(0, norm(Rate::Sixteenth)), point(3840, norm(Rate::Eighth))],
        mode: rawdawg_project::AutomationMode::Read,
        disabled: false,
        pattern_id: Some(p.patterns[0].id),
    });
    rawdawg_project::validate(&p).unwrap();
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(2 * BAR, &mut || 256);
    let frames: Vec<u64> = rig.ons(0).into_iter().map(|(t, _)| t).collect();
    let expected: Vec<u64> = (0..16).map(|k| k * STEP).chain((0..8).map(|k| BAR + k * 2 * STEP)).collect();
    assert_eq!(frames, expected, "sixteenths in bar 1, eighths from bar 2");
    // a parameter change from the UI or a controller switches it off at once
    let arp_id = p.channels[0].arpeggiator.as_ref().unwrap().id;
    rig.send(EngineCommand::Param { instance: arp_id, id: ParamId(arp::P_ON), value: 0.0 });
    let off = rig.left.len() as u64;
    rig.run_to(off + BAR, &mut || 256);
    let later: Vec<(u64, u8)> = rig.ons(0).into_iter().filter(|(t, _)| *t >= off).collect();
    assert_eq!(later, [(off, 60), (off, 64), (off, 67)], "off: the chord plays as written at the loop's next pass, no step");
    let model = Instrument::play(&rig.events(0));
    model.assert_clean("switched off");
}

// ---- A17 (engine side): the arpeggiator's undo through the command history ----

#[test]
fn undoing_the_arpeggiators_creation_while_it_plays_ends_its_notes() {
    let mut p = project(None, &CEG_BAR);
    let ch = p.channels[0].id;
    let mut history = History::new();
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(STEP, &mut || 256);
    history.apply(&mut p, Command::SetChannelArpeggiator { channel_id: ch, arpeggiator: Some(arp_instance(on_with(Mode::Up))) }).unwrap();
    rig.install(&p);
    rig.run_to(5 * STEP + 100, &mut || 256);
    let switched = rig.ons(0);
    assert!(switched.len() > 4, "arpeggiated after the creation: {switched:?}");
    history.undo(&mut p).unwrap();
    assert!(p.channels[0].arpeggiator.is_none());
    rig.install(&p);
    let undone = rig.left.len() as u64;
    rig.run_to(BAR - 1, &mut || 256);
    assert!(rig.ons(0).iter().all(|(t, _)| *t < undone), "no step after the undo");
    let model = Instrument::play(&rig.events(0));
    model.assert_clean("undo");
    assert!(model.sounding.is_empty(), "the arpeggio's notes ended (the chord was taken over by the stage): {:?}", model.sounding);
}

// ---- A13 (engine): the busiest block allocates nothing ----

#[test]
fn an_arpeggiator_playing_its_worst_case_allocates_nothing_in_the_audio_path() {
    // 32 keys from the pattern, Chord over 4 octaves at 1/32T, 400 BPM, 4096-frame blocks
    let notes: Vec<(i64, i64, u8)> = (0..32).map(|k| (0, 3840, 24 + k as u8)).collect();
    let mut p = project(Some(ArpSettings { rate: Rate::ThirtySecondTriplet, octaves: 4, gate: 1.0, ..on_with(Mode::Chord) }), &notes);
    p.tempo[0].us_per_quarter = UsPerQuarter(150_000);
    let limits = EngineLimits::DEFAULT;
    let plan = compile(&p, 1, 4096, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SR, 4096, &limits);
    drop(engine.install_plan(plan));
    handle.send(EngineCommand::Play).unwrap();
    let mut l = vec![0.0f32; 4096];
    let mut r = vec![0.0f32; 4096];
    // warm up: voices and tables built before measuring
    for _ in 0..4 {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
    }
    let (_, allocs) = measure_rt(|| {
        for _ in 0..40 {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
        }
    });
    assert_eq!(allocs, 0, "no heap operation while arpeggiating");
    assert_eq!(engine.status().arp_dropped_keys.get(), 0);
}

// ---- review findings ----

#[test]
fn switched_on_by_a_plan_swap_while_playing_the_chord_starts_at_the_swap() {
    // a held chord, the arpeggiator created (on) between grid lines at 1/4 while the pattern plays:
    // its first step sounds at the swap, not at the next beat
    let mut base = project(None, &[(0, 3840, 60), (0, 3840, 64), (0, 3840, 67)]);
    base.patterns[0].length_ticks = Tick(3840);
    let mut with = base.clone();
    with.channels[0].arpeggiator = Some(Box::new(arp_instance(ArpSettings { rate: Rate::Quarter, ..on_with(Mode::Up) })));
    let mut rig = Rig::new(&base, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(30_000, &mut || 256);
    rig.install(&with);
    let swap = rig.left.len() as u64;
    rig.run_to(BAR, &mut || 256);
    let after: Vec<(u64, u8)> = rig.ons(0).into_iter().filter(|(t, _)| *t >= swap).collect();
    assert_eq!(after, [(swap, 60), (48_000, 64), (72_000, 67)], "the first step at the swap, then every beat");
}

#[test]
fn switched_off_as_a_pedal_lifts_the_synth_does_not_keep_sustaining() {
    // review 6315721402 (3): one device holds the pedal, the arpeggiator goes off at the frame
    // another device lifts it, the two in either source order; a note played afterwards ends
    for (holder, lifter) in [(EventSource::MidiDevice(1), EventSource::MidiDevice(0)), (EventSource::MidiDevice(0), EventSource::MidiDevice(1))] {
        let p = project(Some(on_with(Mode::Up)), &[]);
        let ch = p.channels[0].id;
        let arp = p.channels[0].arpeggiator.as_ref().unwrap().id;
        let mut rig = Rig::new(&p, 256);
        let at = |rig: &mut Rig, frame: u64, e: TimedEvent| rig.send(EngineCommand::LiveAt { channel: ch, event: e, stream_frame: frame });
        at(&mut rig, 1000, TimedEvent::new(0, holder, 0, EventKind::Control { cc: 64, value: 1.0 }));
        at(&mut rig, 1100, TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 60, 0.8));
        at(&mut rig, 20_000, TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 1, 60));
        rig.run_to(25_600, &mut || 256);
        // Off and the lift in the same frame (the block's first)
        rig.send(EngineCommand::Param { instance: arp, id: ParamId(arp::P_ON), value: 0.0 });
        at(&mut rig, 25_600, TimedEvent::new(0, lifter, 0, EventKind::Control { cc: 64, value: 0.0 }));
        // then a direct note, let go
        at(&mut rig, 30_000, TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 2, 67, 0.8));
        at(&mut rig, 31_000, TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 2, 67));
        rig.run_to(31_000 + 48_000, &mut || 256);
        let voices = rig.engine.status().active_voices.load(Ordering::Relaxed);
        assert_eq!(voices, 0, "{holder:?} held, {lifter:?} lifted at Off: the note is not sustained");
        let tail = &rig.left[(31_000 + 24_000) as usize..];
        assert!(tail.iter().all(|s| s.abs() < 1e-6), "{holder:?} / {lifter:?}: silent a second after the key came up");
    }
}

#[test]
fn removing_the_arpeggiator_keeps_a_taken_keys_release_from_the_instrument() {
    // review 6315721402 (4): a key held with the arpeggiator on, a panic, the arpeggiator removed
    // (undo of its creation), then the key comes up in a later block
    let base = project(None, &[]);
    let mut with = base.clone();
    with.channels[0].arpeggiator = Some(Box::new(arp_instance(on_with(Mode::Up))));
    let ch = with.channels[0].id;
    let mut rig = Rig::new(&with, 256);
    rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 7, 60, 0.8) });
    rig.run_to(10_000, &mut || 256);
    rig.send(EngineCommand::Panic { source: None });
    rig.run_to(12_000, &mut || 256);
    rig.install(&base);
    rig.run_to(20_000, &mut || 256);
    let up = rig.left.len() as u64;
    rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 7, 60) });
    rig.run_to(40_000, &mut || 256);
    let late: Vec<(u64, TimedEvent)> = rig.events(0).into_iter().filter(|(t, e)| *t >= up && matches!(e.kind, EventKind::NoteOff { .. })).collect();
    assert!(late.is_empty(), "the instrument never got that key: its release stays with the stage: {late:?}");
    let model = Instrument::play(&rig.events(0));
    model.assert_clean("removed after a panic");
}

// ---- review 6316106932 ----

#[test]
fn arpeggiate_writes_a_sparse_fast_chord_arpeggio_whole_as_playback_plays_it() {
    // (3) three keys held for a bar, Chord mode at 1/32T and 400 BPM: 48 steps of three notes
    let mut p = project(Some(ArpSettings { rate: Rate::ThirtySecondTriplet, gate: 0.5, ..on_with(Mode::Chord) }), &CEG_BAR);
    p.tempo[0].us_per_quarter = UsPerQuarter(150_000);
    let (pid, ch) = (p.patterns[0].id, p.channels[0].id);
    let written = rawdawg_audio_engine::arp::arpeggiate_pattern(&p, pid, ch, &|_| true, usize::MAX).expect("written whole");
    assert_eq!(written.len(), 48 * 3);
    // what playback plays, one pass
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    let tempo = rawdawg_transport::TempoMap::constant(UsPerQuarter(150_000));
    let bar = tempo.tick_to_frame(Tick(3840), SR) as u64;
    rig.run_to(bar, &mut || 256);
    let mut played: Vec<(i64, u8)> = rig.ons(0).into_iter().map(|(t, p)| (tempo.first_tick_at_or_after_frame(t as i64, SR).0, p)).collect();
    played.sort();
    let mut wrote: Vec<(i64, u8)> = written.iter().map(|w| (w.tick, w.pitch)).collect();
    wrote.sort();
    assert_eq!(wrote, played, "the same steps as playback");
}

#[test]
fn a_gate_between_ticks_is_written_out_within_half_a_tick() {
    // (4) a 33 % gate of a sixteenth ends at frame 1980 at 120 BPM, 3/5 of a tick past tick 79:
    // the written note ends on the nearest tick, half a tick at most from what plays
    let p = project(Some(ArpSettings { gate: 0.33, ..on_with(Mode::Up) }), &CEG_BAR);
    let (pid, ch) = (p.patterns[0].id, p.channels[0].id);
    let written = rawdawg_audio_engine::arp::arpeggiate_pattern(&p, pid, ch, &|_| true, usize::MAX).unwrap();
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(BAR, &mut || 256);
    let offs: Vec<u64> = rig.events(0).iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. })).map(|(t, _)| *t).collect();
    assert_eq!(offs.len(), written.len());
    let tempo = p.tempo_map().unwrap();
    for (w, played) in written.iter().zip(&offs) {
        let end = tempo.tick_to_frame(Tick(w.tick + w.duration), SR);
        assert!((end - *played as i64).abs() * 2 <= 25, "written end {end} vs played {played}: within half a tick (25 frames)");
    }
    assert_eq!(written.iter().map(|w| w.tick).collect::<Vec<_>>(), (0..16).map(|k| k * 240).collect::<Vec<_>>(), "starts exact");
}

/// Review 6316874561 (3): `extra` plain controllers (CC 0–62) in ticks 0–4, the pedal down at
/// tick 10, a key at ticks 12–16, the pedal up at tick 960; Up at sixteenths.
fn controller_boundary_project(extra: u32) -> Project {
    let mut p = project(Some(on_with(Mode::Up)), &[(12, 4, 60)]);
    let cc = |tick: i64, cc: u8, value: f32| rawdawg_project::ControllerEvent {
        id: rawdawg_types::ControllerEventId::new(),
        tick: Tick(tick),
        channel: 0,
        kind: rawdawg_project::ControllerKind::Cc { cc, value },
    };
    let mut controllers: Vec<rawdawg_project::ControllerEvent> = (0..extra).map(|k| cc(i64::from(k / 63) % 5, (k % 63) as u8, 0.5)).collect();
    controllers.extend([cc(10, 64, 1.0), cc(960, 64, 0.0)]);
    p.patterns[0].lanes[0].controllers = controllers;
    rawdawg_project::validate(&p).unwrap();
    p
}

#[test]
fn arpeggiate_refuses_a_pattern_denser_than_playback_takes_and_matches_it_up_to_that() {
    // (3) playback takes 256 recorded controllers a block and puts the rest off: 256 plain ones
    // and the pedal-down make 257 in the first ticks, the pedal-down could come after the key in
    // a 512-frame block, and nothing is written
    let over = controller_boundary_project(256);
    let (pid, ch) = (over.patterns[0].id, over.channels[0].id);
    let err = rawdawg_audio_engine::arp::arpeggiate_pattern(&over, pid, ch, &|_| true, usize::MAX).expect_err("denser than playback");
    assert!(err.contains("more recorded controllers at once"), "{err}");
    // one fewer: all fit a block, and the written steps are those playback plays, also in
    // 512-frame blocks (the pedal holds the key: four sixteenths to tick 960)
    let fits = controller_boundary_project(255);
    let (pid, ch) = (fits.patterns[0].id, fits.channels[0].id);
    let written = rawdawg_audio_engine::arp::arpeggiate_pattern(&fits, pid, ch, &|_| true, usize::MAX).expect("fits");
    let mut rig = Rig::new(&fits, 512);
    rig.send(EngineCommand::Play);
    rig.run_to(BAR, &mut || 512);
    let played: Vec<(i64, u8)> = rig.ons(0).into_iter().map(|(t, p)| ((t / 25) as i64, p)).collect();
    let wrote: Vec<(i64, u8)> = written.iter().map(|w| (w.tick, w.pitch)).collect();
    assert_eq!(wrote, played, "the same steps as playback");
    assert_eq!(wrote, [(12, 60), (240, 60), (480, 60), (720, 60)]);
}

#[test]
fn a_panic_releases_every_written_note_on_its_own_with_or_without_an_arpeggiator() {
    // review 6316874561 (1): written-out steps (Arpeggiate's, or pasted onto a channel with no
    // arpeggiator), 130 of them sounding on one with: a panic in a later block, before their
    // ends, gives each its own note-off (a VST3 plugin takes no all-notes-off)
    for (arp, count) in [(None, 1usize), (Some(on_with(Mode::Up)), 130)] {
        let mut p = project(arp, &[]);
        p.patterns[0].lanes[0].notes = (0..count)
            .map(|k| Note { id: NoteId::new(), tick: Tick(0), duration_ticks: Tick(3000), pitch: (k % 128) as u8, velocity: 0.8, channel: (k / 128) as u8, arpeggiated: true })
            .collect();
        rawdawg_project::validate(&p).unwrap();
        let mut rig = Rig::new(&p, 256);
        rig.send(EngineCommand::Play);
        rig.run_to(10_000, &mut || 256);
        let started = rig.ons(0).len();
        assert_eq!(started, count, "every written note sounds");
        let panic = rig.left.len() as u64;
        rig.send(EngineCommand::Panic { source: None });
        rig.run_to(panic + 2048, &mut || 256);
        let released = rig
            .events(0)
            .iter()
            .filter(|(t, e)| *t >= panic && matches!(e.kind, EventKind::NoteOff { note_id, .. } if note_id & rawdawg_types::events::WRITTEN_NOTE_ID != 0))
            .count();
        assert_eq!(released, count, "arpeggiator {}: each written note released at the panic", arp.is_some());
    }
}

// ---- review 6317198777 ----

#[test]
fn the_scheduler_attacks_a_note_only_with_its_release_owned() {
    // (1) 2049 written notes start in one block and end in a later one, on five racks (each
    // rack's note stage keeps 512 keys): the scheduler keeps 2048 releases for later, so the
    // 2049th attack is refused (counted), and a panic releases every note it did attack (a VST3
    // plugin takes no all-notes-off)
    let mut p = project(None, &[]);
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
        let note = Note { id: NoteId::new(), tick: Tick(0), duration_ticks: Tick(3000), pitch: (k % 128) as u8, velocity: 0.8, channel: ((k / 128) % 16) as u8, arpeggiated: true };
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
fn written_steps_take_keys_in_the_channels_note_stage() {
    // review 6355865288: a written step is a key of its channel's note stage like any other: 513
    // sounding at once on one rack, the 513th is refused (counted), never sent; a panic gives
    // each of the 512 its own release, and the schedule's own note-offs, later, reach nothing
    let mut p = project(None, &[]);
    p.patterns[0].lanes[0].notes = (0..513usize)
        .map(|k| Note { id: NoteId::new(), tick: Tick(0), duration_ticks: Tick(3000), pitch: (k % 128) as u8, velocity: 0.8, channel: (k / 128) as u8, arpeggiated: true })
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
    as_vst3(&rig, 0).assert_clean("written steps");
}

#[test]
fn a_channel_panic_releases_its_written_steps_once_and_leaves_other_racks_playing() {
    // review 6355865288 (1): rack A plays a written step (and two pattern notes), rack B a long
    // note; a panic of rack A alone (an all-notes-off sent to it live) gives each of A's notes
    // its own release there, the written step included (a hosted plugin acts on that one), and
    // none again at its scheduled end; B's note plays to its own end
    for arp in [None, Some(on_with(Mode::Up))] {
        let what = format!("arpeggiator {}", arp.is_some());
        let p = two_racks(arp);
        let a = p.channels[0].id;
        let mut rig = Rig::new(&p, 256);
        rig.send(EngineCommand::Play);
        rig.run_to(20_000, &mut || 256);
        let panic = rig.left.len() as u64;
        rig.send(EngineCommand::Live { channel: a, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None }) });
        // (past every scheduled end, tick 3000, before the pattern's next pass at tick 3840)
        rig.run_to(90_000, &mut || 256);
        let written_offs: Vec<u64> = rig
            .events(0)
            .iter()
            .filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { note_id, .. } if note_id & rawdawg_types::events::WRITTEN_NOTE_ID != 0))
            .map(|(t, _)| *t)
            .collect();
        assert_eq!(written_offs.len(), 1, "{what}: the written step released once: {written_offs:?}");
        assert!((panic..panic + 256).contains(&written_offs[0]), "{what}: at the panic ({panic}): {written_offs:?}");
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

/// A key at tick 12 (Up, sixteenths), and `points` step points of automation at tick 12 on the
/// instrument's master gain (`on_instrument`) or on the arpeggiator's gate.
fn automation_boundary_project(points: usize, on_instrument: bool) -> Project {
    use rawdawg_project::{AutomationCurve, AutomationMode, AutomationPoint, AutomationTarget, Interpolation};
    let mut p = project(Some(on_with(Mode::Up)), &[(12, 960, 60)]);
    let target = if on_instrument {
        AutomationTarget { instance_id: p.channels[0].instrument.id, param_id: rawdawg_synthesizer::params::MASTER_GAIN }
    } else {
        AutomationTarget { instance_id: p.channels[0].arpeggiator.as_ref().unwrap().id, param_id: arp::P_GATE }
    };
    p.automation.push(AutomationCurve {
        id: rawdawg_types::CurveId::new(),
        name: "many".into(),
        target,
        points: (0..points)
            .map(|k| AutomationPoint { id: rawdawg_types::PointId::new(), tick: Tick(12), value: 0.5 + (k % 2) as f32 * 0.1, interpolation: Interpolation::Step })
            .collect(),
        mode: rawdawg_project::AutomationMode::Read,
        disabled: false,
        pattern_id: Some(p.patterns[0].id),
    });
    let _ = AutomationMode::Read;
    rawdawg_project::validate(&p).unwrap();
    p
}

#[test]
fn arpeggiate_counts_the_instruments_automation_and_its_own_apart() {
    // (2) the instrument's automation shares the channel's stage with the key: 4100 writes at the
    // key's frame fill it, playback drops the key, and nothing is written. The arpeggiator's own
    // automation has a stage of its own: 4100 writes there refuse the conversion too
    for on_instrument in [true, false] {
        let p = automation_boundary_project(4100, on_instrument);
        let (pid, ch) = (p.patterns[0].id, p.channels[0].id);
        let err = rawdawg_audio_engine::arp::arpeggiate_pattern(&p, pid, ch, &|_| true, usize::MAX).expect_err("denser than playback");
        assert!(err.contains("more events at once"), "instrument {on_instrument}: {err}");
    }
    // 4000 writes on the instrument beside a 32-key chord in Chord mode at 1/32T: they fit the
    // channel's stage and the arpeggio plays whole (the note stage never refuses for room), but
    // written in, the chord's notes and the writes would crowd the channel's stage in a block:
    // refused rather than write notes playback would drop
    let mut dense = automation_boundary_project(4000, true);
    dense.channels[0].arpeggiator = Some(Box::new(arp_instance(ArpSettings { rate: Rate::ThirtySecondTriplet, ..on_with(Mode::Chord) })));
    dense.patterns[0].lanes[0].notes =
        (0..32u8).map(|k| Note { id: NoteId::new(), tick: Tick(12), duration_ticks: Tick(960), pitch: 40 + k, velocity: 0.8, channel: 0, arpeggiated: false }).collect();
    rawdawg_project::validate(&dense).unwrap();
    let (pid, ch) = (dense.patterns[0].id, dense.channels[0].id);
    let err = rawdawg_audio_engine::arp::arpeggiate_pattern(&dense, pid, ch, &|_| true, usize::MAX).expect_err("written in, the steps would not all fit");
    assert!(err.contains("written out, its notes would put more events at once"), "{err}");
    // a hundred writes on the instrument: they pass through the arpeggiator beside the key, and
    // the written steps are those playback plays
    let p = automation_boundary_project(100, true);
    let (pid, ch) = (p.patterns[0].id, p.channels[0].id);
    let written = rawdawg_audio_engine::arp::arpeggiate_pattern(&p, pid, ch, &|_| true, usize::MAX).expect("fits");
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(BAR, &mut || 256);
    let played: Vec<(i64, u8)> = rig.ons(0).into_iter().map(|(t, p)| ((t / 25) as i64, p)).collect();
    assert_eq!(written.iter().map(|w| (w.tick, w.pitch)).collect::<Vec<_>>(), played);
    assert_eq!(played.len(), 5, "the key held from tick 12 to 972: five sixteenths");
}

#[test]
fn arpeggiate_skips_the_quiet_time_of_a_pattern_of_the_longest_length() {
    // (3) one short note at the start of a pattern of 2^40 ticks (and, the second time, one near
    // its end): written in moments, not one block of 4096 frames after another to the end
    for late in [false, true] {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let length = rawdawg_project::validate::MAX_TICK;
            let mut p = project(Some(on_with(Mode::Up)), &[(0, 120, 60)]);
            p.patterns[0].length_ticks = Tick(length);
            if late {
                p.patterns[0].lanes[0].notes.push(Note {
                    id: NoteId::new(),
                    tick: Tick(length - 960),
                    duration_ticks: Tick(480),
                    pitch: 64,
                    velocity: 0.8,
                    channel: 0,
                    arpeggiated: false,
                });
            }
            rawdawg_project::validate(&p).unwrap();
            let (pid, ch) = (p.patterns[0].id, p.channels[0].id);
            let _ = tx.send(rawdawg_audio_engine::arp::arpeggiate_pattern(&p, pid, ch, &|_| true, usize::MAX));
        });
        let written = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("finished in moments").expect("written");
        let length = rawdawg_project::validate::MAX_TICK;
        // (2^40 is 16 ticks past a sixteenth's grid line: the late key's later steps fall on the
        // grid, 224 and 464 ticks after it)
        let expected: Vec<(i64, u8)> = if late { vec![(0, 60), (length - 960, 64), (length - 960 + 224, 64), (length - 960 + 464, 64)] } else { vec![(0, 60)] };
        assert_eq!(written.iter().map(|w| (w.tick, w.pitch)).collect::<Vec<_>>(), expected, "late {late}");
    }
}

// ---- review 6317460712 ----

/// Rack A (the default synth, row 0, the arpeggiator `arp`) with a pattern key that ends at tick
/// 960, a written note and a pattern key that sound past tick 1600; rack B (a synth, row 1)
/// with a key that sounds past it too.
fn two_racks(arp: Option<ArpSettings>) -> Project {
    let note =
        |tick: i64, dur: i64, pitch: u8, arpeggiated: bool| Note { id: NoteId::new(), tick: Tick(tick), duration_ticks: Tick(dur), pitch, velocity: 0.8, channel: 0, arpeggiated };
    let mut p = project(arp, &[]);
    p.patterns[0].lanes[0].notes = vec![note(0, 960, 60, false), note(0, 3000, 64, true), note(0, 3000, 67, false)];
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
        arpeggiator: None,
    };
    p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: b.id, notes: vec![note(0, 3000, 48, false)], controllers: vec![] });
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
    for arp in [None, Some(on_with(Mode::Up))] {
        for remove in [false, true] {
            let what = format!("arpeggiator {}, {}", arp.is_some(), if remove { "removed" } else { "moved" });
            let mut p = two_racks(arp);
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
                let late = rig.ons(0).into_iter().filter(|(t, p)| *t >= 24_100 && *p == 60).count();
                assert_eq!(late, 0, "{what}: the key that ended at tick 960 left rack A's note stage");
            }
        }
    }
}

#[test]
fn arpeggiate_counts_the_notes_every_channel_keeps_sounding() {
    // review 6317460712 (2): the scheduler keeps a place for each note sounding, every channel's
    // (2048). Rack B holds `others` notes from tick 0 to 3000; rack A's key comes at tick 12
    let pattern = |others: usize| {
        let mut p = two_racks(Some(on_with(Mode::Up)));
        p.patterns[0].lanes[0].notes = vec![Note { id: NoteId::new(), tick: Tick(12), duration_ticks: Tick(960), pitch: 60, velocity: 0.8, channel: 0, arpeggiated: false }];
        p.patterns[0].lanes[1].notes = (0..others)
            .map(|k| Note { id: NoteId::new(), tick: Tick(0), duration_ticks: Tick(3000), pitch: (k % 128) as u8, velocity: 0.8, channel: (k / 128) as u8, arpeggiated: false })
            .collect();
        rawdawg_project::validate(&p).unwrap();
        p
    };
    let played = |p: &Project| {
        let mut rig = Rig::new(p, 256);
        rig.send(EngineCommand::Play);
        rig.run_to(30_000, &mut || 256);
        rig.ons(0).into_iter().map(|(t, pitch)| ((t / 25) as i64, pitch)).collect::<Vec<_>>()
    };
    // 2048 on B take every place: playback refuses A's key and plays nothing there, so nothing
    // is written for it
    let full = pattern(2048);
    assert!(played(&full).is_empty(), "the key finds no place in playback");
    let (pid, a) = (full.patterns[0].id, full.channels[0].id);
    let err = rawdawg_audio_engine::arp::arpeggiate_pattern(&full, pid, a, &|_| true, usize::MAX).expect_err("the pool is full");
    assert!(err.contains("notes sounding at once across its channels"), "{err}");
    // with room kept (a block after the key, two before it), the key plays and the arpeggio
    // written is what played; written in, it plays the same
    let mut fits = pattern(2000);
    let before = played(&fits);
    assert_eq!(before.len(), 5, "the key held from tick 12 to 972: five sixteenths");
    let (pid, a) = (fits.patterns[0].id, fits.channels[0].id);
    let written = rawdawg_audio_engine::arp::arpeggiate_pattern(&fits, pid, a, &|_| true, usize::MAX).expect("room kept");
    assert_eq!(written.iter().map(|w| (w.tick, w.pitch)).collect::<Vec<_>>(), before);
    fits.pattern_mut(pid).unwrap().lanes[0].notes = written
        .iter()
        .map(|w| Note { id: NoteId::new(), tick: Tick(w.tick), duration_ticks: Tick(w.duration), pitch: w.pitch, velocity: w.velocity, channel: w.channel, arpeggiated: true })
        .collect();
    assert_eq!(played(&fits), before, "the written notes find their places too");
    // four short keys a thousand ticks apart, each a whole note's step that sounds on: one key
    // at a time takes a place, but written in, the four notes would sound together. With 2046
    // notes on B (ticks 1500 to 3000) each key finds its place, the written notes would not
    let spaced = |others: usize| {
        let mut p = two_racks(Some(ArpSettings { rate: Rate::Whole, gate: 1.0, ..on_with(Mode::Up) }));
        p.patterns[0].lanes[0].notes = [0, 1000, 2000, 2900]
            .iter()
            .map(|&t| Note { id: NoteId::new(), tick: Tick(t), duration_ticks: Tick(20), pitch: 60, velocity: 0.8, channel: 0, arpeggiated: false })
            .collect();
        p.patterns[0].lanes[1].notes = (0..others)
            .map(|k| Note { id: NoteId::new(), tick: Tick(1500), duration_ticks: Tick(1500), pitch: (k % 128) as u8, velocity: 0.8, channel: (k / 128) as u8, arpeggiated: false })
            .collect();
        rawdawg_project::validate(&p).unwrap();
        p
    };
    let whole_bar = |p: &Project| {
        let mut rig = Rig::new(p, 256);
        rig.send(EngineCommand::Play);
        rig.run_to(BAR - 1, &mut || 256);
        rig.ons(0).len()
    };
    let crowded = spaced(2046);
    assert_eq!(whole_bar(&crowded), 4, "each key's step plays: the stage's notes take no place");
    let (pid, a) = (crowded.patterns[0].id, crowded.channels[0].id);
    let err = rawdawg_audio_engine::arp::arpeggiate_pattern(&crowded, pid, a, &|_| true, usize::MAX).expect_err("written, they would not all find a place");
    assert!(err.contains("written out, its notes would sound with more notes at once"), "{err}");
    let alone = spaced(0);
    let steps = rawdawg_audio_engine::arp::arpeggiate_pattern(&alone, alone.patterns[0].id, alone.channels[0].id, &|_| true, usize::MAX).expect("alone it fits");
    assert_eq!(steps.len(), 4);
    let mut forced = crowded.clone();
    forced.patterns[0].lanes[0].notes = steps
        .iter()
        .map(|w| Note { id: NoteId::new(), tick: Tick(w.tick), duration_ticks: Tick(w.duration), pitch: w.pitch, velocity: w.velocity, channel: w.channel, arpeggiated: true })
        .collect();
    assert!(whole_bar(&forced) < 4, "written in anyway, a note finds no place in playback");
}

/// Rack A's `keys` (from C4 up) held from tick 0 in `mode` (quarter-note steps, half gate)
/// and `writes` writes of the instrument's gain at tick 984 (frame 24 600): a point more (the
/// first sets the value the curve starts with, written at tick 0).
fn pressure_project(writes: usize, keys: u8, mode: Mode) -> Project {
    use rawdawg_project::{AutomationCurve, AutomationMode, AutomationPoint, AutomationTarget, Interpolation};
    let notes: Vec<(i64, i64, u8)> = (0..keys).map(|k| (0, 3840, 60 + k)).collect();
    let mut p = project(Some(ArpSettings { rate: Rate::Quarter, gate: 0.5, ..on_with(mode) }), &notes);
    p.automation.push(AutomationCurve {
        id: rawdawg_types::CurveId::new(),
        name: "pressure".into(),
        target: AutomationTarget { instance_id: p.channels[0].instrument.id, param_id: rawdawg_synthesizer::params::MASTER_GAIN },
        points: (0..=writes)
            .map(|k| AutomationPoint { id: rawdawg_types::PointId::new(), tick: Tick(984), value: 0.5 + (k % 2) as f32 * 0.1, interpolation: Interpolation::Step })
            .collect(),
        mode: AutomationMode::Read,
        disabled: false,
        pattern_id: Some(p.patterns[0].id),
    });
    rawdawg_project::validate(&p).unwrap();
    p
}

/// The instrument's note-ons (tick, pitch) of a bar of `p` played in blocks of `size` frames.
fn ons_in_blocks(p: &Project, size: usize) -> Vec<(i64, u8)> {
    let mut rig = Rig::new(p, 8192);
    rig.send(EngineCommand::Play);
    rig.run_to(BAR, &mut || size);
    rig.ons(0).into_iter().map(|(t, pitch)| ((t / 25) as i64, pitch)).collect()
}

#[test]
fn the_note_stage_plays_the_same_steps_in_any_block_partition() {
    // reviews 6317460712 (3), 6325509934 (2), invariant N5: the note stage never refuses for
    // room, so however the engine cuts its blocks, the same steps play. A step at frame 24 000
    // and 4096 writes at 24 600 (a block of 8000 frames from 24 000 holds both); a chord of four
    // beside 4093 writes; and pressure across the loop (4090 writes just before it, a key at
    // 1/32T and 400 BPM after it)
    let mut wrap = pressure_project(4090, 1, Mode::Up);
    wrap.tempo[0].us_per_quarter = UsPerQuarter(150_000);
    wrap.channels[0].arpeggiator = Some(Box::new(arp_instance(ArpSettings { rate: Rate::ThirtySecondTriplet, gate: 0.5, ..on_with(Mode::Up) })));
    wrap.patterns[0].lanes[0].notes[0].duration_ticks = Tick(2000);
    for pt in wrap.automation[0].points.iter_mut() {
        pt.tick = Tick(3830);
    }
    rawdawg_project::validate(&wrap).unwrap();
    for (what, p, total) in [("one key", pressure_project(4096, 1, Mode::Up), BAR), ("a chord", pressure_project(4093, 4, Mode::Chord), BAR), ("the loop", wrap, 2 * 28_800)] {
        let played = |size: usize| {
            let mut rig = Rig::new(&p, 8192);
            rig.send(EngineCommand::Play);
            rig.run_to(total, &mut || size);
            assert_eq!(rig.engine.status().dropped_events.get(), 0, "{what}, blocks of {size}: nothing dropped");
            rig.ons(0)
        };
        let reference = played(8192);
        assert!(!reference.is_empty());
        for size in [8000, 256, 7777, 7200, 1] {
            assert_eq!(played(size), reference, "{what}: blocks of {size} play what blocks of 8192 do");
        }
    }
    // and Arpeggiate writes what they play
    let p = pressure_project(4091, 4, Mode::Chord);
    let (pid, ch) = (p.patterns[0].id, p.channels[0].id);
    let mut written: Vec<(i64, u8)> = rawdawg_audio_engine::arp::arpeggiate_pattern(&p, pid, ch, &|_| true, usize::MAX).expect("fits").iter().map(|w| (w.tick, w.pitch)).collect();
    written.sort_unstable();
    let mut played = ons_in_blocks(&p, 7777);
    played.sort_unstable();
    assert_eq!(played, written);
}

#[test]
fn arpeggiate_refuses_written_notes_that_would_crowd_the_channel_where_the_steps_did_not() {
    // review 6317460712 (3), the pattern as it will be: a chord of 32 keys (Chord, quarter
    // notes, the shortest gate) and 4050 writes at tick 984. The arpeggio fits (its notes go to
    // the instrument past the channel's stage, the keys come at tick 0), but written in, a block
    // from frame 24 000 would stage the chord's 32 notes, their 32 ends and the writes: more than
    // the stage takes
    let with_gate = |writes: usize| {
        let mut p = pressure_project(writes, 32, Mode::Chord);
        p.channels[0].arpeggiator = Some(Box::new(arp_instance(ArpSettings { rate: Rate::Quarter, gate: arp::MIN_GATE, ..on_with(Mode::Chord) })));
        rawdawg_project::validate(&p).unwrap();
        p
    };
    let p = with_gate(4050);
    let at_960 = |ons: &[(i64, u8)]| ons.iter().filter(|(t, _)| *t == 960).count();
    assert_eq!(at_960(&ons_in_blocks(&p, 8000)), 32, "as it is, every block plays the chord");
    let (pid, ch) = (p.patterns[0].id, p.channels[0].id);
    let err = rawdawg_audio_engine::arp::arpeggiate_pattern(&p, pid, ch, &|_| true, usize::MAX).expect_err("written, they would crowd the stage");
    assert!(err.contains("written out, its notes would put more events at once on the channel"), "{err}");
    // written in anyway (the arpeggio does not depend on the writes), the block drops notes
    let quiet = with_gate(0);
    let steps = rawdawg_audio_engine::arp::arpeggiate_pattern(&quiet, quiet.patterns[0].id, quiet.channels[0].id, &|_| true, usize::MAX).expect("without the writes");
    let mut forced = p.clone();
    forced.patterns[0].lanes[0].notes = steps
        .iter()
        .map(|w| Note { id: NoteId::new(), tick: Tick(w.tick), duration_ticks: Tick(w.duration), pitch: w.pitch, velocity: w.velocity, channel: w.channel, arpeggiated: true })
        .collect();
    assert!(at_960(&ons_in_blocks(&forced, 8000)) < 32, "written in, the block from 24 000 cannot stage the whole chord");
}

#[test]
fn arpeggiate_keeps_room_for_a_restore_an_edit_while_playing_writes() {
    // review 6317460712 (3): an edit while playing (or a seek) restores the lane's recorded
    // controllers (ten here, set at tick 0) and the automated gain in the next block, wherever
    // it falls: eleven more events in the channel's stage. Beside `writes` writes at tick 984,
    // with the edit just before the block from frame 24 000, 4086 writes and the restore are
    // more than the stage takes (playback drops one, counted), so Arpeggiate refuses; 4085 fit
    let with_controllers = |writes: usize| {
        let mut p = pressure_project(writes, 4, Mode::Chord);
        p.patterns[0].lanes[0].controllers = (20..30u8)
            .map(|cc| rawdawg_project::ControllerEvent {
                id: rawdawg_types::ControllerEventId::new(),
                tick: Tick(0),
                channel: 0,
                kind: rawdawg_project::ControllerKind::Cc { cc, value: 0.5 },
            })
            .collect();
        rawdawg_project::validate(&p).unwrap();
        p
    };
    let dropped_with = |p: &Project, edit: bool| {
        let mut rig = Rig::new(p, 8192);
        rig.send(EngineCommand::Play);
        rig.run_to(24_000, &mut || 8000);
        if edit {
            rig.install(p);
        }
        rig.run_to(BAR, &mut || 8000);
        rig.engine.status().dropped_events.get()
    };
    let p = with_controllers(4086);
    assert_eq!(dropped_with(&p, false), 0, "without an edit the stage takes the writes");
    assert!(dropped_with(&p, true) > 0, "an edit's restore beside them is one too many");
    let (pid, ch) = (p.patterns[0].id, p.channels[0].id);
    let err = rawdawg_audio_engine::arp::arpeggiate_pattern(&p, pid, ch, &|_| true, usize::MAX).expect_err("a restore can crowd the stage");
    assert!(err.contains("more events at once"), "{err}");
    assert_eq!(dropped_with(&with_controllers(4085), true), 0, "one write fewer: room for the restore");
}

#[test]
fn an_edit_while_playing_never_gives_a_sounding_notes_id_to_another() {
    // review 6318754212 (1): two C4s on one MIDI channel, ticks 0–2000 and 300–2600. The first
    // is deleted while it sounds, before the second starts: the edited schedule's first note is
    // the second one. Each attack keeps its own id, so the first's release at tick 2000 ends
    // the first and the second plays to tick 2600 (written out or not, arpeggiator or none)
    for written in [true, false] {
        for arp in [None, Some(ArpSettings { on: false, ..ArpSettings::default() })] {
            let what = format!("written {written}, arpeggiator {}", arp.is_some());
            let c4 =
                |tick: i64, end: i64| Note { id: NoteId::new(), tick: Tick(tick), duration_ticks: Tick(end - tick), pitch: 60, velocity: 0.8, channel: 0, arpeggiated: written };
            let mut p = project(arp, &[]);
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
            model.assert_clean(&what);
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
fn a_channel_without_an_arpeggiator_refuses_keys_beyond_its_ledger_and_an_arpeggiator_takes_over_the_rest() {
    // reviews 6324898078, 6325258161, 6325509934 (owner decision 2026-12-14, N1–N4, N6): with no
    // arpeggiator the channel's note stage still owns the notes. 513 live keys over five MIDI
    // channels: the 513th is refused (counted) and never reaches the instrument. An arpeggiator
    // created then (switched on or off) changes only the settings: switched on, it ends each
    // direct note with its own note-off; nothing ends every note at once. Every key-up after
    // reaches the instrument only for a note it still has
    let n = rawdawg_audio_engine::arp::LEDGER_KEYS as u32 + 1;
    let key = |k: u32| (EventSource::MidiDevice(1), (k / 128) as u8, k + 1, (k % 128) as u8);
    for on in [true, false] {
        let what = format!("on {on}");
        let without = project(None, &[]);
        let ch = without.channels[0].id;
        let mut rig = Rig::new(&without, 256);
        send_live(
            &mut rig,
            ch,
            (0..n).map(|k| {
                let (src, mch, id, pitch) = key(k);
                TimedEvent::note_on(0, src, mch, id, pitch, 0.05)
            }),
        );
        rig.run_to(10_000, &mut || 256);
        assert_eq!(rig.ons(0).len(), n as usize - 1, "{what}: every key but the 513th plays directly");
        assert!(rig.engine.status().dropped_events.get() >= 1, "{what}: the refused key is counted");
        let mut with = without.clone();
        with.channels[0].arpeggiator = Some(Box::new(arp_instance(ArpSettings { on, ..on_with(Mode::Up) })));
        rig.install(&with);
        let created = rig.left.len() as u64;
        rig.run_to(created + 3 * STEP, &mut || 256);
        let at_creation: Vec<EventKind> = rig.events(0).iter().filter(|(t, _)| *t == created).map(|(_, e)| e.kind).collect();
        assert!(!at_creation.iter().any(|k| matches!(k, EventKind::AllNotesOff { .. })), "{what}: nothing ends every note");
        let offs = at_creation.iter().filter(|k| matches!(k, EventKind::NoteOff { .. })).count();
        assert_eq!(offs, if on { n as usize - 1 } else { 0 }, "{what}: switched on, each direct note ends with its own note-off");
        let up = rig.left.len() as u64;
        send_live(
            &mut rig,
            ch,
            (0..n).map(|k| {
                let (src, mch, id, pitch) = key(k);
                TimedEvent::note_off(0, src, mch, id, pitch)
            }),
        );
        rig.run_to(up + BAR, &mut || 256);
        let model = Instrument::play(&rig.events(0));
        model.assert_clean(&what);
        assert!(model.sounding.is_empty(), "{what}: {:?}", model.sounding);
        assert!(
            !rig.events(0).iter().any(|(_, e)| matches!(e.kind, EventKind::NoteOn { note_id, .. } | EventKind::NoteOff { note_id, .. } if note_id == n)),
            "{what}: the 513th never reaches the instrument"
        );
        assert_eq!(rawdawg_dsp::math::peak(&rig.left[(up + BAR / 2) as usize..]), 0.0, "{what}: the synth falls silent");
    }
}

#[test]
fn keys_refused_without_an_arpeggiator_leave_a_later_one_nothing_to_end() {
    // review 6325258161 (2): with no arpeggiator, 513 keys (one past the ledger) come up with the
    // pedal up; then a C4 is held and an arpeggiator is created, off. Nothing is left to end: C4
    // plays on to its own key-up, which reaches the instrument
    let without = project(None, &[]);
    let ch = without.channels[0].id;
    let mut rig = Rig::new(&without, 256);
    let src = EventSource::MidiDevice(1);
    let n = rawdawg_audio_engine::arp::LEDGER_KEYS as u32 + 1;
    send_live(&mut rig, ch, (0..n).map(|k| TimedEvent::note_on(0, src, (k / 128) as u8, k + 1, (k % 128) as u8, 0.05)));
    rig.run_to(5_000, &mut || 256);
    assert_eq!(rig.ons(0).len(), n as usize - 1, "every key but the 513th plays");
    send_live(&mut rig, ch, (0..n).map(|k| TimedEvent::note_off(0, src, (k / 128) as u8, k + 1, (k % 128) as u8)));
    rig.run_to(40_000, &mut || 256);
    rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, src, 7, 5000, 60, 0.8) });
    rig.run_to(45_000, &mut || 256);
    let mut with = without.clone();
    with.channels[0].arpeggiator = Some(Box::new(arp_instance(ArpSettings { on: false, rate: Rate::Eighth, ..ArpSettings::default() })));
    rig.install(&with);
    let created = rig.left.len() as u64;
    rig.run_to(created + BAR, &mut || 256);
    assert!(!rig.events(0).iter().any(|(t, e)| *t >= created && matches!(e.kind, EventKind::AllNotesOff { .. } | EventKind::NoteOff { .. })), "nothing ends at the creation");
    assert!(rawdawg_dsp::math::peak(&rig.left[(created + BAR / 2) as usize..]) > 0.01, "C4 plays on");
    rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_off(0, src, 7, 5000, 60) });
    let up = rig.left.len() as u64;
    rig.run_to(up + BAR, &mut || 256);
    assert!(rig.events(0).iter().any(|(t, e)| *t >= up && matches!(e.kind, EventKind::NoteOff { note_id: 5000, .. })), "C4's own key-up ends it");
    let model = Instrument::play(&rig.events(0));
    model.assert_clean("drained");
    assert!(model.sounding.is_empty(), "{:?}", model.sounding);
}

#[test]
fn removing_the_arpeggiator_keeps_a_refused_keys_release_from_the_instrument() {
    // reviews 6325258161 (3), 6325509934 (3): off, the ledger's 512 keys and a C4 on MIDI channel
    // 9 that is refused; the 512 come up and the arpeggiator is removed while C4 is held. The
    // channel's note stage stays in charge (it always is): the refused key's key-up never reaches
    // the instrument, which never got its attack (a MIDI-only plugin would end any C4 sounding on
    // that channel, a written one say). A new C4 then plays to its own key-up
    let mut p = project(Some(ArpSettings::default()), &[]);
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p, 256);
    let src = EventSource::MidiDevice(1);
    let send = |rig: &mut Rig, e: TimedEvent| rig.send(EngineCommand::Live { channel: ch, event: e });
    let n = rawdawg_audio_engine::arp::LEDGER_KEYS as u32;
    send_live(&mut rig, ch, (0..n).map(|k| TimedEvent::note_on(0, src, (k / 128) as u8, k + 1, (k % 128) as u8, 0.05)));
    send(&mut rig, TimedEvent::note_on(0, src, 9, 5000, 60, 0.8));
    rig.run_to(5_000, &mut || 256);
    assert_eq!(rig.ons(0).len(), n as usize, "the ledger's keys play, the refused C4 does not");
    send_live(&mut rig, ch, (0..n).map(|k| TimedEvent::note_off(0, src, (k / 128) as u8, k + 1, (k % 128) as u8)));
    rig.run_to(20_000, &mut || 256);
    p.channels[0].arpeggiator = None;
    rig.install(&p);
    rig.run_to(30_000, &mut || 256);
    send(&mut rig, TimedEvent::note_off(0, src, 9, 5000, 60));
    rig.run_to(35_000, &mut || 256);
    send(&mut rig, TimedEvent::note_on(0, src, 9, 5001, 60, 0.8));
    rig.run_to(60_000, &mut || 256);
    let events = rig.events(0);
    assert!(
        !events.iter().any(|(_, e)| matches!(e.kind, EventKind::NoteOn { note_id: 5000, .. } | EventKind::NoteOff { note_id: 5000, .. })),
        "the refused C4 never reaches the instrument"
    );
    assert!(rawdawg_dsp::math::peak(&rig.left[50_000..]) > 0.01, "the new C4 plays on");
    send(&mut rig, TimedEvent::note_off(0, src, 9, 5001, 60));
    rig.run_to(60_000 + BAR, &mut || 256);
    let model = Instrument::play(&rig.events(0));
    model.assert_clean("removed");
    assert!(model.sounding.is_empty(), "{:?}", model.sounding);
}

#[test]
fn a_senders_all_notes_off_reaches_an_instrument_that_takes_it_and_becomes_note_offs_for_another() {
    // review 6359260330 (1): the engine tells each channel's note stage what its instrument
    // takes, every block. A native synth takes a sender's CC 123 as one release of its notes on
    // that MIDI channel: it gets the CC 123 and no note-off of the stage's for those keys; an
    // instrument that does not (a hosted plugin) gets a note-off for each, oldest press first,
    // and no CC 123
    let p = project(None, &[]);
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

#[test]
fn arpeggiate_writes_only_keys_the_channels_note_stage_admits_among_every_note_it_plays() {
    // review 6359260330 (2): written steps from tick 0 hold `earlier` of the rack's 512 keys; a
    // two-key chord from tick 12 over two grid lines (Up, half notes, 50 % gate: a step's
    // release is far behind the next, even counted two blocks late), the notes Arpeggiate takes.
    // With 511 playback admits only C4 and repeats it, so nothing is written (the conversion
    // counts the written steps too); with 510 both keys find a key in playback, and so do the
    // steps written for them, and the arpeggio written is what plays
    let pattern = |earlier: usize| {
        let mut p = project(Some(ArpSettings { rate: Rate::Half, ..on_with(Mode::Up) }), &[]);
        let note = |tick: i64, dur: i64, pitch: u8, channel: u8, arpeggiated: bool| Note {
            id: NoteId::new(),
            tick: Tick(tick),
            duration_ticks: Tick(dur),
            pitch,
            velocity: 0.8,
            channel,
            arpeggiated,
        };
        p.patterns[0].lanes[0].notes = vec![note(12, 3000, 60, 0, false), note(12, 3000, 64, 0, false)];
        p.patterns[0].lanes[0].notes.extend((0..earlier).map(|k| note(0, 3000, (k % 128) as u8, 4 + (k / 128) as u8, true)));
        rawdawg_project::validate(&p).unwrap();
        p
    };
    // (one pass: the pattern loops at 96 000 frames)
    let played = |p: &Project| {
        let mut rig = Rig::new(p, 256);
        rig.send(EngineCommand::Play);
        rig.run_to(90_000, &mut || 256);
        rig.events(0)
            .into_iter()
            .filter_map(|(t, e)| match e.kind {
                EventKind::NoteOn { note_id, pitch, .. } if note_id & rawdawg_types::events::WRITTEN_NOTE_ID == 0 => Some(((t / 25) as i64, pitch)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let full = pattern(511);
    let pitches: Vec<u8> = played(&full).into_iter().map(|(_, p)| p).collect();
    assert_eq!(pitches, [60, 60], "playback admits C4 alone and repeats it");
    let (pid, ch) = (full.patterns[0].id, full.channels[0].id);
    let err = rawdawg_audio_engine::arp::arpeggiate_pattern(&full, pid, ch, &|_| true, usize::MAX).expect_err("a key playback leaves out");
    assert!(err.contains("playback could leave out some of these keys"), "{err}");
    let mut fits = pattern(510);
    let before = played(&fits);
    assert_eq!(before.iter().map(|(_, p)| *p).collect::<Vec<_>>(), [60, 64], "both keys play");
    let written = rawdawg_audio_engine::arp::arpeggiate_pattern(&fits, pid_of(&fits), fits.channels[0].id, &|_| true, usize::MAX).expect("every key admitted");
    assert_eq!(written.iter().map(|w| (w.tick, w.pitch)).collect::<Vec<_>>(), before, "what playback plays");
    let lane = &mut fits.patterns[0].lanes[0].notes;
    lane.retain(|n| n.arpeggiated);
    lane.extend(written.iter().map(|w| Note {
        id: NoteId::new(),
        tick: Tick(w.tick),
        duration_ticks: Tick(w.duration),
        pitch: w.pitch,
        velocity: w.velocity,
        channel: w.channel,
        arpeggiated: true,
    }));
    let mut rig = Rig::new(&fits, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(90_000, &mut || 256);
    let after: Vec<(i64, u8)> = rig.ons(0).into_iter().filter(|(t, _)| *t > 0).map(|(t, p)| ((t / 25) as i64, p)).collect();
    assert_eq!(after, before, "written in, the steps play the same");
}

fn pid_of(p: &Project) -> rawdawg_types::PatternId {
    p.patterns[0].id
}

#[test]
fn a_panic_of_one_rack_frees_its_notes_places_for_the_schedule_at_once() {
    // review 6359260330 (3): 2048 long notes over four racks (512 each, from tick 12, frame 300)
    // fill the scheduler's places; rack A's panic (an all-notes-off sent to it alone) ends its
    // 512 at once, so a long note on a fifth rack, after the panic but before their scheduled
    // ends, finds a place and plays (each of A's notes released once, at the panic). The panic
    // comes later, or timed in the very block that attacks A's notes, after them
    let mut p = project(None, &[]);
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
    for k in 0..2048usize {
        let note =
            Note { id: NoteId::new(), tick: Tick(12), duration_ticks: Tick(3000), pitch: (k % 128) as u8, velocity: 0.8, channel: ((k / 128) % 16) as u8, arpeggiated: false };
        p.patterns[0].lanes[k % 4].notes.push(note);
    }
    // the fifth rack's note: tick 1000 (frame 25 000) for 500 ticks, over several blocks
    p.patterns[0].lanes[4].notes.push(Note { id: NoteId::new(), tick: Tick(1000), duration_ticks: Tick(500), pitch: 72, velocity: 0.8, channel: 0, arpeggiated: false });
    rawdawg_project::validate(&p).unwrap();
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
    let p = project(None, &[(1000, 26, 60), (1025, 2, 62), (1028, 200, 64), (900, 400, 67)]);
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
    assert_eq!(stands, sorted(vec![(25_625, true, 62), (25_650, false, 60), (25_675, false, 62), (25_700, true, 64), (25_800, false, 64), (25_800, false, 67)]), "the panic stands");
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
