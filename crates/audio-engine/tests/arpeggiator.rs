//! SYN-11, T-ARP through the engine: a project whose synth arpeggiates sounds, sample for sample,
//! as the project with the steps written as notes on the tempo map's grid: in playback, in export,
//! at any block size, across tempo changes and loop wraps inside a block.

use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
use rawdawg_audio_engine::engine::{Engine, EngineHandle};
use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
use rawdawg_audio_engine::plan::compile;
use rawdawg_dsp::math::peak;
use rawdawg_project::{AutomationCurve, AutomationMode, AutomationPoint, AutomationTarget, Clip, ClipContent, Interpolation, Note, Project, TempoPoint, Track};
use rawdawg_synthesizer::Patch;
use rawdawg_synthesizer::arp::{ArpSettings, Mode, P_ON, P_RATE, Rate};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::{SampleRate, Tick, UsPerQuarter};
use rawdawg_types::{InstanceId, NoteId};
use std::collections::HashMap;

const SR: SampleRate = SampleRate(48_000);
/// A bar of 4/4 at 120 BPM.
const BAR: usize = 96_000;

fn on_with(mode: Mode) -> ArpSettings {
    ArpSettings { on: true, mode, ..ArpSettings::default() }
}

fn patch(arp: ArpSettings) -> serde_json::Value {
    serde_json::to_value(Patch { arp, ..Patch::default() }).unwrap()
}

/// The default project (one synth, one bar, looping, 120 BPM) with `notes` (tick, length, pitch).
fn project(arp: ArpSettings, notes: &[(i64, i64, u8)]) -> Project {
    let mut p = Project::new_default("t", patch(arp));
    p.patterns[0].lanes[0].notes = notes
        .iter()
        .map(|&(tick, dur, pitch)| Note {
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
        })
        .collect();
    rawdawg_project::validate(&p).unwrap();
    p
}

const CEG_BAR: [(i64, i64, u8); 3] = [(0, 3840, 60), (0, 3840, 64), (0, 3840, 67)];

/// `n` steps of C E G going up, `ticks` apart from tick `from`, at a 50 % gate.
fn steps(from: i64, n: i64, ticks: i64) -> Vec<(i64, i64, u8)> {
    (0..n).map(|k| (from + k * ticks, ticks / 2, [60, 64, 67][k as usize % 3])).collect()
}

struct Rig {
    engine: Engine,
    handle: EngineHandle,
    live: HashMap<InstanceId, u64>,
    revision: u64,
    left: Vec<f32>,
}

impl Rig {
    fn new(p: &Project) -> Self {
        let (engine, handle) = Engine::new(SR, 8192, &EngineLimits::DEFAULT);
        let mut rig = Rig { engine, handle, live: HashMap::new(), revision: 0, left: Vec::new() };
        rig.install(p);
        rig
    }
    /// Compile `p` against what plays and swap it in at the next block, as the app does.
    fn install(&mut self, p: &Project) {
        self.revision += 1;
        let out = compile(p, self.revision, 8192, &EngineLimits::DEFAULT, &self.live, &rawdawg_audio_engine::NoAssets).unwrap();
        self.live = out.fingerprints;
        drop(self.engine.install_plan(out.plan));
    }
    /// Compile `p` and publish it through the handle, stamped after the commands sent so far,
    /// as the app does: it swaps in at the next block, before that block's commands.
    fn publish(&mut self, p: &Project) {
        self.revision += 1;
        let out = compile(p, self.revision, 8192, &EngineLimits::DEFAULT, &self.live, &rawdawg_audio_engine::NoAssets).unwrap();
        self.live = out.fingerprints;
        assert!(self.handle.publish_plan(out.plan).is_ok());
    }
    fn send(&mut self, c: EngineCommand) {
        self.handle.send(c).unwrap();
    }
    fn run_to(&mut self, total: usize, block: usize) {
        while self.left.len() < total {
            let n = block.min(total - self.left.len());
            let (mut l, mut r) = (vec![0.0f32; n], vec![0.0f32; n]);
            self.engine.render_block(&mut l, &mut r);
            self.left.extend(l);
        }
    }
}

fn played(p: &Project, mode: TransportMode, total: usize, block: usize) -> Vec<f32> {
    let mut rig = Rig::new(p);
    rig.send(EngineCommand::SetMode(mode));
    rig.send(EngineCommand::Play);
    rig.run_to(total, block);
    assert_eq!(rig.engine.status().dropped_events.get(), 0);
    rig.left
}

#[test]
fn playback_and_export_sound_as_the_steps_written_as_notes_at_any_block_size_and_round_the_loop() {
    let arp = project(on_with(Mode::Up), &CEG_BAR);
    let written = project(ArpSettings::default(), &steps(0, 16, 240));
    for block in [64, 333, 1000, 8192] {
        // (three passes: the loop wraps inside a block)
        let got = played(&arp, TransportMode::Pattern, 3 * BAR, block);
        assert!(peak(&got) > 0.05);
        assert!(got == played(&written, TransportMode::Pattern, 3 * BAR, block), "blocks of {block}");
    }
    let export = |p: &Project| render_project(p, &OfflineOptions { tail_seconds: 0.5, ..Default::default() }).unwrap().0;
    assert!(export(&arp) == export(&written));
    // (playback is later by the master limiter's lookahead, 48 frames)
    assert!(export(&arp)[..BAR - 4096] == played(&arp, TransportMode::Pattern, BAR, 256)[48..BAR - 4096 + 48], "export equals playback");
}

/// `p`'s pattern looped over three bars of a song, 120 BPM, then 60 from beat 2, then 400 from an
/// eighth into bar 3 (gates end on whole frames there, as notes do; the synth's own tests hold the
/// grid to the tempo map at any tempo).
fn song(mut p: Project) -> Project {
    let track = Track { id: rawdawg_types::TrackId::new(), name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None };
    p.clips.push(Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track.id,
        start_tick: Tick(0),
        length_ticks: Tick(3 * 3840),
        muted: false,
        content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: true },
    });
    p.tracks.push(track);
    for (tick, us) in [(960, 1_000_000), (2 * 3840 + 480, 150_000)] {
        p.tempo.push(TempoPoint { tick: Tick(tick), us_per_quarter: UsPerQuarter(us) });
    }
    rawdawg_project::validate(&p).unwrap();
    p
}

#[test]
fn in_a_song_the_steps_follow_the_tempo_map_across_changes_inside_a_block() {
    let (arp, written) = (song(project(on_with(Mode::Up), &CEG_BAR)), song(project(ArpSettings::default(), &steps(0, 16, 240))));
    let total = arp.tempo_map().unwrap().tick_to_frame(Tick(3 * 3840), SR) as usize;
    for block in [256, 777, 8192] {
        let got = played(&arp, TransportMode::Song, total, block);
        assert!(got == played(&written, TransportMode::Song, total, block), "blocks of {block}");
    }
}

#[test]
fn automation_of_the_rate_and_the_switch_takes_effect_at_its_own_frame_and_survives_an_edit() {
    let curve = |p: &Project, id: u32, points: &[(i64, f32)]| AutomationCurve {
        id: rawdawg_types::CurveId::new(),
        name: "c".into(),
        target: AutomationTarget { instance_id: p.channels[0].instrument.id, param_id: id },
        points: points.iter().map(|&(tick, value)| AutomationPoint { id: rawdawg_types::PointId::new(), tick: Tick(tick), value, interpolation: Interpolation::Step }).collect(),
        mode: AutomationMode::Read,
        disabled: false,
        pattern_id: Some(p.patterns[0].id),
    };
    // sixteenths, then eighths from beat 3
    let value = |rate: Rate| ArpSettings { rate, ..ArpSettings::default() }.normalized(P_RATE).unwrap();
    let mut p = project(on_with(Mode::Up), &CEG_BAR);
    let c = curve(&p, P_RATE, &[(0, value(Rate::Sixteenth)), (1920, value(Rate::Eighth))]);
    p.automation.push(c);
    let mut want = steps(0, 8, 240);
    want.extend((0..4).map(|k| (1920 + k * 480, 240, [67, 60, 64][k as usize % 3])));
    let written = project(ArpSettings::default(), &want);
    let got = played(&p, TransportMode::Pattern, BAR, 500);
    assert!(got == played(&written, TransportMode::Pattern, BAR, 500));
    // stored off, switched on by automation: an edit elsewhere in the project, and one of the
    // synth itself, leave the arpeggio playing on
    let mut p = project(ArpSettings::default(), &CEG_BAR);
    let c = curve(&p, P_ON, &[(0, 1.0)]);
    p.automation.push(c);
    assert!(played(&p, TransportMode::Pattern, BAR, 500) == played(&project(ArpSettings::default(), &steps(0, 16, 240)), TransportMode::Pattern, BAR, 500));
    // (compared with the same edit while the steps play as notes: the swap itself may be heard)
    let edited = |mut p: Project| {
        let mut rig = Rig::new(&p);
        rig.send(EngineCommand::Play);
        rig.run_to(40_000, 500);
        p.channels[0].instrument.state = serde_json::to_value(Patch { name: "renamed".into(), ..Patch::default() }).unwrap();
        rig.install(&p);
        rig.run_to(BAR, 500);
        rig.left
    };
    assert!(edited(p) == edited(project(ArpSettings::default(), &steps(0, 16, 240))), "the arpeggio plays on through the edit");
}

#[test]
fn stop_ends_the_patterns_keys_and_panic_a_latched_chord() {
    let p = project(ArpSettings { latch: true, ..on_with(Mode::Up) }, &[(0, 3000, 48)]);
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p);
    rig.send(EngineCommand::Play);
    rig.run_to(20_000, 256);
    rig.send(EngineCommand::Stop);
    rig.run_to(80_000, 256);
    assert_eq!(peak(&rig.left[60_000..]), 0.0, "Stop lets go of the pattern's keys, latched or not");
    let key = |on: bool| if on { TimedEvent::note_on(0, EventSource::Mouse, 0, 1, 60, 0.8) } else { TimedEvent::note_off(0, EventSource::Mouse, 0, 1, 60) };
    rig.send(EngineCommand::Live { channel: ch, event: key(true) });
    rig.run_to(82_000, 256);
    rig.send(EngineCommand::Live { channel: ch, event: key(false) });
    rig.run_to(180_000, 256);
    assert!(peak(&rig.left[160_000..]) > 0.05, "latched");
    rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None }) });
    rig.run_to(260_000, 256);
    assert_eq!(peak(&rig.left[240_000..]), 0.0, "a panic of the rack ends it");
}

#[test]
fn a_preset_loaded_while_a_chord_is_latched_plays_it_with_the_presets_arpeggiator() {
    let mut p = project(ArpSettings { latch: true, ..on_with(Mode::Up) }, &[]);
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p);
    let key = |on: bool, id: u32, pitch: u8| EngineCommand::Live {
        channel: ch,
        event: if on { TimedEvent::note_on(0, EventSource::Mouse, 0, id, pitch, 0.8) } else { TimedEvent::note_off(0, EventSource::Mouse, 0, id, pitch) },
    };
    rig.send(EngineCommand::Play);
    rig.send(key(true, 1, 60));
    rig.send(key(true, 2, 64));
    rig.run_to(2560, 256);
    rig.send(key(false, 1, 60));
    rig.send(key(false, 2, 64));
    rig.run_to(24_064, 256);
    // another sound whose arpeggiator plays eighths, an octave up too
    let next = ArpSettings { latch: true, rate: Rate::Eighth, octaves: 2, ..on_with(Mode::Up) };
    p.channels[0].instrument.state = serde_json::to_value(Patch { master_db: -14.0, arp: next, ..Patch::default() }).unwrap();
    rig.install(&p);
    rig.run_to(BAR, 256);
    for k in 0..5 {
        // (a step sounds from each eighth, for half of it)
        let at = 36_000 + k * 12_000;
        assert!(peak(&rig.left[at + 500..at + 5500]) > 0.02, "a step at {at}");
    }
    // and one without an arpeggiator ends it
    p.channels[0].instrument.state = patch(ArpSettings::default());
    rig.install(&p);
    rig.run_to(2 * BAR, 256);
    assert_eq!(peak(&rig.left[BAR + 20_000..]), 0.0);
}

#[test]
fn keys_held_through_a_preset_load_end_the_arpeggio_when_they_come_up() {
    // the rack's note stage goes on with the synth that took the keys its arpeggiator holds: the
    // key-ups after the load reach it (an empty stage would drop them, and the arpeggio would
    // never end). A pattern's note held through the load ends at its own end too
    let mut p = project(on_with(Mode::Up), &[(0, 1920, 48)]);
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p);
    let key = |on: bool| EngineCommand::Live {
        channel: ch,
        event: if on { TimedEvent::note_on(0, EventSource::Mouse, 0, 1, 72, 0.8) } else { TimedEvent::note_off(0, EventSource::Mouse, 0, 1, 72) },
    };
    rig.send(EngineCommand::Play);
    rig.send(key(true));
    rig.run_to(12_032, 256);
    p.channels[0].instrument.state = serde_json::to_value(Patch { master_db: -14.0, arp: on_with(Mode::Down), ..Patch::default() }).unwrap();
    rig.install(&p);
    rig.run_to(30_208, 256);
    assert!(peak(&rig.left[24_000..30_000]) > 0.02, "the arpeggio goes on after the load");
    rig.send(key(false));
    // the pattern's C3 ends at half the bar (48 000): nothing sounds from the next step on
    rig.run_to(BAR - 1, 256);
    assert_eq!(peak(&rig.left[60_000..BAR - 1]), 0.0, "the keys came up: the arpeggio ended");
}

#[test]
fn a_key_up_queued_before_a_preset_load_ends_the_arpeggio_of_the_key_it_inherits_and_a_queued_attack_stays_out() {
    // review 6404702383 (1): the key-up is in the queue when another preset is published; the
    // rebuilt synth takes the held key and its release, which was sent before it. A parameter
    // write sent before it is the old patch's, and the new one supersedes it
    let mut p = project(on_with(Mode::Up), &[]);
    let ch = p.channels[0].id;
    let synth = p.channels[0].instrument.id;
    let mut rig = Rig::new(&p);
    let key = |on: bool| EngineCommand::Live {
        channel: ch,
        event: if on { TimedEvent::note_on(0, EventSource::Mouse, 0, 1, 72, 0.8) } else { TimedEvent::note_off(0, EventSource::Mouse, 0, 1, 72) },
    };
    rig.send(EngineCommand::Play);
    rig.send(key(true));
    rig.run_to(12_032, 256);
    assert!(peak(&rig.left[6000..9000]) > 0.02, "the arpeggio plays");
    // switched off by a write the new preset supersedes, then the key comes up, and another key
    // is pressed for the old preset: it never reaches the new one (review 6404863106)
    rig.send(EngineCommand::Param { instance: synth, id: rawdawg_types::ParamId(P_ON), value: 0.0 });
    rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: rawdawg_types::ParamId(P_ON), value: 0.0 }) });
    rig.send(key(false));
    rig.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 2, 79, 0.8) });
    let short = rawdawg_dsp::envelope::AdsrParams { release_s: 0.001, ..Patch::default().amp_env };
    p.channels[0].instrument.state = serde_json::to_value(Patch { master_db: -14.0, amp_env: short, arp: on_with(Mode::Down), ..Patch::default() }).unwrap();
    rig.publish(&p);
    rig.run_to(BAR, 256);
    assert_eq!(peak(&rig.left[24_000..BAR]), 0.0, "the key-up reached the synth that took the key");
    // the new patch is on: a key pressed now arpeggiates (the old write did not switch it off)
    rig.send(key(true));
    rig.run_to(BAR + 24_000, 256);
    assert!(peak(&rig.left[BAR + 6000..BAR + 9000]) > 0.02, "the key sounds");
    assert!(peak(&rig.left[BAR + 4000..BAR + 5900]) < 1e-3, "in steps, with silence between: the preset's arpeggiator is on");
}

#[test]
fn a_choke_after_the_key_is_up_reaches_the_synth_through_the_rack() {
    // review 6404702383 (3): the key-up took the rack's ledger entry; the choke of its note id
    // still reaches the synth. A latched arpeggio of it stops, and a direct note's release is cut
    // the same for a choke of every note on its key (a CLAP host's wildcard), review 6405504064
    let long = rawdawg_dsp::envelope::AdsrParams { release_s: 2.0, ..Patch::default().amp_env };
    for (arp, id) in [ArpSettings { latch: true, ..on_with(Mode::Up) }, ArpSettings::default()].into_iter().flat_map(|a| [(a, 7), (a, rawdawg_types::events::any_note_id(60))]) {
        let mut p = project(arp, &[]);
        p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: long, arp, ..Patch::default() }).unwrap();
        let ch = p.channels[0].id;
        let mut rig = Rig::new(&p);
        let live = |event| EngineCommand::Live { channel: ch, event };
        rig.send(EngineCommand::Play);
        rig.send(live(TimedEvent::note_on(0, EventSource::Mouse, 0, 7, 60, 0.8)));
        rig.run_to(2560, 256);
        rig.send(live(TimedEvent::note_off(0, EventSource::Mouse, 0, 7, 60)));
        rig.run_to(14_080, 256);
        assert!(peak(&rig.left[13_000..14_000]) > 0.01, "on {}: it sounds after the key-up", arp.on);
        rig.send(live(TimedEvent::new(0, EventSource::Mouse, 0, EventKind::NoteChoke { note_id: id, pitch: 60 })));
        rig.run_to(BAR, 256);
        assert_eq!(peak(&rig.left[20_000..BAR]), 0.0, "on {}, id {id:#x}: the choke ended it", arp.on);
    }
}

#[test]
fn a_pedal_lift_queued_before_a_preset_load_ends_the_arpeggio_the_pedal_kept() {
    // review 6404863106 (1): C4 up under the pedal keeps arpeggiating; its lift is queued when
    // another preset is published: the synth that took the key takes the lift
    let mut p = project(on_with(Mode::Up), &[]);
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p);
    let live = |event| EngineCommand::Live { channel: ch, event };
    let pedal = |down: bool| TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Control { cc: 64, value: if down { 1.0 } else { 0.0 } });
    rig.send(EngineCommand::Play);
    rig.send(live(pedal(true)));
    rig.send(live(TimedEvent::note_on(0, EventSource::Mouse, 0, 1, 72, 0.8)));
    rig.run_to(2560, 256);
    rig.send(live(TimedEvent::note_off(0, EventSource::Mouse, 0, 1, 72)));
    rig.run_to(12_032, 256);
    assert!(peak(&rig.left[6000..9000]) > 0.02, "the pedal keeps it");
    rig.send(live(pedal(false)));
    let short = rawdawg_dsp::envelope::AdsrParams { release_s: 0.001, ..Patch::default().amp_env };
    p.channels[0].instrument.state = serde_json::to_value(Patch { master_db: -14.0, amp_env: short, arp: on_with(Mode::Down), ..Patch::default() }).unwrap();
    rig.publish(&p);
    rig.run_to(BAR, 256);
    assert_eq!(peak(&rig.left[20_000..BAR]), 0.0, "the lift reached the synth that took the key");
}

/// The last frame of `out` that sounds.
fn last_sound(out: &[f32]) -> usize {
    out.iter().rposition(|v| v.abs() > 1e-4).unwrap_or(0)
}

#[test]
fn a_recorded_choke_stops_the_arpeggio_where_it_stopped_live() {
    // review 6405732212 (3): Arp and Latch on, a short release. C4 choked while held, and E4
    // choked after its key-up (Latch keeps it): live, each stops there; the take, played back,
    // stops at the same frames (a key-up in its place would leave Latch playing on)
    use rawdawg_audio_engine::Take;
    let arp = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    let dev = EventSource::MidiDevice(0);
    let choke = |id: u32, pitch: u8| TimedEvent::new(0, dev, 0, EventKind::NoteChoke { note_id: id, pitch });
    for (name, played, stops) in [
        ("choked while held", vec![(0u64, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (31_000, choke(1, 60))], 31_000usize),
        ("choked after its key-up", vec![(0, TimedEvent::note_on(0, dev, 0, 2, 64, 0.8)), (10_000, TimedEvent::note_off(0, dev, 0, 2, 64)), (43_000, choke(2, 64))], 43_000),
    ] {
        let mut p = project(arp, &[]);
        p.channels[0].instrument.state = state.clone();
        let ch = p.channels[0].id;
        let mut rig = Rig::new(&p);
        let mut live = rig.handle.take_live_input().expect("live input");
        rig.send(EngineCommand::SetRecording(true));
        rig.send(EngineCommand::Play);
        for &(at, ev) in &played {
            assert!(live.send_event(ch, ev, at));
        }
        rig.run_to(80_000, 256);
        let heard = last_sound(&rig.left);
        assert!((stops..stops + 600).contains(&heard), "{name}: live it stops at {stops}: {heard}");
        let mut take = Take::new(p.patterns[0].id, ch, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
        for r in std::iter::from_fn(|| rig.handle.poll_record()) {
            take.read(r);
        }
        take.finish(80_000);
        assert!(!take.notes.is_empty() && take.notes.iter().all(|n| n.choke.is_some()), "{name}: the take keeps the choke: {:?}", take.notes);
        // played back from the start
        let mut q = p.clone();
        q.patterns[0].lanes[0].notes = take.notes.clone();
        rawdawg_project::validate(&q).unwrap();
        let mut replay = Rig::new(&q);
        replay.send(EngineCommand::Play);
        replay.run_to(80_000, 256);
        let replayed = last_sound(&replay.left);
        assert!(replayed.abs_diff(heard) < 64, "{name}: the take stops where it stopped live: {replayed} against {heard}");
    }
}

#[test]
fn a_choke_in_the_block_its_note_starts_and_ends_in_plays_at_its_frame() {
    // the adversarial pass on review 6405732212: a short note with a choke after its key-up, all
    // in one 4096-frame block, Latch on: the arpeggio stops at the choke (tick 40, frame 1000),
    // not at the next block
    let arp = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let mut p = project(arp, &[(0, 10, 60)]);
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    p.patterns[0].lanes[0].notes[0].choke = Some(rawdawg_types::units::Tick(40));
    let mut rig = Rig::new(&p);
    rig.send(EngineCommand::Play);
    rig.run_to(3 * 4096, 4096);
    let stop = last_sound(&rig.left);
    assert!((1000..1300).contains(&stop), "it stops at the choke: {stop}");
}

#[test]
fn a_recorded_choke_after_all_notes_off_under_the_pedal_stops_the_arpeggio_however_blocks_are_cut() {
    // review 6406164792 (2): the pedal down, C4's key-up at tick 10 (the pedal keeps it), the
    // sender's All Notes Off at tick 100 (the pedal keeps it again), C4's choke at tick 200
    // (frame 5000): the step at frame 6000 never sounds, with the three in one block or across
    // blocks
    use rawdawg_project::{ControllerEvent, ControllerKind};
    let arp = on_with(Mode::Up);
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let mut p = project(arp, &[(0, 10, 60)]);
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    p.patterns[0].lanes[0].notes[0].choke = Some(rawdawg_types::units::Tick(200));
    let cc = |tick: i64, cc: u8, value: f32| ControllerEvent {
        id: rawdawg_types::ControllerEventId::new(),
        tick: rawdawg_types::units::Tick(tick),
        channel: 0,
        kind: ControllerKind::Cc { cc, value },
    };
    p.patterns[0].lanes[0].controllers = vec![cc(0, 64, 1.0), cc(100, 123, 0.0)];
    rawdawg_project::validate(&p).unwrap();
    for key_up in [10, 150] {
        // the key-up before the All Notes Off, or after it (the All Notes Off then ends the key,
        // and the note owes its choke alone)
        p.patterns[0].lanes[0].notes[0].duration_ticks = rawdawg_types::units::Tick(key_up);
        for block in [8192, 256, 64] {
            let mut rig = Rig::new(&p);
            rig.send(EngineCommand::Play);
            rig.run_to(20_000, block);
            let last = last_sound(&rig.left);
            assert!(last < 6000, "key-up at {key_up}, blocks of {block}: the choke stopped it before the next step: {last}");
            assert!(peak(&rig.left[..2000]) > 0.02, "key-up at {key_up}, blocks of {block}: the first step sounds");
        }
    }
}

/// The pitch (MIDI number) sounding most in each of `n` sixteenth steps of `out`, from frame 0.
fn step_pitches(out: &[f32], n: usize) -> Vec<u8> {
    (0..n)
        .map(|k| {
            let w = &out[k * 6000 + 300..k * 6000 + 2700];
            let f = rawdawg_dsp::analysis::dominant_frequency(w, 48_000.0);
            (69.0 + 12.0 * (f / 440.0).log2()).round() as u8
        })
        .collect()
}

#[test]
fn a_recorded_chord_pressed_within_a_tick_replays_in_the_order_it_was_pressed() {
    // (on one MIDI channel, and on three, the last pressed on the lowest: review 6417011446's
    // adversarial pass)
    for channels in [[0u8, 0, 0], [2, 1, 0]] {
        recorded_chord_in_press_order(channels);
    }
}

fn recorded_chord_in_press_order(channels: [u8; 3]) {
    // review 6417011446 (3): As Played, E4, C4 and G4 pressed on frames 0, 1 and 2 (one tick) and
    // held: live, the steps go E4, C4, G4, E4, ...; the take, played back, goes the same way (the
    // three attacks on one frame would otherwise reach the synth by pitch)
    use rawdawg_audio_engine::Take;
    let arp = on_with(Mode::AsPlayed);
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    let mut p = project(arp, &[]);
    p.channels[0].instrument.state = state;
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p);
    let mut live = rig.handle.take_live_input().expect("live input");
    let dev = EventSource::MidiDevice(0);
    rig.send(EngineCommand::SetRecording(true));
    rig.send(EngineCommand::Play);
    for ((at, id, pitch), midi) in [(0u64, 1, 64u8), (1, 2, 60), (2, 3, 67)].into_iter().zip(channels) {
        assert!(live.send_event(ch, TimedEvent::note_on(0, dev, midi, id, pitch, 0.8), at));
        assert!(live.send_event(ch, TimedEvent::note_off(0, dev, midi, id, pitch), 40_000));
    }
    rig.run_to(48_000, 256);
    let heard = step_pitches(&rig.left, 6);
    assert_eq!(heard, [64, 60, 67, 64, 60, 67], "live, as pressed");
    let mut take = Take::new(p.patterns[0].id, ch, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
    for r in std::iter::from_fn(|| rig.handle.poll_record()) {
        take.read(r);
    }
    take.finish(48_000);
    assert!(take.notes.iter().all(|n| n.tick.0 == 0 && n.order.is_some()), "{:?}", take.notes);
    let mut q = p.clone();
    q.patterns[0].lanes[0].notes = take.notes.clone();
    rawdawg_project::validate(&q).unwrap();
    let mut replay = Rig::new(&q);
    replay.send(EngineCommand::Play);
    replay.run_to(48_000, 256);
    assert_eq!(step_pitches(&replay.left, 6), heard, "the take, as pressed");
}

#[test]
fn a_recorded_all_notes_off_stops_its_senders_latched_press_and_another_senders_plays_on() {
    // review 6417011446 (1): Up, Latch on, the pedal up. Device A presses C4 at 0, device B E4
    // at 100; A's key comes up at 5000 and B's at 6500 (Latch keeps both); A's All Notes Off at
    // 15 000 takes A's C4 from the latch, not B's E4: from the step at 18 000 on only E4 plays.
    // The take, played back, does the same (with a key-up alone in its place, C4 would play on)
    use rawdawg_audio_engine::Take;
    let arp = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let mut p = project(arp, &[]);
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p);
    let mut live = rig.handle.take_live_input().expect("live input");
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    rig.send(EngineCommand::SetRecording(true));
    rig.send(EngineCommand::Play);
    for (at, ev) in [
        (0u64, TimedEvent::note_on(0, a, 0, 1, 60, 0.8)),
        (100, TimedEvent::note_on(0, b, 0, 1, 64, 0.8)),
        (5000, TimedEvent::note_off(0, a, 0, 1, 60)),
        (6500, TimedEvent::note_off(0, b, 0, 1, 64)),
        (15_000, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 })),
    ] {
        assert!(live.send_event(ch, ev, at));
    }
    rig.run_to(48_000, 256);
    let heard = step_pitches(&rig.left, 7);
    assert_eq!(heard, [60, 64, 60, 64, 64, 64, 64], "live: C4 leaves at A's All Notes Off");
    let mut take = Take::new(p.patterns[0].id, ch, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
    for r in std::iter::from_fn(|| rig.handle.poll_record()) {
        take.read(r);
    }
    take.finish(48_000);
    let mut q = p.clone();
    q.patterns[0].lanes[0].notes = take.notes.clone();
    rawdawg_project::validate(&q).unwrap();
    let mut replay = Rig::new(&q);
    replay.send(EngineCommand::Play);
    replay.run_to(48_000, 256);
    assert_eq!(step_pitches(&replay.left, 7), heard, "the take: C4 leaves there too, E4 plays on");
}

#[test]
fn a_recorded_all_notes_off_after_the_pedal_kept_a_chord_stops_it_too() {
    // review 6417011446's adversarial pass: Up, Latch on. The pedal down at 0; C4 from 100 to
    // 5000 (the pedal keeps it); E4 from 10 000 to 12 000 (a new chord, but the pedal still keeps
    // C4); the pedal up at 14 000; All Notes Off at 15 000 takes both from the latch: silent from
    // the next step on, live and in the take
    use rawdawg_audio_engine::Take;
    let arp = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let mut p = project(arp, &[]);
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p);
    let mut live = rig.handle.take_live_input().expect("live input");
    let a = EventSource::MidiDevice(0);
    let cc = |cc: u8, value: f32| TimedEvent::new(0, a, 0, EventKind::Control { cc, value });
    rig.send(EngineCommand::SetRecording(true));
    rig.send(EngineCommand::Play);
    for (at, ev) in [
        (0u64, cc(64, 1.0)),
        (100, TimedEvent::note_on(0, a, 0, 1, 60, 0.8)),
        (5000, TimedEvent::note_off(0, a, 0, 1, 60)),
        (10_000, TimedEvent::note_on(0, a, 0, 2, 64, 0.8)),
        (12_000, TimedEvent::note_off(0, a, 0, 2, 64)),
        (14_000, cc(64, 0.0)),
        (15_000, cc(123, 0.0)),
    ] {
        assert!(live.send_event(ch, ev, at));
    }
    rig.run_to(48_000, 256);
    assert_eq!(peak(&rig.left[18_000..48_000]), 0.0, "live: silent after the All Notes Off");
    let mut take = Take::new(p.patterns[0].id, ch, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
    for r in std::iter::from_fn(|| rig.handle.poll_record()) {
        take.read(r);
    }
    take.finish(48_000);
    let mut q = p.clone();
    q.patterns[0].lanes[0].notes = take.notes.clone();
    q.patterns[0].lanes[0].controllers = take.controllers.clone();
    rawdawg_project::validate(&q).unwrap();
    let mut replay = Rig::new(&q);
    replay.send(EngineCommand::Play);
    replay.run_to(48_000, 256);
    assert!(peak(&replay.left[..12_000]) > 0.02, "the take arpeggiates");
    assert_eq!(peak(&replay.left[18_000..48_000]), 0.0, "and is silent after the All Notes Off, both presses taken from the latch");
}

/// Record `played` (stream frame, event) from the song's start, with `then` sent after
/// `then_at` frames; replay the take in blocks of `block`: the live and replayed left outputs.
fn record_and_replay(arp: ArpSettings, played: &[(u64, TimedEvent)], then: Option<(usize, EngineCommand)>, block: usize) -> (Vec<f32>, Vec<f32>) {
    record_and_replay_with(arp, played, then, block, &|_| Vec::new())
}

/// The voices sounding, live and in the take replayed, at the end of the block that ends at `at`
/// (blocks of 256), when `played` was recorded.
fn record_and_replay_voices(arp: ArpSettings, played: &[(u64, TimedEvent)], at: usize) -> (u64, u64) {
    use rawdawg_audio_engine::Take;
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let mut p = project(arp, &[]);
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p);
    let mut live = rig.handle.take_live_input().expect("live input");
    rig.send(EngineCommand::SetRecording(true));
    rig.send(EngineCommand::Play);
    for &(f, ev) in played {
        assert!(live.send_event(ch, ev, f));
    }
    rig.run_to(at, 256);
    let heard = rig.engine.status().active_voices.load(std::sync::atomic::Ordering::Relaxed);
    rig.run_to(48_000, 256);
    let mut take = Take::new(p.patterns[0].id, ch, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
    for r in std::iter::from_fn(|| rig.handle.poll_record()) {
        take.read(r);
    }
    take.finish(48_000);
    let mut q = p.clone();
    q.patterns[0].lanes[0].notes = take.notes.clone();
    q.patterns[0].lanes[0].controllers = take.controllers.clone();
    rawdawg_project::validate(&q).unwrap();
    let mut replay = Rig::new(&q);
    replay.send(EngineCommand::Play);
    replay.run_to(at, 256);
    (heard, replay.engine.status().active_voices.load(std::sync::atomic::Ordering::Relaxed))
}

/// [`record_and_replay`], with the commands `before` gives for the synth's instance sent before
/// the take, live and in replay (an edit of a setting that is not saved, as automation makes).
fn record_and_replay_with(
    arp: ArpSettings,
    played: &[(u64, TimedEvent)],
    then: Option<(usize, EngineCommand)>,
    block: usize,
    before: &dyn Fn(InstanceId) -> Vec<EngineCommand>,
) -> (Vec<f32>, Vec<f32>) {
    record_and_replay_full(arp, played, then, block, before, 48_000, 256)
}

/// [`record_and_replay`], recorded in blocks of `block` too.
fn record_and_replay_in_blocks(arp: ArpSettings, played: &[(u64, TimedEvent)], block: usize) -> (Vec<f32>, Vec<f32>) {
    record_and_replay_full(arp, played, None, block, &|_| Vec::new(), 48_000, block)
}

/// [`record_and_replay`] over `total` frames (the pattern bars enough for them).
fn record_and_replay_long(arp: ArpSettings, played: &[(u64, TimedEvent)], then: Option<(usize, EngineCommand)>, block: usize, total: usize) -> (Vec<f32>, Vec<f32>) {
    record_and_replay_full(arp, played, then, block, &|_| Vec::new(), total, 256)
}

/// Record `played` over `total` frames in blocks of `live_block` (the pattern bars enough for
/// them), with `then` sent at its frame and `before`'s commands first, live and in replay; replay
/// the take in blocks of `block`.
fn record_and_replay_full(
    arp: ArpSettings,
    played: &[(u64, TimedEvent)],
    then: Option<(usize, EngineCommand)>,
    block: usize,
    before: &dyn Fn(InstanceId) -> Vec<EngineCommand>,
    total: usize,
    live_block: usize,
) -> (Vec<f32>, Vec<f32>) {
    use rawdawg_audio_engine::Take;
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let mut p = project(arp, &[]);
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    // (25 frames a tick)
    p.patterns[0].length_ticks = Tick(((total as i64 / 25).div_euclid(3840) + 1) * 3840);
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p);
    let mut live = rig.handle.take_live_input().expect("live input");
    let synth = p.channels[0].instrument.id;
    for cmd in before(synth) {
        rig.send(cmd);
    }
    rig.send(EngineCommand::SetRecording(true));
    rig.send(EngineCommand::Play);
    let mut sent = 0;
    // (in batches the live queue takes, ahead of the blocks that play them)
    let mut feed = |rig: &mut Rig, upto: usize| {
        while sent < played.len() && (played[sent].0 as usize) < upto + 4 * live_block && live.free_slots() > rawdawg_audio_engine::engine::LIVE_CANCEL_RESERVE + 1 {
            assert!(live.send_event(ch, played[sent].1, played[sent].0));
            sent += 1;
        }
        let _ = rig;
    };
    let then_at = then.as_ref().map_or(usize::MAX, |(at, _)| *at);
    let mut then = then;
    while rig.left.len() < total {
        let now = rig.left.len();
        feed(&mut rig, now);
        if now >= then_at
            && let Some((_, cmd)) = then.take()
        {
            rig.send(cmd);
        }
        let to = (now + live_block).min(total).min(if then.is_some() { then_at.max(now + 1) } else { usize::MAX });
        rig.run_to(to, live_block);
    }
    let mut take = Take::new(p.patterns[0].id, ch, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
    for r in std::iter::from_fn(|| rig.handle.poll_record()) {
        take.read(r);
    }
    take.finish(total as i64);
    let mut q = p.clone();
    q.patterns[0].lanes[0].notes = take.notes.clone();
    q.patterns[0].lanes[0].controllers = take.controllers.clone();
    rawdawg_project::validate(&q).unwrap();
    let mut replay = Rig::new(&q);
    for cmd in before(synth) {
        replay.send(cmd);
    }
    replay.send(EngineCommand::Play);
    replay.run_to(total, block);
    (rig.left, replay.left)
}

#[test]
fn a_replayed_unlatch_stops_the_arpeggio_whatever_the_block_size() {
    // review 6418077480 (1): Latch on. The pedal down at 0; C4 pressed at 25, up at 75; the pedal
    // up at 125 and All Notes Off at 126, both on tick 5 of the take: the unlatch and the pedal's
    // lift come on one frame in replay, in either order by the block size. The arpeggio stops
    // after its first step, live and in the take, in 64- and 256-frame blocks
    let dev = EventSource::MidiDevice(0);
    let cc = |cc: u8, value: f32| TimedEvent::new(0, dev, 0, EventKind::Control { cc, value });
    let played = [(0u64, cc(64, 1.0)), (25, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (75, TimedEvent::note_off(0, dev, 0, 1, 60)), (125, cc(64, 0.0)), (126, cc(123, 0.0))];
    for block in [64, 256] {
        let (live, replay) = record_and_replay(ArpSettings { latch: true, ..on_with(Mode::Up) }, &played, None, block);
        assert!(peak(&live[..3000]) > 0.02 && peak(&live[5000..]) == 0.0, "live: one step");
        assert!(peak(&replay[..3000]) > 0.02, "blocks of {block}: the take's first step");
        assert_eq!(peak(&replay[5000..]), 0.0, "blocks of {block}: and no other");
    }
}

#[test]
fn a_replayed_all_notes_off_keeps_the_press_the_pedal_kept_on_the_same_tick() {
    // review 6421392492 (2): Latch off. C4 pressed at 0; the pedal down at 125 and All Notes Off
    // at 126, both on tick 5 of the take, the pedal left down: live, the All Notes Off ends the
    // first step and the pedal keeps C4, so the next steps play. In replay the key-up goes before
    // the pedal-down on that frame (a note-off before a controller): the press the take kept
    // stays, and the next steps play too, in 64- and 256-frame blocks
    let dev = EventSource::MidiDevice(0);
    let cc = |cc: u8, value: f32| TimedEvent::new(0, dev, 0, EventKind::Control { cc, value });
    let played = [(0u64, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (125, cc(64, 1.0)), (126, cc(123, 0.0))];
    for block in [64, 256] {
        let (live, replay) = record_and_replay(on_with(Mode::Up), &played, None, block);
        for (what, out) in [("live", &live), ("the take", &replay)] {
            assert!(peak(&out[6100..8000]) > 0.02 && peak(&out[12_100..14_000]) > 0.02, "{what}, blocks of {block}: the pedal keeps C4: the next steps play");
        }
    }
    // review 6426266594 (1): the pedal lifted at 127, on the same tick: live, it takes the press
    // the pedal kept from the latch; in the take, whatever order the scheduler gives the key-up,
    // the unlatch and the pedal's two events on that tick (by when it admits the note), C4 is
    // gone: no step at 6000, in 64- and 256-frame blocks
    // And All Notes Off at 126 with the pedal up, the pedal pressed at 127: live, the press was
    // gone before the pedal came; in the take too, whatever the order on the tick
    let lifted = [played[0], played[1], played[2], (127, cc(64, 0.0))];
    let late = [played[0], (126, cc(123, 0.0)), (127, cc(64, 1.0))];
    for (case, played) in [("lifted", &lifted[..]), ("pressed after", &late[..])] {
        for block in [64, 256] {
            let (live, replay) = record_and_replay(on_with(Mode::Up), played, None, block);
            for (what, out) in [("live", &live), ("the take", &replay)] {
                assert!(peak(&out[..120]) > 0.02, "{case}, {what}, blocks of {block}: the first step");
                assert_eq!(peak(&out[2000..20_000]), 0.0, "{case}, {what}, blocks of {block}: C4 is gone: no step after");
            }
        }
    }
}

#[test]
fn a_replayed_attack_on_the_tick_the_pedal_kept_a_press_joins_the_running_chord() {
    // Latch off, sixteenths. C4 from 0; on tick 180 the pedal goes down (4500), All Notes Off
    // comes (4501) and E4 is pressed (4502). Live, the pedal keeps C4 and E4 joins the chord: no
    // step at the attack, the next ones on the grid at 6000 and 12 000. In the take the tick's
    // events come by kind (C4's key-up first): the frame is settled before it decides a chord
    // started, and the grid holds, in 64- and 256-frame blocks
    let dev = EventSource::MidiDevice(0);
    let cc = |cc: u8, value: f32| TimedEvent::new(0, dev, 0, EventKind::Control { cc, value });
    let played = [(0u64, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (4500, cc(64, 1.0)), (4501, cc(123, 0.0)), (4502, TimedEvent::note_on(0, dev, 0, 2, 64, 0.8))];
    for block in [64, 256] {
        let (live, replay) = record_and_replay(on_with(Mode::Up), &played, None, block);
        for (what, out) in [("live", &live), ("the take", &replay)] {
            assert!(peak(&out[..2000]) > 0.02, "{what}, blocks of {block}: the first step");
            assert_eq!(peak(&out[3500..5990]), 0.0, "{what}, blocks of {block}: E4 joins the chord: no step at its attack");
            for at in [6000, 12_000, 18_000] {
                assert!(peak(&out[at..at + 2000]) > 0.02, "{what}, blocks of {block}: the step at {at}");
                assert_eq!(peak(&out[at + 3500..at + 5990]), 0.0, "{what}, blocks of {block}: on the grid after {at}");
            }
        }
    }
}

#[test]
fn a_replayed_attack_meets_the_pitch_limit_the_presses_left_on_its_tick() {
    // A chord change at the 32-pitch limit on one tick (180). Latch on, no pedal: 32 pitches held; All Notes Off (4501) lets every press go, and C6
    // pressed at 4502 plays alone. In the take the tick's key-ups and unlatches come before the
    // attack and are settled first: C6 is admitted and every step after is C6
    use rawdawg_dsp::analysis::dominant_frequency;
    let dev = EventSource::MidiDevice(0);
    let cc = |cc: u8, value: f32| TimedEvent::new(0, dev, 0, EventKind::Control { cc, value });
    let mut played: Vec<(u64, TimedEvent)> = (0..32u8).map(|k| (u64::from(k), TimedEvent::note_on(0, dev, 0, u32::from(k) + 1, 48 + k, 0.3))).collect();
    played.extend([(4501, cc(123, 0.0)), (4502, TimedEvent::note_on(0, dev, 0, 100, 84, 0.8))]);
    for block in [64, 256] {
        let (live, replay) = record_and_replay(ArpSettings { latch: true, ..on_with(Mode::Up) }, &played, None, block);
        for (what, out) in [("live", &live), ("the take", &replay)] {
            for at in [12_000, 18_000] {
                let step = &out[at..at + 2900];
                assert!(peak(step) > 0.02, "{what}, blocks of {block}: the step at {at}");
                let f = dominant_frequency(step, 48_000.0);
                assert!((f - 1046.5).abs() < 40.0, "{what}, blocks of {block}: the step at {at} is C6: {f}");
            }
        }
    }
    // (the other side, a press the pedal kept at the limit: `arp::tests::a_take_settles_its_ticks_releases_before_admitting_its_attack_at_the_pitch_limit`)
}

#[test]
fn a_chord_past_the_presses_the_arpeggiator_holds_leaves_no_press_after_its_unlatch() {
    // Latch on: 129 notes on tick 0 over 32 pitches, each with its own id, all let go and
    // unlatched on tick 480 (12 000). The arpeggiator admits 128 and refuses the last; each
    // admitted press leaves the latch at its unlatch, and no step plays after, in 64- and
    // 256-frame blocks
    let mut p = project(ArpSettings { latch: true, ..on_with(Mode::Up) }, &[]);
    p.patterns[0].lanes[0].notes = (0..129u8)
        .map(|k| Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: Some(Tick(480)),
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(0),
            duration_ticks: Tick(480),
            pitch: 48 + k % 32,
            velocity: 0.8,
            channel: 0,
        })
        .collect();
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: short, arp: ArpSettings { latch: true, ..on_with(Mode::Up) }, ..Patch::default() }).unwrap();
    rawdawg_project::validate(&p).unwrap();
    for block in [64, 256] {
        let out = played(&p, TransportMode::Pattern, 48_000, block);
        assert!(peak(&out[..2000]) > 0.02 && peak(&out[6000..8000]) > 0.02, "blocks of {block}: the arpeggio plays");
        assert_eq!(peak(&out[9500..48_000]), 0.0, "blocks of {block}: every admitted press left at its unlatch");
    }
}

#[test]
fn a_take_keeps_whether_the_press_stayed_not_whether_a_step_ended() {
    // review 6426105508 (1): quarter-note steps, Latch off. (a) A full gate, no pedal: C4 from 0,
    // let go at 5000, All Notes Off at 5001 (both on tick 200) ends its step: the press was gone
    // already, and no step plays at 24 000, live or in the take. (b) A half gate: C4 held, the
    // pedal down at 15 000 and All Notes Off at 15 001 (tick 600), the first gate over: the
    // pedal keeps C4, and the step at 24 000 plays, live and in the take
    let dev = EventSource::MidiDevice(0);
    let cc = |cc: u8, value: f32| TimedEvent::new(0, dev, 0, EventKind::Control { cc, value });
    let gone = [(0u64, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (5000, TimedEvent::note_off(0, dev, 0, 1, 60)), (5001, cc(123, 0.0))];
    let kept = [(0u64, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (15_000, cc(64, 1.0)), (15_001, cc(123, 0.0))];
    for block in [64, 256] {
        let (live, replay) = record_and_replay(ArpSettings { rate: Rate::Quarter, gate: 1.0, ..on_with(Mode::Up) }, &gone, None, block);
        for (what, out) in [("live", &live), ("the take", &replay)] {
            assert_eq!(peak(&out[7000..30_000]), 0.0, "{what}, blocks of {block}: no step after the press was gone");
        }
        let (live, replay) = record_and_replay(ArpSettings { rate: Rate::Quarter, gate: 0.5, ..on_with(Mode::Up) }, &kept, None, block);
        for (what, out) in [("live", &live), ("the take", &replay)] {
            assert!(peak(&out[24_500..30_000]) > 0.02, "{what}, blocks of {block}: the pedal kept C4: the step at 24 000 plays");
        }
    }
}

#[test]
fn a_replayed_chord_the_pedal_kept_on_one_tick_keeps_every_press() {
    // review 6421546961 (2): Chord, Latch off. 17 keys held from 0 through the step at 6000;
    // within one tick the pedal goes down (7000) and All Notes Off comes (7010): the pedal keeps
    // all 17, and the step at 12 000 plays 17 notes, live and in the take (replay lets the 17 keys
    // go before the pedal on that tick, and the take's unlatches bring every one back)
    let dev = EventSource::MidiDevice(0);
    let cc = |cc: u8, value: f32| TimedEvent::new(0, dev, 0, EventKind::Control { cc, value });
    // (and the 32 pitches it admits, review 6426295402)
    for n in [17u8, 32] {
        let mut played: Vec<(u64, TimedEvent)> = (0..n).map(|k| (u64::from(k), TimedEvent::note_on(0, dev, 0, u32::from(k) + 1, 48 + k, 0.3))).collect();
        played.extend([(7000, cc(64, 1.0)), (7010, cc(123, 0.0))]);
        let (live, replay) = record_and_replay_voices(on_with(Mode::Chord), &played, 13_056);
        assert_eq!(live, u64::from(n), "live: {n} notes at the step");
        assert_eq!(replay, u64::from(n), "the take: {n} notes at the step");
    }
}

#[test]
fn a_release_of_a_note_id_on_no_key_ends_every_press_with_it_through_the_rack_and_the_take() {
    // review 6426295402: through the rack's note stage, C4 and D4 from one device and MIDI
    // channel, both with note id 42, Latch off, the pedal up; one note-off (or choke) of id 42 on
    // no key at 3000 ends both: no step after it, live or in the take, which ends both notes
    use rawdawg_types::events::ANY_KEY;
    let dev = EventSource::MidiDevice(0);
    for choke in [false, true] {
        let end = if choke { EventKind::NoteChoke { note_id: 42, pitch: ANY_KEY } } else { EventKind::NoteOff { note_id: 42, pitch: ANY_KEY } };
        let played = [(0u64, TimedEvent::note_on(0, dev, 0, 42, 60, 0.8)), (10, TimedEvent::note_on(0, dev, 0, 42, 62, 0.8)), (3000, TimedEvent::new(0, dev, 0, end))];
        let (live, replay) = record_and_replay(on_with(Mode::Up), &played, None, 256);
        for (what, out) in [("live", &live), ("the take", &replay)] {
            assert!(peak(&out[100..2500]) > 0.02, "choke {choke}, {what}: the arpeggio plays");
            assert_eq!(peak(&out[6500..48_000]), 0.0, "choke {choke}, {what}: no step after both presses ended");
        }
    }
}

#[test]
fn a_devices_all_notes_off_or_cancellation_leaves_another_devices_notes_on_a_shared_slot() {
    // review 6426266594 (3): the arpeggiator off, devices 0 and 27 (one voice slot), on MIDI
    // channel 0: device 0 holds C4, device 27 holds D4. Device 0's All Notes Off, or its
    // cancellation, ends C4 alone: D4 sounds on until its own key-up, in a poly and a mono patch.
    // With device 27's pedal down, device 0's cancellation leaves that pedal: D4 let go at 20 000
    // sounds on under it
    use rawdawg_dsp::analysis::dominant_frequency;
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(27));
    let held = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.001 };
    for (mode, voice_mode) in [("poly", rawdawg_synthesizer::patch::VoiceMode::Poly), ("mono", rawdawg_synthesizer::patch::VoiceMode::MonoRetrigger)] {
        for (what, cancel) in [("All Notes Off", false), ("cancellation", true), ("cancellation, device 27's pedal down", true)] {
            let pedal = what.ends_with("down");
            let mut p = project(ArpSettings::default(), &[]);
            p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: held, voice_mode, ..Patch::default() }).unwrap();
            let ch = p.channels[0].id;
            let mut rig = Rig::new(&p);
            let mut live = rig.handle.take_live_input().expect("live input");
            rig.send(EngineCommand::Play);
            assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 1, 60, 0.8), 0));
            assert!(live.send_event(ch, TimedEvent::note_on(0, b, 0, 1, 62, 0.8), 100));
            if pedal {
                assert!(live.send_event(ch, TimedEvent::new(0, b, 0, EventKind::Control { cc: 64, value: 1.0 }), 200));
            }
            if !cancel {
                assert!(live.send_event(ch, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 }), 10_000));
            }
            let off = if pedal { 20_000 } else { 30_000 };
            assert!(live.send_event(ch, TimedEvent::note_off(0, b, 0, 1, 62), off));
            rig.run_to(10_240, 256);
            if cancel {
                rig.send(EngineCommand::Panic { source: Some(a) });
            }
            rig.run_to(40_000, 256);
            if pedal {
                // (the channel's one pedal also keeps C4 ringing, ADR 0012: its cancellation is
                // its key-ups, and the pedal is the channel's, not its pedal's sender's)
                assert!(peak(&rig.left[25_000..29_000]) > 0.02, "{mode}, {what}: device 27's pedal holds D4");
            } else {
                let f = dominant_frequency(&rig.left[12_000..19_000], 48_000.0);
                assert!((f - 293.66).abs() < 3.0, "{mode}, {what}: D4 alone sounds on: {f}");
                assert!(peak(&rig.left[25_000..29_000]) > 0.02 && peak(&rig.left[31_000..40_000]) == 0.0, "{mode}, {what}: D4 to its key-up");
            }
        }
    }
}

#[test]
fn a_recorded_panic_or_cancellation_stops_a_latched_arpeggio_in_the_take() {
    // review 6418077480 (2): Latch on, C4 pressed at 0 and up at 5000 (Latch keeps it); a panic
    // (Escape), or the device's cancellation with its pedal down, at 15 000 stops the arpeggio
    // live: the take stops there too
    let dev = EventSource::MidiDevice(0);
    let pedal = (1u64, TimedEvent::new(0, dev, 0, EventKind::Control { cc: 64, value: 1.0 }));
    let key = [(0u64, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (5000, TimedEvent::note_off(0, dev, 0, 1, 60))];
    for (what, played, cmd) in [
        ("a panic", key.to_vec(), EngineCommand::Panic { source: None }),
        ("a cancellation under the pedal", vec![key[0], pedal, key[1]], EngineCommand::Panic { source: Some(dev) }),
    ] {
        let (live, replay) = record_and_replay(ArpSettings { latch: true, ..on_with(Mode::Up) }, &played, Some((15_104, cmd)), 256);
        assert!(peak(&live[12_000..14_000]) > 0.02 && peak(&live[18_000..]) == 0.0, "{what}: live, it stops there");
        assert!(peak(&replay[12_000..14_000]) > 0.02, "{what}: the take arpeggiates");
        assert_eq!(peak(&replay[18_000..]), 0.0, "{what}: and stops there too");
    }
}

#[test]
fn a_take_keeps_a_panic_by_the_latch_the_arpeggiator_plays_not_the_saved_one() {
    // review 6418551113 (1): the saved patch has Latch off; a change that is not saved (as
    // automation makes) turns it on before the take. C4 pressed at 0, up at 5000 (Latch keeps
    // it); a panic at 15 000 stops the arpeggio live, and in the take (replayed with the same
    // change): the take read the arpeggiator as it played, not the saved patch
    use rawdawg_synthesizer::arp::P_LATCH;
    let dev = EventSource::MidiDevice(0);
    let key = [(0u64, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (5000, TimedEvent::note_off(0, dev, 0, 1, 60))];
    let latch = |synth| vec![EngineCommand::Param { instance: synth, id: rawdawg_types::ParamId(P_LATCH), value: 1.0 }];
    let (live, replay) = record_and_replay_with(on_with(Mode::Up), &key, Some((15_104, EngineCommand::Panic { source: None })), 256, &latch);
    assert!(peak(&live[12_000..14_000]) > 0.02 && peak(&live[18_000..]) == 0.0, "live: Latch keeps C4 until the panic");
    assert!(peak(&replay[12_000..14_000]) > 0.02, "the take: Latch keeps C4");
    assert_eq!(peak(&replay[18_000..]), 0.0, "and the panic stops it there too");
}

#[test]
fn a_take_keeps_a_cancellation_of_a_press_another_devices_pedal_kept() {
    // review 6418551113 (1): Latch off. Device A presses the pedal at 0; device B presses C4 at
    // 25 and lets go at 5000 (A's pedal keeps it); B is unplugged at 15 000 (its cancellation):
    // live, C4 leaves, A's pedal stays down; the take, played back, stops there too
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let played =
        [(0u64, TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 1.0 })), (25, TimedEvent::note_on(0, b, 0, 1, 60, 0.8)), (5000, TimedEvent::note_off(0, b, 0, 1, 60))];
    let (live, replay) = record_and_replay(on_with(Mode::Up), &played, Some((15_104, EngineCommand::Panic { source: Some(b) })), 256);
    assert!(peak(&live[12_000..14_000]) > 0.02 && peak(&live[18_000..]) == 0.0, "live: A's pedal keeps C4 until B's cancellation");
    assert!(peak(&replay[12_000..14_000]) > 0.02, "the take: the pedal keeps C4");
    assert_eq!(peak(&replay[18_000..]), 0.0, "and B's cancellation stops it there too");
}

#[test]
fn a_take_keeps_an_all_notes_off_under_the_pedal_ending_the_sounding_step() {
    // review 6418551113 (2): quarter-note steps (24 000 frames) at a 100 % gate, Latch on, a short
    // release. The pedal down at 0; C4 pressed at 25, up at 3000; All Notes Off at 6000, a quarter
    // into the first step: it ends the step there, and the pedal keeps C4, whose next step plays at
    // 24 000. The take, played back, does the same: a gap, then the next step
    let dev = EventSource::MidiDevice(0);
    let arp = ArpSettings { latch: true, rate: Rate::Quarter, gate: 1.0, ..on_with(Mode::Up) };
    let cc = |cc: u8, value: f32| TimedEvent::new(0, dev, 0, EventKind::Control { cc, value });
    let played = [(0u64, cc(64, 1.0)), (25, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (3000, TimedEvent::note_off(0, dev, 0, 1, 60)), (6000, cc(123, 0.0))];
    for block in [64, 256] {
        let (live, replay) = record_and_replay(arp, &played, None, block);
        for (what, out) in [("live", &live), ("the take", &replay)] {
            assert!(peak(&out[1000..5000]) > 0.02, "{what}, blocks of {block}: the first step sounds");
            assert_eq!(peak(&out[7000..23_000]), 0.0, "{what}, blocks of {block}: and ends at the All Notes Off");
            assert!(peak(&out[25_000..30_000]) > 0.02, "{what}, blocks of {block}: the pedal kept C4: the next step plays");
        }
    }
}

#[test]
fn a_take_keeps_an_all_notes_off_ending_the_step_of_a_key_let_go() {
    // the adversarial pass on review 6418551113: quarter-note steps at a 100 % gate, the pedal up.
    // C4 pressed at 25 and let go at 3000: its step sounds on to its gate (Latch off: nothing
    // keeps the key; Latch on: E4 pressed at 4000 starts a new chord, letting C4 go). All Notes Off
    // at 6000 ends what sounds: silent until the next step, live and in the take
    let dev = EventSource::MidiDevice(0);
    let all_notes_off = (6000u64, TimedEvent::new(0, dev, 0, EventKind::Control { cc: 123, value: 0.0 }));
    let c4 = [(25u64, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (3000, TimedEvent::note_off(0, dev, 0, 1, 60))];
    for latch in [false, true] {
        let arp = ArpSettings { latch, rate: Rate::Quarter, gate: 1.0, ..on_with(Mode::Up) };
        let mut played = c4.to_vec();
        if latch {
            played.push((4000, TimedEvent::note_on(0, dev, 0, 2, 64, 0.8)));
        }
        played.push(all_notes_off);
        for block in [64, 256] {
            let (live, replay) = record_and_replay(arp, &played, None, block);
            for (what, out) in [("live", &live), ("the take", &replay)] {
                assert!(peak(&out[4000..5500]) > 0.02, "{what}, Latch {latch}, blocks of {block}: the step sounds after the key-up");
                assert_eq!(peak(&out[7000..23_000]), 0.0, "{what}, Latch {latch}, blocks of {block}: and ends at the All Notes Off");
            }
        }
    }
}

#[test]
fn a_take_keeps_an_all_notes_off_ending_a_step_the_pedal_started_after_the_key_up() {
    // review 6419341296: quarter-note steps (24 000 frames) at a 100 % gate, Latch off, a short
    // release. The pedal down at 0; C4 pressed at 25, let go at 5000 (the pedal keeps it): its
    // second step starts at 24 000; the pedal up at 28 000 lets the press go, the step sounds on
    // to its gate; All Notes Off at 32 000 ends it. Live and in the take: silent from there on
    let dev = EventSource::MidiDevice(0);
    let arp = ArpSettings { rate: Rate::Quarter, gate: 1.0, ..on_with(Mode::Up) };
    let cc = |cc: u8, value: f32| TimedEvent::new(0, dev, 0, EventKind::Control { cc, value });
    let played =
        [(0u64, cc(64, 1.0)), (25, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (5000, TimedEvent::note_off(0, dev, 0, 1, 60)), (28_000, cc(64, 0.0)), (32_000, cc(123, 0.0))];
    for block in [64, 256] {
        let (live, replay) = record_and_replay(arp, &played, None, block);
        for (what, out) in [("live", &live), ("the take", &replay)] {
            assert!(peak(&out[25_000..27_000]) > 0.02 && peak(&out[29_000..31_500]) > 0.02, "{what}, blocks of {block}: the second step sounds, past the pedal's lift");
            assert_eq!(peak(&out[33_000..48_000]), 0.0, "{what}, blocks of {block}: and ends at the All Notes Off");
        }
    }
}

#[test]
fn a_take_keeps_a_panic_ending_the_step_of_an_earlier_press_of_its_key() {
    // review 6419341296's adversarial pass: quarter-note steps at a 100 % gate, Latch off, the
    // pedal up. C4 pressed twice, each by its own key (the typing keyboard across an octave
    // change): the first at 0, the second at 1000 and let go at 2000. The step at 24 000 is the
    // first press's; it is let go at 30 000, its step sounding on; a panic at 36 000 ends it.
    // Live and in the take: silent from there on
    let kb = EventSource::TypingKeyboard;
    let arp = ArpSettings { rate: Rate::Quarter, gate: 1.0, ..on_with(Mode::Up) };
    let played = [
        (0u64, TimedEvent::note_on(0, kb, 0, 1, 60, 0.8)),
        (1000, TimedEvent::note_on(0, kb, 0, 2, 60, 0.8)),
        (2000, TimedEvent::note_off(0, kb, 0, 2, 60)),
        (30_000, TimedEvent::note_off(0, kb, 0, 1, 60)),
    ];
    let (live, replay) = record_and_replay(arp, &played, Some((36_096, EngineCommand::Panic { source: None })), 256);
    for (what, out) in [("live", &live), ("the take", &replay)] {
        assert!(peak(&out[31_000..35_500]) > 0.02, "{what}: the step sounds past its key-up");
        assert_eq!(peak(&out[37_500..48_000]), 0.0, "{what}: and ends at the panic");
    }
}

#[test]
fn a_take_gives_no_release_to_a_press_whose_step_is_over_and_a_trim_keeps_its_gate() {
    // (and, the adversarial pass: with the All Notes Off just after A5's gate, in the block it
    // ends in, at any block size)
    for (message, block) in [(52_000, 256), (24_010, 256), (24_010, 64), (24_010, 1024)] {
        no_release_for_a_step_over(message, block);
    }
}

fn no_release_for_a_step_over(message: u64, block: usize) {
    // review 6420111000: Chord, quarter-note steps at a 100 % gate, Latch off, no pedal. Device 1
    // plays A5 (its note 1) from 0 to 2000: its step sounds to its gate at 24 000. From 26 000
    // device 0 holds the 32 keys 48 to 79 (its notes 1 to 32) through the step at 48 000; device
    // 1's All Notes Off at 52 000 ends nothing. The take keeps no release for A5 (with the
    // previous 256-bit set of owners, those 32 presses named it too). The take's clip trimmed to
    // 12 000 frames and played past the cut, looping off: A5's step sounds on to its gate
    use rawdawg_audio_engine::Take;
    let arp = ArpSettings { rate: Rate::Quarter, gate: 1.0, ..on_with(Mode::Chord) };
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let mut p = project(arp, &[]);
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p);
    let mut live = rig.handle.take_live_input().expect("live input");
    let (d0, d1) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    rig.send(EngineCommand::SetRecording(true));
    rig.send(EngineCommand::Play);
    assert!(live.send_event(ch, TimedEvent::note_on(0, d1, 0, 1, 81, 0.8), 0));
    assert!(live.send_event(ch, TimedEvent::note_off(0, d1, 0, 1, 81), 2000));
    for k in 0..32u8 {
        assert!(live.send_event(ch, TimedEvent::note_on(0, d0, 0, u32::from(k) + 1, 48 + k, 0.5), 26_000 + u64::from(k)));
    }
    assert!(live.send_event(ch, TimedEvent::new(0, d1, 0, EventKind::Control { cc: 123, value: 0.0 }), message));
    rig.run_to(60_000, block);
    assert!(peak(&rig.left[48_500..51_500]) > 0.02, "live: device 0's chord sounds");
    let mut take = Take::new(p.patterns[0].id, ch, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
    for r in std::iter::from_fn(|| rig.handle.poll_record()) {
        take.read(r);
    }
    take.finish(60_000);
    let a5 = take.notes.iter().find(|n| n.pitch == 81).expect("A5");
    assert_eq!(a5.unlatch, None, "All Notes Off at {message}, blocks of {block}: no release for A5: no step of its sounded there");
    let mut q = song(project(arp, &[]));
    q.channels[0].instrument.state = p.channels[0].instrument.state.clone();
    q.tempo.truncate(1);
    q.patterns[0].lanes[0].notes = take.notes.clone();
    q.clips[0].length_ticks = Tick(480);
    q.clips[0].content = ClipContent::Pattern { pattern_id: q.patterns[0].id, source_offset_ticks: Tick(0), looped: false };
    rawdawg_project::validate(&q).unwrap();
    let mut replay = Rig::new(&q);
    replay.send(EngineCommand::SetMode(TransportMode::Song));
    replay.send(EngineCommand::SetLoopEnabled(false));
    replay.send(EngineCommand::Play);
    replay.run_to(30_000, 256);
    assert!(peak(&replay.left[13_000..23_000]) > 0.02, "All Notes Off at {message}: past the cut, A5's step sounds on to its gate");
    assert_eq!(peak(&replay.left[25_000..30_000]), 0.0, "All Notes Off at {message}: and ends there");
}

#[test]
fn a_take_gives_no_release_where_an_earlier_all_sound_off_ended_the_step_at_any_block_size() {
    // review 6420564261: quarter-note steps at a 100 % gate, Latch off, no pedal. C4 pressed at 0
    // and let go at 2000, its step sounding on to 24 000; All Sound Off at 8000 silences it, and
    // the device's All Notes Off at 8100 ends nothing. Recorded in blocks of 64 and of 256 (both
    // messages in one block): the take keeps no release for C4 either way. The take's clip
    // trimmed to 6000 frames, past the All Sound Off, and played past the cut, looping off: C4's
    // step sounds on to its gate, the same from both takes
    use rawdawg_audio_engine::Take;
    let arp = ArpSettings { rate: Rate::Quarter, gate: 1.0, ..on_with(Mode::Up) };
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    let mut renders = Vec::new();
    for block in [64, 256] {
        let mut p = project(arp, &[]);
        p.channels[0].instrument.state = state.clone();
        let ch = p.channels[0].id;
        let mut rig = Rig::new(&p);
        let mut live = rig.handle.take_live_input().expect("live input");
        let dev = EventSource::MidiDevice(0);
        let cc = |cc: u8| TimedEvent::new(0, dev, 0, EventKind::Control { cc, value: 0.0 });
        rig.send(EngineCommand::SetRecording(true));
        rig.send(EngineCommand::Play);
        for (at, ev) in [(0u64, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (2000, TimedEvent::note_off(0, dev, 0, 1, 60)), (8000, cc(120)), (8100, cc(123))] {
            assert!(live.send_event(ch, ev, at));
        }
        rig.run_to(30_000, block);
        assert!(peak(&rig.left[3000..7500]) > 0.02 && peak(&rig.left[9000..23_000]) == 0.0, "blocks of {block}: live, the step ends at the All Sound Off");
        let mut take = Take::new(p.patterns[0].id, ch, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
        for r in std::iter::from_fn(|| rig.handle.poll_record()) {
            take.read(r);
        }
        take.finish(30_000);
        let c4 = take.notes.iter().find(|n| n.pitch == 60).expect("C4");
        assert_eq!(c4.unlatch, None, "blocks of {block}: no release for C4 (the All Notes Off ended nothing)");
        let mut q = song(project(arp, &[]));
        q.channels[0].instrument.state = state.clone();
        q.tempo.truncate(1);
        q.patterns[0].lanes[0].notes = take.notes.clone();
        q.patterns[0].lanes[0].controllers = take.controllers.clone();
        q.clips[0].length_ticks = Tick(240);
        q.clips[0].content = ClipContent::Pattern { pattern_id: q.patterns[0].id, source_offset_ticks: Tick(0), looped: false };
        rawdawg_project::validate(&q).unwrap();
        let mut replay = Rig::new(&q);
        replay.send(EngineCommand::SetMode(TransportMode::Song));
        replay.send(EngineCommand::SetLoopEnabled(false));
        replay.send(EngineCommand::Play);
        replay.run_to(30_000, 256);
        assert!(peak(&replay.left[7000..23_000]) > 0.02, "recorded in blocks of {block}: past the cut, C4's step sounds on to its gate");
        renders.push(replay.left);
    }
    let diff = renders[0].iter().zip(&renders[1]).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert!(diff < 1e-6, "the takes recorded in blocks of 64 and 256 sound the same: {diff}");
}

#[test]
fn a_take_gives_no_release_to_a_held_key_an_all_notes_off_lets_go_as_its_key_up_would() {
    // the adversarial pass on review 6420564261: quarter-note steps at a half gate, Latch off, no
    // pedal. C4 held from 0; its first step ends at 12 000; the device's All Notes Off at 18 000
    // lets it go, as its key-up would, with nothing sounding. The take keeps no release for it:
    // its clip trimmed to 6000 frames and played past the cut, the step sounds on to its gate
    use rawdawg_audio_engine::Take;
    let arp = ArpSettings { rate: Rate::Quarter, gate: 0.5, ..on_with(Mode::Up) };
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    let mut p = project(arp, &[]);
    p.channels[0].instrument.state = state.clone();
    let ch = p.channels[0].id;
    let mut rig = Rig::new(&p);
    let mut live = rig.handle.take_live_input().expect("live input");
    let dev = EventSource::MidiDevice(0);
    rig.send(EngineCommand::SetRecording(true));
    rig.send(EngineCommand::Play);
    assert!(live.send_event(ch, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8), 0));
    assert!(live.send_event(ch, TimedEvent::new(0, dev, 0, EventKind::Control { cc: 123, value: 0.0 }), 18_000));
    rig.run_to(30_000, 256);
    let mut take = Take::new(p.patterns[0].id, ch, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
    for r in std::iter::from_fn(|| rig.handle.poll_record()) {
        take.read(r);
    }
    take.finish(30_000);
    let c4 = take.notes.iter().find(|n| n.pitch == 60).expect("C4");
    assert_eq!(c4.unlatch, None, "no release for the held C4");
    let mut q = song(project(arp, &[]));
    q.channels[0].instrument.state = state;
    q.tempo.truncate(1);
    q.patterns[0].lanes[0].notes = take.notes.clone();
    q.clips[0].length_ticks = Tick(240);
    q.clips[0].content = ClipContent::Pattern { pattern_id: q.patterns[0].id, source_offset_ticks: Tick(0), looped: false };
    rawdawg_project::validate(&q).unwrap();
    let mut replay = Rig::new(&q);
    replay.send(EngineCommand::SetMode(TransportMode::Song));
    replay.send(EngineCommand::SetLoopEnabled(false));
    replay.send(EngineCommand::Play);
    replay.run_to(20_000, 256);
    assert!(peak(&replay.left[7000..11_500]) > 0.02, "past the cut, C4's step sounds on to its gate");
    assert_eq!(peak(&replay.left[13_000..20_000]), 0.0, "and ends there");
}

#[test]
fn a_take_ends_the_steps_an_all_notes_off_under_the_pedal_ended_and_no_other() {
    // review 6426295402: quarter-note steps at a half gate, Latch off, a short release. C4 held
    // from 0; its first gate ends at 12 000. The pedal goes down and All Notes Off comes a frame
    // later: (a) at 15 000, past the gate: nothing sounds, the pedal keeps C4 (the take's unlatch
    // keeps the press and spares the steps); (b) at 9000, in the gate: the step ends there. Played
    // whole, the take sounds as live did; its clip trimmed to 6000 frames (the pedal outside it),
    // (a)'s step sounds on to its gate and (b)'s ends at the cut, where the clip ends its unlatch
    use rawdawg_audio_engine::Take;
    let arp = ArpSettings { rate: Rate::Quarter, gate: 0.5, ..on_with(Mode::Up) };
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    let dev = EventSource::MidiDevice(0);
    for (at, spares) in [(15_000u64, true), (9000, false)] {
        let mut p = project(arp, &[]);
        p.channels[0].instrument.state = state.clone();
        let ch = p.channels[0].id;
        let mut rig = Rig::new(&p);
        let mut live = rig.handle.take_live_input().expect("live input");
        rig.send(EngineCommand::SetRecording(true));
        rig.send(EngineCommand::Play);
        assert!(live.send_event(ch, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8), 0));
        assert!(live.send_event(ch, TimedEvent::new(0, dev, 0, EventKind::Control { cc: 64, value: 1.0 }), at));
        assert!(live.send_event(ch, TimedEvent::new(0, dev, 0, EventKind::Control { cc: 123, value: 0.0 }), at + 1));
        rig.run_to(30_000, 256);
        let step_end = if spares { 12_000 } else { at as usize + 1 };
        assert!(peak(&rig.left[step_end - 1500..step_end - 100]) > 0.02 && peak(&rig.left[step_end + 300..23_900]) == 0.0, "at {at}, live: the first step ends at {step_end}");
        assert!(peak(&rig.left[24_100..26_000]) > 0.02, "at {at}, live: the pedal keeps C4");
        let mut take = Take::new(p.patterns[0].id, ch, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
        for r in std::iter::from_fn(|| rig.handle.poll_record()) {
            take.read(r);
        }
        take.finish(30_000);
        let c4 = take.notes.iter().find(|n| n.pitch == 60).expect("C4");
        assert_eq!((c4.unlatch.is_some(), c4.unlatch_keeps, c4.unlatch_spares_steps), (true, true, spares), "at {at}: the press kept, steps ended or not");
        for trim in [None, Some(240)] {
            let mut q = song(project(arp, &[]));
            q.channels[0].instrument.state = state.clone();
            q.tempo.truncate(1);
            q.patterns[0].lanes[0].notes = take.notes.clone();
            q.patterns[0].lanes[0].controllers = take.controllers.clone();
            if let Some(t) = trim {
                q.clips[0].length_ticks = Tick(t);
            }
            q.clips[0].content = ClipContent::Pattern { pattern_id: q.patterns[0].id, source_offset_ticks: Tick(0), looped: false };
            rawdawg_project::validate(&q).unwrap();
            let mut replay = Rig::new(&q);
            replay.send(EngineCommand::SetMode(TransportMode::Song));
            replay.send(EngineCommand::SetLoopEnabled(false));
            replay.send(EngineCommand::Play);
            replay.run_to(30_000, 256);
            let end = match (trim, spares) {
                (Some(_), false) => 6000,
                _ => step_end,
            };
            let out = &replay.left;
            assert!(peak(&out[end - 1500..end - 100]) > 0.02, "at {at}, trimmed {trim:?}: the step sounds to {end}");
            assert_eq!(peak(&out[end + 300..23_900]), 0.0, "at {at}, trimmed {trim:?}: and ends at {end}");
            if trim.is_none() {
                assert!(peak(&out[24_100..26_000]) > 0.02, "at {at}: the take's pedal keeps C4");
            }
        }
    }
}

#[test]
fn of_two_all_notes_off_in_a_block_each_keeps_what_it_did() {
    // review 6420564261: quarter-note steps at a half gate, Latch off. The pedal down at 0; C4
    // pressed at 25, let go at 1000 (the pedal keeps it); its first step ends at 12 000. In one
    // block of 1024 (23 552 to 24 576): All Notes Off at 23 990 ends nothing, the second step
    // starts at 24 000, All Notes Off at 24 100 ends it. Live and in the take: silent from there
    // to the next step
    let dev = EventSource::MidiDevice(0);
    let arp = ArpSettings { rate: Rate::Quarter, gate: 0.5, ..on_with(Mode::Up) };
    let cc = |cc: u8, value: f32| TimedEvent::new(0, dev, 0, EventKind::Control { cc, value });
    let played =
        [(0u64, cc(64, 1.0)), (25, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)), (1000, TimedEvent::note_off(0, dev, 0, 1, 60)), (23_990, cc(123, 0.0)), (24_100, cc(123, 0.0))];
    let (live, replay) = record_and_replay_in_blocks(arp, &played, 1024);
    for (what, out) in [("live", &live), ("the take", &replay)] {
        assert!(peak(&out[24_000..24_090]) > 0.0, "{what}: the second step starts");
        assert_eq!(peak(&out[24_300..47_000]), 0.0, "{what}: and ends at the second All Notes Off");
    }
}

#[test]
fn a_long_run_of_release_messages_keeps_each_ones_releases() {
    // review 6420564261: what the release messages did is the block's only. Latch on, the pedal
    // down, 32 keys held as a chord (Chord, a full gate); All Notes Off in each of sixteen steps
    // ends the chord's notes there (32 presses told each time; the pedal keeps them); then the
    // device's cancellation takes them all from the latch: silent from there, live and in the
    // take (with what older messages did kept on, the cancellation's would no longer fit)
    let dev = EventSource::MidiDevice(0);
    let arp = ArpSettings { gate: 1.0, latch: true, ..on_with(Mode::Chord) };
    let cc = |cc: u8, value: f32| TimedEvent::new(0, dev, 0, EventKind::Control { cc, value });
    let mut played = vec![(0u64, cc(64, 1.0))];
    for k in 0..32u8 {
        played.push((10 + u64::from(k), TimedEvent::note_on(0, dev, 0, u32::from(k) + 1, 48 + k, 0.3)));
    }
    for k in 0..32u8 {
        played.push((3000 + u64::from(k), TimedEvent::note_off(0, dev, 0, u32::from(k) + 1, 48 + k)));
    }
    for step in 1..17u64 {
        played.push((step * 6000 + 3000, cc(123, 0.0)));
    }
    let then = Some((17 * 6000 + 3072, EngineCommand::Panic { source: Some(dev) }));
    let (live, replay) = record_and_replay_long(arp, &played, then, 256, 24 * 6000);
    for (what, out) in [("live", &live), ("the take", &replay)] {
        assert!(peak(&out[17 * 6000 + 500..17 * 6000 + 2500]) > 0.02, "{what}: the chord plays on under the pedal");
        assert_eq!(peak(&out[19 * 6000..24 * 6000]), 0.0, "{what}: and stops at the cancellation");
    }
}

/// Two racks with stages of 16 events: device A plays C4 into rack 1 (`arp`) from 0, its pedal
/// down from 0 when `pedal`, the key let go at `released` or held; at `cancel_at` (a block start)
/// rack 2's block is filled by device B's 16 pitch bends, A's note-off is queued for
/// `staged_off` if any, then A is cancelled. Recorded in blocks of `block`: the live output, what
/// was recorded, the take, and the take replayed.
#[allow(clippy::type_complexity, reason = "a test rig's results")]
fn cancellation_under_a_full_stage(
    arp: ArpSettings,
    pedal: bool,
    released: Option<u64>,
    staged_off: Option<u64>,
    block: usize,
    cancel_at: usize,
) -> (Vec<f32>, Vec<rawdawg_audio_engine::Recorded>, rawdawg_audio_engine::Take, Vec<f32>) {
    use rawdawg_audio_engine::Take;
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let mut p = project(arp, &[]);
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: short, arp, ..Patch::default() }).unwrap();
    let mut second = p.channels[0].clone();
    second.id = rawdawg_types::ChannelId::new();
    second.instrument.id = InstanceId::new();
    second.name = "Second".into();
    second.instrument.state = patch(ArpSettings::default());
    p.channels.push(second);
    rawdawg_project::validate(&p).unwrap();
    let (ch1, ch2) = (p.channels[0].id, p.channels[1].id);
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let (mut engine, mut handle) = Engine::new(SR, 8192, &limits);
    let out = compile(&p, 1, 8192, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap();
    drop(engine.install_plan(out.plan));
    let mut live = handle.take_live_input().expect("live input");
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let mut left = Vec::new();
    let mut run = |engine: &mut Engine, to: usize| {
        while left.len() < to {
            let (mut l, mut r) = (vec![0.0f32; block], vec![0.0f32; block]);
            engine.render_block(&mut l, &mut r);
            left.extend_from_slice(&l);
        }
    };
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    if pedal {
        assert!(live.send_event(ch1, TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 1.0 }), 0));
    }
    assert!(live.send_event(ch1, TimedEvent::note_on(0, a, 0, 1, 60, 0.8), 0));
    if let Some(at) = released {
        assert!(live.send_event(ch1, TimedEvent::note_off(0, a, 0, 1, 60), at));
    }
    run(&mut engine, cancel_at);
    for _ in 0..16 {
        assert!(live.send_event(ch2, TimedEvent::new(0, b, 0, EventKind::PitchBend { value: 0.0 }), 0));
    }
    if let Some(at) = staged_off {
        assert!(live.send_event(ch1, TimedEvent::note_off(0, a, 0, 1, 60), at));
    }
    assert!(live.send_cancel(a));
    run(&mut engine, 48_000);
    assert_eq!(engine.status().record_overflows.get(), 0, "nothing lost to the take");
    let recorded: Vec<_> = std::iter::from_fn(|| handle.poll_record()).collect();
    let mut take = Take::new(p.patterns[0].id, ch1, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
    for r in &recorded {
        take.read(*r);
    }
    take.finish(48_000);
    let mut q = p.clone();
    q.patterns[0].lanes[0].notes = take.notes.clone();
    q.patterns[0].lanes[0].controllers = take.controllers.clone();
    rawdawg_project::validate(&q).unwrap();
    let mut replay = Rig::new(&q);
    replay.send(EngineCommand::Play);
    replay.run_to(48_000, 256);
    (left, recorded, take, replay.left)
}

#[test]
fn a_cancellation_under_a_full_stage_waits_for_every_rack_and_the_take_hears_it_where_they_did() {
    // reviews 6420769437, 6420913777 and its adversarial pass: stages of 16 events, rack 2's
    // block filled by device B's pitch bends when device A is cancelled: the cancellation waits
    // for the next block, every rack takes it there, and it is echoed there; the take hears what
    // it did where every rack did it. Cases: C4 latched (let go at 3000) or held, sixteenths;
    // C4 held between half gates of quarter-note steps, Latch off, the pedal up or down (its
    // lift comes with the cancellation); C4 held at a full gate, Latch on, blocks of 1024, its
    // note-off queued for later in the block that cannot take the cancellation
    use rawdawg_audio_engine::Recorded;
    let latched = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let quarters = ArpSettings { rate: Rate::Quarter, gate: 0.5, ..on_with(Mode::Up) };
    let full = ArpSettings { latch: true, rate: Rate::Quarter, gate: 1.0, ..on_with(Mode::Up) };
    for (what, arp, pedal, released, staged_off, block, cancel_at) in [
        ("latched", latched, false, Some(3000), None, 256, 12_032),
        ("held", latched, false, None, None, 256, 12_032),
        ("held between gates", quarters, false, None, None, 256, 23_808),
        ("held between gates, the pedal down", quarters, true, None, None, 256, 23_808),
        ("a note-off later in the block", full, false, None, Some(13_248), 1024, 12_288),
    ] {
        let (live, recorded, take, replay) = cancellation_under_a_full_stage(arp, pedal, released, staged_off, block, cancel_at);
        let echoed = recorded.iter().find_map(|r| match r {
            Recorded::Event(ev) if matches!(ev.event.kind, EventKind::AllNotesOff { source: Some(_) }) => Some(ev.clock),
            _ => None,
        });
        assert_eq!(echoed, Some((cancel_at + block) as i64), "{what}: the cancellation waits a block");
        let released_at: Vec<_> = recorded
            .iter()
            .filter_map(|r| match r {
                Recorded::ArpRelease { clock, .. } => Some(*clock),
                _ => None,
            })
            .collect();
        assert!(released_at.iter().all(|c| Some(*c) == echoed), "{what}: every rack took it there: {released_at:?}");
        let c4 = take.notes.iter().find(|n| n.pitch == 60).expect("C4");
        assert!(c4.tick.0 + c4.duration_ticks.0 <= echoed.unwrap() / 25 + 1, "{what}: C4 ends by the cancellation");
        assert!(peak(&live[1000..5000]) > 0.02 && peak(&replay[1000..5000]) > 0.02, "{what}: it arpeggiates, live and in the take");
        let (heard, played) = (last_sound(&live), last_sound(&replay));
        assert!(heard.abs_diff(played) <= 64, "{what}: the take's last sound at {played}, live's at {heard}");
        assert!(heard < echoed.unwrap() as usize + 400, "{what}: live, it stops at the cancellation: {heard}");
    }
}

#[test]
fn an_owed_cancellation_reaches_every_rack_in_the_next_block_whatever_else_is_owed() {
    // (and, the adversarial pass on review 6421210740, when A is cancelled again in that block,
    // rack 2 still full: the second takes the first's places, not put off)
    for again in [false, true] {
        owed_cancellation_under_owed_note_offs(again);
    }
}

fn owed_cancellation_under_owed_note_offs(again: bool) {
    // review 6421030421: stages of 16 events. Rack 2 plays 256 scheduled notes, attacked 16 a
    // block, all ending at tick 482 (frame 12 050): in that block device B's 16 pitch bends,
    // staged first, fill rack 2, and all 256 ends are owed, 16 staged each block after. Device A,
    // whose C5 Latch keeps on rack 1, is cancelled there too: the cancellation is owed, and in
    // the next block it takes the places every stage keeps for it, beside the owed ends: every
    // rack takes it there, and rack 1's arpeggio stops
    use rawdawg_audio_engine::Recorded;
    let latching = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let mut p = project(latching, &[]);
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: short, arp: latching, ..Patch::default() }).unwrap();
    let mut second = p.channels[0].clone();
    second.id = rawdawg_types::ChannelId::new();
    second.instrument.id = InstanceId::new();
    second.name = "Second".into();
    second.instrument.state = serde_json::to_value(Patch { amp_env: short, ..Patch::default() }).unwrap();
    let notes: Vec<Note> = (0..256u32)
        .map(|i| {
            let tick = i64::from(i / 16) * 11;
            Note {
                unlatch_keeps: false,
                unlatch_spares_steps: false,
                unlatch: None,
                order: None,
                choke: None,
                id: NoteId::new(),
                tick: Tick(tick),
                duration_ticks: Tick(482 - tick),
                pitch: 20 + (i % 100) as u8,
                velocity: 0.1,
                channel: 0,
            }
        })
        .collect();
    p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: second.id, notes, controllers: vec![] });
    p.channels.push(second);
    rawdawg_project::validate(&p).unwrap();
    let (ch1, ch2) = (p.channels[0].id, p.channels[1].id);
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let (mut engine, mut handle) = Engine::new(SR, 8192, &limits);
    let out = compile(&p, 1, 8192, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap();
    drop(engine.install_plan(out.plan));
    let mut live = handle.take_live_input().expect("live input");
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let mut left = Vec::new();
    let mut run = |engine: &mut Engine, to: usize| {
        while left.len() < to {
            let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
            engine.render_block(&mut l, &mut r);
            left.extend_from_slice(&l);
        }
    };
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    assert!(live.send_event(ch1, TimedEvent::note_on(0, a, 0, 1, 72, 0.8), 0));
    assert!(live.send_event(ch1, TimedEvent::note_off(0, a, 0, 1, 72), 3000));
    run(&mut engine, 12_032);
    for _ in 0..16 {
        assert!(live.send_event(ch2, TimedEvent::new(0, b, 0, EventKind::PitchBend { value: 0.0 }), 0));
    }
    assert!(live.send_cancel(a));
    if again {
        run(&mut engine, 12_288);
        assert!(live.send_cancel(a));
    }
    run(&mut engine, 24_000);
    let echoed: Vec<_> = std::iter::from_fn(|| handle.poll_record())
        .filter_map(|r| match r {
            Recorded::Event(ev) if matches!(ev.event.kind, EventKind::AllNotesOff { source: Some(s) } if s == a) => Some(ev.clock),
            _ => None,
        })
        .collect();
    assert_eq!(echoed, [12_288], "again {again}: the cancellation is staged on every rack in the next block, once");
    // (rack 2's notes end with their owed ends, 16 a block, by 16 384: from then on only rack
    // 1's C5 arpeggio could sound)
    assert_eq!(peak(&left[17_000..24_000]), 0.0, "rack 1's arpeggio stopped there");
}

#[test]
fn an_owed_cancellation_takes_none_of_another_racks_room_for_other_sources() {
    // review 6421210740: as above, with a third rack where device B holds F3 and G3 from the
    // start. A's cancellation, owed while rack 2 owes its scheduled note-offs, reaches every rack
    // in the next block (12 288); in that block B sends rack 3 fifteen pitch bends and G3's
    // note-off: with A's cancellation in its own places, rack 3's 16 places take them all, so B
    // is not cancelled: G3 ends by its note-off, F3 sounds on
    use rawdawg_audio_engine::Recorded;
    let latching = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..Patch::default().amp_env };
    let held = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.001 };
    let mut p = project(latching, &[]);
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: short, arp: latching, ..Patch::default() }).unwrap();
    let mut second = p.channels[0].clone();
    second.id = rawdawg_types::ChannelId::new();
    second.instrument.id = InstanceId::new();
    second.name = "Second".into();
    second.instrument.state = serde_json::to_value(Patch { amp_env: short, ..Patch::default() }).unwrap();
    let mut third = second.clone();
    third.id = rawdawg_types::ChannelId::new();
    third.instrument.id = InstanceId::new();
    third.name = "Third".into();
    third.instrument.state = serde_json::to_value(Patch { amp_env: held, ..Patch::default() }).unwrap();
    let notes: Vec<Note> = (0..256u32)
        .map(|i| {
            let tick = i64::from(i / 16) * 11;
            Note {
                unlatch_keeps: false,
                unlatch_spares_steps: false,
                unlatch: None,
                order: None,
                choke: None,
                id: NoteId::new(),
                tick: Tick(tick),
                duration_ticks: Tick(482 - tick),
                pitch: 20 + (i % 100) as u8,
                velocity: 0.1,
                channel: 0,
            }
        })
        .collect();
    p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: second.id, notes, controllers: vec![] });
    p.channels.push(second);
    p.channels.push(third);
    rawdawg_project::validate(&p).unwrap();
    let (ch1, ch2, ch3) = (p.channels[0].id, p.channels[1].id, p.channels[2].id);
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let (mut engine, mut handle) = Engine::new(SR, 8192, &limits);
    let out = compile(&p, 1, 8192, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap();
    drop(engine.install_plan(out.plan));
    let mut live = handle.take_live_input().expect("live input");
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let mut left = Vec::new();
    let mut run = |engine: &mut Engine, to: usize| {
        while left.len() < to {
            let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
            engine.render_block(&mut l, &mut r);
            left.extend_from_slice(&l);
        }
    };
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    assert!(live.send_event(ch1, TimedEvent::note_on(0, a, 0, 1, 72, 0.8), 0));
    assert!(live.send_event(ch1, TimedEvent::note_off(0, a, 0, 1, 72), 3000));
    assert!(live.send_event(ch3, TimedEvent::note_on(0, b, 0, 1, 53, 0.8), 0));
    assert!(live.send_event(ch3, TimedEvent::note_on(0, b, 0, 2, 55, 0.8), 0));
    run(&mut engine, 12_032);
    for _ in 0..16 {
        assert!(live.send_event(ch2, TimedEvent::new(0, b, 0, EventKind::PitchBend { value: 0.0 }), 0));
    }
    assert!(live.send_cancel(a));
    run(&mut engine, 12_288);
    for k in 0..15 {
        assert!(live.send_event(ch3, TimedEvent::new(0, b, 0, EventKind::PitchBend { value: 0.0 }), 12_288 + k));
    }
    assert!(live.send_event(ch3, TimedEvent::note_off(0, b, 0, 2, 55), 12_400));
    run(&mut engine, 24_000);
    let recorded: Vec<_> = std::iter::from_fn(|| handle.poll_record()).collect();
    let cancelled = |who: EventSource| {
        recorded.iter().find_map(|r| match r {
            Recorded::Event(ev) if matches!(ev.event.kind, EventKind::AllNotesOff { source: Some(s) } if s == who) => Some(ev.clock),
            _ => None,
        })
    };
    assert_eq!(cancelled(a), Some(12_288), "A's cancellation on every rack in the next block");
    assert_eq!(cancelled(b), None, "B is not cancelled");
    let g3_off = recorded.iter().find_map(|r| match r {
        Recorded::Event(ev) if ev.event.source == b && matches!(ev.event.kind, EventKind::NoteOff { pitch: 55, .. }) => Some(ev.clock),
        _ => None,
    });
    assert_eq!(g3_off, Some(12_400), "G3's own note-off, at its frame");
    assert_eq!(engine.status().dropped_events.get(), 0, "nothing refused");
    assert!(peak(&left[20_000..24_000]) > 0.02, "F3 sounds on");
}

#[test]
fn a_panics_place_takes_none_of_a_racks_room_for_the_sources_after_it() {
    // the adversarial pass on review 6421210740: stages of 16 events. A panic of the whole graph
    // in its own place, then, in the same block, device B's 15 pitch bends and a key: the key is
    // the 16th of the rack's own events, it fits and sounds, nothing refused
    let held = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.001 };
    let mut p = project(ArpSettings::default(), &[]);
    p.channels[0].instrument.state = serde_json::to_value(Patch { amp_env: held, ..Patch::default() }).unwrap();
    let ch = p.channels[0].id;
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let (mut engine, mut handle) = Engine::new(SR, 8192, &limits);
    let out = compile(&p, 1, 8192, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap();
    drop(engine.install_plan(out.plan));
    let mut live = handle.take_live_input().expect("live input");
    let b = EventSource::MidiDevice(1);
    let mut left = Vec::new();
    let mut run = |engine: &mut Engine, to: usize| {
        while left.len() < to {
            let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
            engine.render_block(&mut l, &mut r);
            left.extend_from_slice(&l);
        }
    };
    handle.send(EngineCommand::Play).unwrap();
    run(&mut engine, 2048);
    handle.send(EngineCommand::Panic { source: None }).unwrap();
    for k in 0..15 {
        assert!(live.send_event(ch, TimedEvent::new(0, b, 0, EventKind::PitchBend { value: 0.0 }), 2048 + k));
    }
    assert!(live.send_event(ch, TimedEvent::note_on(0, b, 0, 1, 60, 0.8), 2100));
    run(&mut engine, 8192);
    assert_eq!(engine.status().dropped_events.get(), 0, "nothing refused");
    assert!(peak(&left[4096..8192]) > 0.02, "B's key sounds");
}

#[test]
fn owners_go_with_their_event_or_not_at_all() {
    // the adversarial pass on review 6420111000: record queues of 64. C4 (device A) pressed at
    // 0 and let go at 1000, its step sounding on to 24 000; sixty controller moves fill the
    // queue but for one slot; A's All Notes Off at 2000 ends the step: its owner and the event do
    // not both fit, so the owner is left out (counted) and the event kept. Another All Notes Off
    // of A's at 30 000, the step long over, gives C4 no release (an owner kept while its event
    // was lost would have come with it)
    use rawdawg_audio_engine::Take;
    let arp = ArpSettings { rate: Rate::Quarter, gate: 1.0, ..on_with(Mode::Up) };
    let p = project(arp, &[]);
    let ch = p.channels[0].id;
    let limits = EngineLimits { max_control_messages_per_queue: 64, ..EngineLimits::DEFAULT };
    let (mut engine, mut handle) = Engine::new(SR, 8192, &limits);
    let out = compile(&p, 1, 8192, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap();
    drop(engine.install_plan(out.plan));
    let mut live = handle.take_live_input().expect("live input");
    let a = EventSource::MidiDevice(0);
    let cc = |cc: u8, value: f32| TimedEvent::new(0, a, 0, EventKind::Control { cc, value });
    let run = |engine: &mut Engine, blocks: usize| {
        for _ in 0..blocks {
            let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
            engine.render_block(&mut l, &mut r);
        }
    };
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    // (in batches the live queue takes: a block plays each)
    assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 1, 60, 0.8), 0));
    assert!(live.send_event(ch, TimedEvent::note_off(0, a, 0, 1, 60), 1000));
    for (from, n) in [(1050u64, 20u64), (1300, 20), (1550, 20)] {
        for k in 0..n {
            assert!(live.send_event(ch, cc(1, k as f32 / 20.0), from + k));
        }
        run(&mut engine, 1);
    }
    assert!(live.send_event(ch, cc(123, 0.0), 2000));
    run(&mut engine, 6);
    assert_eq!(engine.status().record_overflows.get(), 1, "the owner left out, counted");
    let mut take = Take::new(p.patterns[0].id, ch, p.patterns[0].length_ticks.0, 0, true, p.tempo_map().unwrap(), SR, 0.0);
    for r in std::iter::from_fn(|| handle.poll_record()) {
        take.read(r);
    }
    assert!(live.send_event(ch, cc(123, 0.0), 30_000));
    run(&mut engine, 120);
    for r in std::iter::from_fn(|| handle.poll_record()) {
        take.read(r);
    }
    take.finish(30_720);
    let c4 = take.notes.iter().find(|n| n.pitch == 60).expect("C4");
    assert_eq!(c4.unlatch, None, "no release for C4 at the second All Notes Off");
}

#[test]
fn a_panic_is_recorded_with_what_it_did_in_the_rack_the_notes_went_to() {
    // the adversarial pass on review 6418551113, review 6420564261: a panic reaches every rack.
    // With a second synth latching, notes played into the first, whose arpeggiator is off, get
    // nothing from the panic in the take; played into the second, their latched press is taken
    // there, and the take is told just that, with the block, at the panic's clock
    use rawdawg_audio_engine::Recorded;
    use rawdawg_dsp::processor::PressId;
    let latching = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let mut p = project(ArpSettings::default(), &[]);
    let mut second = p.channels[0].clone();
    second.id = rawdawg_types::ChannelId::new();
    second.instrument.id = InstanceId::new();
    second.name = "Second".into();
    second.instrument.state = patch(latching);
    p.channels.push(second);
    rawdawg_project::validate(&p).unwrap();
    let dev = EventSource::MidiDevice(0);
    let c4 = PressId { source: dev, channel: 0, note_id: 1, key: 60 };
    for (into, told) in [(0, vec![]), (1, vec![(c4, true)])] {
        let mut rig = Rig::new(&p);
        let mut live = rig.handle.take_live_input().expect("live input");
        rig.send(EngineCommand::SetRecording(true));
        rig.send(EngineCommand::Play);
        assert!(live.send_event(p.channels[into].id, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8), 0));
        assert!(live.send_event(p.channels[into].id, TimedEvent::note_off(0, dev, 0, 1, 60), 3000));
        rig.run_to(10_240, 256);
        rig.send(EngineCommand::Panic { source: None });
        rig.run_to(12_000, 256);
        let recorded: Vec<_> = std::iter::from_fn(|| rig.handle.poll_record()).collect();
        let at = recorded.iter().position(|r| matches!(r, Recorded::Event(ev) if matches!(ev.event.kind, EventKind::AllNotesOff { .. }))).expect("the panic");
        let Recorded::Event(panic) = recorded[at] else { unreachable!() };
        let after: Vec<_> = recorded[at + 1..]
            .iter()
            .filter_map(|r| match r {
                Recorded::ArpRelease { clock, press, took, .. } => Some((*clock, *press, *took)),
                _ => None,
            })
            .collect();
        let told: Vec<_> = told.into_iter().map(|(p, r)| (panic.clock, p, r)).collect();
        assert_eq!(after, told, "played into channel {into}: after the panic, at its clock");
    }
}

#[test]
fn simultaneous_notes_of_an_older_project_reach_a_mono_synth_as_before() {
    // review 6418077480 (3): Arp off, Mono Retrigger; C5 on MIDI channel 1 and C4 on channel 2
    // at one tick, no recorded press order: they reach the synth by MIDI channel, then pitch, as
    // they always did, so the voice ends on C4
    let mut p = project(ArpSettings::default(), &[]);
    let patch = Patch { voice_mode: rawdawg_synthesizer::patch::VoiceMode::MonoRetrigger, ..Patch::default() };
    p.channels[0].instrument.state = serde_json::to_value(patch).unwrap();
    let note = |pitch: u8, channel: u8| rawdawg_project::Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        order: None,
        unlatch: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: rawdawg_types::units::Tick(0),
        duration_ticks: rawdawg_types::units::Tick(1920),
        pitch,
        velocity: 0.8,
        channel,
    };
    p.patterns[0].lanes[0].notes = vec![note(72, 1), note(60, 2)];
    rawdawg_project::validate(&p).unwrap();
    let mut rig = Rig::new(&p);
    rig.send(EngineCommand::Play);
    rig.run_to(30_000, 256);
    let f = rawdawg_dsp::analysis::dominant_frequency(&rig.left[10_000..30_000], 48_000.0);
    assert!((f - 261.63).abs() < 3.0, "the mono voice on C4: {f} Hz");
}

#[test]
fn the_recorder_merges_every_racks_releases_with_dense_input_in_time_order() {
    // review 6426295402: two racks latch a key each (Latch on), devices A and B; a third rack,
    // no arpeggiator, takes 120 pitch bends of device C over one 1024-frame block, at 120
    // distinct frames. In that block, B's All Notes Off reaches rack 2 at offset 100 and A's
    // rack 1 at offset 300. What the engine records is in time order: each release entry after
    // its message's echo and before the input of a later frame, whatever rack order the entries
    // were collected in
    let arp = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let mut p = project(arp, &[]);
    for name in ["Second", "Plain"] {
        let mut c = p.channels[0].clone();
        c.id = rawdawg_types::ChannelId::new();
        c.instrument.id = InstanceId::new();
        c.name = name.into();
        if name == "Plain" {
            c.instrument.state = patch(ArpSettings::default());
        }
        p.channels.push(c);
    }
    rawdawg_project::validate(&p).unwrap();
    let (r1, r2, r3) = (p.channels[0].id, p.channels[1].id, p.channels[2].id);
    let (a, b, c) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1), EventSource::MidiDevice(2));
    let mut rig = Rig::new(&p);
    let mut live = rig.handle.take_live_input().expect("live input");
    rig.send(EngineCommand::SetRecording(true));
    rig.send(EngineCommand::Play);
    assert!(live.send_event(r1, TimedEvent::note_on(0, a, 0, 1, 60, 0.8), 0));
    assert!(live.send_event(r2, TimedEvent::note_on(0, b, 0, 1, 62, 0.8), 0));
    assert!(live.send_event(r1, TimedEvent::note_off(0, a, 0, 1, 60), 1000));
    assert!(live.send_event(r2, TimedEvent::note_off(0, b, 0, 1, 62), 1000));
    rig.run_to(4096, 1024);
    let start = 4096u64;
    for k in 0..120u64 {
        assert!(live.send_event(r3, TimedEvent::new(0, c, 0, EventKind::PitchBend { value: (k as f32 / 120.0) - 0.5 }), start + 8 * k + 3));
    }
    assert!(live.send_event(r2, TimedEvent::new(0, b, 0, EventKind::Control { cc: 123, value: 0.0 }), start + 100));
    assert!(live.send_event(r1, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 }), start + 300));
    rig.run_to(5120, 1024);
    let mut seen: Vec<(i64, bool)> = Vec::new();
    for r in std::iter::from_fn(|| rig.handle.poll_record()) {
        match r {
            rawdawg_audio_engine::Recorded::Event(e) => seen.push((e.clock, false)),
            rawdawg_audio_engine::Recorded::ArpRelease { clock, .. } => seen.push((clock, true)),
            _ => {}
        }
    }
    let entries: Vec<i64> = seen.iter().filter(|s| s.1).map(|s| s.0).collect();
    assert_eq!(entries.len(), 2, "one entry for each rack's latched press: {entries:?}");
    assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0), "in time order: {seen:?}");
    for w in seen.windows(2) {
        if w[1].1 {
            assert_eq!(w[0].0, w[1].0, "an entry comes right after its message's echo: {seen:?}");
        }
    }
    assert_eq!(rig.engine.status().record_overflows.get(), 0);
}

/// The step windows from `from`: each of the steps 1/16 apart (6000 frames at 120 BPM) after it,
/// `n` of them, the dominant frequency of the first 3000 frames of each (0 where silent).
fn step_freqs(out: &[f32], from: usize, n: usize) -> Vec<f64> {
    (0..n)
        .map(|k| {
            let w = &out[from + k * 6000 + 200..from + k * 6000 + 2800];
            if peak(w) < 0.02 { 0.0 } else { (rawdawg_dsp::analysis::dominant_frequency(w, 48_000.0) * 10.0).round() / 10.0 }
        })
        .collect()
}

#[test]
fn a_seek_or_a_mode_change_while_playing_ends_the_patterns_latched_presses_and_keeps_live_ones() {
    // review 6426295402: Latch on, a pattern note C4 from tick 0 for a 1/16 (its key up at 6000),
    // and D4 held live from frame 100 on the same MIDI channel. At 30 000, playing: a seek to
    // the bar's second half (no notes there), or a switch to Song at a position with no clip:
    // C4's latched press goes with its pattern's position, D4 plays on: every step after is D4
    let arp = ArpSettings { latch: true, ..on_with(Mode::Up) };
    for how in ["seek", "mode"] {
        let mut p = project(arp, &[(0, 240, 60)]);
        if how == "mode" {
            p = song(p);
            p.clips[0].start_tick = Tick(8 * 3840);
            p.tempo.truncate(1);
            rawdawg_project::validate(&p).unwrap();
        }
        let ch = p.channels[0].id;
        let mut rig = Rig::new(&p);
        let mut live = rig.handle.take_live_input().expect("live input");
        let dev = EventSource::MidiDevice(0);
        rig.send(EngineCommand::Play);
        assert!(live.send_event(ch, TimedEvent::note_on(0, dev, 0, 1, 62, 0.8), 100));
        rig.run_to(30_000, 256);
        let before = step_freqs(&rig.left, 6000, 3);
        assert!(before.iter().any(|f| (f - 261.6).abs() < 3.0), "{how}: C4 latched steps before: {before:?}");
        rig.send(if how == "seek" { EngineCommand::SeekTick(1920) } else { EngineCommand::SetMode(TransportMode::Song) });
        rig.run_to(30_000 + 6 * 6000 + 3000, 256);
        // (the first step after is at the new position's next grid line)
        let after = step_freqs(&rig.left, 30_000 + 256, 6);
        assert!(after.iter().any(|f| *f > 0.0), "{how}: D4 plays on: {after:?}");
        assert!(after.iter().all(|f| *f == 0.0 || (f - 293.7).abs() < 3.0), "{how}: only D4 after: {after:?}");
    }
}

#[test]
fn pause_ends_a_latched_pattern_press_whatever_the_commands_owed_before_it() {
    // review 6426295402: stages of 16 events. Latch on, a pattern note C4 for a 1/16, its key
    // up at 6000. In one callback: Pause, 16 parameter writes (the rack's stage full) and
    // cancellations of 64 distinct MIDI sources, each owed. The transport's cancellation still
    // has its place: the latched arpeggio stops, nothing dropped
    let arp = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let p = project(arp, &[(0, 240, 60)]);
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let (mut engine, mut handle) = Engine::new(SR, 8192, &limits);
    let out = compile(&p, 1, 8192, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap();
    drop(engine.install_plan(out.plan));
    let mut left = Vec::new();
    let run = |engine: &mut Engine, left: &mut Vec<f32>, to: usize| {
        while left.len() < to {
            let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
            engine.render_block(&mut l, &mut r);
            left.extend_from_slice(&l);
        }
    };
    handle.send(EngineCommand::Play).unwrap();
    run(&mut engine, &mut left, 20_000);
    assert!(peak(&left[12_000..20_000]) > 0.02, "the latched arpeggio plays");
    handle.send(EngineCommand::Pause).unwrap();
    for k in 0..16 {
        handle.send(EngineCommand::Param { instance: p.channels[0].instrument.id, id: rawdawg_types::ParamId(999_000 + k), value: 0.5 }).unwrap();
    }
    for d in 0..64u16 {
        handle.send(EngineCommand::Panic { source: Some(EventSource::MidiDevice(d)) }).unwrap();
    }
    run(&mut engine, &mut left, 60_000);
    assert_eq!(peak(&left[30_000..60_000]), 0.0, "Pause ended the latched press");
    assert_eq!(engine.status().dropped_events.get(), 0, "nothing dropped");
}

#[test]
fn an_export_ends_the_arpeggio_at_the_ranges_end_at_any_block_size() {
    // review 6426295402: C4 held through the bar, Arp at 1/16, an export of ticks 0 to 239 (the
    // range ends at frame 5975, a grid line at 6000 just past it) with a tail: no step at 6000,
    // and the same samples in blocks of 32, 256 and 1000
    let p = project(on_with(Mode::Up), &[(0, 3840, 60)]);
    let export = |block: usize| render_project(&p, &OfflineOptions { end_tick: Some(Tick(239)), tail_seconds: 0.5, block_frames: block, ..Default::default() }).unwrap().0;
    let renders: Vec<Vec<f32>> = [32, 256, 1000].into_iter().map(export).collect();
    assert!(peak(&renders[0][..3000]) > 0.02, "the first step");
    for (r, block) in renders.iter().zip([32, 256, 1000]) {
        // (the first step's release still decays there; a step would sound at full level)
        assert!(peak(&r[6000..]) < 0.02, "blocks of {block}: no step in the tail: {}", peak(&r[6000..]));
        assert!(r == &renders[0], "blocks of {block}: the same export");
    }
}

#[test]
fn a_seek_in_a_full_block_leaves_the_new_positions_notes_alone() {
    // the adversarial pass on review 6426295402: stages of 16 events, two racks. Rack 2's synth,
    // Latch on, plays C4 for a 1/16 from tick 0 (latched) and E4 held from the bar's second half
    // (tick 1920) to its end. While playing, one block takes a seek to tick 1920 and 16
    // parameter writes for rack 1 (its stage full): the transport's cancellation is staged on
    // every rack in that block, before E4's attack on rack 2, never a block after it: E4
    // arpeggiates on, alone
    let arp = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let mut p = project(arp, &[(0, 240, 60), (1920, 1920, 64)]);
    let mut second = p.channels[0].clone();
    second.id = rawdawg_types::ChannelId::new();
    second.instrument.id = InstanceId::new();
    second.name = "Second".into();
    p.channels.push(second);
    p.patterns[0].lanes[0].channel_id = p.channels[1].id;
    rawdawg_project::validate(&p).unwrap();
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let (mut engine, mut handle) = Engine::new(SR, 8192, &limits);
    let out = compile(&p, 1, 8192, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap();
    drop(engine.install_plan(out.plan));
    let mut left = Vec::new();
    let run = |engine: &mut Engine, left: &mut Vec<f32>, to: usize| {
        while left.len() < to {
            let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
            engine.render_block(&mut l, &mut r);
            left.extend_from_slice(&l);
        }
    };
    handle.send(EngineCommand::Play).unwrap();
    run(&mut engine, &mut left, 20_224);
    handle.send(EngineCommand::SeekTick(1920)).unwrap();
    for k in 0..16 {
        handle.send(EngineCommand::Param { instance: p.channels[0].instrument.id, id: rawdawg_types::ParamId(999_000 + k), value: 0.5 }).unwrap();
    }
    run(&mut engine, &mut left, 20_224 + 5 * 6000 + 3000);
    let after = step_freqs(&left, 20_224, 5);
    assert!(after.iter().all(|f| (f - 329.6).abs() < 3.0), "E4 steps on, alone: {after:?}");
    assert_eq!(engine.status().dropped_events.get(), 0);
}
