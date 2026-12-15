//! SYN-11, T-ARP: the exported synth arpeggiates as the native one. rawDAWg hosts its own CLAP and
//! VST3 modules and gives them and `native.synth` the same events and the same transport (block by
//! block: that is what both formats are told), and compares the sound.

use rawdawg_dsp::math::peak;
use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, TransportSegment, TransportView};
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_plugin_host::clap::{ClapInstance, ModuleCache};
use rawdawg_plugin_host::vst3::{Vst3Instance, Vst3ModuleCache, describe_vst3_module};
use rawdawg_synthesizer::arp::{ArpSettings, Mode, P_LATCH, P_ON, P_RATE, Rate};
use rawdawg_synthesizer::{Patch, Synth};
use rawdawg_types::ParamId;
use rawdawg_types::events::{EventKind, EventSource, TimedEvent, sort_events};
use std::path::PathBuf;

const SR: f64 = 48_000.0;
const MAX: usize = 1024;

fn built_module(package: &str, stem: &str) -> PathBuf {
    let status = std::process::Command::new(env!("CARGO")).args(["build", "-q", "-p", package]).status().expect("cargo build");
    assert!(status.success());
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    dir.join(if cfg!(target_os = "windows") { format!("{stem}.dll") } else { format!("lib{stem}.so") })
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
    PrepareSpec::new(SR, MAX, BusLayout::Stereo)
}

fn clap(midi_only: bool) -> ClapInstance {
    let module = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&module) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.plugin_id == "rawdawg.synth").expect("synth").clone();
    // SAFETY: the module passed the description above.
    let loaded = unsafe { Box::leak(Box::<ModuleCache>::default()).load(&library.path) }.expect("load");
    let mut synth = ClapInstance::new(loaded, &desc).expect("instantiate");
    if midi_only {
        assert!(synth.use_midi_dialect());
    }
    synth
}

fn vst3() -> Vst3Instance {
    let bundle = vst3_bundle();
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&bundle) }.expect("describe");
    let desc = library.plugins.iter().find(|p| p.name == "rawDAWg Synth").expect("synth").clone();
    // SAFETY: the module was described above.
    let loaded = unsafe { Box::leak(Box::<Vst3ModuleCache>::default()).load(&library.path) }.expect("load");
    Vst3Instance::new(loaded, &desc).expect("instantiate")
}

/// `f` with the exported synth hosted as CLAP (CLAP notes, then MIDI only) and as VST3.
fn for_each_format(mut f: impl FnMut(&str, &mut dyn FnMut(&[u8]), &mut dyn Processor)) {
    for midi_only in [false, true] {
        let mut inst = clap(midi_only);
        let mut rt = inst.activate_for_rt(&spec()).expect("activate");
        f(if midi_only { "CLAP (MIDI only)" } else { "CLAP" }, &mut |state| inst.load_plugin_state(state).expect("load"), &mut rt);
    }
    let mut inst = vst3();
    let mut rt = inst.activate_for_rt(&spec()).expect("activate");
    f("VST3", &mut |state| inst.load_plugin_state(state, None).expect("load"), &mut rt);
}

fn native() -> Synth {
    let mut s = Synth::new(Patch::default());
    s.prepare(&spec()).unwrap();
    s
}

/// One block: how long, where the transport is (`None`: stopped), its tempo, the events.
#[derive(Clone)]
struct Block {
    frames: usize,
    position: Option<f64>,
    bpm: f64,
    events: Vec<TimedEvent>,
}

fn play(p: &mut dyn Processor, blocks: &[Block]) -> Vec<f32> {
    let (mut l, mut r) = (vec![0.0f32; MAX], vec![0.0f32; MAX]);
    let mut out = Vec::new();
    for b in blocks {
        let segments = [TransportSegment { offset: 0, position_quarters: b.position.unwrap_or(0.0), tempo_bpm: b.bpm }];
        let transport = TransportView {
            playing: b.position.is_some(),
            position_quarters: b.position.unwrap_or(0.0),
            tempo_bpm: b.bpm,
            segments: if b.position.is_some() { &segments } else { &[] },
            ..TransportView::stopped(SR)
        };
        let mut events = b.events.clone();
        sort_events(&mut events);
        let mut outs: [&mut [f32]; 2] = [&mut l[..b.frames], &mut r[..b.frames]];
        p.process(&mut ProcessContext { audio: AudioBlock::output_only(b.frames, &mut outs), events: &events, transport: &transport });
        out.extend_from_slice(&l[..b.frames]);
    }
    out
}

const DEV: EventSource = EventSource::MidiDevice(0);

fn param(frame: u32, id: u32, value: f32) -> TimedEvent {
    TimedEvent::new(frame, EventSource::Transport, 0, EventKind::Param { id: ParamId(id), value })
}

fn panic_at(frame: u32) -> TimedEvent {
    TimedEvent::new(frame, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })
}

/// Blocks of varying size with a host's transport: play at 120 BPM, a tempo change, a loop back, a
/// seek, stop, play again; with a chord that changes, the rate automated, the pedal (`pedal`: VST3
/// is sent none), and the arpeggiator switched off and on.
fn performance(pedal: bool) -> Vec<Block> {
    let mut rng = 77u64;
    let mut below = |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    let norm = |id: u32, s: ArpSettings| s.normalized(id).unwrap();
    // (a velocity MIDI's seven bits hold)
    let on = |id: u32, pitch: u8| TimedEvent::note_on(0, DEV, 0, id, pitch, 100.0 / 127.0);
    let off = |id: u32, pitch: u8| TimedEvent::note_off(0, DEV, 0, id, pitch);
    let cc = |cc: u8, value: f32| TimedEvent::new(0, DEV, 0, EventKind::Control { cc, value });
    let mut blocks = Vec::new();
    let (mut position, mut bpm) = (0.0f64, 120.0);
    for b in 0..900usize {
        let frames = 1 + below(MAX as u64) as usize;
        let mut events = match b {
            0 => vec![param(0, P_ON, 1.0), param(0, rawdawg_synthesizer::arp::P_OCTAVES, 1.0 / 3.0)],
            1 => vec![on(1, 57), on(2, 60), on(3, 64)],
            150 => vec![param(0, P_RATE, norm(P_RATE, ArpSettings { rate: Rate::SixteenthTriplet, ..Default::default() }))],
            250 => vec![off(2, 60), on(4, 62)],
            300 if pedal => vec![cc(64, 1.0)],
            310 => vec![off(1, 57), off(3, 64)],
            380 if pedal => vec![cc(64, 0.0)],
            400 => vec![param(0, rawdawg_synthesizer::arp::P_MODE, norm(rawdawg_synthesizer::arp::P_MODE, ArpSettings { mode: Mode::Random, ..Default::default() })), on(5, 69)],
            500 => vec![param(0, P_ON, 0.0), on(6, 50)],
            560 => vec![param(0, P_ON, 1.0)],
            700 => vec![off(4, 62), off(5, 69), off(6, 50)],
            _ => vec![],
        };
        let at = below(frames as u64) as u32;
        events.iter_mut().for_each(|e| e.frame = at);
        match b {
            200 => bpm = 93.7,
            350 => position = 1.0,
            450 => position = 17.3,
            _ => {}
        }
        let playing = !(480..600).contains(&b);
        blocks.push(Block { frames, position: playing.then_some(position), bpm, events });
        if playing {
            position += frames as f64 * bpm / (60.0 * SR);
        }
    }
    blocks
}

#[test]
fn the_exported_synth_plays_the_arpeggio_of_the_native_one_given_the_same_events_and_transport() {
    for_each_format(|format, _, hosted| {
        let blocks = performance(format != "VST3");
        let want = play(&mut native(), &blocks);
        assert!(peak(&want[..100_000]) > 0.05);
        let got = play(hosted, &blocks);
        let first = got.iter().zip(&want).position(|(a, b)| (a - b).abs() > 1e-5);
        assert_eq!(first, None, "{format}: differs from frame {first:?} of {}", want.len());
        assert_eq!(peak(&got[got.len() - 4096..]), 0.0, "{format}: nothing hangs");
    });
}

fn steady(n: usize, first: Vec<TimedEvent>) -> Vec<Block> {
    (0..n).map(|b| Block { frames: 512, position: None, bpm: 120.0, events: if b == 0 { first.clone() } else { vec![] } }).collect()
}

fn latched_chord() -> Vec<Block> {
    let on = |id: u32, pitch: u8| TimedEvent::note_on(1, DEV, 0, id, pitch, 0.8);
    let off = |id: u32, pitch: u8| TimedEvent::note_off(0, DEV, 0, id, pitch);
    let mut v = steady(4, vec![param(0, P_ON, 1.0), param(0, P_LATCH, 1.0), on(1, 60), on(2, 64)]);
    v.extend(steady(100, vec![off(1, 60), off(2, 64)]));
    v
}

#[test]
fn a_panic_stops_a_latched_arpeggio_in_the_hosted_synth_and_a_key_after_it_plays() {
    for_each_format(|format, _, hosted| {
        let out = play(hosted, &latched_chord());
        assert!(peak(&out[40_000..]) > 0.05, "{format}: latched");
        let quiet = play(hosted, &steady(200, vec![panic_at(200)]));
        assert!(peak(&quiet[200..]) == 0.0, "{format}: silent from the panic's frame");
        let key = TimedEvent::note_on(300, DEV, 0, 9, 72, 0.8);
        let out = play(hosted, &steady(40, vec![panic_at(200), key]));
        assert!(out[200..300].iter().all(|s| *s == 0.0) && peak(&out[15_000..]) > 0.05, "{format}: the key after it arpeggiates");
        play(hosted, &steady(1, vec![panic_at(0)]));
    });
}

#[test]
fn a_preset_loaded_into_the_playing_plugin_brings_its_arpeggiator_and_keeps_a_latched_chord() {
    let preset = |arp: ArpSettings| Patch { arp, ..Patch::default() }.to_json();
    for_each_format(|format, load, hosted| {
        play(hosted, &latched_chord());
        // another arpeggiator: the latched chord goes on with it, as in the native synth
        load(&preset(ArpSettings { on: true, latch: true, rate: Rate::Eighth, octaves: 2, ..Default::default() }));
        let out = play(hosted, &steady(200, vec![]));
        assert!(peak(&out[60_000..]) > 0.05, "{format}: it plays on");
        // an older preset, without one: off
        let old = String::from_utf8(Patch::default().to_json()).unwrap();
        assert!(!old.contains("\"arp\""));
        load(old.as_bytes());
        let out = play(hosted, &steady(200, vec![]));
        assert_eq!(peak(&out[40_000..]), 0.0, "{format}: no arpeggiator, nothing sounds");
        play(hosted, &steady(1, vec![panic_at(0)]));
        let out = play(hosted, &steady(60, vec![TimedEvent::note_on(0, DEV, 0, 20, 60, 0.8)]));
        assert!(peak(&out[25_000..]) > 0.05, "{format}: and a key is held, not stepped");
        play(hosted, &steady(60, vec![TimedEvent::note_off(0, DEV, 0, 20, 60)]));
    });
}

#[test]
fn the_plugins_saved_state_holds_the_arpeggiator_the_host_set() {
    let set = [param(0, P_ON, 1.0), param(0, P_LATCH, 1.0), param(0, P_RATE, 0.0)];
    let check = |format: &str, state: Vec<u8>| {
        let arp = Patch::from_json(&state).expect("a patch").arp;
        assert_eq!(arp, ArpSettings { on: true, latch: true, rate: Rate::Whole, ..Default::default() }, "{format}");
    };
    let mut c = clap(false);
    let mut rt = c.activate_for_rt(&spec()).unwrap();
    play(&mut rt, &steady(2, set.to_vec()));
    check("CLAP", c.plugin_state().unwrap());
    let mut v = vst3();
    let mut rt = v.activate_for_rt(&spec()).unwrap();
    play(&mut rt, &steady(2, set.to_vec()));
    check("VST3", v.plugin_state().unwrap().0);
}
