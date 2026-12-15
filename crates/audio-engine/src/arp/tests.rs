//! T-ARP at unit level (`docs/plans/arpeggiator.md`, tests A1–A14): the stage alone, fed
//! events and transport spans by hand, checked against the tempo map's rational oracle and an
//! instrument model that refuses stuck and stray notes.

use super::*;
use rawdawg_transport::TempoEntry;
use rawdawg_types::events::sort_events;
use rawdawg_types::units::UsPerQuarter;
use std::collections::{BTreeMap, BTreeSet};

const SR: SampleRate = SampleRate(48_000);
const KB: EventSource = EventSource::TypingKeyboard;
const DEV: EventSource = EventSource::MidiDevice(1);
/// One sixteenth at 120 BPM and 48 kHz.
const STEP: i64 = 6000;

fn tempo_map(entries: &[(i64, u32)]) -> TempoMap {
    TempoMap::new(entries.iter().map(|&(tick, us)| TempoEntry { tick: Tick(tick), us_per_quarter: UsPerQuarter(us) }).collect()).unwrap()
}

fn bpm120() -> TempoMap {
    tempo_map(&[(0, 500_000)])
}

fn arp_with(s: ArpSettings, rate: SampleRate) -> Arp {
    let mut a = Arp::new(s);
    a.prepare_for(DEFAULT_INPUT_CAPACITY, 8192, rate.as_f64());
    a
}

fn on_with(mode: Mode) -> ArpSettings {
    ArpSettings { on: true, mode, ..ArpSettings::default() }
}

type Abs = (i64, TimedEvent);

fn key(at: i64, src: EventSource, pitch: u8) -> Abs {
    (at, TimedEvent::note_on(0, src, 0, u32::from(pitch) + 1, pitch, 0.8))
}

fn key_up(at: i64, src: EventSource, pitch: u8) -> Abs {
    (at, TimedEvent::note_off(0, src, 0, u32::from(pitch) + 1, pitch))
}

fn cc(at: i64, src: EventSource, number: u8, value: f32) -> Abs {
    (at, TimedEvent::new(0, src, 0, EventKind::Control { cc: number, value }))
}

fn ev(at: i64, src: EventSource, kind: EventKind) -> Abs {
    (at, TimedEvent::new(0, src, 0, kind))
}

fn param(at: i64, id: u32, value: f32) -> Abs {
    (at, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(id), value }))
}

fn norm(id: u32, f: impl FnOnce(&mut ArpSettings)) -> f32 {
    let mut s = ArpSettings::default();
    f(&mut s);
    s.normalized(id).unwrap()
}

#[derive(Clone, Copy)]
enum Transport {
    Stopped {
        position: i64,
    },
    /// Playing from `start`; with `Some((loop_start, loop_end))` it wraps there.
    Playing {
        start: i64,
        looped: Option<(i64, i64)>,
    },
}

/// Run `arp` over `total` frames in blocks whose sizes `blocks` gives, feeding `input` and
/// `params` at their absolute frames; returns every output event at its absolute frame.
/// `swap_at` lists block starts where the plan is swapped: a fresh stage with the settings
/// `swap` returns takes over the live state.
#[allow(clippy::too_many_arguments)]
fn render_with(
    arp: &mut Arp,
    tempo: &TempoMap,
    rate: SampleRate,
    transport: Transport,
    input: &[Abs],
    params: &[Abs],
    total: i64,
    blocks: &mut dyn FnMut() -> u32,
    swap: &mut dyn FnMut(i64, &Arp) -> Option<ArpSettings>,
) -> Vec<Abs> {
    let mut out = Vec::new();
    let mut at = 0i64;
    let mut position = match transport {
        Transport::Stopped { position } => position,
        Transport::Playing { start, .. } => start,
    };
    while at < total {
        if let Some(s) = swap(at, arp) {
            let mut fresh = arp_with(s, rate);
            fresh.take_live_state(arp, true);
            *arp = fresh;
        }
        let n = i64::from(blocks().max(1)).min(total - at) as u32;
        let slice = |list: &[Abs]| -> Vec<TimedEvent> {
            let mut v: Vec<TimedEvent> = list
                .iter()
                .filter(|(t, _)| (at..at + i64::from(n)).contains(t))
                .map(|(t, e)| {
                    let mut e = *e;
                    e.frame = (t - at) as u32;
                    e
                })
                .collect();
            sort_events(&mut v);
            v
        };
        let (inp, par) = (slice(input), slice(params));
        let clock = match transport {
            Transport::Stopped { .. } => StepClock::stopped(n, position, tempo, rate),
            Transport::Playing { looped, .. } => {
                let mut c = StepClock::playing(n, position, tempo, rate);
                if let Some((ls, le)) = looped
                    && position + i64::from(n) > le
                {
                    c.first_len = (le - position) as u32;
                    c.loop_start = ls;
                    c.loop_len = (le - ls) as u32;
                    position = ls + (i64::from(n) - i64::from(c.first_len)) % (le - ls);
                } else {
                    position += i64::from(n);
                }
                c
            }
        };
        let block = arp.run(&inp, &par, &clock);
        assert!(block.len() <= Arp::delivery_bound(DEFAULT_INPUT_CAPACITY, 8192, rate.as_f64()), "a block within the delivery bound: {} events", block.len());
        for w in block.windows(2) {
            assert_ne!(w[0].delivery_cmp(&w[1]), std::cmp::Ordering::Greater, "a block's output is in delivery order");
        }
        for e in block {
            assert!(e.frame < n, "every event inside its block");
            // the absolute frame is kept beside it; the event reads frame 0 like the input
            out.push((at + i64::from(e.frame), TimedEvent { frame: 0, ..*e }));
        }
        at += i64::from(n);
    }
    out
}

fn render(arp: &mut Arp, tempo: &TempoMap, transport: Transport, input: &[Abs], params: &[Abs], total: i64, block: u32) -> Vec<Abs> {
    render_with(arp, tempo, SR, transport, input, params, total, &mut || block, &mut |_, _| None)
}

fn playing() -> Transport {
    Transport::Playing { start: 0, looped: None }
}

fn ons(out: &[Abs]) -> Vec<(i64, u8)> {
    out.iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOn { .. })).map(|(t, e)| (*t, note_pitch(e))).collect()
}

fn offs(out: &[Abs]) -> Vec<(i64, u8)> {
    out.iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. })).map(|(t, e)| (*t, note_pitch(e))).collect()
}

fn note_pitch(e: &TimedEvent) -> u8 {
    match e.kind {
        EventKind::NoteOn { pitch, .. } | EventKind::NoteOff { pitch, .. } => pitch,
        _ => 0,
    }
}

fn pitches(out: &[Abs]) -> Vec<u8> {
    ons(out).into_iter().map(|(_, p)| p).collect()
}

/// Notes of `mode` over `octaves` for C4 E4 G4 pressed at `presses`, playing at 120 BPM.
fn arpeggio(mode: Mode, octaves: u8, presses: &[(i64, u8)], steps: i64) -> Vec<Abs> {
    let mut a = arp_with(ArpSettings { octaves, ..on_with(mode) }, SR);
    let input: Vec<Abs> = presses.iter().map(|&(t, p)| key(t, KB, p)).collect();
    render(&mut a, &bpm120(), playing(), &input, &[], steps * STEP, 512)
}

const CEG: [(i64, u8); 3] = [(0, 60), (0, 64), (0, 67)];

// ---- A1: orders ----

#[test]
fn each_mode_plays_the_held_keys_in_its_order() {
    assert_eq!(pitches(&arpeggio(Mode::Up, 1, &CEG, 7)), [60, 64, 67, 60, 64, 67, 60]);
    assert_eq!(pitches(&arpeggio(Mode::Up, 2, &CEG, 7)), [60, 64, 67, 72, 76, 79, 60]);
    assert_eq!(pitches(&arpeggio(Mode::Down, 1, &CEG, 7)), [67, 64, 60, 67, 64, 60, 67]);
    assert_eq!(pitches(&arpeggio(Mode::Down, 2, &CEG, 7)), [79, 76, 72, 67, 64, 60, 79]);
    assert_eq!(pitches(&arpeggio(Mode::UpDown, 1, &CEG, 9)), [60, 64, 67, 64, 60, 64, 67, 64, 60]);
    assert_eq!(pitches(&arpeggio(Mode::DownUp, 1, &CEG, 9)), [67, 64, 60, 64, 67, 64, 60, 64, 67]);
    // pressed G, then C, then E
    let played = [(0, 67), (1, 60), (2, 64)];
    assert_eq!(pitches(&arpeggio(Mode::AsPlayed, 1, &played, 7)), [67, 60, 64, 67, 60, 64, 67]);
    assert_eq!(pitches(&arpeggio(Mode::AsPlayed, 2, &played, 7)), [67, 60, 64, 79, 72, 76, 67]);
    // one held key repeats in every mode
    for mode in Mode::ALL {
        assert_eq!(pitches(&arpeggio(mode, 1, &[(0, 62)], 4)), [62; 4], "{mode:?}");
    }
    // steps fall every sixteenth
    let frames: Vec<i64> = ons(&arpeggio(Mode::Up, 1, &CEG, 7)).into_iter().map(|(t, _)| t).collect();
    assert_eq!(frames, (0..7).map(|k| k * STEP).collect::<Vec<_>>());
}

#[test]
fn chord_mode_plays_every_key_an_octave_higher_each_step() {
    let out = arpeggio(Mode::Chord, 2, &CEG, 4);
    let by_step: Vec<Vec<u8>> = (0..4).map(|k| ons(&out).into_iter().filter(|(t, _)| *t == k * STEP).map(|(_, p)| p).collect()).collect();
    assert_eq!(by_step, [vec![60, 64, 67], vec![72, 76, 79], vec![60, 64, 67], vec![72, 76, 79]]);
}

#[test]
fn random_plays_only_held_keys_and_repeats_for_a_chord_started_at_the_same_tick() {
    let a = pitches(&arpeggio(Mode::Random, 2, &CEG, 64));
    let b = pitches(&arpeggio(Mode::Random, 2, &CEG, 64));
    assert_eq!(a, b, "the same chord start gives the same sequence");
    let allowed = [60, 64, 67, 72, 76, 79];
    assert!(a.iter().all(|p| allowed.contains(p)));
    assert!(allowed.iter().all(|p| a.contains(p)), "every value comes up in 64 steps: {a:?}");
    // a chord started at another tick plays another sequence
    let later: Vec<(i64, u8)> = CEG.iter().map(|&(_, p)| (STEP * 4, p)).collect();
    let c = pitches(&arpeggio(Mode::Random, 2, &later, 68));
    assert_ne!(a[..32], c[..32]);
}

// ---- A2: gate ----

#[test]
fn a_note_lasts_the_gate_of_its_step_and_a_full_gate_ends_before_the_next_note() {
    for (gate, len) in [(0.5f32, 3000i64), (0.05, 300), (0.8, 4800)] {
        let mut a = arp_with(ArpSettings { gate, ..on_with(Mode::Up) }, SR);
        let out = render(&mut a, &bpm120(), playing(), &[key(0, KB, 60)], &[], 3 * STEP, 700);
        let starts: Vec<i64> = ons(&out).iter().map(|(t, _)| *t).collect();
        let ends: Vec<i64> = offs(&out).iter().map(|(t, _)| *t).collect();
        assert_eq!(ends, starts.iter().map(|s| s + len).collect::<Vec<_>>(), "gate {gate}");
    }
    let mut a = arp_with(ArpSettings { gate: 1.0, ..on_with(Mode::Up) }, SR);
    let out = render(&mut a, &bpm120(), playing(), &CEG.map(|(t, p)| key(t, KB, p)), &[], 3 * STEP, 4096);
    let at_step: Vec<&EventKind> = out.iter().filter(|(t, _)| *t == STEP).map(|(_, e)| &e.kind).collect();
    assert!(
        matches!(at_step.as_slice(), [EventKind::NoteOff { pitch: 60, .. }, EventKind::NoteOn { pitch: 64, .. }]),
        "at 100 % the note-off shares the next note-on's frame and comes first: {at_step:?}"
    );
}

// ---- A3: the grid ----

/// Every note-on after the first sits on the tick→frame conversion of consecutive grid lines,
/// within half a frame of the exact rational position.
fn assert_on_grid(out: &[Abs], tempo: &TempoMap, rate: SampleRate, step_ticks: i64) {
    let starts: Vec<i64> = ons(out).iter().map(|(t, _)| *t).collect();
    assert!(starts.len() > 2);
    for (k, &at) in starts.iter().enumerate() {
        let tick = Tick(k as i64 * step_ticks);
        assert_eq!(at, tempo.tick_to_frame(tick, rate), "step {k}");
        let (num, den) = tempo.tick_to_frame_rational(tick, rate);
        assert!((i128::from(at) * den - num).abs() * 2 <= den, "step {k} within half a frame of the oracle");
    }
}

#[test]
fn steps_fall_on_the_tempo_maps_grid_across_tempo_changes_and_rates() {
    let tempo = tempo_map(&[(0, 500_000), (3840, 618_557), (7680, 150_000)]);
    for rate in [SampleRate(44_100), SR, SampleRate(96_000)] {
        let mut a = arp_with(on_with(Mode::Up), rate);
        let total = tempo.tick_to_frame(Tick(4 * 3840), rate);
        let out = render_with(&mut a, &tempo, rate, playing(), &[key(0, KB, 60)], &[], total, &mut || 333, &mut |_, _| None);
        assert_on_grid(&out, &tempo, rate, 240);
        assert_eq!(ons(&out).len(), 64, "four bars of sixteenths at {rate:?}");
    }
}

#[test]
fn an_hour_of_steps_does_not_drift() {
    // 1/32T at 97 BPM: 2474.2… frames a step, so rounding errors would add up if accumulated
    let tempo = tempo_map(&[(0, 618_557)]);
    let mut a = arp_with(ArpSettings { rate: Rate::ThirtySecondTriplet, ..on_with(Mode::Up) }, SR);
    let total = 3600 * 48_000;
    let out = render(&mut a, &tempo, playing(), &[key(0, KB, 60)], &[], total, 8192);
    let starts = ons(&out);
    let last = starts.len() as i64 - 1;
    assert!(last > 69_000);
    assert_eq!(starts[last as usize].0, tempo.tick_to_frame(Tick(last * 80), SR));
    for (k, (at, _)) in starts.iter().enumerate().step_by(997) {
        assert_eq!(*at, tempo.tick_to_frame(Tick(k as i64 * 80), SR), "step {k}");
    }
    // stopped, the free clock counts each step from the chord's first and rounds it once:
    // 80 ticks × 618 557 µs / 960 / 1e6 × 48 000 = 2474.228 frames exactly
    let mut a = arp_with(ArpSettings { rate: Rate::ThirtySecondTriplet, ..on_with(Mode::Up) }, SR);
    let out = render(&mut a, &tempo, Transport::Stopped { position: 0 }, &[key(1234, KB, 60)], &[], 600 * 48_000, 8192);
    let starts = ons(&out);
    assert!(starts.len() > 11_000);
    for (k, (at, _)) in starts.iter().enumerate() {
        let exact = k as i64 * 2_474_228;
        if exact % 1000 != 500 {
            // (ties are left to the float rounding)
            assert_eq!(*at, 1234 + (exact + 500) / 1000, "free step {k}");
        }
    }
}

// ---- A4 (unit): block sizes ----

fn busy_input(seed: u64) -> Vec<Abs> {
    let mut rng = seed | 1;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mut input = Vec::new();
    let mut held: BTreeMap<u8, EventSource> = BTreeMap::new();
    let mut t = 0i64;
    loop {
        t += (next() % 9000) as i64;
        if t >= 19 * 48_000 {
            break;
        }
        let pitch = 48 + (next() % 24) as u8;
        let src = if next() % 2 == 0 { KB } else { DEV };
        match held.get(&pitch).copied() {
            Some(s) => {
                input.push(key_up(t, s, pitch));
                held.remove(&pitch);
            }
            None if held.len() < 6 => {
                input.push(key(t, src, pitch));
                held.insert(pitch, src);
            }
            None => {}
        }
        if next() % 23 == 0 {
            input.push(cc(t, KB, 64, if next() % 2 == 0 { 1.0 } else { 0.0 }));
        }
    }
    input
}

#[test]
fn the_output_does_not_depend_on_the_block_size() {
    // 120 BPM, then 97 BPM from frame 192 000, where a step is a fraction of frames (7422.68…
    // for a sixteenth), so a free clock re-anchored at block starts would round differently
    let tempo = tempo_map(&[(0, 500_000), (7680, 618_557)]);
    let input = busy_input(7);
    let params = [
        param(96_000, P_RATE, norm(P_RATE, |s| s.rate = Rate::EighthTriplet)),
        param(200_000, P_MODE, norm(P_MODE, |s| s.mode = Mode::AsPlayed)),
        param(300_000, P_ON, 0.0),
        param(310_000, P_ON, 1.0),
        param(400_000, P_LATCH, 1.0),
        param(500_000, P_LATCH, 0.0),
        param(600_000, P_MODE, norm(P_MODE, |s| s.mode = Mode::Random)),
    ];
    let start = ArpSettings { octaves: 2, gate: 0.7, ..on_with(Mode::UpDown) };
    for transport in [Transport::Playing { start: 0, looped: Some((24_000, 24_000 + 4 * 96_000 + 1234)) }, Transport::Stopped { position: 400_000 }] {
        let mut reference: Option<Vec<Abs>> = None;
        let mut rng = 99u64;
        let sizes: [&mut dyn FnMut() -> u32; 5] = [&mut || 64, &mut || 256, &mut || 1000, &mut || 4096, &mut move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            1 + (rng % 4096) as u32
        }];
        for blocks in sizes {
            let mut a = arp_with(start, SR);
            let out = render_with(&mut a, &tempo, SR, transport, &input, &params, 20 * 48_000, blocks, &mut |_, _| None);
            assert!(ons(&out).len() > 80, "{} notes", ons(&out).len());
            match &reference {
                None => reference = Some(out),
                Some(r) => assert_eq!(&out, r),
            }
        }
    }
}

// ---- A5: the first step ----

#[test]
fn a_chords_first_step_sounds_at_the_key_press() {
    // stopped: the free clock starts at the press
    let mut a = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut a, &bpm120(), Transport::Stopped { position: 777 }, &[key(1234, KB, 60)], &[], 4 * STEP, 512);
    assert_eq!(ons(&out).iter().map(|(t, _)| *t).collect::<Vec<_>>(), [1234, 1234 + STEP, 1234 + 2 * STEP, 1234 + 3 * STEP]);
    // playing: 5 ms early or late, the next step is one step after the beat it is nearest
    for press in [24_000 - 240, 24_000 + 240] {
        let mut a = arp_with(on_with(Mode::Up), SR);
        let out = render(&mut a, &bpm120(), playing(), &[key(press, KB, 60)], &[], 40_000, 512);
        assert_eq!(ons(&out).iter().map(|(t, _)| *t).collect::<Vec<_>>(), [press, 30_000, 36_000], "press at {press}");
        assert_eq!(offs(&out)[0].0, press + (30_000 - press) / 2, "the first step's gate runs to the next step");
    }
    // a key of the chord struck 10 ms later joins from the second step
    assert_eq!(pitches(&arpeggio(Mode::Up, 1, &[(0, 60), (480, 64)], 3)), [60, 64, 60]);
}

// ---- A6: the chord changes ----

#[test]
fn keys_join_and_leave_without_restarting_the_cycle() {
    let mut input: Vec<Abs> = CEG.iter().map(|&(t, p)| key(t, KB, p)).collect();
    input.push(key(7000, KB, 62));
    let mut a = arp_with(on_with(Mode::Up), SR);
    assert_eq!(pitches(&render(&mut a, &bpm120(), playing(), &input, &[], 7 * STEP, 512)), [60, 64, 67, 60, 62, 64, 67]);

    // the key due next is released before its turn: it is skipped
    let mut input: Vec<Abs> = CEG.iter().map(|&(t, p)| key(t, KB, p)).collect();
    input.push(key_up(7000, KB, 67));
    let mut a = arp_with(on_with(Mode::Up), SR);
    assert_eq!(pitches(&render(&mut a, &bpm120(), playing(), &input, &[], 4 * STEP, 512)), [60, 64, 60, 64]);

    // the cycle starts over only once every key is up
    let mut input: Vec<Abs> = CEG.iter().map(|&(t, p)| key(t, KB, p)).collect();
    input.extend(CEG.iter().map(|&(_, p)| key_up(13_000, KB, p)));
    input.extend([key(20_000, KB, 64), key(20_000, KB, 67)]);
    let mut a = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[], 5 * STEP, 512);
    assert_eq!(ons(&out), [(0, 60), (6000, 64), (12_000, 67), (20_000, 64), (24_000, 67)]);
}

// ---- A7: latch ----

#[test]
fn latch_keeps_the_chord_until_a_new_one_and_panic_clears_it() {
    let latch = ArpSettings { latch: true, ..on_with(Mode::Up) };
    // released keys keep playing
    let input = [key(0, KB, 60), key(0, KB, 64), key_up(1000, KB, 60), key_up(1000, KB, 64)];
    let mut a = arp_with(latch, SR);
    assert_eq!(pitches(&render(&mut a, &bpm120(), playing(), &input, &[], 4 * STEP, 512)), [60, 64, 60, 64]);

    // a key pressed once all are up starts a new chord; one pressed while another is held joins
    let input = [key(0, KB, 60), key(0, KB, 64), key_up(1000, KB, 60), key_up(1000, KB, 64), key(13_000, KB, 67), key(15_000, KB, 72)];
    let mut a = arp_with(latch, SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[], 5 * STEP, 512);
    assert_eq!(ons(&out), [(0, 60), (6000, 64), (12_000, 60), (13_000, 67), (18_000, 72), (24_000, 67)]);

    // Latch off drops the keys nobody holds; Panic drops latched keys
    for stop in [param(8000, P_LATCH, 0.0), (8000, TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None }))] {
        let (params, input2): (Vec<Abs>, Vec<Abs>) =
            if matches!(stop.1.kind, EventKind::Param { .. }) { (vec![stop], input[..4].to_vec()) } else { (vec![], input[..4].iter().copied().chain([stop]).collect()) };
        let mut a = arp_with(latch, SR);
        let out = render(&mut a, &bpm120(), playing(), &input2, &params, 6 * STEP, 512);
        assert_eq!(ons(&out), [(0, 60), (6000, 64)]);
        let mut inst = Instrument::default();
        out.iter().for_each(|(t, e)| inst.apply(*t, e));
        assert!(inst.sounding.is_empty(), "both notes end");
    }
}

// ---- A8: the sustain pedal ----

#[test]
fn the_pedal_holds_keys_in_the_arpeggiator_one_per_midi_channel() {
    // keys released under the pedal keep playing until it lifts; CC 64 never reaches the instrument
    let input = [cc(0, KB, 64, 1.0), key(0, KB, 60), key_up(1000, KB, 60), cc(13_000, KB, 64, 0.0)];
    let mut a = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[], 4 * STEP, 512);
    assert_eq!(ons(&out), [(0, 60), (6000, 60), (12_000, 60)]);
    assert!(!out.iter().any(|(_, e)| matches!(e.kind, EventKind::Control { cc: 64, .. })));

    // one pedal per MIDI channel: the device presses it, the typing keyboard lifts it
    let input = [cc(0, DEV, 64, 1.0), key(0, KB, 60), key_up(1000, KB, 60), cc(7000, KB, 64, 0.0)];
    let mut a = arp_with(on_with(Mode::Up), SR);
    assert_eq!(ons(&render(&mut a, &bpm120(), playing(), &input, &[], 4 * STEP, 512)), [(0, 60), (6000, 60)]);

    // Reset All Controllers lifts it, and passes on
    let input = [cc(0, KB, 64, 1.0), key(0, KB, 60), key_up(1000, KB, 60), cc(7000, DEV, 121, 0.0)];
    let mut a = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[], 4 * STEP, 512);
    assert_eq!(ons(&out), [(0, 60), (6000, 60)]);
    assert!(out.iter().any(|(t, e)| *t == 7000 && matches!(e.kind, EventKind::Control { cc: 121, .. })));

    // a pedal on another MIDI channel holds nothing here
    let mut other = cc(0, KB, 64, 1.0);
    other.1.channel = 1;
    let input = [other, key(0, KB, 60), key_up(1000, KB, 60)];
    let mut a = arp_with(on_with(Mode::Up), SR);
    assert_eq!(ons(&render(&mut a, &bpm120(), playing(), &input, &[], 4 * STEP, 512)), [(0, 60)]);

    // while off the pedal passes as it comes
    let input = [cc(0, KB, 64, 1.0), key(0, KB, 60)];
    let mut a = arp_with(ArpSettings::default(), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[], STEP, 512);
    assert!(out.iter().any(|(_, e)| matches!(e.kind, EventKind::Control { cc: 64, .. })));
}

// ---- A9 (unit): sources ----

#[test]
fn a_cancelled_source_loses_its_keys_and_the_others_play_on() {
    let input = [
        key(0, KB, 60),
        key(0, DEV, 67),
        ev(7000, DEV, EventKind::AllNotesOff { source: Some(DEV) }),
        ev(19_000, EventSource::Transport, EventKind::AllNotesOff { source: Some(EventSource::Transport) }),
    ];
    let mut a = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[], 5 * STEP, 512);
    assert_eq!(pitches(&out), [60, 67, 60, 60, 60]);
    // its sounding note ends with a note-off (a hosted plugin cannot be told one source's
    // all-notes-off), and the cancellation, with nothing of that source left, is not passed on
    assert!(!out.iter().any(|(_, e)| matches!(e.kind, EventKind::AllNotesOff { .. })), "not passed while on");
    assert!(out.iter().any(|(t, e)| *t == 7000 && e.source == DEV && matches!(e.kind, EventKind::NoteOff { pitch: 67, .. })), "the device's note ends at its cancellation");
    // the arpeggio's notes carry the source of the key they play
    let sources: Vec<EventSource> = out.iter().filter(|(_, e)| e.kind.is_note_on()).map(|(_, e)| e.source).collect();
    assert_eq!(sources, [KB, DEV, KB, KB, KB]);

    // a panic of every source ends it all
    let input = [key(0, KB, 60), key(0, DEV, 67), ev(7000, EventSource::Transport, EventKind::AllNotesOff { source: None })];
    let mut a = arp_with(on_with(Mode::Up), SR);
    assert_eq!(pitches(&render(&mut a, &bpm120(), playing(), &input, &[], 5 * STEP, 512)), [60, 67]);
}

// ---- A10 + A14 (unit): note pairing under anything ----

/// What an instrument holds: a note-on must not reuse a sounding id, a note-off must end a
/// sounding note, and the ends a source, a channel or everything get are applied. A panic
/// (every source's all-notes-off, `Reset`) is followed in its frame by a note-off for each of the
/// stage's notes (a hosted plugin takes no panic): those end notes the panic already ended.
type Sounding = BTreeSet<(EventSource, u8, u32)>;

#[derive(Default)]
struct Instrument {
    sounding: Sounding,
    panicked: Option<(i64, Sounding)>,
    /// Notes a CC 120 ended here (every source's on its MIDI channel, as a native instrument
    /// does) whose own release may still come: another source's key-up (the sender's keys got
    /// theirs from the stage before the controller).
    controller_ended: Sounding,
    /// It takes a sender's All Notes Off (CC 123) as their release, together (the native
    /// instruments): else one reaching it is a fault (a hosted plugin takes it for every source).
    takes_cc_123: bool,
}

impl Instrument {
    fn apply(&mut self, at: i64, e: &TimedEvent) {
        match e.kind {
            EventKind::NoteOn { note_id, .. } => assert!(self.sounding.insert((e.source, e.channel, note_id)), "note id {note_id} reused while sounding at {at}"),
            EventKind::NoteOff { note_id, .. } => {
                let key = (e.source, e.channel, note_id);
                let after_panic = self.panicked.as_mut().is_some_and(|(t, ended)| *t == at && ended.remove(&key));
                let after_controller = self.controller_ended.remove(&key);
                assert!(self.sounding.remove(&key) || after_panic || after_controller, "stray note-off {e:?} at {at}");
            }
            // All Notes Off stays in the stage, which sends its sender's releases on that MIDI
            // channel instead: a hosted plugin would end every source's notes there (review
            // 6355865288)
            // (review 6355865288); an instrument that takes it as the sender's release is passed
            // it, and the stage sends none of those notes another (review 6359260330)
            EventKind::Control { cc: 123, .. } if self.takes_cc_123 => self.sounding.retain(|(s, c, _)| !(*s == e.source && *c == e.channel)),
            EventKind::Control { cc: 123, .. } => panic!("CC 123 reached the instrument at {at}: {e:?}"),
            EventKind::Control { cc: 120, .. } => {
                let ended: Vec<(EventSource, u8, u32)> = self.sounding.iter().copied().filter(|(_, c, _)| *c == e.channel).collect();
                for k in ended {
                    self.sounding.remove(&k);
                    self.controller_ended.insert(k);
                }
            }
            EventKind::AllNotesOff { source: Some(src) } => {
                // the stage's own release of each key it gives up follows at the same frame (it
                // sorts after the all-notes-off; a hosted plugin takes no one source's
                // all-notes-off, so that release is the one it acts on)
                let ended: Sounding = self.sounding.iter().copied().filter(|(s, _, _)| *s == src).collect();
                self.sounding.retain(|(s, _, _)| *s != src);
                self.panicked = Some((at, ended));
            }
            EventKind::AllNotesOff { source: None } | EventKind::Reset => self.panicked = Some((at, std::mem::take(&mut self.sounding))),
            _ => {}
        }
    }
}

struct Fuzz {
    rng: u64,
}

impl Fuzz {
    fn next(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A well-formed random performance: keys from three sources on two MIDI channels, pedals,
/// note ends, cancellations, panics and parameter changes; then every key comes up, the pedals
/// lift and Latch goes off.
fn performance(seed: u64, total: i64) -> (Vec<Abs>, Vec<Abs>) {
    let mut f = Fuzz { rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1 };
    let sources = [KB, DEV, EventSource::Transport];
    let mut held: BTreeMap<(EventSource, u8, u8), u32> = BTreeMap::new();
    let mut next_id = 1u32;
    let (mut input, mut params) = (Vec::new(), Vec::new());
    let mut t = 0i64;
    let end = total - 4 * 48_000;
    loop {
        t += f.below(4000) as i64;
        if t >= end {
            break;
        }
        let src = sources[f.below(3) as usize];
        let ch = f.below(2) as u8;
        let at = |kind: EventKind| (t, TimedEvent::new(0, src, ch, kind));
        match f.below(100) {
            0..=44 => {
                let pitch = 40 + f.below(30) as u8;
                if held.len() < 12 && !held.contains_key(&(src, ch, pitch)) {
                    held.insert((src, ch, pitch), next_id);
                    input.push(at(EventKind::NoteOn { note_id: next_id, pitch, velocity: 0.7 }));
                    next_id += 1;
                }
            }
            45..=79 => {
                let mine: Vec<(EventSource, u8, u8)> = held.keys().filter(|k| k.0 == src).copied().collect();
                if !mine.is_empty() {
                    let k = mine[f.below(mine.len() as u64) as usize];
                    let id = held.remove(&k).unwrap();
                    input.push((t, TimedEvent::new(0, k.0, k.1, EventKind::NoteOff { note_id: id, pitch: k.2 })));
                }
            }
            80..=85 => input.push(at(EventKind::Control { cc: 64, value: if f.below(2) == 0 { 1.0 } else { 0.0 } })),
            86 => {
                input.push(at(EventKind::Control { cc: [120, 123][f.below(2) as usize], value: 0.0 }));
                held.retain(|k, _| !(k.0 == src && k.1 == ch));
            }
            87 => input.push(at(EventKind::Control { cc: 121, value: 0.0 })),
            88 => input.push(at(EventKind::PitchBend { value: 0.25 })),
            89 => {
                input.push(at(EventKind::AllNotesOff { source: Some(src) }));
                held.retain(|k, _| k.0 != src);
            }
            90 if f.below(4) == 0 => {
                input.push(at(EventKind::AllNotesOff { source: None }));
                held.clear();
            }
            _ => {
                let id = [P_ON, P_MODE, P_RATE, P_OCTAVES, P_GATE, P_LATCH][f.below(6) as usize];
                params.push(param(t, id, f.below(1001) as f32 / 1000.0));
            }
        }
    }
    // every key comes up, every pedal lifts, Latch goes off
    for ((src, ch, pitch), id) in held {
        input.push((end, TimedEvent::new(0, src, ch, EventKind::NoteOff { note_id: id, pitch })));
    }
    for src in sources {
        for ch in 0..2 {
            input.push((end + 1, TimedEvent::new(0, src, ch, EventKind::Control { cc: 64, value: 0.0 })));
        }
    }
    params.push(param(end + 2, P_LATCH, 0.0));
    (input, params)
}

#[test]
fn every_note_the_instrument_gets_ends_once_and_no_note_off_is_stray() {
    let tempo = tempo_map(&[(0, 500_000), (9600, 300_000)]);
    let total = 30 * 48_000;
    for seed in 1..=60u64 {
        let (input, params) = performance(seed, total);
        let transport = match seed % 3 {
            0 => Transport::Stopped { position: 0 },
            1 => Transport::Playing { start: 0, looped: None },
            _ => Transport::Playing { start: 1000, looped: Some((0, 96_000 * 2 + 777)) },
        };
        let start = ArpSettings { on: seed % 2 == 0, ..ArpSettings::default() };
        let mut f = Fuzz { rng: seed | 1 };
        let mut sizes = move || 1 + f.below(3000) as u32;
        let mut g = Fuzz { rng: (seed << 8) | 1 };
        // plan swaps now and then, half of them with other settings
        let mut swap = move |_at: i64, a: &Arp| {
            (g.below(20) == 0).then(|| {
                let mut s = a.settings();
                if g.below(2) == 0 {
                    s.rate = Rate::ALL[g.below(14) as usize];
                    s.on = !s.on;
                }
                s
            })
        };
        // half of them feed an instrument that takes a sender's All Notes Off (a native one)
        let takes_cc_123 = (seed / 2) % 2 == 0;
        let mut a = arp_with(start, SR);
        a.set_sender_all_notes_off(takes_cc_123);
        let out = render_with(&mut a, &tempo, SR, transport, &input, &params, total, &mut sizes, &mut swap);
        let mut inst = Instrument { takes_cc_123, ..Instrument::default() };
        for (at, e) in &out {
            inst.apply(*at, e);
        }
        assert!(inst.sounding.is_empty(), "seed {seed}: notes left sounding {:?}", inst.sounding);
        assert_eq!(a.overflows(), 0);
    }
}

// ---- A11: switching ----

#[test]
fn switching_on_takes_the_held_keys_over_and_switching_off_ends_the_arpeggio() {
    // off: the key sounds directly; On ends it and arpeggiates it from that frame
    let input = [key(0, KB, 60), key_up(20_000, KB, 60)];
    let params = [param(3000, P_ON, 1.0)];
    let mut a = arp_with(ArpSettings::default(), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &params, 4 * STEP, 512);
    let notes: Vec<(i64, bool, u32)> = out
        .iter()
        .filter_map(|(t, e)| match e.kind {
            EventKind::NoteOn { note_id, .. } => Some((*t, true, note_id)),
            EventKind::NoteOff { note_id, .. } => Some((*t, false, note_id)),
            _ => None,
        })
        .collect();
    assert_eq!(notes[0], (0, true, 61), "passed while off");
    assert_eq!(notes[1], (3000, false, 61), "ended at the switch");
    assert!(notes[2].0 == 3000 && notes[2].1 && notes[2].2 != 61, "the arpeggio starts at the switch");
    assert!(!notes.iter().any(|n| n.0 == 20_000 && !n.1 && n.2 == 61), "the key's own note-off is not passed twice");

    // On, then Off: the arpeggio's note ends at the switch; the key stays silent, its note-off is not passed
    let input = [key(0, KB, 60), key_up(20_000, KB, 60), key(21_000, KB, 64)];
    let params = [param(7000, P_ON, 0.0)];
    let mut a = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &params, 4 * STEP, 512);
    assert_eq!(ons(&out), [(0, 60), (6000, 60), (21_000, 64)]);
    assert_eq!(offs(&out), [(3000, 60), (7000, 60)]);

    // the instrument's pedal: lifted at On (the direct note really ends), pressed again at Off
    let input = [cc(0, KB, 64, 1.0), key(0, KB, 60)];
    let params = [param(1000, P_ON, 1.0), param(9000, P_ON, 0.0)];
    let mut a = arp_with(ArpSettings::default(), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &params, 2 * STEP, 512);
    let at = |t: i64| out.iter().filter(|(x, _)| *x == t).map(|(_, e)| e.kind).collect::<Vec<_>>();
    assert!(
        matches!(at(1000).as_slice(), [EventKind::NoteOff { note_id: 61, .. }, EventKind::Control { cc: 64, value: 0.0 }, EventKind::NoteOn { pitch: 60, .. }]),
        "{:?}",
        at(1000)
    );
    assert!(at(9000).iter().any(|k| matches!(k, EventKind::Control { cc: 64, value: 1.0 })), "{:?}", at(9000));
}

// ---- A12: what passes through ----

#[test]
fn controllers_and_parameters_pass_and_per_note_expression_of_held_keys_does_not() {
    let input = [
        key(0, KB, 60),
        ev(100, KB, EventKind::PitchBend { value: 0.5 }),
        cc(200, KB, 1, 0.3),
        ev(300, KB, EventKind::ChannelPressure { value: 0.2 }),
        ev(400, KB, EventKind::Param { id: ParamId(7), value: 0.9 }),
        ev(500, KB, EventKind::NotePressure { note_id: 61, value: 0.4 }),
    ];
    let mut a = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[], STEP, 512);
    let passed: Vec<(i64, EventKind)> = out.iter().filter(|(_, e)| !matches!(e.kind, EventKind::NoteOn { .. } | EventKind::NoteOff { .. })).map(|(t, e)| (*t, e.kind)).collect();
    assert_eq!(passed, input[1..5].iter().map(|(t, e)| (*t, e.kind)).collect::<Vec<_>>());

    // off: everything passes exactly as it came
    let input = busy_input(3);
    let mut a = arp_with(ArpSettings::default(), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[], 20 * 48_000, 1000);
    let mut expected: Vec<Abs> = input.clone();
    expected.sort_by(|x, y| x.0.cmp(&y.0).then(x.1.schedule_cmp(&y.1)));
    let strip = |v: &[Abs]| v.iter().map(|(t, e)| (*t, e.source, e.channel, e.kind)).collect::<Vec<_>>();
    assert_eq!(strip(&out), strip(&expected));
}

// ---- A13 (unit): bounds ----

#[test]
fn keys_beyond_the_bound_are_counted_and_never_stuck() {
    let mut input: Vec<Abs> = (0..33).map(|i| key(0, KB, 40 + i)).collect();
    input.extend((0..33).map(|i| key_up(30_000, KB, 40 + i)));
    let mut a = arp_with(on_with(Mode::Chord), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[], 10 * STEP, 512);
    assert_eq!(a.dropped_keys(), 1);
    assert_eq!(ons(&out).iter().filter(|(t, _)| *t == 0).count(), MAX_KEYS);
    let mut inst = Instrument::default();
    out.iter().for_each(|(t, e)| inst.apply(*t, e));
    assert!(inst.sounding.is_empty());

    // more keys than the ledger holds while off: the extra one is refused (counted), never sent:
    // the stage sends only an attack it can release (N1), so nothing it sent outlives the switch
    // to On and no key-up of a refused key reaches the instrument (N3)
    let sources = [KB, DEV, EventSource::MidiDevice(2)];
    let k = |i: usize| (sources[i % 3], (i / 3 / 128) as u8, i as u32 + 1, ((i / 3) % 128) as u8);
    let mut input: Vec<Abs> = (0..=LEDGER_KEYS).map(|i| (i as i64, TimedEvent::note_on(0, k(i).0, k(i).1, k(i).2, k(i).3, 0.8))).collect();
    input.extend((0..=LEDGER_KEYS).map(|i| (4000, TimedEvent::note_off(0, k(i).0, k(i).1, k(i).2, k(i).3))));
    let mut a = arp_with(ArpSettings::default(), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[param(2000, P_ON, 1.0)], 2 * STEP, 512);
    assert_eq!(a.dropped_keys(), 1);
    assert_eq!(ons(&out).iter().filter(|(t, _)| *t < 2000).count(), LEDGER_KEYS, "the keys in the ledger pass while off, the extra one does not");
    assert!(!out.iter().any(|(_, e)| matches!(e.kind, EventKind::AllNotesOff { .. })), "no all-notes-off");
    let extra = k(LEDGER_KEYS);
    assert!(!out.iter().any(|(_, e)| e.source == extra.0 && matches!(e.kind, EventKind::NoteOff { note_id, .. } if note_id == extra.2)), "the refused key's key-up is not sent");
    let mut inst = Instrument::default();
    out.iter().for_each(|(t, e)| inst.apply(*t, e));
    assert!(inst.sounding.is_empty(), "nothing left sounding: {:?}", inst.sounding);
}

#[test]
fn a_direct_note_and_an_arpeggio_note_never_share_a_key_and_an_id() {
    // review 6324898078 (1): device A fills the ledger while off; device B's first C4 (id 1)
    // comes then (refused: the stage could not release it). A's keys come up, B plays C4 again
    // (id 2, tracked and sent), and the arpeggiator is switched on: the switch ends id 2, and the
    // arpeggio's first C4 (B's source, the stage's id 1) is the only note of that key and id
    // sounding; it ends at its gate, and B's first key-up is not sent
    let (a, b) = (EventSource::MidiDevice(3), EventSource::MidiDevice(4));
    let on = |at: i64, src: EventSource, id: u32, pitch: u8| (at, TimedEvent::note_on(0, src, 0, id, pitch, 0.8));
    let off = |at: i64, src: EventSource, id: u32, pitch: u8| (at, TimedEvent::note_off(0, src, 0, id, pitch));
    let on_ch = |at: i64, src: EventSource, id: u32, pitch: u8, ch: u8| (at, TimedEvent::note_on(0, src, ch, id, pitch, 0.8));
    let off_ch = |at: i64, src: EventSource, id: u32, pitch: u8, ch: u8| (at, TimedEvent::note_off(0, src, ch, id, pitch));
    let mut input: Vec<Abs> = (0..LEDGER_KEYS as u32).map(|k| on_ch(0, a, k + 1, (k % 128) as u8, (k / 128) as u8 + 1)).collect();
    input.push(on(10, b, 1, 60));
    input.extend((0..LEDGER_KEYS as u32).map(|k| off_ch(100, a, k + 1, (k % 128) as u8, (k / 128) as u8 + 1)));
    input.push(on(200, b, 2, 60));
    input.push(off(20_000, b, 2, 60));
    input.push(off(30_000, b, 1, 60));
    let mut arp = arp_with(ArpSettings { mode: Mode::Up, ..ArpSettings::default() }, SR);
    let out = render(&mut arp, &bpm120(), playing(), &input, &[param(1000, P_ON, 1.0)], 6 * STEP, 512);
    let mut inst = Instrument::default();
    out.iter().for_each(|(t, e)| inst.apply(*t, e));
    assert!(inst.sounding.is_empty(), "nothing left sounding: {:?}", inst.sounding);
    let b_ons: Vec<(i64, u32)> = out
        .iter()
        .filter_map(|(t, e)| match e.kind {
            EventKind::NoteOn { note_id, .. } if e.source == b => Some((*t, note_id)),
            _ => None,
        })
        .collect();
    assert_eq!(b_ons.first(), Some(&(200, 2)), "B's first C4 was never sent; its second was, while off");
    assert!(out.iter().any(|(t, e)| *t == 1000 && e.source == b && matches!(e.kind, EventKind::NoteOff { note_id: 2, .. })), "the switch ends it");
    assert!(!out.iter().any(|(t, e)| *t == 30_000 && e.source == b && matches!(e.kind, EventKind::NoteOff { note_id: 1, .. })), "B's first key-up is not sent");
}

#[test]
fn all_notes_off_ends_a_direct_note_with_its_own_release_once() {
    // review 6325258161 (1): off, C4 held, then its sender's CC 123 on its MIDI channel (pedal up),
    // then the key comes up: the note ends at the CC 123 with its own note-off (a hosted VST3
    // plugin takes no controller), and the key-up sends nothing more
    let input = vec![key(0, KB, 60), cc(1000, KB, 123, 0.0), key_up(5000, KB, 60)];
    let mut a = arp_with(ArpSettings::default(), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[], STEP, 512);
    let offs: Vec<i64> = out.iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { pitch: 60, .. })).map(|(t, _)| *t).collect();
    assert_eq!(offs, [1000], "one release, at the CC 123");
    let mut inst = Instrument::default();
    out.iter().for_each(|(t, e)| inst.apply(*t, e));
    assert!(inst.sounding.is_empty());
}

#[test]
fn a_written_step_is_released_by_the_stage_at_a_panic_a_cancellation_or_its_senders_cc_123() {
    // review 6355865288 (1): a written step is a key of the stage's (on or off): a panic of the
    // channel alone, the transport's cancellation or the transport's CC 123 on its MIDI channel
    // ends it with its own release there; the schedule's own note-off, at its end, reaches
    // nothing. A CC 123 on another MIDI channel leaves it sounding
    let written = rawdawg_types::events::WRITTEN_NOTE_ID | 3;
    let t = EventSource::Transport;
    for on in [false, true] {
        for (what, end, ends) in [
            ("panic", TimedEvent::new(0, KB, 0, EventKind::AllNotesOff { source: None }), true),
            ("cancellation", TimedEvent::new(0, t, 0, EventKind::AllNotesOff { source: Some(t) }), true),
            ("CC 123", TimedEvent::new(0, t, 1, EventKind::Control { cc: 123, value: 0.0 }), true),
            ("another channel's CC 123", TimedEvent::new(0, t, 2, EventKind::Control { cc: 123, value: 0.0 }), false),
        ] {
            let input = vec![(100, TimedEvent::note_on(0, t, 1, written, 64, 0.8)), (2000, end), (40_000, TimedEvent::note_off(0, t, 1, written, 64))];
            let mut a = arp_with(ArpSettings { on, ..ArpSettings::default() }, SR);
            let out = render(&mut a, &bpm120(), playing(), &input, &[], 50_000, 512);
            let offs: Vec<i64> = out.iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { note_id, .. } if note_id == written)).map(|(t, _)| *t).collect();
            assert_eq!(offs, [if ends { 2000 } else { 40_000 }], "on {on}, {what}: one release");
            assert!(out.iter().any(|(t, e)| *t == 100 && matches!(e.kind, EventKind::NoteOn { note_id, .. } if note_id == written)), "on {on}, {what}: the step played as it is");
            assert_eq!(a.keys_held(), 0, "on {on}, {what}: nothing left in the ledger");
        }
    }
}

#[test]
fn a_written_step_plays_through_a_switch_of_the_arpeggiator() {
    // a written step sounding when the arpeggiator is switched on (or off) plays on to its own
    // end: the arpeggiator takes no written step, so the switch gives it no release, and its
    // pitch is no key of the arpeggio (a key played live there is stepped from the switch on)
    let written = rawdawg_types::events::WRITTEN_NOTE_ID | 3;
    let t = EventSource::Transport;
    for on in [true, false] {
        let switched = if on { "on" } else { "off" };
        let input = vec![(100, TimedEvent::note_on(0, t, 0, written, 64, 0.8)), (40_000, TimedEvent::note_off(0, t, 0, written, 64))];
        let mut a = arp_with(ArpSettings { on: !on, ..ArpSettings::default() }, SR);
        let out = render(&mut a, &bpm120(), playing(), &input, &[param(2000, P_ON, if on { 1.0 } else { 0.0 })], 50_000, 512);
        let offs: Vec<i64> = out.iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. })).map(|(t, _)| *t).collect();
        assert_eq!(offs, [40_000], "switched {switched}: its one release, at its end");
        assert_eq!(out.iter().filter(|(_, e)| e.kind.is_note_on()).count(), 1, "switched {switched}: no step of it");
    }
    let input = vec![key(100, KB, 64), key_up(40_000, KB, 64)];
    let mut a = arp_with(ArpSettings::default(), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[param(2000, P_ON, 1.0)], 50_000, 512);
    assert!(out.iter().filter(|(_, e)| e.kind.is_note_on()).count() > 2, "a live key is stepped");
}

#[test]
fn a_refused_keys_release_never_reaches_the_instrument_however_late() {
    // reviews 6325258161 (3), 6325509934 (3): off, the ledger full and one more key refused; the
    // others come up, and the refused key's key-up comes in a later block, with nothing held:
    // it is dropped (no table remembers it: the stage drops every key-up of no key)
    let mut input: Vec<Abs> = (0..LEDGER_KEYS as u32).map(|k| (0, TimedEvent::note_on(0, KB, (k / 128) as u8 + 2, k + 1, (k % 128) as u8, 0.5))).collect();
    input.push((10, TimedEvent::note_on(0, KB, 1, 5000, 60, 0.8)));
    input.extend((0..LEDGER_KEYS as u32).map(|k| (100, TimedEvent::note_off(0, KB, (k / 128) as u8 + 2, k + 1, (k % 128) as u8))));
    let mut a = arp_with(ArpSettings::default(), SR);
    render(&mut a, &bpm120(), playing(), &input, &[], 1000, 512);
    assert_eq!(a.keys_held(), 0, "the refused key is not in the ledger");
    let out = render(&mut a, &bpm120(), playing(), &[(0, TimedEvent::note_off(0, KB, 1, 5000, 60))], &[], 1000, 512);
    assert!(out.iter().all(|(_, e)| !matches!(e.kind, EventKind::NoteOff { .. })), "its key-up is not sent");
}

#[test]
fn a_key_up_reaches_the_instrument_only_for_an_attack_it_got() {
    // review 6324898078 (2): an overflow while off (the extra key refused), every key up, the
    // switch to On, then 128 presses and 65 more from that source (taken; the table of taken
    // keys keeps 64, so the first extra one is forgotten), then that key comes up: its key-up is
    // not sent (the instrument never got its attack), nor any other
    let src = EventSource::MidiDevice(5);
    let on = |at: i64, ch: u8, id: u32, pitch: u8| (at, TimedEvent::note_on(0, src, ch, id, pitch, 0.8));
    let off = |at: i64, ch: u8, id: u32, pitch: u8| (at, TimedEvent::note_off(0, src, ch, id, pitch));
    let n = LEDGER_KEYS as u32;
    let mut input: Vec<Abs> = (0..=n).map(|k| on(0, (k / 128) as u8, k + 1, (k % 128) as u8)).collect();
    input.extend((0..=n).map(|k| off(100, (k / 128) as u8, k + 1, (k % 128) as u8)));
    // on from 1000; 128 + 65 presses over two MIDI channels
    input.extend((0..n + 65).map(|k| on(2000, (k / 128) as u8 + 2, 1000 + k, (k % 128) as u8)));
    let first_extra = n;
    input.push(off(3000, (first_extra / 128) as u8 + 2, 1000 + first_extra, (first_extra % 128) as u8));
    let mut arp = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut arp, &bpm120(), playing(), &input, &[param(50, P_ON, 0.0), param(1000, P_ON, 1.0)], 2 * STEP, 512);
    assert!(
        !out.iter().any(|(t, e)| *t == 3000 && e.source == src && matches!(e.kind, EventKind::NoteOff { note_id, .. } if note_id == 1000 + first_extra)),
        "the forgotten taken key's key-up is not sent"
    );
    let mut inst = Instrument::default();
    out.iter().for_each(|(t, e)| inst.apply(*t, e));
}

// ---- A14 (unit): plan swaps ----

#[test]
fn a_plan_swap_carries_the_arpeggio_on() {
    let input: Vec<Abs> = CEG.iter().map(|&(t, p)| key(t, KB, p)).collect();
    let base = ArpSettings { octaves: 2, ..on_with(Mode::Up) };
    let plain = render(&mut arp_with(base, SR), &bpm120(), playing(), &input, &[], 12 * STEP, 1000);
    let mut swap_once = |at: i64, a: &Arp| (at == 20_000).then(|| a.settings());
    let swapped = render_with(&mut arp_with(base, SR), &bpm120(), SR, playing(), &input, &[], 12 * STEP, &mut || 1000, &mut swap_once);
    assert_eq!(swapped, plain, "nothing changes across a swap with the same settings");

    // a swap that changes the rate is a rate change at the swap's frame
    let eighths = ArpSettings { rate: Rate::Eighth, ..base };
    let by_param = render(&mut arp_with(base, SR), &bpm120(), playing(), &input, &[param(20_000, P_RATE, norm(P_RATE, |s| s.rate = Rate::Eighth))], 12 * STEP, 1000);
    let mut swap_rate = |at: i64, _: &Arp| (at == 20_000).then_some(eighths);
    let by_swap = render_with(&mut arp_with(base, SR), &bpm120(), SR, playing(), &input, &[], 12 * STEP, &mut || 1000, &mut swap_rate);
    assert_eq!(by_swap, by_param);
}

// ---- settings and parameters ----

#[test]
fn settings_round_trip_and_invalid_states_are_refused() {
    let s = ArpSettings { on: true, mode: Mode::AsPlayed, rate: Rate::SixteenthTriplet, octaves: 3, gate: 0.25, latch: true };
    let json = serde_json::to_value(s).unwrap();
    assert_eq!(json, serde_json::json!({"on": true, "mode": "as_played", "rate": "1/16T", "octaves": 3, "gate": 0.25, "latch": true}));
    assert_eq!(parse_settings(json.to_string().as_bytes()).unwrap(), s);
    assert_eq!(parse_settings(b"{}").unwrap(), ArpSettings::default());
    for bad in [r#"{"octaves": 0}"#, r#"{"octaves": 5}"#, r#"{"gate": 0.01}"#, r#"{"gate": 1.5}"#, r#"{"mode": "sideways"}"#, r#"{"rate": "1/3"}"#, r#"{"on": 1}"#] {
        assert!(parse_settings(bad.as_bytes()).is_err(), "{bad}");
    }
    let mut a = Arp::new(ArpSettings::default());
    assert!(a.load_state(br#"{"octaves": 9}"#).is_err());
    assert_eq!(a.settings(), ArpSettings::default(), "a refused state leaves the settings alone");
    a.load_state(&serde_json::to_vec(&s).unwrap()).unwrap();
    assert_eq!(a.save_state(), serde_json::to_vec(&s).unwrap());
}

#[test]
fn parameters_map_onto_the_settings_and_read_as_musicians_say_them() {
    assert!(DESCRIPTORS.iter().all(|d| d.is_well_formed()));
    assert_eq!(DESCRIPTORS.iter().map(|d| d.id.0).collect::<Vec<_>>(), [0, 1, 2, 3, 4, 5]);
    assert_eq!(DESCRIPTORS.iter().map(|d| d.key).collect::<Vec<_>>(), ["arp.on", "arp.mode", "arp.rate", "arp.octaves", "arp.gate", "arp.latch"]);
    let d = ArpSettings::default();
    for desc in &DESCRIPTORS {
        let mut s = ArpSettings::default();
        s.set_normalized(desc.id.0, desc.default_normalized);
        assert_eq!(s, d, "{} default", desc.key);
    }
    assert_eq!(DESCRIPTORS[P_RATE as usize].format(d.normalized(P_RATE).unwrap()), "1/16");
    assert_eq!(DESCRIPTORS[P_MODE as usize].format(d.normalized(P_MODE).unwrap()), "Up");
    assert_eq!(DESCRIPTORS[P_OCTAVES as usize].format(d.normalized(P_OCTAVES).unwrap()), "1");
    assert_eq!(DESCRIPTORS[P_GATE as usize].format(d.normalized(P_GATE).unwrap()), "50 %");
    // every step of every discrete parameter round-trips
    for (i, rate) in Rate::ALL.iter().enumerate() {
        let mut s = ArpSettings::default();
        assert!(s.set_normalized(P_RATE, i as f32 / 13.0));
        assert_eq!(s.rate, *rate);
        assert_eq!(s.normalized(P_RATE), Some(i as f32 / 13.0));
    }
    for (i, mode) in Mode::ALL.iter().enumerate() {
        let mut s = ArpSettings::default();
        s.set_normalized(P_MODE, i as f32 / 6.0);
        assert_eq!(s.mode, *mode);
    }
    // out-of-range values from automation or a host end at the ends, never beyond
    let mut s = ArpSettings::default();
    s.set_normalized(P_OCTAVES, 7.0);
    assert_eq!(s.octaves, 4);
    s.set_normalized(P_GATE, -3.0);
    assert_eq!(s.gate, MIN_GATE);
    assert_eq!(Rate::ALL.map(Rate::ticks), [3840, 1920, 1440, 1280, 960, 720, 640, 480, 360, 320, 240, 160, 120, 80]);
}

// ---- A21 (unit): the arpeggio written out ----

#[test]
fn arpeggiate_writes_the_steps_and_a_latched_chord_plays_to_the_patterns_end() {
    let chord: Vec<WrittenNote> = [60u8, 64, 67].iter().map(|&pitch| WrittenNote { tick: 0, duration: 240, pitch, velocity: 0.8, channel: 0 }).collect();
    // held for one step: one note
    let w = arpeggiate(&chord, on_with(Mode::Up), &bpm120(), SR, 3840);
    assert_eq!(w, [WrittenNote { tick: 0, duration: 120, pitch: 60, velocity: 0.8, channel: 0 }]);
    // latched: every sixteenth to the pattern's end, and no further
    let w = arpeggiate(&chord, ArpSettings { latch: true, ..on_with(Mode::Up) }, &bpm120(), SR, 3840);
    let got: Vec<(i64, i64, u8)> = w.iter().map(|n| (n.tick, n.duration, n.pitch)).collect();
    assert_eq!(got, (0..16).map(|k| (k * 240, 120, [60u8, 64, 67][k as usize % 3])).collect::<Vec<_>>());
    // a note longer than what is left of the pattern ends at its end
    let w = arpeggiate(&chord, ArpSettings { latch: true, gate: 1.0, rate: Rate::Whole, ..on_with(Mode::Up) }, &bpm120(), SR, 3000);
    assert_eq!(w.iter().map(|n| (n.tick, n.duration)).collect::<Vec<_>>(), [(0, 3000)]);
    // at 97 BPM the steps are the tempo map's frames, written back as their ticks
    let tempo = tempo_map(&[(0, 618_557)]);
    let w = arpeggiate(&chord, ArpSettings { latch: true, rate: Rate::SixteenthTriplet, ..on_with(Mode::Up) }, &tempo, SR, 3840);
    assert_eq!(w.iter().map(|n| n.tick).collect::<Vec<_>>(), (0..24).map(|k| k * 160).collect::<Vec<_>>());
    assert!(w.iter().all(|n| (79..=81).contains(&n.duration)), "half a step, to the nearest tick");
}

// ---- review finding: keys taken while on stay taken after switching off ----

#[test]
fn keys_taken_while_on_never_reach_the_instrument_after_switching_off() {
    let off = |at: i64| param(at, P_ON, 0.0);
    let check = |what: &str, input: Vec<Abs>, params: Vec<Abs>| {
        let mut a = arp_with(on_with(Mode::Up), SR);
        let out = render(&mut a, &bpm120(), playing(), &input, &params, 3 * STEP, 256);
        let mut model = Instrument::default();
        for (t, e) in &out {
            model.apply(*t, e);
        }
        assert!(model.sounding.is_empty(), "{what}: nothing left sounding");
        let late: Vec<&Abs> = out.iter().filter(|(t, e)| *t >= 9000 && matches!(e.kind, EventKind::NoteOff { .. })).collect();
        assert!(late.is_empty(), "{what}: the key-ups after the switch pass nothing: {late:?}");
    };
    // the 33rd distinct key is not played: its key-up after Off is not passed either
    let mut input: Vec<Abs> = (0..33).map(|k| key(0, KB, 40 + k)).collect();
    input.extend((0..33).map(|k| key_up(9000, KB, 40 + k)));
    check("a key beyond 32", input, vec![off(8000)]);
    // a key whose press a panic cleared, released after Off
    check("after a panic", vec![key(0, KB, 60), ev(4000, EventSource::Transport, EventKind::AllNotesOff { source: None }), key_up(9000, KB, 60)], vec![off(8000)]);
    // a key CC 123 released while it was still down
    check("after CC 123", vec![key(0, DEV, 60), cc(4000, DEV, 123, 0.0), key_up(9000, DEV, 60)], vec![off(8000)]);
    // a cancelled device's key, its note-off coming after Off
    check(
        "after a cancellation",
        vec![key(0, DEV, 60), key(0, KB, 64), ev(4000, DEV, EventKind::AllNotesOff { source: Some(DEV) }), key_up(9000, DEV, 60), key_up(9100, KB, 64)],
        vec![off(8000)],
    );
    // the same key pressed again after Off (its key-up after the panic never came) is the
    // instrument's again: its note-off passes, nothing is left sounding
    let input = vec![key(0, KB, 60), ev(4000, EventSource::Transport, EventKind::AllNotesOff { source: None }), key(9500, KB, 60), key_up(11_000, KB, 60)];
    let mut a = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[off(8000)], 3 * STEP, 256);
    assert_eq!(out.iter().filter(|(t, e)| *t >= 9500 && (e.kind.is_note_on() || matches!(e.kind, EventKind::NoteOff { .. }))).count(), 2, "pressed after Off: on and off pass");
    // the same again with the stage full (128 other keys held after Off): the key is not tracked
    // this time, and its key-up must still reach the instrument
    let mut input = vec![key(0, KB, 60), ev(4000, EventSource::Transport, EventKind::AllNotesOff { source: None })];
    input.extend((0..128u8).map(|k| (9000, TimedEvent::note_on(0, DEV, 1, 1000 + u32::from(k), k, 0.5))));
    input.extend([key(9500, KB, 60), key_up(11_000, KB, 60)]);
    input.extend((0..128u8).map(|k| (12_000, TimedEvent::note_off(0, DEV, 1, 1000 + u32::from(k), k))));
    let mut a = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[off(8000)], 3 * STEP, 256);
    let mut model = Instrument::default();
    for (t, e) in &out {
        model.apply(*t, e);
    }
    assert!(model.sounding.is_empty(), "the untracked key's note ended: {:?}", model.sounding);
}

#[test]
fn stopped_at_a_full_gate_each_note_ends_on_the_next_steps_frame() {
    // 97 BPM: a sixteenth is 7422.68… frames, so a note-off rounded on its own would miss the
    // next step by a frame
    let tempo = tempo_map(&[(0, 618_557)]);
    let mut a = arp_with(ArpSettings { gate: 1.0, ..on_with(Mode::Up) }, SR);
    let out = render(&mut a, &tempo, Transport::Stopped { position: 0 }, &CEG.map(|(t, p)| key(t + 100, KB, p)), &[], 20 * 7423, 512);
    let (on, off) = (ons(&out), offs(&out));
    assert!(on.len() > 15);
    for k in 0..on.len() - 1 {
        assert_eq!(off[k].0, on[k + 1].0, "step {k}: the note ends where the next starts");
    }
}

// ---- review 6315721402 ----

/// The instrument's sustain pedal per MIDI channel after `out`, applied in order (the last
/// write of a frame wins, as in an instrument).
fn instrument_pedals(out: &[Abs]) -> [bool; 16] {
    let mut down = [false; 16];
    for (_, e) in out {
        match e.kind {
            EventKind::Control { cc: 64, value } => down[usize::from(e.channel & 15)] = value >= 0.5,
            EventKind::Control { cc: 121, .. } => down[usize::from(e.channel & 15)] = false,
            EventKind::AllNotesOff { source: None } | EventKind::Reset => down = [false; 16],
            _ => {}
        }
    }
    down
}

#[test]
fn switching_on_and_off_hundreds_of_times_a_block_fits_and_ends_every_note() {
    // every MIDI channel's pedal down, a key held, then 900 alternating On/Off changes: in one
    // frame, and at frames of their own
    let mut input: Vec<Abs> = (0..16u8).map(|ch| (0, TimedEvent::new(0, DEV, ch, EventKind::Control { cc: 64, value: 1.0 }))).collect();
    input.push(key(0, KB, 60));
    for spread in [false, true] {
        let params: Vec<Abs> = (0..900).map(|k| param(if spread { 100 + k } else { 100 }, P_ON, if k % 2 == 0 { 1.0 } else { 0.0 })).collect();
        let mut a = arp_with(ArpSettings::default(), SR);
        let out = render(&mut a, &bpm120(), playing(), &input, &params, 2048, 2048);
        assert!(out.len() <= Arp::delivery_bound(DEFAULT_INPUT_CAPACITY, 8192, SR.as_f64()), "spread {spread}: {} events", out.len());
        // in one frame only the result counts: nothing refused; at frames of their own the pedal
        // presses and new notes past the room are refused (counted), never a release
        if spread {
            assert!(a.overflows() > 0, "spread: the refusals are counted");
        } else {
            assert_eq!(a.overflows(), 0, "one frame: nothing refused");
            assert_eq!(out.iter().filter(|(t, e)| *t == 100 && matches!(e.kind, EventKind::Control { cc: 64, .. })).count(), 0, "one frame: no pedal write, it ends where it was");
        }
        assert!(!a.settings().on, "ends Off, the last change");
        let mut model = Instrument::default();
        for (t, e) in &out {
            model.apply(*t, e);
        }
        // the next block: the key comes up; every note has ended, every pedal is where the player has it
        let mut next = a;
        let tail = render(&mut next, &bpm120(), playing(), &[key_up(0, KB, 60)], &[], 64, 64);
        for (t, e) in &tail {
            model.apply(*t + 2048, e);
        }
        assert!(model.sounding.is_empty(), "spread {spread}: {:?}", model.sounding);
        let all: Vec<Abs> = input.iter().map(|(_, e)| (0, *e)).filter(|(_, e)| matches!(e.kind, EventKind::Control { .. })).chain(out).chain(tail).collect();
        assert_eq!(instrument_pedals(&all), [true; 16], "spread {spread}: the instrument's pedals follow the player's again");
    }
}

#[test]
fn switching_off_with_a_pedal_event_in_the_same_frame_leaves_the_pedal_as_the_player_has_it() {
    // a device holds the pedal while the arpeggiator plays; at the Off frame another lifts it (or
    // presses it), from a source that sorts before or after the holder
    for (holder, other) in [(EventSource::MidiDevice(1), EventSource::MidiDevice(0)), (EventSource::MidiDevice(0), EventSource::MidiDevice(1))] {
        for (value, down) in [(0.0, false), (1.0, true)] {
            let input = vec![
                (0, TimedEvent::new(0, holder, 0, EventKind::Control { cc: 64, value: 1.0 })),
                key(0, KB, 60),
                (3000, TimedEvent::new(0, other, 0, EventKind::Control { cc: 64, value })),
            ];
            let mut a = arp_with(on_with(Mode::Up), SR);
            let out = render(&mut a, &bpm120(), playing(), &input, &[param(3000, P_ON, 0.0)], STEP, 512);
            assert_eq!(instrument_pedals(&out)[0], down, "{holder:?} holds, {other:?} sends {value} at Off: {out:?}");
        }
    }
}

#[test]
fn keys_passed_on_and_switched_over_again_and_again_never_exceed_what_an_instrument_takes() {
    // 31 times in one block: 128 keys pressed while off (passed on), On (their notes end), CC 123
    // (their presses go), Off. Each round sends the instrument two events for each key: without
    // the wait for room, the block would hold twice its input
    let (mut input, mut params) = (Vec::new(), Vec::new());
    for round in 0..31u32 {
        let base = i64::from(round) * 4;
        input.extend((0..128u8).map(|k| (base, TimedEvent::note_on(0, KB, 0, round * 128 + u32::from(k) + 1, k, 0.5))));
        params.push(param(base + 1, P_ON, 1.0));
        input.push(cc(base + 2, KB, 123, 0.0));
        params.push(param(base + 3, P_ON, 0.0));
    }
    let mut a = arp_with(ArpSettings::default(), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &params, 2048, 2048);
    assert!(out.len() <= Arp::delivery_bound(DEFAULT_INPUT_CAPACITY, 8192, SR.as_f64()), "{} events", out.len());
    assert!(a.overflows() > 0, "a switch that did not fit waited, counted");
    let mut model = Instrument::default();
    for (t, e) in &out {
        model.apply(*t, e);
    }
    let mut next = a;
    let tail = render(&mut next, &bpm120(), playing(), &[], &[], 2048, 2048);
    for (t, e) in &tail {
        model.apply(*t + 2048, e);
    }
    assert!(!next.settings().on, "the last change, Off, applied");
    assert!(model.sounding.is_empty(), "{} notes left sounding", model.sounding.len());
}

#[test]
fn the_pedal_handed_back_at_off_in_a_full_block_is_down_before_the_next_key_comes_up() {
    // (6) the player's pedal down while the arpeggiator plays; Off arrives in a block whose input
    // fills the channel's stage; the next block, a key comes up at its first frame
    let mut a = arp_with(on_with(Mode::Up), SR);
    let tempo = bpm120();
    let warm = [TimedEvent::new(0, DEV, 0, EventKind::Control { cc: 64, value: 1.0 }), TimedEvent::note_on(0, KB, 0, 1, 60, 0.8)];
    let _ = a.run(&warm, &[], &StepClock::playing(256, 0, &tempo, SR)).to_vec();
    let full: Vec<TimedEvent> = (0..DEFAULT_INPUT_CAPACITY as u32).map(|i| TimedEvent::new(i % 256, DEV, 1, EventKind::PitchBend { value: 0.1 })).collect();
    let off = [TimedEvent::new(0, EventSource::Transport, 0, EventKind::Param { id: ParamId(P_ON), value: 0.0 })];
    let block = a.run(&full, &off, &StepClock::playing(256, 256, &tempo, SR)).to_vec();
    let pressed = block.iter().any(|e| e.channel == 0 && matches!(e.kind, EventKind::Control { cc: 64, value } if value >= 0.5));
    assert!(pressed, "the pedal goes back down in the block of the Off, room or not");
    assert!(block.len() <= Arp::delivery_bound(DEFAULT_INPUT_CAPACITY, 8192, SR.as_f64()));
}

#[test]
fn the_delivery_bound_is_what_hosts_and_plugins_take() {
    // the plan's output budget, for the default event stage and the largest block: at the lowest
    // supported sample rate (the most grid steps a block) it is the shared constant the hosting
    // adapters and the exported plugins take, and no supported rate needs more
    let at = |rate: u32| Arp::delivery_bound(DEFAULT_INPUT_CAPACITY, 8192, f64::from(rate));
    assert_eq!(at(44_100), rawdawg_types::limits::MAX_BLOCK_EVENTS);
    for rate in rawdawg_types::units::SampleRate::SUPPORTED {
        assert!(at(rate) <= rawdawg_types::limits::MAX_BLOCK_EVENTS, "{rate} Hz");
    }
}

// ---- the channel note stage: properties (owner decision 2026-12-14, N1–N6) ----

/// A well-formed random performance for the release ledger: keys from five sources on four
/// MIDI channels over a narrow range of pitches (so pitches repeat across sources and channels),
/// now and then a burst of hundreds of keys at once (past the ledger's 512), notes Arpeggiate
/// wrote out, the sustain pedal, CC 120/121/123, pitch bend, cancellations, panics, and
/// switches of the arpeggiator (at least `switch_gap` frames apart) and its other settings; then
/// every key comes up, the pedals lift and Latch goes off.
fn ledger_performance(seed: u64, total: i64, switch_gap: i64) -> (Vec<Abs>, Vec<Abs>) {
    let mut f = Fuzz { rng: seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1 };
    let sources = [KB, DEV, EventSource::MidiDevice(2), EventSource::Transport, EventSource::Mouse];
    let mut held: BTreeMap<(EventSource, u8, u8), u32> = BTreeMap::new();
    // written notes sounding: MIDI channel, pitch, id, when the schedule releases them (at a panic
    // of every channel or the transport's cancellation at the latest, as the engine does)
    let mut written: Vec<(u8, u8, u32, i64)> = Vec::new();
    let mut next_id = 1u32;
    let (mut input, mut params) = (Vec::new(), Vec::new());
    let mut t = 0i64;
    let mut last_switch = i64::MIN / 2;
    let end = total - 4 * 48_000;
    let press = |input: &mut Vec<Abs>, held: &mut BTreeMap<(EventSource, u8, u8), u32>, next_id: &mut u32, t: i64, src: EventSource, ch: u8, pitch: u8| {
        if let std::collections::btree_map::Entry::Vacant(v) = held.entry((src, ch, pitch)) {
            v.insert(*next_id);
            input.push((t, TimedEvent::new(0, src, ch, EventKind::NoteOn { note_id: *next_id, pitch, velocity: 0.5 })));
            *next_id += 1;
        }
    };
    loop {
        t += f.below(3000) as i64;
        if t >= end {
            break;
        }
        let src = sources[f.below(5) as usize];
        let ch = f.below(4) as u8;
        let at = |kind: EventKind| (t, TimedEvent::new(0, src, ch, kind));
        match f.below(200) {
            // a burst: hundreds of keys at once, past the ledger now and then
            0..=2 => {
                for _ in 0..200 + f.below(500) {
                    let (s, c, p) = (sources[f.below(5) as usize], f.below(16) as u8, 20 + f.below(100) as u8);
                    press(&mut input, &mut held, &mut next_id, t, s, c, p);
                }
            }
            3..=79 => {
                let pitch = 48 + f.below(12) as u8;
                press(&mut input, &mut held, &mut next_id, t, src, ch, pitch);
            }
            80..=139 => {
                let mine: Vec<(EventSource, u8, u8)> = held.keys().filter(|k| k.0 == src).copied().collect();
                if !mine.is_empty() {
                    let k = mine[f.below(mine.len() as u64) as usize];
                    let id = held.remove(&k).unwrap();
                    input.push((t, TimedEvent::new(0, k.0, k.1, EventKind::NoteOff { note_id: id, pitch: k.2 })));
                }
            }
            140..=147 => input.push(at(EventKind::Control { cc: 64, value: if f.below(2) == 0 { 1.0 } else { 0.0 } })),
            148..=149 => {
                input.push(at(EventKind::Control { cc: [120, 123][f.below(2) as usize], value: 0.0 }));
                held.retain(|k, _| !(k.0 == src && k.1 == ch));
            }
            150 => input.push(at(EventKind::Control { cc: 121, value: 0.0 })),
            151 => input.push(at(EventKind::PitchBend { value: 0.25 })),
            152 => {
                input.push(at(EventKind::AllNotesOff { source: Some(src) }));
                held.retain(|k, _| k.0 != src);
                if src == EventSource::Transport {
                    written.iter_mut().for_each(|w| w.3 = w.3.min(t));
                }
            }
            153 if f.below(4) == 0 => {
                input.push(at(EventKind::AllNotesOff { source: None }));
                held.clear();
                // a panic of every channel: the schedule releases its notes there too; a panic
                // of this channel alone: the schedule's releases come at the notes' ends, and
                // the stage must end the written notes itself (review 6355865288)
                if f.below(2) == 0 {
                    written.iter_mut().for_each(|w| w.3 = w.3.min(t));
                }
            }
            // a note Arpeggiate wrote out: the schedule sends its release, also at a panic
            154..=159 => {
                let id = rawdawg_types::events::WRITTEN_NOTE_ID | next_id;
                next_id += 1;
                let pitch = 48 + f.below(12) as u8;
                input.push((t, TimedEvent::new(0, EventSource::Transport, ch, EventKind::NoteOn { note_id: id, pitch, velocity: 0.5 })));
                written.push((ch, pitch, id, (t + 1 + f.below(20_000) as i64).min(end)));
            }
            160..=169 if t - last_switch >= switch_gap => {
                last_switch = t;
                params.push(param(t, P_ON, f.below(2) as f32));
            }
            _ => {
                let id = [P_MODE, P_RATE, P_OCTAVES, P_GATE, P_LATCH][f.below(5) as usize];
                params.push(param(t, id, f.below(1001) as f32 / 1000.0));
            }
        }
    }
    for ((src, ch, pitch), id) in held {
        input.push((end, TimedEvent::new(0, src, ch, EventKind::NoteOff { note_id: id, pitch })));
    }
    for src in sources {
        for ch in 0..16 {
            input.push((end + 1, TimedEvent::new(0, src, ch, EventKind::Control { cc: 64, value: 0.0 })));
        }
    }
    params.push(param(end + 2, P_LATCH, 0.0));
    for (ch, pitch, id, off) in written {
        input.push((off, TimedEvent::new(0, EventSource::Transport, ch, EventKind::NoteOff { note_id: id, pitch })));
    }
    (input, params)
}

#[test]
fn the_ledger_keeps_every_release_under_any_performance_partition_and_migration() {
    // N1–N4, N6: whatever the performance (overflowing bursts, repeated pitches, controllers,
    // sustain, cancellations, panics, switches), however the blocks are cut, and with plan swaps
    // that create, edit and remove the arpeggiator: no note-off the instrument did not get an
    // attack for, no id reused while sounding, every block within the delivery bound
    // (`render_with`), and nothing left sounding once every key is up
    let tempo = tempo_map(&[(0, 500_000), (9600, 300_000)]);
    let total = 20 * 48_000;
    let mut refused = 0;
    for seed in 1..=40u64 {
        let (input, params) = ledger_performance(seed, total, 1);
        let transport = match seed % 3 {
            0 => Transport::Stopped { position: 0 },
            1 => Transport::Playing { start: 0, looped: None },
            _ => Transport::Playing { start: 1000, looped: Some((0, 96_000 + 777)) },
        };
        let mut f = Fuzz { rng: seed | 1 };
        let mut sizes = move || 1 + f.below(8192) as u32;
        let mut g = Fuzz { rng: (seed << 8) | 1 };
        // plan swaps now and then: the arpeggiator created (on), edited, or removed (default: off)
        let mut swap = move |_at: i64, a: &Arp| {
            (g.below(15) == 0).then(|| match g.below(3) {
                0 => ArpSettings { on: true, mode: Mode::ALL[g.below(7) as usize], ..a.settings() },
                1 => ArpSettings { rate: Rate::ALL[g.below(14) as usize], ..a.settings() },
                _ => ArpSettings::default(),
            })
        };
        let mut a = arp_with(ArpSettings { on: seed % 2 == 0, ..ArpSettings::default() }, SR);
        let out = render_with(&mut a, &tempo, SR, transport, &input, &params, total, &mut sizes, &mut swap);
        let mut inst = Instrument::default();
        for (at, e) in &out {
            inst.apply(*at, e);
        }
        assert!(inst.sounding.is_empty(), "seed {seed}: notes left sounding {:?}", inst.sounding);
        refused += a.dropped_keys();
    }
    assert!(refused > 0, "the bursts overflowed the ledger");
}

#[test]
fn the_stage_sends_the_same_for_any_block_partition() {
    // N5: within the envelope (switches at least 700 frames apart: at most 12 in a block of 8192),
    // two random cuttings of the same performance give the same events at the same frames
    let tempo = tempo_map(&[(0, 500_000), (9600, 300_000)]);
    let total = 12 * 48_000;
    for seed in 1..=30u64 {
        let (input, params) = ledger_performance(seed + 1000, total, 700);
        let transport = if seed % 2 == 0 { Transport::Playing { start: 0, looped: Some((0, 96_000 + 777)) } } else { Transport::Stopped { position: 0 } };
        let cut = |limit: u64, salt: u64| {
            let mut f = Fuzz { rng: (seed * 7919 + salt) | 1 };
            let mut sizes = move || 1 + f.below(limit) as u32;
            let mut a = arp_with(ArpSettings::default(), SR);
            let out = render_with(&mut a, &tempo, SR, transport, &input, &params, total, &mut sizes, &mut |_, _| None);
            (out, a.overflows())
        };
        let (large, o1) = cut(8192, 1);
        let (small, o2) = cut(300, 2);
        assert_eq!((o1, o2), (0, 0), "seed {seed}: nothing put off within the envelope");
        assert!(large == small, "seed {seed}: the same events whatever the blocks ({} and {} events)", large.len(), small.len());
    }
}

#[test]
fn rate_automation_plays_the_same_steps_in_any_block_partition() {
    // review 6337249090 (2): at 44.1 kHz and 400 BPM a key held from tick 0 at 1/32T, with the
    // Rate briefly at 1/32 around ticks 120, 360, 600, 840 and 1080 (back to 1/32T 20 ticks
    // after each): each change re-aligns the grid and can add a step, ten changes in one block of
    // 8192 frames. The bound has a step for each, so blocks of 8192 frames play what blocks of 64
    // do, none dropped
    let rate = SampleRate(44_100);
    let tempo = tempo_map(&[(0, 150_000)]);
    let frame = |tick: i64| tempo.tick_to_frame(Tick(tick), rate);
    let input = vec![(0, TimedEvent::note_on(0, KB, 0, 1, 60, 0.8)), (frame(1500), TimedEvent::note_off(0, KB, 0, 1, 60))];
    let (fast, slow) = (norm(P_RATE, |s| s.rate = Rate::ThirtySecond), norm(P_RATE, |s| s.rate = Rate::ThirtySecondTriplet));
    let params: Vec<Abs> = [120, 360, 600, 840, 1080].iter().flat_map(|&t| [param(frame(t), P_RATE, fast), param(frame(t + 20), P_RATE, slow)]).collect();
    let settings = ArpSettings { rate: Rate::ThirtySecondTriplet, ..on_with(Mode::Up) };
    let cut = |size: u32| {
        let mut a = arp_with(settings, rate);
        let out = render_with(&mut a, &tempo, rate, playing(), &input, &params, frame(1600), &mut || size, &mut |_, _| None);
        (ons(&out), a.dropped_steps(), a.overflows())
    };
    let (large, dropped, put_off) = cut(8192);
    assert_eq!((dropped, put_off), (0, 0), "no step dropped, no change put off");
    assert!(large.len() >= 19, "the grid's steps and the extra ones: {}", large.len());
    assert_eq!(cut(64).0, large, "blocks of 64 frames play what blocks of 8192 do");
}

#[test]
fn a_cancellation_lifts_the_pedal_before_a_press_at_the_same_frame() {
    // review 6346498604 (1): off, device 2 holds the pedal on MIDI channel 1; at one frame it is
    // cancelled and device 1 (a lower source) presses the pedal: the lift the cancellation owes
    // reaches the instrument first and the press last, whatever their sources
    let (d1, d2) = (EventSource::MidiDevice(1), EventSource::MidiDevice(2));
    let pedal = |at: i64, src: EventSource, v: f32| (at, TimedEvent::new(0, src, 1, EventKind::Control { cc: 64, value: v }));
    let input = vec![pedal(0, d2, 1.0), (1000, TimedEvent::new(0, d2, 0, EventKind::AllNotesOff { source: Some(d2) })), pedal(1000, d1, 1.0)];
    let mut a = arp_with(ArpSettings::default(), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, &[], 2000, 512);
    let at_1000: Vec<(EventSource, f32)> = out
        .iter()
        .filter_map(|(t, e)| match e.kind {
            EventKind::Control { cc: 64, value } if *t == 1000 && e.channel == 1 => Some((e.source, value)),
            _ => None,
        })
        .collect();
    assert_eq!(at_1000, [(d2, 0.0), (d1, 1.0)], "the lift, then the press");
}

// ---- a sender's All Notes Off: one release, at the instrument that takes it ----

/// The native synth, a mono patch, fed `events` (absolute frames) in blocks of 256.
fn mono_synth(events: &[Abs], total: i64) -> Vec<f32> {
    use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, TransportView};
    use rawdawg_dsp::{AudioBlock, BusLayout};
    use rawdawg_synthesizer::{Layer, Patch, Synth, VoiceMode};
    const B: i64 = 256;
    let patch = Patch { voice_mode: VoiceMode::MonoRetrigger, layers: vec![Layer::basic(rawdawg_dsp::oscillator::BasicWave::Sine)], ..Patch::default() };
    let mut synth = Synth::new(patch);
    synth.prepare(&PrepareSpec::new(SR.as_f64(), B as usize, BusLayout::Stereo)).unwrap();
    let transport = TransportView::stopped(SR.as_f64());
    let (mut l, mut r) = (vec![0.0f32; B as usize], vec![0.0f32; B as usize]);
    let mut out = Vec::new();
    let mut sorted = events.to_vec();
    sorted.sort_by_key(|(t, _)| *t);
    for start in (0..total).step_by(B as usize) {
        let block: Vec<TimedEvent> = sorted.iter().filter(|(t, _)| (start..start + B).contains(t)).map(|(t, e)| TimedEvent { frame: (t - start) as u32, ..*e }).collect();
        l.fill(0.0);
        r.fill(0.0);
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        synth.process(&mut ProcessContext { audio: AudioBlock::output_only(B as usize, &mut outs), events: &block, transport: &transport });
        out.extend_from_slice(&l);
    }
    out
}

#[test]
fn a_senders_all_notes_off_is_one_release_where_the_instrument_takes_it_and_each_key_oldest_first_elsewhere() {
    // review 6359260330 (1): the arpeggiator off, a mono patch, C4 then E4 held by one sender
    // (with the pedal down, and without), then its CC 123 while both are down. The native synth
    // takes CC 123 as their release together: with the pedal it holds E4, the note sounding (one
    // note-off after another, E4's first, would hand the voice to C4 and hold that); without it
    // E4 ends. The stage passes CC 123 to such an instrument and sends no note-off of its own for
    // those keys; to another (a hosted plugin) it sends each its note-off, oldest press first,
    // which leaves a mono instrument where the group's release does
    const T: i64 = 48_000;
    for pedal in [true, false] {
        let mut input = vec![key(1000, KB, 60), key(4000, KB, 64), cc(12_000, KB, 123, 0.0), key_up(20_000, KB, 60), key_up(20_000, KB, 64)];
        if pedal {
            input.extend([cc(0, KB, 64, 1.0), cc(36_000, KB, 64, 0.0)]);
        }
        let direct = mono_synth(&input, T);
        if pedal {
            assert!(direct[24_000..30_000].iter().any(|s| s.abs() > 0.05), "the pedal holds the note after the CC 123");
        }
        for takes in [true, false] {
            let what = format!("pedal {pedal}, instrument takes CC 123 {takes}");
            let mut a = arp_with(ArpSettings::default(), SR);
            a.set_sender_all_notes_off(takes);
            let out = render(&mut a, &bpm120(), playing(), &input, &[], T, 512);
            let at_cc: Vec<EventKind> = out.iter().filter(|(t, _)| *t == 12_000).map(|(_, e)| e.kind).collect();
            if takes {
                assert!(matches!(at_cc.as_slice(), [EventKind::Control { cc: 123, .. }]), "{what}: the CC 123 alone: {at_cc:?}");
            } else {
                assert!(
                    matches!(at_cc.as_slice(), [EventKind::NoteOff { pitch: 60, .. }, EventKind::NoteOff { pitch: 64, .. }]),
                    "{what}: C4's note-off, then E4's, no CC 123: {at_cc:?}"
                );
            }
            assert!(!out.iter().any(|(t, e)| *t > 12_000 && matches!(e.kind, EventKind::NoteOff { .. })), "{what}: the key-ups after it reach nothing");
            let got = mono_synth(&out, T);
            let d = got.iter().zip(&direct).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
            assert!(d < 1e-6, "{what}: the synth sounds as when it gets the CC 123 itself (max diff {d})");
        }
    }
}
