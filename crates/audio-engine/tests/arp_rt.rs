//! T-ARP A13 with T-RT (CORE-09, ADR 0018): the arpeggiator's worst-case block runs without a
//! heap operation and within the output it prepared.

use rawdawg_audio_engine::arp::{Arp, ArpSettings, DEFAULT_INPUT_CAPACITY, MAX_KEYS, Mode, Rate, StepClock};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_transport::{TempoEntry, TempoMap};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use rawdawg_types::units::{SampleRate, Tick, UsPerQuarter};

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

const FRAMES: u32 = 8192;

fn run(arp: &mut Arp, input: &[TimedEvent], tempo: &TempoMap, rate: SampleRate, position: &mut i64) -> usize {
    let clock = StepClock::playing(FRAMES, *position, tempo, rate);
    let n = arp.run(input, &[], &clock).len();
    *position += i64::from(FRAMES);
    n
}

#[test]
fn the_worst_case_block_allocates_nothing_and_fits_its_output() {
    // the shortest step (1/32T) at the fastest tempo (400 BPM), the highest rate and the
    // largest block; Chord mode with every key over four octaves; a busy input beside it
    let rate = SampleRate(192_000);
    let tempo = TempoMap::new(vec![TempoEntry { tick: Tick(0), us_per_quarter: UsPerQuarter(150_000) }]).unwrap();
    let settings = ArpSettings { on: true, mode: Mode::Chord, rate: Rate::ThirtySecondTriplet, octaves: 4, gate: 1.0, latch: false };
    let mut arp = Arp::new(settings);
    arp.prepare_for(DEFAULT_INPUT_CAPACITY, FRAMES as usize, rate.as_f64());
    let keys: Vec<TimedEvent> = (0..MAX_KEYS as u8).map(|i| TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, u32::from(i) + 1, 24 + i, 0.8)).collect();
    let bends = |n: u32| -> Vec<TimedEvent> { (0..n).map(|i| TimedEvent::new(i * 2 % FRAMES, EventSource::MidiDevice(1), 0, EventKind::PitchBend { value: 0.1 })).collect() };
    let mut position = 0;
    run(&mut arp, &keys, &tempo, rate, &mut position);
    let busy = bends(3000);
    let (events, allocations) = measure_rt(|| (0..50).map(|_| run(&mut arp, &busy, &tempo, rate, &mut position)).sum::<usize>());
    assert_eq!(allocations, 0, "no heap operation on the audio thread");
    // every bend passes, and three or four steps of 32 notes and their note-offs a block
    assert!(events > 50 * (3000 + 3 * MAX_KEYS * 2), "{events}");
    assert_eq!(arp.overflows(), 0, "room for every step beside that input");
    assert_eq!(arp.dropped_steps(), 0);
    // a full stage of input: the bends pass, new notes wait for room (counted), every note
    // already sounding still ends, and nothing goes past what an instrument takes
    let full = bends(DEFAULT_INPUT_CAPACITY as u32);
    let mut counts: Vec<(usize, usize, usize)> = Vec::with_capacity(20);
    let ((), allocations) = measure_rt(|| {
        for _ in 0..20 {
            let clock = StepClock::playing(FRAMES, position, &tempo, rate);
            position += i64::from(FRAMES);
            let out = arp.run(&full, &[], &clock);
            counts.push((out.len(), out.iter().filter(|e| e.kind.is_note_on()).count(), out.iter().filter(|e| matches!(e.kind, EventKind::NoteOff { .. })).count()));
        }
    });
    assert_eq!(allocations, 0);
    assert!(counts.iter().all(|(n, _, _)| *n <= Arp::delivery_bound(DEFAULT_INPUT_CAPACITY)), "{counts:?}");
    assert!(counts[0].2 > 0, "the notes sounding when the flood came end: {counts:?}");
    assert!(counts.iter().all(|(_, ons, _)| *ons == 0), "no room for new notes: {counts:?}");
    assert!(arp.overflows() > 0, "refused notes are counted");
}
