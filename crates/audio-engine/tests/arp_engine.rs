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
                ch.processor = Box::new(Probe { inner, channel: ci, log: self.log.clone(), at: self.at.clone() });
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
        for &(t, e) in events {
            match e.kind {
                EventKind::NoteOn { note_id, pitch, .. } => {
                    if m.sounding.insert((e.source, note_id), pitch).is_some() {
                        m.reused.push((t, e));
                    }
                }
                EventKind::NoteOff { note_id, .. } => {
                    if m.sounding.remove(&(e.source, note_id)).is_none() {
                        m.stray_offs.push((t, e));
                    }
                }
                EventKind::AllNotesOff { source: Some(s) } => m.sounding.retain(|(src, _), _| *src != s),
                EventKind::AllNotesOff { source: None } | EventKind::Reset => m.sounding.clear(),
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
    // (1) 2049 written notes start in one block and end in a later one: the scheduler keeps 2048
    // releases for later, so the 2049th attack is refused (counted), and a panic releases every
    // note it did attack (a VST3 plugin takes no all-notes-off)
    let mut p = project(None, &[]);
    p.patterns[0].lanes[0].notes = (0..2049usize)
        .map(|k| Note { id: NoteId::new(), tick: Tick(0), duration_ticks: Tick(3000), pitch: (k % 128) as u8, velocity: 0.8, channel: ((k / 128) % 16) as u8, arpeggiated: true })
        .collect();
    rawdawg_project::validate(&p).unwrap();
    let mut rig = Rig::new(&p, 256);
    rig.send(EngineCommand::Play);
    rig.run_to(10_000, &mut || 256);
    let attacked = rig.ons(0).len();
    assert_eq!(attacked, 2048, "an attack with no release owned is refused");
    assert!(rig.engine.status().dropped_events.get() >= 1, "and counted");
    let panic = rig.left.len() as u64;
    rig.send(EngineCommand::Panic { source: None });
    rig.run_to(panic + 4096, &mut || 256);
    let released = rig.events(0).iter().filter(|(t, e)| *t >= panic && matches!(e.kind, EventKind::NoteOff { .. })).count();
    assert_eq!(released, attacked, "every attack gets its own release at the panic");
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
    // channel's stage, but in a block they leave too little room for every step's notes, as in
    // playback; counted in the conversion, it refuses rather than write notes playback drops
    let mut dense = automation_boundary_project(4000, true);
    dense.channels[0].arpeggiator = Some(Box::new(arp_instance(ArpSettings { rate: Rate::ThirtySecondTriplet, ..on_with(Mode::Chord) })));
    dense.patterns[0].lanes[0].notes =
        (0..32u8).map(|k| Note { id: NoteId::new(), tick: Tick(12), duration_ticks: Tick(960), pitch: 40 + k, velocity: 0.8, channel: 0, arpeggiated: false }).collect();
    rawdawg_project::validate(&dense).unwrap();
    let (pid, ch) = (dense.patterns[0].id, dense.channels[0].id);
    let err = rawdawg_audio_engine::arp::arpeggiate_pattern(&dense, pid, ch, &|_| true, usize::MAX).expect_err("the steps do not all fit");
    assert!(err.contains("would not fit"), "{err}");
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
