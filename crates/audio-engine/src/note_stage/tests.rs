//! The note stage alone (CORE-09, T-NOTE): fed events by hand and by random performances, checked
//! against an instrument model that refuses stuck, stray and repeated notes.

use super::*;
use rawdawg_types::events::sort_events;
use std::collections::{BTreeMap, BTreeSet};

const KB: EventSource = EventSource::TypingKeyboard;
const DEV: EventSource = EventSource::MidiDevice(1);

/// An event at an absolute frame.
type Abs = (i64, TimedEvent);

fn key(at: i64, src: EventSource, pitch: u8) -> Abs {
    (at, TimedEvent::note_on(0, src, 0, u32::from(pitch), pitch, 0.8))
}

fn key_up(at: i64, src: EventSource, pitch: u8) -> Abs {
    (at, TimedEvent::note_off(0, src, 0, u32::from(pitch), pitch))
}

fn cc(at: i64, src: EventSource, cc: u8, value: f32) -> Abs {
    (at, TimedEvent::new(0, src, 0, EventKind::Control { cc, value }))
}

/// Run `input` through `stage` in blocks of the sizes `sizes` gives, as the engine does, checking
/// every block against the delivery bound. `migrate` says where a plan swap carries the stage.
fn render_with(stage: &mut NoteStage, input: &[Abs], takes_cc_123: bool, total: i64, sizes: &mut dyn FnMut() -> i64, migrate: &mut dyn FnMut() -> bool) -> Vec<Abs> {
    let mut input = input.to_vec();
    input.sort_by_key(|(t, _)| *t);
    let (mut at, mut next, mut out) = (0i64, 0usize, Vec::new());
    while at < total {
        let n = sizes().clamp(1, total - at);
        let mut block: Vec<TimedEvent> = Vec::new();
        while next < input.len() && input[next].0 < at + n {
            block.push(TimedEvent { frame: (input[next].0 - at) as u32, ..input[next].1 });
            next += 1;
        }
        sort_events(&mut block);
        if migrate() {
            let mut fresh = NoteStage::new();
            fresh.migrate_from(stage);
            *stage = fresh;
        }
        let mut sent = Vec::with_capacity(NoteStage::delivery_bound(block.len()));
        stage.run_into(&block, takes_cc_123, &mut sent);
        out.extend(sent.iter().map(|e| (at + i64::from(e.frame), TimedEvent { frame: 0, ..*e })));
        at += n;
    }
    out
}

fn render(stage: &mut NoteStage, input: &[Abs], takes_cc_123: bool, total: i64, block: i64) -> Vec<Abs> {
    render_with(stage, input, takes_cc_123, total, &mut || block, &mut || false)
}

fn note_offs(out: &[Abs]) -> Vec<(i64, u32)> {
    out.iter()
        .filter_map(|(t, e)| match e.kind {
            EventKind::NoteOff { note_id, .. } => Some((*t, note_id)),
            _ => None,
        })
        .collect()
}

/// What an instrument holds: a note-on must not reuse a sounding id, a note-off must end a
/// sounding note, and the ends a source, a channel or everything get are applied. A panic
/// (every source's all-notes-off, `Reset`) is followed in its frame by a note-off for each of the
/// stage's keys (a hosted plugin takes no panic): those end notes the panic already ended.
type Sounding = BTreeSet<(EventSource, u8, u32)>;

#[derive(Default)]
struct Instrument {
    sounding: Sounding,
    panicked: Option<(i64, Sounding)>,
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
                assert!(self.sounding.remove(&key) || after_panic, "stray note-off {e:?} at {at}");
            }
            // All Notes Off stays in the stage, which sends its sender's releases on that MIDI
            // channel instead: a hosted plugin would end every source's notes there (review
            // 6355865288). An instrument that takes it as the sender's release is passed
            // it, and the stage sends none of those notes another (review 6359260330)
            EventKind::Control { cc: 123, .. } if self.takes_cc_123 => self.sounding.retain(|(s, c, _)| !(*s == e.source && *c == e.channel)),
            EventKind::Control { cc: 123, .. } => panic!("CC 123 reached the instrument at {at}: {e:?}"),
            // All Sound Off ends every source's notes on its MIDI channel (as the native
            // instruments and a plugin taking MIDI do): the stage gave each of them its own
            // note-off before it, so none sounds here, and a later release of one is a stray
            // (review 6365889652: it would end another note on that key)
            EventKind::Control { cc: 120, .. } => {
                let left: Vec<_> = self.sounding.iter().filter(|(_, c, _)| *c == e.channel).collect();
                assert!(left.is_empty(), "CC 120 at {at} with keys of its channel still sounding: {left:?}");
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

/// A well-formed random performance for the release ledger: keys from five sources on four
/// MIDI channels over a narrow range of pitches (so pitches repeat across sources and channels),
/// now and then a burst of hundreds of keys at once (past the ledger's 512), the sustain pedal,
/// CC 120/121/123, pitch bend, cancellations and panics; then every key comes up and the pedals
/// lift. After a panic, the keys held then still come up in full when `late_key_ups`.
fn performance(seed: u64, total: i64, late_key_ups: bool) -> Vec<Abs> {
    let mut f = Fuzz { rng: seed.wrapping_mul(0xD1B5_4A32_D192_ED03) | 1 };
    let sources = [KB, DEV, EventSource::MidiDevice(2), EventSource::Transport, EventSource::Mouse];
    let mut held: BTreeMap<(EventSource, u8, u8), u32> = BTreeMap::new();
    let mut next_id = 1u32;
    let mut input = Vec::new();
    let mut t = 0i64;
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
            }
            153 if f.below(4) == 0 => {
                input.push(at(EventKind::AllNotesOff { source: None }));
                if !late_key_ups {
                    held.clear();
                }
            }
            _ => {}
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
    input
}

#[test]
fn every_release_is_kept_under_any_performance_partition_and_migration() {
    // N1-N3, N5, N6: whatever the performance (bursts past the ledger, repeated pitches,
    // controllers, the pedal, cancellations, panics with the keys' own key-ups after them or
    // not), however the blocks are cut and whenever a plan swap carries the stage: no note-off
    // of a note the instrument does not have, no id reused while sounding, every block within
    // the delivery bound, and nothing left sounding once every key is up
    let total = 20 * 48_000;
    let mut refused = 0;
    for seed in 1..=60u64 {
        let takes_cc_123 = seed % 2 == 0;
        let input = performance(seed, total, seed % 3 == 0);
        let (mut f, mut g) = (Fuzz { rng: seed | 1 }, Fuzz { rng: (seed << 8) | 1 });
        let mut stage = NoteStage::new();
        let out = render_with(&mut stage, &input, takes_cc_123, total, &mut || 1 + f.below(8192) as i64, &mut || g.below(15) == 0);
        let mut inst = Instrument { takes_cc_123, ..Instrument::default() };
        out.iter().for_each(|(t, e)| inst.apply(*t, e));
        assert!(inst.sounding.is_empty(), "seed {seed}: notes left sounding {:?}", inst.sounding);
        assert_eq!(stage.keys_held(), 0, "seed {seed}: nothing left in the ledger");
        refused += stage.refused();
    }
    assert!(refused > 0, "the bursts overflowed the ledger");
}

#[test]
fn the_same_events_come_out_of_any_block_partition() {
    let total = 12 * 48_000;
    for seed in 100..=120u64 {
        let input = performance(seed, total, false);
        let cut = |limit: u64, salt: u64| {
            let mut f = Fuzz { rng: (seed * 7919 + salt) | 1 };
            render_with(&mut NoteStage::new(), &input, false, total, &mut || 1 + f.below(limit) as i64, &mut || false)
        };
        assert!(cut(8192, 1) == cut(300, 2), "seed {seed}");
    }
}

#[test]
fn a_key_beyond_the_ledger_is_refused_with_its_key_up_however_late() {
    // N1, N3: 512 keys sound, the 513th is refused (counted, never sent); the others come up, and
    // its own key-up, in a later block with nothing held, reaches nothing: in a plugin that
    // addresses notes by key it could end another
    let n = LEDGER_KEYS as u32;
    let at = |k: u32| ((k / 128) as u8, k + 1, (k % 128) as u8);
    let mut input: Vec<Abs> = (0..=n).map(|k| (i64::from(k), TimedEvent::note_on(0, KB, at(k).0, at(k).1, at(k).2, 0.5))).collect();
    input.extend((0..n).map(|k| (2000, TimedEvent::note_off(0, KB, at(k).0, at(k).1, at(k).2))));
    input.push((9000, TimedEvent::note_off(0, KB, at(n).0, at(n).1, at(n).2)));
    let mut stage = NoteStage::new();
    let out = render(&mut stage, &input, true, 10_000, 512);
    assert_eq!(stage.take_refused(), 1);
    assert_eq!(stage.take_refused(), 0, "reported once");
    assert_eq!(out.iter().filter(|(_, e)| e.kind.is_note_on()).count(), LEDGER_KEYS);
    let offs = note_offs(&out);
    assert_eq!(offs.len(), LEDGER_KEYS);
    assert!(offs.iter().all(|(t, id)| *t == 2000 && *id != n + 1), "the refused key's key-up is not sent");
}

#[test]
fn each_way_to_give_a_key_up_releases_it_once_and_its_key_up_reaches_nothing() {
    // N2: a panic, the source's cancellation, its CC 123 and its CC 120 (an instrument that takes
    // no CC 123) each end C4 with its own note-off, at their frame; another sender's leave it
    let ev = |src: EventSource, kind: EventKind| (2000, TimedEvent::new(0, src, 0, kind));
    for (what, end, ends) in [
        ("panic", ev(DEV, EventKind::AllNotesOff { source: None }), true),
        ("reset", ev(DEV, EventKind::Reset), true),
        ("cancellation", ev(KB, EventKind::AllNotesOff { source: Some(KB) }), true),
        ("CC 123", cc(2000, KB, 123, 0.0), true),
        ("CC 120", cc(2000, KB, 120, 0.0), true),
        ("another source's cancellation", ev(DEV, EventKind::AllNotesOff { source: Some(DEV) }), false),
        ("another source's CC 123", cc(2000, DEV, 123, 0.0), false),
    ] {
        let out = render(&mut NoteStage::new(), &[key(100, KB, 60), end, key_up(9000, KB, 60)], false, 10_000, 512);
        assert_eq!(note_offs(&out), [(if ends { 2000 } else { 9000 }, 60)], "{what}");
    }
}

#[test]
fn a_cancellation_lifts_the_pedal_before_a_press_at_the_same_frame() {
    // review 6346498604 (1): device 2 holds the pedal on MIDI channel 1; at one frame it is
    // cancelled and device 1 (a lower source) presses the pedal: the lift the cancellation owes
    // reaches the instrument first and the press last, whatever their sources
    let (d1, d2) = (EventSource::MidiDevice(1), EventSource::MidiDevice(2));
    let pedal = |at: i64, src: EventSource, v: f32| (at, TimedEvent::new(0, src, 1, EventKind::Control { cc: 64, value: v }));
    let input = [pedal(0, d2, 1.0), (1000, TimedEvent::new(0, d2, 0, EventKind::AllNotesOff { source: Some(d2) })), pedal(1000, d1, 1.0)];
    let out = render(&mut NoteStage::new(), &input, true, 2000, 512);
    let at_1000: Vec<(EventSource, f32)> = out
        .iter()
        .filter_map(|(t, e)| match e.kind {
            EventKind::Control { cc: 64, value } if *t == 1000 && e.channel == 1 => Some((e.source, value)),
            _ => None,
        })
        .collect();
    assert_eq!(at_1000, [(d2, 0.0), (d1, 1.0)], "the lift, then the press");
}

#[test]
fn a_panic_lifts_every_pedal_passed_down() {
    let down = |ch: u8| (0, TimedEvent::new(0, KB, ch, EventKind::Control { cc: 64, value: 1.0 }));
    let input = [down(0), down(5), (700, TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None }))];
    let out = render(&mut NoteStage::new(), &input, true, 2000, 512);
    let lifts: Vec<(i64, u8)> = out.iter().filter(|(_, e)| matches!(e.kind, EventKind::Control { cc: 64, value } if value < 0.5)).map(|(t, e)| (*t, e.channel)).collect();
    assert_eq!(lifts, [(700, 0), (700, 5)]);
}

#[test]
fn all_sound_off_from_one_sender_retires_every_key_of_its_channel() {
    // review 6365889652 (2): A holds C4 on MIDI channel 0; B sends CC 120 there, which ends every
    // note of the channel in the instrument (the native ones, a plugin taking MIDI), then plays
    // C4 itself; A's key comes up, then B's. A's C4 leaves the ledger at the CC 120, with its own
    // note-off (for an instrument taking no controller): its key-up reaches nothing, where a
    // plugin addressing notes by key would end B's C4. B's C4 ends at B's key-up. Another
    // channel's key is left alone
    let a = KB;
    let b = DEV;
    let other = (0, TimedEvent::note_on(0, a, 1, 64, 64, 0.8));
    let input = [key(0, a, 60), other, cc(1000, b, 120, 0.0), key(2000, b, 60), key_up(3000, a, 60), key_up(4000, b, 60)];
    for takes_cc_123 in [false, true] {
        let out = render(&mut NoteStage::new(), &input, takes_cc_123, 5000, 256);
        let c4: Vec<(i64, &str, EventSource)> = out
            .iter()
            .filter_map(|(t, e)| match e.kind {
                EventKind::NoteOn { pitch: 60, .. } => Some((*t, "on", e.source)),
                EventKind::NoteOff { pitch: 60, .. } => Some((*t, "off", e.source)),
                _ => None,
            })
            .collect();
        assert_eq!(c4, [(0, "on", a), (1000, "off", a), (2000, "on", b), (4000, "off", b)], "takes CC 123 {takes_cc_123}");
        assert!(!out.iter().any(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. }) && e.channel == 1), "channel 1's key keeps sounding");
        assert!(out.iter().any(|(t, e)| *t == 1000 && matches!(e.kind, EventKind::Control { cc: 120, .. })), "the controller passes");
    }
}

#[test]
fn a_cancellation_or_a_panic_lifts_every_hold_pedal_its_presser_left_down() {
    // review 6365105478 (4): C4 held, sostenuto (and hold 2) pressed, C4 released: the pedal
    // holds it in an instrument that takes it, a hosted plugin taking MIDI included. The device
    // is then cancelled (or a panic comes) with the pedals down: the stage lifts each one it
    // passed down, from its presser, at that frame, so C4 ends with no later event
    for panic in [false, true] {
        let end = if panic {
            TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })
        } else {
            TimedEvent::new(0, DEV, 0, EventKind::AllNotesOff { source: Some(DEV) })
        };
        let input = [key(0, DEV, 60), cc(10, DEV, 66, 1.0), cc(12, DEV, 69, 1.0), key_up(20, DEV, 60), cc(30, KB, 66, 1.0), (700, end)];
        let out = render(&mut NoteStage::new(), &input, false, 2000, 512);
        let lifts: Vec<(i64, EventSource, u8)> = out
            .iter()
            .filter_map(|(t, e)| match e.kind {
                EventKind::Control { cc, value } if value < 0.5 => Some((*t, e.source, cc)),
                _ => None,
            })
            .collect();
        // the keyboard pressed sostenuto after the device: the pedal is the keyboard's now, which
        // a cancellation of the device leaves down and a panic lifts
        let want: Vec<(i64, EventSource, u8)> = if panic { vec![(700, KB, 66), (700, DEV, 69)] } else { vec![(700, DEV, 69)] };
        assert_eq!(lifts, want, "panic {panic}");
    }
    // Reset All Controllers lifts sustain and sostenuto in the instrument (RP-015), not hold 2:
    // the stage lifts hold 2 only
    let input =
        [cc(0, DEV, 64, 1.0), cc(0, DEV, 66, 1.0), cc(0, DEV, 69, 1.0), cc(10, DEV, 121, 0.0), (700, TimedEvent::new(0, DEV, 0, EventKind::AllNotesOff { source: Some(DEV) }))];
    let out = render(&mut NoteStage::new(), &input, false, 2000, 512);
    let lifts: Vec<u8> = out
        .iter()
        .filter_map(|(t, e)| matches!(e.kind, EventKind::Control { value, .. } if value < 0.5 && *t == 700).then_some(e.kind))
        .map(|k| if let EventKind::Control { cc, .. } = k { cc } else { 0 })
        .collect();
    assert_eq!(lifts, [69]);
}

#[test]
fn the_releases_a_controller_gives_take_its_place_among_its_frames_events() {
    // review 6365105478 (3): C4 held; at one frame its sender presses the pedal and sends CC 123,
    // in that order or the other. An instrument that takes no CC 123 gets C4's note-off where the
    // CC 123 stood: after the press (the pedal holds C4), or before it (C4 ends)
    for pedal_first in [true, false] {
        let (down, all_off) = (cc(100, KB, 64, 1.0), cc(100, KB, 123, 0.0));
        let input = if pedal_first { [key(0, KB, 60), down, all_off] } else { [key(0, KB, 60), all_off, down] };
        let out = render(&mut NoteStage::new(), &input, false, 1000, 512);
        let at_100: Vec<&str> = out
            .iter()
            .filter(|(t, _)| *t == 100)
            .map(|(_, e)| match e.kind {
                EventKind::NoteOff { .. } => "C4 off",
                EventKind::Control { cc: 64, .. } => "pedal down",
                _ => "other",
            })
            .collect();
        assert_eq!(at_100, if pedal_first { ["pedal down", "C4 off"] } else { ["C4 off", "pedal down"] }, "pedal first {pedal_first}");
    }
}

#[test]
fn the_delivery_bound_is_what_hosts_and_plugins_take_and_a_full_block_meets_it() {
    // a rack's stage: its capacity and the places it keeps for a panic of the whole graph and
    // for the releases owed from the last block
    let input = rawdawg_types::limits::EngineLimits::DEFAULT.max_scheduled_events_per_block as usize + crate::engine::STAGE_RESERVE;
    assert_eq!(NoteStage::delivery_bound(input), rawdawg_types::limits::MAX_BLOCK_EVENTS);
    // the most a block can owe: 512 keys and every hold pedal on 16 channels carried in, given
    // up; then as many attacks and pedal presses as fit, given up again and again within the block
    let down = |frame: u32| HOLD_PEDALS.into_iter().flat_map(move |cc| (0..16u8).map(move |ch| TimedEvent::new(frame, KB, ch, EventKind::Control { cc, value: 1.0 })));
    let chord = |frame: u32, base: u32| (0..LEDGER_KEYS as u32).map(move |k| TimedEvent::note_on(frame, KB, (k / 128) as u8, base + k, (k % 128) as u8, 0.5));
    let panic = |frame: u32| TimedEvent::new(frame, KB, 0, EventKind::AllNotesOff { source: None });
    let mut stage = NoteStage::new();
    let bound = NoteStage::delivery_bound(input);
    let mut out = Vec::with_capacity(bound);
    stage.run_into(&down(0).chain(chord(1, 1)).collect::<Vec<_>>(), false, &mut out);
    let mut block = vec![panic(0)];
    let mut round = 1;
    while block.len() + LEDGER_KEYS + 16 * HOLD_PEDALS.len() < input {
        block.extend(down(2 * round - 1).chain(chord(2 * round - 1, 1000 * round)));
        block.push(panic(2 * round));
        round += 1;
    }
    stage.run_into(&block, false, &mut out);
    // every attack and press twice (itself, its release), the carried ones once, the panics
    let panics = round as usize;
    assert_eq!(out.len(), 2 * (block.len() - panics) + panics + LEDGER_KEYS + 16 * HOLD_PEDALS.len());
    assert!(out.len() <= bound && out.len() + 1100 > bound, "{} of {bound}", out.len());
}

// ---- a sender's All Notes Off: one release, at the instrument that takes it ----

/// The native synth, a mono patch, fed `events` (absolute frames) in blocks of 256.
fn mono_synth(events: &[Abs], total: i64) -> Vec<f32> {
    use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, TransportView};
    use rawdawg_dsp::{AudioBlock, BusLayout};
    use rawdawg_synthesizer::{Layer, Patch, Synth, VoiceMode};
    const B: i64 = 256;
    let patch = Patch { voice_mode: VoiceMode::MonoRetrigger, layers: vec![Layer::basic(rawdawg_dsp::oscillator::BasicWave::Sine)], ..Patch::default() };
    let mut synth = Synth::new(patch);
    synth.prepare(&PrepareSpec::new(48_000.0, B as usize, BusLayout::Stereo)).unwrap();
    let transport = TransportView::stopped(48_000.0);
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
    // review 6359260330 (1): a mono patch, C4 then E4 held by one sender (with the pedal down, and
    // without), then its CC 123 while both are down. The native synth takes CC 123 as their
    // release together: with the pedal it holds E4, the note sounding (one note-off after
    // another, E4's first, would hand the voice to C4 and hold that); without it E4 ends. The
    // stage passes CC 123 to such an instrument and sends no note-off of its own for those keys;
    // to another (a hosted plugin) it sends each its note-off, oldest press first, which leaves a
    // mono instrument where the group's release does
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
            let out = render(&mut NoteStage::new(), &input, takes, T, 512);
            let at_cc: Vec<EventKind> = out.iter().filter(|(t, _)| *t == 12_000).map(|(_, e)| e.kind).collect();
            if takes {
                assert!(matches!(at_cc.as_slice(), [EventKind::Control { cc: 123, .. }]), "{what}: the CC 123 alone: {at_cc:?}");
            } else {
                assert!(
                    matches!(at_cc.as_slice(), [EventKind::NoteOff { pitch: 60, .. }, EventKind::NoteOff { pitch: 64, .. }]),
                    "{what}: C4's note-off, then E4's, no CC 123: {at_cc:?}"
                );
            }
            assert!(note_offs(&out).iter().all(|(t, _)| *t <= 12_000), "{what}: the key-ups after it reach nothing");
            let got = mono_synth(&out, T);
            let d = got.iter().zip(&direct).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
            assert!(d < 1e-6, "{what}: the synth sounds as when it gets the CC 123 itself (max diff {d})");
        }
    }
}

#[test]
fn a_key_known_only_by_its_pitch_is_released_on_its_own_midi_channel() {
    // review 6365021479 (1): C4 on MIDI channel 1, then C4 on channel 2, both without a note id,
    // from one sender; channel 2's comes up first. It ends channel 2's key, and channel 1's All
    // Notes Off then ends channel 1's (an instrument that takes no CC 123 gets its note-off)
    let c4 = |at: i64, ch: u8, on: bool| {
        let id = rawdawg_types::events::pitch_note_id(60);
        (at, if on { TimedEvent::note_on(0, DEV, ch, id, 60, 0.8) } else { TimedEvent::note_off(0, DEV, ch, id, 60) })
    };
    let mut all_off = cc(3000, DEV, 123, 0.0);
    all_off.1.channel = 1;
    let mut stage = NoteStage::new();
    let out = render(&mut stage, &[c4(0, 1, true), c4(100, 2, true), c4(2000, 2, false), all_off], false, 4000, 512);
    let offs: Vec<(i64, u8)> = out.iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteOff { .. })).map(|(t, e)| (*t, e.channel)).collect();
    assert_eq!(offs, [(2000, 2), (3000, 1)]);
    assert_eq!(stage.keys_held(), 0);
}

#[test]
fn a_choke_ends_its_key_as_a_note_off_does_and_one_after_its_key_is_up_goes_by_its_own_id() {
    let choke = |at: i64, pitch: u8| (at, TimedEvent::new(0, KB, 0, EventKind::NoteChoke { note_id: u32::from(pitch), pitch }));
    let mut stage = NoteStage::new();
    stage.set_receiver_keeps_note_ids(true);
    let out = render(&mut stage, &[key(0, KB, 60), choke(100, 60), key_up(200, KB, 60), choke(300, 62)], true, 1000, 512);
    let ends: Vec<(i64, EventKind)> = out.iter().filter(|(_, e)| !e.kind.is_note_on()).map(|(t, e)| (*t, e.kind)).collect();
    // the key-up after the choke reaches nothing; a choke of a key that is up goes on under its
    // own note id (the note may sound its release, or an arpeggiator play on: review 6404702383)
    assert_eq!(ends, [(100, EventKind::NoteChoke { note_id: 60, pitch: 60 }), (300, EventKind::NoteChoke { note_id: 62, pitch: 62 })]);
    assert_eq!(stage.keys_held(), 0);
    // one known only by its pitch could name another attack on its key: it goes nowhere
    let by_pitch = (300, TimedEvent::new(0, KB, 0, EventKind::NoteChoke { note_id: rawdawg_types::events::pitch_note_id(60), pitch: 60 }));
    let mut stage = NoteStage::new();
    let out = render(&mut stage, &[key(0, KB, 60), key_up(200, KB, 60), by_pitch], true, 1000, 512);
    assert!(!out.iter().any(|(_, e)| matches!(e.kind, EventKind::NoteChoke { .. })), "{out:?}");
}

#[test]
fn a_choke_after_its_key_is_up_reaches_only_an_instrument_that_keeps_note_ids() {
    // review 6404863106 (2): A's C4 (id 7) up, then B's C4; a late choke of A's id 7. An
    // instrument that takes notes by key (MIDI) would cut B's C4 with it: it gets nothing
    let b = EventSource::MidiDevice(2);
    let input = [
        (0, TimedEvent::note_on(0, KB, 0, 7, 60, 0.8)),
        (100, TimedEvent::note_off(0, KB, 0, 7, 60)),
        (200, TimedEvent::note_on(0, b, 0, 7, 60, 0.8)),
        (300, TimedEvent::new(0, KB, 0, EventKind::NoteChoke { note_id: 7, pitch: 60 })),
    ];
    for keeps in [false, true] {
        let mut stage = NoteStage::new();
        stage.set_receiver_keeps_note_ids(keeps);
        let out = render(&mut stage, &input, true, 1000, 512);
        let chokes: Vec<EventSource> = out.iter().filter(|(_, e)| matches!(e.kind, EventKind::NoteChoke { .. })).map(|(_, e)| e.source).collect();
        assert_eq!(chokes, if keeps { vec![KB] } else { vec![] }, "keeps ids {keeps}");
        assert_eq!(stage.keys_held(), 1, "B's C4 is held");
    }
}

#[test]
fn a_release_is_addressed_at_the_rack_as_at_the_instrument() {
    // review 6404863106 (3): C4 with id 42; a choke of D4 with id 42 names no note: C4 stays
    // held, and the choke is not made one of C4
    let c4 = (0, TimedEvent::note_on(0, KB, 0, 42, 60, 0.8));
    for kind in [EventKind::NoteChoke { note_id: 42, pitch: 62 }, EventKind::NoteOff { note_id: 42, pitch: 62 }] {
        let mut stage = NoteStage::new();
        stage.set_receiver_keeps_note_ids(true);
        let out = render(&mut stage, &[c4, (100, TimedEvent::new(0, KB, 0, kind))], true, 1000, 512);
        assert_eq!(stage.keys_held(), 1, "{kind:?}: C4 is still held");
        assert!(!out.iter().any(|(_, e)| matches!(e.kind, EventKind::NoteChoke { pitch: 60, .. } | EventKind::NoteOff { pitch: 60, .. })), "{kind:?}: {out:?}");
    }
    // one of every note on C4 (a CLAP host's wildcard) ends both presses there, each by its id;
    // a pitch id (MIDI) the earliest
    let any = rawdawg_types::events::any_note_id(60);
    let presses = [(0, TimedEvent::note_on(0, KB, 0, 1, 60, 0.8)), (10, TimedEvent::note_on(0, KB, 0, 2, 60, 0.8)), (20, TimedEvent::note_on(0, KB, 0, 3, 62, 0.8))];
    for choke in [true, false] {
        let kind = if choke { EventKind::NoteChoke { note_id: any, pitch: 60 } } else { EventKind::NoteOff { note_id: any, pitch: 60 } };
        let mut stage = NoteStage::new();
        let out = render(&mut stage, &[presses[0], presses[1], presses[2], (100, TimedEvent::new(0, KB, 0, kind))], true, 1000, 512);
        let ends: Vec<EventKind> = out.iter().filter(|(t, _)| *t == 100).map(|(_, e)| e.kind).collect();
        let want = |id| if choke { EventKind::NoteChoke { note_id: id, pitch: 60 } } else { EventKind::NoteOff { note_id: id, pitch: 60 } };
        assert_eq!(ends, [want(1), want(2)], "choke {choke}");
        assert_eq!(stage.keys_held(), 1, "D4 stays");
    }
    let mut stage = NoteStage::new();
    let pid = rawdawg_types::events::pitch_note_id(60);
    let out = render(&mut stage, &[presses[0], presses[1], (100, TimedEvent::note_off(0, KB, 0, pid, 60))], true, 1000, 512);
    let ends: Vec<EventKind> = out.iter().filter(|(t, _)| *t == 100).map(|(_, e)| e.kind).collect();
    assert_eq!(ends, [EventKind::NoteOff { note_id: 1, pitch: 60 }]);
}

#[test]
fn a_release_of_every_note_on_a_key_goes_whole_to_an_instrument_that_takes_it() {
    // review 6405504064 (3): the instrument ends its sender's notes on the key itself, those
    // whose keys are up too (a latched arpeggio): the stage retires its keys there and passes it
    // on once. Another key, or another sender's C4, stays
    let any = rawdawg_types::events::any_note_id(60);
    let input = [
        (0, TimedEvent::note_on(0, KB, 0, 1, 60, 0.8)),
        (10, TimedEvent::note_on(0, KB, 0, 2, 60, 0.8)),
        (20, TimedEvent::note_on(0, KB, 0, 3, 62, 0.8)),
        (30, TimedEvent::note_on(0, EventSource::MidiDevice(2), 0, 4, 60, 0.8)),
        (100, TimedEvent::new(0, KB, 0, EventKind::NoteChoke { note_id: any, pitch: 60 })),
    ];
    let mut stage = NoteStage::new();
    stage.set_receiver_takes_wildcards(true);
    let out = render(&mut stage, &input, true, 1000, 512);
    let at_100: Vec<EventKind> = out.iter().filter(|(t, _)| *t == 100).map(|(_, e)| e.kind).collect();
    assert_eq!(at_100, [EventKind::NoteChoke { note_id: any, pitch: 60 }]);
    assert_eq!(stage.keys_held(), 2, "D4 and the other sender's C4");
    // with no key held there it still goes: the instrument may sound notes of it
    let mut stage = NoteStage::new();
    stage.set_receiver_takes_wildcards(true);
    let out = render(&mut stage, &[input[0], (50, TimedEvent::note_off(0, KB, 0, 1, 60)), input[4]], true, 1000, 512);
    assert!(out.iter().any(|(t, e)| *t == 100 && e.kind == EventKind::NoteChoke { note_id: any, pitch: 60 }), "{out:?}");
}

#[test]
fn a_release_of_a_note_id_on_any_key_reaches_every_press_with_it() {
    // review 6426295402: id 42 on C4 and on D4, id 7 on E4. A release of id 42 on no key
    // (`ANY_KEY`) ends both presses with it: an instrument that needs concrete addresses gets
    // a note-off (or choke) of each, one that takes wildcards the release once. E4 stays
    use rawdawg_types::events::ANY_KEY;
    let presses = [(0, TimedEvent::note_on(0, KB, 0, 42, 60, 0.8)), (10, TimedEvent::note_on(0, KB, 0, 42, 62, 0.8)), (20, TimedEvent::note_on(0, KB, 0, 7, 64, 0.8))];
    for choke in [false, true] {
        let kind = |id, pitch| if choke { EventKind::NoteChoke { note_id: id, pitch } } else { EventKind::NoteOff { note_id: id, pitch } };
        for takes in [false, true] {
            let mut stage = NoteStage::new();
            stage.set_receiver_takes_wildcards(takes);
            let out = render(&mut stage, &[presses[0], presses[1], presses[2], (100, TimedEvent::new(0, KB, 0, kind(42, ANY_KEY)))], true, 1000, 512);
            let ends: Vec<EventKind> = out.iter().filter(|(t, _)| *t == 100).map(|(_, e)| e.kind).collect();
            let want = if takes { vec![kind(42, ANY_KEY)] } else { vec![kind(42, 60), kind(42, 62)] };
            assert_eq!(ends, want, "choke {choke}, takes wildcards {takes}");
            assert_eq!(stage.keys_held(), 1, "choke {choke}, takes wildcards {takes}: E4 stays");
        }
    }
    // an instrument that keeps note ids (a hosted CLAP plugin) takes a choke of the id whole: it
    // also reaches the notes of it whose keys are up already; a note-off reaches the held keys
    for choke in [false, true] {
        let kind = |id, pitch| if choke { EventKind::NoteChoke { note_id: id, pitch } } else { EventKind::NoteOff { note_id: id, pitch } };
        let mut stage = NoteStage::new();
        stage.set_receiver_keeps_note_ids(true);
        let up = (50, TimedEvent::note_off(0, KB, 0, 42, 62));
        let out = render(&mut stage, &[presses[0], presses[1], presses[2], up, (100, TimedEvent::new(0, KB, 0, kind(42, ANY_KEY)))], true, 1000, 512);
        let ends: Vec<EventKind> = out.iter().filter(|(t, _)| *t == 100).map(|(_, e)| e.kind).collect();
        let want = if choke { vec![kind(42, ANY_KEY)] } else { vec![kind(42, 60)] };
        assert_eq!(ends, want, "choke {choke}, a receiver that keeps note ids");
        assert_eq!(stage.keys_held(), 1, "choke {choke}: E4 stays");
    }
}
