//! Review 6365021479 (1, 2): how a CLAP host addresses the notes it ends reaches the exported
//! synth whole. A note-off or a choke on a key without a note id ends the key on its own MIDI
//! channel; one with wildcards (-1) ends every note it matches; a choke cuts at once where a
//! note-off lets the release ring, the arpeggiator's notes included.

use clack_host::events::Match;
use clack_host::events::event_types::*;
use clack_host::prelude::*;
use rawdawg_clap::{RawdawgEntry, SYNTH_CLAP_ID};
use rawdawg_dsp::math::peak;
use rawdawg_synthesizer::arp::{P_GATE, P_ON};
use rawdawg_synthesizer::params;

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
const BLOCK: usize = 512;

/// A host event: what it is, its MIDI channel, key and note id (-1: any).
#[derive(Clone, Copy)]
enum Ev {
    On(i16, i16, i32),
    Off(i16, i16, i32),
    Choke(i16, i16, i32),
    Param(u32, f64),
}

fn pckn(channel: i16, key: i16, id: i32) -> Pckn {
    let m16 = |v: i16| if v < 0 { Match::All } else { Match::Specific(v as u16) };
    Pckn::new(0u16, m16(channel), m16(key), if id < 0 { Match::All } else { Match::Specific(id as u32) })
}

/// `blocks` blocks with `events` (block, frame, event); the left output.
fn play(blocks: usize, events: &[(usize, u32, Ev)]) -> Vec<f32> {
    let entry = PluginEntry::load_from_clack::<RawdawgEntry>(c"/test").unwrap();
    let info = HostInfo::new("test", "rawDAWg", "https://github.com/rawdawg-audio/rawDAWg", "0.1.0").unwrap();
    let mut instance = PluginInstance::<Host>::new(|_| Shared, |_| (), &entry, &std::ffi::CString::new(SYNTH_CLAP_ID).unwrap(), &info).unwrap();
    let config = PluginAudioConfiguration { sample_rate: SR, min_frames_count: 1, max_frames_count: BLOCK as u32 };
    let mut audio = instance.activate(|_, _| (), config).unwrap().start_processing().unwrap();
    let mut out = Vec::new();
    for b in 0..blocks {
        let mut buf = EventBuffer::new();
        for &(_, at, e) in events.iter().filter(|(eb, _, _)| *eb == b) {
            match e {
                Ev::On(c, k, id) => buf.push(&NoteOnEvent::new(at, pckn(c, k, id), 0.9)),
                Ev::Off(c, k, id) => buf.push(&NoteOffEvent::new(at, pckn(c, k, id), 0.0)),
                Ev::Choke(c, k, id) => buf.push(&NoteChokeEvent::new(at, pckn(c, k, id))),
                Ev::Param(id, v) => buf.push(&ParamValueEvent::new(at, ClapId::new(id), Pckn::match_all(), v)),
            }
        }
        let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
        let (mut ins, mut outs) = (AudioPorts::with_capacity(0, 0), AudioPorts::with_capacity(2, 1));
        let ins = ins.with_input_buffers::<[AudioPortBuffer<std::iter::Empty<InputChannel<f32>>, std::iter::Empty<InputChannel<f64>>>; 0], _, _, _>([]);
        let mut outs = outs.with_output_buffers([AudioPortBuffer { latency: 0, channels: AudioPortBufferType::f32_output_only([l.as_mut_slice(), r.as_mut_slice()].into_iter()) }]);
        let mut sent = EventBuffer::new();
        audio.process(&ins, &mut outs, &InputEvents::from_buffer(&buf), &mut OutputEvents::from_buffer(&mut sent), None, None).unwrap();
        out.extend(l);
    }
    instance.deactivate(audio.stop_processing());
    out
}

fn release(seconds: f64) -> Ev {
    let d = params::DESCRIPTORS.iter().find(|d| d.id.0 == params::AMP_RELEASE).unwrap();
    Ev::Param(params::AMP_RELEASE, f64::from(d.to_normalized(seconds)))
}

/// The arpeggiator on (Latch off), short notes with silence between, C4 held on MIDI channel 0.
fn arpeggio() -> Vec<(usize, u32, Ev)> {
    vec![(0, 0, Ev::Param(P_ON, 1.0)), (0, 0, Ev::Param(P_GATE, 0.0)), (0, 0, release(0.0)), (0, 0, Ev::On(0, 60, 1))]
}

#[test]
fn a_wildcard_choke_or_note_off_stops_the_arpeggio() {
    // stopped, 120 BPM: a step every 6000 frames. At frame 7000 (block 13, frame 344) the host
    // ends every note on channel 0, or on every channel: no step after it
    for end in [Ev::Choke(0, -1, -1), Ev::Choke(-1, -1, -1), Ev::Off(0, -1, -1), Ev::Off(-1, -1, -1), Ev::Off(0, -1, 1), Ev::Choke(0, -1, 1)] {
        let mut events = arpeggio();
        events.push((13, 344, end));
        let out = play(60, &events);
        assert!(peak(&out[6000..6300]) > 0.05, "the arpeggio plays");
        assert_eq!(peak(&out[9000..]), 0.0, "nothing after the host ended the key");
    }
}

#[test]
fn a_choke_cuts_a_note_at_once_where_a_note_off_lets_it_ring() {
    for (choke, rings) in [(false, true), (true, false)] {
        let end = if choke { Ev::Choke(0, 60, 1) } else { Ev::Off(0, 60, 1) };
        let events = [(0, 0, release(2.0)), (0, 0, Ev::On(0, 60, 1)), (10, 0, end)];
        let out = play(40, &events);
        let after = peak(&out[10 * BLOCK + 2000..10 * BLOCK + 4000]);
        assert_eq!(after > 0.01, rings, "choke {choke}: {after}");
    }
    // a release by note id alone (no key) ends the note
    for end in [Ev::Off(0, -1, 1), Ev::Off(-1, -1, 1)] {
        let out = play(40, &[(0, 0, release(0.0)), (0, 0, Ev::On(0, 60, 1)), (10, 0, end)]);
        assert!(peak(&out[5 * BLOCK..6 * BLOCK]) > 0.05);
        assert_eq!(peak(&out[11 * BLOCK..]), 0.0);
    }
    // the arpeggio's note of a choked key is cut too, its release with it
    let mut events = arpeggio();
    events[1] = (0, 0, Ev::Param(P_GATE, 1.0));
    events[2] = (0, 0, release(2.0));
    events.push((1, 0, Ev::Choke(0, 60, 1)));
    let out = play(30, &events);
    assert_eq!(peak(&out[BLOCK + 2000..]), 0.0);
}

#[test]
fn a_key_known_only_by_its_pitch_comes_up_on_its_own_midi_channel() {
    // C4 on channel 1, then on channel 2, both without a note id; channel 2's comes up first, then
    // the host ends every note on channel 1: nothing is left stepping
    let mut events = arpeggio();
    events[3] = (0, 0, Ev::On(1, 60, -1));
    events.extend([(2, 0, Ev::On(2, 60, -1)), (4, 0, Ev::Off(2, 60, -1)), (30, 0, Ev::Off(1, -1, -1))]);
    let out = play(60, &events);
    assert!(peak(&out[6000..6300]) > 0.05 && peak(&out[12_000..12_300]) > 0.05, "channel 1's key plays on after channel 2's is up");
    assert_eq!(peak(&out[31 * BLOCK..]), 0.0, "and goes with channel 1's notes");
}

#[test]
fn a_release_of_every_note_on_a_key_ends_stacked_presses() {
    // review 6365867980 (1): C4 twice on channel 1 with two note ids, then one note-off for the
    // key with no note id: nothing steps after the gate
    let mut events = arpeggio();
    events[3] = (0, 0, Ev::On(1, 60, 1));
    events.extend([(1, 0, Ev::On(1, 60, 2)), (13, 344, Ev::Off(1, 60, -1))]);
    let out = play(60, &events);
    assert!(peak(&out[6000..6300]) > 0.05);
    assert_eq!(peak(&out[9000..]), 0.0);
}

#[test]
fn a_note_off_of_every_note_on_the_channel_is_a_key_up_not_all_notes_off() {
    // review 6426295402: C4 held (id 1), the arpeggiator on, a full gate. A note-off naming C4 by
    // its key, by its id, or by the channel's wildcard (no key, no id) lets the same key up: the
    // same sound after it, the step playing out its gate. With Latch on, the wildcard lets the key
    // up too, and Latch keeps it: the arpeggio plays on
    use rawdawg_synthesizer::arp::P_LATCH;
    let held = |latch: bool, end: Ev| {
        let mut events = arpeggio();
        events[1] = (0, 0, Ev::Param(P_GATE, 1.0));
        if latch {
            events.push((0, 0, Ev::Param(P_LATCH, 1.0)));
        }
        events.push((5, 100, end));
        play(60, &events)
    };
    let by_key = held(false, Ev::Off(0, 60, 1));
    for (what, end) in [("by id", Ev::Off(0, -1, 1)), ("the channel's wildcard", Ev::Off(0, -1, -1))] {
        let out = held(false, end);
        let diff = by_key.iter().zip(&out).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(diff < 1e-6, "{what}: the same key-up: {diff}");
    }
    assert!(peak(&by_key[5 * BLOCK + 200..5 * BLOCK + 2000]) > 0.05, "the step plays out its gate");
    let latched = held(true, Ev::Off(0, -1, -1));
    assert!(peak(&latched[30 * BLOCK..]) > 0.05, "Latch keeps the key the wildcard let up");
}

#[test]
fn a_release_of_a_note_id_on_no_key_ends_every_press_with_that_id() {
    // review 6426105508 (2): C4 and D4 on channel 0, both with note id 42, the arpeggiator on;
    // one note-off on that channel with no key and id 42 ends both: nothing steps after the gate
    let mut events = arpeggio();
    events[3] = (0, 0, Ev::On(0, 60, 42));
    events.extend([(0, 1, Ev::On(0, 62, 42)), (13, 344, Ev::Off(0, -1, 42))]);
    let out = play(60, &events);
    assert!(peak(&out[6000..6300]) > 0.05, "the arpeggio plays");
    assert_eq!(peak(&out[9000..]), 0.0, "both presses came up");
}

#[test]
fn a_release_with_a_note_id_and_a_key_ends_only_that_note_on_that_key() {
    // the note started as C4 with id 1: a release of id 1 on D4 is no release of it, one of id 1
    // on no key is
    let ring = |end: Ev| {
        let out = play(40, &[(0, 0, release(0.0)), (0, 0, Ev::On(0, 60, 1)), (10, 0, end)]);
        peak(&out[11 * BLOCK..]) > 0.05
    };
    assert!(ring(Ev::Off(0, 62, 1)));
    assert!(!ring(Ev::Off(0, -1, 1)));
    assert!(!ring(Ev::Off(0, 60, 1)));
}

#[test]
fn a_choke_after_the_key_is_up_cuts_the_sounding_step() {
    // review 6365867980 (2): a full-gate step from frame 0 with a long release, the key up at 100,
    // the choke of its note at 200: silent soon after, long before the gate (6000) and release end
    let mut events = arpeggio();
    events[1] = (0, 0, Ev::Param(P_GATE, 1.0));
    events[2] = (0, 0, release(2.0));
    events.extend([(0, 100, Ev::Off(0, 60, 1)), (0, 200, Ev::Choke(0, 60, 1))]);
    let out = play(30, &events);
    assert!(peak(&out[..200]) > 0.05);
    assert_eq!(peak(&out[2 * BLOCK..]), 0.0);
}

#[test]
fn a_choke_after_the_gate_cuts_the_steps_release() {
    // review 6366749168 (1): a 25% gate at 120 BPM (the step's gate ends at 1500), a long
    // release, the key up at 100, the choke of its note at 2000, in the release: silent soon
    // after. Without the choke the release still sounds
    let gate = params::DESCRIPTORS.iter().find(|d| d.id.0 == P_GATE).unwrap().to_normalized(0.25);
    let mut events = arpeggio();
    events[1] = (0, 0, Ev::Param(P_GATE, f64::from(gate)));
    events[2] = (0, 0, release(2.0));
    events.push((0, 100, Ev::Off(0, 60, 1)));
    let rings = play(10, &events);
    assert!(peak(&rings[1000..1500]) > 0.05 && peak(&rings[6 * BLOCK..]) > 0.01, "the step, then its release");
    events.push((3, 2000 - 3 * BLOCK as u32, Ev::Choke(0, 60, 1)));
    let cut = play(10, &events);
    assert!(peak(&cut[1000..1500]) > 0.05);
    assert_eq!(peak(&cut[6 * BLOCK..]), 0.0, "the choke cut the release");
}

#[test]
fn a_choke_cuts_a_mono_notes_release() {
    // review 6404702383 (4): Arp off, Mono and Legato, a two-second release: C4 with id 42, its
    // note-off, then a choke of that key and id in the release: silent soon after. Without the
    // choke the release rings
    for mode in [1.0, 2.0] {
        let mut events = vec![(0, 0, Ev::Param(params::VOICE_MODE, mode)), (0, 0, release(2.0)), (0, 0, Ev::On(0, 60, 42)), (1, 0, Ev::Off(0, 60, 42))];
        let rings = play(10, &events);
        assert!(peak(&rings[6 * BLOCK..]) > 0.01, "mode {mode}: the release rings");
        events.push((3, 0, Ev::Choke(0, 60, 42)));
        let cut = play(10, &events);
        assert!(peak(&cut[2 * BLOCK..3 * BLOCK]) > 0.01, "mode {mode}: in its release before the choke");
        assert_eq!(peak(&cut[6 * BLOCK..]), 0.0, "mode {mode}: the choke cut the release");
        // a choke of another id on that key leaves it
        events.pop();
        events.push((3, 0, Ev::Choke(0, 60, 43)));
        assert!(peak(&play(10, &events)[6 * BLOCK..]) > 0.01, "mode {mode}: another note's choke");
    }
}
