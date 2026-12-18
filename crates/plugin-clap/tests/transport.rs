//! SYN-11: where the exported CLAP synth's arpeggiator is in the song. A host may send a block
//! longer than the plugin prepares for, and tell a loop wrap or a tempo change inside a block with
//! a transport event: the steps fall where they do when the same song comes in short blocks.

use clack_host::events::{EventFlags, EventHeader, event_types::*};
use clack_host::prelude::*;
use clack_host::utils::{BeatTime, SecondsTime};
use rawdawg_clap::{RawdawgEntry, SYNTH_CLAP_ID};
use rawdawg_synthesizer::arp::{P_GATE, P_ON};
use rawdawg_synthesizer::{Patch, params};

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

fn transport(at: u32, beats: f64, tempo: f64) -> TransportEvent {
    TransportEvent {
        header: EventHeader::new_core(at, EventFlags::empty()),
        flags: TransportFlags::HAS_TEMPO | TransportFlags::HAS_BEATS_TIMELINE | TransportFlags::IS_PLAYING,
        song_pos_beats: BeatTime::from_float(beats),
        song_pos_seconds: SecondsTime::from_int(0),
        tempo,
        tempo_inc: 0.0,
        loop_start_beats: BeatTime::from_int(0),
        loop_end_beats: BeatTime::from_int(0),
        loop_start_seconds: SecondsTime::from_int(0),
        loop_end_seconds: SecondsTime::from_int(0),
        bar_start: BeatTime::from_int(0),
        bar_number: 0,
        time_signature_numerator: 4,
        time_signature_denominator: 4,
    }
}

/// A block: its length, the transport at its start, and the transport events inside it.
type Block = (usize, TransportEvent, Vec<TransportEvent>);

/// The host stopped (at `tempo`), from `at`.
fn stopped(at: u32, tempo: f64) -> TransportEvent {
    TransportEvent { flags: TransportFlags::HAS_TEMPO, ..transport(at, 0.0, tempo) }
}

/// Playing from `beats` at `tempo`, rising by `inc` BPM a frame.
fn ramp(at: u32, beats: f64, tempo: f64, inc: f64) -> TransportEvent {
    TransportEvent { tempo_inc: inc, ..transport(at, beats, tempo) }
}

/// Frames at which the synth, arpeggiating one key in short notes with silence between, starts to
/// sound over `blocks`.
fn onsets(blocks: &[Block]) -> Vec<usize> {
    let max = blocks.iter().map(|b| b.0).max().unwrap();
    let entry = PluginEntry::load_from_clack::<RawdawgEntry>(c"/test").unwrap();
    let info = HostInfo::new("test", "rawDAWg", "https://github.com/rawdawg-audio/rawDAWg", "0.1.0").unwrap();
    let mut instance = PluginInstance::<Host>::new(|_| Shared, |_| (), &entry, &std::ffi::CString::new(SYNTH_CLAP_ID).unwrap(), &info).unwrap();
    let config = PluginAudioConfiguration { sample_rate: SR, min_frames_count: 1, max_frames_count: max as u32 };
    let mut audio = instance.activate(|_, _| (), config).unwrap().start_processing().unwrap();
    let mut out = Vec::new();
    for (b, (n, start, inside)) in blocks.iter().enumerate() {
        let mut events = EventBuffer::new();
        if b == 0 {
            for (id, v) in [(P_ON, 1.0), (P_GATE, 0.05), (params::AMP_ATTACK, 0.0), (params::AMP_RELEASE, 0.0)] {
                events.push(&ParamValueEvent::new(0, ClapId::new(id), Pckn::match_all(), v));
            }
            events.push(&NoteOnEvent::new(0, Pckn::new(0u16, 0u16, 69u16, 1u32), 0.9));
        }
        for t in inside {
            events.push(t);
        }
        let (mut l, mut r) = (vec![0.0f32; *n], vec![0.0f32; *n]);
        let (mut ins, mut outs) = (AudioPorts::with_capacity(0, 0), AudioPorts::with_capacity(2, 1));
        let ins = ins.with_input_buffers::<[AudioPortBuffer<std::iter::Empty<InputChannel<f32>>, std::iter::Empty<InputChannel<f64>>>; 0], _, _, _>([]);
        let mut outs = outs.with_output_buffers([AudioPortBuffer { latency: 0, channels: AudioPortBufferType::f32_output_only([l.as_mut_slice(), r.as_mut_slice()].into_iter()) }]);
        let mut sent = EventBuffer::new();
        audio.process(&ins, &mut outs, &InputEvents::from_buffer(&events), &mut OutputEvents::from_buffer(&mut sent), None, Some(start)).unwrap();
        out.extend(l);
    }
    instance.deactivate(audio.stop_processing());
    let (mut quiet, mut found) = (400, Vec::new());
    for (i, s) in out.iter().enumerate() {
        if s.abs() > 1e-6 {
            if quiet >= 400 {
                // (the note's first sample is the wave's zero)
                found.push(i - 1);
            }
            quiet = 0;
        } else {
            quiet += 1;
        }
    }
    found
}

#[test]
fn steps_fall_in_place_in_a_block_longer_than_the_plugin_prepares_for() {
    assert!(!Patch::default().arp.on);
    // 120 BPM from beat 0: a sixteenth every 6000 frames
    let want: Vec<usize> = (0..10).map(|k| k * 6000).collect();
    assert_eq!(onsets(&[(60_000, transport(0, 0.0, 120.0), vec![])]), want);
    let short: Vec<Block> = (0..60).map(|b| (1000, transport(0, b as f64 * 1000.0 / 24_000.0, 120.0), vec![])).collect();
    assert_eq!(onsets(&short), want);
}

#[test]
fn a_loop_wrap_and_a_tempo_change_inside_a_block_move_the_steps_at_their_frame() {
    // from beat 0 at 120 BPM; at frame 14 000 back to beat 0; at frame 26 000 (beat 0.5 on) 240 BPM
    let one = onsets(&[(40_000, transport(0, 0.0, 120.0), vec![transport(14_000, 0.0, 120.0), transport(26_000, 0.5, 240.0)])]);
    assert_eq!(one, [0, 6000, 12_000, 14_000, 20_000, 26_000, 29_000, 32_000, 35_000, 38_000]);
    let split = onsets(&[(14_000, transport(0, 0.0, 120.0), vec![]), (12_000, transport(0, 0.0, 120.0), vec![]), (14_000, transport(0, 0.5, 240.0), vec![])]);
    assert_eq!(split, one);
}

#[test]
fn a_stop_inside_a_block_moves_the_steps_at_its_frame() {
    // review 6365021479 (3): playing from beat 0 at 120 BPM, the host stops at frame 1000 and
    // reports 240 BPM: the steps go on from the last one at the new tempo, a step every 3000
    // frames, in one block as in two
    let one = onsets(&[(12_000, transport(0, 0.0, 120.0), vec![stopped(1000, 240.0)])]);
    assert_eq!(one, [0, 3000, 6000, 9000]);
    assert_eq!(onsets(&[(1000, transport(0, 0.0, 120.0), vec![]), (11_000, stopped(0, 240.0), vec![])]), one);
}

#[test]
fn a_tempo_ramp_moves_the_steps_as_the_song_moves_however_blocks_are_cut() {
    // review 6365021479 (3): 120 BPM rising by 0.01 BPM a frame from beat 0: the first sixteenth's
    // line is near frame 4971 (not 6000). Cut into blocks, the host reports the position and tempo
    // each block reaches
    let one = onsets(&[(20_000, ramp(0, 0.0, 120.0, 0.01), vec![])]);
    assert_eq!(one[1], 4971, "{one:?}");
    let at = |d: f64| ((120.0 * d + 0.005 * d * d) / (60.0 * SR), 120.0 + 0.01 * d);
    let cut: Vec<Block> = (0..20)
        .map(|b| {
            let (beats, tempo) = at(f64::from(b * 1000));
            (1000, ramp(0, beats, tempo, 0.01), vec![])
        })
        .collect();
    assert_eq!(onsets(&cut), one);
}

#[test]
fn a_tempo_ramp_while_stopped_moves_the_steps_however_blocks_are_cut() {
    // review 6365867980 (3): stopped at 120 BPM rising by 0.01 BPM a frame: the second step near
    // frame 4971, in one block and cut at 3000 where the host reports 150 BPM
    let still = |tempo: f64| TransportEvent { tempo_inc: 0.01, ..stopped(0, tempo) };
    let one = onsets(&[(8192, still(120.0), vec![])]);
    assert_eq!(one, [0, 4971]);
    assert_eq!(onsets(&[(3000, still(120.0), vec![]), (5192, still(150.0), vec![])]), one);
}

#[test]
fn a_stop_after_many_transport_updates_in_a_block_still_moves_the_steps() {
    // review 6404702383 (5): playing from beat 0 at 120 BPM, 63 updates that agree with it at
    // frames 1 to 63 (and two at frame 500, the last of which stands), then a stop at frame 1000
    // at 240 BPM: the steps go on from there at the new tempo, in one block as in two
    let mut inside: Vec<TransportEvent> = (1..64).map(|f| transport(f, f64::from(f) / 24_000.0, 120.0)).collect();
    inside.extend([transport(500, 0.9, 60.0), transport(500, 500.0 / 24_000.0, 120.0), stopped(1000, 240.0)]);
    let one = onsets(&[(12_000, transport(0, 0.0, 120.0), inside.clone())]);
    assert_eq!(one, [0, 3000, 6000, 9000]);
    let first: Vec<TransportEvent> = inside[..inside.len() - 1].to_vec();
    assert_eq!(onsets(&[(1000, transport(0, 0.0, 120.0), first), (11_000, stopped(0, 240.0), vec![])]), one);
}
