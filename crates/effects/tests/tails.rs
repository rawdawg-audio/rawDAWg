//! T-FX tails: what each effect reports, against how long it rings once its input stops.

use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Tail, TransportView};
use rawdawg_dsp::rng::DeterministicRng;
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_effects::{delay, distortion, eq, modulation, reverb, spectral};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_types::ParamId;

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

const SR: f64 = 48_000.0;
/// A second of input at full scale.
const INPUT: usize = 48_000;
/// Silence: 60 dB under it.
const SILENT: f32 = 1e-3;

/// Frames from the end of the input to the last one that is not silent, its latency left out, and
/// the tail it reported.
fn ring(type_id: &str, settings: &[(&str, f64)], tempo: f64, input: impl Fn(usize) -> f32, limit: usize) -> (usize, Tail) {
    let mut p = rawdawg_effects::make_effect(type_id, None).unwrap();
    for (key, value) in settings {
        let d = p.descriptors().iter().find(|d| d.key == *key).copied().unwrap_or_else(|| panic!("{type_id}: {key}"));
        assert!(p.set_param(ParamId(d.id.0), d.to_normalized(*value)));
    }
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let transport = TransportView { tempo_bpm: tempo, ..TransportView::stopped(SR) };
    let (mut pos, mut last) = (0usize, INPUT);
    let mut tail = Tail::None;
    while pos < INPUT + limit {
        let x: [f32; 256] = std::array::from_fn(|i| if pos + i < INPUT { input(pos + i) } else { 0.0 });
        let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
        let inputs: [&[f32]; 2] = [&x, &x];
        let mut outputs: [&mut [f32]; 2] = [&mut l, &mut r];
        p.process(&mut ProcessContext { audio: AudioBlock { frames: 256, inputs: &inputs, outputs: &mut outputs, sidechain: &[] }, events: &[], transport: &transport });
        if let Some(i) = l.iter().zip(&r).rposition(|(a, b)| a.abs().max(b.abs()) > SILENT) {
            last = last.max(pos + i + 1);
        }
        pos += 256;
        if pos <= INPUT + 256 {
            tail = p.tail();
        }
    }
    ((last - INPUT).saturating_sub(p.latency_frames() as usize), tail)
}

type Settings<'a> = &'a [(&'a str, f64)];

/// How long an effect rings after noise and after a low tone cut off in the middle, whichever is
/// longer, and the tail it reports, in frames. None with a tail it does not put a number on.
fn measured(type_id: &str, settings: &[(&str, f64)], tempo: f64) -> Option<(usize, usize)> {
    let mut rng = DeterministicRng::new(0x7A11, 1);
    let noise: Vec<f32> = (0..INPUT).map(|_| rng.bipolar_f32()).collect();
    let tone = |i: usize| (std::f32::consts::TAU * 50.25 * i as f32 / SR as f32).sin();
    let reported = match ring(type_id, settings, tempo, |i| noise[i], 256).1 {
        Tail::None => 0,
        Tail::Frames(n) => n as usize,
        Tail::Unknown | Tail::Infinite => return None,
    };
    let limit = (reported * 3 / 2 + SR as usize).min(12 * SR as usize);
    let rings = ring(type_id, settings, tempo, |i| noise[i], limit).0.max(ring(type_id, settings, tempo, tone, limit).0);
    Some((rings, reported))
}

/// Settings of every kind: near the defaults, at the ends of the ranges and anywhere between.
fn random_settings(type_id: &str, k: usize, rng: &mut DeterministicRng) -> Vec<(&'static str, f64)> {
    let p = rawdawg_effects::make_effect(type_id, None).unwrap();
    let setting = |d: &rawdawg_types::ParamDescriptor, rng: &mut DeterministicRng| {
        let (r, any) = (rng.unit_f32(), rng.unit_f32());
        let normalized = match k % 3 {
            0 => any,
            1 if r < 0.3 => 0.0,
            1 if r < 0.6 => 1.0,
            1 => any,
            _ if r < 0.6 => d.default_normalized,
            _ => any,
        };
        // the shimmer has tests of its own (issue #184)
        if d.key == "mode" && type_id == reverb::TYPE_ID { f64::from(k as u32 % 5) } else { d.to_physical(normalized) }
    };
    p.descriptors().iter().map(|d| (d.key, setting(d, rng))).collect()
}

#[test]
fn no_effect_rings_past_the_tail_it_reports() {
    // issue #185: a host may stop an effect once its tail is over
    let mut rng = DeterministicRng::new(0x7A11, 2);
    let mut cases = Vec::new();
    for info in rawdawg_effects::CATALOG.iter().filter(|e| e.listed) {
        cases.extend(rawdawg_effects::presets(info.type_id).iter().map(|p| (info.type_id, p.values.to_vec(), 120.0)));
        cases.extend((0..6).map(|k| (info.type_id, random_settings(info.type_id, k, &mut rng), rng.range_f64(50.0, 200.0))));
    }
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(8);
    let finite: usize = std::thread::scope(|s| {
        let cases = &cases;
        let work = |t: usize| {
            let mut finite = 0;
            for (type_id, settings, tempo) in cases.iter().skip(t).step_by(threads) {
                if let Some((rings, reported)) = measured(type_id, settings, *tempo) {
                    assert!(rings <= reported, "{type_id} at {tempo:.0} BPM rings for {rings} frames, reports {reported}: {settings:?}");
                    finite += 1;
                }
            }
            finite
        };
        let workers: Vec<_> = (0..threads).map(|t| s.spawn(move || work(t))).collect();
        workers.into_iter().map(|w| w.join().unwrap()).sum()
    });
    assert!(finite * 10 > cases.len() * 8, "most report a number: {finite} of {}", cases.len());
}

#[test]
fn the_tail_is_as_long_as_the_settings_make_it_ring() {
    // issue #185: these reported less than they rang; no more than a few times as much either, for
    // a host that waits for it
    let driven = [("band0.drive", 14.0), ("low_x", 60.0)];
    let shaped = [("mode", 1.0), ("decay", 1.0), ("mix", 100.0), ("damp", 20_000.0), ("lowcut", 20.0), ("shape0", 2.0), ("shape1", 2.0), ("shape2", 2.0), ("shape3", 2.0)];
    // one tap, so that no margin for the others' gains hides a loop taken as too short
    let offset_taps = [
        ("mode", 3.0),
        ("time", 500.0),
        ("feedback", 40.0),
        ("offset", -50.0),
        ("mix", 100.0),
        ("damp", 20_000.0),
        ("highpass", 20.0),
        ("tap0.time", 1.0),
        ("tap0.gain", 0.0),
        ("tap0.pan", -1.0),
        ("tap1.on", 0.0),
        ("tap2.on", 0.0),
        ("tap3.on", 0.0),
    ];
    let cases: [(&str, Settings, f64); 11] = [
        (delay::TYPE_ID, &[("sync", 12.0), ("time", 20.0), ("feedback", 40.0)], 120.0),
        // as long at half the tempo with half the division: the host's tempo counts
        (delay::TYPE_ID, &[("sync", 9.0), ("time", 20.0), ("feedback", 40.0)], 60.0),
        (delay::TYPE_ID, &[("mode", 2.0), ("time", 300.0), ("feedback", 35.0), ("drive", 12.0)], 120.0),
        (delay::TYPE_ID, &offset_taps, 120.0),
        (reverb::TYPE_ID, &shaped, 120.0),
        (reverb::TYPE_ID, &[("mode", 3.0), ("decay", 0.1), ("size", 200.0), ("diffusion", 100.0)], 120.0),
        (spectral::TYPE_ID, &[("blur", 100.0)], 120.0),
        (eq::TYPE_ID, &[("band0.kind", 5.0), ("band0.freq", 30.0), ("band0.q", 18.0), ("band1.on", 0.0)], 120.0),
        (distortion::single::TYPE_ID, &[("output", 12.0)], 120.0),
        (distortion::multiband::TYPE_ID, &driven, 120.0),
        (modulation::phaser::TYPE_ID, &[("depth", 0.0), ("center", 200.0), ("stages", 5.0), ("feedback", 90.0)], 120.0),
    ];
    for (type_id, settings, tempo) in cases {
        let (rings, reported) = measured(type_id, settings, tempo).unwrap();
        assert!(rings <= reported && reported < rings * 5, "{type_id} rings for {rings} frames, reports {reported}: {settings:?}");
    }
    // tape drive is gain in the loop: with this much the echoes go on, and no number would do
    assert_eq!(measured(delay::TYPE_ID, &[("mode", 2.0), ("feedback", 60.0), ("drive", 12.0)], 120.0), None);
    // nor for a strong shimmer, whose return can outlast the decay
    assert_eq!(measured(reverb::TYPE_ID, &[("mode", 5.0), ("shimmer_amount", 70.0)], 120.0), None);
    // nothing switched on, nothing rings
    assert_eq!(measured(eq::TYPE_ID, &[("band0.on", 0.0), ("band1.on", 0.0)], 120.0), Some((0, 0)));
}

#[test]
fn the_tail_is_worked_out_without_allocating() {
    // hosts ask for it on the audio thread
    for info in rawdawg_effects::CATALOG.iter().filter(|e| e.listed) {
        let p = rawdawg_effects::make_effect(info.type_id, None).unwrap();
        let (_, allocs) = measure_rt(|| p.tail());
        assert_eq!(allocs, 0, "{}", info.type_id);
    }
}
