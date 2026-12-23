//! CORE-09 (ADR 0019), T-NOTE: a channel's note stage before a hosted instrument. rawDAWg hosting
//! its own exported synth (CLAP and VST3) ends every note as the native synth does: at a
//! cancelled device (a plugin cannot be told one source's all-notes-off), a sender's All Notes
//! Off, a pedal left down. A panic also resets the plugin, at its own frame.

use rawdawg_audio_engine::note_stage::NoteStage;
use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, TransportView};
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_plugin_host::clap::{ClapInstance, ModuleCache};
use rawdawg_plugin_host::vst3::{Vst3Instance, Vst3ModuleCache, describe_vst3_module};
use rawdawg_types::ParamId;
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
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
            let base = std::env::temp_dir().join(format!("rawdawg-notes-vst3-{}", std::process::id()));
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

/// Events by block: (block, event).
type Timeline = Vec<(usize, TimedEvent)>;

/// Review 6318754212 (3): a scheduled note on MIDI channel 1 under that
/// channel's sustain pedal, then a panic (on channel 0, as the engine's), the schedule's own
/// release of the note only at its end, much later. The note stage's release at the panic is
/// held by the pedal: the panic must lift it.
fn pedal_panic_scenario() -> Timeline {
    let t = EventSource::Transport;
    let input = vec![
        (0, TimedEvent::new(0, t, 1, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::new(10, t, 1, EventKind::NoteOn { note_id: 5, pitch: 64, velocity: 0.8 })),
        (20, TimedEvent::new(0, t, 0, EventKind::AllNotesOff { source: None })),
        (200, TimedEvent::new(0, t, 1, EventKind::NoteOff { note_id: 5, pitch: 64 })),
    ];
    input
}

/// Review 6355865288 (2): devices A and B hold C4 and E4 on MIDI channel 0;
/// A sends CC 123 (All Notes Off), which is A's alone: C4 ends, and E4 plays on to B's key-up.
fn device_all_notes_off_scenario() -> Timeline {
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let input = vec![
        (0, TimedEvent::new(3, a, 0, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })),
        (0, TimedEvent::new(9, b, 0, EventKind::NoteOn { note_id: 1, pitch: 64, velocity: 0.8 })),
        (10, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 })),
        (150, TimedEvent::new(0, b, 0, EventKind::NoteOff { note_id: 1, pitch: 64 })),
        // A's key-up after its CC 123 finds no key: dropped
        (160, TimedEvent::new(0, a, 0, EventKind::NoteOff { note_id: 1, pitch: 60 })),
    ];
    input
}

/// Review 6359260330 (1): a mono patch (Voice Mode "Mono"); device A presses
/// `first`, then `second`, on MIDI channel 0 (with its pedal down, or not), then sends CC 123
/// while both are down; its key-ups come later. The native synth takes the CC 123 as their
/// release together: with the pedal, the second (sounding) is held; without, it ends. A plugin
/// gets a note-off for each, oldest press first, which leaves it where the release of both does.
fn mono_all_notes_off_scenario(pedal: bool, first: u8, second: u8) -> Timeline {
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
    input
}

/// Review 6365105478 (3): C4 held on MIDI channel 0, then, at one frame, its sender presses the
/// sustain pedal and sends CC 123, in that order or the other; the pedal lifts in block 60 and
/// the key comes up in block 150. Pedal first: the pedal holds C4 until its lift. Pedal after:
/// C4 ends at the CC 123, before the pedal goes down.
fn pedal_and_all_notes_off_scenario(pedal_first: bool) -> Timeline {
    let a = EventSource::MidiDevice(0);
    let down = (10, TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 1.0 }));
    let all_off = (10, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 }));
    let mut input = vec![(0, TimedEvent::note_on(0, a, 0, 1, 60, 0.8))];
    input.extend(if pedal_first { [down, all_off] } else { [all_off, down] });
    input.push((60, TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 0.0 })));
    input.push((150, TimedEvent::note_off(0, a, 0, 1, 60)));
    input
}

/// Review 6322210675 (1): a live key held on MIDI channel 1, then a panic
/// (on channel 0, as the engine's) with no note-off of its own for that key: the panic must
/// end it on every channel.
fn live_panic_scenario() -> Timeline {
    let a = EventSource::MidiDevice(0);
    let input = vec![
        (0, TimedEvent::new(10, a, 1, EventKind::NoteOn { note_id: 1, pitch: 64, velocity: 0.8 })),
        (20, TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })),
    ];
    input
}

/// Review 6325258161 (1): C4 held, then its sender's CC 123 on its MIDI
/// channel (pedal up), then the key comes up much later: C4 ends at the CC 123.
fn all_notes_off_scenario() -> Timeline {
    let a = EventSource::MidiDevice(0);
    let input = vec![
        (0, TimedEvent::new(0, a, 0, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })),
        (10, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 })),
        (150, TimedEvent::new(0, a, 0, EventKind::NoteOff { note_id: 1, pitch: 60 })),
    ];
    input
}

/// A device holding three keys on MIDI channel 1 is cancelled (its
/// all-notes-off alone, no note-offs: a device unplugged mid-chord); a hosted plugin takes no
/// one source's all-notes-off, so the note stage's own releases must end the keys (N2).
fn cancel_scenario() -> Timeline {
    let a = EventSource::MidiDevice(0);
    let mut input: Vec<(usize, TimedEvent)> =
        [60u8, 64, 67].iter().enumerate().map(|(i, &p)| (0, TimedEvent::new(0, a, 1, EventKind::NoteOn { note_id: i as u32 + 1, pitch: p, velocity: 0.6 }))).collect();
    input.push((20, TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) })));
    input
}

/// Review 6337249090 (1): a device presses the sustain pedal on MIDI
/// channel 1, plays C4 and releases it (the pedal holds it), then is cancelled with the pedal
/// still down: its all-notes-off alone, which a hosted CLAP or VST3 plugin does not take. The
/// note stage lifts the pedal it passed down, so C4 ends with no later event.
fn sustained_cancel_scenario() -> Timeline {
    let a = EventSource::MidiDevice(0);
    let input = vec![
        (0, TimedEvent::new(0, a, 1, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::new(10, a, 1, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })),
        (2, TimedEvent::new(0, a, 1, EventKind::NoteOff { note_id: 1, pitch: 60 })),
        (20, TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) })),
    ];
    input
}

/// Review 6346498604 (1): device 2 holds the sustain pedal on MIDI channel 1;
/// at one frame device 2 is cancelled and device 1 (a lower source) presses the pedal. The
/// cancellation's lift must reach the instrument before device 1's press, so a C4 device 1
/// plays and releases after sustains until device 1 lifts the pedal.
fn pedal_handover_scenario() -> Timeline {
    let (d1, d2) = (EventSource::MidiDevice(1), EventSource::MidiDevice(2));
    let input = vec![
        (0, TimedEvent::new(0, d2, 1, EventKind::Control { cc: 64, value: 1.0 })),
        (5, TimedEvent::new(0, d2, 0, EventKind::AllNotesOff { source: Some(d2) })),
        (5, TimedEvent::new(0, d1, 1, EventKind::Control { cc: 64, value: 1.0 })),
        (6, TimedEvent::new(0, d1, 1, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })),
        (8, TimedEvent::new(0, d1, 1, EventKind::NoteOff { note_id: 1, pitch: 60 })),
        (60, TimedEvent::new(0, d1, 1, EventKind::Control { cc: 64, value: 0.0 })),
    ];
    input
}

/// A channel's note stage, as the engine runs it.
struct Stage {
    stage: NoteStage,
    out: Vec<TimedEvent>,
}

impl Stage {
    fn new() -> Self {
        Self { stage: NoteStage::new(), out: Vec::with_capacity(NoteStage::delivery_bound(4096 + 1)) }
    }
    /// What an instrument gets that takes a sender's All Notes Off itself, or not.
    fn run(&mut self, input: &[TimedEvent], takes_cc_123: bool) -> &[TimedEvent] {
        self.stage.run_into(input, takes_cc_123, &mut self.out);
        &self.out
    }
}

/// The scenario through a note stage into `p`; left then right.
fn render_scenario(p: &mut dyn Processor, input: Timeline) -> Vec<f32> {
    let mut stage = Stage::new();
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let (mut out_l, mut out_r) = (Vec::new(), Vec::new());
    for block in 0..BLOCKS {
        let mut evs: Vec<TimedEvent> = input.iter().filter(|(b, _)| *b == block).map(|(_, e)| *e).collect();
        rawdawg_types::events::sort_events(&mut evs);
        let events = stage.run(&evs, p.takes_sender_all_notes_off());
        l.fill(0.0);
        r.fill(0.0);
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        p.process(&mut ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events, transport: &transport });
        out_l.extend_from_slice(&l);
        out_r.extend_from_slice(&r);
    }
    out_l.extend(out_r);
    out_l
}

fn max_diff(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max)
}

fn check(format: &str, hosted: &mut dyn Processor) {
    // a pedal held on MIDI channel 1 when a panic comes: the panic lifts it
    hosted.reset();
    let got = render_scenario(hosted, pedal_panic_scenario());
    let n = got.len() / 2;
    assert!(got[10 * BLOCK..20 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: the scheduled note sounds");
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: the panic lifted the pedal that held the note");
    let reference = render_scenario(native().as_mut(), pedal_panic_scenario());
    assert!(reference[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "the native synth falls silent too");
    // a live key held on MIDI channel 1 has no note-off of its own at a panic: the panic ends it
    hosted.reset();
    let got = render_scenario(hosted, live_panic_scenario());
    let n = got.len() / 2;
    assert!(got[10 * BLOCK..20 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: the live key sounds");
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: the panic ended the live key on channel 1");
    // a device cancelled at the frame another presses the pedal: the press holds the next note
    // (a VST3 plugin gets no pedal: there the note ends at its key-up)
    hosted.reset();
    let got = render_scenario(hosted, pedal_handover_scenario());
    let n = got.len() / 2;
    if format != "VST3" {
        assert!(got[30 * BLOCK..50 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: device 1's pedal holds C4 after its key-up");
    }
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: C4 ends when device 1 lifts");
    let reference = render_scenario(native().as_mut(), pedal_handover_scenario());
    assert!(reference[30 * BLOCK..50 * BLOCK].iter().any(|s| s.abs() > 0.01), "the native synth holds it too");
    // a device cancelled with its pedal down over a released note: the pedal lifts, the note ends
    hosted.reset();
    let got = render_scenario(hosted, sustained_cancel_scenario());
    let n = got.len() / 2;
    assert!(got[10 * BLOCK..20 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: the pedal holds C4");
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: the cancellation lifted the pedal and C4 ended");
    // a device cancelled while its keys are held: each ends with the note stage's own release
    hosted.reset();
    let got = render_scenario(hosted, cancel_scenario());
    let n = got.len() / 2;
    assert!(got[5 * BLOCK..20 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: the keys sound");
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: the cancelled device's keys ended");
    // CC 123 ends a direct note in a plugin that takes no controller too, at the CC 123
    hosted.reset();
    let got = render_scenario(hosted, all_notes_off_scenario());
    assert!(got[2 * BLOCK..10 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: C4 sounds");
    assert!(got[100 * BLOCK..150 * BLOCK].iter().all(|s| s.abs() < 1e-6), "{format}: C4 ended at the CC 123, before its key-up");
    // one device's CC 123 ends its notes only, not another device's on the same MIDI channel
    hosted.reset();
    let got = render_scenario(hosted, device_all_notes_off_scenario());
    let reference = render_scenario(native().as_mut(), device_all_notes_off_scenario());
    let d = max_diff(&got, &reference);
    assert!(d < 1e-5, "{format}: one device's CC 123 as in the native synth (max diff {d})");
    assert!(got[100 * BLOCK..150 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: device B's E4 sounds on after A's CC 123, to its own key-up");
    let n = got.len() / 2;
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: E4 ended at B's key-up");
    let only_b: Timeline = device_all_notes_off_scenario().into_iter().filter(|(_, e)| e.source != EventSource::MidiDevice(0)).collect();
    let only_b = render_scenario(native().as_mut(), only_b);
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
        let got = render_scenario(hosted, scenario());
        let reference = render_scenario(native().as_mut(), scenario());
        assert!(reference[5 * BLOCK..10 * BLOCK].iter().any(|s| s.abs() > 0.01), "{what}: the second key sounds before the CC 123");
        if pedal {
            assert!(reference[20 * BLOCK..90 * BLOCK].iter().any(|s| s.abs() > 0.01), "{what}: the pedal holds it after the CC 123");
        }
        let d = max_diff(&got, &reference);
        assert!(d < 1e-5, "{what}: a sender's CC 123 on a mono patch as in the native synth (max diff {d})");
        let n = got.len() / 2;
        assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{what}: nothing hangs");
    }
    // a pedal pressed at the frame of a sender's CC 123: before it, it holds the note, after it,
    // it does not, as in the native synth: the note-offs the CC 123 becomes take its place among
    // the frame's events, in the note stage and in the plugin (a VST3 plugin gets no pedal)
    if format != "VST3" {
        for pedal_first in [true, false] {
            let what = format!("{format}, pedal {}", if pedal_first { "before the CC 123" } else { "after the CC 123" });
            hosted.reset();
            let got = render_scenario(hosted, pedal_and_all_notes_off_scenario(pedal_first));
            let reference = render_scenario(native().as_mut(), pedal_and_all_notes_off_scenario(pedal_first));
            let held = reference[40 * BLOCK..55 * BLOCK].iter().any(|s| s.abs() > 0.01);
            assert_eq!(held, pedal_first, "{what}: the native synth holds C4 to the lift only with the pedal down first");
            let d = max_diff(&got, &reference);
            assert!(d < 1e-5, "{what}: as in the native synth (max diff {d})");
        }
    }
    // a panic inside a block resets the plugin at its frame: silent from there (a note-off alone
    // leaves the release sounding), and a key pressed later in the block plays. This is what ends
    // a plugin's own latch or sequencer, which no note-off reaches
    hosted.reset();
    let (a, t) = (EventSource::MidiDevice(0), EventSource::Transport);
    let got = render_scenario(
        hosted,
        vec![
            (0, TimedEvent::note_on(0, a, 0, 1, 60, 0.8)),
            (20, TimedEvent::new(100, t, 0, EventKind::AllNotesOff { source: None })),
            (20, TimedEvent::note_on(200, a, 0, 2, 67, 0.8)),
            (60, TimedEvent::note_off(0, a, 0, 2, 67)),
        ],
    );
    let panic = 20 * BLOCK + 100;
    assert!(got[panic - 100..panic].iter().any(|s| s.abs() > 0.01), "{format}: C4 sounds up to the panic");
    assert!(got[panic..panic + 100].iter().all(|s| *s == 0.0), "{format}: silent from the panic's frame");
    assert!(got[30 * BLOCK..40 * BLOCK].iter().any(|s| s.abs() > 0.01), "{format}: G4, pressed after the panic, plays");
    let n = got.len() / 2;
    assert!(got[n - 4096..n].iter().all(|s| s.abs() < 1e-6), "{format}: and ends at its key-up");
    // review 6365105478 (2): two panics in one block, a key pressed between them. Each resets the
    // plugin at its own frame: silent from the first (C4's release tail, which a note-off alone
    // leaves, cut there), the key between them plays, and stops at the second
    hosted.reset();
    let got = render_scenario(
        hosted,
        vec![
            (0, TimedEvent::note_on(0, a, 0, 1, 60, 0.8)),
            (20, TimedEvent::new(16, t, 0, EventKind::AllNotesOff { source: None })),
            (20, TimedEvent::note_on(32, a, 0, 2, 67, 0.8)),
            (20, TimedEvent::new(240, t, 0, EventKind::AllNotesOff { source: None })),
        ],
    );
    let b = 20 * BLOCK;
    assert!(got[b - 100..b + 16].iter().any(|s| s.abs() > 0.01), "{format}: C4 sounds up to the first panic");
    assert!(got[b + 16..b + 32].iter().all(|s| *s == 0.0), "{format}: silent from the first panic's frame");
    assert!(got[b + 32..b + 240].iter().any(|s| s.abs() > 0.001), "{format}: G4, pressed between the panics, plays");
    assert!(got[b + 240..].iter().take(4 * BLOCK).all(|s| *s == 0.0), "{format}: silent from the second panic's frame");
}

#[test]
fn clap_a_hosted_instrument_ends_every_note_as_the_native_one() {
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
fn vst3_a_hosted_instrument_ends_every_note_as_the_native_one() {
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
    let mut stage = Stage::new();
    let mut run = |rt: &mut dyn Processor, input: &[TimedEvent]| {
        l.fill(0.0);
        r.fill(0.0);
        let ((), allocs) = rawdawg_rt::alloc_guard::measure_rt(|| {
            let events = stage.run(input, false);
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
    let mut full: Vec<TimedEvent> =
        (0..rawdawg_types::limits::MAX_BLOCK_EVENTS - 1).map(|_| TimedEvent::new(0, a, 1, EventKind::NotePressure { note_id: 1, value: 0.0 })).collect();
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
    after.extend((0..rawdawg_types::limits::MAX_BLOCK_EVENTS - 1).map(|_| TimedEvent::new(1, a, 5, EventKind::NotePressure { note_id: 7777, value: 0.0 })));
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
        let mut stage = Stage::new();
        let transport = TransportView::stopped(SR);
        let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
        let a = EventSource::MidiDevice(0);
        let mut run = |rt: &mut rawdawg_plugin_host::clap::ClapProcessor, stage: &mut Stage, input: &[TimedEvent]| {
            let events = stage.run(input, false).to_vec();
            let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
            let mut ctx = ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events: &events, transport: &transport };
            rt.process(&mut ctx);
            (rt.delivered_notes(), l.iter().fold(0.0f32, |m, s| m.max(s.abs())))
        };
        run(&mut rt, &mut stage, &[TimedEvent::new(5, a, 0, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })]);
        for _ in 0..4 {
            run(&mut rt, &mut stage, &[]);
        }
        let (panic, _) = run(&mut rt, &mut stage, &[TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })]);
        // a release reaching C4: its own note-off, or one for any key on its channel
        let ends_c4 = |n: &&(&str, i16, i16, i32)| n.0 == "off" && (n.1 == 0 || n.1 == -1) && (n.2 == 60 || n.2 == -1);
        assert_eq!(panic.iter().filter(ends_c4).count(), 1, "clap only {clap_only}: one release for C4's one attack: {panic:?}");
        for _ in 0..40 {
            run(&mut rt, &mut stage, &[]);
        }
        let (after, _) = run(&mut rt, &mut stage, &[TimedEvent::new(0, a, 0, EventKind::NoteOn { note_id: 2, pitch: 62, velocity: 0.8 })]);
        assert!(after.iter().any(|n| n.0 == "on" && n.2 == 62), "clap only {clap_only}: D4 reaches the plugin: {after:?}");
        let mut heard = 0.0f32;
        for _ in 0..10 {
            heard = heard.max(run(&mut rt, &mut stage, &[]).1);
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
    let mut stage = Stage::new();
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let a = EventSource::MidiDevice(0);
    let mut run = |rt: &mut rawdawg_plugin_host::vst3::Vst3Processor, stage: &mut Stage, input: &[TimedEvent]| {
        let events = stage.run(input, false).to_vec();
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events: &events, transport: &transport };
        rt.process(&mut ctx);
        rt.delivered_notes()
    };
    let attack = run(&mut rt, &mut stage, &[TimedEvent::new(5, a, 0, EventKind::NoteOn { note_id: 1, pitch: 60, velocity: 0.8 })]);
    assert_eq!(attack.len(), 1, "C4's attack: {attack:?}");
    for _ in 0..4 {
        run(&mut rt, &mut stage, &[]);
    }
    let panic = run(&mut rt, &mut stage, &[TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })]);
    let offs: Vec<_> = panic.iter().filter(|n| n.0 == vst3::Steinberg::Vst::Event_::EventTypes_::kNoteOffEvent as u16 && n.2 == 60).collect();
    assert_eq!(offs.len(), 1, "one release for C4's one attack: {panic:?}");
}

#[test]
fn a_hosted_plugin_takes_everything_a_note_stage_can_deliver_in_a_block() {
    // the note stage gives an instrument at most its delivery bound for the engine's event budget
    // (ADR 0019); a plan prepares its processors for it (`PrepareSpec::max_events`), and the
    // adapters' event lists hold that many (keeping apart the room a panic's expansion takes),
    // for the default budget and a larger one `EngineLimits::is_valid` accepts (review
    // 6384937060: they held the default's, whatever the budget). rawDAWg's own plugins take what
    // the default sends. A VST3 block of 9 000 pressure events and a note-off after them, at the
    // larger budget: the note-off reaches the plugin (it was cut off past 8 754 events)
    use rawdawg_audio_engine::engine::delivery_bound;
    use rawdawg_types::limits::EngineLimits;
    assert!(rawdawg_types::limits::MAX_BLOCK_EVENTS >= delivery_bound(&EngineLimits::DEFAULT), "rawDAWg's plugins take the default's");
    let larger = EngineLimits { max_scheduled_events_per_block: 16_384, ..EngineLimits::DEFAULT };
    assert!(larger.is_valid());
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let vst3_library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let vst3_desc = vst3_library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut vst3_cache = Vst3ModuleCache::default();
    for limits in [EngineLimits::DEFAULT, larger] {
        let bound = delivery_bound(&limits);
        let spec = spec().with_max_events(bound);
        // SAFETY: the module passed the description above.
        let loaded = unsafe { cache.load(&library.path) }.expect("load");
        let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
        let rt = synth.activate_for_rt(&spec).expect("activate");
        assert!(rt.event_capacity() >= bound, "CLAP takes {} of {bound}", rt.event_capacity());
        drop(rt);
        // SAFETY: the module was described above.
        let loaded = unsafe { vst3_cache.load(&vst3_library.path) }.expect("load");
        let mut synth = Vst3Instance::new(loaded, &vst3_desc).expect("instantiate");
        let mut rt = synth.activate_for_rt(&spec).expect("activate");
        assert!(rt.event_capacity() >= bound, "VST3 takes {} of {bound}", rt.event_capacity());
        if limits == larger {
            let transport = TransportView::stopped(SR);
            let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
            let a = EventSource::MidiDevice(0);
            let mut run = |rt: &mut rawdawg_plugin_host::vst3::Vst3Processor, events: &[TimedEvent]| {
                let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
                rt.process(&mut ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events, transport: &transport });
            };
            run(&mut rt, &[TimedEvent::note_on(0, a, 0, 1, 60, 0.8)]);
            let mut block: Vec<TimedEvent> = (0..9_000).map(|_| TimedEvent::new(10, a, 0, EventKind::NotePressure { note_id: 1, value: 0.5 })).collect();
            block.push(TimedEvent::note_off(20, a, 0, 1, 60));
            run(&mut rt, &block);
            let off = vst3::Steinberg::Vst::Event_::EventTypes_::kNoteOffEvent as u16;
            let offs: Vec<i16> = rt.delivered_notes().into_iter().filter(|n| n.0 == off).map(|n| n.2).collect();
            assert_eq!(offs, [60], "VST3: the note-off after 9 000 events reaches the plugin");
        }
    }
}

/// A random performance for the channel note stage (owner decision 2026-12-14): keys from three
/// devices on four MIDI channels over a narrow range of pitches (repeated across devices and
/// channels), bursts of hundreds of keys at once past the stage's ledger, the sustain pedal,
/// CC 120/123, cancellations and a panic now and then; then every key comes up and the pedals
/// lift.
fn random_performance(seed: u64) -> Timeline {
    let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut below = move |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    let sources = [EventSource::MidiDevice(0), EventSource::MidiDevice(1), EventSource::MidiDevice(2)];
    let mut held: std::collections::BTreeMap<(EventSource, u8, u8), u32> = std::collections::BTreeMap::new();
    let mut input = Vec::new();
    let mut next_id = 1u32;
    // (a hundred blocks left for the last release tails)
    let last = BLOCKS - 100;
    for block in 0..last {
        // (each action after the last: a key-up never sorts before its key's press)
        let mut frame = 0;
        for _ in 0..below(3) {
            frame += 1 + below(100) as u32;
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
    input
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
    for seed in 1..=8u64 {
        let silent = |got: &[f32]| {
            let n = got.len() / 2;
            got[n - 4096..n].iter().all(|s| s.abs() < 1e-6)
        };
        let reference = render_scenario(native().as_mut(), random_performance(seed));
        assert!(silent(&reference), "seed {seed}: the native synth falls silent");
        for midi_only in [false, true] {
            // SAFETY: the module passed the description above.
            let loaded = unsafe { cache.load(&library.path) }.expect("load");
            let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
            if midi_only {
                assert!(synth.use_midi_dialect(), "the exported synth takes MIDI too");
            }
            let mut rt = synth.activate_for_rt(&spec()).expect("activate");
            let got = render_scenario(&mut rt, random_performance(seed));
            assert!(got.iter().any(|s| s.abs() > 0.01), "seed {seed}: it plays");
            assert!(silent(&got), "seed {seed}, CLAP{}: nothing left sounding", if midi_only { " (MIDI only)" } else { "" });
        }
        // SAFETY: the module was described above.
        let loaded = unsafe { vcache.load(&vlibrary.path) }.expect("load");
        let mut synth = Vst3Instance::new(loaded, &vdesc).expect("instantiate");
        let mut rt = synth.activate_for_rt(&spec()).expect("activate");
        let got = render_scenario(&mut rt, random_performance(seed));
        assert!(silent(&got), "seed {seed}, VST3: nothing left sounding");
    }
}

/// Review 6365889652 (4): a hosted instrument that rawDAWg passes no notes (an instrument with
/// no note input, which can still play by itself: its own sequencer, started from its editor).
/// Here a note given before the adapter stopped passing notes stands in for that sequencer: no
/// note-off reaches it (review 6366759220: the CLAP adapter still sent it to port 0, which an
/// instrument with no note input never declared). A panic resets the plugin all the same, at
/// its frame. `delivered` counts the note events the plugin got in the last block.
fn a_panic_resets_an_instrument_that_takes_no_notes(
    format: &str,
    rt: &mut dyn Processor,
    ignore_note_input: &mut dyn FnMut(&mut dyn Processor),
    delivered: &mut dyn FnMut(&mut dyn Processor) -> usize,
) {
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let mut run = |rt: &mut dyn Processor, events: &[TimedEvent]| {
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        rt.process(&mut ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events, transport: &transport });
        l.clone()
    };
    let a = EventSource::MidiDevice(0);
    run(rt, &[TimedEvent::note_on(0, a, 0, 1, 60, 0.8)]);
    ignore_note_input(rt);
    let mut before = 0.0f32;
    for _ in 0..10 {
        before = before.max(run(rt, &[]).iter().fold(0.0, |m, s| m.max(s.abs())));
    }
    assert!(before > 0.01, "{format}: the plugin plays by itself");
    let panic = run(rt, &[TimedEvent::note_off(64, a, 0, 1, 60), TimedEvent::new(64, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })]);
    assert_eq!(delivered(rt), 0, "{format}: the plugin gets no note event");
    assert!(panic[..64].iter().any(|s| s.abs() > 0.01), "{format}: it plays up to the panic");
    assert!(panic[64..].iter().all(|s| *s == 0.0), "{format}: silent from the panic's frame");
    for _ in 0..4 {
        assert!(run(rt, &[]).iter().all(|s| *s == 0.0), "{format}: and after it");
    }
}

#[test]
fn clap_a_panic_resets_an_instrument_that_takes_no_notes() {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    a_panic_resets_an_instrument_that_takes_no_notes(
        "CLAP",
        &mut rt,
        &mut |p| {
            p.as_any_mut().downcast_mut::<rawdawg_plugin_host::clap::ClapProcessor>().expect("CLAP").ignore_note_input();
        },
        &mut |p| p.as_any_mut().downcast_mut::<rawdawg_plugin_host::clap::ClapProcessor>().expect("CLAP").delivered_notes().len(),
    );
}

#[test]
fn vst3_a_panic_resets_an_instrument_that_takes_no_notes() {
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    // SAFETY: the module was described above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    a_panic_resets_an_instrument_that_takes_no_notes(
        "VST3",
        &mut rt,
        &mut |p| {
            p.as_any_mut().downcast_mut::<rawdawg_plugin_host::vst3::Vst3Processor>().expect("VST3").ignore_note_input();
        },
        &mut |p| p.as_any_mut().downcast_mut::<rawdawg_plugin_host::vst3::Vst3Processor>().expect("VST3").delivered_notes().len(),
    );
}

/// The notes a hosted plugin got in the last block: (attack?, key, note id).
type Delivered = dyn FnMut(&mut dyn Processor) -> Vec<(bool, i16, i32)>;

/// Review 6378680775 (1): devices A and B hold C4 on MIDI channel 0, B by its own note id; then A's
/// key-up comes known only by its pitch. The note stage matches A's key: the plugin gets A's
/// release by A's id (CLAP took the pitch id as a wildcard, ending B's C4 too; the VST3 adapter
/// found no note under it and dropped it, leaving A's sounding), and B's C4 sounds on to its own
/// key-up. Review 6379441534 (1): the same with A's attack known only by its pitch too, released
/// by its key-up or by A's cancellation: the adapter gives the attack an id of its own (not a
/// wildcard, CLAP -1), and A's release goes out under it, ending A's C4 alone. `delivered` gives
/// the last block's notes: (attack?, key, note id).
fn a_key_up_known_by_its_pitch_releases_the_key_it_matched(format: &str, rt: &mut dyn Processor, delivered: &mut Delivered) {
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let mut run = |rt: &mut dyn Processor, stage: &mut Stage, input: &[TimedEvent]| {
        let events = stage.run(input, false).to_vec();
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        rt.process(&mut ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events: &events, transport: &transport });
        l.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    };
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let c4 = rawdawg_types::events::pitch_note_id(60);
    for (a_by_pitch, cancel) in [(false, false), (true, false), (true, true)] {
        let what = format!("{format}, A's attack by pitch {a_by_pitch}, A cancelled {cancel}");
        let mut stage = Stage::new();
        run(rt, &mut stage, &[TimedEvent::note_on(0, a, 0, if a_by_pitch { c4 } else { 1 }, 60, 0.8)]);
        let a_id = delivered(rt).iter().find(|n| n.0 && n.1 == 60).expect("A's C4").2;
        assert!(a_id >= 0, "{what}: A's C4 has an id of its own, no wildcard: {a_id}");
        run(rt, &mut stage, &[TimedEvent::note_on(0, b, 0, 1, 60, 0.8)]);
        let b_id = delivered(rt).iter().find(|n| n.0 && n.1 == 60).expect("B's C4").2;
        assert_ne!(a_id, b_id, "{what}: the two C4s have ids of their own");
        let end_a = if cancel { TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) }) } else { TimedEvent::note_off(0, a, 0, c4, 60) };
        run(rt, &mut stage, &[end_a]);
        let offs: Vec<(i16, i32)> = delivered(rt).iter().filter(|n| !n.0).map(|n| (n.1, n.2)).collect();
        assert_eq!(offs, [(60, a_id)], "{what}: A's release, by A's id");
        let mut heard = 0.0f32;
        for _ in 0..40 {
            heard = run(rt, &mut stage, &[]);
        }
        assert!(heard > 0.01, "{what}: B's C4 sounds on");
        run(rt, &mut stage, &[TimedEvent::note_off(0, b, 0, 1, 60)]);
        let offs: Vec<(i16, i32)> = delivered(rt).iter().filter(|n| !n.0).map(|n| (n.1, n.2)).collect();
        assert_eq!(offs, [(60, b_id)], "{what}: then B's, by B's id");
        for _ in 0..80 {
            heard = run(rt, &mut stage, &[]);
        }
        assert!(heard < 1e-4, "{what}: and nothing sounds after: {heard}");
    }
}

#[test]
fn clap_a_key_up_known_by_its_pitch_releases_the_key_it_matched() {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
    assert!(synth.use_clap_dialect_only());
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    a_key_up_known_by_its_pitch_releases_the_key_it_matched("CLAP", &mut rt, &mut |p| {
        let clap = p.as_any_mut().downcast_mut::<rawdawg_plugin_host::clap::ClapProcessor>().expect("CLAP");
        clap.delivered_notes().into_iter().map(|n| (n.0 == "on", n.2, n.3)).collect()
    });
}

#[test]
fn vst3_a_key_up_known_by_its_pitch_releases_the_key_it_matched() {
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    // SAFETY: the module was described above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    a_key_up_known_by_its_pitch_releases_the_key_it_matched("VST3", &mut rt, &mut |p| {
        let vst3 = p.as_any_mut().downcast_mut::<rawdawg_plugin_host::vst3::Vst3Processor>().expect("VST3");
        let on = vst3::Steinberg::Vst::Event_::EventTypes_::kNoteOnEvent as u16;
        vst3.delivered_notes().into_iter().map(|n| (n.0 == on, n.2, n.3)).collect()
    });
}

/// Review 6381333743 (1): device A's C4 known only by its pitch, then a panic, then C4 again
/// and its key-up. The panic ends the first C4, and its id with it: the second C4 gets an id of
/// its own, and its key-up goes out under that id and ends it (the adapter kept the first C4's
/// id, and the key-up went out under it: the VST3 adapter found no note under it and the second C4
/// sounded on; CLAP's plugin got a release for a note gone). The same after 520 such attacks, each
/// ended by a panic, more than the table holds: none of them keeps a place there (the table was
/// held full, and the next C4 refused). Panics with no note-offs before them (a processor driven
/// directly), and through a note stage, which sends each attack its release at the panic.
fn a_panic_takes_the_ids_of_the_notes_known_by_their_pitch(format: &str, rt: &mut dyn Processor, delivered: &mut Delivered) {
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let mut run = |rt: &mut dyn Processor, stage: Option<&mut Stage>, input: &[TimedEvent]| {
        let events = match stage {
            Some(stage) => stage.run(input, false).to_vec(),
            None => input.to_vec(),
        };
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        rt.process(&mut ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events: &events, transport: &transport });
        l.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    };
    let a = EventSource::MidiDevice(0);
    let c4 = rawdawg_types::events::pitch_note_id(60);
    let panic = TimedEvent::new(1, EventSource::Transport, 0, EventKind::AllNotesOff { source: None });
    for through_stage in [false, true] {
        let mut stage = through_stage.then(Stage::new);
        for rounds in [1usize, 520] {
            let what = format!("{format}, through a note stage {through_stage}, {rounds} attacks each ended by a panic");
            for _ in 0..rounds {
                run(rt, stage.as_mut(), &[TimedEvent::note_on(0, a, 0, c4, 60, 0.8), panic]);
            }
            for _ in 0..60 {
                run(rt, stage.as_mut(), &[]);
            }
            run(rt, stage.as_mut(), &[TimedEvent::note_on(0, a, 0, c4, 60, 0.8)]);
            let Some(id) = delivered(rt).iter().find(|n| n.0 && n.1 == 60).map(|n| n.2) else {
                panic!("{what}: C4 after them reaches the plugin");
            };
            let mut heard = 0.0f32;
            for _ in 0..10 {
                heard = heard.max(run(rt, stage.as_mut(), &[]));
            }
            assert!(heard > 0.01, "{what}: C4 sounds");
            run(rt, stage.as_mut(), &[TimedEvent::note_off(0, a, 0, c4, 60)]);
            let offs: Vec<(i16, i32)> = delivered(rt).iter().filter(|n| !n.0).map(|n| (n.1, n.2)).collect();
            assert_eq!(offs, [(60, id)], "{what}: its key-up, by its own id");
            for _ in 0..80 {
                heard = run(rt, stage.as_mut(), &[]);
            }
            assert!(heard < 1e-4, "{what}: and it ends: {heard}");
        }
    }
}

#[test]
fn clap_a_panic_takes_the_ids_of_the_notes_known_by_their_pitch() {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
    assert!(synth.use_clap_dialect_only());
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    a_panic_takes_the_ids_of_the_notes_known_by_their_pitch("CLAP", &mut rt, &mut |p| {
        let clap = p.as_any_mut().downcast_mut::<rawdawg_plugin_host::clap::ClapProcessor>().expect("CLAP");
        clap.delivered_notes().into_iter().map(|n| (n.0 == "on", n.2, n.3)).collect()
    });
}

#[test]
fn clap_a_direct_reset_takes_the_ids_of_the_notes_known_by_their_pitch() {
    // review 6382623717 (2): a C4 known only by its pitch, then the processor's own reset (what
    // the engine calls when an instrument's output is not finite), then another C4 from the same
    // source and its key-up. CLAP's reset killed the first C4's voice, and its id goes with it:
    // the second C4 gets an id of its own, and its key-up goes out under that id and ends it (the
    // id table kept the first C4's id, the key-up went out under it, and the second C4 sounded on)
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let mut run = |rt: &mut rawdawg_plugin_host::clap::ClapProcessor, events: &[TimedEvent]| {
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        rt.process(&mut ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events, transport: &transport });
        l.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    };
    let notes = |rt: &rawdawg_plugin_host::clap::ClapProcessor| -> Vec<(bool, i16, i32)> { rt.delivered_notes().into_iter().map(|n| (n.0 == "on", n.2, n.3)).collect() };
    let a = EventSource::MidiDevice(0);
    let c4 = rawdawg_types::events::pitch_note_id(60);
    run(&mut rt, &[TimedEvent::note_on(0, a, 0, c4, 60, 0.8)]);
    let first = notes(&rt).iter().find(|n| n.0 && n.1 == 60).map(|n| n.2).expect("the first C4 reaches the plugin");
    for _ in 0..10 {
        run(&mut rt, &[]);
    }
    rt.reset();
    for _ in 0..60 {
        run(&mut rt, &[]);
    }
    run(&mut rt, &[TimedEvent::note_on(0, a, 0, c4, 60, 0.8)]);
    let id = notes(&rt).iter().find(|n| n.0 && n.1 == 60).map(|n| n.2).expect("the second C4 reaches the plugin");
    assert_ne!(id, first, "the second C4 has an id of its own");
    let mut heard = 0.0f32;
    for _ in 0..10 {
        heard = heard.max(run(&mut rt, &[]));
    }
    assert!(heard > 0.01, "the second C4 sounds");
    run(&mut rt, &[TimedEvent::note_off(0, a, 0, c4, 60)]);
    let offs: Vec<(i16, i32)> = notes(&rt).iter().filter(|n| !n.0).map(|n| (n.1, n.2)).collect();
    assert_eq!(offs, [(60, id)], "its key-up, by its own id");
    for _ in 0..80 {
        heard = run(&mut rt, &[]);
    }
    assert!(heard < 1e-4, "and it ends: {heard}");
}

#[test]
fn vst3_a_panic_takes_the_ids_of_the_notes_known_by_their_pitch() {
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    // SAFETY: the module was described above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    a_panic_takes_the_ids_of_the_notes_known_by_their_pitch("VST3", &mut rt, &mut |p| {
        let vst3 = p.as_any_mut().downcast_mut::<rawdawg_plugin_host::vst3::Vst3Processor>().expect("VST3");
        let on = vst3::Steinberg::Vst::Event_::EventTypes_::kNoteOnEvent as u16;
        vst3.delivered_notes().into_iter().map(|n| (n.0 == on, n.2, n.3)).collect()
    });
}

#[test]
fn clap_the_output_sink_takes_any_number_of_events_without_allocating() {
    // review 6385370290 (1): the sink a hosted CLAP plugin writes its output events to (every
    // `process` call's) takes 100 000 of them, more than any list a block reserves, without
    // allocating (an `EventBuffer` reserved for 8 754 events grew on the audio thread past them)
    use clack_host::events::Match;
    use clack_host::events::event_types::ParamValueEvent;
    use clack_host::prelude::{ClapId, Pckn};
    let mut sink = rawdawg_plugin_host::clap::ClapProcessor::output_sink();
    let ((), allocs) = rawdawg_rt::alloc_guard::measure_rt(|| {
        for k in 0..100_000u32 {
            let ev = ParamValueEvent::new(0, ClapId::new(k % 512), Pckn::new(0u16, 0u16, Match::<u16>::All, Match::<u32>::All), 0.5);
            assert!(sink.try_push(ev).is_ok());
        }
    });
    assert_eq!(allocs, 0, "the output sink allocates nothing");
}

#[test]
fn vst3_a_dense_parameter_curve_reaches_the_plugin_to_its_last_point() {
    // review 6385370290 (2): a hosted VST3 synth holding A4; in one block 100 sets of its master
    // gain queued between blocks, then 65 automation points at distinct offsets, the first 64
    // at 0 and the last at 1. The plugin gets every point, the last included, without the
    // adapter allocating: it plays at full gain, as one given the last point alone (a queue kept
    // 64 points: the last was dropped while the host took it as the plugin's value, and the
    // plugin played on at 0)
    let gain = ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    let transport = TransportView::stopped(SR);
    let a = EventSource::MidiDevice(0);
    let point = |frame: u32, value: f32| TimedEvent::new(frame, EventSource::Transport, 0, EventKind::Param { id: gain, value });
    let mut levels = Vec::new();
    for dense in [true, false] {
        // SAFETY: the module was described above.
        let loaded = unsafe { cache.load(&library.path) }.expect("load");
        let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
        let mut rt = synth.activate_for_rt(&spec()).expect("activate");
        let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
        let mut run = |rt: &mut rawdawg_plugin_host::vst3::Vst3Processor, events: &[TimedEvent]| {
            let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
            let mut ctx = ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events, transport: &transport };
            let ((), allocs) = rawdawg_rt::alloc_guard::measure_rt(|| rt.process(&mut ctx));
            assert_eq!(allocs, 0, "the adapter allocates nothing");
            (l.iter().map(|s| s * s).sum::<f32>() / BLOCK as f32).sqrt()
        };
        run(&mut rt, &[TimedEvent::note_on(0, a, 0, 1, 69, 0.8)]);
        let curve: Vec<TimedEvent> = if dense { (0..65u32).map(|k| point(k, if k == 64 { 1.0 } else { 0.0 })).collect() } else { vec![point(64, 1.0)] };
        if dense {
            for _ in 0..100 {
                assert!(rt.set_param(gain, 0.0));
            }
        }
        run(&mut rt, &curve);
        assert_eq!(rt.param(gain), Some(1.0), "dense {dense}: the host's value is the last point's");
        let mut level = 0.0f32;
        for _ in 0..40 {
            level = run(&mut rt, &[]);
        }
        levels.push(level);
    }
    assert!(levels[1] > 0.01, "A4 sounds at full gain: {levels:?}");
    assert!((levels[0] - levels[1]).abs() <= 0.01 * levels[1], "the dense curve leaves the plugin at its last point, as the last point alone: {levels:?}");
}

/// Review 6385555528: a hosted synth holding A4 is given 5 000 writes of its master gain at 0
/// between two blocks (more than a queue of writes held: 512 for CLAP, 4 096 for VST3), then one
/// at 1. Each write is admitted and the host reads 1 back; the plugin gets 1, and plays at full
/// gain as one given that write alone, without the adapter allocating (the writes past the queue
/// were refused while the host took them as the plugin's value, and the plugin played on at 0).
/// `saturated` false is the reference: gain 1 given as an event of the block (its default is
/// -10 dB, 1 is +12 dB).
fn queued_writes_reach_the_plugin_at_their_latest_value(format: &str, rt: &mut dyn Processor, saturated: bool) -> f32 {
    let gain = ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
    let mut run = |rt: &mut dyn Processor, events: &[TimedEvent]| {
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events, transport: &transport };
        let ((), allocs) = rawdawg_rt::alloc_guard::measure_rt(|| rt.process(&mut ctx));
        assert_eq!(allocs, 0, "{format}: the adapter allocates nothing");
        (l.iter().map(|s| s * s).sum::<f32>() / BLOCK as f32).sqrt()
    };
    run(rt, &[TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 69, 0.8)]);
    let events = if saturated {
        for _ in 0..5_000 {
            assert!(rt.set_param(gain, 0.0), "{format}: a write is admitted");
        }
        assert!(rt.set_param(gain, 1.0), "{format}: the last write is admitted");
        assert_eq!(rt.param(gain), Some(1.0), "{format}: the host reads the last write back");
        vec![]
    } else {
        vec![TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: gain, value: 1.0 })]
    };
    let mut level = run(rt, &events);
    for _ in 0..40 {
        level = run(rt, &[]);
    }
    level
}

#[test]
fn clap_queued_parameter_writes_reach_the_plugin_at_their_latest_value() {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    let mut levels = Vec::new();
    for saturated in [true, false] {
        // SAFETY: the module passed the description above.
        let loaded = unsafe { cache.load(&library.path) }.expect("load");
        let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
        let mut rt = synth.activate_for_rt(&spec()).expect("activate");
        levels.push(queued_writes_reach_the_plugin_at_their_latest_value("CLAP", &mut rt, saturated));
    }
    assert!(levels[1] > 0.01, "CLAP: A4 sounds at full gain: {levels:?}");
    assert!((levels[0] - levels[1]).abs() <= 0.01 * levels[1], "CLAP: the plugin got the last write: {levels:?}");
}

#[test]
fn vst3_queued_parameter_writes_reach_the_plugin_at_their_latest_value() {
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    let mut levels = Vec::new();
    for saturated in [true, false] {
        // SAFETY: the module was described above.
        let loaded = unsafe { cache.load(&library.path) }.expect("load");
        let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
        let mut rt = synth.activate_for_rt(&spec()).expect("activate");
        levels.push(queued_writes_reach_the_plugin_at_their_latest_value("VST3", &mut rt, saturated));
    }
    assert!(levels[1] > 0.01, "VST3: A4 sounds at full gain: {levels:?}");
    assert!((levels[0] - levels[1]).abs() <= 0.01 * levels[1], "VST3: the plugin got the last write: {levels:?}");
}

/// Review 6385706150: a hosted synth holding A4 is given a write of its master gain at 1 between
/// two blocks (a bypassed insert's automation: no block processed it), then a compatible plan
/// takes the running plugin over (`migrate_from`). The replacement reads 1 back and delivers it
/// in its first block, without allocating: the plugin plays at full gain, as one given gain 1 as
/// an event of that block (the write stayed in the retired plan: the replacement read the old
/// value back and the plugin played on at its default). `queued` false is the reference.
fn queued_writes_go_on_with_the_running_plugin(format: &str, old: &mut dyn Processor, new: &mut dyn Processor, queued: bool) -> f32 {
    let gain = ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
    let mut run = |rt: &mut dyn Processor, events: &[TimedEvent]| {
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events, transport: &transport };
        let ((), allocs) = rawdawg_rt::alloc_guard::measure_rt(|| rt.process(&mut ctx));
        assert_eq!(allocs, 0, "{format}: the adapter allocates nothing");
        (l.iter().map(|s| s * s).sum::<f32>() / BLOCK as f32).sqrt()
    };
    run(old, &[TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 69, 0.8)]);
    let events = if queued {
        assert!(old.set_param(gain, 1.0), "{format}: the write is admitted");
        vec![]
    } else {
        vec![TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: gain, value: 1.0 })]
    };
    let ((), allocs) = rawdawg_rt::alloc_guard::measure_rt(|| new.migrate_from(old));
    assert_eq!(allocs, 0, "{format}: the migration allocates nothing");
    if queued {
        assert_eq!(new.param(gain), Some(1.0), "{format}: the replacement reads the write back");
    }
    let mut level = run(new, &events);
    for _ in 0..40 {
        level = run(new, &[]);
    }
    level
}

#[test]
fn clap_queued_parameter_writes_go_on_with_the_running_plugin() {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    let mut levels = Vec::new();
    for queued in [true, false] {
        // SAFETY: the module passed the description above.
        let loaded = unsafe { cache.load(&library.path) }.expect("load");
        let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
        let mut old = synth.activate_for_rt(&spec()).expect("activate");
        let mut new = synth.activate_for_rt(&spec()).expect("a carrying shell");
        levels.push(queued_writes_go_on_with_the_running_plugin("CLAP", &mut old, &mut new, queued));
    }
    assert!(levels[1] > 0.01, "CLAP: A4 sounds at full gain: {levels:?}");
    assert!((levels[0] - levels[1]).abs() <= 0.01 * levels[1], "CLAP: the replacement delivered the write: {levels:?}");
}

#[test]
fn vst3_queued_parameter_writes_go_on_with_the_running_plugin() {
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    let mut levels = Vec::new();
    for queued in [true, false] {
        // SAFETY: the module was described above.
        let loaded = unsafe { cache.load(&library.path) }.expect("load");
        let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
        let mut old = synth.activate_for_rt(&spec()).expect("activate");
        let mut new = synth.activate_for_rt(&spec()).expect("a carrying shell");
        levels.push(queued_writes_go_on_with_the_running_plugin("VST3", &mut old, &mut new, queued));
    }
    assert!(levels[1] > 0.01, "VST3: A4 sounds at full gain: {levels:?}");
    assert!((levels[0] - levels[1]).abs() <= 0.01 * levels[1], "VST3: the replacement delivered the write: {levels:?}");
}

/// Review 6366749168 (3): a held C4 through a note stage, then a choke of it sent live, then its
/// key-up. The stage takes the choke as the key's end (the key-up reaches nothing after it), so
/// the plugin must get it: as a choke in CLAP, which cuts the note at once, as a note-off in VST3,
/// which has none (the release plays, then nothing sounds).
fn a_choke_through_a_note_stage_ends_the_hosted_note(format: &str, rt: &mut dyn Processor, delivered: &mut Delivered, cut: bool) {
    let transport = TransportView::stopped(SR);
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    let mut run = |rt: &mut dyn Processor, stage: &mut Stage, input: &[TimedEvent]| {
        let events = stage.run(input, false).to_vec();
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        rt.process(&mut ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events: &events, transport: &transport });
        l.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    };
    let a = EventSource::MidiDevice(0);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id.0 == rawdawg_synthesizer::params::AMP_RELEASE).unwrap();
    let release = TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(d.id.0), value: d.to_normalized(0.5) });
    for by_pitch in [false, true] {
        let what = format!("{format}, the attack by its pitch {by_pitch}");
        let id = if by_pitch { rawdawg_types::events::pitch_note_id(60) } else { 7 };
        let mut stage = Stage::new();
        run(rt, &mut stage, &[release, TimedEvent::note_on(0, a, 0, id, 60, 0.8)]);
        let sent = delivered(rt).iter().find(|n| n.0 && n.1 == 60).expect("the C4").2;
        let mut heard = 0.0f32;
        for _ in 0..20 {
            heard = run(rt, &mut stage, &[]);
        }
        assert!(heard > 0.01, "{what}: C4 sounds");
        run(rt, &mut stage, &[TimedEvent::new(0, a, 0, EventKind::NoteChoke { note_id: id, pitch: 60 })]);
        let ends: Vec<(i16, i32)> = delivered(rt).iter().filter(|n| !n.0).map(|n| (n.1, n.2)).collect();
        assert_eq!(ends, [(60, sent)], "{what}: the plugin gets the end of that note");
        run(rt, &mut stage, &[TimedEvent::note_off(0, a, 0, id, 60)]);
        // a choke is silent within a few blocks; a release (0.5 s) within 100
        for _ in 0..if cut { 8 } else { 100 } {
            heard = run(rt, &mut stage, &[]);
        }
        assert!(heard < 1e-4, "{what}: nothing sounds after: {heard}");
    }
}

#[test]
fn clap_a_choke_through_a_note_stage_ends_the_hosted_note() {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
    assert!(synth.use_clap_dialect_only());
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    a_choke_through_a_note_stage_ends_the_hosted_note(
        "CLAP",
        &mut rt,
        &mut |p| {
            let clap = p.as_any_mut().downcast_mut::<rawdawg_plugin_host::clap::ClapProcessor>().expect("CLAP");
            clap.delivered_notes().into_iter().map(|n| (n.0 == "on", n.2, n.3)).collect()
        },
        true,
    );
}

#[test]
fn vst3_a_choke_through_a_note_stage_ends_the_hosted_note() {
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    // SAFETY: the module was described above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    a_choke_through_a_note_stage_ends_the_hosted_note(
        "VST3",
        &mut rt,
        &mut |p| {
            let vst3 = p.as_any_mut().downcast_mut::<rawdawg_plugin_host::vst3::Vst3Processor>().expect("VST3");
            let on = vst3::Steinberg::Vst::Event_::EventTypes_::kNoteOnEvent as u16;
            vst3.delivered_notes().into_iter().map(|n| (n.0 == on, n.2, n.3)).collect()
        },
        false,
    );
}

/// Review 6404863106 (2): A's C4 (id 7) and its key-up, then B's C4, then a late choke of A's id
/// 7, through a note stage told what the plugin keeps. With CLAP notes the choke names A's note
/// alone; with MIDI only it would be a note-off of C4, which ends B's note: it is not sent. B's C4
/// sounds on to its own key-up either way.
#[test]
fn clap_a_late_choke_never_ends_another_senders_note_on_its_key() {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let transport = TransportView::stopped(SR);
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    for midi_only in [false, true] {
        let mut synth = ClapInstance::new(loaded.clone(), &desc).expect("instantiate");
        if midi_only {
            assert!(synth.use_midi_dialect());
        } else {
            assert!(synth.use_clap_dialect_only());
        }
        let mut rt = synth.activate_for_rt(&spec()).expect("activate");
        assert_eq!(rt.addresses_notes_by_id(), !midi_only);
        let mut stage = NoteStage::new();
        stage.set_receiver_keeps_note_ids(rt.addresses_notes_by_id());
        let mut out = Vec::with_capacity(NoteStage::delivery_bound(8));
        let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
        let mut run = |rt: &mut dyn Processor, input: &[TimedEvent]| {
            stage.run_into(input, false, &mut out);
            let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
            rt.process(&mut ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events: &out, transport: &transport });
            l.iter().fold(0.0f32, |m, s| m.max(s.abs()))
        };
        run(&mut rt, &[TimedEvent::note_on(0, a, 0, 7, 60, 0.8)]);
        run(&mut rt, &[TimedEvent::note_off(0, a, 0, 7, 60)]);
        for _ in 0..80 {
            run(&mut rt, &[]);
        }
        run(&mut rt, &[TimedEvent::note_on(0, b, 0, 9, 60, 0.8)]);
        run(&mut rt, &[TimedEvent::new(0, a, 0, EventKind::NoteChoke { note_id: 7, pitch: 60 })]);
        let mut heard = 0.0f32;
        for _ in 0..40 {
            heard = run(&mut rt, &[]);
        }
        assert!(heard > 0.01, "MIDI only {midi_only}: B's C4 sounds on");
        run(&mut rt, &[TimedEvent::note_off(0, b, 0, 9, 60)]);
        for _ in 0..80 {
            heard = run(&mut rt, &[]);
        }
        assert!(heard < 1e-4, "MIDI only {midi_only}: and ends at its key-up: {heard}");
    }
}

/// Review 6405504064 (2): C4 under id 7 with a long release, its key-up, then a choke of id 7 on
/// any key (`ANY_KEY`) through a note stage: the hosted synth gets CLAP's key wildcard and cuts
/// C4's release.
#[test]
fn clap_a_late_choke_by_id_on_any_key_cuts_the_hosted_notes_release() {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
    assert!(synth.use_clap_dialect_only());
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    let transport = TransportView::stopped(SR);
    let a = EventSource::MidiDevice(0);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id.0 == rawdawg_synthesizer::params::AMP_RELEASE).unwrap();
    let release = TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(d.id.0), value: d.to_normalized(2.0) });
    for choke in [false, true] {
        rt.reset();
        let mut stage = NoteStage::new();
        stage.set_receiver_keeps_note_ids(rt.addresses_notes_by_id());
        let mut out = Vec::with_capacity(NoteStage::delivery_bound(8));
        let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
        let mut run = |rt: &mut dyn Processor, input: &[TimedEvent]| {
            stage.run_into(input, false, &mut out);
            let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
            rt.process(&mut ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events: &out, transport: &transport });
            l.iter().fold(0.0f32, |m, s| m.max(s.abs()))
        };
        run(&mut rt, &[release, TimedEvent::note_on(0, a, 0, 7, 60, 0.8)]);
        for _ in 0..20 {
            run(&mut rt, &[]);
        }
        run(&mut rt, &[TimedEvent::note_off(0, a, 0, 7, 60)]);
        let late = if choke { vec![TimedEvent::new(0, a, 0, EventKind::NoteChoke { note_id: 7, pitch: rawdawg_types::events::ANY_KEY })] } else { vec![] };
        run(&mut rt, &late);
        let mut heard = 0.0f32;
        for _ in 0..10 {
            heard = run(&mut rt, &[]);
        }
        assert_eq!(heard < 1e-4, choke, "choke {choke}: {heard}");
    }
}

/// Review 6415184228 (1): the hosted rawDAWg CLAP synth arpeggiating C4 with Latch on; C4's
/// key-up, then a release the plugin is never told (a cancellation of the transport, or All Sound
/// Off for a plugin that takes CLAP notes), then the note's late choke through the note stage:
/// the choke reaches the plugin and stops the arpeggio. Without it the arpeggio would play on.
#[test]
fn clap_a_late_choke_after_a_release_the_plugin_never_got_stops_its_arpeggio() {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let transport = TransportView::stopped(SR);
    let t = EventSource::Transport;
    let param = |id: u32, v: f32| TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(id), value: v });
    let cancel = TimedEvent::new(0, t, 0, EventKind::AllNotesOff { source: Some(t) });
    let sound_off = TimedEvent::new(0, t, 0, EventKind::Control { cc: 120, value: 0.0 });
    for (what, between) in [("a cancellation", cancel), ("All Sound Off", sound_off)] {
        for choke in [false, true] {
            let mut synth = ClapInstance::new(loaded.clone(), &desc).expect("instantiate");
            assert!(synth.use_clap_dialect_only());
            let mut rt = synth.activate_for_rt(&spec()).expect("activate");
            let mut stage = NoteStage::new();
            stage.set_receiver_keeps_note_ids(rt.addresses_notes_by_id());
            let mut out = Vec::with_capacity(NoteStage::delivery_bound(8));
            let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
            let mut run = |rt: &mut dyn Processor, input: &[TimedEvent]| {
                stage.run_into(input, false, &mut out);
                let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
                rt.process(&mut ProcessContext { audio: AudioBlock::output_only(BLOCK, &mut outs), events: &out, transport: &transport });
                l.iter().fold(0.0f32, |m, s| m.max(s.abs()))
            };
            run(&mut rt, &[param(rawdawg_synthesizer::arp::P_ON, 1.0), param(rawdawg_synthesizer::arp::P_LATCH, 1.0), TimedEvent::note_on(0, t, 0, 7, 60, 0.8)]);
            run(&mut rt, &[TimedEvent::note_off(0, t, 0, 7, 60)]);
            run(&mut rt, &[between]);
            let late = if choke { vec![TimedEvent::new(0, t, 0, EventKind::NoteChoke { note_id: 7, pitch: 60 })] } else { vec![] };
            run(&mut rt, &late);
            let mut heard = 0.0f32;
            for _ in 0..200 {
                heard = heard.max(run(&mut rt, &[]));
            }
            assert_eq!(heard < 1e-4, choke, "{what}, choke {choke}: {heard}");
        }
    }
}

/// A device's note at each velocity a MIDI input's velocity setting (ADR 0023) can make of a key
/// press sounds in the hosted synth as in the native one.
fn plays_every_velocity_as_the_native_one(format: &str, hosted: &mut dyn Processor) {
    let device = EventSource::MidiDevice(0);
    let note = |velocity: u8| -> Timeline {
        let on = EventKind::NoteOn { note_id: 1, pitch: 60, velocity: f32::from(velocity) / 127.0 };
        vec![(0, TimedEvent::new(0, device, 0, on)), (60, TimedEvent::new(0, device, 0, EventKind::NoteOff { note_id: 1, pitch: 60 }))]
    };
    let mut quieter = 0.0;
    for velocity in [1, 40, 80, 127] {
        hosted.reset();
        let got = render_scenario(hosted, note(velocity));
        let reference = render_scenario(native().as_mut(), note(velocity));
        let d = max_diff(&got, &reference);
        assert!(d < 1e-5, "{format}: velocity {velocity} as in the native synth (max diff {d})");
        let peak = got.iter().fold(0.0f32, |p, v| p.max(v.abs()));
        assert!(peak > quieter * 1.05, "{format}: velocity {velocity} is louder than the one before: {peak} after {quieter}");
        quieter = peak;
    }
}

#[test]
fn clap_a_hosted_instrument_plays_every_velocity_as_the_native_one() {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    let mut cache = ModuleCache::default();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    plays_every_velocity_as_the_native_one("CLAP", &mut rt);
}

#[test]
fn vst3_a_hosted_instrument_plays_every_velocity_as_the_native_one() {
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    let mut cache = Vst3ModuleCache::default();
    // SAFETY: the module was described above.
    let loaded = unsafe { cache.load(&library.path) }.expect("load");
    let mut synth = Vst3Instance::new(loaded, &desc).expect("instantiate");
    let mut rt = synth.activate_for_rt(&spec()).expect("activate");
    plays_every_velocity_as_the_native_one("VST3", &mut rt);
}
