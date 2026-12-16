//! A host block with thousands of events: the exported CLAP plugin translates, sorts and plays
//! them without allocating on the audio thread (AGENTS.md: no heap allocation in the audio
//! callback), and they keep their order.

use clack_host::events::event_types::*;
use clack_host::prelude::*;
use rawdawg_clap::{RawdawgEntry, SYNTH_CLAP_ID};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_synthesizer::params;

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

struct Shared;
impl<'a> SharedHandler<'a> for Shared {
    fn request_restart(&self) {}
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
const BLOCK: u32 = 512;
/// Far more than the sort's stack scratch holds, below the plugin's per-block cap (4096).
const EVENTS: u32 = 2_000;

/// One block of `events` through the synth: (allocations in `process`, left output).
fn render(events: &EventBuffer) -> (u64, Vec<f32>) {
    let entry = PluginEntry::load_from_clack::<RawdawgEntry>(c"/test").unwrap();
    let info = HostInfo::new("test", "rawDAWg", "https://github.com/rawdawg-audio/rawDAWg", "0.1.0").unwrap();
    let id = std::ffi::CString::new(SYNTH_CLAP_ID).unwrap();
    let mut instance = PluginInstance::<Host>::new(|_| Shared, |_| (), &entry, &id, &info).unwrap();
    let config = PluginAudioConfiguration { sample_rate: SR, min_frames_count: 1, max_frames_count: BLOCK };
    let mut audio = instance.activate(|_, _| (), config).unwrap().start_processing().unwrap();
    let (mut ol, mut or) = (vec![0.0f32; BLOCK as usize], vec![0.0f32; BLOCK as usize]);
    let mut sent = EventBuffer::with_capacity(64);
    let allocs = {
        let mut in_ports = AudioPorts::with_capacity(0, 0);
        let mut out_ports = AudioPorts::with_capacity(2, 1);
        let ins = in_ports.with_input_buffers::<[AudioPortBuffer<std::iter::Empty<InputChannel<f32>>, std::iter::Empty<InputChannel<f64>>>; 0], _, _, _>([]);
        let mut outs =
            out_ports.with_output_buffers([AudioPortBuffer { latency: 0, channels: AudioPortBufferType::f32_output_only([ol.as_mut_slice(), or.as_mut_slice()].into_iter()) }]);
        let input = InputEvents::from_buffer(events);
        let mut output = OutputEvents::from_buffer(&mut sent);
        let (ok, allocs) = measure_rt(|| audio.process(&ins, &mut outs, &input, &mut output, None, None).is_ok());
        assert!(ok);
        allocs
    };
    instance.deactivate(audio.stop_processing());
    (allocs, ol)
}

#[test]
fn a_block_of_thousands_of_events_is_sorted_and_played_without_allocating() {
    let mut events = EventBuffer::with_capacity(EVENTS as usize + 2);
    for i in 0..EVENTS {
        let at = i * BLOCK / EVENTS;
        events.push(&ParamValueEvent::new(at, ClapId::new(params::FILTER_RESONANCE), Pckn::match_all(), f64::from(i % 7) / 7.0));
    }
    events.push(&NoteOnEvent::new(0, Pckn::new(0u16, 0u16, 69u16, 1u32), 0.9));
    let (allocs, out) = render(&events);
    assert_eq!(allocs, 0, "the audio thread allocated or freed {allocs} times");
    assert!(out.iter().all(|s| s.is_finite()) && out.iter().any(|s| s.abs() > 1e-4), "the note plays");
}
