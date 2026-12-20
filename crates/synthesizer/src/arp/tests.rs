//! The arpeggiator alone (SYN-11, T-ARP): fed events and transport segments by hand, checked
//! against the tempo map's rational oracle and a model of the synth's voices that refuses stuck
//! and stray notes. Through the synth: `crates/synthesizer/tests/arpeggiator.rs`.

use super::*;
use rawdawg_dsp::processor::{TransportSegment, TransportView};
use rawdawg_transport::{TempoEntry, TempoMap};
use rawdawg_types::ParamId;
use rawdawg_types::events::sort_events;
use rawdawg_types::units::{SampleRate, Tick, UsPerQuarter};
use std::collections::{BTreeMap, BTreeSet};

const SR: SampleRate = SampleRate(48_000);
const KB: EventSource = EventSource::TypingKeyboard;
const DEV: EventSource = EventSource::MidiDevice(1);
/// What the harness marks the arpeggiator's own notes with.
const OWN: EventSource = EventSource::Preview;
/// One sixteenth at 120 BPM and 48 kHz.
const STEP: i64 = 6000;

/// An event at an absolute frame.
type Abs = (i64, TimedEvent);

fn tempo_map(entries: &[(i64, u32)]) -> TempoMap {
    TempoMap::new(entries.iter().map(|&(tick, us)| TempoEntry { tick: Tick(tick), us_per_quarter: UsPerQuarter(us) }).collect()).unwrap()
}

fn bpm120() -> TempoMap {
    tempo_map(&[(0, 500_000)])
}

/// An arpeggiator and what the patch says it plays with.
struct Rig {
    arp: Arp,
    settings: ArpSettings,
    rate: SampleRate,
}

fn arp_with(settings: ArpSettings, rate: SampleRate) -> Rig {
    Rig { arp: Arp::new(settings), settings, rate }
}

fn on_with(mode: Mode) -> ArpSettings {
    ArpSettings { on: true, mode, ..ArpSettings::default() }
}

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

fn panic_at(at: i64) -> Abs {
    ev(at, EventSource::Transport, EventKind::AllNotesOff { source: None })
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

/// Run `rig` over `total` frames in blocks whose sizes `blocks` gives, feeding `input` at its
/// absolute frames. Returns what the synth gets, at absolute frames: passed events as they are,
/// the arpeggiator's own notes with the source `OWN`, a pedal as CC 64, and the end of every
/// direct note as an all-notes-off of `OWN`. Where `set` returns settings, the patch changes at
/// that block (a preset loaded, an edit).
fn render_with(
    rig: &mut Rig,
    tempo: &TempoMap,
    transport: Transport,
    input: &[Abs],
    total: i64,
    blocks: &mut dyn FnMut() -> u32,
    set: &mut dyn FnMut(i64, ArpSettings) -> Option<ArpSettings>,
) -> Vec<Abs> {
    let mut input = input.to_vec();
    input.sort_by_key(|(t, _)| *t);
    let mut out: Vec<Abs> = Vec::new();
    let (mut at, mut next) = (0i64, 0usize);
    let mut position = match transport {
        Transport::Stopped { position } => position,
        Transport::Playing { start, .. } => start,
    };
    while at < total {
        if let Some(s) = set(at, rig.settings) {
            rig.settings = s;
        }
        let n = i64::from(blocks().max(1)).min(total - at) as u32;
        let mut block: Vec<TimedEvent> = Vec::new();
        while next < input.len() && input[next].0 < at + i64::from(n) {
            block.push(TimedEvent { frame: (input[next].0 - at) as u32, ..input[next].1 });
            next += 1;
        }
        sort_events(&mut block);
        let mut segments = Vec::new();
        let tick = tempo.tick_at_frame(position, rig.rate);
        if let Transport::Playing { looped, .. } = transport {
            let mut offset = 0u32;
            while offset < n {
                let left = i64::from(n - offset);
                let len = looped.map_or(left, |(_, end)| (end - position).min(left));
                tempo.for_each_segment(position, len as u32, offset, rig.rate, |offset, position_quarters, tempo_bpm| {
                    segments.push(TransportSegment::moving(offset, position_quarters, tempo_bpm))
                });
                offset += len as u32;
                position += len;
                if let Some((start, end)) = looped
                    && position >= end
                {
                    position = start;
                }
            }
        }
        let view = TransportView { tempo_bpm: 60e6 / f64::from(tempo.tempo_at(tick).0), segments: &segments, ..TransportView::stopped(rig.rate.as_f64()) };
        let mut last = 0u32;
        rig.arp.run(&block, rig.settings, n, &view, rig.rate.as_f64(), &mut |f, o| {
            assert!(f < n && f >= last, "in time order, inside the block");
            last = f;
            let e = match o {
                Out::Pass(e) => {
                    if let EventKind::Param { id, value } = e.kind {
                        rig.settings.set_normalized(id.0, value);
                    }
                    *e
                }
                Out::Pedal { channel, source, down } => TimedEvent::new(0, source, channel, EventKind::Control { cc: 64, value: if down { 1.0 } else { 0.0 } }),
                Out::EndDirect => TimedEvent::new(0, OWN, 0, EventKind::AllNotesOff { source: Some(OWN) }),
                Out::Start { channel, id, pitch, velocity, .. } => TimedEvent::note_on(0, OWN, channel, id, pitch, velocity),
                Out::End { channel, id, pitch } => TimedEvent::note_off(0, OWN, channel, id, pitch),
                Out::Choke { channel, id, pitch } => TimedEvent::new(0, OWN, channel, EventKind::NoteChoke { note_id: id, pitch }),
                // (the synth cuts its notes past their gate: none of them is pending here)
                Out::CutReleased { .. } => return,
            };
            out.push((at + i64::from(f), TimedEvent { frame: 0, ..e }));
        });
        at += i64::from(n);
    }
    out
}

fn render(rig: &mut Rig, tempo: &TempoMap, transport: Transport, input: &[Abs], total: i64, block: u32) -> Vec<Abs> {
    render_with(rig, tempo, transport, input, total, &mut || block, &mut |_, _| None)
}

fn playing() -> Transport {
    Transport::Playing { start: 0, looped: None }
}

/// The note-ons the voices get, as (frame, pitch).
fn ons(out: &[Abs]) -> Vec<(i64, u8)> {
    out.iter().filter_map(|(t, e)| if let EventKind::NoteOn { pitch, .. } = e.kind { Some((*t, pitch)) } else { None }).collect()
}

fn offs(out: &[Abs]) -> Vec<(i64, u8)> {
    out.iter().filter_map(|(t, e)| if let EventKind::NoteOff { pitch, .. } = e.kind { Some((*t, pitch)) } else { None }).collect()
}

fn pitches(out: &[Abs]) -> Vec<u8> {
    ons(out).into_iter().map(|(_, p)| p).collect()
}

/// Notes of `mode` over `octaves` for the keys `presses`, playing at 120 BPM.
fn arpeggio(mode: Mode, octaves: u8, presses: &[(i64, u8)], steps: i64) -> Vec<Abs> {
    let mut a = arp_with(ArpSettings { octaves, ..on_with(mode) }, SR);
    let input: Vec<Abs> = presses.iter().map(|&(t, p)| key(t, KB, p)).collect();
    render(&mut a, &bpm120(), playing(), &input, steps * STEP, 512)
}

const CEG: [(i64, u8); 3] = [(0, 60), (0, 64), (0, 67)];

/// The synth's voices: every own note ends exactly once; a note-off of a direct key no voice has
/// is ignored, as the synth does.
#[derive(Default)]
struct Voices {
    own: BTreeSet<u32>,
    direct: BTreeSet<(EventSource, u32)>,
}

impl Voices {
    fn apply(&mut self, at: i64, e: &TimedEvent) {
        match e.kind {
            EventKind::NoteOn { note_id, .. } if e.source == OWN => assert!(self.own.insert(note_id), "own note {note_id} started twice at {at}"),
            EventKind::NoteOff { note_id, .. } if e.source == OWN => assert!(self.own.remove(&note_id), "own note {note_id} ended twice at {at}"),
            EventKind::NoteOn { note_id, .. } => {
                self.direct.insert((e.source, note_id));
            }
            EventKind::NoteOff { note_id, .. } => {
                self.direct.remove(&(e.source, note_id));
            }
            EventKind::AllNotesOff { source: Some(OWN) } => self.direct.clear(),
            EventKind::AllNotesOff { source: Some(s) } => self.direct.retain(|(x, _)| *x != s),
            EventKind::AllNotesOff { source: None } | EventKind::Reset => {
                assert!(self.own.is_empty(), "the arpeggiator ended its notes before the panic passed");
                self.direct.clear();
            }
            EventKind::Control { cc: 123, .. } => self.direct.retain(|(x, _)| *x != e.source),
            _ => {}
        }
    }
    fn play(out: &[Abs]) -> Self {
        let mut v = Self::default();
        out.iter().for_each(|(t, e)| v.apply(*t, e));
        v
    }
    fn silent(&self) -> bool {
        self.own.is_empty() && self.direct.is_empty()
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

#[test]
fn a_note_lasts_the_gate_of_its_step_and_a_full_gate_ends_before_the_next_note() {
    for (gate, len) in [(0.5f32, 3000i64), (0.05, 300), (0.8, 4800)] {
        let mut a = arp_with(ArpSettings { gate, ..on_with(Mode::Up) }, SR);
        let out = render(&mut a, &bpm120(), playing(), &[key(0, KB, 60)], 3 * STEP, 700);
        let starts: Vec<i64> = ons(&out).iter().map(|(t, _)| *t).collect();
        let ends: Vec<i64> = offs(&out).iter().map(|(t, _)| *t).collect();
        assert_eq!(ends, starts.iter().map(|s| s + len).collect::<Vec<_>>(), "gate {gate}");
    }
    let mut a = arp_with(ArpSettings { gate: 1.0, ..on_with(Mode::Up) }, SR);
    let out = render(&mut a, &bpm120(), playing(), &CEG.map(|(t, p)| key(t, KB, p)), 3 * STEP, 4096);
    let at_step: Vec<&EventKind> = out.iter().filter(|(t, _)| *t == STEP).map(|(_, e)| &e.kind).collect();
    assert!(
        matches!(at_step.as_slice(), [EventKind::NoteOff { pitch: 60, .. }, EventKind::NoteOn { pitch: 64, .. }]),
        "at 100 % the note-off shares the next note-on's frame and comes first: {at_step:?}"
    );
}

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
        let out = render_with(&mut a, &tempo, playing(), &[key(0, KB, 60)], total, &mut || 333, &mut |_, _| None);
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
    let out = render(&mut a, &tempo, playing(), &[key(0, KB, 60)], total, 8192);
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
    let out = render(&mut a, &tempo, Transport::Stopped { position: 0 }, &[key(1234, KB, 60)], 600 * 48_000, 8192);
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
    let mut input = busy_input(7);
    input.extend([
        param(96_000, P_RATE, norm(P_RATE, |s| s.rate = Rate::EighthTriplet)),
        param(200_000, P_MODE, norm(P_MODE, |s| s.mode = Mode::AsPlayed)),
        param(300_000, P_ON, 0.0),
        param(310_000, P_ON, 1.0),
        param(400_000, P_LATCH, 1.0),
        param(500_000, P_LATCH, 0.0),
        param(600_000, P_MODE, norm(P_MODE, |s| s.mode = Mode::Random)),
    ]);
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
            let out = render_with(&mut a, &tempo, transport, &input, 20 * 48_000, blocks, &mut |_, _| None);
            assert!(ons(&out).len() > 80, "{} notes", ons(&out).len());
            match &reference {
                None => reference = Some(out),
                Some(r) => assert_eq!(&out, r),
            }
        }
    }
}

#[test]
fn a_chords_first_step_sounds_at_the_key_press() {
    // stopped: the free clock starts at the press
    let mut a = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut a, &bpm120(), Transport::Stopped { position: 777 }, &[key(1234, KB, 60)], 4 * STEP, 512);
    assert_eq!(ons(&out).iter().map(|(t, _)| *t).collect::<Vec<_>>(), [1234, 1234 + STEP, 1234 + 2 * STEP, 1234 + 3 * STEP]);
    // playing: 5 ms early or late, the next step is one step after the beat it is nearest
    for press in [24_000 - 240, 24_000 + 240] {
        let mut a = arp_with(on_with(Mode::Up), SR);
        let out = render(&mut a, &bpm120(), playing(), &[key(press, KB, 60)], 40_000, 512);
        assert_eq!(ons(&out).iter().map(|(t, _)| *t).collect::<Vec<_>>(), [press, 30_000, 36_000], "press at {press}");
        assert_eq!(offs(&out)[0].0, press + (30_000 - press) / 2, "the first step's gate runs to the next step");
    }
    // a key of the chord struck 10 ms later joins from the second step
    assert_eq!(pitches(&arpeggio(Mode::Up, 1, &[(0, 60), (480, 64)], 3)), [60, 64, 60]);
}

#[test]
fn keys_join_and_leave_without_restarting_the_cycle() {
    let mut input: Vec<Abs> = CEG.iter().map(|&(t, p)| key(t, KB, p)).collect();
    input.push(key(7000, KB, 62));
    let mut a = arp_with(on_with(Mode::Up), SR);
    assert_eq!(pitches(&render(&mut a, &bpm120(), playing(), &input, 7 * STEP, 512)), [60, 64, 67, 60, 62, 64, 67]);

    // the key due next is released before its turn: it is skipped
    let mut input: Vec<Abs> = CEG.iter().map(|&(t, p)| key(t, KB, p)).collect();
    input.push(key_up(7000, KB, 67));
    let mut a = arp_with(on_with(Mode::Up), SR);
    assert_eq!(pitches(&render(&mut a, &bpm120(), playing(), &input, 4 * STEP, 512)), [60, 64, 60, 64]);

    // the cycle starts over only once every key is up
    let mut input: Vec<Abs> = CEG.iter().map(|&(t, p)| key(t, KB, p)).collect();
    input.extend(CEG.iter().map(|&(_, p)| key_up(13_000, KB, p)));
    input.extend([key(20_000, KB, 64), key(20_000, KB, 67)]);
    let mut a = arp_with(on_with(Mode::Up), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, 5 * STEP, 512);
    assert_eq!(ons(&out), [(0, 60), (6000, 64), (12_000, 67), (20_000, 64), (24_000, 67)]);
}

#[test]
fn stopped_at_a_full_gate_each_note_ends_on_the_next_steps_frame() {
    // 97 BPM: a sixteenth is 7422.68… frames, so a note-off rounded on its own would miss the
    // next step by a frame
    let tempo = tempo_map(&[(0, 618_557)]);
    let mut a = arp_with(ArpSettings { gate: 1.0, ..on_with(Mode::Up) }, SR);
    let out = render(&mut a, &tempo, Transport::Stopped { position: 0 }, &CEG.map(|(t, p)| key(t + 100, KB, p)), 20 * 7423, 512);
    let (on, off) = (ons(&out), offs(&out));
    assert!(on.len() > 15);
    for k in 0..on.len() - 1 {
        assert_eq!(off[k].0, on[k + 1].0, "step {k}: the note ends where the next starts");
    }
}

#[test]
fn latch_keeps_the_chord_until_a_new_one_and_panic_clears_it() {
    let latch = ArpSettings { latch: true, ..on_with(Mode::Up) };
    // released keys keep playing
    let chord = [key(0, KB, 60), key(0, KB, 64), key_up(1000, KB, 60), key_up(1000, KB, 64)];
    assert_eq!(pitches(&render(&mut arp_with(latch, SR), &bpm120(), playing(), &chord, 4 * STEP, 512)), [60, 64, 60, 64]);
    // a key pressed once all are up starts a new chord; one pressed while another is held joins
    let input: Vec<Abs> = chord.iter().copied().chain([key(13_000, KB, 67), key(15_000, KB, 72)]).collect();
    let out = render(&mut arp_with(latch, SR), &bpm120(), playing(), &input, 5 * STEP, 512);
    assert_eq!(ons(&out), [(0, 60), (6000, 64), (12_000, 60), (13_000, 67), (18_000, 72), (24_000, 67)]);
    // Latch off drops the keys nobody holds; a panic, a reset, the source's cancellation and its
    // All Notes Off and All Sound Off (a host's panic) drop latched keys
    let stops = [
        param(8000, P_LATCH, 0.0),
        panic_at(8000),
        ev(8000, KB, EventKind::Reset),
        ev(8000, KB, EventKind::AllNotesOff { source: Some(KB) }),
        cc(8000, KB, 123, 0.0),
        cc(8000, KB, 120, 0.0),
    ];
    for stop in stops {
        let input: Vec<Abs> = chord.iter().copied().chain([stop]).collect();
        let out = render(&mut arp_with(latch, SR), &bpm120(), playing(), &input, 6 * STEP, 512);
        assert_eq!(ons(&out), [(0, 60), (6000, 64)], "{stop:?}");
        assert!(Voices::play(&out).silent(), "{stop:?}: both notes end");
    }
}

#[test]
fn with_latch_a_key_let_go_and_one_pressed_on_one_frame_act_in_their_order() {
    // Latch on: C4 held from 0; on frame 4500 C4 comes up and E4 goes down. Events act in their
    // order, as they would a frame apart (a VST3 plugin plays a skipped callback's events at the
    // next block's first frame, before that block's own): C4 up first, E4 is pressed once every
    // key is up and starts a new chord of its own; E4 down first, it joins C4
    let latch = ArpSettings { latch: true, ..on_with(Mode::Up) };
    for up_first in [true, false] {
        let (up, down) = (key_up(4500, KB, 60), key(4500, KB, 64));
        let input = if up_first { [key(0, KB, 60), up, down] } else { [key(0, KB, 60), down, up] };
        let mut rig = arp_with(latch, SR);
        let mut out = Vec::new();
        // (one block holding the frame, events in the order given)
        for (at, n) in [(0i64, 4096u32), (4096, 4096), (8192, 4096), (12_288, 4096), (16_384, 4096), (20_480, 4096)] {
            let block: Vec<TimedEvent> = input.iter().filter(|(t, _)| (at..at + i64::from(n)).contains(t)).map(|(t, e)| TimedEvent { frame: (t - at) as u32, ..*e }).collect();
            let segments = [TransportSegment::moving(0, at as f64 / 24_000.0, 120.0)];
            let view = TransportView { tempo_bpm: 120.0, segments: &segments, ..TransportView::stopped(48_000.0) };
            rig.arp.run(&block, rig.settings, n, &view, 48_000.0, &mut |f, o| {
                if let Out::Start { pitch, .. } = o {
                    out.push((at + i64::from(f), pitch));
                }
            });
        }
        let want: &[(i64, u8)] =
            if up_first { &[(0, 60), (4500, 64), (12_000, 64), (18_000, 64), (24_000, 64)] } else { &[(0, 60), (6000, 64), (12_000, 60), (18_000, 64), (24_000, 60)] };
        assert_eq!(out, want, "key-up first: {up_first}");
    }
}

#[test]
fn a_take_settles_its_ticks_releases_before_admitting_its_attack_at_the_pitch_limit() {
    // Chord, Latch off. A take's 32 pitches from 0; on one tick (7000), as replay orders it: their
    // key-ups, the pedal down, All Notes Off, an unlatch keeping each press, then a 33rd pitch.
    // Live the pedal kept the 32 and the 33rd was refused: the kept presses are back before the
    // attack is admitted, so the step at 12 000 plays the 32 and the attack is the one refused
    let t = EventSource::Transport;
    let mut input: Vec<Abs> = (0..32u8).map(|k| key(k.into(), t, 48 + k)).collect();
    input.extend((0..32u8).map(|k| key_up(7000, t, 48 + k)));
    input.extend([cc(7000, t, 64, 1.0), cc(7000, t, 123, 0.0)]);
    input.extend((0..32u8).map(|k| ev(7000, t, EventKind::NoteUnlatch { note_id: u32::from(48 + k) + 1, pitch: 48 + k, keep: true, end_steps: true })));
    input.push(key(7000, t, 100));
    let mut rig = arp_with(on_with(Mode::Chord), SR);
    let out = render(&mut rig, &bpm120(), playing(), &input, 3 * STEP, 512);
    let at_step: Vec<u8> = ons(&out).into_iter().filter(|(at, _)| *at == 2 * STEP).map(|(_, p)| p).collect();
    assert_eq!(at_step.len(), 32, "the 32 kept presses play");
    assert!(!at_step.contains(&100), "the 33rd pitch is not among them");
    assert_eq!(rig.arp.refused(), 1, "the attack is the press refused");
}

#[test]
fn a_take_settles_its_ticks_unlatches_before_admitting_its_attack_into_the_room_they_free() {
    // Latch on. A take's 31 pitches on MIDI channel 0 and one held on channel 1 from 0: 32. On one
    // tick (7000), as replay gives a recorded cancellation of channel 0's presses (no message of
    // its own): their key-ups and an unlatch taking each press, then a new pitch on channel 0.
    // Live the cancellation took the 31 and the new pitch was admitted (the key on channel 1
    // still down, so Latch keeps its chord): the unlatches are settled before the attack, which
    // plays at the next step
    let t = EventSource::Transport;
    let on = |at: i64, ch: u8, pitch: u8| (at, TimedEvent::note_on(0, t, ch, u32::from(pitch) + 1, pitch, 0.8));
    let mut input: Vec<Abs> = (0..31u8).map(|k| on(k.into(), 0, 48 + k)).collect();
    input.push(on(31, 1, 90));
    input.extend((0..31u8).map(|k| key_up(7000, t, 48 + k)));
    input.extend((0..31u8).map(|k| ev(7000, t, EventKind::NoteUnlatch { note_id: u32::from(48 + k) + 1, pitch: 48 + k, keep: false, end_steps: true })));
    input.push(on(7000, 0, 100));
    let mut rig = arp_with(ArpSettings { latch: true, ..on_with(Mode::Chord) }, SR);
    let out = render(&mut rig, &bpm120(), playing(), &input, 3 * STEP, 512);
    let mut at_step: Vec<u8> = ons(&out).into_iter().filter(|(at, _)| *at == 2 * STEP).map(|(_, p)| p).collect();
    at_step.sort_unstable();
    assert_eq!(at_step, [90, 100], "the key on channel 1 and the new pitch play");
    assert_eq!(rig.arp.refused(), 0, "nothing is refused");
}

#[test]
fn the_pedal_holds_keys_in_the_arpeggiator_one_per_midi_channel() {
    let run = |input: &[Abs], settings: ArpSettings| render(&mut arp_with(settings, SR), &bpm120(), playing(), input, 4 * STEP, 512);
    let up = on_with(Mode::Up);
    let pedal = |e: &Abs| matches!(e.1.kind, EventKind::Control { cc: 64, .. });
    // keys released under the pedal keep playing until it lifts; CC 64 never reaches the voices
    let out = run(&[cc(0, KB, 64, 1.0), key(0, KB, 60), key_up(1000, KB, 60), cc(13_000, KB, 64, 0.0)], up);
    assert_eq!(ons(&out), [(0, 60), (6000, 60), (12_000, 60)]);
    assert!(!out.iter().any(pedal));
    // one pedal per MIDI channel: the device presses it, the typing keyboard lifts it
    assert_eq!(ons(&run(&[cc(0, DEV, 64, 1.0), key(0, KB, 60), key_up(1000, KB, 60), cc(7000, KB, 64, 0.0)], up)), [(0, 60), (6000, 60)]);
    // Reset All Controllers lifts it, and passes on
    let out = run(&[cc(0, KB, 64, 1.0), key(0, KB, 60), key_up(1000, KB, 60), cc(7000, DEV, 121, 0.0)], up);
    assert_eq!(ons(&out), [(0, 60), (6000, 60)]);
    assert!(out.iter().any(|(t, e)| *t == 7000 && matches!(e.kind, EventKind::Control { cc: 121, .. })));
    // a device cancelled with its pedal down lets go of what the pedal held
    let cancel = ev(7000, DEV, EventKind::AllNotesOff { source: Some(DEV) });
    assert_eq!(ons(&run(&[cc(0, DEV, 64, 1.0), key(0, KB, 60), key_up(1000, KB, 60), cancel], up)), [(0, 60), (6000, 60)]);
    // the pedal keeps keys through their sender's All Notes Off, not through All Sound Off
    for (number, steps) in [(123, 4), (120, 2)] {
        let out = run(&[cc(0, KB, 64, 1.0), key(0, KB, 60), cc(7000, KB, number, 0.0)], up);
        assert_eq!(ons(&out).len(), steps, "CC {number}");
    }
    // a pedal on another MIDI channel holds nothing here
    let mut other = cc(0, KB, 64, 1.0);
    other.1.channel = 1;
    assert_eq!(ons(&run(&[other, key(0, KB, 60), key_up(1000, KB, 60)], up)), [(0, 60)]);
    // while off the pedal passes as it comes
    assert!(run(&[cc(0, KB, 64, 1.0), key(0, KB, 60)], ArpSettings::default()).iter().any(pedal));
}

#[test]
fn a_cancelled_source_loses_its_keys_and_the_others_play_on() {
    let cancel = |at: i64, s: EventSource| ev(at, s, EventKind::AllNotesOff { source: Some(s) });
    let input = [key(0, KB, 60), key(0, DEV, 67), cancel(7000, DEV), cancel(19_000, EventSource::Transport)];
    let out = render(&mut arp_with(on_with(Mode::Up), SR), &bpm120(), playing(), &input, 5 * STEP, 512);
    assert_eq!(pitches(&out), [60, 67, 60, 60, 60]);
    assert!(offs(&out).contains(&(7000, 67)), "the device's note ends at its cancellation: {:?}", offs(&out));
    // a sender's All Notes Off lets go of its keys the same way (All Sound Off is the channel's:
    // `all_sound_off_ends_every_senders_keys_on_its_channel`)
    let out = render(&mut arp_with(on_with(Mode::Up), SR), &bpm120(), playing(), &[key(0, KB, 60), key(0, DEV, 67), cc(7000, DEV, 123, 0.0)], 5 * STEP, 512);
    assert_eq!(pitches(&out), [60, 67, 60, 60, 60]);
    assert!(offs(&out).contains(&(7000, 67)));
}

#[test]
fn all_sound_off_ends_every_senders_keys_on_its_channel() {
    // review 6404702383 (2): C4 latched by the typing keyboard on MIDI channel 0, E4 held on
    // channel 1; a device's CC 120 on channel 0 ends C4 (another sender's, latched): it never
    // starts again, and E4 plays on
    let latch = ArpSettings { latch: true, ..on_with(Mode::Up) };
    let e4 = (0, TimedEvent::note_on(0, KB, 1, 65, 64, 0.8));
    let input = [key(0, KB, 60), e4, key_up(100, KB, 60), cc(7000, DEV, 120, 0.0)];
    let out = render(&mut arp_with(latch, SR), &bpm120(), playing(), &input, 5 * STEP, 512);
    assert_eq!(pitches(&out), [60, 64, 64, 64, 64], "{:?}", ons(&out));
    // C4 kept by the pedal goes too, and the pedal stays down: D4 played after it is kept
    let input = [cc(0, KB, 64, 1.0), key(0, KB, 60), key_up(100, KB, 60), cc(7000, DEV, 120, 0.0), key(8000, KB, 62), key_up(8100, KB, 62)];
    let out = render(&mut arp_with(on_with(Mode::Up), SR), &bpm120(), playing(), &input, 5 * STEP, 512);
    let after: Vec<u8> = ons(&out).into_iter().filter(|&(t, _)| t > 7000).map(|(_, p)| p).collect();
    assert!(after.len() >= 2 && after.iter().all(|&p| p == 62), "{:?}", ons(&out));
}

#[test]
fn switching_on_takes_the_held_keys_over_and_switching_off_ends_the_arpeggio() {
    // off: the key sounds directly; On ends it and arpeggiates it from that frame
    let input = [key(0, KB, 60), param(3000, P_ON, 1.0), key_up(20_000, KB, 60)];
    let out = render(&mut arp_with(ArpSettings::default(), SR), &bpm120(), playing(), &input, 4 * STEP, 512);
    assert_eq!((out[0].0, out[0].1.source), (0, KB), "passed while off");
    let at_3000: Vec<EventKind> = out.iter().filter(|(t, _)| *t == 3000).map(|(_, e)| e.kind).collect();
    assert!(
        matches!(at_3000.as_slice(), [EventKind::AllNotesOff { source: Some(OWN) }, EventKind::Param { .. }, EventKind::NoteOn { pitch: 60, .. }]),
        "the direct note ends, then the arpeggio starts: {at_3000:?}"
    );
    assert!(Voices::play(&out).silent());

    // On, then Off: the arpeggio's note ends at the switch; the key stays silent until pressed again
    let input = [key(0, KB, 60), param(7000, P_ON, 0.0), key_up(20_000, KB, 60), key(21_000, KB, 64)];
    let out = render(&mut arp_with(on_with(Mode::Up), SR), &bpm120(), playing(), &input, 4 * STEP, 512);
    assert_eq!(ons(&out), [(0, 60), (6000, 60), (21_000, 64)]);
    assert_eq!(offs(&out), [(3000, 60), (7000, 60), (20_000, 60)]);

    // the voices' pedal: lifted at On (the direct note really ends), pressed again at Off
    let input = [cc(0, KB, 64, 1.0), key(0, KB, 60), param(1000, P_ON, 1.0), param(9000, P_ON, 0.0)];
    let out = render(&mut arp_with(ArpSettings::default(), SR), &bpm120(), playing(), &input, 2 * STEP, 512);
    let pedal =
        |t: i64| out.iter().filter(|(x, _)| *x == t).filter_map(|(_, e)| if let EventKind::Control { cc: 64, value } = e.kind { Some(value) } else { None }).collect::<Vec<_>>();
    assert_eq!((pedal(1000), pedal(9000)), (vec![0.0], vec![1.0]));
}

#[test]
fn switching_off_with_a_pedal_event_in_the_same_frame_leaves_the_pedal_as_the_player_has_it() {
    // a device holds the pedal while the arpeggiator plays; at the Off frame another lifts it (or
    // presses it), from a source that sorts before or after the holder
    for (holder, other) in [(EventSource::MidiDevice(1), EventSource::MidiDevice(0)), (EventSource::MidiDevice(0), EventSource::MidiDevice(1))] {
        for (value, down) in [(0.0, false), (1.0, true)] {
            let input = [cc(0, holder, 64, 1.0), key(0, KB, 60), cc(3000, other, 64, value), param(3000, P_ON, 0.0)];
            let out = render(&mut arp_with(on_with(Mode::Up), SR), &bpm120(), playing(), &input, STEP, 512);
            let last = out.iter().rev().find_map(|(_, e)| if let EventKind::Control { cc: 64, value } = e.kind { Some(value >= 0.5) } else { None });
            assert_eq!(last.unwrap_or(false), down, "{holder:?} holds, {other:?} sends {value} at Off: {out:?}");
        }
    }
}

#[test]
fn off_everything_passes_as_it_came_and_on_only_held_keys_expression_does_not() {
    let input = [
        key(0, KB, 60),
        ev(100, KB, EventKind::PitchBend { value: 0.5 }),
        cc(200, KB, 1, 0.3),
        ev(300, KB, EventKind::ChannelPressure { value: 0.2 }),
        param(400, 7, 0.9),
        ev(500, KB, EventKind::NotePressure { note_id: 61, value: 0.4 }),
    ];
    let out = render(&mut arp_with(on_with(Mode::Up), SR), &bpm120(), playing(), &input, STEP, 512);
    let passed: Vec<Abs> = out.into_iter().filter(|(_, e)| e.source != OWN).collect();
    assert_eq!(passed, input[1..5]);

    let mut expected = busy_input(3);
    let out = render(&mut arp_with(ArpSettings { mode: Mode::Random, rate: Rate::Eighth, ..ArpSettings::default() }, SR), &bpm120(), playing(), &expected, 20 * 48_000, 1000);
    expected.sort_by(|x, y| x.0.cmp(&y.0).then(x.1.schedule_cmp(&y.1)));
    assert_eq!(out, expected);
}

#[test]
fn presses_beyond_the_bounds_are_counted_and_never_stuck() {
    let mut input: Vec<Abs> = (0..33).map(|i| key(0, KB, 40 + i)).collect();
    input.extend((0..33).map(|i| key_up(30_000, KB, 40 + i)));
    let mut a = arp_with(on_with(Mode::Chord), SR);
    let out = render(&mut a, &bpm120(), playing(), &input, 10 * STEP, 512);
    assert_eq!(a.arp.refused(), 1);
    assert_eq!(ons(&out).iter().filter(|(t, _)| *t == 0).count(), MAX_PITCHES);
    assert!(Voices::play(&out).silent());
    // 200 presses while off all sound directly; On ends every one, and arpeggiates what it noted
    let mut input: Vec<Abs> = (0..200u32).map(|k| (0, TimedEvent::note_on(0, KB, (k / 100) as u8, k + 1, (k % 100) as u8, 0.5))).collect();
    input.push(param(1000, P_ON, 1.0));
    input.extend((0..200u32).map(|k| (30_000, TimedEvent::note_off(0, KB, (k / 100) as u8, k + 1, (k % 100) as u8))));
    let out = render(&mut arp_with(ArpSettings::default(), SR), &bpm120(), playing(), &input, 10 * STEP, 512);
    assert_eq!(ons(&out).iter().filter(|(t, _)| *t == 0).count(), 200);
    assert!(Voices::play(&out).silent());
}

#[test]
fn patch_changes_keep_the_arpeggio_going_and_apply_as_parameter_changes() {
    let input: Vec<Abs> = CEG.iter().map(|&(t, p)| key(t, KB, p)).collect();
    let base = ArpSettings { octaves: 2, ..on_with(Mode::Up) };
    for (what, change, id, value) in [
        ("rate", ArpSettings { rate: Rate::Eighth, ..base }, P_RATE, norm(P_RATE, |s| s.rate = Rate::Eighth)),
        ("off", ArpSettings { on: false, ..base }, P_ON, 0.0),
        ("mode", ArpSettings { mode: Mode::Down, ..base }, P_MODE, norm(P_MODE, |s| s.mode = Mode::Down)),
    ] {
        for transport in [playing(), Transport::Stopped { position: 0 }] {
            let by_param: Vec<Abs> = input.iter().copied().chain([param(20_000, id, value)]).collect();
            let expected = render(&mut arp_with(base, SR), &bpm120(), transport, &by_param, 12 * STEP, 1000);
            let mut set = |at: i64, _: ArpSettings| (at == 20_000).then_some(change);
            let got = render_with(&mut arp_with(base, SR), &bpm120(), transport, &input, 12 * STEP, &mut || 1000, &mut set);
            let notes = |v: &[Abs]| v.iter().filter(|(_, e)| !matches!(e.kind, EventKind::Param { .. })).copied().collect::<Vec<_>>();
            assert_eq!(notes(&got), notes(&expected), "{what}");
            assert!(ons(&got).iter().any(|(t, _)| *t < 20_000));
        }
    }
}

#[test]
fn a_position_a_little_off_in_every_block_steps_each_grid_line_once() {
    // a host that reports its position rounded, or a little early or late, in every block: no line
    // is skipped or played twice, and every step is within a frame of its place
    for seed in 1..=20u64 {
        let mut f = Fuzz { rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1 };
        let mut arp = Arp::new(ArpSettings { rate: Rate::SixteenthTriplet, ..on_with(Mode::Up) });
        let settings = arp.settings;
        let (mut at, mut steps) = (0i64, Vec::new());
        // (short of the line at 480 000, which may come a frame early)
        let end = 479_900;
        while at < end {
            let n = (1 + f.below(700) as i64).min(end - at) as u32;
            let jitter = (f.below(1801) as f64 - 900.0) / 1000.0;
            let segments = [TransportSegment::moving(0, (at as f64 + jitter) / 24_000.0, 120.0)];
            let view = TransportView { segments: &segments, ..TransportView::stopped(48_000.0) };
            let events = if at == 0 { vec![TimedEvent::note_on(0, KB, 0, 1, 60, 0.8)] } else { Vec::new() };
            arp.run(&events, settings, n, &view, 48_000.0, &mut |f, o| {
                if let Out::Start { .. } = o {
                    steps.push(at + i64::from(f));
                }
            });
            at += i64::from(n);
        }
        assert_eq!(steps.len(), 120, "seed {seed}: 4000 frames a step");
        for (k, t) in steps.iter().enumerate() {
            assert!((t - k as i64 * 4000).abs() <= 2, "seed {seed}: step {k} at {t}");
        }
    }
}

#[test]
fn rate_automation_plays_the_same_steps_in_any_block_partition() {
    // at 44.1 kHz and 400 BPM a key at 1/32T, with the Rate briefly at 1/32 around five ticks:
    // each change re-aligns the grid and can add a step (review 6337249090)
    let tempo = tempo_map(&[(0, 150_000)]);
    let rate = SampleRate(44_100);
    let frame = |tick: i64| tempo.tick_to_frame(Tick(tick), rate);
    let (fast, slow) = (norm(P_RATE, |s| s.rate = Rate::ThirtySecond), norm(P_RATE, |s| s.rate = Rate::ThirtySecondTriplet));
    let mut input = vec![key(0, KB, 60), key_up(frame(1500), KB, 60)];
    input.extend([120, 360, 600, 840, 1080].iter().flat_map(|&t| [param(frame(t), P_RATE, fast), param(frame(t + 20), P_RATE, slow)]));
    let cut = |size: u32| ons(&render(&mut arp_with(ArpSettings { rate: Rate::ThirtySecondTriplet, ..on_with(Mode::Up) }, rate), &tempo, playing(), &input, frame(1600), size));
    assert!(cut(8192).len() >= 19, "the grid's steps and the extra ones: {}", cut(8192).len());
    assert_eq!(cut(64), cut(8192));
}

/// A well-formed random performance: keys from three sources on two MIDI channels, pedals, note
/// ends, cancellations, panics and changes of every setting; then every key comes up, the pedals
/// lift and Latch goes off.
fn performance(seed: u64, total: i64) -> Vec<Abs> {
    let mut f = Fuzz { rng: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1 };
    let sources = [KB, DEV, EventSource::Transport];
    let mut held: BTreeMap<(EventSource, u8, u8), u32> = BTreeMap::new();
    let (mut input, mut next_id, mut t) = (Vec::new(), 1u32, 0i64);
    let end = total - 4 * 48_000;
    loop {
        t += f.below(4000) as i64;
        if t >= end {
            break;
        }
        let (src, ch) = (sources[f.below(3) as usize], f.below(2) as u8);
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
            80..=85 => input.push(at(EventKind::Control { cc: 64, value: f.below(2) as f32 })),
            86 => input.push(at(EventKind::Control { cc: [120, 123][f.below(2) as usize], value: 0.0 })),
            87 => input.push(at(EventKind::Control { cc: 121, value: 0.0 })),
            88 => input.push(at(EventKind::PitchBend { value: 0.25 })),
            89 => input.push(at(EventKind::AllNotesOff { source: Some(src) })),
            90 if f.below(4) == 0 => input.push(at(EventKind::AllNotesOff { source: None })),
            _ => {
                let id = [P_ON, P_MODE, P_RATE, P_OCTAVES, P_GATE, P_LATCH][f.below(6) as usize];
                input.push(param(t, id, f.below(1001) as f32 / 1000.0));
            }
        }
    }
    // (key-ups also for keys a cancellation or a panic took: a player lets go after them)
    for ((src, ch, pitch), id) in held {
        input.push((end, TimedEvent::new(0, src, ch, EventKind::NoteOff { note_id: id, pitch })));
    }
    for src in sources {
        for ch in 0..2 {
            input.push((end + 1, TimedEvent::new(0, src, ch, EventKind::Control { cc: 64, value: 0.0 })));
        }
    }
    input.push(param(end + 2, P_LATCH, 0.0));
    input
}

#[test]
fn every_own_note_ends_once_whatever_is_played_however_blocks_are_cut() {
    let tempo = tempo_map(&[(0, 500_000), (9600, 300_000)]);
    let total = 30 * 48_000;
    for seed in 1..=90u64 {
        let input = performance(seed, total);
        let transport = match seed % 3 {
            0 => Transport::Stopped { position: 0 },
            1 => playing(),
            _ => Transport::Playing { start: 1000, looped: Some((0, 96_000 * 2 + 777)) },
        };
        let start = ArpSettings { on: seed % 2 == 0, ..ArpSettings::default() };
        // patch changes now and then, at fixed frames (a multiple of 3000)
        let play = |salt: u64| {
            let mut f = Fuzz { rng: (seed * 7919 + salt) | 1 };
            let mut at = 0i64;
            let mut sizes = || {
                let n = (1 + f.below(3000) as i64).min(3000 - at % 3000);
                at += n;
                n as u32
            };
            let mut set = |at: i64, s: ArpSettings| {
                let mut g = Fuzz { rng: ((at as u64 + seed) << 8) | 1 };
                let due = at % 3000 == 0 && g.below(20) == 0;
                due.then(|| ArpSettings { rate: Rate::ALL[g.below(14) as usize], on: !s.on, latch: g.below(2) == 0, ..s })
            };
            render_with(&mut arp_with(start, SR), &tempo, transport, &input, total, &mut sizes, &mut set)
        };
        let (a, b) = (play(1), play(2));
        assert!(Voices::play(&a).silent(), "seed {seed}: notes left sounding");
        assert!(a == b, "seed {seed}: the same however blocks are cut");
    }
}

#[test]
fn settings_round_trip_and_invalid_ones_are_refused() {
    let s = ArpSettings { on: true, mode: Mode::AsPlayed, rate: Rate::SixteenthTriplet, octaves: 3, gate: 0.25, latch: true };
    let json = serde_json::to_value(s).unwrap();
    assert_eq!(json, serde_json::json!({"on": true, "mode": "as_played", "rate": "1/16T", "octaves": 3, "gate": 0.25, "latch": true}));
    assert_eq!(serde_json::from_value::<ArpSettings>(json).unwrap(), s);
    assert_eq!(serde_json::from_str::<ArpSettings>("{}").unwrap(), ArpSettings::default());
    for bad in
        [ArpSettings { octaves: 0, ..s }, ArpSettings { octaves: 5, ..s }, ArpSettings { gate: 0.01, ..s }, ArpSettings { gate: 1.5, ..s }, ArpSettings { gate: f32::NAN, ..s }]
    {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
    for bad in [r#"{"mode": "sideways"}"#, r#"{"rate": "1/3"}"#, r#"{"on": 1}"#] {
        assert!(serde_json::from_str::<ArpSettings>(bad).is_err(), "{bad}");
    }
}

#[test]
fn parameters_map_onto_the_settings_and_read_as_musicians_say_them() {
    assert!(DESCRIPTORS.iter().all(|d| d.is_well_formed()));
    assert_eq!(
        DESCRIPTORS.map(|d| (d.id.0, d.key, d.name)),
        [
            (60, "arp.on", "Arp On"),
            (61, "arp.mode", "Arp Mode"),
            (62, "arp.rate", "Arp Rate"),
            (63, "arp.octaves", "Arp Octaves"),
            (64, "arp.gate", "Arp Gate"),
            (65, "arp.latch", "Arp Latch"),
        ]
    );
    let d = ArpSettings::default();
    for desc in &DESCRIPTORS {
        let mut s = ArpSettings::default();
        s.set_normalized(desc.id.0, desc.default_normalized);
        assert_eq!(s, d, "{} default", desc.key);
    }
    let text = |id: u32| DESCRIPTORS[(id - P_ON) as usize].format(d.normalized(id).unwrap());
    assert_eq!([P_RATE, P_MODE, P_OCTAVES, P_GATE].map(text), ["1/16", "Up", "1", "50 %"]);
    // every step of every discrete parameter round-trips
    let check = |id: u32, s: ArpSettings| {
        let mut back = ArpSettings::default();
        back.set_normalized(id, s.normalized(id).unwrap());
        assert_eq!(back, s);
    };
    Rate::ALL.iter().for_each(|&rate| check(P_RATE, ArpSettings { rate, ..d }));
    Mode::ALL.iter().for_each(|&mode| check(P_MODE, ArpSettings { mode, ..d }));
    (1..=MAX_OCTAVES).for_each(|octaves| check(P_OCTAVES, ArpSettings { octaves, ..d }));
}

// ---- review 6365021479 ----

/// What the voices get from `arp` over `blocks` (each its length and transport segments), with
/// `events` at absolute frames: the frames its own notes start at, with their channel.
fn starts(arp: &mut Arp, blocks: &[(u32, Vec<TransportSegment>)], events: &[Abs], tempo_bpm: f64) -> Vec<(i64, u8)> {
    let settings = arp.settings;
    let (mut at, mut got) = (0i64, Vec::new());
    for (n, segments) in blocks {
        let mut evs: Vec<TimedEvent> = events.iter().filter(|(t, _)| (at..at + i64::from(*n)).contains(t)).map(|(t, e)| TimedEvent { frame: (t - at) as u32, ..*e }).collect();
        sort_events(&mut evs);
        let view = TransportView { tempo_bpm, segments, ..TransportView::stopped(48_000.0) };
        arp.run(&evs, settings, *n, &view, 48_000.0, &mut |f, o| {
            if let Out::Start { channel, .. } = o {
                got.push((at + i64::from(f), channel));
            }
        });
        at += i64::from(*n);
    }
    got
}

/// `total` frames from beat 0 in blocks of `block`, at `bpm` rising by `ramp` a frame (the
/// segment each block starts with, as a host reports it there).
fn ramp_blocks(total: u32, block: u32, bpm: f64, ramp: f64) -> Vec<(u32, Vec<TransportSegment>)> {
    let whole = TransportSegment { tempo_ramp: ramp, ..TransportSegment::moving(0, 0.0, bpm) };
    (0..total.div_ceil(block))
        .map(|b| {
            let mut part = Vec::with_capacity(1);
            TransportSegment::part(&[whole], b * block, ((b + 1) * block).min(total), 48_000.0, &mut part);
            (block.min(total - b * block), part)
        })
        .collect()
}

#[test]
fn a_key_known_only_by_its_pitch_comes_up_on_its_own_midi_channel() {
    // C4 on MIDI channel 1, then C4 on channel 2, from one sender without note ids; channel 2's
    // comes up first: channel 1's key plays the next step, and channel 1's All Notes Off ends it
    let c4 = |at: i64, ch: u8, on: bool| {
        let id = rawdawg_types::events::pitch_note_id(60);
        (at, if on { TimedEvent::note_on(0, DEV, ch, id, 60, 0.8) } else { TimedEvent::note_off(0, DEV, ch, id, 60) })
    };
    let mut all_off = cc(13_000, DEV, 123, 0.0);
    all_off.1.channel = 1;
    let input = [c4(0, 1, true), c4(10, 2, true), c4(7000, 2, false), all_off];
    let out = render(&mut arp_with(on_with(Mode::Up), SR), &bpm120(), playing(), &input, 4 * STEP, 512);
    let steps: Vec<(i64, u8)> = out.iter().filter(|(_, e)| e.kind.is_note_on()).map(|(t, e)| (*t, e.channel)).collect();
    assert_eq!(steps, [(0, 1), (6000, 2), (12_000, 1)], "channel 2's press plays the second step; once it is up, channel 1's plays");
    assert!(Voices::play(&out).silent(), "and channel 1's All Notes Off leaves nothing");
}

#[test]
fn a_choke_drops_its_key_whatever_holds_it_and_cuts_the_notes_of_it() {
    let choke = |at: i64, pitch: u8| (at, TimedEvent::new(0, KB, 0, EventKind::NoteChoke { note_id: u32::from(pitch) + 1, pitch }));
    for latch in [false, true] {
        let input = [key(0, KB, 60), key(0, KB, 64), cc(0, KB, 64, 1.0), choke(1000, 60), key_up(5000, KB, 64), cc(8000, KB, 64, 0.0)];
        let out = render(&mut arp_with(ArpSettings { latch, ..on_with(Mode::Up) }, SR), &bpm120(), playing(), &input, 5 * STEP, 512);
        let cut: Vec<(i64, u8)> =
            out.iter().filter_map(|(t, e)| if let EventKind::NoteChoke { pitch, .. } = e.kind { (e.source == OWN).then_some((*t, pitch)) } else { None }).collect();
        assert_eq!(cut, [(1000, 60)], "latch {latch}: the sounding C4 is cut at the choke");
        let after: Vec<u8> = ons(&out).into_iter().filter(|(t, _)| *t > 1000).map(|(_, p)| p).collect();
        assert!(!after.is_empty() && after.iter().all(|p| *p == 64), "latch {latch}: E4 alone after it: {after:?}");
    }
    // a host's choke of every key on the channel is All Sound Off: the latched chord goes
    let input = [key(0, KB, 60), key_up(1000, KB, 60), cc(7000, KB, 120, 0.0)];
    let out = render(&mut arp_with(ArpSettings { latch: true, ..on_with(Mode::Up) }, SR), &bpm120(), playing(), &input, 5 * STEP, 512);
    assert_eq!(ons(&out), [(0, 60), (6000, 60)]);
}

#[test]
fn a_stop_inside_a_block_moves_the_clock_at_its_frame() {
    // a sixteenth arpeggio from beat 0 at 120 BPM; at frame 1000 the host stops, at 240 BPM: the
    // free clock goes on from the last step at the new tempo, a step at 3000, in one block or two
    let stop = TransportSegment::still(1000, 240.0);
    let one = starts(&mut Arp::new(on_with(Mode::Up)), &[(8000, vec![TransportSegment::moving(0, 0.0, 120.0), stop])], &[key(0, KB, 60)], 120.0);
    let two = starts(
        &mut Arp::new(on_with(Mode::Up)),
        &[(1000, vec![TransportSegment::moving(0, 0.0, 120.0)]), (7000, vec![TransportSegment::still(0, 240.0)])],
        &[key(0, KB, 60)],
        240.0,
    );
    assert_eq!(one, [(0, 0), (3000, 0), (6000, 0)]);
    assert_eq!(two, one);
}

#[test]
fn a_tempo_ramp_moves_the_grid_as_the_song_moves_however_blocks_are_cut() {
    // 120 BPM rising by 0.01 BPM a frame from beat 0: the first sixteenth's line is where the
    // song has moved a quarter of a beat, 120·d + 0.005·d² = 720 000, near frame 4971
    let run = |block: u32| starts(&mut Arp::new(on_with(Mode::Up)), &ramp_blocks(20_000, block, 120.0, 0.01), &[key(0, KB, 60)], 120.0);
    let steps = run(20_000);
    assert_eq!(steps[1].0, 4971, "{steps:?}");
    // each later line where the song has moved one more sixteenth
    for (k, (at, _)) in steps.iter().enumerate() {
        let d = *at as f64;
        let quarters = (120.0 * d + 0.005 * d * d) / (60.0 * 48_000.0);
        assert!((quarters * 4.0 - k as f64).abs() * 48_000.0 * 60.0 / (4.0 * (120.0 + 0.01 * d)) <= 0.5 + 1e-6, "step {k} at {at}");
    }
    for block in [1, 333, 4096] {
        assert_eq!(run(block), steps, "blocks of {block}");
    }
    // a ramp down that never reaches the next line: no step, and the note still ends
    let mut a = Arp::new(on_with(Mode::Up));
    let down = starts(&mut a, &ramp_blocks(48_000, 1000, 120.0, -0.05), &[key(0, KB, 60)], 120.0);
    assert_eq!(down, [(0, 0)]);
    assert_eq!(a.n_pending, 0, "its gate ended");
}

// ---- review 6365867980 ----

#[test]
fn a_release_of_every_note_on_a_key_ends_stacked_presses_and_a_midi_note_off_ends_one() {
    // C4 pressed twice on one channel by one sender, with two note ids
    let press = |at: i64, id: u32| (at, TimedEvent::note_on(0, KB, 0, id, 60, 0.8));
    let release = |at: i64, id: u32| (at, TimedEvent::note_off(0, KB, 0, id, 60));
    let any = release(7000, rawdawg_types::events::any_note_id(60));
    let out = render(&mut arp_with(on_with(Mode::Up), SR), &bpm120(), playing(), &[press(0, 1), press(10, 2), any], 5 * STEP, 512);
    assert_eq!(ons(&out), [(0, 60), (6000, 60)], "a host's release of every note on the key ends both presses");
    assert!(Voices::play(&out).silent());
    // MIDI's note-off (a pitch id) ends one MIDI press, the earliest: the other plays on
    let pid = rawdawg_types::events::pitch_note_id(60);
    let midi = release(7000, pid);
    let out = render(&mut arp_with(on_with(Mode::Up), SR), &bpm120(), playing(), &[press(0, pid), press(10, pid), midi], 5 * STEP, 512);
    assert_eq!(ons(&out).len(), 5);
}

#[test]
fn a_choke_after_its_key_is_up_still_cuts_the_step_it_plays() {
    // a full-gate step from frame 0, the key up at 100 (Latch off, pedal up), the choke of that
    // key's note at 200: the step is cut there, before its gate
    let input = [key(0, KB, 60), key_up(100, KB, 60), (200, TimedEvent::new(0, KB, 0, EventKind::NoteChoke { note_id: 61, pitch: 60 }))];
    let out = render(&mut arp_with(ArpSettings { gate: 1.0, ..on_with(Mode::Up) }, SR), &bpm120(), playing(), &input, 2 * STEP, 512);
    let own_ends: Vec<(i64, EventKind)> = out.iter().filter(|(_, e)| e.source == OWN && !e.kind.is_note_on()).map(|(t, e)| (*t, e.kind)).collect();
    assert!(matches!(own_ends.as_slice(), [(200, EventKind::NoteChoke { pitch: 60, .. })]), "{own_ends:?}");
    // another key's choke, or a choke of an id it does not have, cuts nothing
    for (id, pitch) in [(63, 62), (99, 60)] {
        let input = [key(0, KB, 60), key_up(100, KB, 60), (200, TimedEvent::new(0, KB, 0, EventKind::NoteChoke { note_id: id, pitch }))];
        let out = render(&mut arp_with(ArpSettings { gate: 1.0, ..on_with(Mode::Up) }, SR), &bpm120(), playing(), &input, 2 * STEP, 512);
        assert!(!out.iter().any(|(_, e)| matches!(e.kind, EventKind::NoteChoke { .. }) && e.source == OWN), "{id} {pitch}");
    }
}

#[test]
fn a_tempo_ramp_while_stopped_moves_the_free_clock_however_blocks_are_cut() {
    // stopped, 120 BPM rising by 0.01 BPM a frame, a key at 0: the next sixteenth where the clock
    // has gone a quarter of a beat, near frame 4971, in one block or cut at 3000 (where the host
    // reports 150 BPM)
    let still = |bpm: f64| vec![TransportSegment { tempo_ramp: 0.01, ..TransportSegment::still(0, bpm) }];
    let one = starts(&mut Arp::new(on_with(Mode::Up)), &[(8192, still(120.0))], &[key(0, KB, 60)], 120.0);
    let two = starts(&mut Arp::new(on_with(Mode::Up)), &[(3000, still(120.0)), (5192, still(150.0))], &[key(0, KB, 60)], 150.0);
    assert_eq!(one.iter().map(|(t, _)| *t).collect::<Vec<_>>(), [0, 4971]);
    assert_eq!(two, one);
    // and in blocks of any size, as long as the ramp goes on
    let per_frame = |n: u32, b: u32| (0..n.div_ceil(b)).map(|k| (b.min(n - k * b), still(120.0 + 0.01 * f64::from(k * b)))).collect::<Vec<_>>();
    for b in [1, 97, 1000] {
        assert_eq!(starts(&mut Arp::new(on_with(Mode::Up)), &per_frame(8192, b), &[key(0, KB, 60)], 120.0), one, "blocks of {b}");
    }
}

#[test]
fn a_full_release_log_counts_what_it_leaves_out() {
    // the adversarial pass on review 6420564261: the log holds two messages' worth a block; what
    // does not fit is counted, and a new block starts empty
    let mut arp = Arp::new(ArpSettings { latch: true, ..on_with(Mode::Up) });
    for k in 0..MAX_PRESSES {
        arp.keys.push(Press {
            source: EventSource::MidiDevice(k as u16),
            note_id: 1,
            pitch: 60,
            channel: 0,
            velocity: 0.5,
            held: false,
            order: k as u64,
            volume: None,
            unlatch: None,
        });
    }
    for _ in 0..5 {
        arp.log_releases(0, ArpReleaseBy::Panic, |_| true, |_| true, |_| false, |_| true);
    }
    let mut told = 0;
    arp.releases(&mut |_| told += 1);
    assert_eq!((told, arp.releases_lost()), (RELEASE_LOG, (5 * MAX_PRESSES - RELEASE_LOG) as u64));
    arp.clear_releases();
    let mut told = 0;
    arp.releases(&mut |_| told += 1);
    assert_eq!((told, arp.releases_lost()), (0, 0));
}
