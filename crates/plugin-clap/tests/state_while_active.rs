//! Issue #84: what a host changes and loads while the exported plugin is active. A parameter the
//! host moves is in the state it saves and the value it asks for; a state it loads is heard from
//! the next block, without a restart and without allocating on the audio thread.

use clack_extensions::params::PluginParams;
use clack_extensions::state::PluginState;
use clack_host::events::event_types::*;
use clack_host::prelude::*;
use rawdawg_clap::{RawdawgEntry, SYNTH_CLAP_ID, WRAP_MIX};
use rawdawg_dsp::analysis::dominant_frequency;
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_synthesizer::{Patch, params};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

struct Shared(Arc<AtomicU32>);
impl<'a> SharedHandler<'a> for Shared {
    fn request_restart(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    fn request_process(&self) {}
    fn request_callback(&self) {}
}
struct Host;
impl HostHandlers for Host {
    type Shared<'a> = Shared;
    type MainThread<'a> = ();
    type AudioProcessor<'a> = ();
}

const SR: f64 = 48_000.0;
const BLOCK: usize = 512;

struct Rig {
    instance: PluginInstance<Host>,
    audio: Option<StartedPluginAudioProcessor<Host>>,
    restarts: Arc<AtomicU32>,
    allocs: u64,
}

impl Rig {
    fn new(id: &str) -> Self {
        let entry = PluginEntry::load_from_clack::<RawdawgEntry>(c"/test").unwrap();
        let info = HostInfo::new("test", "rawDAWg", "https://github.com/rawdawg-audio/rawDAWg", "0.1.0").unwrap();
        let restarts = Arc::new(AtomicU32::new(0));
        let r = restarts.clone();
        let id = std::ffi::CString::new(id).unwrap();
        let mut instance = PluginInstance::<Host>::new(|_| Shared(r), |_| (), &entry, &id, &info).unwrap();
        let config = PluginAudioConfiguration { sample_rate: SR, min_frames_count: 1, max_frames_count: BLOCK as u32 };
        let audio = Some(instance.activate(|_, _| (), config).unwrap().start_processing().unwrap());
        Self { instance, audio, restarts, allocs: 0 }
    }
    /// Blocks of `input` (both channels), the events in the first; the left output.
    fn run(&mut self, blocks: usize, input: f32, fill: impl FnOnce(&mut EventBuffer)) -> Vec<f32> {
        let mut events = EventBuffer::new();
        fill(&mut events);
        let none = EventBuffer::new();
        let mut sent = EventBuffer::with_capacity(64);
        let mut out = Vec::new();
        for b in 0..blocks {
            let (mut il, mut ir) = (vec![input; BLOCK], vec![input; BLOCK]);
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
            let (r, n) = measure_rt(|| audio.process(&ins, &mut outs, &evs, &mut sent, None, None).is_ok());
            assert!(r);
            self.allocs += n;
            out.extend_from_slice(&ol);
        }
        out
    }
    fn value(&mut self, id: u32) -> f64 {
        let h = self.instance.plugin_handle();
        h.get_extension::<PluginParams>().unwrap().get_value(&h, ClapId::new(id)).unwrap()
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
    // many loads in a row: the last one plays
    for semitones in [1, 2, 3, -12] {
        let mut p = Patch::default();
        p.tuning.transpose_semitones = semitones;
        rig.load(&p.to_json());
    }
    assert!((heard(&mut rig, 3) - 220.0).abs() < 1.0);
    assert_eq!(rig.restarts.load(Ordering::Relaxed), 0);
    assert_eq!(rig.allocs, 0, "the audio thread allocated and freed nothing");
    // more than wait for an audio thread that does not come round: the host is asked to restart
    for _ in 0..6 {
        rig.load(&up.to_json());
    }
    assert!(rig.restarts.load(Ordering::Relaxed) > 0);
}
