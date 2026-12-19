//! T-SAMPLER: one-shot/loop bounds and interpolation, pitch/octave duration,
//! envelope, sample-rate conversion, SF2 zones, bank/program, loop,
//! unsupported-feature warning, malformed RIFF rejection, allocation-free process.

use rawdawg_dsp::analysis::{dominant_frequency, fundamental_frequency};
use rawdawg_dsp::math::{peak, rms};
use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, TransportView};
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_sampler::sf2::{self, FixtureSample, FixtureZone, Gen};
use rawdawg_sampler::sf2_player::{Sf2Patch, Sf2Player};
use rawdawg_sampler::{SampleAsset, Sampler, SamplerPatch};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use std::sync::Arc;

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

const SR: f64 = 48_000.0;

fn run(proc_: &mut dyn Processor, total: usize, block: usize, events: &[(usize, TimedEvent)]) -> Vec<f32> {
    let mut l = vec![0.0f32; block];
    let mut r = vec![0.0f32; block];
    let transport = TransportView::stopped(SR);
    let mut out = Vec::with_capacity(total);
    let mut pos = 0;
    while pos < total {
        let n = block.min(total - pos);
        let mut evs: Vec<TimedEvent> = events.iter().filter(|(at, _)| *at >= pos && *at < pos + n).map(|(at, e)| TimedEvent { frame: (*at - pos) as u32, ..*e }).collect();
        rawdawg_types::events::sort_events(&mut evs);
        let mut outs: [&mut [f32]; 2] = [&mut l[..n], &mut r[..n]];
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(n, &mut outs), events: &evs, transport: &transport };
        proc_.process(&mut ctx);
        out.extend_from_slice(&l[..n]);
        pos += n;
    }
    out
}

fn on(id: u32, pitch: u8) -> TimedEvent {
    TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, id, pitch, 1.0)
}
fn off(id: u32, pitch: u8) -> TimedEvent {
    TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, id, pitch)
}

/// 0.5 s sine at 440 Hz, 44.1 kHz (to also exercise rate conversion).
fn sine_asset() -> Arc<SampleAsset> {
    let rate = 44_100u32;
    let n = rate as usize / 2;
    SampleAsset::mono("sine", rate, (0..n).map(|i| (std::f64::consts::TAU * 440.0 * i as f64 / f64::from(rate)).sin() as f32 * 0.5).collect())
}

fn sampler(patch: SamplerPatch, asset: Arc<SampleAsset>) -> Sampler {
    let mut s = Sampler::new(patch, Some(asset));
    s.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    s
}

#[test]
fn root_pitch_plays_back_at_original_pitch_across_sample_rates() {
    let patch = SamplerPatch { root_pitch: 69, env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.01 }, ..SamplerPatch::default() };
    let mut s = sampler(patch, sine_asset());
    let buf = run(&mut s, 20_000, 256, &[(0, on(1, 69))]);
    let f = dominant_frequency(&buf[1000..20_000], SR);
    assert!((f - 440.0).abs() < 1.0, "{f}");
    assert!(peak(&buf) <= 0.6);
    // one octave up: 880 Hz and half the duration (one-shot plays to the end)
    let patch = SamplerPatch {
        root_pitch: 69,
        one_shot: true,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.001 },
        ..SamplerPatch::default()
    };
    let mut s2 = sampler(patch, sine_asset());
    let buf2 = run(&mut s2, 48_000, 256, &[(0, on(1, 81)), (100, off(1, 81))]);
    assert!((dominant_frequency(&buf2[500..10_000], SR) - 880.0).abs() < 2.0);
    // 0.5 s at 44.1k played 2× faster at 48k: 0.5*48000/2 ≈ 12000 frames of sound
    let last = buf2.iter().rposition(|s| s.abs() > 1e-4).unwrap();
    assert!((11_000..13_500).contains(&last), "one-shot length {last}");
}

#[test]
fn gated_note_releases_and_loop_keeps_sounding() {
    let gated = SamplerPatch { root_pitch: 69, env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 }, ..SamplerPatch::default() };
    let mut s = sampler(gated, sine_asset());
    let buf = run(&mut s, 24_000, 256, &[(0, on(1, 69)), (4800, off(1, 69))]);
    assert!(rms(&buf[1000..4000]) > 0.1);
    assert_eq!(peak(&buf[8000..]), 0.0, "released note is silent");
    // looped: well beyond the 0.5 s sample the note still sounds, in tune, without clicks
    let looped = SamplerPatch {
        root_pitch: 69,
        loop_mode: rawdawg_sampler::sampler::LoopMode::Forward,
        loop_start: 0.1,
        loop_end: 0.9,
        loop_crossfade_ms: 4.0,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 },
        ..SamplerPatch::default()
    };
    let mut s2 = sampler(looped, sine_asset());
    let buf2 = run(&mut s2, 96_000, 256, &[(0, on(1, 69))]);
    assert!(rms(&buf2[80_000..96_000]) > 0.1, "loop sustains");
    assert!((dominant_frequency(&buf2[60_000..96_000], SR) - 440.0).abs() < 1.5);
    let max_jump = buf2[20_000..].windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
    assert!(max_jump < 0.08, "loop click {max_jump}");
}

#[test]
fn start_end_bounds_and_envelope_apply() {
    // start at 50%: a 0.5 s sample at 44.1k gives ~0.25 s of material → ~12000 frames at 48k... plus rate ratio
    let patch = SamplerPatch {
        root_pitch: 69,
        one_shot: true,
        start: 0.5,
        end: 1.0,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.001 },
        ..SamplerPatch::default()
    };
    let mut s = sampler(patch, sine_asset());
    let buf = run(&mut s, 48_000, 256, &[(0, on(1, 69)), (10, off(1, 69))]);
    let last = buf.iter().rposition(|s| s.abs() > 1e-4).unwrap();
    assert!((11_000..13_500).contains(&last), "half the sample: {last}");
    let slow = SamplerPatch { root_pitch: 69, env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.2, decay_s: 0.0, sustain: 1.0, release_s: 0.05 }, ..SamplerPatch::default() };
    let mut s2 = sampler(slow, sine_asset());
    let buf2 = run(&mut s2, 24_000, 256, &[(0, on(1, 69))]);
    assert!(peak(&buf2[..2000]) < peak(&buf2[9000..11_000]) * 0.6, "attack ramps");
}

#[test]
fn sampler_without_asset_is_silent_and_state_round_trips() {
    let mut s = Sampler::new(SamplerPatch::default(), None);
    s.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let buf = run(&mut s, 4096, 256, &[(0, on(1, 60))]);
    assert_eq!(peak(&buf), 0.0);
    let bytes = s.save_state();
    let mut t = Sampler::new(SamplerPatch::default(), None);
    t.load_state(&bytes).unwrap();
    assert_eq!(t.patch(), s.patch());
    assert!(t.load_state(b"{\"version\": 9}").is_err());
    assert!(s.set_param(rawdawg_types::ParamId(rawdawg_sampler::sampler::P_ROOT), 0.5));
    assert_eq!(s.patch().root_pitch, 64);
}

#[test]
fn sampler_process_is_allocation_free() {
    let mut s = sampler(SamplerPatch { loop_mode: rawdawg_sampler::sampler::LoopMode::Forward, ..SamplerPatch::default() }, sine_asset());
    run(&mut s, 1024, 256, &[(0, on(1, 60))]);
    let mut l = vec![0.0f32; 512];
    let mut r = vec![0.0f32; 512];
    let transport = TransportView::stopped(SR);
    let events = vec![on(2, 64), on(3, 67), TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::PitchBend { value: 0.5 }), off(1, 60)];
    let (_, allocs) = measure_rt(|| {
        for _ in 0..50 {
            let mut outs: [&mut [f32]; 2] = [&mut l[..512], &mut r[..512]];
            let mut ctx = ProcessContext { audio: AudioBlock::output_only(512, &mut outs), events: &events, transport: &transport };
            s.process(&mut ctx);
        }
    });
    assert_eq!(allocs, 0);
}

fn sine_i16(n: usize, period: usize) -> Vec<i16> {
    (0..n).map(|i| ((i as f64 / period as f64 * std::f64::consts::TAU).sin() * 16000.0) as i16).collect()
}

fn fixture_font() -> Arc<sf2::SoundFont> {
    // sample 0: 440 Hz at 44.1k root A4 looped; sample 1: 880 Hz for high keys; velocity split on sample 2 (quiet)
    let bytes = sf2::build_fixture(
        "Fixture",
        0,
        0,
        &[
            FixtureSample { name: "a4", data: sine_i16(44_100, 100), rate: 44_100, root: 69, loop_start: 100, loop_end: 44_000 },
            FixtureSample { name: "a5", data: sine_i16(22_050, 50), rate: 44_100, root: 81, loop_start: 50, loop_end: 22_000 },
            FixtureSample { name: "soft", data: sine_i16(44_100, 200), rate: 44_100, root: 57, loop_start: 200, loop_end: 44_000 },
        ],
        &[
            FixtureZone { sample: 0, key_lo: 0, key_hi: 75, vel_lo: 64, vel_hi: 127, loop_mode: 1, extra: vec![] },
            FixtureZone { sample: 1, key_lo: 76, key_hi: 127, vel_lo: 64, vel_hi: 127, loop_mode: 1, extra: vec![] },
            FixtureZone { sample: 2, key_lo: 0, key_hi: 127, vel_lo: 0, vel_hi: 63, loop_mode: 1, extra: vec![(Gen::InitialAttenuation as u16, 120)] },
        ],
    );
    Arc::new(sf2::parse(&bytes).unwrap())
}

#[test]
fn sf2_key_and_velocity_zones_select_samples_and_pitch_tracks() {
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    assert_eq!(p.presets().len(), 1);
    // A4 at full velocity: zone 0, 440 Hz
    let buf = run(&mut p, 24_000, 256, &[(0, on(1, 69))]);
    assert!((dominant_frequency(&buf[2000..24_000], SR) - 440.0).abs() < 1.5);
    assert!(rms(&buf[4000..]) > 0.1);
    // C6 (84) → zone 1 (880 Hz sample rooted at A5): C6 = 1046.5 Hz
    let mut p2 = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p2.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let buf2 = run(&mut p2, 24_000, 256, &[(0, on(1, 84))]);
    assert!((fundamental_frequency(&buf2[2000..24_000], SR, 0.2) - 1046.5).abs() < 3.0);
    // low velocity → quiet zone (initialAttenuation 12 dB + velocity curve)
    let mut p3 = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p3.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let soft = TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 69, 0.3);
    let buf3 = run(&mut p3, 24_000, 256, &[(0, soft)]);
    assert!(rms(&buf3[4000..]) < rms(&buf[4000..]) * 0.5, "velocity zone is quieter");
    // the soft sample is a 220.5 Hz tone rooted at A3, so A4 plays it one octave up
    assert!((dominant_frequency(&buf3[2000..24_000], SR) - 441.0).abs() < 3.0, "soft zone pitch");
}

#[test]
fn sf2_loops_sustain_and_release_works_and_unknown_program_falls_back() {
    let mut p = Sf2Player::new(Sf2Patch { bank: 5, preset: 77, ..Sf2Patch::default() }, Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let buf = run(&mut p, 96_000, 256, &[(0, on(1, 69)), (72_000, off(1, 69))]);
    assert!(rms(&buf[60_000..70_000]) > 0.1, "looped sample sustains past its length (fallback preset)");
    assert!(rms(&buf[90_000..]) < 0.01, "released");
    let mut q = Sf2Player::new(Sf2Patch::default(), None);
    q.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    assert_eq!(peak(&run(&mut q, 2048, 256, &[(0, on(1, 60))])), 0.0);
}

#[test]
fn sf2_unsupported_generators_and_malformed_files_are_surfaced() {
    let bytes = sf2::build_fixture(
        "X",
        0,
        0,
        &[FixtureSample { name: "s", data: sine_i16(1000, 50), rate: 44_100, root: 60, loop_start: 0, loop_end: 1000 }],
        &[FixtureZone { sample: 0, key_lo: 0, key_hi: 127, vel_lo: 0, vel_hi: 127, loop_mode: 0, extra: vec![(6, 50)] }],
    );
    let sf = sf2::parse(&bytes).unwrap();
    assert_eq!(sf.unsupported_generators, vec![6]);
    assert!(sf.warnings()[0].contains("vibLfoToPitch"));
    assert!(sf2::parse(b"RIFF\x04\0\0\0junk").is_err());
}

#[test]
fn all_sound_off_silences_only_the_channel_it_addresses_in_the_sampler_and_the_sf2_player() {
    // review 6157979554: All Sound Off (CC 120) on MIDI channel 0 stopped every voice, a note
    // on channel 1 too. A4 on channel 0 and A5 on channel 1, then CC 120 on channel 0: A5 plays on
    let src = EventSource::TypingKeyboard;
    let events = [
        (0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (0, TimedEvent::note_on(0, src, 1, 2, 81, 1.0)),
        (4_800, TimedEvent::new(0, src, 0, EventKind::Control { cc: 120, value: 0.0 })),
    ];
    // the half-second sample an octave up lasts about 12 000 frames: heard from 6 000 to 11 000
    let mut s = sampler(SamplerPatch { root_pitch: 69, ..SamplerPatch::default() }, sine_asset());
    let buf = run(&mut s, 19_200, 256, &events);
    let after = &buf[6_000..11_000];
    assert!(rms(after) > 0.05, "sampler: channel 1 still sounds");
    assert!((dominant_frequency(after, SR) - 880.0).abs() < 5.0, "sampler: only its note: {}", dominant_frequency(after, SR));
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let buf = run(&mut p, 19_200, 256, &events);
    let after = &buf[6_000..19_200];
    assert!(rms(after) > 0.05, "sf2: channel 1 still sounds");
    assert!((fundamental_frequency(after, SR, 0.2) - 880.0).abs() < 5.0, "sf2: only its note: {}", fundamental_frequency(after, SR, 0.2));
}

#[test]
fn all_notes_off_releases_only_the_channel_it_addresses_in_the_sampler_and_the_sf2_player() {
    // review 6161024506: All Notes Off (CC 123) released every note of its source, whatever MIDI
    // channel it addressed. A4 on channel 0 and A5 on channel 1 (one source), CC 123 on channel 0
    let src = EventSource::Transport;
    let events = [
        (0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (0, TimedEvent::note_on(0, src, 1, 2, 81, 1.0)),
        (1_000, TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 })),
    ];
    // the sampler's release is 80 ms: from 6 000 on only A5 plays (the half-second sample an
    // octave up lasts about 12 000 frames)
    let mut s = sampler(SamplerPatch { root_pitch: 69, ..SamplerPatch::default() }, sine_asset());
    let buf = run(&mut s, 19_200, 256, &events);
    let after = &buf[6_000..11_000];
    assert!(rms(after) > 0.05, "sampler: channel 1 still sounds");
    assert!((dominant_frequency(after, SR) - 880.0).abs() < 5.0, "sampler: only its note: {}", dominant_frequency(after, SR));
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    let buf = run(&mut p, 48_000, 256, &events);
    let after = &buf[30_000..48_000];
    assert!(rms(after) > 0.05, "sf2: channel 1 still sounds");
    assert!((fundamental_frequency(after, SR, 0.2) - 880.0).abs() < 5.0, "sf2: only its note: {}", fundamental_frequency(after, SR, 0.2));
}

/// Amplitude of the `freq` component of `buf` (one Goertzel bin).
fn tone(buf: &[f32], freq: f64) -> f64 {
    let w = std::f64::consts::TAU * freq / SR;
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &x in buf {
        let s = f64::from(x) + 2.0 * w.cos() * s1 - s2;
        s2 = s1;
        s1 = s;
    }
    let power = s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2;
    2.0 * power.max(0.0).sqrt() / buf.len() as f64
}

#[test]
fn all_notes_off_waits_for_the_sustain_pedal_in_the_sampler_and_the_sf2_player() {
    // review 6163174319: All Notes Off (CC 123) released the addressed channel's notes with its
    // sustain pedal down; MIDI 1.0 (All Notes Off under the Hold pedal) has the pedal hold them. Pedal down on channel
    // 0, A4 on 0 and A5 on 1 (looping), CC 123 on 0: both play on until the pedal lifts, then
    // only A5
    let src = EventSource::Transport;
    let events = [
        (0, TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (0, TimedEvent::note_on(0, src, 1, 2, 81, 1.0)),
        (1_000, TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 })),
        (40_000, TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 0.0 })),
    ];
    let looped = SamplerPatch {
        root_pitch: 69,
        loop_mode: rawdawg_sampler::sampler::LoopMode::Forward,
        loop_start: 0.1,
        loop_end: 0.9,
        loop_crossfade_ms: 4.0,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 },
        ..SamplerPatch::default()
    };
    let mut s = sampler(looped, sine_asset());
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    // the font's samples are 441 Hz and 882 Hz tones (periods of 100 and 50 at 44.1 kHz)
    for (name, proc_, a4, a5) in [("sampler", &mut s as &mut dyn Processor, 440.0, 880.0), ("sf2", &mut p, 441.0, 882.0)] {
        let buf = run(proc_, 96_000, 256, &events);
        let held = &buf[20_000..38_000];
        assert!(tone(held, a4) > 0.05, "{name}: the pedal holds channel 0's note: {}", tone(held, a4));
        assert!(tone(held, a5) > 0.05, "{name}: channel 1 sounds: {}", tone(held, a5));
        let after = &buf[70_000..96_000];
        assert!(tone(after, a4) < 0.002, "{name}: pedal up releases it: {}", tone(after, a4));
        assert!(tone(after, a5) > 0.05, "{name}: channel 1 still sounds: {}", tone(after, a5));
    }
}

#[test]
fn the_engines_cancellation_of_a_source_lifts_its_sustain_pedal() {
    // review 6163823108: the engine's cancellation of a device released its notes but left its
    // pedal down, so its next note, played with the pedal up, was held. Pedal down, cancel,
    // then a note on and off from the same device: it ends
    let src = EventSource::MidiDevice(0);
    let events = [
        (0, TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (1_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) })),
        (2_000, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (4_000, TimedEvent::note_off(0, src, 0, 1, 69)),
    ];
    let looped = SamplerPatch {
        root_pitch: 69,
        loop_mode: rawdawg_sampler::sampler::LoopMode::Forward,
        loop_start: 0.1,
        loop_end: 0.9,
        loop_crossfade_ms: 4.0,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 },
        ..SamplerPatch::default()
    };
    let mut s = sampler(looped.clone(), sine_asset());
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    for (name, proc_) in [("sampler", &mut s as &mut dyn Processor), ("sf2", &mut p)] {
        let buf = run(proc_, 96_000, 256, &events);
        assert!(rms(&buf[2_500..3_500]) > 0.05, "{name}: the note sounds");
        assert!(rms(&buf[60_000..96_000]) < 0.002, "{name}: and ends at its key, no pedal holding it");
    }
    // another input's note held by the cancelled device's pedal ends with the lift (one pedal
    // per channel, ADR 0012)
    let other = [
        (0, TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 69, 1.0)),
        (1_000, TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 1, 69)),
        (20_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) })),
    ];
    let mut s = sampler(looped.clone(), sine_asset());
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    for (name, proc_) in [("sampler", &mut s as &mut dyn Processor), ("sf2", &mut p)] {
        let buf = run(proc_, 96_000, 256, &other);
        assert!(rms(&buf[10_000..19_000]) > 0.05, "{name}: held by the device's pedal");
        assert!(rms(&buf[60_000..96_000]) < 0.002, "{name}: released when the cancellation lifts it");
    }
    // review 6165370230: the cancellation of a device is a note off for its notes, so another
    // input's pedal holds them until it lifts; a panic of everything silences them
    let other = EventSource::TypingKeyboard;
    let held = [
        (0, TimedEvent::new(0, other, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (1_000, TimedEvent::note_off(0, src, 0, 1, 69)),
        (12_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) })),
        (48_000, TimedEvent::new(0, other, 0, EventKind::Control { cc: 64, value: 0.0 })),
    ];
    // (the pattern's pedal: a panic leaves it down, the transport plays on)
    let panic = [
        (0, TimedEvent::new(0, EventSource::Transport, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
        (12_000, TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })),
    ];
    let mut s = sampler(looped.clone(), sine_asset());
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    for (name, proc_) in [("sampler", &mut s as &mut dyn Processor), ("sf2", &mut p)] {
        let buf = run(proc_, 96_000, 256, &held);
        assert!(rms(&buf[30_000..47_000]) > 0.05, "{name}: the other input's pedal holds the cancelled device's note");
        assert!(rms(&buf[70_000..96_000]) < 0.002, "{name}: its lift ends it");
        proc_.reset();
        let buf = run(proc_, 96_000, 256, &panic);
        assert!(rms(&buf[30_000..96_000]) < 0.002, "{name}: a panic silences what a pedal holds");
    }
    // the transport's cancellation (Stop, Pause) silences its notes, a one-shot's and those a
    // live pedal holds (independent review)
    let t = EventSource::Transport;
    let stop = [
        (0, TimedEvent::new(0, other, 0, EventKind::Control { cc: 64, value: 1.0 })),
        (0, TimedEvent::note_on(0, t, 0, 1, 69, 1.0)),
        (1_000, TimedEvent::new(0, t, 0, EventKind::AllNotesOff { source: Some(t) })),
    ];
    let mut one_shot = sampler(SamplerPatch { one_shot: true, root_pitch: 69, ..SamplerPatch::default() }, sine_asset());
    let buf = run(&mut one_shot, 24_000, 256, &stop);
    assert!(rms(&buf[8_000..20_000]) < 0.002, "sampler: Stop let a one-shot play out");
    // a device's cancellation lets its one-shot play out (as a note off does) unless it loops:
    // nothing else would end a looping one (independent review)
    let device_cancel = [(0, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)), (1_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) }))];
    let mut one_shot = sampler(SamplerPatch { one_shot: true, root_pitch: 69, ..SamplerPatch::default() }, sine_asset());
    let buf = run(&mut one_shot, 24_000, 256, &device_cancel);
    assert!(rms(&buf[8_000..20_000]) > 0.05, "sampler: a one-shot plays out");
    let mut looping = sampler(SamplerPatch { one_shot: true, ..looped.clone() }, sine_asset());
    let buf = run(&mut looping, 96_000, 256, &device_cancel);
    assert!(rms(&buf[60_000..96_000]) < 0.002, "sampler: a looping one-shot ends with its device");
    let mut s = sampler(looped.clone(), sine_asset());
    let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
    p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
    for (name, proc_) in [("sampler", &mut s as &mut dyn Processor), ("sf2", &mut p)] {
        let buf = run(proc_, 96_000, 256, &stop);
        assert!(rms(&buf[60_000..96_000]) < 0.002, "{name}: Stop left the pattern's note to a live pedal");
    }
    // a panic of everything lifts the live inputs' pedals, not the one a playing pattern
    // recorded (independent review)
    for src in [EventSource::Transport, EventSource::MidiDevice(0)] {
        let events = [
            (0, TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 })),
            (1_000, TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: None })),
            (2_000, TimedEvent::note_on(0, src, 0, 1, 69, 1.0)),
            (4_000, TimedEvent::note_off(0, src, 0, 1, 69)),
        ];
        let mut s = sampler(looped.clone(), sine_asset());
        let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        for (name, proc_) in [("sampler", &mut s as &mut dyn Processor), ("sf2", &mut p)] {
            let held = rms(&run(proc_, 96_000, 256, &events)[60_000..96_000]) > 0.05;
            assert_eq!(held, src == EventSource::Transport, "{name}: {src:?}'s pedal after a panic");
        }
    }
}

#[test]
fn a_looping_one_shot_ends_at_its_note_end_live_and_in_replay() {
    // review 6175852664: a one-shot ignores note-offs and plays its sample out; with a loop
    // nothing ended it but a device's cancellation, which a take saves as a plain note end:
    // replay looped on. A one-shot that loops is now released by any note end (a note-off, All
    // Notes Off, a cancellation), so the live performance and the take's replay (the
    // transport's note-off at the saved end) sound the same and stop there
    let device = EventSource::MidiDevice(0);
    let t = EventSource::Transport;
    let looped = SamplerPatch {
        one_shot: true,
        root_pitch: 69,
        loop_mode: rawdawg_sampler::sampler::LoopMode::Forward,
        loop_start: 0.1,
        loop_end: 0.9,
        loop_crossfade_ms: 4.0,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 },
        ..SamplerPatch::default()
    };
    let replay = [(0, TimedEvent::note_on(0, t, 0, 1, 69, 1.0)), (4_800, TimedEvent::note_off(0, t, 0, 1, 69))];
    let ends = [
        ("key-up", TimedEvent::note_off(0, device, 0, 1, 69)),
        ("All Notes Off", TimedEvent::new(0, device, 0, EventKind::Control { cc: 123, value: 0.0 })),
        ("cancellation", TimedEvent::new(0, device, 0, EventKind::AllNotesOff { source: Some(device) })),
    ];
    for (what, end) in ends {
        let live = run(&mut sampler(looped.clone(), sine_asset()), 96_000, 256, &[(0, TimedEvent::note_on(0, device, 0, 1, 69, 1.0)), (4_800, end)]);
        let played = run(&mut sampler(looped.clone(), sine_asset()), 96_000, 256, &replay);
        assert!(rms(&live[1_000..4_000]) > 0.05, "{what}: it sounds");
        assert!(rms(&live[20_000..]) < 0.002, "{what}: live, it ends at its note end");
        assert!(rms(&played[20_000..]) < 0.002, "{what}: replayed, it ends at the saved note end");
        assert_eq!(live, played, "{what}: replay sounds as it was heard");
    }
    // a one-shot that does not loop plays out, live and in replay alike
    let plain = SamplerPatch { one_shot: true, root_pitch: 69, ..SamplerPatch::default() };
    let live =
        run(&mut sampler(plain.clone(), sine_asset()), 24_000, 256, &[(0, TimedEvent::note_on(0, device, 0, 1, 69, 1.0)), (1_000, TimedEvent::note_off(0, device, 0, 1, 69))]);
    let played = run(&mut sampler(plain, sine_asset()), 24_000, 256, &[(0, TimedEvent::note_on(0, t, 0, 1, 69, 1.0)), (1_000, TimedEvent::note_off(0, t, 0, 1, 69))]);
    assert!(rms(&live[8_000..20_000]) > 0.05, "a one-shot plays out");
    assert_eq!(live, played);
}

/// Review 6366749168 (3): a choke ends a note whatever holds it (the pedal, a one-shot sample),
/// in the sample instrument and the SoundFont player alike; a note-off under the pedal does not.
#[test]
fn a_choke_ends_a_note_the_pedal_holds() {
    let pedal = |at: usize| (at, TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::Control { cc: 64, value: 1.0 }));
    let choke = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::NoteChoke { note_id: 1, pitch: 69 });
    let looped = SamplerPatch {
        root_pitch: 69,
        loop_mode: rawdawg_sampler::sampler::LoopMode::Forward,
        loop_start: 0.1,
        loop_end: 0.9,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.02 },
        ..SamplerPatch::default()
    };
    let one_shot = SamplerPatch { one_shot: true, loop_mode: rawdawg_sampler::sampler::LoopMode::Off, ..looped.clone() };
    for patch in [looped, one_shot] {
        let held = run(&mut sampler(patch.clone(), sine_asset()), 24_000, 256, &[pedal(0), (0, on(1, 69)), (2000, off(1, 69))]);
        assert!(rms(&held[8000..10_000]) > 0.1, "the pedal holds a note-off ({patch:?})");
        let cut = run(&mut sampler(patch.clone(), sine_asset()), 24_000, 256, &[pedal(0), (0, on(1, 69)), (2000, choke)]);
        assert_eq!(peak(&cut[6000..]), 0.0, "a choke ends it ({patch:?})");
    }
    let sf2 = || {
        let mut p = Sf2Player::new(Sf2Patch::default(), Some(fixture_font()));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        p
    };
    let held = run(&mut sf2(), 48_000, 256, &[pedal(0), (0, on(1, 69)), (2000, off(1, 69))]);
    assert!(rms(&held[20_000..24_000]) > 0.05, "the pedal holds a SoundFont note-off");
    let cut = run(&mut sf2(), 48_000, 256, &[pedal(0), (0, on(1, 69)), (2000, choke)]);
    assert!(rms(&cut[40_000..]) < rms(&held[40_000..]) * 0.1, "a choke ends the SoundFont note");
    // a choke of every note on the key (they take it whole, review 6405504064) ends it too
    let any = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::NoteChoke { note_id: rawdawg_types::events::any_note_id(69), pitch: 69 });
    let looped = SamplerPatch { root_pitch: 69, loop_mode: rawdawg_sampler::sampler::LoopMode::Forward, loop_start: 0.1, loop_end: 0.9, ..SamplerPatch::default() };
    let cut = run(&mut sampler(looped, sine_asset()), 24_000, 256, &[pedal(0), (0, on(1, 69)), (2000, any)]);
    assert_eq!(peak(&cut[12_000..]), 0.0, "a wildcard choke ends the sample note");
    let cut = run(&mut sf2(), 48_000, 256, &[pedal(0), (0, on(1, 69)), (2000, any)]);
    assert!(rms(&cut[40_000..]) < rms(&held[40_000..]) * 0.1, "a wildcard choke ends the SoundFont note");
}

/// [`fixture_font`]'s A4 and A5, with a release of two seconds.
fn ringing_font() -> Arc<sf2::SoundFont> {
    let release = vec![(Gen::ReleaseVolEnv as u16, 1200)];
    let bytes = sf2::build_fixture(
        "Ringing",
        0,
        0,
        &[
            FixtureSample { name: "a4", data: sine_i16(44_100, 100), rate: 44_100, root: 69, loop_start: 100, loop_end: 44_000 },
            FixtureSample { name: "a5", data: sine_i16(22_050, 50), rate: 44_100, root: 81, loop_start: 50, loop_end: 22_000 },
        ],
        &[
            FixtureZone { sample: 0, key_lo: 0, key_hi: 75, vel_lo: 0, vel_hi: 127, loop_mode: 1, extra: release.clone() },
            FixtureZone { sample: 1, key_lo: 76, key_hi: 127, vel_lo: 0, vel_hi: 127, loop_mode: 1, extra: release },
        ],
    );
    Arc::new(sf2::parse(&bytes).unwrap())
}

#[test]
fn a_choke_stops_a_note_at_once_held_or_ringing_and_only_its_senders() {
    // review 6426295402: a choke stops the note with no release, held or after its key-up, in the
    // sampler and the SoundFont player. Two MIDI devices sharing a voice slot (0 and 27) each
    // play a note with note id 1: device 0's choke leaves device 27's
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(27));
    let choke = |src, pitch| TimedEvent::new(0, src, 0, EventKind::NoteChoke { note_id: 1, pitch });
    let long = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 2.0 };
    for after_key_up in [false, true] {
        let mut events = vec![(0, TimedEvent::note_on(0, a, 0, 1, 69, 1.0)), (0, TimedEvent::note_on(0, b, 0, 1, 81, 1.0))];
        if after_key_up {
            events.push((2_400, TimedEvent::note_off(0, a, 0, 1, 69)));
        }
        events.push((4_800, choke(a, 69)));
        let patch = SamplerPatch { root_pitch: 69, env: long, loop_mode: rawdawg_sampler::sampler::LoopMode::Forward, ..SamplerPatch::default() };
        let mut s = sampler(patch, sine_asset());
        let buf = run(&mut s, 12_000, 256, &events);
        assert!(tone(&buf[3_000..4_600], 440.0) > 0.05, "sampler, after key-up {after_key_up}: A4 sounds before the choke");
        assert!(tone(&buf[5_400..9_000], 440.0) < 0.002, "sampler, after key-up {after_key_up}: the choke stopped A4 at once: {}", tone(&buf[5_400..9_000], 440.0));
        assert!(tone(&buf[5_400..9_000], 880.0) > 0.05, "sampler, after key-up {after_key_up}: device 27's A5 plays on");
        // (the SoundFont player against the same notes with no choke: its A4 is all that differs)
        let sf2 = |events: &[(usize, TimedEvent)]| {
            let mut p = Sf2Player::new(Sf2Patch::default(), Some(ringing_font()));
            p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
            run(&mut p, 12_000, 256, events)
        };
        let (cut, kept) = (sf2(&events), sf2(&events[..events.len() - 1]));
        let a4 = |buf: &[f32]| tone(&buf[5_400..9_000], 441.0);
        assert!(a4(&kept) > 0.01, "sf2, after key-up {after_key_up}: A4 sounds there with no choke: {}", a4(&kept));
        assert!(a4(&cut) < 0.2 * a4(&kept), "sf2, after key-up {after_key_up}: the choke stopped A4 at once: {} of {}", a4(&cut), a4(&kept));
        assert!(tone(&cut[5_400..9_000], 882.0) > 0.01, "sf2, after key-up {after_key_up}: device 27's A5 plays on");
    }
    // both devices on A4 with note id 1: device 0's choke leaves device 27's, half the level
    let both = [(0, TimedEvent::note_on(0, a, 0, 1, 69, 1.0)), (0, TimedEvent::note_on(0, b, 0, 1, 69, 1.0)), (4_800, choke(a, 69))];
    let patch = SamplerPatch { root_pitch: 69, env: long, loop_mode: rawdawg_sampler::sampler::LoopMode::Forward, ..SamplerPatch::default() };
    let level = |events: &[(usize, TimedEvent)]| tone(&run(&mut sampler(patch.clone(), sine_asset()), 12_000, 256, events)[5_400..9_000], 440.0);
    let (cut, kept) = (level(&both), level(&both[..2]));
    assert!((0.3..0.7).contains(&(cut / kept)), "sampler: one of the two A4s left: {cut} of {kept}");
    let level = |events: &[(usize, TimedEvent)]| {
        let mut p = Sf2Player::new(Sf2Patch::default(), Some(ringing_font()));
        p.prepare(&PrepareSpec::new(SR, 256, BusLayout::Stereo)).unwrap();
        tone(&run(&mut p, 12_000, 256, events)[5_400..9_000], 441.0)
    };
    let (cut, kept) = (level(&both), level(&both[..2]));
    assert!((0.3..0.7).contains(&(cut / kept)), "sf2: one of the two A4s left: {cut} of {kept}");
}
