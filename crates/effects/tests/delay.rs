//! T-FX delay: echo timing/feedback, tempo sync, ping-pong, multitap, reverse latency, tape bounds.

use rawdawg_dsp::math::peak;
use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, TransportView};
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_effects::delay::{self, Delay};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_types::ParamId;

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

const SR: f64 = 48_000.0;

fn run_t(p: &mut dyn Processor, left: &[f32], right: &[f32], bpm: f64) -> (Vec<f32>, Vec<f32>) {
    let n = left.len();
    let mut out_l = vec![0.0f32; n];
    let mut out_r = vec![0.0f32; n];
    let transport = TransportView { tempo_bpm: bpm, ..TransportView::stopped(SR) };
    let mut pos = 0;
    while pos < n {
        let frames = 256.min(n - pos);
        let inputs: [&[f32]; 2] = [&left[pos..pos + frames], &right[pos..pos + frames]];
        let (ol, orr) = (&mut out_l[pos..pos + frames], &mut out_r[pos..pos + frames]);
        let mut outputs: [&mut [f32]; 2] = [ol, orr];
        let mut ctx = ProcessContext { audio: AudioBlock { frames, inputs: &inputs, outputs: &mut outputs, sidechain: &[] }, events: &[], transport: &transport };
        p.process(&mut ctx);
        pos += frames;
    }
    (out_l, out_r)
}

fn prepared() -> Box<dyn Processor> {
    let mut p = rawdawg_effects::make_effect(delay::TYPE_ID, None).unwrap();
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    p
}

fn set(p: &mut dyn Processor, id: u32, phys: f64) {
    let d = p.descriptors().iter().find(|x| x.id.0 == id).copied().unwrap();
    assert!(p.set_param(ParamId(id), d.to_normalized(phys)), "param {id}");
}

/// A 2 ms burst at the start of an otherwise silent buffer.
fn burst(n: usize, amp: f32) -> Vec<f32> {
    (0..n).map(|i| if i < 96 { amp * (std::f32::consts::TAU * 1000.0 * i as f32 / SR as f32).sin() } else { 0.0 }).collect()
}

fn window_peak(buf: &[f32], center: usize, half: usize) -> f32 {
    peak(&buf[center.saturating_sub(half)..(center + half).min(buf.len())])
}

fn clean(p: &mut dyn Processor) {
    set(p, delay::P_DAMP, 20_000.0);
    set(p, delay::P_HIGHPASS, 20.0);
    set(p, delay::P_OFFSET, 0.0);
    set(p, delay::P_MIX, 100.0);
}

#[test]
fn stereo_delay_echoes_at_the_set_time_and_decays_by_the_feedback() {
    let mut p = prepared();
    clean(p.as_mut());
    set(p.as_mut(), delay::P_MODE, 0.0);
    set(p.as_mut(), delay::P_TIME, 250.0);
    set(p.as_mut(), delay::P_FEEDBACK, 50.0);
    let x = burst(72_000, 0.2);
    let (l, r) = run_t(p.as_mut(), &x, &x, 120.0);
    let e1 = window_peak(&l, 12_000 + 48, 200);
    let e2 = window_peak(&l, 24_000 + 48, 200);
    let e3 = window_peak(&l, 36_000 + 48, 200);
    assert!(e1 > 0.15, "first echo at 250 ms: {e1}");
    assert!((e2 / e1 - 0.5).abs() < 0.06, "feedback 50 %: {}", e2 / e1);
    assert!((e3 / e2 - 0.5).abs() < 0.08, "{}", e3 / e2);
    assert!(peak(&l[2_000..11_000]) < 1e-3, "silence between burst and echo");
    assert_eq!(l, r, "equal channels in stereo mode with no offset");
    // a positive offset delays the right channel further
    set(p.as_mut(), delay::P_OFFSET, 20.0);
    p.reset();
    let (l2, r2) = run_t(p.as_mut(), &x, &x, 120.0);
    assert!(window_peak(&l2, 12_000 + 48, 200) > 0.15 && window_peak(&r2, 12_000 + 48, 100) < 0.02, "R delayed by 20 %");
    assert!(window_peak(&r2, 14_400 + 48, 200) > 0.15);
    assert_eq!(p.latency_frames(), 0);
}

#[test]
fn tempo_sync_follows_the_transport_tempo() {
    let mut p = prepared();
    clean(p.as_mut());
    set(p.as_mut(), delay::P_FEEDBACK, 0.0);
    set(p.as_mut(), delay::P_SYNC, 9.0); // 1/4
    let x = burst(60_000, 0.2);
    let (l, _) = run_t(p.as_mut(), &x, &x, 120.0);
    assert!(window_peak(&l, 24_000 + 48, 200) > 0.15, "quarter at 120 BPM = 500 ms");
    assert!(window_peak(&l, 16_000, 400) < 1e-3);
    p.reset();
    let (l, _) = run_t(p.as_mut(), &x, &x, 90.0);
    assert!(window_peak(&l, 32_000 + 48, 200) > 0.15, "quarter at 90 BPM = 667 ms");
    let d = p.as_any_mut().downcast_mut::<Delay>().unwrap();
    assert!((d.base_time_ms(120.0) - 500.0).abs() < 1e-3);
    set(p.as_mut(), delay::P_SYNC, 8.0); // 1/8 dotted = 375 ms at 120
    let d = p.as_any_mut().downcast_mut::<Delay>().unwrap();
    assert!((d.base_time_ms(120.0) - 375.0).abs() < 1e-3);
}

#[test]
fn ping_pong_alternates_channels_and_multitap_places_taps() {
    let mut p = prepared();
    clean(p.as_mut());
    set(p.as_mut(), delay::P_MODE, 1.0);
    set(p.as_mut(), delay::P_TIME, 200.0);
    set(p.as_mut(), delay::P_FEEDBACK, 70.0);
    let x = burst(60_000, 0.2);
    let (l, r) = run_t(p.as_mut(), &x, &x, 120.0);
    let (t1, t2) = (9_600 + 48, 19_200 + 48);
    assert!(window_peak(&l, t1, 200) > 0.1 && window_peak(&r, t1, 150) < 0.01, "first repeat left only: L {} R {}", window_peak(&l, t1, 200), window_peak(&r, t1, 150));
    assert!(window_peak(&r, t2, 200) > 0.05 && window_peak(&l, t2, 150) < 0.01, "second repeat right only");
    // multitap: taps at 0.25× and 0.5× of 400 ms, −6 and −12 dB, centre pan
    let mut m = prepared();
    clean(m.as_mut());
    set(m.as_mut(), delay::P_MODE, 3.0);
    set(m.as_mut(), delay::P_TIME, 400.0);
    set(m.as_mut(), delay::P_FEEDBACK, 0.0);
    for t in 0..delay::MAX_TAPS {
        set(m.as_mut(), delay::tap_param(t, delay::T_ON), if t < 2 { 1.0 } else { 0.0 });
        set(m.as_mut(), delay::tap_param(t, delay::T_PAN), 0.0);
    }
    set(m.as_mut(), delay::tap_param(0, delay::T_TIME), 0.25);
    set(m.as_mut(), delay::tap_param(0, delay::T_GAIN), -6.0);
    set(m.as_mut(), delay::tap_param(1, delay::T_TIME), 0.5);
    set(m.as_mut(), delay::tap_param(1, delay::T_GAIN), -12.0);
    let (l, r) = run_t(m.as_mut(), &x, &x, 120.0);
    let a = window_peak(&l, 4_800 + 48, 200);
    let b = window_peak(&l, 9_600 + 48, 200);
    assert!(a > 0.05 && b > 0.02, "taps present: {a} {b}");
    assert!((20.0 * (b / a).log10() + 6.0).abs() < 1.0, "tap gains 6 dB apart: {}", 20.0 * (b / a).log10());
    assert!(window_peak(&l, 7_200, 1_000) < 1e-3, "nothing between the taps");
    assert!((window_peak(&r, 4_800 + 48, 200) - a).abs() < 0.01, "centre pan");
}

/// One click after half a second, through a delay of these settings at `bpm`: where its echoes come
/// on each side, in ms after it, with their levels.
fn echoes(settings: &[(u32, f64)], bpm: f64, seconds: usize) -> [Vec<(f64, f32)>; 2] {
    let mut p = prepared();
    clean(p.as_mut());
    for (id, value) in [(delay::P_FEEDBACK, 0.0), (delay::P_WOW_DEPTH, 0.0)].iter().chain(settings) {
        set(p.as_mut(), *id, *value);
    }
    p.reset();
    let click = 24_000;
    let x: Vec<f32> = (0..click + seconds * 48_000).map(|i| if i == click { 1.0 } else { 0.0 }).collect();
    let (l, r) = run_t(p.as_mut(), &x, &x, bpm);
    [l, r].map(|y| y.iter().enumerate().skip(click).filter(|(_, v)| v.abs() > 0.2).map(|(i, v)| ((i - click) as f64 / 48.0, *v)).collect())
}

#[test]
fn a_synced_echo_lands_on_its_note_at_every_tempo() {
    // issue #194: from 1/1 at 120 BPM down, the echo came after two seconds
    const WHOLE: f64 = 13.0;
    const HALF: f64 = 12.0;
    for (sync, bpm, ms) in [(WHOLE, 120.0, 2_000.0), (WHOLE, 100.0, 2_400.0), (WHOLE, 60.0, 4_000.0), (WHOLE, 20.0, 12_000.0), (HALF, 50.0, 2_400.0)] {
        for mode in [0.0, 1.0, 2.0] {
            let [l, r] = echoes(&[(delay::P_MODE, mode), (delay::P_SYNC, sync)], bpm, 13);
            assert!(l.len() == 1 && l[0].0 == ms && l[0].1 > 0.99, "mode {mode}, {bpm} BPM: {l:?}, want {ms} ms");
            assert!(mode == 1.0 || r == l, "mode {mode}, {bpm} BPM: {r:?}");
        }
    }
    // with the right side half as late again
    let [l, r] = echoes(&[(delay::P_SYNC, WHOLE), (delay::P_OFFSET, 50.0)], 20.0, 19);
    assert!(l.len() == 1 && l[0].0 == 12_000.0 && r.len() == 1 && r[0].0 == 18_000.0, "{l:?} {r:?}");
}

#[test]
fn every_tap_plays_where_the_canvas_shows_it() {
    // issue #193: the taps later than 2.6 seconds all played together
    let taps = |base: (u32, f64)| -> Vec<(u32, f64)> {
        let mut settings = vec![(delay::P_MODE, 3.0), base];
        for t in 0..delay::MAX_TAPS {
            settings.push((delay::tap_param(t, delay::T_ON), if t < 4 { 1.0 } else { 0.0 }));
            settings.push((delay::tap_param(t, delay::T_PAN), 0.0));
            settings.push((delay::tap_param(t, delay::T_GAIN), 0.0));
            settings.push((delay::tap_param(t, delay::T_TIME), (t as f64 + 1.0).min(4.0)));
        }
        settings
    };
    for (base, bpm, ms) in [((delay::P_TIME, 1_000.0), 120.0, 1_000.0), ((delay::P_TIME, 2_000.0), 120.0, 2_000.0), ((delay::P_SYNC, 13.0), 20.0, 12_000.0)] {
        let [l, r] = echoes(&taps(base), bpm, (ms / 250.0) as usize + 1);
        let all = (1..=4).zip(&l).all(|(k, (at, level))| (at - f64::from(k) * ms).abs() < 0.1 && *level > 0.9);
        assert!(l.len() == 4 && all && l == r, "base {ms} ms: {l:?}");
    }
}

#[test]
fn reverse_plays_whole_notes_backwards_at_slow_tempos() {
    // issue #194: 1/1 at 60 BPM is four seconds; and the echoes of its feedback, two segments on
    let (n, fb) = (4 * 48_000, 0.5);
    let mut p = prepared();
    clean(p.as_mut());
    for (id, value) in [(delay::P_MODE, 4.0), (delay::P_SYNC, 13.0), (delay::P_FEEDBACK, 50.0)] {
        set(p.as_mut(), id, value);
    }
    p.reset();
    let x: Vec<f32> = (0..4 * n).map(|i| if i < n + n / 2 { 0.5 * (i as f32 * 0.01).sin() + i as f32 * 1e-6 } else { 0.0 }).collect();
    let (l, _) = run_t(p.as_mut(), &x, &x, 60.0);
    let mut kept = x.clone();
    for i in 0..4 * n {
        // the same place from the end of the segment before this one
        let before = if i < n { 0.0 } else { kept[(i / n) * n - 1 - i % n] };
        kept[i] += fb * before;
        assert!((l[i] - before).abs() < 1e-5, "sample {i}: {} not {before}", l[i]);
    }
    // chosen again after another mode, it starts with a silent segment, not with what that played
    let n = 48_000;
    let mut p = prepared();
    clean(p.as_mut());
    set(p.as_mut(), delay::P_TIME, 1_000.0);
    for (mode, frames) in [(4.0, 2 * n + n / 2), (0.0, n)] {
        set(p.as_mut(), delay::P_MODE, mode);
        run_t(p.as_mut(), &x[..frames], &x[..frames], 120.0);
    }
    set(p.as_mut(), delay::P_MODE, 4.0);
    let (l, _) = run_t(p.as_mut(), &x[..n + 100], &x[..n + 100], 120.0);
    let (first, next) = (l.iter().position(|v| *v != 0.0), (0..100).map(|i| (l[n + i] - x[n - 1 - i]).abs()).fold(0.0, f32::max));
    assert!(first >= Some(n) && next < 1e-5, "sound from {first:?}, {next} off");
}

#[test]
fn reverse_plays_segments_backwards_and_reports_its_latency() {
    let mut p = prepared();
    clean(p.as_mut());
    set(p.as_mut(), delay::P_MODE, 4.0);
    set(p.as_mut(), delay::P_TIME, 100.0); // 4800-frame segments
    set(p.as_mut(), delay::P_FEEDBACK, 0.0);
    p.reset(); // snap the parameter smoothers
    assert_eq!(p.latency_frames(), 4_800);
    // a rising ramp during the first segment, then silence
    let x: Vec<f32> = (0..20_000).map(|i| if i < 4_800 { i as f32 / 4_800.0 } else { 0.0 }).collect();
    let (l, _) = run_t(p.as_mut(), &x, &x, 120.0);
    // the second segment (4800..9600) plays the first one reversed: a falling ramp
    assert!((l[4_800] - 1.0).abs() < 0.01 && (l[4_800 + 2_400] - 0.5).abs() < 0.01 && l[9_599].abs() < 0.01, "{} {} {}", l[4_800], l[7_200], l[9_599]);
    assert!(peak(&l[10_000..]) < 1e-3, "feedback 0: one reversed copy only");
    assert!(matches!(p.tail(), rawdawg_dsp::processor::Tail::Frames(_)));
}

#[test]
fn tape_mode_modulates_and_stays_bounded_at_maximum_feedback() {
    let mut p = prepared();
    clean(p.as_mut());
    set(p.as_mut(), delay::P_MODE, 2.0);
    set(p.as_mut(), delay::P_TIME, 100.0);
    set(p.as_mut(), delay::P_FEEDBACK, 98.0);
    set(p.as_mut(), delay::P_DRIVE, 24.0);
    set(p.as_mut(), delay::P_WOW_DEPTH, 4.0);
    set(p.as_mut(), delay::P_WOW_RATE, 2.0);
    let x = burst(96_000, 0.9);
    let (l, _) = run_t(p.as_mut(), &x, &x, 120.0);
    assert!(l.iter().all(|v| v.is_finite()));
    assert!(peak(&l) < 2.0, "feedback loop bounded by the soft clip: {}", peak(&l));
    assert!(peak(&l[80_000..]) > 0.01, "near-unity feedback keeps repeating");
    // wow moves the repeats: repeat positions are not all exactly 4800 apart (with less drive, which
    // holds loud repeats down)
    set(p.as_mut(), delay::P_DRIVE, 6.0);
    p.reset();
    let (l, _) = run_t(p.as_mut(), &x, &x, 120.0);
    let loudest = |k: usize| (k * 4_800 - 600..k * 4_800 + 600).max_by(|a, b| l[*a].abs().total_cmp(&l[*b].abs())).unwrap() as i64;
    let echoes: Vec<i64> = (1..=6).map(loudest).collect();
    let spacings: Vec<i64> = echoes.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(spacings.iter().filter(|s| (*s - 4_800).abs() > 30).count() >= 3, "wow modulates the repeat spacing: {spacings:?}");
    assert!(matches!(p.tail(), rawdawg_dsp::processor::Tail::Unknown));
}

#[test]
fn tape_echoes_fade_at_the_rate_of_the_feedback_whatever_the_drive() {
    // issue #189: the drive was a gain in the loop, and the echoes of a short sound never faded
    let db = |v: f32| 20.0 * v.max(1e-9).log10();
    let levels = |drive: f64, amp: f32| -> [f32; 6] {
        let mut p = prepared();
        clean(p.as_mut());
        for (id, value) in [(delay::P_MODE, 2.0), (delay::P_TIME, 200.0), (delay::P_FEEDBACK, 60.0), (delay::P_DRIVE, drive), (delay::P_WOW_DEPTH, 0.0)] {
            set(p.as_mut(), id, value);
        }
        let x = burst(72_000, amp);
        let (l, _) = run_t(p.as_mut(), &x, &x, 120.0);
        std::array::from_fn(|k| db(window_peak(&l, 9_600 * (k + 1) + 48, 300)))
    };
    for amp in [0.01, 0.25, 1.0] {
        let plain = levels(0.0, amp);
        for drive in [6.0, 12.0, 24.0] {
            let driven = levels(drive, amp);
            // the drive squashes a loud sound on its first rounds; after that it fades like any other
            assert!(((driven[2] - driven[5]) - (plain[2] - plain[5])).abs() < 1.0, "drive {drive} dB, level {amp}: {driven:?}, without drive {plain:?}");
            assert!(driven.iter().zip(&plain).all(|(d, p)| *d < p + 0.5), "no echo is louder for the drive: {driven:?}, without drive {plain:?}");
            assert!((driven[0] - plain[0]).abs() < 0.1, "the first echo is not driven: {driven:?}");
        }
        if amp < 0.1 {
            assert!(levels(12.0, amp).iter().zip(&plain).all(|(d, p)| (d - p).abs() < 0.5), "a quiet sound is not squashed");
        }
    }
    // the drive still saturates: a loud second echo is held down
    assert!(levels(24.0, 1.0)[1] < levels(0.0, 1.0)[1] - 12.0);
    // the reported settings: half a second of sound is gone ten seconds later
    for (feedback, drive, damp) in [(40.0, 24.0, 6_000.0), (60.0, 12.0, 20_000.0), (60.0, 9.0, 2_500.0)] {
        let mut p = prepared();
        for (id, value) in [(delay::P_MODE, 2.0), (delay::P_TIME, 380.0), (delay::P_FEEDBACK, feedback), (delay::P_DRIVE, drive), (delay::P_DAMP, damp)] {
            set(p.as_mut(), id, value);
        }
        let x: Vec<f32> = (0..12 * 48_000).map(|i| if i < 24_000 { 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / SR as f32).sin() } else { 0.0 }).collect();
        let (l, _) = run_t(p.as_mut(), &x, &x, 120.0);
        let end = db(peak(&l[10 * 48_000..]));
        assert!(end < -90.0, "feedback {feedback} %, drive {drive} dB: {end} dB after ten seconds");
    }
}

#[test]
fn delay_presets_cover_every_mode_and_process_is_allocation_free() {
    let presets = rawdawg_effects::presets(delay::TYPE_ID);
    let mut modes = std::collections::HashSet::new();
    let mut states = Vec::new();
    for pr in presets {
        let bytes = rawdawg_effects::preset_state(delay::TYPE_ID, pr).unwrap();
        let mut d = prepared();
        d.load_state(&bytes).unwrap();
        modes.insert(d.as_any_mut().downcast_mut::<Delay>().unwrap().mode());
        states.push(bytes);
    }
    assert_eq!(modes.len(), 5, "a preset for each mode");
    for i in 0..states.len() {
        for j in i + 1..states.len() {
            assert_ne!(states[i], states[j]);
        }
    }
    for mode in 0..5 {
        let mut p = prepared();
        set(p.as_mut(), delay::P_MODE, mode as f64);
        set(p.as_mut(), delay::P_TIME, 150.0);
        let x = burst(4096, 0.5);
        run_t(p.as_mut(), &x, &x, 120.0);
        let (_, allocs) = measure_rt(|| {
            for _ in 0..8 {
                let mut out_l = [0.0f32; 256];
                let mut out_r = [0.0f32; 256];
                let inputs: [&[f32]; 2] = [&x[..256], &x[..256]];
                let mut outputs: [&mut [f32]; 2] = [&mut out_l, &mut out_r];
                let transport = TransportView::stopped(SR);
                let mut ctx = ProcessContext { audio: AudioBlock { frames: 256, inputs: &inputs, outputs: &mut outputs, sidechain: &[] }, events: &[], transport: &transport };
                p.process(&mut ctx);
            }
        });
        assert_eq!(allocs, 0, "mode {mode} allocates");
    }
}
