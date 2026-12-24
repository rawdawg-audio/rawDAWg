//! SYN-11, T-ARP: the arpeggiator inside `native.synth`. What it plays is checked against a synth
//! without one that is given the same notes by hand, sample for sample.

use rawdawg_dsp::math::peak;
use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, Tail, TransportSegment, TransportView};
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_synthesizer::arp::{ArpSettings, Mode, P_GATE, P_LATCH, P_OCTAVES, P_ON, P_RATE, Rate};
use rawdawg_synthesizer::mutate::{breed, mutate_once};
use rawdawg_synthesizer::patch::{Layer, Locks, Patch, VoiceMode};
use rawdawg_synthesizer::{Synth, params};
use rawdawg_types::ParamId;
use rawdawg_types::events::{EventKind, EventSource, TimedEvent, sort_events};

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

const SR: f64 = 48_000.0;
/// A sixteenth at 120 BPM.
const STEP: usize = 6000;
const KB: EventSource = EventSource::TypingKeyboard;

type Abs = (usize, TimedEvent);

fn prepared(patch: Patch) -> Synth {
    let mut s = Synth::new(patch);
    s.prepare(&PrepareSpec::new(SR, 8192, BusLayout::Stereo)).unwrap();
    s
}

fn with(arp: ArpSettings) -> Patch {
    Patch { arp, ..Patch::default() }
}

fn on_with(mode: Mode) -> ArpSettings {
    ArpSettings { on: true, mode, ..ArpSettings::default() }
}

fn on(at: usize, id: u32, pitch: u8) -> Abs {
    (at, TimedEvent::note_on(0, KB, 0, id, pitch, 0.8))
}

fn off(at: usize, id: u32, pitch: u8) -> Abs {
    (at, TimedEvent::note_off(0, KB, 0, id, pitch))
}

fn param(at: usize, id: u32, v: f32) -> Abs {
    (at, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(id), value: v }))
}

fn cc(at: usize, cc: u8, value: f32) -> Abs {
    (at, TimedEvent::new(0, KB, 0, EventKind::Control { cc, value }))
}

fn panic_at(at: usize) -> Abs {
    (at, TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None }))
}

/// Frames `from..to` of `events` at 120 BPM, playing from the song's start (frame 0) or stopped.
fn render(s: &mut Synth, from: usize, to: usize, block: usize, playing: bool, events: &[Abs]) -> Vec<f32> {
    let (mut l, mut r, mut out) = (vec![0.0f32; block], vec![0.0f32; block], Vec::new());
    let mut at = from;
    while at < to {
        let n = block.min(to - at);
        let mut evs: Vec<TimedEvent> = events.iter().filter(|(t, _)| (at..at + n).contains(t)).map(|(t, e)| TimedEvent { frame: (t - at) as u32, ..*e }).collect();
        sort_events(&mut evs);
        let segments = [TransportSegment::moving(0, at as f64 / 24_000.0, 120.0)];
        let view = TransportView { playing, segments: if playing { &segments } else { &[] }, ..TransportView::stopped(SR) };
        let mut outs: [&mut [f32]; 2] = [&mut l[..n], &mut r[..n]];
        s.process(&mut ProcessContext { audio: AudioBlock::output_only(n, &mut outs), events: &evs, transport: &view });
        out.extend_from_slice(&l[..n]);
        at += n;
    }
    out
}

/// The notes `steps` (start, end, pitch) as played by hand.
fn by_hand(steps: &[(usize, usize, u8)]) -> Vec<Abs> {
    steps.iter().enumerate().flat_map(|(i, &(a, b, p))| [on(a, 100 + i as u32, p), off(b, 100 + i as u32, p)]).collect()
}

const CEG: [(u32, u8); 3] = [(1, 60), (2, 64), (3, 67)];

fn chord(at: usize) -> Vec<Abs> {
    CEG.iter().map(|&(id, p)| on(at, id, p)).collect()
}

#[test]
fn the_arpeggio_sounds_as_its_notes_played_by_hand_in_every_voice_mode() {
    for voice_mode in [VoiceMode::Poly, VoiceMode::MonoRetrigger, VoiceMode::MonoLegato] {
        for gate in [0.5, 1.0] {
            let patch = Patch { voice_mode, ..with(ArpSettings { octaves: 2, gate, ..on_with(Mode::UpDown) }) };
            let len = (STEP as f32 * gate) as usize;
            let steps: Vec<_> = [60u8, 64, 67, 72, 76, 79, 76, 72].iter().enumerate().map(|(k, &p)| (k * STEP, k * STEP + len, p)).collect();
            for playing in [true, false] {
                let got = render(&mut prepared(patch.clone()), 0, 8 * STEP, 256, playing, &chord(0));
                let want = render(&mut prepared(Patch { arp: ArpSettings::default(), ..patch.clone() }), 0, 8 * STEP, 256, playing, &by_hand(&steps));
                assert!(peak(&want) > 0.05);
                assert!(got == want, "{voice_mode:?}, gate {gate}, playing {playing}");
            }
        }
    }
}

#[test]
fn off_with_any_settings_the_synth_plays_as_without_an_arpeggiator() {
    let mut events = chord(100);
    events.extend([cc(3000, 64, 1.0), off(5000, 1, 60), on(7000, 4, 72), cc(20_000, 64, 0.0), off(21_000, 2, 64), panic_at(30_000), on(31_000, 5, 50)]);
    let settings = ArpSettings { on: false, mode: Mode::Random, rate: Rate::ThirtySecondTriplet, octaves: 4, gate: 0.9, latch: true };
    let plain = render(&mut prepared(Patch::default()), 0, 40_000, 333, true, &events);
    assert!(render(&mut prepared(with(settings)), 0, 40_000, 333, true, &events) == plain);
}

#[test]
fn the_notes_fall_on_the_same_frames_whatever_the_block_size() {
    // (the synth's control rate starts at each block and event, so audio is compared by onset:
    // a plain sine with instant edges, silent between steps)
    let patch = || {
        let mut p =
            Patch { layers: vec![Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw)], ..with(ArpSettings { rate: Rate::EighthTriplet, gate: 0.3, ..on_with(Mode::Up) }) };
        (p.amp_env.attack_s, p.amp_env.release_s) = (0.0, 0.0);
        p
    };
    let mut events = chord(0);
    events.extend([param(50_000, P_RATE, 8.0 / 13.0), param(90_000, P_ON, 0.0), param(91_111, P_ON, 1.0), off(100_000, 2, 64)]);
    let edges = |block: usize| {
        let out = render(&mut prepared(patch()), 0, 120_000, block, true, &events);
        let mut v = Vec::new();
        let mut quiet = 400;
        for (i, s) in out.iter().enumerate() {
            if s.abs() > 1e-6 {
                if quiet >= 400 {
                    v.push(i);
                }
                quiet = 0;
            } else {
                quiet += 1;
            }
        }
        v
    };
    let reference = edges(256);
    assert!(reference.len() >= 15, "{reference:?}");
    for block in [1, 37, 64, 1000, 4096, 8192] {
        assert_eq!(edges(block), reference, "blocks of {block}");
    }
}

#[test]
fn panic_reset_and_switching_off_stop_a_latched_arpeggio() {
    let patch = with(ArpSettings { latch: true, ..on_with(Mode::Up) });
    let mut held = chord(0);
    held.extend(CEG.iter().map(|&(id, p)| off(1000, id, p)));
    let last = (40_000, TimedEvent::new(0, KB, 0, EventKind::Reset));
    for stop in [Some(panic_at(40_000)), Some(last), Some(param(40_000, P_ON, 0.0)), Some(param(40_000, P_LATCH, 0.0)), None] {
        let mut s = prepared(patch.clone());
        let events: Vec<Abs> = held.iter().copied().chain(stop).collect();
        let out = render(&mut s, 0, 40_000, 256, false, &events);
        assert!(peak(&out[30_000..]) > 0.05, "latched");
        if stop.is_none() {
            // what a host's reset calls (CLAP `reset`, VST3 `setProcessing`)
            s.reset();
        }
        let out = render(&mut s, 40_000, 100_000, 256, false, &events);
        assert_eq!(peak(&out[40_000..]), 0.0, "{stop:?}");
        // and it plays again
        assert!(peak(&render(&mut s, 100_000, 110_000, 256, false, &[param(100_000, P_ON, 1.0), on(100_000, 9, 60)])) > 0.05, "{stop:?}");
    }
}

#[test]
fn the_synth_asks_to_go_on_while_the_arpeggiator_is_on() {
    let mut s = prepared(with(ArpSettings { gate: 0.05, rate: Rate::Whole, ..on_with(Mode::Up) }));
    s.load_state(&Patch { amp_env: rawdawg_dsp::envelope::AdsrParams { release_s: 0.01, ..Default::default() }, ..s.patch().clone() }.to_json()).unwrap();
    render(&mut s, 0, 30_000, 256, true, &chord(0));
    assert_eq!(s.active_voices(), 0, "silent between steps");
    assert_eq!(s.tail(), Tail::Infinite);
    render(&mut s, 30_000, 30_256, 256, true, &[param(30_000, P_ON, 0.0)]);
    assert!(matches!(s.tail(), Tail::Frames(_)));
}

/// A patch swapped in while playing, as the engine does: into a synth that starts silent.
fn swap(s: &mut Synth, patch: Patch) {
    let mut fresh = prepared(patch);
    fresh.keep_playing_from(s);
    *s = fresh;
}

#[test]
fn loading_a_patch_while_playing_carries_the_keys_and_takes_its_arpeggiator() {
    let plain = Patch::default();
    let arp = with(on_with(Mode::Up));
    // Off to On with keys held: they arpeggiate from there; the direct notes end
    let mut s = prepared(plain.clone());
    render(&mut s, 0, 9 * 512, 512, true, &chord(0));
    swap(&mut s, arp.clone());
    let out = render(&mut s, 9 * 512, 60_000, 512, true, &[]);
    assert!(peak(&out[30_000..]) > 0.05, "the held keys arpeggiate");
    assert!(s.active_voices() <= 2, "a step and the tail of the one before: {} voices", s.active_voices());
    // On to Off: its notes end, and nothing sounds until a key is pressed again
    swap(&mut s, plain.clone());
    assert_eq!(peak(&render(&mut s, 60_000, 130_000, 512, true, &[])[50_000..]), 0.0);
    // an unrelated edit leaves the arpeggio where it was, also with another voice count
    let edited = Patch { max_voices: 12, ..arp.clone() };
    for next in [Patch { name: "renamed".into(), ..arp.clone() }, edited] {
        let mut s = prepared(arp.clone());
        render(&mut s, 0, 2 * STEP, 512, true, &chord(0));
        swap(&mut s, next.clone());
        let got = render(&mut s, 2 * STEP, 5 * STEP, 512, true, &[]);
        // the third step is G, as if nothing had happened
        let want = render(&mut prepared(plain.clone()), 2 * STEP, 5 * STEP, 512, true, &by_hand(&[(12_000, 15_000, 67), (18_000, 21_000, 60), (24_000, 27_000, 64)]));
        let d = got[STEP..].iter().zip(&want[STEP..]).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(d < 0.02, "{}: max difference {d}", next.name);
    }
}

#[test]
fn an_edit_while_automation_holds_it_on_does_not_restart_the_arpeggio() {
    // the patch stores Off and automation switched it on. An edit swaps in a patch that stores Off
    // too; the engine restores the automated On at the block's first frame
    let mut s = prepared(with(ArpSettings::default()));
    let mut events = vec![param(0, P_ON, 1.0)];
    events.extend(chord(0));
    let mut whole = prepared(with(ArpSettings::default()));
    let want = render(&mut whole, 0, 5 * STEP, 500, true, &events);
    let mut got = render(&mut s, 0, 2 * STEP + 1000, 500, true, &events);
    let mut fresh = prepared(with(ArpSettings::default()));
    fresh.migrate_from(&mut s);
    s = fresh;
    got.extend(render(&mut s, 2 * STEP + 1000, 5 * STEP, 500, true, &[param(2 * STEP + 1000, P_ON, 1.0)]));
    assert!(got == want);
}

#[test]
fn a_patch_keeps_its_arpeggiator_and_one_without_loads_off_and_saves_as_before() {
    let arp = ArpSettings { on: true, mode: Mode::AsPlayed, rate: Rate::SixteenthTriplet, octaves: 3, gate: 0.25, latch: true };
    let patch = with(arp);
    let back = Patch::from_json(&patch.to_json()).unwrap();
    assert_eq!((back.arp, &back), (arp, &patch));
    let mut s = Synth::default();
    s.load_state(&patch.to_json()).unwrap();
    assert_eq!(s.save_state(), patch.to_json());
    // as every patch saved before: no `arp`
    let json = String::from_utf8(Patch::default().to_json()).unwrap();
    assert!(!json.contains("\"arp\""));
    let mut s = Synth::new(patch.clone());
    s.load_state(json.as_bytes()).unwrap();
    assert!(!s.patch().arp.on && s.patch().arp.is_default());
    for (id, v) in [(P_ON, 1.0), (P_OCTAVES, 1.0), (P_GATE, 0.0)] {
        assert!(s.set_param(ParamId(id), v));
        assert!((s.param(ParamId(id)).unwrap() - v).abs() < 1e-6);
    }
    assert!(s.patch().arp.on && s.patch().arp.octaves == 4);
    for bad in [r#""octaves": 5"#, r#""gate": 0.0"#, r#""mode": "sideways""#] {
        let json = String::from_utf8(patch.to_json()).unwrap();
        let key = bad.split(':').next().unwrap();
        let broken: Vec<String> = json.lines().map(|l| if l.trim().starts_with(key) { format!("{bad},") } else { l.to_owned() }).collect();
        assert!(Patch::from_json(broken.join("\n").as_bytes()).is_err(), "{bad}");
    }
}

#[test]
fn randomize_evolve_and_breed_leave_the_arpeggiator_alone_and_old_seeds_give_the_same_sounds() {
    let arp = ArpSettings { on: true, octaves: 2, latch: true, ..ArpSettings::default() };
    let none = Locks { categories: vec![], params: vec![] };
    for seed in 0..50 {
        let (plain, arped) = (mutate_once(&Patch::default(), seed, 100.0, &none), mutate_once(&with(arp), seed, 100.0, &none));
        assert_eq!(arped.arp, arp);
        assert_eq!(Patch { arp: ArpSettings::default(), ..arped }, plain, "the sound is the one the seed gave");
        assert_eq!(breed(&with(arp), &plain, seed, &none).arp, arp);
        assert_eq!(breed(&plain, &with(arp), seed, &none).arp, ArpSettings::default());
    }
}

#[test]
fn the_worst_block_allocates_nothing() {
    // Chord over four octaves, 32 keys at 1/32T, and a switch, a rate change or a key at every
    // other frame, in the largest block
    let mut s = prepared(with(ArpSettings { rate: Rate::ThirtySecondTriplet, octaves: 4, gate: 1.0, ..on_with(Mode::Chord) }));
    render(&mut s, 0, 8192, 8192, true, &(0..32).map(|k| on(0, k + 1, 30 + k as u8)).collect::<Vec<_>>());
    let events: Vec<TimedEvent> = (0..4096u32)
        .map(|i| match i % 4 {
            0 => param(0, P_ON, if i % 8 == 0 { 0.0 } else { 1.0 }).1,
            1 => param(0, P_RATE, (i % 14) as f32 / 13.0).1,
            2 => on(0, 1000 + i, 30 + (i % 90) as u8).1,
            _ => off(0, 999 + i, 30 + ((i - 1) % 90) as u8).1,
        })
        .enumerate()
        .map(|(i, e)| TimedEvent { frame: 2 * i as u32, ..e })
        .collect();
    let segments = [TransportSegment::moving(0, 1.0, 400.0), TransportSegment::moving(5000, 0.0, 999.0)];
    let view = TransportView { playing: true, segments: &segments, ..TransportView::stopped(SR) };
    let (mut l, mut r) = (vec![0.0f32; 8192], vec![0.0f32; 8192]);
    let ((), allocs) = measure_rt(|| {
        for _ in 0..4 {
            let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
            s.process(&mut ProcessContext { audio: AudioBlock::output_only(8192, &mut outs), events: &events, transport: &view });
        }
        s.reset();
    });
    assert_eq!(allocs, 0);
    assert_eq!(s.stats().nonfinite_samples, 0);
}

#[test]
fn its_parameters_are_the_synths_own() {
    for id in P_ON..=P_LATCH {
        assert_eq!(params::decode(id), Some(params::ParamBlock::Arp));
        assert!(params::DESCRIPTORS.iter().any(|d| d.id.0 == id && !d.flags.hidden && !d.flags.read_only));
    }
}

// ---- review 6366749168 ----

#[test]
fn a_choke_after_the_gate_cuts_the_steps_release() {
    // a 25% gate (the step's gate ends at 1500), a long release; the key up at 100, Latch off,
    // and the choke of its note at 2000, in the step's release: silent soon after, in every
    // voice mode. Without the choke the release still sounds there
    for mode in [VoiceMode::Poly, VoiceMode::MonoRetrigger, VoiceMode::MonoLegato] {
        let patch = |arp| Patch { voice_mode: mode, amp_env: rawdawg_dsp::envelope::AdsrParams { release_s: 2.0, ..Patch::default().amp_env }, ..with(arp) };
        let arp = ArpSettings { gate: 0.25, ..on_with(Mode::Up) };
        let choke = (2000, TimedEvent::new(0, KB, 0, EventKind::NoteChoke { note_id: 1, pitch: 60 }));
        let played = [on(0, 1, 60), off(100, 1, 60)];
        let rings = render(&mut prepared(patch(arp)), 0, 4000, 256, true, &played);
        assert!(peak(&rings[3000..4000]) > 0.01, "{mode:?}: the release sounds without a choke");
        let cut = render(&mut prepared(patch(arp)), 0, 4000, 256, true, &[played[0], played[1], choke]);
        assert!(peak(&cut[1000..1500]) > 0.01, "{mode:?}: the step sounds before the choke");
        assert_eq!(peak(&cut[3000..4000]), 0.0, "{mode:?}: the choke cut the release");
        // another key's choke, or another sender's, leaves it
        for other in
            [TimedEvent::new(0, KB, 0, EventKind::NoteChoke { note_id: 3, pitch: 62 }), TimedEvent::new(0, EventSource::Host, 0, EventKind::NoteChoke { note_id: 1, pitch: 60 })]
        {
            let kept = render(&mut prepared(patch(arp)), 0, 4000, 256, true, &[played[0], played[1], (2000, other)]);
            assert!(peak(&kept[3000..4000]) > 0.01, "{mode:?}: {other:?} cut it");
        }
    }
}

#[test]
fn a_midi_note_off_ends_the_midi_attack_alone_not_a_note_with_an_id_on_its_key() {
    // Arp off, poly: a MIDI C4 (a pitch id) and a CLAP C4 with id 42 from one sender on one
    // channel are two notes; MIDI's note-off ends the first alone, the second plays on
    use rawdawg_types::events::pitch_note_id;
    let host = EventSource::Host;
    let long = Patch { amp_env: rawdawg_dsp::envelope::AdsrParams { release_s: 0.01, ..Patch::default().amp_env }, ..Patch::default() };
    let midi_on = (0, TimedEvent::note_on(0, host, 0, pitch_note_id(60), 60, 0.8));
    let clap_on = (10, TimedEvent::note_on(0, host, 0, 42, 60, 0.8));
    let midi_off = (2000, TimedEvent::note_off(0, host, 0, pitch_note_id(60), 60));
    let mut s = prepared(long.clone());
    render(&mut s, 0, 6000, 256, false, &[midi_on, clap_on, midi_off]);
    assert_eq!(s.active_voices(), 1, "the CLAP note plays on");
    // the same for the arpeggiator: the CLAP press is still held and it plays on
    let mut s = prepared(Patch { arp: on_with(Mode::Up), ..long });
    let out = render(&mut s, 0, 4 * STEP, 256, true, &[midi_on, clap_on, midi_off]);
    assert!(peak(&out[3 * STEP..3 * STEP + 1000]) > 0.01, "the arpeggio goes on with the CLAP press");
    // a release of every note on the key (CLAP's wildcard) ends both
    let any = (2000, TimedEvent::note_off(0, host, 0, rawdawg_types::events::any_note_id(60), 60));
    let mut s = prepared(Patch { amp_env: rawdawg_dsp::envelope::AdsrParams { release_s: 0.01, ..Patch::default().amp_env }, ..Patch::default() });
    render(&mut s, 0, 6000, 256, false, &[midi_on, clap_on, any]);
    assert_eq!(s.active_voices(), 0, "the wildcard ends both");
}

#[test]
fn a_rate_change_between_blocks_keeps_the_stopped_clocks_time_as_one_inside_a_block() {
    // review 6404863106 (4): stopped, eighths at 120 BPM, a short gate; 240 BPM from frame 1000;
    // sixteenths from frame 2000, written into the synth between two blocks (an editor's write)
    // or sent as an event at that frame (a host's): an eighth of a beat has passed since the first
    // step, so the next sounds an eighth of a beat at 240 BPM later, at frame 3500, in both
    let sixteenths = ArpSettings { rate: Rate::Sixteenth, ..ArpSettings::default() }.normalized(P_RATE).unwrap();
    let arp = ArpSettings { rate: Rate::Eighth, gate: 0.1, ..on_with(Mode::Up) };
    let patch = Patch { amp_env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.0, ..Patch::default().amp_env }, ..with(arp) };
    let block = |s: &mut Synth, from: u32, n: usize, events: &[TimedEvent]| -> Vec<f32> {
        // stopped, at 120 BPM to frame 1000 and 240 BPM after
        let segments: Vec<TransportSegment> =
            [(0u32, 120.0), (1000, 240.0)].iter().filter(|(at, _)| *at < from + n as u32).map(|&(at, bpm)| TransportSegment::still(at.saturating_sub(from), bpm)).collect();
        let view = TransportView { segments: &segments, tempo_bpm: segments[0].tempo_bpm, ..TransportView::stopped(SR) };
        let (mut l, mut r) = (vec![0.0f32; n], vec![0.0f32; n]);
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        s.process(&mut ProcessContext { audio: AudioBlock::output_only(n, &mut outs), events, transport: &view });
        l
    };
    let onsets = |out: &[f32]| -> Vec<usize> {
        let mut quiet = 400;
        let mut found = Vec::new();
        for (i, v) in out.iter().enumerate() {
            if v.abs() > 1e-6 {
                if quiet >= 400 {
                    found.push(i.saturating_sub(1));
                }
                quiet = 0;
            } else {
                quiet += 1;
            }
        }
        found
    };
    let key = TimedEvent::note_on(0, KB, 0, 1, 69, 0.8);
    // a host's event at frame 2000
    let mut host = prepared(patch.clone());
    let rate = TimedEvent::new(2000, EventSource::Host, 0, EventKind::Param { id: ParamId(P_RATE), value: sixteenths });
    let by_host = block(&mut host, 0, 5000, &[key, rate]);
    // an editor's write before the block that starts at frame 2000
    let mut editor = prepared(patch);
    let mut by_editor = block(&mut editor, 0, 2000, &[key]);
    editor.set_param(ParamId(P_RATE), sixteenths);
    by_editor.extend(block(&mut editor, 2000, 3000, &[]));
    assert_eq!(onsets(&by_host)[..2], [0, 3500]);
    assert_eq!(onsets(&by_editor)[..2], [0, 3500]);
}

#[test]
fn it_tells_what_its_release_messages_did_press_by_press() {
    // review 6420564261: what a take keeps of an All Notes Off, a cancellation or a panic is what
    // the arpeggiator did, told press by press at the message's frame (`arpeggiator_releases`).
    use rawdawg_dsp::processor::{ArpRelease, ArpReleaseBy, PressId};
    use rawdawg_synthesizer::morph_rack::{MorphRack, MorphRackState};
    let told = |p: &dyn Processor| {
        let mut v = Vec::new();
        p.arpeggiator_releases(&mut |r| v.push(r));
        v
    };
    let c4 = PressId { source: KB, channel: 0, note_id: 1, key: 60 };
    let cc123 = ArpReleaseBy::AllNotesOff { source: KB, channel: 0 };
    // (its key let go, its steps ended, the press taken, the press still there)
    let release = |frame, by, (key_up, steps, took, kept)| ArpRelease { frame, by, press: c4, key_up, steps, took, kept };
    // C4 played at 100 and let go at 1000 (Latch off: it leaves, its step sounds on to its gate
    // at 3050); All Notes Off at 2000 ends the step: told, the press gone already
    let mut s = prepared(with(on_with(Mode::Up)));
    render(&mut s, 0, 1024, 1024, true, &[on(100, 1, 60), off(1000, 1, 60)]);
    s.clear_arpeggiator_releases();
    render(&mut s, 1024, 3072, 2048, true, &[cc(2000, 123, 0.0)]);
    assert_eq!(told(&s), [release(976, cc123, (false, true, false, false))], "the step it ended");
    // past the gate's end (3050), it ends nothing: nothing told
    s.clear_arpeggiator_releases();
    render(&mut s, 3072, 4096, 1024, true, &[cc(3100, 123, 0.0)]);
    assert_eq!(told(&s), [], "nothing sounding, nothing told");
    // an All Sound Off first ends the step: the All Notes Off after it, in the same block, ends
    // nothing (review 6420564261)
    let mut s = prepared(with(on_with(Mode::Up)));
    render(&mut s, 0, 1024, 1024, true, &[on(100, 1, 60), off(1000, 1, 60)]);
    s.clear_arpeggiator_releases();
    render(&mut s, 1024, 3072, 2048, true, &[cc(2000, 120, 0.0), cc(2010, 123, 0.0)]);
    assert_eq!(told(&s), [], "All Sound Off had ended it");
    // Latch on (by a write): the latched press leaves at the All Notes Off, its step ended; under
    // the pedal it stays; a cancellation or a panic takes it
    for (pedal, message, by, did) in [
        (false, cc(2000, 123, 0.0), cc123, (false, true, true, false)),
        (true, cc(2000, 123, 0.0), cc123, (false, true, false, true)),
        (true, (2000, TimedEvent::new(0, KB, 0, EventKind::AllNotesOff { source: Some(KB) })), ArpReleaseBy::Cancel(KB), (false, true, true, false)),
        (false, panic_at(2000), ArpReleaseBy::Panic, (false, true, true, false)),
    ] {
        let mut s = prepared(with(on_with(Mode::Up)));
        let mut first = vec![param(0, P_LATCH, 1.0), on(100, 1, 60), off(1000, 1, 60)];
        if pedal {
            first.push(cc(50, 64, 1.0));
        }
        render(&mut s, 0, 1024, 1024, true, &first);
        s.clear_arpeggiator_releases();
        render(&mut s, 1024, 3072, 2048, true, &[message]);
        assert_eq!(told(&s), [release(976, by, did)], "pedal {pedal}, {by:?}");
    }
    // the arpeggiator off: nothing told
    let mut s = prepared(Patch::default());
    render(&mut s, 0, 3072, 1024, true, &[on(100, 1, 60), off(1000, 1, 60), cc(2000, 123, 0.0)]);
    assert_eq!(told(&s), [], "off");
    // (the adversarial pass on review 6420564261) off, a key another device's pedal keeps leaves
    // with its device's cancellation: told, as it changes what a later switch-on plays
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let mut s = prepared(with(ArpSettings { on: false, ..on_with(Mode::Up) }));
    let events =
        [(50, TimedEvent::new(0, b, 0, EventKind::Control { cc: 64, value: 1.0 })), (100, TimedEvent::note_on(0, a, 0, 1, 60, 0.8)), (500, TimedEvent::note_off(0, a, 0, 1, 60))];
    render(&mut s, 0, 1024, 1024, true, &events);
    s.clear_arpeggiator_releases();
    render(&mut s, 1024, 2048, 1024, true, &[(1500, TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) }))]);
    let a_c4 = PressId { source: a, channel: 0, note_id: 1, key: 60 };
    assert_eq!(told(&s), [ArpRelease { frame: 476, by: ArpReleaseBy::Cancel(a), press: a_c4, key_up: false, steps: false, took: true, kept: false }], "off: B's pedal kept it");
    // a key still held at its device's cancellation, B's pedal down: its key-up would leave it
    // to B's pedal: told
    let mut s = prepared(with(ArpSettings { on: false, ..on_with(Mode::Up) }));
    render(&mut s, 0, 1024, 1024, true, &events[..2]);
    s.clear_arpeggiator_releases();
    render(&mut s, 1024, 2048, 1024, true, &[(1500, TimedEvent::new(0, a, 0, EventKind::AllNotesOff { source: Some(a) }))]);
    assert_eq!(told(&s), [ArpRelease { frame: 476, by: ArpReleaseBy::Cancel(a), press: a_c4, key_up: true, steps: false, took: true, kept: false }], "held, B's pedal down");
    // a held key that goes as its own key-up would (Latch off, no pedal), no step of it sounding:
    // its key-up told, nothing more (review 6420913777); a key up already whose step's gate ends
    // on the message's frame: nothing
    let quarter = with(ArpSettings { rate: Rate::Quarter, ..on_with(Mode::Up) });
    for (message, held) in [(18_000, true), (12_000, false)] {
        let mut s = prepared(quarter.clone());
        let mut first = vec![on(0, 1, 60)];
        if !held {
            first.push(off(1000, 1, 60));
        }
        render(&mut s, 0, message - 900, 1024, true, &first);
        s.clear_arpeggiator_releases();
        render(&mut s, message - 900, message + 124, 1024, true, &[cc(message, 123, 0.0)]);
        let key_up = held.then_some(release(900, cc123, (true, false, false, false)));
        assert_eq!(told(&s), Vec::from_iter(key_up), "held {held}: at {message}");
    }
    // a rack tells each corner's
    let mut rack =
        MorphRack::new(MorphRackState::new([with(on_with(Mode::Up)), with(ArpSettings { rate: Rate::Eighth, ..on_with(Mode::Up) }), Patch::default(), Patch::default()], 0.5, 0.0));
    rack.prepare(&PrepareSpec::new(SR, 8192, BusLayout::Stereo)).unwrap();
    let (mut l, mut r) = (vec![0.0f32; 1000], vec![0.0f32; 1000]);
    let evs = [TimedEvent::note_on(100, KB, 0, 1, 60, 0.8), TimedEvent::new(500, KB, 0, EventKind::Control { cc: 123, value: 0.0 })];
    let segments = [TransportSegment::moving(0, 0.0, 120.0)];
    let view = TransportView { playing: true, segments: &segments, ..TransportView::stopped(SR) };
    let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
    rack.process(&mut ProcessContext { audio: AudioBlock::output_only(1000, &mut outs), events: &evs, transport: &view });
    // (the plain corners' synth, its arpeggiator off, lets the key go too)
    let (arpeggiated, plain) = (release(500, cc123, (true, true, false, false)), release(500, cc123, (true, false, false, false)));
    assert_eq!(told(&rack), [arpeggiated, arpeggiated, plain], "each corner's C4: its key let go, its step ended");
    rack.clear_arpeggiator_releases();
    assert_eq!(told(&rack), [], "cleared");
}

#[test]
fn a_choke_cuts_a_direct_tail_from_before_the_arpeggiator_and_only_its_own_senders_steps() {
    // review 6421392492 (3): a long release. C4 played directly, then the arpeggiator switched
    // on with C4 held: the direct note goes into its release, the arpeggio starts. A choke of C4
    // cuts both, the direct tail too
    let long = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 2.0 };
    let choke = |at: usize, src: EventSource, id: u32| (at, TimedEvent::new(0, src, 0, EventKind::NoteChoke { note_id: id, pitch: 60 }));
    let mut s = prepared(Patch { amp_env: long, ..with(ArpSettings::default()) });
    let out = render(&mut s, 0, 24_000, 256, true, &[on(0, 1, 60), param(2000, P_ON, 1.0), choke(8000, KB, 1)]);
    assert!(peak(&out[2500..7500]) > 0.02, "the direct tail and the arpeggio sound");
    assert_eq!(peak(&out[8500..24_000]), 0.0, "the choke cuts both");
    // two devices sharing a voice slot (0 and 27), each its C4 with note id 1: device 0's step
    // (from 0) and device 27's (from 6100) both sound their release past their gates; device
    // 0's choke cuts its own only
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(27));
    let mut s = prepared(Patch { amp_env: long, ..with(on_with(Mode::Up)) });
    let events = [
        (0, TimedEvent::note_on(0, a, 0, 1, 60, 0.8)),
        (100, TimedEvent::note_off(0, a, 0, 1, 60)),
        (6100, TimedEvent::note_on(0, b, 0, 1, 60, 0.8)),
        (6200, TimedEvent::note_off(0, b, 0, 1, 60)),
        choke(10_000, a, 1),
    ];
    render(&mut s, 0, 9_984, 256, true, &events);
    assert_eq!(s.active_voices(), 2, "both tails sound");
    render(&mut s, 9_984, 10_240, 256, true, &events);
    assert_eq!(s.active_voices(), 1, "device 0's choke cuts its own tail only");
    // (review 6421546961 (3)) played directly, the arpeggiator off: device 0's C4 and device 27's
    // C4, both with note id 1, both let go and sounding their release; the arpeggiator switched
    // on; device 0's choke cuts device 0's direct tail, not device 27's
    let mut s = prepared(Patch { amp_env: long, ..with(ArpSettings::default()) });
    let events = [
        (0, TimedEvent::note_on(0, a, 0, 1, 60, 0.8)),
        (100, TimedEvent::note_off(0, a, 0, 1, 60)),
        (200, TimedEvent::note_on(0, b, 0, 1, 60, 0.8)),
        (300, TimedEvent::note_off(0, b, 0, 1, 60)),
        param(1000, P_ON, 1.0),
        choke(5000, a, 1),
    ];
    render(&mut s, 0, 4864, 256, true, &events);
    assert_eq!(s.active_voices(), 2, "both direct tails sound");
    // (the adversarial pass on review 6421546961) a mono patch, the arpeggiator off: device 0
    // holds C4 (note id 1), device 27 presses C4 (note id 1) and lets it go: device 0's C4 is
    // still held, and the voice sounds on
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.005 };
    let mut mono = prepared(Patch { amp_env: short, voice_mode: rawdawg_synthesizer::patch::VoiceMode::MonoRetrigger, ..with(ArpSettings::default()) });
    let held = [(0, TimedEvent::note_on(0, a, 0, 1, 60, 0.8)), (1000, TimedEvent::note_on(0, b, 0, 1, 60, 0.8)), (2000, TimedEvent::note_off(0, b, 0, 1, 60))];
    let out = render(&mut mono, 0, 8192, 256, true, &held);
    let level = |w: &[f32]| w.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    assert!(level(&out[6000..8192]) > 0.5 * level(&out[1500..2000]), "device 0's C4 still holds the voice");
    // (a cut voice fades out over a few frames)
    render(&mut s, 4864, 5376, 256, true, &events);
    assert_eq!(s.active_voices(), 1, "device 0's choke cuts device 0's direct tail only");
}
