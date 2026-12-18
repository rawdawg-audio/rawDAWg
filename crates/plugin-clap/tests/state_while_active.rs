//! Issue #84: what a host changes and loads while the exported plugin is active. A parameter the
//! host moves is in the state it saves and the value it asks for; a state it loads is heard from
//! the next block, without a restart and without allocating on the audio thread, and a host that
//! keeps parameter values is told to read them again. A state with another latency waits for the
//! host's restart.

use clack_extensions::latency::{HostLatency, HostLatencyImpl, PluginLatency};
use clack_extensions::params::{HostParams, HostParamsImplMainThread, HostParamsImplShared, ParamClearFlags, ParamRescanFlags, PluginParams};
use clack_extensions::state::PluginState;
use clack_host::events::event_types::*;
use clack_host::prelude::*;
use rawdawg_clap::{RawdawgEntry, SYNTH_CLAP_ID, WRAP_BYPASS, WRAP_MIX};
use rawdawg_dsp::analysis::dominant_frequency;
use rawdawg_effects::dynamics::limiter;
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_synthesizer::{Patch, params};
use rawdawg_types::ParamId;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

/// Counts the plugin's requests to restart it, and to process it.
struct Shared {
    restarts: Arc<AtomicU32>,
    processes: Arc<AtomicU32>,
}
impl<'a> SharedHandler<'a> for Shared {
    fn request_restart(&self) {
        self.restarts.fetch_add(1, Ordering::Relaxed);
    }
    fn request_process(&self) {
        self.processes.fetch_add(1, Ordering::Relaxed);
    }
    fn request_callback(&self) {}
}
impl HostParamsImplShared for Shared {
    fn request_flush(&self) {}
}
/// Counts the plugin's requests to read the parameter values again, and its latency changes.
struct MainThread {
    rescans: Arc<AtomicU32>,
    latency_changes: Arc<AtomicU32>,
}
impl<'a> MainThreadHandler<'a> for MainThread {}
impl HostParamsImplMainThread for MainThread {
    fn rescan(&self, flags: ParamRescanFlags) {
        if flags.contains(ParamRescanFlags::VALUES) {
            self.rescans.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn clear(&self, _: ClapId, _: ParamClearFlags) {}
}
impl HostLatencyImpl for MainThread {
    fn changed(&self) {
        self.latency_changes.fetch_add(1, Ordering::Relaxed);
    }
}
struct Host;
impl HostHandlers for Host {
    type Shared<'a> = Shared;
    type MainThread<'a> = MainThread;
    type AudioProcessor<'a> = ();
    fn declare_extensions(builder: &mut HostExtensions<Self>, _: &Self::Shared<'_>) {
        builder.register::<HostParams>().register::<HostLatency>();
    }
}

const SR: f64 = 48_000.0;
const BLOCK: usize = 512;

struct Rig {
    instance: PluginInstance<Host>,
    audio: Option<StartedPluginAudioProcessor<Host>>,
    restarts: Arc<AtomicU32>,
    processes: Arc<AtomicU32>,
    rescans: Arc<AtomicU32>,
    latency_changes: Arc<AtomicU32>,
    /// What the last block returned.
    status: Option<ProcessStatus>,
    /// The delay the host compensates: read at the start, then again only when the plugin says
    /// its latency changed.
    compensation: u32,
    compensated_at: u32,
    /// Parameter values as a host that keeps them has them: read once, then again only when the
    /// plugin asks for a rescan.
    cache: HashMap<u32, f64>,
    cached_at: u32,
    allocs: u64,
}

impl Rig {
    fn new(id: &str) -> Self {
        let entry = PluginEntry::load_from_clack::<RawdawgEntry>(c"/test").unwrap();
        let info = HostInfo::new("test", "rawDAWg", "https://github.com/rawdawg-audio/rawDAWg", "0.1.0").unwrap();
        let (restarts, rescans, latency_changes) = (Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)));
        let processes = Arc::new(AtomicU32::new(0));
        let (r, p, v, l) = (restarts.clone(), processes.clone(), rescans.clone(), latency_changes.clone());
        let id = std::ffi::CString::new(id).unwrap();
        let instance = PluginInstance::<Host>::new(|_| Shared { restarts: r, processes: p }, |_| MainThread { rescans: v, latency_changes: l }, &entry, &id, &info).unwrap();
        let mut rig = Self {
            instance,
            audio: None,
            restarts,
            processes,
            rescans,
            latency_changes,
            status: None,
            compensation: 0,
            compensated_at: 0,
            cache: HashMap::new(),
            cached_at: 0,
            allocs: 0,
        };
        rig.activate();
        rig.compensation = rig.latency();
        rig
    }
    fn activate(&mut self) {
        let config = PluginAudioConfiguration { sample_rate: SR, min_frames_count: 1, max_frames_count: BLOCK as u32 };
        self.audio = Some(self.instance.activate(|_, _| (), config).unwrap().start_processing().unwrap());
    }
    /// What a host does when it honours `request_restart`.
    fn restart(&mut self) {
        let audio = self.audio.take().unwrap();
        self.instance.deactivate(audio.stop_processing());
        self.activate();
    }
    /// What a host does on a seek, for one: clear the plugin's processing state.
    fn reset(&mut self) {
        let audio = self.audio.as_mut().unwrap();
        let ((), n) = measure_rt(|| audio.reset());
        self.allocs += n;
    }
    /// The delay a host that refreshes it only when told compensates.
    fn compensation(&mut self) -> u32 {
        let changes = self.latency_changes.load(Ordering::Relaxed);
        if changes != self.compensated_at {
            self.compensated_at = changes;
            self.compensation = self.latency();
        }
        self.compensation
    }
    fn latency(&mut self) -> u32 {
        let h = self.instance.plugin_handle();
        h.get_extension::<PluginLatency>().unwrap().get(&h)
    }
    /// Blocks of `input` (both channels), the events in the first; the left output.
    fn run(&mut self, blocks: usize, input: f32, fill: impl FnOnce(&mut EventBuffer)) -> Vec<f32> {
        self.render(&vec![input; blocks * BLOCK], fill)
    }
    /// `input` (both channels; whole blocks), the events in the first block; the left output.
    fn render(&mut self, input: &[f32], fill: impl FnOnce(&mut EventBuffer)) -> Vec<f32> {
        let mut events = EventBuffer::new();
        fill(&mut events);
        let none = EventBuffer::new();
        let mut sent = EventBuffer::with_capacity(64);
        let mut out = Vec::new();
        for (b, block) in input.chunks(BLOCK).enumerate() {
            let (mut il, mut ir) = (block.to_vec(), block.to_vec());
            let (mut ol, mut or) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
            let (mut in_ports, mut out_ports) = (AudioPorts::with_capacity(2, 1), AudioPorts::with_capacity(2, 1));
            let ins = in_ports.with_input_buffers([AudioPortBuffer {
                latency: 0,
                channels: AudioPortBufferType::f32_input_only([il.as_mut_slice(), ir.as_mut_slice()].into_iter().map(InputChannel::variable)),
            }]);
            let mut outs =
                out_ports.with_output_buffers([AudioPortBuffer { latency: 0, channels: AudioPortBufferType::f32_output_only([ol.as_mut_slice(), or.as_mut_slice()].into_iter()) }]);
            let evs = InputEvents::from_buffer(if b == 0 { &events } else { &none });
            let mut sent = OutputEvents::from_buffer(&mut sent);
            let audio = self.audio.as_mut().unwrap();
            let (r, n) = measure_rt(|| audio.process(&ins, &mut outs, &evs, &mut sent, None, None));
            self.status = Some(r.unwrap());
            self.allocs += n;
            out.extend_from_slice(&ol);
        }
        out
    }
    fn value(&mut self, id: u32) -> f64 {
        let h = self.instance.plugin_handle();
        h.get_extension::<PluginParams>().unwrap().get_value(&h, ClapId::new(id)).unwrap()
    }
    /// The value as a caching host shows it.
    fn cached(&mut self, id: u32) -> f64 {
        let rescans = self.rescans.load(Ordering::Relaxed);
        if rescans != self.cached_at {
            self.cached_at = rescans;
            self.cache.clear();
        }
        if let Some(v) = self.cache.get(&id) {
            return *v;
        }
        let v = self.value(id);
        self.cache.insert(id, v);
        v
    }
    fn save(&mut self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let h = self.instance.plugin_handle();
        h.get_extension::<PluginState>().unwrap().save(&h, &mut bytes).unwrap();
        bytes
    }
    fn load(&mut self, bytes: &[u8]) {
        let h = self.instance.plugin_handle();
        h.get_extension::<PluginState>().unwrap().load(&h, &mut std::io::Cursor::new(bytes)).unwrap();
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(a) = self.audio.take() {
            self.instance.deactivate(a.stop_processing());
        }
    }
}

fn param(e: &mut EventBuffer, at: u32, id: u32, value: f64) {
    e.push(&ParamValueEvent::new(at, ClapId::new(id), Pckn::match_all(), value));
}

fn note(e: &mut EventBuffer, on: bool, id: u32) {
    let target = Pckn::new(0u16, 0u16, 69u16, id);
    if on {
        e.push(&NoteOnEvent::new(0, target, 0.9));
    } else {
        e.push(&NoteOffEvent::new(0, target, 0.0));
    }
}

#[test]
fn a_parameter_the_host_moves_while_active_is_saved_and_read_back() {
    let mut rig = Rig::new(SYNTH_CLAP_ID);
    // the last of a block's points counts, and later blocks' too
    rig.run(1, 0.0, |e| {
        param(e, 0, params::FILTER_RESONANCE, 0.9);
        param(e, 100, params::FILTER_RESONANCE, 0.25);
    });
    rig.run(1, 0.0, |e| param(e, 0, params::PORTAMENTO, 0.5));
    assert!((rig.value(params::FILTER_RESONANCE) - 0.25).abs() < 1e-6);
    let saved = Patch::from_json(&rig.save()).unwrap();
    assert!(saved.portamento_s > 0.0 && saved.filter.resonance > Patch::default().filter.resonance);
    assert_eq!(rig.allocs, 0);
    // an effect's own parameters and the wrapper's mix
    let mut fx = Rig::new("rawdawg.fx.reverb");
    fx.run(1, 0.1, |e| param(e, 0, WRAP_MIX, 0.5));
    assert!((fx.value(WRAP_MIX) - 0.5).abs() < 1e-6);
    let saved = fx.save();
    let mut other = Rig::new("rawdawg.fx.reverb");
    other.load(&saved);
    assert!((other.value(WRAP_MIX) - 0.5).abs() < 1e-6);
}

#[test]
fn a_state_loaded_while_active_is_heard_from_the_next_block_without_a_restart() {
    let mut rig = Rig::new(SYNTH_CLAP_ID);
    let heard = |rig: &mut Rig, id: u32| {
        let out = rig.run(40, 0.0, |e| note(e, true, id));
        rig.run(60, 0.0, |e| note(e, false, id));
        dominant_frequency(&out[4096..], SR)
    };
    assert!((heard(&mut rig, 1) - 440.0).abs() < 1.0);
    // a host's change before the load is not the loaded state's
    rig.run(1, 0.0, |e| param(e, 0, params::FILTER_RESONANCE, 0.9));
    let mut up = Patch::default();
    up.tuning.transpose_semitones = 12;
    rig.load(&up.to_json());
    assert!((heard(&mut rig, 2) - 880.0).abs() < 2.0);
    assert_eq!(Patch::from_json(&rig.save()).unwrap(), up);
    // many loads in a row, with blocks between some of them or none: the last one plays, at the
    // next block, with no further load and no restart
    for (i, semitones) in [1, 2, 3, 4, 5, 6, 7, 8, 9, -12].into_iter().enumerate() {
        let mut p = Patch::default();
        p.tuning.transpose_semitones = semitones;
        rig.load(&p.to_json());
        if i % 3 == 0 {
            rig.run(1, 0.0, |_| {});
        }
    }
    assert!((heard(&mut rig, 3) - 220.0).abs() < 1.0);
    assert_eq!(rig.restarts.load(Ordering::Relaxed), 0);
    assert_eq!(rig.allocs, 0, "the audio thread allocated and freed nothing");
}

#[test]
fn a_host_that_keeps_parameter_values_shows_the_state_it_loads() {
    let mut rig = Rig::new(SYNTH_CLAP_ID);
    let before = rig.cached(params::FILTER_RESONANCE);
    let mut p = Patch::default();
    p.filter.resonance = 0.8;
    rig.load(&p.to_json());
    let shown = rig.cached(params::FILTER_RESONANCE);
    assert_ne!(shown, before);
    assert_eq!(shown, rig.value(params::FILTER_RESONANCE));
    // inactive too
    let audio = rig.audio.take().unwrap();
    rig.instance.deactivate(audio.stop_processing());
    rig.load(&Patch::default().to_json());
    assert_eq!(rig.cached(params::FILTER_RESONANCE), before);
    rig.activate();
}

/// Where the loudest output sample of a unit impulse at frame 0 is, and its level.
fn impulse_response(rig: &mut Rig) -> (usize, f32) {
    let mut input = vec![0.0f32; BLOCK * 4];
    input[0] = 1.0;
    let out = rig.render(&input, |_| {});
    let (at, peak) = out.iter().enumerate().fold((0, 0.0f32), |best, (i, s)| if s.abs() > best.1 { (i, s.abs()) } else { best });
    // let the impulse leave the lookahead before the next measurement
    rig.run(4, 0.0, |_| {});
    (at, peak)
}

#[test]
fn a_state_with_another_latency_waits_for_the_restart_and_the_activation_keeps_its_own() {
    let mut rig = Rig::new("rawdawg.fx.limiter");
    let short = rig.latency();
    assert_eq!(short, 48, "1 ms at 48 kHz");
    assert_eq!(rig.compensation(), short);
    let (at, peak) = impulse_response(&mut rig);
    assert_eq!(at, short as usize);
    assert!(peak < 0.95, "limited to the ceiling: {peak}");
    // 10 ms of lookahead, bypassed
    let mut p = rawdawg_effects::make_effect(limiter::TYPE_ID, None).unwrap();
    p.set_param(ParamId(limiter::P_LOOKAHEAD), 1.0);
    let lookahead = rig.value(limiter::P_LOOKAHEAD);
    rig.load(&rawdawg_plugin_api::wrap::save_envelope(limiter::TYPE_ID, &p.save_state(), true, 1.0).unwrap());
    assert_eq!(rig.restarts.load(Ordering::Relaxed), 1, "the host is asked to restart");
    // the host has not restarted yet: the activation plays on as it was, latency and wrapper
    // values included, and its reported latency is still what is heard ...
    for _ in 0..3 {
        assert_eq!(rig.latency(), short);
        assert_eq!(rig.compensation(), short, "the host is not told of a latency the plugin does not have yet");
        let (at, peak) = impulse_response(&mut rig);
        assert_eq!(at, short as usize);
        assert!(peak < 0.95, "not bypassed yet: {peak}");
    }
    // ... also when the host moves the lookahead and then resets the plugin (review 6366749667):
    // the activation's lookahead is its latency, and only an activation changes it
    rig.run(1, 0.0, |e| param(e, 0, limiter::P_LOOKAHEAD, 10.0));
    rig.reset();
    assert_eq!(rig.latency(), short);
    let (at, peak) = impulse_response(&mut rig);
    assert_eq!(at, short as usize, "the wet path keeps the activation's delay through a reset");
    assert!(peak < 0.95, "not bypassed yet: {peak}");
    // ... while the host sees and saves the state it loaded
    assert_ne!(rig.cached(limiter::P_LOOKAHEAD), lookahead);
    assert_eq!(rig.cached(WRAP_BYPASS), 1.0);
    let saved = rawdawg_plugin_api::wrap::parse_state(limiter::TYPE_ID, &rig.save()).unwrap();
    let mut restored = rawdawg_effects::make_effect(limiter::TYPE_ID, None).unwrap();
    restored.load_state(&saved.processor).unwrap();
    assert_eq!((restored.param(ParamId(limiter::P_LOOKAHEAD)), saved.bypass), (Some(1.0), Some(true)));
    // the restart plays it
    rig.restart();
    let long = rig.latency();
    assert_eq!(long, 480, "10 ms at 48 kHz");
    // review 6382669581: the host is told during the activation that brings the new latency, so
    // one that keeps its compensation until told compensates what is heard
    assert_eq!(rig.latency_changes.load(Ordering::Relaxed), 1);
    assert_eq!(rig.compensation(), long);
    let (at, peak) = impulse_response(&mut rig);
    assert_eq!(at, long as usize, "bypassed: the dry signal delayed by the new latency");
    assert!((peak - 1.0).abs() < 1e-6, "bypassed: {peak}");
    // a restart that keeps the latency tells nothing
    rig.restart();
    assert_eq!(rig.latency_changes.load(Ordering::Relaxed), 1);
    assert_eq!(rig.allocs, 0);
}

#[test]
fn a_state_queued_before_one_that_waits_for_the_restart_never_plays() {
    // review 6365868331: A (same latency, bypassed), then B (10 ms, not bypassed), no block between
    let mut rig = Rig::new("rawdawg.fx.limiter");
    let limiter = || rawdawg_effects::make_effect(limiter::TYPE_ID, None).unwrap();
    let envelope = |p: &dyn rawdawg_dsp::processor::Processor, bypass| rawdawg_plugin_api::wrap::save_envelope(limiter::TYPE_ID, &p.save_state(), bypass, 1.0).unwrap();
    rig.load(&envelope(limiter().as_ref(), true));
    let mut b = limiter();
    b.set_param(ParamId(limiter::P_LOOKAHEAD), 1.0);
    rig.load(&envelope(b.as_ref(), false));
    assert_eq!(rig.restarts.load(Ordering::Relaxed), 1);
    // the host delays the restart: the activation plays on as it was, not bypassed
    for _ in 0..3 {
        let (at, peak) = impulse_response(&mut rig);
        assert_eq!(at, 48);
        assert!(peak < 0.95, "A is not playing: {peak}");
    }
    assert_eq!(rig.cached(WRAP_BYPASS), 0.0, "the host sees B");
    rig.restart();
    let (at, peak) = impulse_response(&mut rig);
    assert_eq!((at, peak < 0.95), (480, true), "B after the restart");
}

#[test]
fn a_loaded_state_starts_without_the_audio_from_before_the_load() {
    // review 6365868331: an impulse at the end of a block is still in the dry path's delay when a
    // bypassed state of the same latency is loaded; a fresh activation's dry path is empty
    let mut rig = Rig::new("rawdawg.fx.limiter");
    let mut input = vec![0.0f32; BLOCK];
    input[BLOCK - 1] = 1.0;
    rig.render(&input, |_| {});
    let state = rawdawg_effects::make_effect(limiter::TYPE_ID, None).unwrap().save_state();
    rig.load(&rawdawg_plugin_api::wrap::save_envelope(limiter::TYPE_ID, &state, true, 1.0).unwrap());
    let out = rig.run(2, 0.0, |_| {});
    let loudest = out.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert_eq!(loudest, 0.0, "nothing from before the load");
    // and the bypass plays from the first block after the load
    let (at, peak) = impulse_response(&mut rig);
    assert_eq!((at, peak), (48, 1.0));
}

#[test]
fn a_modulation_route_the_host_adds_to_a_loaded_patch_without_one_is_saved_and_read_back() {
    // review 6382669581: an Init patch has no routes; the host automates route 0's depth
    let mut rig = Rig::new(SYNTH_CLAP_ID);
    let init = Patch::default();
    assert!(init.mod_routes.is_empty());
    rig.load(&init.to_json());
    let depth = params::mod_param(0, params::MOD_DEPTH);
    let before = rig.value(depth);
    rig.run(1, 0.0, |e| param(e, 0, depth, 0.8));
    assert_ne!(before, 0.8);
    assert!((rig.value(depth) - 0.8).abs() < 1e-6, "read back: {}", rig.value(depth));
    let saved = Patch::from_json(&rig.save()).unwrap();
    assert_eq!(saved.mod_routes.len(), 1, "saved with the route");
    let mut played = rawdawg_synthesizer::Synth::default();
    rawdawg_dsp::processor::Processor::load_state(&mut played, &rig.save()).unwrap();
    assert!((rawdawg_dsp::processor::Processor::param(&played, ParamId(depth)).unwrap() - 0.8).abs() < 1e-6);
    // also while inactive, then active again
    let audio = rig.audio.take().unwrap();
    rig.instance.deactivate(audio.stop_processing());
    rig.load(&init.to_json());
    {
        let params = rig.instance.plugin_handle().get_extension::<PluginParams>().unwrap();
        let mut input = EventBuffer::new();
        param(&mut input, 0, depth, 0.6);
        let mut out = EventBuffer::new();
        let mut h = rig.instance.inactive_plugin_handle().unwrap();
        params.flush(&mut h, &InputEvents::from_buffer(&input), &mut OutputEvents::from_buffer(&mut out));
    }
    assert!((rig.value(depth) - 0.6).abs() < 1e-6, "inactive: {}", rig.value(depth));
    rig.activate();
    rig.run(1, 0.0, |e| param(e, 0, depth, 0.7));
    assert!((rig.value(depth) - 0.7).abs() < 1e-6, "active again: {}", rig.value(depth));
    assert_eq!(rig.allocs, 0);
}

#[test]
fn a_voice_count_the_activation_cannot_play_is_neither_read_back_nor_saved() {
    // review 6382669581: 8 voices, a restart (the voice pool is sized for 8), then 16 asked
    let mut rig = Rig::new(SYNTH_CLAP_ID);
    let voices = params::MAX_VOICES;
    rig.run(1, 0.0, |e| param(e, 0, voices, 7.0));
    assert_eq!(rig.value(voices), 7.0, "8 voices");
    rig.restart();
    rig.run(1, 0.0, |e| param(e, 0, voices, 15.0));
    assert_eq!(rig.value(voices), 7.0, "the activation plays 8, and the host reads 8");
    assert_eq!(Patch::from_json(&rig.save()).unwrap().max_voices, 8, "and saves 8");
    // fewer is played, read and saved
    rig.run(1, 0.0, |e| param(e, 0, voices, 3.0));
    assert_eq!(rig.value(voices), 3.0);
    assert_eq!(Patch::from_json(&rig.save()).unwrap().max_voices, 4);
}

#[test]
fn one_unison_step_past_the_oscillator_budget_saves_a_state_that_opens_and_reactivates() {
    // review 6384993661: 64 voices × four layers of four unison voices is exactly the budget
    let mut p = Patch { max_voices: 64, ..Patch::default() };
    p.layers = (0..4).map(|_| rawdawg_synthesizer::patch::Layer { unison: 4, ..rawdawg_synthesizer::patch::Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw) }).collect();
    p.validate().unwrap();
    let mut rig = Rig::new(SYNTH_CLAP_ID);
    rig.load(&p.to_json());
    rig.restart(); // the pool sized for 64
    let unison = params::layer_param(0, params::L_UNISON);
    rig.run(1, 0.0, |e| param(e, 0, unison, 4.0)); // five voices on layer 0
    assert_eq!(rig.value(unison), 4.0);
    assert_eq!(rig.value(params::MAX_VOICES), 59.0, "60 voices: 1024 oscillators / 17 a note");
    let saved = rig.save();
    let reopened = Patch::from_json(&saved).expect("what is saved opens again");
    assert_eq!((reopened.max_voices, reopened.layers[0].unison), (60, 5));
    let mut fresh = Rig::new(SYNTH_CLAP_ID);
    fresh.load(&saved);
    assert_eq!(fresh.value(params::MAX_VOICES), 59.0);
    rig.restart();
    assert_eq!(rig.value(params::MAX_VOICES), 59.0, "and the instance reactivates");
    // one step back: the 64 asked for
    rig.run(1, 0.0, |e| param(e, 0, unison, 3.0));
    assert_eq!(rig.value(params::MAX_VOICES), 59.0, "the restart took 60 as the count asked for");
    assert_eq!(rig.allocs, 0);
}

#[test]
fn a_preset_that_sounds_without_a_note_loaded_into_a_quiet_instance_is_heard() {
    // review 6386813004: a host that stops processing a quiet instance (CLAP lets it after
    // `ContinueIfNotQuiet`) until the plugin asks; a patch whose global graph sounds on its own
    use rawdawg_synthesizer::graph::{Edge, GraphNodeId, NodeKind, Scope, SubGraph};
    let mut rig = Rig::new(SYNTH_CLAP_ID);
    let out = rig.run(2, 0.0, |_| {});
    assert!(out.iter().all(|s| *s == 0.0), "the Init patch is silent without a note");
    assert_eq!(rig.status, Some(ProcessStatus::ContinueIfNotQuiet), "so the host may stop processing it");
    let mut graph = SubGraph::passthrough(Scope::Global);
    let osc = graph.add_node(NodeKind::Osc, 0.0, 0.0);
    let stereo = graph.add_node(NodeKind::ToStereo, 0.0, 0.0);
    graph.edges = vec![Edge { from: osc, from_port: 0, to: stereo, to_port: 0 }, Edge { from: stereo, from_port: 0, to: GraphNodeId(2), to_port: 0 }];
    let mut p = Patch::default();
    p.graph.global = graph;
    let asked = rig.processes.load(Ordering::Relaxed);
    rig.load(&p.to_json());
    // the host processes again only if asked
    assert_eq!(rig.processes.load(Ordering::Relaxed), asked + 1, "the plugin asks the host to process it");
    let out = rig.run(1, 0.0, |_| {});
    let rms = (out.iter().map(|s| s * s).sum::<f32>() / out.len() as f32).sqrt();
    assert!(rms > 0.01, "the loaded patch is heard without a note: rms {rms}");
    assert_eq!(rig.restarts.load(Ordering::Relaxed), 0);
    assert_eq!(rig.allocs, 0);
}
