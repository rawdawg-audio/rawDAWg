//! CORE-09 (ADR 0018), T-ARP A18: a hosted instrument behind a channel's arpeggiator. rawDAWg
//! hosting its own exported synth (CLAP and VST3) renders the arpeggio as the native synth does,
//! also when a device is cancelled mid-arpeggio (a plugin cannot be told one source's
//! all-notes-off: the stage ends that source's notes with note-offs) and when the arpeggiator
//! is switched off; nothing is left hanging.

use rawdawg_audio_engine::arp::{Arp, StepClock};
use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, TransportView};
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_plugin_host::clap::{ClapInstance, ModuleCache};
use rawdawg_plugin_host::vst3::{Vst3Instance, Vst3ModuleCache, describe_vst3_module};
use rawdawg_transport::TempoMap;
use rawdawg_types::ParamId;
use rawdawg_types::arp::{ArpSettings, Mode, P_ON, Rate};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use rawdawg_types::units::{SampleRate, UsPerQuarter};
use std::path::PathBuf;

#[global_allocator]
static GLOBAL: rawdawg_rt::alloc_guard::GuardAllocator = rawdawg_rt::alloc_guard::GuardAllocator;

const SR: f64 = 48_000.0;
const BLOCK: usize = 256;
const BLOCKS: usize = 240;

fn built_module(package: &str, stem: &str) -> PathBuf {
    let status = std::process::Command::new(env!("CARGO")).args(["build", "-q", "-p", package]).status().expect("cargo build");
    assert!(status.success());
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    let name = if cfg!(target_os = "windows") { format!("{stem}.dll") } else { format!("lib{stem}.so") };
    let p = dir.join(name);
    assert!(p.is_file(), "{}", p.display());
    p
}

/// The exported VST3 module laid out as a bundle, built once per process.
fn vst3_bundle() -> PathBuf {
    static BUNDLE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUNDLE
        .get_or_init(|| {
            let module = built_module("rawdawg-plugin-vst3", "rawdawg_vst3");
            let base = std::env::temp_dir().join(format!("rawdawg-arp-vst3-{}", std::process::id()));
            let arch = if cfg!(target_os = "windows") { "x86_64-win" } else { "x86_64-linux" };
            let dir = base.join("rawDAWg.vst3").join("Contents").join(arch);
            std::fs::create_dir_all(&dir).unwrap();
            let target = dir.join(if cfg!(target_os = "windows") { "rawDAWg.vst3" } else { "rawDAWg.so" });
            let tmp = dir.join("partial.tmp");
            std::fs::copy(&module, &tmp).unwrap();
            std::fs::rename(&tmp, &target).unwrap();
            base.join("rawDAWg.vst3")
        })
        .clone()
}

fn spec() -> PrepareSpec {
    PrepareSpec::new(SR, BLOCK, BusLayout::Stereo)
}

fn native() -> Box<dyn Processor> {
    let mut p = rawdawg_plugin_api::exported_plugins().into_iter().find(|p| p.clap_id == "rawdawg.synth").expect("exported synth").make().unwrap();
    p.prepare(&spec()).unwrap();
    p
}

/// Two devices on two MIDI channels play a chord with the pedal; device A is cancelled (its
/// note-offs, then its all-notes-off, as the MIDI route ends a device) while one of the
/// arpeggio's notes of its keys still sounds; the arpeggiator is switched off later, then B lets
/// go. (block, event) pairs, and the parameter changes.
/// Events by block: (block, event).
type Timeline = Vec<(usize, TimedEvent)>;

/// A latched chord of two devices on MIDI channels 1 and 2 whose keys have come up, then a panic
/// (every source's all-notes-off, sent on MIDI channel 0 as the engine's is) while one of the
/// arpeggio's notes sounds: a hosted VST3 plugin takes no all-notes-off and a CLAP plugin takes
/// it on channel 0 only, so the stage's note-offs are what end that note there.
fn panic_scenario() -> (Timeline, Timeline) {
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let at = |block: usize, frame: u32, source: EventSource, channel: u8, kind: EventKind| (block, TimedEvent::new(frame, source, channel, kind));
    let input = vec![
        at(0, 3, a, 1, EventKind::NoteOn { note_id: 1, pitch: 57, velocity: 0.8 }),
        at(0, 9, b, 2, EventKind::NoteOn { note_id: 1, pitch: 64, velocity: 0.9 }),
        at(10, 0, a, 1, EventKind::NoteOff { note_id: 1, pitch: 57 }),
        at(10, 0, b, 2, EventKind::NoteOff { note_id: 1, pitch: 64 }),
        // the step at 18 000 sounds; the panic comes 6 frames into it
        at(70, 86, EventSource::Transport, 0, EventKind::AllNotesOff { source: None }),
    ];
    (input, Vec::new())
}

/// Review 6316106932: a written-out C4 (Arpeggiate, index 1) starts while the arpeggio's own C4
/// (the first note it generates, id 1) sounds and lasts past that note's gate; with `panic`, a
/// panic in a later block, before the written note's end. A plugin must tell the two apart, and
/// the written note must end at the panic: the panic is the channel's alone (review
/// 6355865288), so the schedule's own release comes at the note's end as without one, and the
/// note stage, which keeps the written note's key, sends its release at the panic (the
/// schedule's, later, reaches nothing).
fn written_scenario(panic: bool) -> (Timeline, Timeline) {
    let written = rawdawg_types::events::WRITTEN_NOTE_ID | 1;
    let t = EventSource::Transport;
    let at = |block: usize, frame: u32, kind: EventKind| (block, TimedEvent::new(frame, t, 0, kind));
    let mut input = vec![
        at(0, 0, EventKind::NoteOn { note_id: 7, pitch: 60, velocity: 0.8 }),
        // tick 60 = frame 1500; the key comes up at frame 2000; the generated note ends at 3000
        at(5, 220, EventKind::NoteOn { note_id: written, pitch: 60, velocity: 0.7 }),
        at(7, 208, EventKind::NoteOff { note_id: 7, pitch: 60 }),
    ];
    if panic {
        input.push(at(40, 30, EventKind::AllNotesOff { source: None }));
    }
    input.push(at(46, 224, EventKind::NoteOff { note_id: written, pitch: 60 }));
    (input, Vec::new())
}

/// Review 6318754212 (2): the arpeggio's first note (a key at frame 0, up at once) sounds when a
/// later block brings 4096 writes of the instrument's parameter `id` (its own value `value`, so
/// the sound is unchanged) before the note's gate ends 16 frames into it: the stage passes the
/// writes and the release it owes, 4097 events, and the plugin must take the release.
fn saturated_scenario(id: ParamId, value: f32) -> (Timeline, Timeline) {
    let a = EventSource::MidiDevice(0);
    let mut input = vec![
        (0, TimedEvent::new(0, a, 0, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })),
        (1, TimedEvent::new(0, a, 0, EventKind::NoteOff { note_id: 1, pitch: 60 })),
    ];
    // the gate (0.6 of a sixteenth, 3600 frames) ends 16 frames into block 14
    input.extend((0..4096).map(|_| (14, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id, value }))));
    (input, Vec::new())
}

/// Review 6318754212 (3): the arpeggiator off, a written note on MIDI channel 1 under that
/// channel's sustain pedal, then a panic (on channel 0, as the engine's), the schedule's own
/// release of the note only at its end, much later. The note stage's release at the panic is
/// held by the pedal: the panic must lift it.
fn pedal_panic_scenario() -> (Timeline, Timeline) {
    let written = rawdawg_types::events::WRITTEN_NOTE_ID | 5;
    let t = EventSource::Transport;
    let input = vec![
        (0, TimedEvent::new(0, t, 1, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::new(10, t, 1, EventKind::NoteOn { note_id: written, pitch: 64, velocity: 0.8 })),
        (20, TimedEvent::new(0, t, 0, EventKind::AllNotesOff { source: None })),
        (200, TimedEvent::new(0, t, 1, EventKind::NoteOff { note_id: written, pitch: 64 })),
    ];
    (input, Vec::new())
}

/// Review 6355865288 (2): the arpeggiator off, devices A and B hold C4 and E4 on MIDI channel 0;
/// A sends CC 123 (All Notes Off), which is A's alone: C4 ends, and E4 plays on to B's key-up.
fn device_all_notes_off_scenario() -> (Timeline, Timeline) {
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let input = vec![
        (0, TimedEvent::new(3, a, 0, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })),
        (0, TimedEvent::new(9, b, 0, EventKind::NoteOn { note_id: 1, pitch: 64, velocity: 0.8 })),
        (10, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 })),
        (150, TimedEvent::new(0, b, 0, EventKind::NoteOff { note_id: 1, pitch: 64 })),
        // A's key-up after its CC 123 finds no key: dropped
        (160, TimedEvent::new(0, a, 0, EventKind::NoteOff { note_id: 1, pitch: 60 })),
    ];
    (input, Vec::new())
}

/// Review 6359260330 (1): the arpeggiator off, a mono patch (Voice Mode "Mono"); device A presses
/// `first`, then `second`, on MIDI channel 0 (with its pedal down, or not), then sends CC 123
/// while both are down; its key-ups come later. The native synth takes the CC 123 as their
/// release together: with the pedal, the second (sounding) is held; without, it ends. A plugin
/// gets a note-off for each, oldest press first, which leaves it where the release of both does.
fn mono_all_notes_off_scenario(pedal: bool, first: u8, second: u8) -> (Timeline, Timeline) {
    let a = EventSource::MidiDevice(0);
    let mut input = vec![
        (0, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(rawdawg_synthesizer::params::VOICE_MODE), value: 0.5 })),
        (1, TimedEvent::new(0, a, 0, EventKind::NoteOn { note_id: 1, pitch: first, velocity: 0.8 })),
        (3, TimedEvent::new(0, a, 0, EventKind::NoteOn { note_id: 2, pitch: second, velocity: 0.8 })),
        (10, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 })),
        (40, TimedEvent::new(0, a, 0, EventKind::NoteOff { note_id: 1, pitch: first })),
        (40, TimedEvent::new(0, a, 0, EventKind::NoteOff { note_id: 2, pitch: second })),
        // back to Poly for the scenarios after it (a reset keeps a plugin's parameters)
        (200, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(rawdawg_synthesizer::params::VOICE_MODE), value: 0.0 })),
    ];
    if pedal {
        input.insert(1, (0, TimedEvent::new(5, a, 0, EventKind::Control { cc: 64, value: 1.0 })));
        input.push((100, TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 0.0 })));
    }
    (input, Vec::new())
}

/// Review 6322210675 (1): the arpeggiator off, a live key held on MIDI channel 1, then a panic
/// (on channel 0, as the engine's) with no note-off of its own for that key: the panic must
/// end it on every channel.
fn live_panic_scenario() -> (Timeline, Timeline) {
    let a = EventSource::MidiDevice(0);
    let input = vec![
        (0, TimedEvent::new(10, a, 1, EventKind::NoteOn { note_id: 1, pitch: 64, velocity: 0.8 })),
        (20, TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })),
    ];
    (input, Vec::new())
}

/// Reviews 6324340546 (2), 6324898078: the arpeggiator off, 129 keys held over three devices (the
/// stage records 128 presses: the 129th is refused, never sent), then switched on, then every key
/// up: nothing the instrument got outlives the switch or misses its release.
fn untracked_scenario() -> (Timeline, Timeline) {
    let sources = [EventSource::MidiDevice(0), EventSource::MidiDevice(1), EventSource::MidiDevice(2)];
    let n = 129usize;
    // the 129th on a key of its own (C7), which the arpeggio of the others never plays
    let pitch = |i: usize| if i == n - 1 { 96 } else { 30 + (i / 3) as u8 };
    let mut input: Vec<(usize, TimedEvent)> =
        (0..n).map(|i| (0, TimedEvent::new(i as u32, sources[i % 3], 0, EventKind::NoteOn { note_id: i as u32 + 1, pitch: pitch(i), velocity: 0.3 }))).collect();
    input.extend((0..n).map(|i| (40, TimedEvent::new(i as u32, sources[i % 3], 0, EventKind::NoteOff { note_id: i as u32 + 1, pitch: pitch(i) }))));
    let params = vec![(10, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(P_ON), value: 1.0 }))];
    (input, params)
}

/// Review 6324898078 (1): device A fills the 128 presses while off; device B's first C4 (id 1) is
/// refused; A's keys come up; B plays C4 again (id 2) and the arpeggiator is switched on. The
/// arpeggio's C4 (B's source, the stage's id 1) is the only C4 of that id, through its gate; B's
/// keys come up later.
fn same_key_scenario() -> (Timeline, Timeline) {
    let (a, b) = (EventSource::MidiDevice(3), EventSource::MidiDevice(4));
    let mut input: Vec<(usize, TimedEvent)> = (0..128u32).map(|k| (0, TimedEvent::new(0, a, 0, EventKind::NoteOn { note_id: k + 1, pitch: k as u8, velocity: 0.2 }))).collect();
    input.push((0, TimedEvent::new(10, b, 0, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })));
    input.extend((0..128u32).map(|k| (1, TimedEvent::new(0, a, 0, EventKind::NoteOff { note_id: k + 1, pitch: k as u8 }))));
    input.push((2, TimedEvent::new(0, b, 0, EventKind::NoteOn { note_id: 2, pitch: 60, velocity: 0.8 })));
    input.push((80, TimedEvent::new(0, b, 0, EventKind::NoteOff { note_id: 2, pitch: 60 })));
    input.push((120, TimedEvent::new(0, b, 0, EventKind::NoteOff { note_id: 1, pitch: 60 })));
    let params = vec![(4, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(P_ON), value: 1.0 }))];
    (input, params)
}

/// Review 6325258161 (1): the arpeggiator off, C4 held, then its sender's CC 123 on its MIDI
/// channel (pedal up), then the key comes up much later: C4 ends at the CC 123.
fn all_notes_off_scenario() -> (Timeline, Timeline) {
    let a = EventSource::MidiDevice(0);
    let input = vec![
        (0, TimedEvent::new(0, a, 0, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })),
        (10, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 })),
        (150, TimedEvent::new(0, a, 0, EventKind::NoteOff { note_id: 1, pitch: 60 })),
    ];
    (input, Vec::new())
}

/// The arpeggiator off, a device holding three keys on MIDI channel 1 is cancelled (its
/// all-notes-off alone, no note-offs: a device unplugged mid-chord); a hosted plugin takes no
/// one source's all-notes-off, so the note stage's own releases must end the keys (N2).
fn cancel_scenario() -> (Timeline, Timeline) {
    let a = EventSource::MidiDevice(0);
    let mut input: Vec<(usize, TimedEvent)> =
        [60u8, 64, 67].iter().enumerate().map(|(i, &p)| (0, TimedEvent::new(0, a, 1, EventKind::NoteOn { note_id: i as u32 + 1, pitch: p, velocity: 0.6 }))).collect();
    input.push((20, TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) })));
    (input, Vec::new())
}

/// Review 6337249090 (1): the arpeggiator off, a device presses the sustain pedal on MIDI
/// channel 1, plays C4 and releases it (the pedal holds it), then is cancelled with the pedal
/// still down: its all-notes-off alone, which a hosted CLAP or VST3 plugin does not take. The
/// note stage lifts the pedal it passed down, so C4 ends with no later event.
fn sustained_cancel_scenario() -> (Timeline, Timeline) {
    let a = EventSource::MidiDevice(0);
    let input = vec![
        (0, TimedEvent::new(0, a, 1, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::new(10, a, 1, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })),
        (2, TimedEvent::new(0, a, 1, EventKind::NoteOff { note_id: 1, pitch: 60 })),
        (20, TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) })),
    ];
    (input, Vec::new())
}

/// Review 6346498604 (1): the arpeggiator off, device 2 holds the sustain pedal on MIDI channel 1;
/// at one frame device 2 is cancelled and device 1 (a lower source) presses the pedal. The
/// cancellation's lift must reach the instrument before device 1's press, so a C4 device 1
/// plays and releases after sustains until device 1 lifts the pedal.
fn pedal_handover_scenario() -> (Timeline, Timeline) {
    let (d1, d2) = (EventSource::MidiDevice(1), EventSource::MidiDevice(2));
    let input = vec![
        (0, TimedEvent::new(0, d2, 1, EventKind::Control { cc: 64, value: 1.0 })),
        (5, TimedEvent::new(0, d2, 0, EventKind::AllNotesOff { source: Some(d2) })),
        (5, TimedEvent::new(0, d1, 1, EventKind::Control { cc: 64, value: 1.0 })),
        (6, TimedEvent::new(0, d1, 1, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })),
        (8, TimedEvent::new(0, d1, 1, EventKind::NoteOff { note_id: 1, pitch: 60 })),
        (60, TimedEvent::new(0, d1, 1, EventKind::Control { cc: 64, value: 0.0 })),
    ];
    (input, Vec::new())
}

fn scenario() -> (Timeline, Timeline) {
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let at = |block: usize, frame: u32, source: EventSource, channel: u8, kind: EventKind| (block, TimedEvent::new(frame, source, channel, kind));
    let input = vec![
        at(0, 3, a, 0, EventKind::NoteOn { note_id: 1, pitch: 57, velocity: 0.8 }),
        at(0, 3, a, 0, EventKind::NoteOn { note_id: 2, pitch: 60, velocity: 0.7 }),
        at(0, 9, b, 1, EventKind::NoteOn { note_id: 1, pitch: 64, velocity: 0.9 }),
        at(5, 0, a, 0, EventKind::Control { cc: 64, value: 1.0 }),
        // a sixteenth is 6000 frames: the step at 18 000 plays A's key an octave up (Up-down over
        // two octaves: 57 60 64 69 …); A ends 6 frames into it (block 70 starts at 17 920)
        at(70, 86, a, 0, EventKind::NoteOff { note_id: 1, pitch: 57 }),
        at(70, 86, a, 0, EventKind::NoteOff { note_id: 2, pitch: 60 }),
        at(70, 86, a, 0, EventKind::Control { cc: 64, value: 0.0 }),
        at(70, 87, a, 0, EventKind::AllNotesOff { source: Some(a) }),
        at(185, 0, b, 1, EventKind::NoteOff { note_id: 1, pitch: 64 }),
    ];
    let params = vec![(170, TimedEvent::new(10, EventSource::Transport, 0, EventKind::Param { id: ParamId(P_ON), value: 0.0 }))];
    (input, params)
}

/// The scenario through an arpeggiator stage into `p`; returns left then right, and the notes
/// the stage sent (note-ons, note-offs).
fn render(p: &mut dyn Processor, arpeggiated: bool) -> (Vec<f32>, usize, usize) {
    render_scenario(p, arpeggiated, false, scenario())
}

fn render_scenario(p: &mut dyn Processor, arpeggiated: bool, latch: bool, (input, params): (Timeline, Timeline)) -> (Vec<f32>, usize, usize) {
    let settings = ArpSettings { on: arpeggiated, mode: Mode::UpDown, rate: Rate::Sixteenth, octaves: 2, gate: 0.6, latch };
    let mut arp = Arp::new(settings);
    arp.prepare_for(4096, BLOCK, SR);
    // what the instrument takes, as the engine tells the stage: the native synth a sender's All
    // Notes Off, a hosted plugin a note-off for each of its notes (review 6359260330)
    arp.set_sender_all_notes_off(p.takes_sender_all_notes_off());
    let tempo = TempoMap::constant(UsPerQuarter(500_000));
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let (mut out_l, mut out_r) = (Vec::new(), Vec::new());
    let (mut ons, mut offs) = (0, 0);
    for block in 0..BLOCKS {
        let evs: Vec<TimedEvent> = input.iter().filter(|(b, _)| *b == block).map(|(_, e)| *e).collect();
        let ps: Vec<TimedEvent> = params.iter().filter(|(b, _)| *b == block).map(|(_, e)| *e).collect();
        let clock = StepClock::stopped(BLOCK as u32, 0, &tempo, SampleRate(48_000));
        let events = arp.run(&evs, &ps, &clock).to_vec();
        ons += events.iter().filter(|e| e.kind.is_note_on()).count();
        offs += events.iter().filter(|e| matches!(e.kind, EventKind::NoteOff { .. })).count();
        l.fill(0.0);
        r.fill(0.0);
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events: &events, transport: &transport };
        p.process(&mut ctx);
        out_l.extend_from_slice(&l);
        out_r.extend_from_slice(&r);
    }
    out_l.extend(out_r);
    (out_l, ons, offs)
}

fn max_diff(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max)
}

fn check(format: &str, hosted: &mut dyn Processor) {
    let (reference, ons, offs) = render(native().as_mut(), true);
    assert!(ons >= 7, "the arpeggio plays: {ons} notes");
    let (plain, _, _) = render(native().as_mut(), false);
    assert!(max_diff(&reference, &plain) > 0.02, "arpeggiated differs from the chord");
    let (got, _, _) = render(hosted, true);
    let n = got.len() / 2;
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: nothing hangs");
    let d = max_diff(&got, &reference);
    assert!(d < 1e-5, "{format}: the hosted synth plays the arpeggio as the native one (max diff {d})");
    assert_eq!(ons, offs, "every note the stage starts, it ends");
    // a panic stops a latched arpeggio in the plugin too
    hosted.reset();
    let (got, ons, offs) = render_scenario(hosted, true, true, panic_scenario());
    assert!(ons >= 3, "{format}: the latched arpeggio played: {ons}");
    assert_eq!(ons, offs, "{format}: the panic ends the note sounding with a note-off");
    let n = got.len() / 2;
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: nothing hangs after the panic");
    let (reference, _, _) = render_scenario(native().as_mut(), true, true, panic_scenario());
    let d = max_diff(&got, &reference);
    assert!(d < 1e-5, "{format}: after the panic as the native synth (max diff {d})");
    // a written-out note and a generated one on the same key sound side by side, and a panic
    // releases the written one too
    for panic in [false, true] {
        hosted.reset();
        let (got, _, _) = render_scenario(hosted, true, false, written_scenario(panic));
        let (reference, _, _) = render_scenario(native().as_mut(), true, false, written_scenario(panic));
        let d = max_diff(&got, &reference);
        assert!(d < 1e-5, "{format}, panic {panic}: the written note plays as in the native synth (max diff {d})");
        let n = got.len() / 2;
        assert!(got[40 * BLOCK..44 * BLOCK].iter().any(|s| s.abs() > 0.01) || panic, "{format}: the written note still sounds after the generated one ended");
        assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}, panic {panic}: nothing hangs");
    }
    // a block of 4096 parameter writes and the release the stage owes: the plugin takes the
    // release, and the note ends as in the native synth
    let d = hosted.descriptors().iter().find(|d| !d.flags.hidden && !d.flags.is_bypass).expect("a parameter");
    let (id, value) = (d.id, hosted.param(d.id).expect("its value"));
    hosted.reset();
    let (got, ons, offs) = render_scenario(hosted, true, false, saturated_scenario(id, value));
    assert_eq!((ons, offs), (1, 1), "{format}: one note, and its release in the saturated block");
    let n = got.len() / 2;
    assert!(got[16 * BLOCK..18 * BLOCK].iter().any(|s| s.abs() > 1e-4), "{format}: the note's release tail");
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: the release in the saturated block reached the plugin");
    let (reference, _, _) = render_scenario(native().as_mut(), true, false, saturated_scenario(id, value));
    let d = max_diff(&got, &reference);
    assert!(d < 1e-5, "{format}: the saturated block as in the native synth (max diff {d})");
    // a pedal held on MIDI channel 1 when a panic comes: the panic lifts it
    hosted.reset();
    let (got, _, _) = render_scenario(hosted, false, false, pedal_panic_scenario());
    let n = got.len() / 2;
    assert!(got[10 * BLOCK..20 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: the written note sounds");
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: the panic lifted the pedal that held the note");
    let (reference, _, _) = render_scenario(native().as_mut(), false, false, pedal_panic_scenario());
    assert!(reference[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "the native synth falls silent too");
    // a live key held on MIDI channel 1 has no note-off of its own at a panic: the panic ends it
    hosted.reset();
    let (got, _, _) = render_scenario(hosted, false, false, live_panic_scenario());
    let n = got.len() / 2;
    assert!(got[10 * BLOCK..20 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: the live key sounds");
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: the panic ended the live key on channel 1");
    // a device cancelled at the frame another presses the pedal: the press holds the next note
    // (a VST3 plugin gets no pedal: there the note ends at its key-up)
    hosted.reset();
    let (got, _, _) = render_scenario(hosted, false, false, pedal_handover_scenario());
    let n = got.len() / 2;
    if format != "VST3" {
        assert!(got[30 * BLOCK..50 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: device 1's pedal holds C4 after its key-up");
    }
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: C4 ends when device 1 lifts");
    let (reference, _, _) = render_scenario(native().as_mut(), false, false, pedal_handover_scenario());
    assert!(reference[30 * BLOCK..50 * BLOCK].iter().any(|s| s.abs() > 0.01), "the native synth holds it too");
    // a device cancelled with its pedal down over a released note: the pedal lifts, the note ends
    hosted.reset();
    let (got, _, _) = render_scenario(hosted, false, false, sustained_cancel_scenario());
    let n = got.len() / 2;
    assert!(got[10 * BLOCK..20 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: the pedal holds C4");
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: the cancellation lifted the pedal and C4 ended");
    // a device cancelled while its keys are held: each ends with the note stage's own release
    hosted.reset();
    let (got, _, _) = render_scenario(hosted, false, false, cancel_scenario());
    let n = got.len() / 2;
    assert!(got[5 * BLOCK..20 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: the keys sound");
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: the cancelled device's keys ended");
    // a 129th key passed on untracked while off sounds on after the switch to On, until its own
    // key-up, which reaches the plugin
    hosted.reset();
    let (got, _, _) = render_scenario(hosted, false, false, untracked_scenario());
    let n = got.len() / 2;
    assert!(got[20 * BLOCK..40 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: sounding after the switch");
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: the untracked key ended at its key-up");
    let (reference, _, _) = render_scenario(native().as_mut(), false, false, untracked_scenario());
    assert!(reference[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "the native synth falls silent too");
    // CC 123 ends a direct note in a plugin that takes no controller too, at the CC 123
    hosted.reset();
    let (got, _, _) = render_scenario(hosted, false, false, all_notes_off_scenario());
    assert!(got[2 * BLOCK..10 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: C4 sounds");
    assert!(got[100 * BLOCK..150 * BLOCK].iter().all(|s| s.abs() < 1e-6), "{format}: C4 ended at the CC 123, before its key-up");
    // one device's CC 123 ends its notes only, not another device's on the same MIDI channel
    hosted.reset();
    let (got, _, _) = render_scenario(hosted, false, false, device_all_notes_off_scenario());
    let (reference, _, _) = render_scenario(native().as_mut(), false, false, device_all_notes_off_scenario());
    let d = max_diff(&got, &reference);
    assert!(d < 1e-5, "{format}: one device's CC 123 as in the native synth (max diff {d})");
    assert!(got[100 * BLOCK..150 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: device B's E4 sounds on after A's CC 123, to its own key-up");
    let n = got.len() / 2;
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: E4 ended at B's key-up");
    let only_b: Timeline = device_all_notes_off_scenario().0.into_iter().filter(|(_, e)| e.source != EventSource::MidiDevice(0)).collect();
    let (only_b, _, _) = render_scenario(native().as_mut(), false, false, (only_b, Vec::new()));
    let d = max_diff(&got[100 * BLOCK..150 * BLOCK], &only_b[100 * BLOCK..150 * BLOCK]);
    assert!(d < 1e-5, "{format}: after C4's release, E4 alone, as if A had not played (max diff {d})");
    // a sender's CC 123 over two keys of a mono patch: the native synth releases them together,
    // the plugin gets them one by one, oldest first, and plays as the native synth (a VST3 plugin
    // takes no pedal: the pedal's case is for the others)
    assert!(native().takes_sender_all_notes_off() && !hosted.takes_sender_all_notes_off(), "{format}: the native synth takes CC 123, the plugin does not");
    for (pedal, first, second) in [(false, 60, 64), (false, 64, 60), (true, 60, 64), (true, 64, 60)] {
        if pedal && format == "VST3" {
            continue;
        }
        let what = format!("{format}, pedal {pedal}, {first} then {second}");
        let scenario = || mono_all_notes_off_scenario(pedal, first, second);
        hosted.reset();
        let (got, _, _) = render_scenario(hosted, false, false, scenario());
        let (reference, _, _) = render_scenario(native().as_mut(), false, false, scenario());
        assert!(reference[5 * BLOCK..10 * BLOCK].iter().any(|s| s.abs() > 0.01), "{what}: the second key sounds before the CC 123");
        if pedal {
            assert!(reference[20 * BLOCK..90 * BLOCK].iter().any(|s| s.abs() > 0.01), "{what}: the pedal holds it after the CC 123");
        }
        let d = max_diff(&got, &reference);
        assert!(d < 1e-5, "{what}: a sender's CC 123 on a mono patch as in the native synth (max diff {d})");
        let n = got.len() / 2;
        assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{what}: nothing hangs");
    }
    // a key refused while the presses were full, played again and switched over: the arpeggio's
    // note of that key plays through its gate as in the native synth, and nothing hangs
    hosted.reset();
    let (got, _, _) = render_scenario(hosted, false, false, same_key_scenario());
    let (reference, _, _) = render_scenario(native().as_mut(), false, false, same_key_scenario());
    let d = max_diff(&got, &reference);
    assert!(d < 1e-5, "{format}: the switch over a refused key plays as in the native synth (max diff {d})");
    assert!(got[10 * BLOCK..70 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: the arpeggio sounds");
    let n = got.len() / 2;
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: nothing hangs");
}

#[test]
fn clap_a_hosted_instrument_plays_the_arpeggio_as_the_native_one() {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    check("CLAP", &mut rt);
}

#[test]
fn vst3_a_hosted_instrument_plays_the_arpeggio_as_the_native_one() {
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    // SAFETY: the module was described above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    check("VST3", &mut rt);
}

#[test]
fn clap_a_panic_in_a_full_block_ends_every_note_and_allocates_nothing() {
    // reviews 6322210675 (2), 6346498604 (2): through the channel's note stage, a pedal down on
    // MIDI channel 1 with a key released under it, then a full block of parameter writes and a
    // panic: the stage's own release and pedal lift end the note (the adapter adds nothing for
    // the panic), and neither the stage nor the adapter allocates on the audio thread
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    let d = rt.descriptors().iter().find(|d| !d.flags.hidden && !d.flags.is_bypass).expect("a parameter");
    let (id, value) = (d.id, rt.param(d.id).expect("its value"));
    let a = EventSource::MidiDevice(0);
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let mut stage = Arp::new(ArpSettings::default());
    stage.prepare_for(4096, BLOCK, SR);
    let tempo = TempoMap::constant(UsPerQuarter(500_000));
    let mut run = |rt: &mut dyn Processor, input: &[TimedEvent]| {
        l.fill(0.0);
        r.fill(0.0);
        let clock = StepClock::stopped(BLOCK as u32, 0, &tempo, SampleRate(48_000));
        let ((), allocs) = rawdawg_rt::alloc_guard::measure_rt(|| {
            let events = stage.run(input, &[], &clock);
            let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
            let mut ctx = ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events, transport: &transport };
            rt.process(&mut ctx);
        });
        (allocs, l.iter().fold(0.0f32, |m, s| m.max(s.abs())))
    };
    let held = [
        TimedEvent::new(0, a, 1, EventKind::Control { cc: 64, value: 1.0 }),
        TimedEvent::new(5, a, 1, EventKind::NoteOn { note_id: 1, pitch: 64, velocity: 0.8 }),
        TimedEvent::new(9, a, 1, EventKind::NoteOff { note_id: 1, pitch: 64 }),
    ];
    run(&mut rt, &held);
    for _ in 0..10 {
        run(&mut rt, &[]);
    }
    // a channel's event stage takes 4096 events a block
    let mut full: Vec<TimedEvent> = (0..4095).map(|_| TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id, value })).collect();
    full.push(TimedEvent::new(1, EventSource::Transport, 0, EventKind::AllNotesOff { source: None }));
    let (allocs, before) = run(&mut rt, &full);
    assert!(before > 0.01, "the pedal held the note until the panic");
    assert_eq!(allocs, 0, "nothing allocated on the audio thread");
    let mut tail = 0.0f32;
    for _ in 0..60 {
        tail = run(&mut rt, &[]).1;
    }
    assert!(tail < 1e-6, "the panic lifted the pedal and ended the note");
    // reviews 6323958831 (1), 6324340546 (1): pedals down and notes on all 16 channels, then a
    // panic at the start of a block (the stage's 16 releases and 16 lifts), a full block of
    // writes and a new key: the key reaches the plugin and sounds; its release ends it
    let mut setup: Vec<TimedEvent> = (0..16u8).map(|ch| TimedEvent::new(0, a, ch, EventKind::Control { cc: 64, value: 1.0 })).collect();
    setup.extend((0..16u8).map(|ch| TimedEvent::new(1, a, ch, EventKind::NoteOn { note_id: 10 + u32::from(ch), pitch: 48 + ch, velocity: 0.5 })));
    run(&mut rt, &setup);
    let mut after: Vec<TimedEvent> = vec![TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })];
    after.extend((0..4094).map(|_| TimedEvent::new(1, EventSource::Transport, 0, EventKind::Param { id, value })));
    after.push(TimedEvent::new(2, a, 0, EventKind::NoteOn { note_id: 99, pitch: 72, velocity: 0.8 }));
    let (allocs, _) = run(&mut rt, &after);
    assert_eq!(allocs, 0, "nothing allocated on the audio thread");
    // (past the release of the notes the panic ended)
    for _ in 0..60 {
        run(&mut rt, &[]);
    }
    let mut sounding = 0.0f32;
    for _ in 0..10 {
        sounding = sounding.max(run(&mut rt, &[]).1);
    }
    assert!(sounding > 0.01, "the key after the panic and the writes sounds");
    run(&mut rt, &[TimedEvent::new(0, a, 0, EventKind::NoteOff { note_id: 99, pitch: 72 })]);
    let mut tail = 0.0f32;
    for _ in 0..60 {
        tail = run(&mut rt, &[]).1;
    }
    assert!(tail < 1e-6, "the key after the panic got its release");
}

#[test]
fn vst3_a_panic_in_a_full_block_ends_every_note_and_allocates_nothing() {
    // review 6322210675 (1, 2): VST3 has no all-notes-off: two live keys held, then a block of
    // 4607 pressure events and a panic. The panic ends each key with its own note-off, and the
    // event list never grows on the audio thread
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    // SAFETY: the module was described above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    let a = EventSource::MidiDevice(0);
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let mut run = |rt: &mut dyn Processor, events: &[TimedEvent]| {
        l.fill(0.0);
        r.fill(0.0);
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events, transport: &transport };
        let ((), allocs) = rawdawg_rt::alloc_guard::measure_rt(|| rt.process(&mut ctx));
        (allocs, l.iter().fold(0.0f32, |m, s| m.max(s.abs())))
    };
    run(
        &mut rt,
        &[
            TimedEvent::new(5, a, 1, EventKind::NoteOn { note_id: 1, pitch: 64, velocity: 0.8 }),
            TimedEvent::new(5, a, 1, EventKind::NoteOn { note_id: 2, pitch: 67, velocity: 0.8 }),
        ],
    );
    for _ in 0..10 {
        run(&mut rt, &[]);
    }
    let mut full: Vec<TimedEvent> = (0..rawdawg_plugin_host::vst3::MAX_EVENTS - 1).map(|_| TimedEvent::new(0, a, 1, EventKind::NotePressure { note_id: 1, value: 0.0 })).collect();
    full.push(TimedEvent::new(1, EventSource::Transport, 0, EventKind::AllNotesOff { source: None }));
    let (allocs, before) = run(&mut rt, &full);
    assert!(before > 0.01, "the key sounded until the panic");
    assert_eq!(allocs, 0, "the panic's note-offs fit the event list it was given");
    let mut tail = 0.0f32;
    for _ in 0..60 {
        tail = run(&mut rt, &[]).1;
    }
    assert!(tail < 1e-6, "the panic ended both keys");
    // reviews 6323958831 (1), 6324340546 (1): 512 keys held, then a panic at the start of a
    // block (its 512 note-offs), 4607 pressure events and a new key: the panic's note-offs take
    // none of the room of the key after them, in the adapter or in the plugin, and the key
    // sounds; its release in a later block ends it
    let held: Vec<TimedEvent> =
        (0..512u32).map(|k| TimedEvent::new(0, a, (k / 128) as u8, EventKind::NoteOn { note_id: 100 + k, pitch: (k % 128) as u8, velocity: 0.5 })).collect();
    run(&mut rt, &held);
    let mut after: Vec<TimedEvent> = vec![TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })];
    after.extend((0..rawdawg_plugin_host::vst3::MAX_EVENTS - 1).map(|_| TimedEvent::new(1, a, 5, EventKind::NotePressure { note_id: 7777, value: 0.0 })));
    after.push(TimedEvent::new(2, a, 4, EventKind::NoteOn { note_id: 999, pitch: 72, velocity: 0.8 }));
    let (allocs, _) = run(&mut rt, &after);
    assert_eq!(allocs, 0, "the panic's note-offs and the full allowance fit the event list");
    // (past the release of the notes the panic ended)
    for _ in 0..60 {
        run(&mut rt, &[]);
    }
    let mut sounding = 0.0f32;
    for _ in 0..10 {
        sounding = sounding.max(run(&mut rt, &[]).1);
    }
    assert!(sounding > 0.01, "the key after the panic and the pressure sounds");
    run(&mut rt, &[TimedEvent::new(0, a, 4, EventKind::NoteOff { note_id: 999, pitch: 72 })]);
    let mut tail = 0.0f32;
    for _ in 0..80 {
        tail = run(&mut rt, &[]).1;
    }
    assert!(tail < 1e-6, "the key after the panic got its release");
}

#[test]
fn vst3_an_attack_beyond_what_a_panic_can_end_is_refused() {
    // review 6323692355 (1): 512 live keys held (the adapter keeps a release for each), then a
    // 513th in a later block, then a panic: the 513th is refused rather than sent without a
    // release, and the panic leaves nothing sounding
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    // SAFETY: the module was described above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    let a = EventSource::MidiDevice(0);
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let mut run = |rt: &mut dyn Processor, events: &[TimedEvent]| {
        l.fill(0.0);
        r.fill(0.0);
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events, transport: &transport };
        rt.process(&mut ctx);
        l.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    };
    let held: Vec<TimedEvent> = (0..512u32).map(|k| TimedEvent::new(0, a, (k / 128) as u8, EventKind::NoteOn { note_id: k + 1, pitch: (k % 128) as u8, velocity: 0.8 })).collect();
    run(&mut rt, &held);
    run(&mut rt, &[TimedEvent::new(0, a, 4, EventKind::NoteOn { note_id: 600, pitch: 60, velocity: 0.8 })]);
    let mut sounding = 0.0f32;
    for _ in 0..10 {
        sounding = sounding.max(run(&mut rt, &[]));
    }
    assert!(sounding > 0.01, "the keys sound");
    run(&mut rt, &[TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })]);
    let mut tail = 0.0f32;
    for _ in 0..80 {
        tail = run(&mut rt, &[]);
    }
    assert!(tail < 1e-6, "nothing sounds after the panic: the 513th key was never sent");
    assert!(synth.problem_count() >= 1, "the refused attack is counted");
}

#[test]
fn clap_a_panic_gives_each_attack_one_release_and_later_notes_play() {
    // review 6346498604 (2): a plugin taking CLAP notes only, a direct C4 held, then a panic in a
    // later block: the note stage sends C4's own note-off and the panic, and the adapter adds
    // nothing for the panic, so the plugin gets one release for C4; a D4 played after the panic
    // reaches it and sounds
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    for clap_only in [true, false] {
        // SAFETY: the module passed the description above.
        let loaded = unsafe { cache.load(&library.path) }.expect("load");
        let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
        if clap_only {
            assert!(synth.use_clap_dialect_only());
        } else {
            assert!(synth.use_midi_dialect());
        }
        let mut rt = synth.activate_for_rt(&spec()).expect("activate");
        let mut arp = Arp::new(ArpSettings::default());
        arp.prepare_for(4096, BLOCK, SR);
        let tempo = TempoMap::constant(UsPerQuarter(500_000));
        let transport = TransportView::stopped(SR);
        let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
        let a = EventSource::MidiDevice(0);
        let mut run = |rt: &mut rawdawg_plugin_host::clap::ClapProcessor, arp: &mut Arp, input: &[TimedEvent]| {
            let clock = StepClock::stopped(BLOCK as u32, 0, &tempo, SampleRate(48_000));
            let events = arp.run(input, &[], &clock).to_vec();
            let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
            let mut ctx = ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events: &events, transport: &transport };
            rt.process(&mut ctx);
            (rt.delivered_notes(), l.iter().fold(0.0f32, |m, s| m.max(s.abs())))
        };
        run(&mut rt, &mut arp, &[TimedEvent::new(5, a, 0, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })]);
        for _ in 0..4 {
            run(&mut rt, &mut arp, &[]);
        }
        let (panic, _) = run(&mut rt, &mut arp, &[TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })]);
        // a release reaching C4: its own note-off, or one for any key on its channel
        let ends_c4 = |n: &&(&str, i16, i16, i32)| n.0 == "off" && (n.1 == 0 || n.1 == -1) && (n.2 == 60 || n.2 == -1);
        assert_eq!(panic.iter().filter(ends_c4).count(), 1, "clap only {clap_only}: one release for C4's one attack: {panic:?}");
        for _ in 0..40 {
            run(&mut rt, &mut arp, &[]);
        }
        let (after, _) = run(&mut rt, &mut arp, &[TimedEvent::new(0, a, 0, EventKind::NoteOn { note_id: 2, pitch: 62, velocity: 0.8 })]);
        assert!(after.iter().any(|n| n.0 == "on" && n.2 == 62), "clap only {clap_only}: D4 reaches the plugin: {after:?}");
        let mut heard = 0.0f32;
        for _ in 0..10 {
            heard = heard.max(run(&mut rt, &mut arp, &[]).1);
        }
        assert!(heard > 0.01, "clap only {clap_only}: D4 sounds after the panic");
    }
}

#[test]
fn vst3_a_panic_gives_each_attack_one_release() {
    // review 6337249090 (3): a direct C4 held, then a panic in a later block. The note stage
    // sends C4's own note-off and the panic; the adapter ends what it has sounding at the panic,
    // and C4's note-off after it finds nothing left to end: the plugin gets one release for C4
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    // SAFETY: the module was described above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    let mut arp = Arp::new(ArpSettings::default());
    arp.prepare_for(4096, BLOCK, SR);
    let tempo = TempoMap::constant(UsPerQuarter(500_000));
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let a = EventSource::MidiDevice(0);
    let mut run = |rt: &mut rawdawg_plugin_host::vst3::Vst3Processor, arp: &mut Arp, input: &[TimedEvent]| {
        let clock = StepClock::stopped(BLOCK as u32, 0, &tempo, SampleRate(48_000));
        let events = arp.run(input, &[], &clock).to_vec();
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events: &events, transport: &transport };
        rt.process(&mut ctx);
        rt.delivered_notes()
    };
    let attack = run(&mut rt, &mut arp, &[TimedEvent::new(5, a, 0, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })]);
    assert_eq!(attack.len(), 1, "C4's attack: {attack:?}");
    for _ in 0..4 {
        run(&mut rt, &mut arp, &[]);
    }
    let panic = run(&mut rt, &mut arp, &[TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })]);
    let offs: Vec<_> = panic.iter().filter(|n| n.0 == vst3::Steinberg::Vst::Event_::EventTypes_::kNoteOffEvent as u16 && n.2 == 60).collect();
    assert_eq!(offs.len(), 1, "one release for C4's one attack: {panic:?}");
}

#[test]
fn a_hosted_plugin_takes_everything_an_arpeggiator_can_deliver_in_a_block() {
    // the note stage gives an instrument at most its delivery bound (ADR 0018, "The channel note
    // stage"); the adapters' event lists hold that many (and keep apart the room a panic's
    // expansion takes), and rawDAWg's own plugins take what they send
    let bound = Arp::delivery_bound(rawdawg_types::limits::EngineLimits::DEFAULT.max_scheduled_events_per_block as usize, 8192, 44_100.0);
    assert!(rawdawg_types::limits::MAX_BLOCK_EVENTS >= bound, "rawDAWg's plugins take {} of {bound}", rawdawg_types::limits::MAX_BLOCK_EVENTS);
    assert!(rawdawg_plugin_host::clap::MAX_EVENTS >= bound, "CLAP takes {} of {bound}", rawdawg_plugin_host::clap::MAX_EVENTS);
    assert!(rawdawg_plugin_host::vst3::MAX_EVENTS >= bound, "VST3 takes {} of {bound}", rawdawg_plugin_host::vst3::MAX_EVENTS);
}

/// A random performance for the channel note stage (owner decision 2026-12-14): keys from three
/// devices on four MIDI channels over a narrow range of pitches (repeated across devices and
/// channels), bursts of hundreds of keys at once past the stage's ledger, the sustain pedal,
/// CC 120/123, cancellations, a panic now and then, and switches of the arpeggiator; then every
/// key comes up and the pedals lift.
fn random_performance(seed: u64) -> (Timeline, Timeline) {
    let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut below = move |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    let sources = [EventSource::MidiDevice(0), EventSource::MidiDevice(1), EventSource::MidiDevice(2)];
    let mut held: std::collections::BTreeMap<(EventSource, u8, u8), u32> = std::collections::BTreeMap::new();
    let (mut input, mut params) = (Vec::new(), Vec::new());
    let mut next_id = 1u32;
    // (a hundred blocks left for the last arpeggio notes and their release tails)
    let last = BLOCKS - 100;
    for block in 0..last {
        for _ in 0..below(3) {
            let frame = below(BLOCK as u64) as u32;
            let src = sources[below(3) as usize];
            let ch = below(4) as u8;
            match below(100) {
                0 => {
                    for _ in 0..300 + below(300) {
                        let (s, c, p) = (sources[below(3) as usize], below(16) as u8, 30 + below(70) as u8);
                        if let std::collections::btree_map::Entry::Vacant(v) = held.entry((s, c, p)) {
                            v.insert(next_id);
                            input.push((block, TimedEvent::new(frame, s, c, EventKind::NoteOn { note_id: next_id, pitch: p, velocity: 0.05 })));
                            next_id += 1;
                        }
                    }
                }
                1..=45 => {
                    let p = 55 + below(8) as u8;
                    if let std::collections::btree_map::Entry::Vacant(v) = held.entry((src, ch, p)) {
                        v.insert(next_id);
                        input.push((block, TimedEvent::new(frame, src, ch, EventKind::NoteOn { note_id: next_id, pitch: p, velocity: 0.3 })));
                        next_id += 1;
                    }
                }
                46..=80 => {
                    let mine: Vec<_> = held.keys().filter(|k| k.0 == src).copied().collect();
                    if !mine.is_empty() {
                        let k = mine[below(mine.len() as u64) as usize];
                        let id = held.remove(&k).unwrap();
                        input.push((block, TimedEvent::new(frame, k.0, k.1, EventKind::NoteOff { note_id: id, pitch: k.2 })));
                    }
                }
                81..=86 => input.push((block, TimedEvent::new(frame, src, ch, EventKind::Control { cc: 64, value: below(2) as f32 }))),
                87 => {
                    input.push((block, TimedEvent::new(frame, src, ch, EventKind::Control { cc: 123, value: 0.0 })));
                    held.retain(|k, _| !(k.0 == src && k.1 == ch));
                }
                88 => {
                    input.push((block, TimedEvent::new(frame, src, 0, EventKind::AllNotesOff { source: Some(src) })));
                    held.retain(|k, _| k.0 != src);
                }
                89 if below(3) == 0 => {
                    input.push((block, TimedEvent::new(frame, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })));
                    held.clear();
                }
                90..=95 => params.push((block, TimedEvent::new(frame, EventSource::Transport, 0, EventKind::Param { id: ParamId(P_ON), value: below(2) as f32 }))),
                _ => {}
            }
        }
    }
    for ((src, ch, pitch), id) in held {
        input.push((last, TimedEvent::new(0, src, ch, EventKind::NoteOff { note_id: id, pitch })));
    }
    for src in sources {
        for ch in 0..16 {
            input.push((last + 1, TimedEvent::new(0, src, ch, EventKind::Control { cc: 64, value: 0.0 })));
        }
    }
    (input, params)
}

#[test]
fn random_performances_through_hosted_instruments_leave_nothing_sounding() {
    // the channel note stage before rawDAWg's exported synth, hosted as CLAP (with CLAP note
    // events, and with the adapter sending MIDI only, so notes are addressed by key) and as VST3,
    // and the native synth: whatever the performance, nothing sounds once every key is up (the
    // adapters render cancellations and pedals as their formats allow, so the sound itself may
    // differ from the native synth's; the scripted cases above compare it)
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let vlibrary = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let vdesc = vlibrary.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut vcache = Vst3ModuleCache::default();
    for seed in 1..=6u64 {
        let silent = |got: &[f32]| {
            let n = got.len() / 2;
            got[n - 4096..n].iter().all(|s| s.abs() < 1e-6)
        };
        let (reference, _, _) = render_scenario(native().as_mut(), false, false, random_performance(seed));
        assert!(silent(&reference), "seed {seed}: the native synth falls silent");
        for midi_only in [false, true] {
            // SAFETY: the module passed the description above.
            let loaded = unsafe { cache.load(&library.path) }.expect("load");
            let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
            if midi_only {
                assert!(synth.use_midi_dialect(), "the exported synth takes MIDI too");
            }
            let mut rt = synth.activate_for_rt(&spec()).expect("activate");
            let (got, _, _) = render_scenario(&mut rt, false, false, random_performance(seed));
            assert!(got.iter().any(|s| s.abs() > 0.01), "seed {seed}: it plays");
            assert!(silent(&got), "seed {seed}, CLAP{}: nothing left sounding", if midi_only { " (MIDI only)" } else { "" });
        }
        // SAFETY: the module was described above.
        let loaded = unsafe { vcache.load(&vlibrary.path) }.expect("load");
        let mut synth = Vst3Instance::new(loaded, &vdesc).expect("instantiate");
        let mut rt = synth.activate_for_rt(&spec()).expect("activate");
        let (got, _, _) = render_scenario(&mut rt, false, false, random_performance(seed));
        assert!(silent(&got), "seed {seed}, VST3: nothing left sounding");
    }
}
