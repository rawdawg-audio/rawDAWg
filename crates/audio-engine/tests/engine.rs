//! T-TIME / T-RT subset for the engine and offline renderer.

use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
use rawdawg_audio_engine::engine::Engine;
use rawdawg_audio_engine::offline::{OfflineOptions, WavFormat, render_project, render_project_to_wav};
use rawdawg_audio_engine::plan::compile;
use rawdawg_dsp::analysis::dominant_frequency;
use rawdawg_dsp::math::{peak, rms};
use rawdawg_project::{Note, Project};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_types::NoteId;
use rawdawg_types::events::{EventSource, TimedEvent};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::{SampleRate, Tick};

#[global_allocator]
static GLOBAL: GuardAllocator = GuardAllocator;

fn project_with_notes(notes: &[(i64, i64, u8)]) -> Project {
    let mut p = Project::new_default("t", serde_json::json!({}));
    let lane = &mut p.patterns[0].lanes[0];
    for (tick, dur, pitch) in notes {
        lane.notes.push(Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(*tick),
            duration_ticks: Tick(*dur),
            pitch: *pitch,
            velocity: 0.9,
            channel: 0,
        });
    }
    p
}

#[test]
fn offline_render_of_a4_quarter_note_has_correct_timing_and_pitch() {
    // note at beat 2 (tick 960) for one beat: frames 24000..48000 at 48k/120 BPM
    let p = project_with_notes(&[(960, 960, 69)]);
    let opts = OfflineOptions { tail_seconds: 0.5, ..Default::default() };
    let (l, r, stats) = render_project(&p, &opts).unwrap();
    assert_eq!(stats.sample_rate, 48_000);
    assert_eq!(stats.frames, 96_000 + 24_000);
    assert_eq!(l.len(), r.len());
    assert_eq!(peak(&l[..23_900]), 0.0, "silence before the note");
    assert!(rms(&l[30_000..47_000]) > 0.02, "note sounding");
    let f = dominant_frequency(&l[28_000..47_000], 48_000.0);
    assert!((f - 440.0).abs() < 0.5, "{f}");
    // note-off at frame 48000; release 180 ms → silent by 0.3 s later (and limiter adds 48 frames)
    assert_eq!(peak(&l[48_000 + 14_400..96_000]), 0.0, "note released");
    assert_eq!(stats.nonfinite_blocks, 0);
    assert_eq!(stats.dropped_events, 0);
    assert_eq!(stats.clipped_samples, 0);
}

#[test]
fn offline_render_is_deterministic_and_block_size_invariant() {
    let p = project_with_notes(&[(0, 480, 60), (480, 480, 64), (960, 1920, 67), (1500, 300, 72)]);
    let a = render_project(&p, &OfflineOptions { block_frames: 256, tail_seconds: 0.2, ..Default::default() }).unwrap();
    let b = render_project(&p, &OfflineOptions { block_frames: 256, tail_seconds: 0.2, ..Default::default() }).unwrap();
    assert_eq!(a.0, b.0);
    for block in [32usize, 127, 511, 1024, 2048] {
        let c = render_project(&p, &OfflineOptions { block_frames: block, tail_seconds: 0.2, ..Default::default() }).unwrap();
        assert_eq!(c.0.len(), a.0.len());
        let err = a.0.iter().zip(&c.0).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
        assert!(err <= 1e-5, "block {block}: {err}");
    }
}

#[test]
fn render_at_all_rates_keeps_musical_timing() {
    let p = project_with_notes(&[(960, 960, 69)]);
    for sr in SampleRate::SUPPORTED {
        let rate = SampleRate(sr);
        let (l, _, stats) = render_project(&p, &OfflineOptions { sample_rate: Some(rate), tail_seconds: 0.0, ..Default::default() }).unwrap();
        assert_eq!(stats.frames as u32, sr * 2, "one bar at 120 BPM = 2 s");
        let beat = (sr / 2) as usize;
        assert_eq!(peak(&l[..beat - 10]), 0.0, "{sr}: silence before beat 2");
        assert!(l[beat..beat + beat / 4].iter().any(|s| s.abs() > 0.01), "{sr}: note starts at beat 2");
        let f = dominant_frequency(&l[beat + beat / 10..2 * beat - 100], sr as f64);
        assert!((f - 440.0).abs() < 0.5, "{sr}: {f}");
    }
}

#[test]
fn pattern_loop_retriggers_and_truncates_at_boundary() {
    // two-beat pattern (1920 ticks = 48000 frames): note A on beat 1, note B on beat 2
    // ending exactly at the loop end (truncated by the wrap, re-triggered next pass).
    let mut p = project_with_notes(&[(0, 960, 60), (960, 960, 72)]);
    p.patterns[0].length_ticks = Tick(1920);
    let limits = EngineLimits::DEFAULT;
    let plan = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let mut out = Vec::new();
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    let voices = |e: &Engine| e.status().active_voices.load(std::sync::atomic::Ordering::Relaxed);
    let mut render = |engine: &mut Engine, out: &mut Vec<f32>, blocks: usize| {
        for _ in 0..blocks {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            out.extend_from_slice(&l);
        }
    };
    // just past the first loop boundary (48000 frames = 187.5 blocks)
    render(&mut engine, &mut out, 188);
    assert!(engine.position_frame() < 48_000, "playhead wrapped: {}", engine.position_frame());
    assert_eq!(voices(&engine), 2, "B releasing (truncated) while A re-attacks");
    // mid-way through A's second pass (frame ~60000): B's release has finished
    render(&mut engine, &mut out, 47);
    assert_eq!(voices(&engine), 1, "B's release finished; only A sounds");
    render(&mut engine, &mut out, 50);
    let f_a = dominant_frequency(&out[4000..23_000], 48_000.0);
    let f_b = dominant_frequency(&out[28_000..47_000], 48_000.0);
    let f_a2 = dominant_frequency(&out[48_000 + 4000..48_000 + 23_000], 48_000.0);
    assert!((f_a - 261.63).abs() < 1.0, "{f_a}");
    assert!((f_b - 523.25).abs() < 1.0, "{f_b}");
    assert!((f_a2 - 261.63).abs() < 1.0, "retriggered after the wrap: {f_a2}");
    assert_eq!(engine.status().dropped_events.get(), 0);
}

#[test]
fn stop_releases_notes_and_seek_has_no_retroactive_attack() {
    let p = project_with_notes(&[(0, 3840, 60)]);
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 512, &limits);
    engine.install_plan(compile(&p, 1, 512, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let mut l = vec![0.0f32; 512];
    let mut r = vec![0.0f32; 512];
    let mut render = |engine: &mut Engine, blocks: usize| {
        let mut out = Vec::new();
        for _ in 0..blocks {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            out.extend_from_slice(&l);
        }
        out
    };
    let a = render(&mut engine, 20);
    assert!(rms(&a[5000..]) > 0.02);
    handle.send(EngineCommand::Stop).unwrap();
    let b = render(&mut engine, 60);
    assert_eq!(peak(&b[20_000..]), 0.0, "stopped: note released to silence");
    assert_eq!(engine.position_frame(), 0);
    // seek into the middle of the held note and play: no retroactive attack
    handle.send(EngineCommand::SeekTick(1920)).unwrap();
    assert!(handle.send(EngineCommand::Play).is_ok());
    let c = render(&mut engine, 20);
    assert_eq!(peak(&c), 0.0, "note that started before the seek must not sound");
    assert_eq!(engine.position_frame(), 48_000 + 20 * 512);
}

#[test]
fn live_events_reach_the_instrument_and_panic_releases() {
    let p = project_with_notes(&[]);
    let channel = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    handle.send(EngineCommand::Live { channel, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 69, 0.8) }).unwrap();
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    let mut out = Vec::new();
    for _ in 0..100 {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    assert!(rms(&out[5000..]) > 0.02, "live note sounds without transport running");
    assert!((dominant_frequency(&out[4096..], 48_000.0) - 440.0).abs() < 0.5);
    assert_eq!(engine.status().active_voices.load(std::sync::atomic::Ordering::Relaxed), 1);
    handle.send(EngineCommand::Panic { source: None }).unwrap();
    out.clear();
    for _ in 0..100 {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    assert_eq!(peak(&out[15_000..]), 0.0);
    // unknown channel → counted, not crashing
    handle.send(EngineCommand::Live { channel: rawdawg_types::ChannelId::new(), event: TimedEvent::note_on(0, EventSource::Mouse, 0, 2, 60, 0.5) }).unwrap();
    engine.render_block(&mut l, &mut r);
    assert_eq!(engine.status().dropped_events.get(), 1);
}

#[test]
fn plan_swap_at_block_boundary_keeps_audio_running_and_retires_off_rt() {
    let p = project_with_notes(&[(0, 3840, 60)]);
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    for _ in 0..40 {
        engine.render_block(&mut l, &mut r);
    }
    let mut p2 = p.clone();
    p2.channels[0].gain_db = rawdawg_types::units::Db(-20.0);
    assert!(handle.publish_plan(compile(&p2, 2, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan).is_ok());
    engine.render_block(&mut l, &mut r);
    assert_eq!(engine.status().plan_revision.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert_eq!(handle.collect_retired(), 1);
    assert!(engine.is_playing());
}

#[test]
fn render_block_is_allocation_free_under_traffic() {
    let p = project_with_notes(&[(0, 240, 60), (240, 240, 64), (480, 240, 67), (720, 240, 72), (960, 2880, 48)]);
    let channel = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 2048, &limits);
    engine.install_plan(compile(&p, 1, 2048, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    handle.send(EngineCommand::SetMetronome(true)).unwrap();
    let mut l = vec![0.0f32; 2048];
    let mut r = vec![0.0f32; 2048];
    // warm-up
    for _ in 0..8 {
        engine.render_block(&mut l[..256], &mut r[..256]);
    }
    let sizes = [32usize, 64, 127, 128, 256, 511, 1024, 2048];
    let (_, allocs) = measure_rt(|| {
        for i in 0..400 {
            let n = sizes[i % sizes.len()];
            if i % 7 == 0 {
                handle.send(EngineCommand::Live { channel, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1000 + i as u32, 40 + (i % 40) as u8, 0.7) }).unwrap();
            }
            if i % 11 == 0 {
                handle
                    .send(EngineCommand::Live {
                        channel,
                        event: TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 1000 + (i as u32).saturating_sub(7), 40 + ((i + 7) % 40) as u8),
                    })
                    .unwrap();
            }
            if i % 5 == 0 {
                // timed (MIDI) input: some due now, some held for later blocks, some late
                let now = handle.status.block_start_frame.load(std::sync::atomic::Ordering::Relaxed);
                for (k, at) in [now + 10, now + 5000, now.saturating_sub(100)].into_iter().enumerate() {
                    let event = TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 5000 + i as u32 * 3 + k as u32, 50 + (i % 30) as u8, 0.6);
                    handle.send(EngineCommand::LiveAt { channel, event, stream_frame: at }).unwrap();
                }
            }
            if i == 200 {
                handle.send(EngineCommand::SeekTick(0)).unwrap();
            }
            if i == 300 {
                handle.send(EngineCommand::Panic { source: Some(EventSource::TypingKeyboard) }).unwrap();
            }
            engine.render_block(&mut l[..n], &mut r[..n]);
        }
    });
    assert_eq!(allocs, 0, "allocations on the render path");
    assert_eq!(engine.status().nonfinite_blocks.get(), 0);
}

#[test]
fn wav_export_round_trips_sample_count_and_content() {
    let p = project_with_notes(&[(0, 960, 69)]);
    let dir = std::env::temp_dir().join(format!("rawdawg-engine-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let opts = OfflineOptions { tail_seconds: 0.0, ..Default::default() };
    for (fmt, name) in [(WavFormat::Float32, "f32.wav"), (WavFormat::Pcm24, "p24.wav"), (WavFormat::Pcm16, "p16.wav")] {
        let path = dir.join(name);
        let stats = render_project_to_wav(&p, &opts, fmt, &path).unwrap();
        let mut reader = hound::WavReader::open(&path).unwrap();
        let spec = reader.spec();
        assert_eq!(spec.channels, 2);
        assert_eq!(spec.sample_rate, 48_000);
        assert_eq!(reader.duration() as usize, stats.frames);
        let (l, _, _) = render_project(&p, &opts).unwrap();
        match fmt {
            WavFormat::Float32 => {
                let samples: Vec<f32> = reader.samples::<f32>().map(|s| s.unwrap()).collect();
                for (i, s) in l.iter().enumerate() {
                    assert_eq!(samples[i * 2], *s);
                }
            }
            WavFormat::Pcm24 => {
                let samples: Vec<i32> = reader.samples::<i32>().map(|s| s.unwrap()).collect();
                for (i, s) in l.iter().enumerate().step_by(97) {
                    assert!((samples[i * 2] as f64 / 8_388_607.0 - f64::from(*s)).abs() < 2.0 / 8_388_607.0);
                }
            }
            WavFormat::Pcm16 => {
                let samples: Vec<i16> = reader.samples::<i16>().map(|s| s.unwrap()).collect();
                for (i, s) in l.iter().enumerate().step_by(97) {
                    assert!((f64::from(samples[i * 2]) / 32767.0 - f64::from(*s)).abs() < 3.0 / 32767.0);
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn song_mode_renders_clips_with_tempo_map() {
    let mut p = project_with_notes(&[(0, 960, 69)]);
    let pid = p.patterns[0].id;
    let track = rawdawg_project::Track { id: rawdawg_types::TrackId::new(), name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None };
    let tid = track.id;
    p.tracks.push(track);
    // clip at bar 2, one bar long, looped (pattern is one bar)
    p.clips.push(rawdawg_project::Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: tid,
        start_tick: Tick(3840),
        length_ticks: Tick(3840),
        muted: false,
        content: rawdawg_project::ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(0), looped: true },
    });
    // 60 BPM from bar 2
    p.tempo.push(rawdawg_project::TempoPoint { tick: Tick(3840), us_per_quarter: rawdawg_types::units::UsPerQuarter(1_000_000) });
    let (l, _, stats) = render_project(&p, &OfflineOptions { mode: TransportMode::Song, tail_seconds: 0.0, ..Default::default() }).unwrap();
    // bar 1 at 120 BPM = 96000 frames; bar 2 at 60 BPM = 192000 frames
    assert_eq!(stats.frames, 96_000 + 192_000);
    assert_eq!(peak(&l[..95_900]), 0.0);
    assert!(rms(&l[100_000..140_000]) > 0.02, "note at bar 2 sounds for a whole 60 BPM beat");
    assert!(rms(&l[150_000..180_000]) < 0.01, "note released after one beat");
}

#[test]
fn plan_swap_carries_live_voices_when_state_fingerprint_matches() {
    use std::collections::HashMap;
    let p = project_with_notes(&[(0, 3840, 60)]);
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    let first = compile(&p, 1, 256, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap();
    let live = first.fingerprints.clone();
    engine.install_plan(first.plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    let mut out = Vec::new();
    for _ in 0..40 {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    assert_eq!(engine.status().active_voices.load(std::sync::atomic::Ordering::Relaxed), 1);
    // same instrument state, different mixer gain → carry over, no retrigger
    let mut p2 = p.clone();
    p2.mixer.channels[0].gain_db = rawdawg_types::units::Db(-3.0);
    let second = compile(&p2, 2, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap();
    assert!(second.plan.channels[0].carry_over);
    assert!(second.table_senders.is_empty(), "carried-over instance keeps its live table channel");
    assert!(handle.publish_plan(second.plan).is_ok());
    for _ in 0..40 {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    assert_eq!(engine.status().plan_revision.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert_eq!(engine.status().active_voices.load(std::sync::atomic::Ordering::Relaxed), 1, "voice survived the swap");
    // continuity across the swap boundary (block 40): no gap, no re-attack dip
    let boundary = 40 * 256;
    assert!(rms(&out[boundary - 2048..boundary]) > 0.02 && rms(&out[boundary..boundary + 2048]) > 0.02);
    let max_jump = out[boundary - 256..boundary + 256].windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
    assert!(max_jump < 0.2, "discontinuity at swap: {max_jump}");
    assert_eq!(handle.collect_retired(), 1);
    // changed instrument state → not carried over: fresh processor, old voice gone
    let mut p3 = p2.clone();
    p3.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { name: "other".into(), ..rawdawg_synthesizer::Patch::default() }).unwrap();
    let third = compile(&p3, 3, 256, &limits, &second.fingerprints, &rawdawg_audio_engine::NoAssets).unwrap();
    assert!(!third.plan.channels[0].carry_over);
    assert_eq!(third.table_senders.len(), 1);
    assert!(handle.publish_plan(third.plan).is_ok());
    engine.render_block(&mut l, &mut r);
    assert_eq!(engine.status().active_voices.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn sampler_channel_renders_imported_asset_from_project_folder() {
    use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
    let root = std::env::temp_dir().join(format!("rawdawg-engine-sampler-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // 0.5 s 440 Hz tone, 48 kHz mono 16-bit
    let wav = root.join("tone.wav");
    let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(&wav, spec).unwrap();
    for i in 0..24_000 {
        w.write_sample(((std::f64::consts::TAU * 440.0 * i as f64 / 48_000.0).sin() * 16000.0) as i16).unwrap();
    }
    w.finalize().unwrap();
    let dir = root.join("S.rawdawg");
    let mut p = project_with_notes(&[(0, 960, 69)]);
    rawdawg_project::save_project_dir(&dir, &p).unwrap();
    let asset = rawdawg_project::assets::import_asset(&dir, &wav).unwrap();
    p.assets.push(asset.clone());
    let patch = rawdawg_sampler::SamplerPatch {
        asset_id: Some(asset.id.clone()),
        root_pitch: 69,
        env: rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, decay_s: 0.0, sustain: 1.0, release_s: 0.01 },
        ..rawdawg_sampler::SamplerPatch::default()
    };
    p.channels[0].instrument = rawdawg_project::Instance::native(rawdawg_types::ids::native_types::SAMPLER, serde_json::to_value(&patch).unwrap());
    rawdawg_project::save_project_dir(&dir, &p).unwrap();
    let reloaded = rawdawg_project::load_project_dir(&dir).unwrap();
    let opts = OfflineOptions { tail_seconds: 0.0, project_dir: Some(dir.clone()), ..Default::default() };
    let (l, _, _) = render_project(&reloaded, &opts).unwrap();
    assert!(rms(&l[2000..20_000]) > 0.1, "sampler channel sounds");
    assert!((dominant_frequency(&l[2000..20_000], 48_000.0) - 440.0).abs() < 1.0);
    // without the project folder the asset cannot be resolved: silent, not an error
    let (l2, _, _) = render_project(&reloaded, &OfflineOptions { tail_seconds: 0.0, project_dir: None, ..Default::default() }).unwrap();
    assert_eq!(peak(&l2), 0.0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn editing_notes_while_playing_keeps_note_offs_and_picks_up_new_notes() {
    use std::collections::HashMap;
    // one long note sounding; the edit removes it and adds a later note
    let p = project_with_notes(&[(0, 1920, 60)]);
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    let first = compile(&p, 1, 256, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap();
    let live = first.fingerprints.clone();
    engine.install_plan(first.plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    for _ in 0..20 {
        engine.render_block(&mut l, &mut r);
    }
    assert_eq!(engine.status().active_voices.load(std::sync::atomic::Ordering::Relaxed), 1);
    // edit: the sounding note is deleted, a new note starts at beat 3 (tick 1920 = frame 48000)
    let mut p2 = p.clone();
    p2.patterns[0].lanes[0].notes.clear();
    p2.patterns[0].lanes[0].notes.push(Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(1920),
        duration_ticks: Tick(480),
        pitch: 72,
        velocity: 0.9,
        channel: 0,
    });
    let second = compile(&p2, 2, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap();
    assert!(second.plan.channels[0].carry_over, "instrument untouched: voices carry over");
    assert!(handle.publish_plan(second.plan).is_ok());
    // render up to frame 48000 (block 187): the deleted note's note-off at frame 48000 must still arrive
    let mut out = Vec::new();
    while engine.position_frame() < 48_000 + 6_000 {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    // the deleted note was released at its original end (its release tail is fading) and the new note (C5) dominates
    let f = dominant_frequency(&out[out.len() - 4_000..], 48_000.0);
    assert!((f - 523.25).abs() < 2.0, "new note plays after the edit: {f} Hz");
    // once the release tail is over only the new voice remains: no hanging note from the removed one
    while engine.position_frame() < 48_000 + 11_000 {
        engine.render_block(&mut l, &mut r);
    }
    assert_eq!(engine.status().active_voices.load(std::sync::atomic::Ordering::Relaxed), 1, "old voice released (no hanging note), new voice active");
    assert_eq!(engine.status().dropped_events.get(), 0);
}

#[test]
fn count_in_clicks_then_starts_and_recording_echoes_live_events_with_frames() {
    use std::collections::HashMap;
    let p = project_with_notes(&[(0, 960, 69)]);
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    let first = compile(&p, 1, 256, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap();
    engine.install_plan(first.plan);
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::PlayWithCountIn { beats: 4 }).unwrap();
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    let mut count_in = Vec::new();
    // four beats at 120 BPM = 96 000 frames = 375 blocks of count-in (playback starts at its last frame)
    for _ in 0..374 {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        count_in.extend_from_slice(&l);
    }
    assert!(!engine.status().playing.load(std::sync::atomic::Ordering::Relaxed), "still counting in");
    assert_eq!(engine.position_frame(), 0, "transport did not advance during the count-in");
    l.fill(0.0);
    r.fill(0.0);
    engine.render_block(&mut l, &mut r);
    count_in.extend_from_slice(&l);
    assert!(engine.status().playing.load(std::sync::atomic::Ordering::Relaxed), "count-in finished");
    assert_eq!(engine.position_frame(), 0);
    // clicks at each beat (frames 0, 24000, 48000, 72000), ringing for about 12 300 frames, and
    // silence between them
    for beat in 0..4 {
        let at = beat * 24_000;
        assert!(peak(&count_in[at..at + 500]) > 0.1, "click at beat {beat}");
        assert_eq!(peak(&count_in[at + 13_000..at + 23_000]), 0.0, "no transport notes during the count-in");
    }
    // next block: playing, the scheduled A4 starts at frame 0
    l.fill(0.0);
    engine.render_block(&mut l, &mut r);
    assert!(engine.status().playing.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(engine.position_frame(), 256);
    assert_eq!(engine.status().active_voices.load(std::sync::atomic::Ordering::Relaxed), 1);
    // recording: a live note sent now lands at the start of the next block (frame 256) and is echoed with that frame
    let ch = p.channels[0].id;
    let ev = TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 77, 64, 0.7);
    handle.send(EngineCommand::Live { channel: ch, event: ev }).unwrap();
    engine.render_block(&mut l, &mut r);
    let rec = handle.poll_recorded().expect("recorded event");
    assert_eq!(rec.frame, 256);
    assert_eq!(rec.event.kind, ev.kind);
    assert_eq!(rec.event.source, EventSource::MidiDevice(0));
    assert!(handle.poll_recorded().is_none());
    // not recording → nothing echoed
    handle.send(EngineCommand::SetRecording(false)).unwrap();
    handle.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_off(0, EventSource::MidiDevice(0), 0, 77, 64) }).unwrap();
    engine.render_block(&mut l, &mut r);
    assert!(handle.poll_recorded().is_none());
    assert_eq!(engine.status().record_overflows.get(), 0);
}

fn automation_song(points: Vec<(i64, f32, rawdawg_project::Interpolation)>, mode: rawdawg_project::AutomationMode) -> (Project, rawdawg_types::CurveId) {
    use rawdawg_project::{AutomationCurve, AutomationPoint, AutomationTarget, Clip, ClipContent, Track};
    use rawdawg_types::{ClipId, CurveId, PointId, TrackId};
    // one held note for two bars in song mode, master gain automated
    let mut p = project_with_notes(&[(0, 3840, 60)]);
    let tid = TrackId::new();
    p.tracks.push(Track { id: tid, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.clips.push(Clip {
        split_from: None,
        id: ClipId::new(),
        track_id: tid,
        start_tick: Tick(0),
        length_ticks: Tick(7680),
        muted: false,
        content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick::ZERO, looped: true },
    });
    let curve_id = CurveId::new();
    let curve = AutomationCurve {
        id: curve_id,
        name: "gain".into(),
        target: AutomationTarget { instance_id: p.channels[0].instrument.id, param_id: rawdawg_synthesizer::params::MASTER_GAIN },
        points: points.into_iter().map(|(t, v, i)| AutomationPoint { id: PointId::new(), tick: Tick(t), value: v, interpolation: i }).collect(),
        mode,
        disabled: false,
        pattern_id: None,
    };
    p.automation.push(curve);
    p.clips.push(Clip {
        split_from: None,
        id: ClipId::new(),
        track_id: tid,
        start_tick: Tick(0),
        length_ticks: Tick(7680),
        muted: false,
        content: ClipContent::Automation { curve_id, source_offset_ticks: Tick::ZERO, looped: false },
    });
    (p, curve_id)
}

#[test]
fn automation_curve_schedules_sampled_param_events_and_renders_a_ramp() {
    use rawdawg_audio_engine::schedule::Schedule;
    use rawdawg_project::Interpolation;
    // master gain: 0 at bar 1, linear to 1 at bar 2 (tick 3840), step down to 0.25 at bar 3 start
    let (p, _) =
        automation_song(vec![(0, 0.0, Interpolation::Linear), (3840, 1.0, Interpolation::Linear), (3841, 0.25, Interpolation::Step)], rawdawg_project::AutomationMode::Read);
    let s = Schedule::for_song(&p, &p.tempo_map().unwrap(), SampleRate(48_000)).unwrap();
    assert!(!s.params.is_empty());
    assert_eq!(s.params[0].frame, 0);
    assert_eq!(s.params[0].value, 0.0);
    assert!(s.params.windows(2).all(|w| w[0].frame <= w[1].frame), "sorted by frame");
    let at_bar2 = s.params.iter().filter(|q| q.frame == 96_000).map(|q| q.value).next_back().unwrap();
    assert!((at_bar2 - 1.0).abs() < 1e-6);
    let spacing: Vec<i64> = s.params.windows(2).take(10).map(|w| w[1].frame - w[0].frame).collect();
    assert!(spacing.iter().all(|d| *d == 64), "linear segments sampled every 64 frames: {spacing:?}");
    let step_pt = s.params.iter().find(|q| q.value == 0.25 && q.frame >= 96_000).expect("step point");
    assert_eq!(step_pt.frame, 96_025, "step point exact at its tick (tick 3841 = frame 96025)");
    // offline song render: level rises through bar 1 and drops after the step
    let (l, _, _) = render_project(&p, &OfflineOptions { mode: TransportMode::Song, tail_seconds: 0.0, ..Default::default() }).unwrap();
    let early = rms(&l[4_000..12_000]);
    let mid = rms(&l[44_000..52_000]);
    let late = rms(&l[88_000..95_000]);
    let after = rms(&l[110_000..130_000]);
    assert!(early < mid && mid < late, "ramp: {early} {mid} {late}");
    assert!(late > 0.1 && after < late * 0.5, "step down to 0.25 after bar 2: late {late} after {after}");
    // Off mode produces no events
    let (p_off, _) = automation_song(vec![(0, 0.0, Interpolation::Linear), (3840, 1.0, Interpolation::Linear)], rawdawg_project::AutomationMode::Off);
    assert!(Schedule::for_song(&p_off, &p_off.tempo_map().unwrap(), SampleRate(48_000)).unwrap().params.is_empty());
}

#[test]
fn seeking_into_automation_chases_the_current_value() {
    use rawdawg_project::Interpolation;
    use std::collections::HashMap;
    let (p, _) = automation_song(vec![(0, 0.0, Interpolation::Linear), (3840, 1.0, Interpolation::Linear)], rawdawg_project::AutomationMode::Read);
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    let plan = compile(&p, 1, 256, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    engine.install_plan(plan);
    assert!(handle.send(EngineCommand::SetMode(TransportMode::Song)).is_ok());
    // seek to bar 2 (gain = 1.0 by the curve) and play: no note-on happened at bar 2 start in the pattern
    // (the looped clip retriggers at tick 3840), so the note is heard at full gain right away
    assert!(handle.send(EngineCommand::SeekTick(3840)).is_ok());
    assert!(handle.send(EngineCommand::Play).is_ok());
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    let mut out = Vec::new();
    for _ in 0..40 {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    let chased = rms(&out[2_000..10_000]);
    // compare with starting from 0 where the gain curve starts at 0
    let (mut engine2, mut handle2) = Engine::new(SampleRate(48_000), 256, &limits);
    let plan2 = compile(&p, 1, 256, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    engine2.install_plan(plan2);
    handle2.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
    handle2.send(EngineCommand::Play).unwrap();
    let mut out2 = Vec::new();
    for _ in 0..40 {
        l.fill(0.0);
        r.fill(0.0);
        engine2.render_block(&mut l, &mut r);
        out2.extend_from_slice(&l);
    }
    let from_start = rms(&out2[2_000..10_000]);
    assert!(chased > 0.1, "chased gain is audible: {chased}");
    assert!(from_start < chased * 0.3, "at the start the curve is near 0: {from_start} vs {chased}");
}

/// Project with one synth channel feeding a bus with the given insert chain, plus an
/// optional parallel path (second bus) so summing alignment can be measured.
fn mixer_project(inserts: Vec<rawdawg_project::Instance>) -> (Project, rawdawg_types::MixerChannelId) {
    use rawdawg_project::MixerChannel;
    let mut p = project_with_notes(&[(0, 240, 69)]);
    let master = p.mixer.master_id;
    let bus = rawdawg_types::MixerChannelId::new();
    p.mixer.channels.push(MixerChannel {
        id: bus,
        name: "Bus".into(),
        color: None,
        gain_db: rawdawg_types::units::Db::UNITY,
        pan: rawdawg_types::units::Pan::CENTER,
        mute: false,
        solo: false,
        inserts,
        sends: vec![],
        output_id: Some(master),
    });
    (p, bus)
}

fn latency_insert(frames: u32) -> rawdawg_project::Instance {
    let state = serde_json::json!({ "version": 1, "params": { "latency": frames as f64 / 4096.0 } });
    rawdawg_project::Instance::native(rawdawg_effects::testfx::TYPE_ID, state)
}

fn render_song_or_pattern(p: &Project) -> Vec<f32> {
    let (l, _, _) = render_project(p, &OfflineOptions { tail_seconds: 0.5, ..Default::default() }).unwrap();
    l
}

fn first_onset(buf: &[f32]) -> usize {
    buf.iter().position(|v| v.abs() > 1e-4).unwrap_or(usize::MAX)
}

#[test]
fn insert_latency_is_compensated_at_summing_points_within_one_frame() {
    use rawdawg_project::{Send, SendTap};
    // A: channel → bus(latency 1000) → master ; B: same channel also sent pre-fader to a dry bus → master.
    // Both paths must arrive at the master aligned: the dry bus gets a 1000-frame compensation.
    let (mut p, bus) = mixer_project(vec![latency_insert(1000)]);
    let master = p.mixer.master_id;
    let dry = rawdawg_types::MixerChannelId::new();
    p.mixer.channels.push(rawdawg_project::MixerChannel {
        id: dry,
        name: "Dry".into(),
        color: None,
        gain_db: rawdawg_types::units::Db::UNITY,
        pan: rawdawg_types::units::Pan::CENTER,
        mute: false,
        solo: false,
        inserts: vec![],
        sends: vec![],
        output_id: Some(master),
    });
    p.channels[0].mixer_id = bus;
    p.mixer_channel_mut(bus).unwrap().sends.push(Send { target_id: dry, level_db: rawdawg_types::units::Db::UNITY, tap: SendTap::PreFader, sidechain: false });
    // reference: the channel straight to master (no latency anywhere)
    let mut reference = p.clone();
    reference.channels[0].mixer_id = master;
    reference.mixer_channel_mut(bus).unwrap().sends.clear();
    reference.mixer_channel_mut(bus).unwrap().inserts.clear();
    let r = render_song_or_pattern(&reference);
    let out = render_song_or_pattern(&p);
    let (on_ref, on_out) = (first_onset(&r), first_onset(&out));
    assert_eq!(on_out, on_ref, "an export starts with the song: the longest path (1000 frames) counts once, not twice, and is dropped");
    // the summed signal is exactly twice the reference (both paths aligned): compare shapes
    let n = 20_000;
    let err = (0..n).map(|i| (out[i] - 2.0 * r[i]).abs()).fold(0.0f32, f32::max);
    assert!(err < 1e-4, "misaligned parallel paths: max error {err}");
    // bypassing the latency insert keeps the alignment (true bypass retains latency)
    let mut bypassed = p.clone();
    bypassed.mixer_channel_mut(bus).unwrap().inserts[0].bypass = true;
    let outb = render_song_or_pattern(&bypassed);
    assert_eq!(first_onset(&outb), on_ref);
    let errb = (0..n).map(|i| (outb[i] - 2.0 * r[i]).abs()).fold(0.0f32, f32::max);
    assert!(errb < 1e-4, "bypass broke the alignment: {errb}");
    // compile reports the output latency
    let limits = EngineLimits::DEFAULT;
    let out = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    assert_eq!(out.output_latency, 1000);
    assert!(out.slots.contains_key(&p.mixer_channel(bus).unwrap().inserts[0].id));
}

#[test]
fn sends_pre_post_and_sidechain_route_where_declared() {
    use rawdawg_project::{Send, SendTap};
    let (mut p, bus) = mixer_project(vec![]);
    let master = p.mixer.master_id;
    p.channels[0].mixer_id = bus;
    // the bus is muted at the fader: a post-fader send carries nothing, a pre-fader send still does
    let aux = rawdawg_types::MixerChannelId::new();
    p.mixer.channels.push(rawdawg_project::MixerChannel {
        id: aux,
        name: "Aux".into(),
        color: None,
        gain_db: rawdawg_types::units::Db::UNITY,
        pan: rawdawg_types::units::Pan::CENTER,
        mute: false,
        solo: false,
        inserts: vec![],
        sends: vec![],
        output_id: Some(master),
    });
    p.mixer_channel_mut(bus).unwrap().gain_db = rawdawg_types::units::Db(-60.0);
    p.mixer_channel_mut(bus).unwrap().sends.push(Send { target_id: aux, level_db: rawdawg_types::units::Db(-6.0), tap: SendTap::PostFader, sidechain: false });
    let post = render_song_or_pattern(&p);
    assert!(peak(&post) < 0.01, "post-fader send follows the (−60 dB) fader: {}", peak(&post));
    p.mixer_channel_mut(bus).unwrap().sends[0].tap = SendTap::PreFader;
    let pre = render_song_or_pattern(&p);
    assert!(peak(&pre) > 0.05, "pre-fader send ignores the fader");
    // the send level (−6 dB) scales the aux contribution
    let mut unity = p.clone();
    unity.mixer_channel_mut(bus).unwrap().sends[0].level_db = rawdawg_types::units::Db::UNITY;
    let u = render_song_or_pattern(&unity);
    let ratio = rms(&pre[..10_000]) / rms(&u[..10_000]);
    assert!((ratio - 0.501).abs() < 0.02, "{ratio}");
    // sidechain sends do not reach the target's main input (no insert listens: silence at master)
    p.mixer_channel_mut(bus).unwrap().sends[0].sidechain = true;
    let sc = render_song_or_pattern(&p);
    // only the bus's own −60 dB main output remains
    assert!(peak(&sc) < 0.002 && peak(&sc) < peak(&pre) * 0.01, "sidechain sends never enter the audio path: {}", peak(&sc));
}

/// Another rack channel on `to`, a copy of the first, playing `notes` in the same pattern.
fn add_channel(p: &mut Project, to: rawdawg_types::MixerChannelId, notes: &[(i64, i64, u8)]) {
    let mut ch = p.channels[0].clone();
    ch.id = rawdawg_types::ChannelId::new();
    ch.instrument.id = rawdawg_types::InstanceId::new();
    ch.mixer_id = to;
    let notes = project_with_notes(notes).patterns[0].lanes[0].notes.clone();
    p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: ch.id, notes, controllers: vec![] });
    p.channels.push(ch);
}

#[test]
fn a_solo_silences_what_shares_a_strip_with_the_soloed_channel() {
    // issue #140: two channels on one strip, a third straight on the master, each with a beat of
    // bar 1 to itself; and an audio clip in bar 2, on the master unless its track says otherwise
    use rawdawg_project::{Clip, ClipContent, Track};
    let (dir, mut p, _, _) = audio_clip_project("channel-solo");
    let (mixer, strip) = mixer_project(vec![]);
    p.mixer.channels.push(rawdawg_project::MixerChannel { output_id: Some(p.mixer.master_id), ..mixer.mixer_channel(strip).unwrap().clone() });
    p.channels[0].mixer_id = strip;
    p.patterns[0].lanes[0].notes = project_with_notes(&[(0, 240, 69)]).patterns[0].lanes[0].notes.clone();
    add_channel(&mut p, strip, &[(960, 240, 69)]);
    let master = p.mixer.master_id;
    add_channel(&mut p, master, &[(1920, 240, 69)]);
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.clips.push(Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(0),
        length_ticks: Tick(3840),
        muted: false,
        content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: false },
    });
    // which of the three channels and the clip are heard, with these rack channels soloed and
    // these strips soloed in the mixer
    let heard = |p: &Project, rack: &[usize], strips: &[rawdawg_types::MixerChannelId]| {
        let mut q = p.clone();
        rack.iter().for_each(|i| q.channels[*i].solo = true);
        strips.iter().for_each(|id| q.mixer_channel_mut(*id).unwrap().solo = true);
        let (l, _, _) = render_project(&q, &song_opts(&dir)).unwrap();
        [0, 1, 2, 4].map(|beat| peak(&l[beat * 24_000..][..10_000]) > 0.02)
    };
    assert_eq!(heard(&p, &[], &[]), [true, true, true, true], "no solo");
    assert_eq!(heard(&p, &[0], &[]), [true, false, false, false], "one of the two on the strip");
    assert_eq!(heard(&p, &[1], &[]), [false, true, false, false], "the other one");
    assert_eq!(heard(&p, &[2], &[]), [false, false, true, false], "the one on the master");
    assert_eq!(heard(&p, &[0, 2], &[]), [true, false, true, false], "two channels");
    assert_eq!(heard(&p, &[], &[strip]), [true, true, false, false], "the strip: all that plays into it");
    assert_eq!(heard(&p, &[0], &[strip]), [true, true, false, false], "the strip and a channel on it");
    assert_eq!(heard(&p, &[2], &[strip]), [true, true, true, false], "the strip and a channel elsewhere");
    assert_eq!(heard(&p, &[], &[master]), [false, false, true, true], "the master: what plays straight into it");
    let mut muted = p.clone();
    muted.channels[0].mute = true;
    assert_eq!(heard(&muted, &[0], &[]), [false; 4], "a muted channel stays silent soloed");
    // the audio clip on the strip, with the two channels
    p.tracks[0].mixer_id = Some(strip);
    assert_eq!(heard(&p, &[0], &[]), [true, false, false, false], "a channel, not the clip on its strip");
    assert_eq!(heard(&p, &[], &[strip]), [true, true, false, true], "the strip, with the clip on it");
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn a_soloed_channel_keeps_every_channel_of_the_strip_that_keys_it() {
    // a pad behind a gate that two drums on one strip open, in beats 2 and 3
    use rawdawg_project::{Instance, Send, SendTap};
    let gate = serde_json::json!({ "version": 1, "params": { "sidechain": 1.0, "attack": 0.0, "hold": 0.2, "release": 0.2 } });
    let (mut p, pad) = mixer_project(vec![Instance::native("native.fx.gate", gate)]);
    p.channels[0].mixer_id = pad;
    p.patterns[0].lanes[0].notes = project_with_notes(&[(0, 3840, 57)]).patterns[0].lanes[0].notes.clone();
    let drums = rawdawg_types::MixerChannelId::new();
    let master = p.mixer.master_id;
    let send = Send { target_id: pad, level_db: rawdawg_types::units::Db::UNITY, tap: SendTap::PreFader, sidechain: true };
    p.mixer.channels.push(rawdawg_project::MixerChannel { id: drums, inserts: vec![], sends: vec![send], output_id: Some(master), ..p.mixer_channel(pad).unwrap().clone() });
    add_channel(&mut p, drums, &[(960, 240, 69)]);
    add_channel(&mut p, drums, &[(1920, 240, 69)]);
    p.channels[0].solo = true;
    let soloed = render_song_or_pattern(&p);
    // what the pad sounds like with the drums only keying it
    p.channels[0].solo = false;
    p.mixer_channel_mut(drums).unwrap().mute = true;
    let keyed = render_song_or_pattern(&p);
    for beat in [1, 2] {
        assert!(peak(&keyed[beat * 24_000..][..6_000]) > 0.05, "beat {beat}: the drum opens the gate");
    }
    assert!(peak(&keyed[..23_000]) < 0.01, "closed before the first drum");
    assert_eq!(soloed, keyed);
}

#[test]
fn a_solo_keeps_all_that_keys_it_and_nothing_else() {
    // a pad behind a gate, keyed by a strip with a drum of its own (beat 2), a strip playing into
    // it (beat 3) and one sending to it (beat 4). The keying strip also sends to the pad's strip,
    // and the pad to an echo bus: a solo of the pad silences both. A late strip plays into the
    // pad's, so all else that reaches it waits
    use rawdawg_project::{Instance, MixerChannel, Send, SendTap};
    use rawdawg_types::units::Db;
    let gate = serde_json::json!({ "version": 1, "params": { "sidechain": 1.0, "attack": 0.0, "hold": 0.2, "release": 0.2 } });
    let (mut p, pad) = mixer_project(vec![Instance::native("native.fx.gate", gate)]);
    p.channels[0].mixer_id = pad;
    p.patterns[0].lanes[0].notes = project_with_notes(&[(0, 3840, 57)]).patterns[0].lanes[0].notes.clone();
    let master = p.mixer.master_id;
    let plain = MixerChannel { inserts: vec![], ..p.mixer_channel(pad).unwrap().clone() };
    let mut strip = |output_id, sends| {
        let id = rawdawg_types::MixerChannelId::new();
        p.mixer.channels.push(MixerChannel { id, sends, output_id: Some(output_id), ..plain.clone() });
        id
    };
    let send = |target_id, tap, sidechain| Send { target_id, level_db: Db::UNITY, tap, sidechain };
    let key = strip(master, vec![send(pad, SendTap::PostFader, true), send(pad, SendTap::PreFader, false)]);
    let into = strip(key, vec![]);
    let sending = strip(master, vec![send(key, SendTap::PostFader, false)]);
    let echo = strip(master, vec![]);
    let nowhere = strip(master, vec![]);
    let late = strip(pad, vec![]);
    p.mixer_channel_mut(late).unwrap().inserts = vec![latency_insert(500)];
    p.mixer_channel_mut(nowhere).unwrap().mute = true;
    p.mixer_channel_mut(pad).unwrap().sends = vec![send(echo, SendTap::PostFader, false)];
    for (beat, to) in [(1, key), (2, into), (3, sending)] {
        add_channel(&mut p, to, &[(960 * beat, 240, 69)]);
    }
    let mut soloed = p.clone();
    soloed.channels[0].solo = true;
    // the same without a solo: the others only key the pad
    p.mixer_channel_mut(key).unwrap().sends.pop();
    p.mixer_channel_mut(key).unwrap().output_id = Some(nowhere);
    p.mixer_channel_mut(sending).unwrap().output_id = Some(nowhere);
    p.mixer_channel_mut(pad).unwrap().sends.clear();
    let keyed = render_song_or_pattern(&p);
    for beat in 1..4 {
        assert!(peak(&keyed[beat * 24_000..][..6_000]) > 0.05, "beat {}: the drum opens the gate", beat + 1);
    }
    assert!(peak(&keyed[..23_000]) < 0.01, "closed before the first drum");
    assert!(render_song_or_pattern(&soloed) == keyed, "the soloed pad is heard as its drums key it");
    // the echo bus is silenced itself: its meter shows nothing
    let limits = EngineLimits::DEFAULT;
    let out = compile(&soloed, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(out.plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
    (0..150).for_each(|_| engine.render_block(&mut l, &mut r));
    let meter = |id| handle.status.mixer_peak_l[soloed.mixer.channels.iter().position(|m| m.id == id).unwrap()].load();
    assert!(meter(pad) > 0.05, "{}", meter(pad));
    assert_eq!(meter(echo), 0.0);
}

#[test]
fn insert_effect_processes_audio_receives_params_and_carries_over() {
    use std::collections::HashMap;
    // EQ insert on the bus with a −24 dB bell at 440 Hz and Q 1 (note A4)
    let eq_state =
        serde_json::json!({ "version": 1, "params": { "band0.on": 0.0, "band1.on": 1.0, "band1.kind": 0.0, "band1.freq": 0.4475, "band1.gain": 0.0, "band1.q": 0.4675 } });
    let (mut p, bus) = mixer_project(vec![rawdawg_project::Instance::native(rawdawg_effects::eq::TYPE_ID, eq_state)]);
    p.channels[0].mixer_id = bus;
    p.patterns[0].lanes[0].notes[0].duration_ticks = Tick(3840);
    // a pure sine so the bell on the fundamental is the whole story
    let sine =
        rawdawg_synthesizer::Patch { layers: vec![rawdawg_synthesizer::patch::Layer::basic(rawdawg_dsp::oscillator::BasicWave::Sine)], ..rawdawg_synthesizer::Patch::default() };
    p.channels[0].instrument.state = serde_json::to_value(&sine).unwrap();
    let cut = render_song_or_pattern(&p);
    let mut flat = p.clone();
    flat.mixer_channel_mut(bus).unwrap().inserts[0].bypass = true;
    let dry = render_song_or_pattern(&flat);
    let ratio = rms(&cut[20_000..40_000]) / rms(&dry[20_000..40_000]);
    assert!(ratio < 0.2, "−24 dB bell on the fundamental: ratio {ratio}");
    // live parameter change through the engine command reaches the insert (gain back to 0 dB)
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    let out = compile(&p, 1, 256, &limits, &HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap();
    let fx_id = p.mixer_channel(bus).unwrap().inserts[0].id;
    let live = out.fingerprints.clone();
    engine.install_plan(out.plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    let mut quiet = Vec::new();
    for _ in 0..100 {
        l.fill(0.0);
        engine.render_block(&mut l, &mut r);
        quiet.extend_from_slice(&l);
    }
    handle.send(EngineCommand::Param { instance: fx_id, id: rawdawg_types::ParamId(rawdawg_effects::eq::band_param(1, rawdawg_effects::eq::B_GAIN)), value: 0.5 }).unwrap();
    let mut loud = Vec::new();
    for _ in 0..100 {
        l.fill(0.0);
        engine.render_block(&mut l, &mut r);
        loud.extend_from_slice(&l);
    }
    assert!(rms(&loud[12_000..]) > rms(&quiet[12_000..]) * 4.0, "param event restored the level: {} vs {}", rms(&loud[12_000..]), rms(&quiet[12_000..]));
    assert_eq!(engine.status().dropped_events.get(), 0);
    // a plan swap with the same insert state carries the insert over (no reset glitch) and keeps playing
    let mut p2 = p.clone();
    p2.mixer_channel_mut(bus).unwrap().gain_db = rawdawg_types::units::Db(-1.0);
    let second = compile(&p2, 2, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap();
    assert!(second.plan.mixer.iter().find(|m| m.id == bus).unwrap().inserts[0].carry_over);
    assert!(handle.publish_plan(second.plan).is_ok());
    for _ in 0..10 {
        engine.render_block(&mut l, &mut r);
    }
    assert_eq!(engine.status().plan_revision.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert!(engine.status().active_voices.load(std::sync::atomic::Ordering::Relaxed) >= 1);
}

/// A project folder with a 0.5 s 440 Hz tone imported as an asset, an "Audio" track and
/// one audio clip of it at bar 2 (song mode). Returns (project dir, project, track id, clip id).
fn audio_clip_project(tag: &str) -> (std::path::PathBuf, Project, rawdawg_types::TrackId, rawdawg_types::ClipId) {
    use rawdawg_project::{Clip, ClipContent, Track};
    let root = std::env::temp_dir().join(format!("rawdawg-engine-clip-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let wav = root.join("tone.wav");
    let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(&wav, spec).unwrap();
    for i in 0..24_000 {
        w.write_sample(((std::f64::consts::TAU * 440.0 * i as f64 / 48_000.0).sin() * 16000.0) as i16).unwrap();
    }
    w.finalize().unwrap();
    let dir = root.join("A.rawdawg");
    let mut p = Project::new_default("clips", serde_json::json!({}));
    rawdawg_project::save_project_dir(&dir, &p).unwrap();
    let asset = rawdawg_project::assets::import_asset(&dir, &wav).unwrap();
    p.assets.push(asset.clone());
    let tid = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: tid, name: "Audio".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    let cid = rawdawg_types::ClipId::new();
    p.clips.push(Clip {
        split_from: None,
        id: cid,
        track_id: tid,
        start_tick: Tick(3840),
        length_ticks: Tick(960),
        muted: false,
        content: ClipContent::Audio {
            asset_id: asset.id.clone(),
            source_offset_frames: 0,
            source_length_frames: 24_000,
            gain_db: rawdawg_types::units::Db(0.0),
            fade_in_frames: 0,
            fade_out_frames: 0,
            playback_rate: 1.0,
            fade_in_offset_frames: 0,
            fade_out_offset_frames: 0,
        },
    });
    // an extra bar of silence keeps the song end past the clip
    rawdawg_project::save_project_dir(&dir, &p).unwrap();
    (dir, p, tid, cid)
}

fn song_opts(dir: &std::path::Path) -> OfflineOptions {
    // unprotected: the master limiter's 1 ms lookahead would shift every onset by 48 frames
    OfflineOptions { mode: TransportMode::Song, tail_seconds: 0.0, end_tick: Some(Tick(3840 * 2)), project_dir: Some(dir.to_path_buf()), unprotected: true, ..Default::default() }
}

#[test]
fn audio_clip_plays_at_its_bar_in_song_mode_with_gain_rate_and_fades() {
    use rawdawg_project::ClipContent;
    let (dir, mut p, _tid, _cid) = audio_clip_project("basic");
    let (l, r, stats) = render_project(&p, &song_opts(&dir)).unwrap();
    assert_eq!(stats.nonfinite_blocks, 0);
    // bar 2 at 120 BPM = 2.0 s = frame 96 000; 0.5 s long
    let onset = first_onset(&l);
    assert!((onset as i64 - 96_000).abs() <= 2, "onset at frame {onset}");
    assert!(peak(&l[..95_990]) == 0.0, "silence before the clip");
    assert!((dominant_frequency(&l[96_500..110_000], 48_000.0) - 440.0).abs() < 1.0);
    assert!(peak(&l[96_000..120_000]) > 0.45 && peak(&l[96_000..120_000]) < 0.5, "16000/32768 ≈ 0.488: {}", peak(&l[96_000..120_000]));
    let last = l.iter().rposition(|v| v.abs() > 1e-4).unwrap();
    assert!((last as i64 - 120_000).abs() <= 4, "clip ends after 0.5 s: {last}");
    assert!(l.iter().zip(&r).skip(96_000).take(20_000).all(|(a, b)| (a - b).abs() < 1e-6), "mono asset feeds both channels");
    // gain −6 dB, rate 2 (an octave up, half as long), 100 ms fades
    if let ClipContent::Audio { gain_db, playback_rate, fade_in_frames, fade_out_frames, .. } = &mut p.clips[0].content {
        *gain_db = rawdawg_types::units::Db(-6.0);
        *playback_rate = 2.0;
        *fade_in_frames = 4800;
        *fade_out_frames = 4800;
    }
    let (l2, _, _) = render_project(&p, &song_opts(&dir)).unwrap();
    assert!((dominant_frequency(&l2[97_000..106_000], 48_000.0) - 880.0).abs() < 2.0, "rate 2 doubles the pitch");
    let last2 = l2.iter().rposition(|v| v.abs() > 1e-4).unwrap();
    assert!((last2 as i64 - 108_000).abs() <= 4, "rate 2 halves the length: {last2}");
    let pk = peak(&l2[100_000..104_000]);
    assert!((pk / 0.488 - 0.501).abs() < 0.03, "−6 dB: {pk}");
    // the fades ramp in and out (2 400 output frames each at rate 2)
    assert!(rms(&l2[96_000..96_400]) < rms(&l2[98_400..98_800]) * 0.35, "fade in");
    assert!(rms(&l2[107_500..107_900]) < rms(&l2[104_000..104_400]) * 0.35, "fade out");
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

/// Issue #149: a recording keeps its speed at any tempo, so the song (its export and its loop)
/// lasts until the last one has finished: a raised tempo cut its end off, a lowered one added
/// silence after it.
#[test]
fn the_song_lasts_until_its_last_recording_has_finished_at_any_tempo() {
    use rawdawg_project::{ClipContent, TempoPoint};
    use rawdawg_types::units::UsPerQuarter;
    let (dir, mut p, _tid, _cid) = audio_clip_project("song-end");
    let whole = OfflineOptions { end_tick: None, ..song_opts(&dir) };
    let mut cache = rawdawg_audio_engine::ProjectAssetCache::new(Some(dir.clone()));
    cache.sync(Some(dir.clone()), &p);
    // the 24 000-frame recording starts at bar 2. At 150 BPM it ended after 19 200 frames
    for bpm in [120.0, 150.0, 60.0] {
        p.tempo[0].us_per_quarter = UsPerQuarter::from_bpm(bpm).unwrap();
        let bar = (4.0 * 60.0 * 48_000.0 / bpm) as usize;
        let (l, _, stats) = render_project(&p, &whole).unwrap();
        assert_eq!(stats.frames, bar + 24_000, "{bpm} BPM");
        assert!(peak(&l[bar + 23_800..]) > 0.4, "{bpm} BPM: it is heard to its end");
        let plan = compile(&p, 1, 256, &EngineLimits::DEFAULT, &Default::default(), &cache).unwrap().plan;
        assert_eq!(plan.song_schedule.loop_end_frame as usize, bar + 24_000, "{bpm} BPM: the song loops there");
    }
    // the same at another export rate, and played at twice the speed
    p.tempo[0].us_per_quarter = UsPerQuarter::from_bpm(150.0).unwrap();
    let (_, _, stats) = render_project(&p, &OfflineOptions { sample_rate: Some(SampleRate(96_000)), ..whole.clone() }).unwrap();
    assert_eq!(stats.frames, 2 * (76_800 + 24_000));
    let set_rate = |p: &mut Project, rate: f64| {
        if let ClipContent::Audio { playback_rate, .. } = &mut p.clips[0].content {
            *playback_rate = rate;
        }
    };
    set_rate(&mut p, 2.0);
    assert_eq!(render_project(&p, &whole).unwrap().2.frames, 76_800 + 12_000);
    set_rate(&mut p, 1.0);
    // a tempo change while it plays: 200 ms to beat 2 of the bar at 300 BPM, then 300 ms at 60
    p.tempo[0].us_per_quarter = UsPerQuarter::from_bpm(300.0).unwrap();
    p.tempo.push(TempoPoint { tick: Tick(3840 + 960), us_per_quarter: UsPerQuarter(1_000_000) });
    assert_eq!(render_project(&p, &whole).unwrap().2.frames, 38_400 + 24_000);
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

/// Issue #149: how long an audio clip plays when its file is too long for memory (measured on
/// disk) or missing (as the project describes it; the clip's own length when it does not).
#[test]
fn a_clips_played_length_is_measured_on_the_file_it_has() {
    use rawdawg_audio_engine::plan::played_length;
    let (dir, mut p, id) = long_clip_project("played-length");
    p.tempo[0].us_per_quarter = rawdawg_types::units::UsPerQuarter::from_bpm(150.0).unwrap();
    let tempo = p.tempo_map().unwrap();
    let mut cache = rawdawg_audio_engine::ProjectAssetCache::new(Some(dir.clone()));
    cache.sync(Some(dir.clone()), &p);
    let played = |p: &Project, assets: &dyn rawdawg_audio_engine::AssetResolver| played_length(p, &tempo, SampleRate(48_000), assets, &p.clips[1]).0;
    // 2 s at 150 BPM: 5 beats
    assert_eq!(played(&p, &cache), 4800, "streamed");
    assert_eq!(played(&p, &rawdawg_audio_engine::NoAssets), 3840, "nothing known of the file");
    let asset = p.assets.iter_mut().find(|a| a.id == id).unwrap();
    (asset.original_rate_hz, asset.frames) = (Some(48_000), Some(150 * 48_000));
    assert_eq!(played(&p, &rawdawg_audio_engine::NoAssets), 4800, "described by the project");
    // the file holds only 1 s of the clip's piece
    p.assets.iter_mut().find(|a| a.id == id).unwrap().frames = Some(101 * 48_000);
    assert_eq!(played(&p, &rawdawg_audio_engine::NoAssets), 2400, "a shorter file");
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn audio_clips_follow_track_routing_mute_and_pattern_mode() {
    use rawdawg_project::{MixerChannel, Send, SendTap};
    let (dir, mut p, tid, _cid) = audio_clip_project("routing");
    // pattern mode never plays clips
    let opts_pattern = OfflineOptions { tail_seconds: 0.0, end_tick: Some(Tick(3840 * 2)), project_dir: Some(dir.clone()), ..Default::default() };
    let (lp, _, _) = render_project(&p, &opts_pattern).unwrap();
    assert_eq!(peak(&lp), 0.0, "pattern mode: no audio clips");
    // muted track: silent
    p.tracks[0].mute = true;
    let (lm, _, _) = render_project(&p, &song_opts(&dir)).unwrap();
    assert_eq!(peak(&lm), 0.0, "muted track");
    p.tracks[0].mute = false;
    // routed to a bus: the bus's fader applies; a muted bus silences it
    let master = p.mixer.master_id;
    let bus = rawdawg_types::MixerChannelId::new();
    p.mixer.channels.push(MixerChannel {
        id: bus,
        name: "Bus".into(),
        color: None,
        gain_db: rawdawg_types::units::Db(-12.0),
        pan: rawdawg_types::units::Pan::CENTER,
        mute: false,
        solo: false,
        inserts: vec![],
        sends: vec![Send { target_id: master, level_db: rawdawg_types::units::Db(0.0), tap: SendTap::PostFader, sidechain: false }],
        output_id: None,
    });
    let bus_idx = p.mixer.channels.len() - 1;
    p.tracks.iter_mut().find(|t| t.id == tid).unwrap().mixer_id = Some(bus);
    rawdawg_project::validate(&p).unwrap();
    let (lb, _, _) = render_project(&p, &song_opts(&dir)).unwrap();
    let pk = peak(&lb[96_000..120_000]);
    assert!((pk / 0.488 - 0.251).abs() < 0.03, "bus fader −12 dB applies: {pk}");
    p.mixer.channels[bus_idx].mute = true;
    let (lmb, _, _) = render_project(&p, &song_opts(&dir)).unwrap();
    assert_eq!(peak(&lmb), 0.0, "muted bus");
    // a missing asset is silence, not an error
    p.mixer.channels[bus_idx].mute = false;
    let (lo, _, _) = render_project(&p, &OfflineOptions { project_dir: None, ..song_opts(&dir) }).unwrap();
    assert_eq!(peak(&lo), 0.0);
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn a_soloed_track_plays_alone_with_the_automation_and_the_length_of_the_song() {
    // issue #139: Solo on a playlist track did nothing. Bar 1: a pattern clip; bar 2: an audio
    // clip on a track of its own; bar 3: the pattern again on a third track; and the synth's volume
    // automated there, on a fourth; the song ends with bar 4, a clip on a fifth
    use rawdawg_project::{AutomationCurve, AutomationMode, AutomationPoint, AutomationTarget, Clip, ClipContent, Interpolation, Track};
    use rawdawg_types::{ClipId, CurveId, TrackId};
    let (dir, mut p, _, _) = audio_clip_project("solo");
    p.patterns[0].lanes[0].notes = project_with_notes(&[(0, 960, 69)]).patterns[0].lanes[0].notes.clone();
    let target = AutomationTarget { instance_id: p.channels[0].instrument.id, param_id: rawdawg_synthesizer::params::MASTER_GAIN };
    let point = |tick, value| AutomationPoint { id: rawdawg_types::PointId::new(), tick: Tick(tick), value, interpolation: Interpolation::Step };
    let curve = AutomationCurve {
        id: CurveId::new(),
        name: "Gain".into(),
        target,
        points: vec![point(0, 0.0), point(960, 0.0)],
        mode: AutomationMode::Read,
        disabled: false,
        pattern_id: None,
    };
    let mut add = |start: i64, content: ClipContent| {
        let track = TrackId::new();
        p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
        p.clips.push(Clip { split_from: None, id: ClipId::new(), track_id: track, start_tick: Tick(start), length_ticks: Tick(3840), muted: false, content });
    };
    let pattern = ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: false };
    add(0, pattern.clone());
    add(2 * 3840, pattern.clone());
    add(2 * 3840, ClipContent::Automation { curve_id: curve.id, source_offset_ticks: Tick(0), looped: false });
    add(3 * 3840, pattern);
    p.automation.push(curve);
    rawdawg_project::validate(&p).unwrap();
    // (the tracks: audio, pattern in bar 1, pattern in bar 3, automation, pattern in bar 4)
    let bars = |p: &Project| {
        let (l, _, _) = render_project(p, &OfflineOptions { end_tick: None, ..song_opts(&dir) }).unwrap();
        assert_eq!(l.len(), 4 * 96_000, "a solo leaves the song as long as it is");
        [0, 1, 2].map(|bar| peak(&l[bar * 96_000 + 4_800..][..38_400]) > 0.02)
    };
    let soloed = |which: &[usize]| {
        let mut q = p.clone();
        which.iter().for_each(|i| q.tracks[*i].solo = true);
        q
    };
    // in bar 3 the automation turns the synth down to silence
    assert_eq!(bars(&soloed(&[])), [true, true, false], "no solo");
    assert_eq!(bars(&soloed(&[0])), [false, true, false], "the audio track");
    assert_eq!(bars(&soloed(&[1])), [true, false, false], "a pattern track");
    assert_eq!(bars(&soloed(&[0, 1])), [true, true, false], "two tracks");
    assert_eq!(bars(&soloed(&[2])), [false, false, false], "its automation still plays, from a track that is not soloed");
    let mut muted = soloed(&[2]);
    muted.tracks[3].mute = true;
    assert_eq!(bars(&muted), [false, false, true], "unless that track is muted");
    let mut both = soloed(&[0, 1]);
    both.tracks[1].mute = true;
    assert_eq!(bars(&both), [false, true, false], "a muted track stays silent soloed");
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn audio_clips_restart_at_the_loop_wrap_and_render_allocation_free() {
    use rawdawg_project::LoopRange;
    let (dir, mut p, _tid, _cid) = audio_clip_project("loop");
    // loop bars 2–3 (frames 96 000..192 000): the clip at bar 2 restarts at every wrap
    p.r#loop = Some(LoopRange { start_tick: Tick(3840), end_tick: Tick(7680), enabled: true });
    let mut cache = rawdawg_audio_engine::ProjectAssetCache::new(Some(dir.clone()));
    cache.sync(Some(dir.clone()), &p);
    let limits = EngineLimits::DEFAULT;
    let plan = compile(&p, 1, 256, &limits, &Default::default(), &cache).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    assert!(handle.send(EngineCommand::SetMode(TransportMode::Song)).is_ok());
    assert!(handle.send(EngineCommand::SeekTick(3840)).is_ok());
    assert!(handle.send(EngineCommand::Play).is_ok());
    let mut out = Vec::new();
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    for _ in 0..(144_000 / 256) {
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    // first pass: 0.5 s of tone, then silence until the wrap at 2 s (96 000 frames played)
    assert!(rms(&out[1000..20_000]) > 0.2);
    assert!(peak(&out[30_000..95_000]) == 0.0, "silence after the clip before the wrap");
    assert!(rms(&out[97_000..110_000]) > 0.2, "the clip restarts after the loop wrap");
    assert!((dominant_frequency(&out[97_000..110_000], 48_000.0) - 440.0).abs() < 1.0);
    // steady state is allocation-free
    let (_, allocs) = measure_rt(|| {
        for _ in 0..16 {
            engine.render_block(&mut l, &mut r);
        }
    });
    assert_eq!(allocs, 0, "audio clip playback allocates");
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn flac_export_decodes_back_exactly_and_stems_share_the_render_length() {
    use rawdawg_audio_engine::offline::{ExportFormat, ExportStep, export_project, export_stems, render_project_with};
    let root = std::env::temp_dir().join(format!("rawdawg-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let p = project_with_notes(&[(0, 960, 69), (1920, 960, 64)]);
    let opts = OfflineOptions { tail_seconds: 0.25, ..Default::default() };
    let (l, r, stats) = render_project(&p, &opts).unwrap();
    for (format, tol) in [(ExportFormat::Flac24, 2.0 / 8_388_607.0), (ExportFormat::Flac16, 3.0 / 32767.0), (ExportFormat::Wav(WavFormat::Float32), 0.0)] {
        let path = root.join(format!("out-{}.{}", format.label().replace(' ', "_"), format.extension()));
        let mut calls = 0;
        let mut last = 0;
        let mut asked = Vec::new();
        let st = export_project(&p, &opts, format, &path, &mut |step| {
            let ExportStep::Rendering(done, total) = step else {
                asked.push(step);
                return true;
            };
            calls += 1;
            assert!(done >= last && done <= total, "progress monotonic");
            last = done;
            true
        })
        .unwrap();
        assert_eq!(st.frames, stats.frames);
        assert_eq!(last, stats.frames, "progress reaches the end");
        assert_eq!(asked, [ExportStep::Writing(0, 1), ExportStep::Publishing]);
        assert!(calls > 10);
        let decoded = rawdawg_sampler::decode::decode_file(&path).unwrap();
        assert_eq!(decoded.sample_rate, 48_000);
        assert_eq!(decoded.channels.len(), 2, "{}", format.label());
        assert_eq!(decoded.frames(), stats.frames, "{}: exact sample count", format.label());
        let max_err = decoded.channels[0].iter().zip(&l).chain(decoded.channels[1].iter().zip(&r)).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(max_err <= tol as f32 + 1e-7, "{}: max error {max_err} > {tol}", format.label());
    }
    // cancel: the callback refuses after a few blocks
    let mut n = 0;
    let err = render_project_with(
        &p,
        &opts,
        &mut |_, _| {
            n += 1;
            n < 5
        },
        None,
    )
    .unwrap_err();
    assert!(matches!(err, rawdawg_audio_engine::offline::RenderError::Cancelled));
    assert_eq!(n, 5);
    // stems: one file per mixer channel (channel + master), same length, unique sanitized names
    let mut p2 = p.clone();
    p2.mixer.channels[1].name = "Lead / Synth?".into();
    let master = p2.mixer.master_id;
    p2.mixer.channels.push(rawdawg_project::MixerChannel {
        id: rawdawg_types::MixerChannelId::new(),
        name: "Lead / Synth?".into(),
        color: None,
        gain_db: rawdawg_types::units::Db(0.0),
        pan: rawdawg_types::units::Pan::CENTER,
        mute: false,
        solo: false,
        inserts: vec![],
        sends: vec![],
        output_id: Some(master),
    });
    let dir = root.join("stems");
    let (files, st) = export_stems(&p2, &opts, ExportFormat::Wav(WavFormat::Float32), &dir, &mut |_| true).unwrap();
    assert_eq!(files.len(), 3);
    let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
    assert!(names.iter().all(|n| !n.contains('/') && !n.contains('?')), "{names:?}");
    assert_eq!(names.iter().collect::<std::collections::HashSet<_>>().len(), 3, "unique: {names:?}");
    let mut lens = Vec::new();
    for f in &files {
        let d = rawdawg_sampler::decode::decode_file(&f.path).unwrap();
        lens.push(d.frames());
        assert_eq!(d.frames(), st.frames, "{}", f.name);
    }
    // the instrument channel's stem carries the notes; the master stem is the mix (limiter aside)
    let ch_stem = rawdawg_sampler::decode::decode_file(&files.iter().find(|f| f.mixer_id == p2.mixer.channels[1].id).unwrap().path).unwrap();
    assert!(rms(&ch_stem.channels[0][..20_000]) > 0.05);
    let master_stem = rawdawg_sampler::decode::decode_file(&files.iter().find(|f| f.mixer_id == master).unwrap().path).unwrap();
    assert!((rms(&master_stem.channels[0][..20_000]) - rms(&l[..20_000])).abs() < 1e-3);
    let empty = rawdawg_sampler::decode::decode_file(&files[2].path).unwrap();
    assert_eq!(peak(&empty.channels[0]), 0.0, "an unused bus exports a silent stem of full length");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn browser_preview_plays_an_asset_once_at_its_gain_and_can_be_stopped() {
    use std::sync::atomic::Ordering;
    let limits = EngineLimits::DEFAULT;
    let p = project_with_notes(&[]);
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    // a 0.25 s 1 kHz tone at 96 kHz: played at 48 kHz it must still be 1 kHz (rate converted)
    let tone: Vec<f32> = (0..24_000).map(|i| (std::f64::consts::TAU * 1000.0 * i as f64 / 96_000.0).sin() as f32 * 0.5).collect();
    let asset = rawdawg_sampler::SampleAsset::mono("tone", 96_000, tone);
    let held = asset.clone();
    assert!(handle.send(EngineCommand::PreviewSample { asset, gain: 0.25 }).is_ok());
    let mut out = Vec::new();
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    for _ in 0..80 {
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    assert!(!handle.status.preview_active.load(Ordering::Relaxed), "preview ended by itself (0.25 s < 80 blocks)");
    assert!((dominant_frequency(&out[..8192], 48_000.0) - 1000.0).abs() < 2.0, "rate converted");
    let pk = peak(&out[..12_000]);
    assert!((pk - 0.125).abs() < 0.01, "0.5 × gain 0.25: {pk}");
    assert_eq!(peak(&out[13_000..]), 0.0, "silence after the asset ends (12 000 output frames)");
    // stop early
    assert!(handle.send(EngineCommand::PreviewSample { asset: held.clone(), gain: 0.25 }).is_ok());
    engine.render_block(&mut l, &mut r);
    assert!(handle.status.preview_active.load(Ordering::Relaxed));
    assert!(peak(&l) > 0.1);
    assert!(handle.send(EngineCommand::StopPreview).is_ok());
    engine.render_block(&mut l, &mut r);
    assert!(!handle.status.preview_active.load(Ordering::Relaxed));
    // the master limiter's 1 ms lookahead still carries the previous block's tail: the next block is silent
    engine.render_block(&mut l, &mut r);
    assert_eq!(peak(&l), 0.0);
    // steady state with a preview running is allocation-free
    assert!(handle.send(EngineCommand::PreviewSample { asset: held.clone(), gain: 0.25 }).is_ok());
    let (_, allocs) = measure_rt(|| {
        for _ in 0..8 {
            engine.render_block(&mut l, &mut r);
        }
    });
    assert_eq!(allocs, 0);
    drop(held);
}

/// A 150 s mono file (440 Hz for 75 s, then 880 Hz): longer than the resident limit, so
/// it streams. Returns (project dir, project, asset id).
fn long_clip_project(tag: &str) -> (std::path::PathBuf, Project, rawdawg_types::AssetId) {
    use rawdawg_project::{Clip, ClipContent, Track};
    let root = std::env::temp_dir().join(format!("rawdawg-stream-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let wav = root.join("long.wav");
    let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(&wav, spec).unwrap();
    let total = 150 * 48_000usize;
    for i in 0..total {
        let f = if i < total / 2 { 440.0 } else { 880.0 };
        w.write_sample(((std::f64::consts::TAU * f * i as f64 / 48_000.0).sin() * 16000.0) as i16).unwrap();
    }
    w.finalize().unwrap();
    let dir = root.join("L.rawdawg");
    let mut p = Project::new_default("stream", serde_json::json!({}));
    rawdawg_project::save_project_dir(&dir, &p).unwrap();
    let asset = rawdawg_project::assets::import_asset(&dir, &wav).unwrap();
    p.assets.push(asset.clone());
    let tid = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: tid, name: "Audio".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    // bar 1: the first 2 s of the file; bar 2: 2 s from 100 s into the file (880 Hz region)
    for (bar, offset) in [(0i64, 0u64), (1, 100 * 48_000)] {
        p.clips.push(Clip {
            split_from: None,
            id: rawdawg_types::ClipId::new(),
            track_id: tid,
            start_tick: Tick(bar * 3840),
            length_ticks: Tick(3840),
            muted: false,
            content: ClipContent::Audio {
                asset_id: asset.id.clone(),
                source_offset_frames: offset,
                source_length_frames: 96_000,
                gain_db: rawdawg_types::units::Db(0.0),
                fade_in_frames: 0,
                fade_out_frames: 0,
                playback_rate: 1.0,
                fade_in_offset_frames: 0,
                fade_out_offset_frames: 0,
            },
        });
    }
    rawdawg_project::save_project_dir(&dir, &p).unwrap();
    (dir, p, asset.id)
}

#[test]
fn long_audio_clips_stream_from_disk_with_accurate_offsets_and_no_dropouts_offline() {
    use rawdawg_audio_engine::AssetResolver;
    let (dir, p, id) = long_clip_project("offline");
    let mut cache = rawdawg_audio_engine::ProjectAssetCache::new(Some(dir.clone()));
    cache.sync(Some(dir.clone()), &p);
    assert!(cache.sample(&id).is_none(), "150 s is above the resident limit");
    let info = cache.stream_info(&id).expect("probed");
    assert_eq!((info.sample_rate, info.channels, info.frames), (48_000, 1, 150 * 48_000));
    assert!(cache.problems().iter().any(|m| m.contains("streamed")), "{:?}", cache.problems());
    let opts = OfflineOptions { mode: TransportMode::Song, tail_seconds: 0.0, end_tick: Some(Tick(7680)), project_dir: Some(dir.clone()), unprotected: true, ..Default::default() };
    let (l, r, stats) = render_project(&p, &opts).unwrap();
    assert_eq!(stats.stream_dropouts, 0, "offline waits for the stream");
    assert_eq!(stats.nonfinite_blocks, 0);
    assert!((dominant_frequency(&l[2000..40_000], 48_000.0) - 440.0).abs() < 1.0, "bar 1 streams the file start");
    assert!((dominant_frequency(&l[100_000..140_000], 48_000.0) - 880.0).abs() < 1.0, "bar 2 streams from 100 s (accurate seek)");
    let pk = peak(&l[2000..90_000]);
    assert!((pk - 16000.0 / 32768.0).abs() < 0.01, "level {pk}");
    assert!(l.iter().zip(&r).all(|(a, b)| (a - b).abs() < 1e-6), "mono feeds both channels");
    // deterministic: a second render is identical
    let (l2, _, s2) = render_project(&p, &opts).unwrap();
    assert_eq!(s2.stream_dropouts, 0);
    assert_eq!(l, l2);
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn streamed_clips_play_live_through_loop_wraps_without_a_gap_and_render_allocation_free() {
    use rawdawg_project::LoopRange;
    let (dir, mut p, _id) = long_clip_project("live");
    p.r#loop = Some(LoopRange { start_tick: Tick(0), end_tick: Tick(7680), enabled: true });
    let mut cache = rawdawg_audio_engine::ProjectAssetCache::new(Some(dir.clone()));
    cache.sync(Some(dir.clone()), &p);
    let limits = EngineLimits::DEFAULT;
    let out = compile(&p, 1, 256, &limits, &Default::default(), &cache).unwrap();
    let _worker = out.stream_worker.expect("a stream worker for the long clip");
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(out.plan);
    assert!(handle.send(EngineCommand::SetMode(TransportMode::Song)).is_ok());
    assert!(handle.send(EngineCommand::SetMasterProtection(false)).is_ok());
    // give the worker a moment to pre-fill, then play 2.5 loops (10 s)
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(handle.send(EngineCommand::Play).is_ok());
    let mut out_l = Vec::new();
    let mut l = vec![0.0f32; 256];
    let mut r = vec![0.0f32; 256];
    let t0 = std::time::Instant::now();
    let total_blocks = 10 * 48_000 / 256;
    for b in 0..total_blocks {
        // pace roughly like a device so the worker can keep up (2× faster than real time)
        let due = std::time::Duration::from_micros((b as u64 * 256 * 1_000_000 / 48_000) / 2);
        if let Some(wait) = due.checked_sub(t0.elapsed()) {
            std::thread::sleep(wait);
        }
        engine.render_block(&mut l, &mut r);
        out_l.extend_from_slice(&l);
    }
    // first pass: 440 Hz in bar 1, 880 Hz in bar 2
    assert!((dominant_frequency(&out_l[20_000..40_000], 48_000.0) - 440.0).abs() < 1.0);
    assert!((dominant_frequency(&out_l[120_000..160_000], 48_000.0) - 880.0).abs() < 1.0);
    // after each wrap (frames 192 000 and 384 000) bar 1 sounds again at once, played from the
    // clip's loop-entry head while the stream refills behind it, and bar 2 re-enters its clip
    // the same way
    for wrap in [192_000usize, 384_000] {
        // every block right after the wrap sounds (a refill gap would be silent blocks)
        for (k, block) in out_l[wrap..wrap + 9600].chunks(256).enumerate() {
            assert!(rms(block) > 0.2, "no gap after the wrap at {wrap}: block {k} rms {}", rms(block));
        }
        assert!((dominant_frequency(&out_l[wrap + 2000..wrap + 40_000], 48_000.0) - 440.0).abs() < 1.0);
    }
    assert!((dominant_frequency(&out_l[192_000 + 100_000..192_000 + 140_000], 48_000.0) - 880.0).abs() < 1.0);
    assert!(rms(&out_l[192_000 + 96_000..192_000 + 100_800]) > 0.2, "bar 2 re-enters without a gap");
    let dropouts = handle.status.stream_dropouts.get();
    assert_eq!(dropouts, 0, "no streamed frame was missing through 2.5 loop passes");
    // steady state is allocation-free on the audio side
    let (_, allocs) = measure_rt(|| {
        for _ in 0..8 {
            engine.render_block(&mut l, &mut r);
        }
    });
    assert_eq!(allocs, 0, "streamed clip playback allocates on the audio thread");
    drop(engine);
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn third_party_instances_compile_as_stand_ins_and_their_state_is_preserved() {
    use rawdawg_project::{Instance, PluginFormat};
    let root = std::env::temp_dir().join(format!("rawdawg-missing-plugin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let dir = root.join("P.rawdawg");
    let mut p = project_with_notes(&[(0, 960, 69)]);
    rawdawg_project::save_project_dir(&dir, &p).unwrap();
    // a CLAP insert on the master with an opaque state file, and a VST3 instrument channel
    let blob = vec![7u8, 1, 9, 3, 0, 255, 42];
    let blob_name = format!("plugin-state/{}.bin", rawdawg_project::preset::sha256_hex(&blob));
    std::fs::write(dir.join(&blob_name), &blob).unwrap();
    let mut clap = Instance::native("com.example.fx", serde_json::json!({ "note": "opaque" }));
    clap.format = PluginFormat::Clap;
    clap.display_name = "Example FX".into();
    clap.opaque_state_path = Some(blob_name.clone());
    let clap_id = clap.id;
    let master = p.mixer.master_id;
    p.mixer.channels.iter_mut().find(|m| m.id == master).unwrap().inserts.push(clap);
    let mut vst = Instance::native("com.example.synth", serde_json::json!({ "preset": 3 }));
    vst.format = PluginFormat::Vst3;
    let mix_id = p.channels[0].mixer_id;
    p.channels.push(rawdawg_project::Channel {
        id: rawdawg_types::ChannelId::new(),
        name: "Ext".into(),
        color: None,
        instrument: vst,
        gain_db: rawdawg_types::units::Db(0.0),
        pan: rawdawg_types::units::Pan::CENTER,
        mute: false,
        solo: false,
        mixer_id: mix_id,
    });
    rawdawg_project::validate(&p).unwrap();
    let limits = EngineLimits::DEFAULT;
    let out = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    assert_eq!(out.missing_plugins.len(), 2, "{:?}", out.missing_plugins);
    assert!(out.missing_plugins.iter().any(|m| m.contains("Example FX") && m.contains("Clap")));
    // the native synth still sounds through the pass-through insert; the external instrument is silent
    let (l, _, stats) = render_project(&p, &OfflineOptions { tail_seconds: 0.0, ..Default::default() }).unwrap();
    assert_eq!(stats.nonfinite_blocks, 0);
    assert!(rms(&l[2000..20_000]) > 0.05, "stand-in insert passes audio through");
    assert!((dominant_frequency(&l[2000..20_000], 48_000.0) - 440.0).abs() < 1.0);
    // state round trips through save/load and Save As, bytes untouched
    rawdawg_project::save_project_dir(&dir, &p).unwrap();
    let back = rawdawg_project::load_project_dir(&dir).unwrap();
    let ins = back.mixer_channel(master).unwrap().inserts.iter().find(|i| i.id == clap_id).unwrap();
    assert_eq!(ins.opaque_state_path.as_deref(), Some(blob_name.as_str()));
    assert_eq!(ins.state, serde_json::json!({ "note": "opaque" }));
    assert_eq!(ins.format, PluginFormat::Clap);
    let copy = root.join("Copy.rawdawg");
    rawdawg_project::save_as(Some(&dir), &copy, &back).unwrap();
    assert_eq!(std::fs::read(copy.join(&blob_name)).unwrap(), blob, "opaque state copied by Save As");
    let _ = std::fs::remove_dir_all(&root);
}

/// Two playing synths: one through latency- and tail-bearing inserts (delay, chorus, a
/// spectral effect at 50 % wet/dry so its latency-aligned dry line carries audio, a lookahead
/// limiter), one with no inserts, so its paths into the master and the reverb bus need
/// latency compensation; both send to a reverb bus; master protection on.
fn swap_test_project() -> Project {
    use rawdawg_project::{Instance, Lane, MixerChannel, Send, SendTap};
    let mut p = project_with_notes(&[(0, 960, 60), (960, 960, 64), (1920, 1920, 67)]);
    p.mixer.master_protection = true;
    let master = p.mixer.master_id;
    let bus = rawdawg_types::MixerChannelId::new();
    let plain = rawdawg_types::MixerChannelId::new();
    let strip = |id, name: &str, inserts: Vec<Instance>, sends: Vec<Send>| MixerChannel {
        id,
        name: name.into(),
        color: None,
        gain_db: rawdawg_types::units::Db(0.0),
        pan: rawdawg_types::units::Pan::CENTER,
        mute: false,
        solo: false,
        inserts,
        sends,
        output_id: Some(master),
    };
    let to_bus = || Send { target_id: bus, level_db: rawdawg_types::units::Db(-6.0), tap: SendTap::PostFader, sidechain: false };
    p.mixer.channels.push(strip(bus, "Verb bus", vec![Instance::native("native.fx.reverb", serde_json::Value::Null)], vec![]));
    p.mixer.channels.push(strip(plain, "Plain", vec![], vec![to_bus()]));
    let ch_mixer = p.channels[0].mixer_id;
    let ch = p.mixer.channels.iter_mut().find(|m| m.id == ch_mixer).unwrap();
    let mut spectral = Instance::native("native.fx.spectral", serde_json::Value::Null);
    spectral.mix = 0.5;
    ch.inserts = vec![
        Instance::native("native.fx.delay", serde_json::Value::Null),
        Instance::native("native.fx.chorus", serde_json::Value::Null),
        spectral,
        Instance::native("native.fx.limiter", serde_json::Value::Null),
    ];
    ch.sends.push(to_bus());
    // a second synth on the plain strip, playing its own notes
    let mut second = p.channels[0].clone();
    second.id = rawdawg_types::ChannelId::new();
    second.instrument.id = rawdawg_types::InstanceId::new();
    second.name = "Second".into();
    second.mixer_id = plain;
    let notes = [(480, 1440, 48), (2400, 1200, 55)].map(|(t, d, k)| Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(t),
        duration_ticks: Tick(d),
        pitch: k,
        velocity: 0.8,
        channel: 0,
    });
    p.patterns[0].lanes.push(Lane { channel_id: second.id, notes: notes.to_vec(), controllers: vec![] });
    p.channels.push(second);
    rawdawg_project::validate(&p).unwrap();
    p
}

/// Render `blocks` blocks, publishing `swap` (compiled from `project`) before block `at`.
fn render_with_swap(project: &Project, swap: Option<(&Project, usize)>, blocks: usize) -> Vec<f32> {
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    let first = compile(project, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    let live = first.fingerprints.clone();
    engine.install_plan(first.plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut out = Vec::with_capacity(blocks * 512);
    for b in 0..blocks {
        if let Some((next, at)) = swap
            && b == at
        {
            let second = compile(next, 2, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap();
            assert!(handle.publish_plan(second.plan).is_ok());
        }
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
        out.extend_from_slice(&r);
    }
    out
}

#[test]
fn recompiling_unchanged_processors_is_sample_exact_through_tails_latency_and_the_limiter() {
    let p = swap_test_project();
    let plan = compile(&p, 1, 256, &EngineLimits::DEFAULT, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    assert!(plan.mixer.iter().flat_map(|m| m.inserts.iter()).any(|i| i.has_mix && i.latency > 0), "a latency-bearing insert mixes with its dry line");
    assert!(plan.channels.iter().any(|c| c.comp_frames > 0) || plan.mixer.iter().any(|m| m.comp_frames > 0), "a path into the master is latency-compensated");
    assert!(plan.mixer.iter().flat_map(|m| m.sends.iter()).any(|s| s.comp_frames > 0), "a send into the bus is latency-compensated");
    let reference = render_with_swap(&p, None, 400);
    assert!(rms(&reference) > 0.01, "the test project is audible");
    // the same project recompiled mid-note and mid-tail
    let swapped = render_with_swap(&p, Some((&p, 150)), 400);
    let diff = reference.iter().zip(&swapped).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert_eq!(diff, 0.0, "a recompile with unchanged state changed the output (max diff {diff})");
    // structural edits elsewhere (a new empty bus inserted first, so every mixer index
    // shifts; a new silent channel; a renamed bus) keep every unchanged processor, delay line,
    // send and the limiter running
    let mut edited = p.clone();
    let master = edited.mixer.master_id;
    edited.mixer.channels.insert(
        0,
        rawdawg_project::MixerChannel {
            id: rawdawg_types::MixerChannelId::new(),
            name: "Empty bus".into(),
            color: None,
            gain_db: rawdawg_types::units::Db(0.0),
            pan: rawdawg_types::units::Pan::CENTER,
            mute: false,
            solo: false,
            inserts: vec![rawdawg_project::Instance::native("native.fx.delay", serde_json::Value::Null)],
            sends: vec![],
            output_id: Some(master),
        },
    );
    let mut silent = edited.channels[0].clone();
    silent.id = rawdawg_types::ChannelId::new();
    silent.instrument.id = rawdawg_types::InstanceId::new();
    silent.name = "Silent".into();
    edited.channels.push(silent);
    edited.mixer.channels.iter_mut().find(|m| m.name == "Verb bus").unwrap().name = "Reverb".into();
    rawdawg_project::validate(&edited).unwrap();
    let swapped = render_with_swap(&p, Some((&edited, 150)), 400);
    let diff = reference.iter().zip(&swapped).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert_eq!(diff, 0.0, "an unrelated edit changed the output (max diff {diff})");
}

/// Two synths, each holding a note for most of the bar on a strip of its own. Strip A plays
/// into the master and sends post-fader into a plain bus; strip B runs a distortion at full mix.
/// Every gain the mixer smooths has an audible path: channel volume, fader, send level and
/// insert wet/dry.
fn gain_test_project() -> Project {
    use rawdawg_project::{Instance, Lane, MixerChannel, Send, SendTap};
    let mut p = project_with_notes(&[(0, 3600, 48)]);
    let master = p.mixer.master_id;
    let bus = rawdawg_types::MixerChannelId::new();
    let strip_b = rawdawg_types::MixerChannelId::new();
    let strip = |id, name: &str, inserts: Vec<Instance>| MixerChannel {
        id,
        name: name.into(),
        color: None,
        gain_db: rawdawg_types::units::Db(0.0),
        pan: rawdawg_types::units::Pan::CENTER,
        mute: false,
        solo: false,
        inserts,
        sends: vec![],
        output_id: Some(master),
    };
    p.mixer.channels.push(strip(bus, "Bus", vec![]));
    p.mixer.channels.push(strip(strip_b, "Strip B", vec![Instance::native(rawdawg_effects::distortion::single::TYPE_ID, serde_json::Value::Null)]));
    let a = p.channels[0].mixer_id;
    p.mixer.channels.iter_mut().find(|m| m.id == a).unwrap().sends.push(Send {
        target_id: bus,
        level_db: rawdawg_types::units::Db(0.0),
        tap: SendTap::PostFader,
        sidechain: false,
    });
    let mut second = p.channels[0].clone();
    second.id = rawdawg_types::ChannelId::new();
    second.instrument.id = rawdawg_types::InstanceId::new();
    second.name = "Second".into();
    second.mixer_id = strip_b;
    let note = Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(3600),
        pitch: 55,
        velocity: 0.8,
        channel: 0,
    };
    p.patterns[0].lanes.push(Lane { channel_id: second.id, notes: vec![note], controllers: vec![] });
    p.channels.push(second);
    rawdawg_project::validate(&p).unwrap();
    p
}

/// Render `blocks` blocks of `project` (interleaved per block: 256 left, then 256 right),
/// publishing each `(edit, block)` before that block as the app does after an edit: compiled
/// against the fingerprints of the plan that is playing, retired plans collected.
fn render_with_swaps(project: &Project, swaps: &[(&Project, usize)], blocks: usize) -> Vec<f32> {
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    let first = compile(project, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    let mut live = first.fingerprints.clone();
    engine.install_plan(first.plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut out = Vec::with_capacity(blocks * 512);
    let mut revision = 1;
    for b in 0..blocks {
        for (next, _) in swaps.iter().filter(|(_, at)| *at == b) {
            revision += 1;
            let compiled = compile(next, revision, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap();
            assert!(compiled.plan.channels.iter().all(|c| c.carry_over), "the synths keep playing (only mixer values changed)");
            live = compiled.fingerprints;
            assert!(handle.publish_plan(compiled.plan).is_ok());
        }
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
        out.extend_from_slice(&r);
        handle.collect_retired();
    }
    out
}

/// The first `blocks` blocks of the project's export, laid out like [`render_with_swaps`] and as
/// late: playback has its effects' latency and the master limiter's lookahead (48 frames), which
/// an export drops.
fn export_blocks(project: &Project, blocks: usize) -> Vec<f32> {
    let (l, r, _) = render_project(project, &OfflineOptions { block_frames: 256, ..Default::default() }).unwrap();
    assert!(l.len() >= blocks * 256);
    let late = compile(project, 1, 256, &EngineLimits::DEFAULT, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().output_latency as usize + 48;
    let [l, r] = [l, r].map(|x| [vec![0.0f32; late], x].concat());
    (0..blocks).flat_map(|b| l[b * 256..(b + 1) * 256].iter().chain(&r[b * 256..(b + 1) * 256]).copied()).collect()
}

/// The edited mix is what plays after recompiles while playing: from `settled` blocks on, the
/// output equals the export of `result`, and at the first swap the level glides from where it
/// was instead of jumping.
fn assert_heard(what: &str, base: &Project, swaps: &[(&Project, usize)], result: &Project) {
    const BLOCKS: usize = 300; // 1.6 s, inside the held notes
    let first = swaps[0].1;
    let settled = swaps.iter().map(|s| s.1).max().unwrap() + 60; // 0.32 s: every smoother at its target
    let before = render_with_swaps(base, &[], BLOCKS);
    // (an oversampled effect rings a little ahead of a note: that of the first one lies before the
    // song's start, which an export does not hold)
    let export = export_blocks(base, BLOCKS);
    let start = export.iter().position(|v| *v != 0.0).unwrap();
    assert!(peak(&before[..start]) < 1e-4);
    assert_eq!(before[start..256], export[start..256], "{what}: playing the project unedited is its export");
    assert_eq!(before[512..], export[512..], "{what}: playing the project unedited is its export");
    let after = export_blocks(result, BLOCKS);
    let live = render_with_swaps(base, swaps, BLOCKS);
    let window = settled * 512..BLOCKS * 512;
    let max_diff = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
    assert!(max_diff(&before[window.clone()], &after[window.clone()]) > 0.01, "{what}: the edit is audible in a fresh render");
    let diff = max_diff(&live[window.clone()], &after[window.clone()]);
    assert_eq!(
        diff,
        0.0,
        "{what}: the live engine does not play the edited mix (max diff {diff}, level {:.4}, edited {:.4}, before {:.4})",
        rms(&live[window.clone()]),
        rms(&after[window.clone()]),
        rms(&before[window])
    );
    // no step at the swap: where the edit reaches the output (after latency compensation), its
    // first frames move only a little of the way from the old mix to the new one (a 10 ms glide
    // covers about 6 % in 32 frames; a jump covers all of it)
    let reached = (first * 512..settled * 512).find(|&i| live[i] != before[i]).expect("the edit reaches the output");
    let w = reached..reached + 32;
    let (moved, whole) = (max_diff(&live[w.clone()], &before[w.clone()]), max_diff(&after[w.clone()], &before[w]));
    assert!(whole > 1e-3, "{what}: the edit is audible where it arrives");
    assert!(moved <= 0.25 * whole, "{what}: the level jumps at the swap (moved {moved} of {whole} in 32 frames)");
}

#[test]
fn every_send_of_a_strip_glides_to_its_new_level_not_only_the_first_32() {
    use rawdawg_project::{MixerChannel, Send, SendTap};
    use rawdawg_types::units::Db;
    let mut p = project_with_notes(&[(0, 3600, 48)]);
    let master = p.mixer.master_id;
    let a = p.channels[0].mixer_id;
    for n in 0..33 {
        let bus = rawdawg_types::MixerChannelId::new();
        p.mixer.channels.push(MixerChannel {
            id: bus,
            name: format!("Bus {n}"),
            color: None,
            gain_db: Db(0.0),
            pan: rawdawg_types::units::Pan::CENTER,
            mute: false,
            solo: false,
            inserts: vec![],
            sends: vec![],
            output_id: Some(master),
        });
        strip(&mut p, a).sends.push(Send { target_id: bus, level_db: Db(-40.0), tap: SendTap::PostFader, sidechain: false });
    }
    rawdawg_project::validate(&p).unwrap();
    let mut edited = p.clone();
    strip(&mut edited, a).sends[32].level_db = Db(-6.0);
    assert_heard("the 33rd send", &p, &[(&edited, 100)], &edited);
}

/// Issue 38 review: commands and plans keep one order. A parameter change sent before a plan is
/// published reaches a processor that plan carries over, and is dropped for one it builds fresh
/// from the project (that state supersedes it).
#[test]
fn parameter_changes_sent_before_a_plan_apply_only_to_processors_it_carries_over() {
    use rawdawg_types::events::EventKind;
    // the note starts after the swap, so a rebuilt synth plays it too
    let p = project_with_notes(&[(960, 2400, 48)]);
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
    let level_after = |rebuild: bool| {
        let limits = EngineLimits::DEFAULT;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        let first = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
        let live = first.fingerprints.clone();
        assert!(handle.publish_plan(first.plan).is_ok());
        assert!(handle.send(EngineCommand::Play).is_ok());
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            l.clone()
        };
        for _ in 0..20 {
            block(&mut engine);
        }
        // queued for the synth that is playing, then a plan arrives in the same block
        let ev = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: master, value: d.to_normalized(-60.0) });
        assert!(handle.send(EngineCommand::Live { channel: p.channels[0].id, event: ev }).is_ok());
        let mut next = p.clone();
        if rebuild {
            next.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { name: "rebuilt".into(), ..Default::default() }).unwrap();
        }
        let second = compile(&next, 2, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap();
        assert_eq!(second.plan.channels[0].carry_over, !rebuild);
        assert!(handle.publish_plan(second.plan).is_ok());
        let out: Vec<f32> = (0..200).flat_map(|_| block(&mut engine)).collect();
        rms(&out[100 * 256..])
    };
    let carried = level_after(false);
    let rebuilt = level_after(true);
    assert!(carried < 1e-3, "the carried synth took the queued Master (−60 dB): {carried}");
    assert!(rebuilt > 0.02, "the rebuilt synth plays its own patch, not the queued Master: {rebuilt}");
}

/// Issue 38, third review: a parameter change held for a later frame keeps its place in the
/// command stream: when its synth is rebuilt from the project before it is due, it is dropped
/// (and reported), not applied to the new synth.
#[test]
fn a_held_parameter_change_is_dropped_for_a_synth_rebuilt_before_it_is_due() {
    use rawdawg_audio_engine::commands::ParamReport;
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[(960, 2400, 48)]);
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    let first = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    let live = first.fingerprints.clone();
    assert!(handle.publish_plan(first.plan).is_ok());
    assert!(handle.send(EngineCommand::Play).is_ok());
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        l.clone()
    };
    for _ in 0..20 {
        block(&mut engine);
    }
    // −60 dB, due ten blocks from now: the engine holds it
    let due = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 10 * 256;
    let ev = TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Param { id: master, value: d.to_normalized(-60.0) });
    let seq = handle.send_numbered(EngineCommand::LiveAt { channel: p.channels[0].id, event: ev, stream_frame: due }).unwrap();
    block(&mut engine);
    // the synth is rebuilt from a new patch before the change is due
    let mut next = p.clone();
    next.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { name: "rebuilt".into(), ..Default::default() }).unwrap();
    let second = compile(&next, 2, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap();
    assert!(!second.plan.channels[0].carry_over);
    assert!(handle.publish_plan(second.plan).is_ok());
    let out: Vec<f32> = (0..200).flat_map(|_| block(&mut engine)).collect();
    assert!(rms(&out[100 * 256..]) > 0.02, "the rebuilt synth plays its own Master, not the held −60 dB: {}", rms(&out[100 * 256..]));
    let reports: Vec<ParamReport> = std::iter::from_fn(|| handle.poll_param_report()).collect();
    assert_eq!(reports, vec![ParamReport { seq, applied: false }], "reported once, as dropped");
}

/// Issue 38, fifth review: only a numbered send asks for a report. Plain `send` keeps its best
/// effort contract (refused only by a full queue) for callers that never poll reports; numbered
/// sends reserve a report slot each, and once all are owed only numbered parameter changes are
/// refused: transport goes on, and polling frees slots again.
#[test]
fn plain_sends_never_wait_for_reports_and_numbered_ones_reserve_them() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[(0, 3600, 48)]);
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    engine.render_block(&mut l, &mut r);
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let ev = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: master, value: 0.5 });
    let capacity = limits.max_control_messages_per_queue as usize + rawdawg_audio_engine::engine::MAX_PENDING_LIVE;
    // in batches the engine takes in one block each (it takes at most MAX_INPUTS_PER_BLOCK)
    let batch = rawdawg_audio_engine::engine::MAX_INPUTS_PER_BLOCK;
    // more plain parameter changes than there are report slots
    for _ in 0..capacity.div_ceil(batch) + 1 {
        for _ in 0..batch {
            assert!(handle.send(EngineCommand::Live { channel: p.channels[0].id, event: ev }).is_ok(), "a plain send waits for no report");
        }
        engine.render_block(&mut l, &mut r);
    }
    assert_eq!(handle.poll_param_report(), None, "plain sends get no report");
    // numbered sends: one report slot each, until none is left
    let mut admitted = 0usize;
    'fill: loop {
        for _ in 0..batch {
            if handle.send_numbered(EngineCommand::Live { channel: p.channels[0].id, event: ev }).is_err() {
                break 'fill;
            }
            admitted += 1;
        }
        engine.render_block(&mut l, &mut r);
    }
    assert_eq!(admitted, capacity, "every report slot was used");
    assert!(handle.send_numbered(EngineCommand::Live { channel: p.channels[0].id, event: ev }).is_err(), "no report slot left");
    assert!(handle.send(EngineCommand::Live { channel: p.channels[0].id, event: ev }).is_ok(), "a plain send still goes");
    assert!(handle.send(EngineCommand::Stop).is_ok());
    engine.render_block(&mut l, &mut r);
    assert!(!engine.is_playing(), "Stop took effect at the next block");
    assert!(handle.poll_param_report().is_some());
    assert!(handle.send_numbered(EngineCommand::Live { channel: p.channels[0].id, event: ev }).is_ok(), "polling freed a slot");
}

/// Issue 38, fifth review: a plan the engine cannot install yet (every retirement slot is taken
/// until the app collects them) holds back only the parameter changes sent after it. `Stop` and
/// a panic sent after it take effect at the next block; the parameter change reaches the new
/// plan's synth once it is installed.
#[test]
fn stop_and_panic_go_through_while_a_plan_waits_for_retirement() {
    use rawdawg_audio_engine::commands::ParamReport;
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[(0, 3600, 48)]);
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        rms(&l)
    };
    // every plan after the first carries the synth over (and the voices it plays)
    let live = compile(&p, 0, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().fingerprints;
    let mut revision = 0;
    let mut plan = || {
        revision += 1;
        let fingerprints = if revision == 1 { Default::default() } else { live.clone() };
        compile(&p, revision, 256, &limits, &fingerprints, &rawdawg_audio_engine::NoAssets).unwrap().plan
    };
    assert!(handle.send(EngineCommand::Play).is_ok());
    let mouse = p.channels[0].id;
    assert!(handle.send(EngineCommand::Live { channel: mouse, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 1, 60, 0.9) }).is_ok());
    // install plans, never collecting the retired ones, until a swap is refused
    while engine.status().refused_swaps.get() == 0 {
        assert!(handle.publish_plan(plan()).is_ok());
        block(&mut engine);
    }
    for _ in 0..20 {
        block(&mut engine);
    }
    assert!(engine.is_playing());
    assert!(block(&mut engine) > 0.02, "the pattern and the held key sound");
    // a parameter change and Stop, both after the waiting plan
    let seq = handle.send_numbered(EngineCommand::Live { channel: mouse, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: master, value: 0.5 }) }).unwrap();
    assert!(handle.send(EngineCommand::Stop).is_ok());
    block(&mut engine);
    assert!(!engine.is_playing(), "Stop took effect at the next block");
    assert_eq!(handle.poll_param_report(), None, "the parameter change waits for its plan");
    // a panic releases the held key at once
    assert!(handle.send(EngineCommand::Panic { source: None }).is_ok());
    let tail: Vec<f32> = (0..100).map(|_| block(&mut engine)).collect();
    assert!(tail[90..].iter().all(|&x| x < 1e-4), "the panic released the key: {:?}", &tail[90..]);
    assert_eq!(handle.poll_param_report(), None);
    // the app collects retired plans: the waiting plan goes in, then the change applies to it
    assert!(handle.collect_retired() > 0);
    block(&mut engine);
    assert_eq!(handle.poll_param_report(), Some(ParamReport { seq, applied: true }));
}

/// An engine playing `p` whose retirement slots are all taken (the app has not collected them),
/// with a plan for `p` plus one more synth channel published but waiting (`before` is sent just
/// before it, to the plan playing, which it carries over). Returns the engine, its handle and the
/// added channel.
fn engine_with_a_waiting_plan_that_adds_a_channel(p: &Project, before: Vec<EngineCommand>) -> (Engine, rawdawg_audio_engine::engine::EngineHandle, rawdawg_types::ChannelId) {
    let limits = EngineLimits::DEFAULT;
    let mut added = p.clone();
    let mut channel = p.channels[0].clone();
    channel.id = rawdawg_types::ChannelId::new();
    channel.instrument.id = rawdawg_types::InstanceId::new();
    channel.name = "Added".into();
    added.channels.push(channel.clone());
    rawdawg_project::validate(&added).unwrap();
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    // four installed plans retire four (the engine's empty one first): every slot is taken
    let live = compile(p, 0, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().fingerprints;
    for revision in 1..=4 {
        let fingerprints = if revision == 1 { Default::default() } else { live.clone() };
        assert!(handle.publish_plan(compile(p, revision, 256, &limits, &fingerprints, &rawdawg_audio_engine::NoAssets).unwrap().plan).is_ok());
        engine.render_block(&mut l, &mut r);
    }
    for cmd in before {
        assert!(handle.send(cmd).is_ok());
    }
    assert!(handle.publish_plan(compile(&added, 5, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap().plan).is_ok());
    engine.render_block(&mut l, &mut r);
    assert_eq!(engine.status().refused_swaps.get(), 1, "the added channel's plan waits");
    (engine, handle, channel.id)
}

/// Issue 38, sixth review: keys wait for the plan that owns their channel while transport does
/// not. With the plan that adds a synth waiting for a retirement slot, a key typed to the new
/// channel (Add Synth selects it at once) and then `Stop` are sent: `Stop` takes effect at the
/// next block, and the key plays on the new synth once its plan is installed, with nothing dropped.
#[test]
fn a_key_for_a_channel_a_waiting_plan_adds_plays_on_it_while_stop_goes_through() {
    let p = project_with_notes(&[(0, 3600, 48)]);
    let (mut engine, mut handle, added) = engine_with_a_waiting_plan_that_adds_a_channel(&p, vec![]);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        rms(&l)
    };
    block(&mut engine);
    assert!(engine.is_playing());
    assert!(handle.send(EngineCommand::Live { channel: added, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 72, 0.9) }).is_ok());
    assert!(handle.send(EngineCommand::Stop).is_ok());
    block(&mut engine);
    assert!(!engine.is_playing(), "Stop took effect at the next block");
    // the stopped pattern's note fades; the key waits for its channel
    let quiet: Vec<f32> = (0..100).map(|_| block(&mut engine)).collect();
    assert!(quiet[90..].iter().all(|&x| x < 1e-4), "nothing plays the key yet: {:?}", &quiet[90..]);
    assert!(handle.collect_retired() > 0);
    let heard: Vec<f32> = (0..20).map(|_| block(&mut engine)).collect();
    assert!(heard[10..].iter().all(|&x| x > 0.02), "the key plays on the added synth: {:?}", &heard[10..]);
    assert_eq!(engine.status().dropped_events.get(), 0, "nothing was dropped");
}

/// Issue 38, sixth review: a panic is never held back by a waiting plan, and it cancels keys sent
/// before it that still wait for their plan, so they do not start after it.
#[test]
fn a_panic_cancels_keys_still_waiting_for_their_plan() {
    let p = project_with_notes(&[]);
    let (mut engine, mut handle, added) = engine_with_a_waiting_plan_that_adds_a_channel(&p, vec![]);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        rms(&l)
    };
    assert!(handle.send(EngineCommand::Live { channel: added, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 72, 0.9) }).is_ok());
    assert!(handle.send(EngineCommand::Panic { source: None }).is_ok());
    block(&mut engine);
    assert!(handle.collect_retired() > 0);
    let out: Vec<f32> = (0..40).map(|_| block(&mut engine)).collect();
    assert!(out.iter().all(|&x| x < 1e-4), "the cancelled key never starts: {:?}", &out[..10]);
    // a key sent after the panic plays
    assert!(handle.send(EngineCommand::Live { channel: added, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 72, 0.9) }).is_ok());
    let heard: Vec<f32> = (0..20).map(|_| block(&mut engine)).collect();
    assert!(heard[10..].iter().all(|&x| x > 0.02), "a later key plays: {:?}", &heard[10..]);
}

/// Issue 38 merged with PR #43: a command waiting for its plan is not applied yet, so the count
/// the recorder waits on ([`rawdawg_audio_engine::engine::EngineHandle::applied`]) stops before
/// it, even when commands after it were handled, until its plan is installed.
#[test]
fn a_command_waiting_for_its_plan_is_not_counted_as_applied() {
    let p = project_with_notes(&[]);
    let (mut engine, mut handle, added) = engine_with_a_waiting_plan_that_adds_a_channel(&p, vec![]);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    assert!(handle.send(EngineCommand::Live { channel: added, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 72, 0.9) }).is_ok());
    assert!(handle.send(EngineCommand::SetMetronome(true)).is_ok());
    engine.render_block(&mut l, &mut r);
    assert!(engine.status().metronome.load(std::sync::atomic::Ordering::Relaxed), "the command after it was handled");
    assert_eq!((handle.applied(), handle.commands_sent()), (0, 2), "the key waits: nothing counts as applied from it on");
    assert!(handle.collect_retired() > 0);
    engine.render_block(&mut l, &mut r);
    assert_eq!(handle.applied(), handle.commands_sent(), "applied once its plan is in");
}

/// Issue 38 merged with PR #43: a numbered parameter change the engine's full hold drops is
/// reported as dropped, so its report slot is freed (every numbered change gets one report).
#[test]
fn a_numbered_parameter_change_dropped_by_the_full_hold_is_reported() {
    use rawdawg_audio_engine::commands::ParamReport;
    use rawdawg_audio_engine::engine::MAX_PENDING_LIVE;
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    engine.render_block(&mut l, &mut r);
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let ev = TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Param { id: master, value: 0.5 });
    // one more change than the hold keeps, all due well after this block
    let due = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 20 * 256;
    let seqs: Vec<u64> = (0..=MAX_PENDING_LIVE).map(|_| handle.send_numbered(EngineCommand::LiveAt { channel: p.channels[0].id, event: ev, stream_frame: due }).unwrap()).collect();
    engine.render_block(&mut l, &mut r);
    let first: Vec<ParamReport> = std::iter::from_fn(|| handle.poll_param_report()).collect();
    assert_eq!(first, vec![ParamReport { seq: *seqs.last().unwrap(), applied: false }], "the one the hold had no room for");
    for _ in 0..30 {
        engine.render_block(&mut l, &mut r);
    }
    let later: Vec<ParamReport> = std::iter::from_fn(|| handle.poll_param_report()).collect();
    assert_eq!(later.len(), MAX_PENDING_LIVE, "each held one is reported once, when it plays");
    assert!(later.iter().all(|r| r.applied));
}

/// Issue 38, fifth review: the stream preflight prepares the block it checks (plan, transport
/// commands in order, events) and `render_block` renders that same block. A seek deep into a
/// streamed clip queued after a parameter change, then Play, is waited for before rendering,
/// so no streamed frame is lost.
#[test]
fn stream_preflight_checks_the_block_that_is_rendered_after_every_queued_command() {
    let (dir, p, _id) = long_clip_project("preflight");
    let mut cache = rawdawg_audio_engine::ProjectAssetCache::new(Some(dir.clone()));
    cache.sync(Some(dir.clone()), &p);
    let limits = EngineLimits::DEFAULT;
    let out = compile(&p, 1, 256, &limits, &Default::default(), &cache).unwrap();
    let _worker = out.stream_worker.expect("a stream worker for the long clip");
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(out.plan);
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    assert!(handle.send(EngineCommand::SetMode(TransportMode::Song)).is_ok());
    assert!(handle.send(EngineCommand::SetMasterProtection(false)).is_ok());
    assert!(handle.send_numbered(EngineCommand::Param { instance: p.channels[0].instrument.id, id: master, value: 0.5 }).is_ok());
    // half a bar into bar 2, which streams from 100 s into the file
    assert!(handle.send(EngineCommand::SeekTick(3840 + 1920)).is_ok());
    assert!(handle.send(EngineCommand::Play).is_ok());
    let waited = std::time::Instant::now();
    while !engine.streams_ready(256) {
        assert!(waited.elapsed() < std::time::Duration::from_secs(10), "the stream never filled");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    engine.render_block(&mut l, &mut r);
    assert_eq!(engine.status().stream_dropouts.get(), 0, "every streamed frame was there");
    assert!(engine.is_playing());
    assert!(rms(&l) > 0.2, "bar 2 sounds from the first block: {}", rms(&l));
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

/// Issue 38, fifth review: a parameter change the preflight takes (and reports) is rendered in
/// the block the preflight prepared; that block is not prepared again, which would clear it.
#[test]
fn a_parameter_change_taken_by_the_preflight_is_heard_in_the_block_it_prepared() {
    use rawdawg_audio_engine::commands::ParamReport;
    let p = project_with_notes(&[(0, 3600, 48)]);
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    assert!(handle.send(EngineCommand::Play).is_ok());
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
    let seq = handle.send_numbered(EngineCommand::Param { instance: p.channels[0].instrument.id, id: master, value: d.to_normalized(-60.0) }).unwrap();
    assert!(engine.streams_ready(256));
    assert!(engine.streams_ready(256), "asking again checks the same block");
    assert_eq!(handle.poll_param_report(), Some(ParamReport { seq, applied: true }));
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut out = Vec::new();
    for _ in 0..80 {
        l.fill(0.0);
        r.fill(0.0);
        assert!(engine.streams_ready(256));
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    assert!(rms(&out[40 * 256..]) < 1e-3, "the note plays at −60 dB: {}", rms(&out[40 * 256..]));
}

fn strip(p: &mut Project, id: rawdawg_types::MixerChannelId) -> &mut rawdawg_project::MixerChannel {
    p.mixer.channels.iter_mut().find(|m| m.id == id).unwrap()
}

#[test]
fn mixer_volumes_changed_while_playing_are_heard_at_once_and_match_the_export() {
    use rawdawg_types::units::Db;
    let p = gain_test_project();
    let strip_a = p.channels[0].mixer_id;
    let strip_b = p.channels[1].mixer_id;
    let edit = |f: &dyn Fn(&mut Project)| {
        let mut e = p.clone();
        f(&mut e);
        rawdawg_project::validate(&e).unwrap();
        e
    };
    let channel_volume = edit(&|e| e.channels[0].gain_db = Db(-20.0));
    assert_heard("channel volume", &p, &[(&channel_volume, 100)], &channel_volume);
    let fader = edit(&|e| strip(e, strip_a).gain_db = Db(-20.0));
    assert_heard("mixer fader", &p, &[(&fader, 100)], &fader);
    let send = edit(&|e| strip(e, strip_a).sends[0].level_db = Db(-30.0));
    assert_heard("send level", &p, &[(&send, 100)], &send);
    let dry = edit(&|e| strip(e, strip_b).inserts[0].mix = 0.0);
    assert_heard("insert wet/dry", &p, &[(&dry, 100)], &dry);
    // later recompiles (unchanged values) keep the new level
    assert_heard("fader, then two more recompiles", &p, &[(&fader, 100), (&fader, 130), (&fader, 160)], &fader);
    // a second move before the first one has settled ends at the newest value
    let fader_back = edit(&|e| strip(e, strip_a).gain_db = Db(-6.0));
    assert_heard("fader moved twice mid-glide", &p, &[(&fader, 100), (&fader_back, 101)], &fader_back);
}

/// A one-bar pattern holding a note for the whole bar, with a pattern curve on the synth's
/// master gain: quiet for the first half, loud for the second.
fn pattern_automation_project() -> (Project, rawdawg_types::CurveId) {
    use rawdawg_project::{AutomationCurve, AutomationPoint, AutomationTarget, Interpolation};
    use rawdawg_types::{CurveId, PointId};
    let mut p = project_with_notes(&[(0, 3840, 60)]);
    p.patterns[0].length_ticks = Tick(3840);
    let id = CurveId::new();
    let point = |t: i64, v: f32| AutomationPoint { id: PointId::new(), tick: Tick(t), value: v, interpolation: Interpolation::Step };
    p.automation.push(AutomationCurve {
        id,
        name: "gain".into(),
        target: AutomationTarget { instance_id: p.channels[0].instrument.id, param_id: rawdawg_synthesizer::params::MASTER_GAIN },
        points: vec![point(0, 0.2), point(1920, 1.0)],
        mode: rawdawg_project::AutomationMode::Read,
        disabled: false,
        pattern_id: Some(p.patterns[0].id),
    });
    rawdawg_project::validate(&p).unwrap();
    (p, id)
}

#[test]
fn pattern_automation_loops_with_the_pattern_and_follows_its_clips_in_song_mode() {
    use rawdawg_audio_engine::schedule::Schedule;
    use rawdawg_project::{Clip, ClipContent, Track};
    use rawdawg_types::{ClipId, TrackId};
    let (mut p, _) = pattern_automation_project();
    let rate = SampleRate(48_000);
    let tempo = p.tempo_map().unwrap();
    // pattern mode: the curve starts each pass at its start value
    let s = Schedule::for_pattern(&p, p.patterns[0].id, &tempo, rate);
    let events: Vec<(i64, f32)> = s.params.iter().map(|q| (q.frame, q.value)).collect();
    assert_eq!(events, vec![(0, 0.2), (48_000, 1.0)], "value at the pattern start, then the step at beat 3");
    // the real-time engine loops the pattern (offline export plays one pass)
    let limits = EngineLimits::DEFAULT;
    let plan = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(rate, 256, &limits);
    engine.install_plan(plan);
    handle.send(EngineCommand::Play).unwrap();
    let mut l = Vec::new();
    let (mut bl, mut br) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    for _ in 0..(2 * 96_000 / 256) {
        bl.fill(0.0);
        br.fill(0.0);
        engine.render_block(&mut bl, &mut br);
        l.extend_from_slice(&bl);
    }
    // two passes: each one quiet then loud (the loop restarts the curve)
    for pass in 0..2 {
        let base = pass * 96_000;
        let (quiet, loud) = (rms(&l[base + 10_000..base + 44_000]), rms(&l[base + 58_000..base + 92_000]));
        assert!(loud > quiet * 2.0, "pass {pass}: quiet {quiet} then loud {loud}");
    }
    // song mode: no automation clip needed; the curve plays inside a clip of the pattern,
    // entering at the clip's offset and starting again at every loop of the pattern
    let tid = TrackId::new();
    p.tracks.push(Track { id: tid, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    let pid = p.patterns[0].id;
    p.clips.push(Clip {
        split_from: None,
        id: ClipId::new(),
        track_id: tid,
        start_tick: Tick(7680),
        length_ticks: Tick(7680),
        muted: false,
        content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(1920), looped: true },
    });
    let s = Schedule::for_song(&p, &tempo, rate).unwrap();
    let events: Vec<(i64, f32)> = s.params.iter().map(|q| (q.frame, q.value)).collect();
    // clip at bar 3 (frame 192000), entering half way: loud; the pattern restarts at frame
    // 240000 (quiet), its step comes at 288000 (loud), it restarts at 336000 (quiet)
    assert_eq!(events, vec![(192_000, 1.0), (240_000, 0.2), (288_000, 1.0), (336_000, 0.2)]);
    // an Off pattern curve plays nowhere
    p.automation[0].mode = rawdawg_project::AutomationMode::Off;
    assert!(Schedule::for_song(&p, &tempo, rate).unwrap().params.is_empty());
    assert!(Schedule::for_pattern(&p, pid, &tempo, rate).params.is_empty());
}

/// Issue #151: a shortened pattern keeps its curves' points past its end. In a looped clip each
/// pass played them over the next one, which buzzed between two values; every pass plays what
/// Pattern mode does.
#[test]
fn a_shortened_patterns_automation_plays_in_song_mode_as_in_pattern_mode() {
    use rawdawg_audio_engine::schedule::{Schedule, ScheduledParam};
    use rawdawg_project::{
        ClipContent,
        Interpolation::{Linear, Step},
    };
    let rate = SampleRate(48_000);
    // the value at each frame that has one (the last of a frame stands)
    let values = |params: &[ScheduledParam]| params.iter().map(|q| (q.frame, q.value)).collect::<std::collections::BTreeMap<i64, f32>>();
    for points in [
        vec![(0, 0.0, Linear), (7680, 1.0, Linear)],
        vec![(0, 0.2, Step), (1920, 1.0, Step), (5760, 0.5, Step)],
        vec![(0, 0.2, Step), (3840, 1.0, Step), (5760, 0.5, Linear)],
        vec![(4800, 0.7, Linear), (7680, 1.0, Linear)],
    ] {
        let what = format!("{points:?}");
        let (mut p, _) = automation_song(points, rawdawg_project::AutomationMode::Read);
        let pid = p.patterns[0].id;
        p.automation[0].pattern_id = Some(pid);
        p.clips.truncate(1);
        p.patterns[0].length_ticks = Tick(3840);
        let tempo = p.tempo_map().unwrap();
        let pattern = Schedule::for_pattern(&p, pid, &tempo, rate);
        let pass = values(&pattern.params);
        // four passes of a bar
        p.clips[0].length_ticks = Tick(4 * 3840);
        let song = Schedule::for_song(&p, &tempo, rate).unwrap();
        assert_eq!(song.params.len(), 4 * pattern.params.len(), "{what}: no event twice");
        let four: std::collections::BTreeMap<i64, f32> = (0..4).flat_map(|k| pass.iter().map(move |(f, v)| (k * 96_000 + f, *v))).collect();
        assert_eq!(values(&song.params), four, "{what}");
        // not looped, it plays one pass and holds there, whole or split after that pass
        let ClipContent::Pattern { looped, .. } = &mut p.clips[0].content else { unreachable!() };
        *looped = false;
        assert_eq!(values(&Schedule::for_song(&p, &tempo, rate).unwrap().params), pass, "{what}: one pass");
        let ClipContent::Pattern { source_offset_ticks, .. } = &mut p.clips[0].content else { unreachable!() };
        *source_offset_ticks = Tick(5760);
        let held = Schedule::curve_value(&p.automation[0], 3839).unwrap();
        assert_eq!(values(&Schedule::for_song(&p, &tempo, rate).unwrap().params), [(0, held)].into(), "{what}: past its pass");
    }
}

/// The last point of an automation clip's curve plays at its tick when the clip is not looped;
/// looped, the curve starts again there.
#[test]
fn an_automation_clip_plays_its_last_point_and_holds_it_unless_it_loops() {
    use rawdawg_audio_engine::schedule::Schedule;
    use rawdawg_project::{ClipContent, Interpolation::Step};
    let (mut p, _) = automation_song(vec![(0, 0.2, Step), (960, 0.6, Step), (1920, 1.0, Step)], rawdawg_project::AutomationMode::Read);
    p.clips[1].length_ticks = Tick(3840);
    let events = |p: &Project| Schedule::for_song(p, &p.tempo_map().unwrap(), SampleRate(48_000)).unwrap().params.iter().map(|q| (q.frame, q.value)).collect::<Vec<_>>();
    assert_eq!(events(&p), [(0, 0.2), (24_000, 0.6), (48_000, 1.0)]);
    let ClipContent::Automation { looped, .. } = &mut p.clips[1].content else { unreachable!() };
    *looped = true;
    assert_eq!(events(&p), [(0, 0.2), (24_000, 0.6), (48_000, 0.2), (72_000, 0.6)]);
}

#[test]
fn removing_a_pattern_takes_its_automation_along_and_undo_brings_it_back() {
    let (mut p, curve) = pattern_automation_project();
    let other = rawdawg_project::Pattern { id: rawdawg_types::PatternId::new(), name: "Pattern 2".into(), lanes: Vec::new(), ..p.patterns[0].clone() };
    let other_id = other.id;
    let mut h = rawdawg_project::History::new();
    h.apply(&mut p, rawdawg_project::Command::AddPattern { pattern: other }).unwrap();
    let pid = p.patterns[0].id;
    h.apply(&mut p, rawdawg_project::Command::RemovePattern { id: pid }).unwrap();
    assert!(p.automation.iter().all(|c| c.id != curve), "the pattern's curve went with it");
    rawdawg_project::validate(&p).unwrap();
    h.undo(&mut p).unwrap();
    assert!(p.automation.iter().any(|c| c.id == curve && c.pattern_id == Some(pid)));
    rawdawg_project::validate(&p).unwrap();
    // a curve pointing at a missing pattern is refused
    let mut broken = p.clone();
    broken.automation[0].pattern_id = Some(rawdawg_types::PatternId::new());
    assert!(rawdawg_project::validate(&broken).is_err());
    assert!(p.patterns.iter().any(|x| x.id == other_id));
}

#[test]
fn timed_live_events_land_on_their_stream_frame_or_are_counted_late() {
    use rawdawg_types::events::{EventSource, TimedEvent};
    let p = project_with_notes(&[]);
    let ch = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    // render `blocks` blocks of 256; `send(b)` gives the commands sent before block b
    let run = |send: &dyn Fn(usize) -> Vec<EngineCommand>, blocks: usize| -> (Vec<f32>, u64) {
        let plan = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(plan);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut out = Vec::new();
        for b in 0..blocks {
            for c in send(b) {
                handle.send(c).unwrap();
            }
            engine.render_block(&mut l, &mut r);
            out.extend_from_slice(&l);
        }
        (out, handle.status.late_events.get())
    };
    let note = |at: u64| EngineCommand::LiveAt { channel: ch, event: TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 69, 0.9), stream_frame: at };
    // reference: the note at the start of block 4 (stream frame 1024)
    let (reference, late) = run(&|b| if b == 4 { vec![note(1024)] } else { vec![] }, 40);
    assert_eq!(late, 0);
    let onset = reference.iter().position(|s| s.abs() > 1e-6).expect("the note sounds");
    assert!((1024..1280).contains(&onset), "the note starts in block 4 (the attack rises from silence): {onset}");
    // the same note for frame 1124 (100 frames into block 4) is the reference shifted by 100
    let (inside, late) = run(&|b| if b == 4 { vec![note(1124)] } else { vec![] }, 40);
    assert_eq!(late, 0);
    assert!(inside[..1124].iter().all(|s| *s == 0.0));
    let d = (0..8000).map(|k| (inside[1124 + k] - reference[1024 + k]).abs()).fold(0.0f32, f32::max);
    assert!(d < 1e-6, "sample-accurate inside the block (max diff {d})");
    // sent two blocks early, for frame 1124 + 512: held, then exactly on its frame
    let (held, late) = run(&|b| if b == 4 { vec![note(1124 + 512)] } else { vec![] }, 40);
    assert_eq!(late, 0);
    let d = (0..8000).map(|k| (held[1636 + k] - reference[1024 + k]).abs()).fold(0.0f32, f32::max);
    assert!(held[..1636].iter().all(|s| *s == 0.0) && d < 1e-6, "held until its block (max diff {d})");
    // its frame has passed: played at the block start, counted late
    let (late_out, late) = run(&|b| if b == 4 { vec![note(500)] } else { vec![] }, 40);
    assert_eq!(late, 1);
    let d = (0..8000).map(|k| (late_out[1024 + k] - reference[1024 + k]).abs()).fold(0.0f32, f32::max);
    assert!(d < 1e-6, "late = as soon as possible (max diff {d})");
    // the hold is bounded: the event that does not fit is dropped and its source cancelled
    // (which empties the source's part of the hold but its note-offs, so the rest fits
    // again), counted late
    let many: Vec<EngineCommand> = (0..rawdawg_audio_engine::engine::MAX_PENDING_LIVE as u64 + 10)
        .map(|k| EngineCommand::LiveAt { channel: ch, event: TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, k as u32, 69, 0.9), stream_frame: 100_000 + k })
        .collect();
    let many = std::cell::RefCell::new(Some(many));
    let (_, late) = run(&|b| if b == 1 { many.borrow_mut().take().unwrap() } else { vec![] }, 3);
    assert_eq!(late, 1);
}

#[test]
fn timed_events_placed_from_the_engines_own_stamps_are_never_late_with_large_blocks() {
    use rawdawg_audio_engine::timing::{JitterBuffer, place_event};
    use rawdawg_types::events::{EventSource, TimedEvent};
    let p = project_with_notes(&[]);
    let ch = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let plan = compile(&p, 1, 1024, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 1024, &limits);
    engine.install_plan(plan);
    let (mut l, mut r) = (vec![0.0f32; 1024], vec![0.0f32; 1024]);
    let mut jb = JitterBuffer::default();
    for b in 0..40u32 {
        engine.render_block(&mut l, &mut r);
        let st = &handle.status;
        let (frame, wall, block) = (
            st.block_start_frame.load(std::sync::atomic::Ordering::Acquire),
            st.block_wall_us.load(std::sync::atomic::Ordering::Relaxed),
            st.block_frames.load(std::sync::atomic::Ordering::Relaxed),
        );
        assert_eq!(block, 1024);
        // a message sent just now, and one sent 15 ms ago (a UI frame of polling delay)
        let now = rawdawg_rt::clock::now_us();
        for (k, sent) in [now, now.saturating_sub(15_000)].into_iter().enumerate() {
            let at = place_event(&mut jb, frame, wall, block, 48_000, sent, now);
            let event = TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, b * 2 + k as u32, 60, 0.8);
            handle.send(EngineCommand::LiveAt { channel: ch, event, stream_frame: at }).unwrap();
        }
    }
    engine.render_block(&mut l, &mut r);
    assert_eq!(handle.status.late_events.get(), 0, "placed from the engine's stamps, nothing is late");
}

#[test]
fn panic_and_a_devices_all_notes_off_cancel_its_held_notes() {
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    let p = project_with_notes(&[]);
    let ch = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let run = |release: Option<EngineCommand>| -> f32 {
        let plan = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(plan);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        engine.render_block(&mut l, &mut r);
        // a note due two blocks from now from the device, and a typing note due as well
        let note = |src, id| EngineCommand::LiveAt { channel: ch, event: TimedEvent::note_on(0, src, 0, id, 60, 0.8), stream_frame: 256 + 600 };
        handle.send(note(EventSource::MidiDevice(0), 1)).unwrap();
        if let Some(c) = release {
            handle.send(c).unwrap();
        }
        let mut peak = 0.0f32;
        for _ in 0..20 {
            engine.render_block(&mut l, &mut r);
            peak = l.iter().fold(peak, |m, s| m.max(s.abs()));
        }
        peak
    };
    assert!(run(None) > 0.01, "the held note plays on its frame");
    assert_eq!(run(Some(EngineCommand::Panic { source: None })), 0.0, "Panic cancels it");
    assert_eq!(run(Some(EngineCommand::Panic { source: Some(EventSource::MidiDevice(0)) })), 0.0, "a panic of its source cancels it");
    assert!(run(Some(EngineCommand::Panic { source: Some(EventSource::TypingKeyboard) })) > 0.01, "another source's panic does not");
    // the release a disconnected device produces (an all-notes-off sent at once) cancels it too
    let off = EngineCommand::Live { channel: ch, event: TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::AllNotesOff { source: Some(EventSource::MidiDevice(0)) }) };
    assert_eq!(run(Some(off)), 0.0, "no note starts after the device's release");
}

#[test]
fn loop_heads_are_decoded_once_and_reused_by_every_recompile() {
    use rawdawg_audio_engine::AssetResolver;
    let (dir, p, id) = long_clip_project("heads");
    let mut cache = rawdawg_audio_engine::ProjectAssetCache::new(Some(dir.clone()));
    cache.sync(Some(dir.clone()), &p);
    let path = cache.stream_info(&id).expect("streamed").path;
    let limits = EngineLimits::DEFAULT;
    // no loop range: the Loop button can still loop the song at any time, so heads exist
    assert!(p.r#loop.is_none());
    for revision in 1..=5 {
        let out = compile(&p, revision, 256, &limits, &Default::default(), &cache).unwrap();
        drop(out);
    }
    // two clips (bar 1 at the song start, bar 2 inside the loop): one decode each, ever
    assert_eq!(rawdawg_audio_engine::stream::heads_decoded(&path), 2, "five compiles, two heads decoded");
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn a_morph_rack_keeps_its_notes_and_automated_position_across_a_recompile() {
    use rawdawg_synthesizer::morph_rack::{MorphRackState, PARAM_X};
    use rawdawg_synthesizer::patch::{Layer, Patch};
    // a held note; corner A a sine, corner B the same an octave up
    let mut p = project_with_notes(&[(0, 3840, 57)]);
    let sine = Patch { layers: vec![Layer::basic(rawdawg_dsp::oscillator::BasicWave::Sine)], ..Patch::default() };
    let mut up = sine.clone();
    up.layers[0].coarse_semitones = 12;
    let state = MorphRackState::new([sine.clone(), up.clone(), sine, up], 0.0, 0.0);
    p.channels[0].instrument = rawdawg_project::Instance::native(rawdawg_types::ids::native_types::MORPH, serde_json::to_value(&state).unwrap());
    let rack = p.channels[0].instrument.id;
    let limits = EngineLimits::DEFAULT;
    let first = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    let live = first.fingerprints.clone();
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(first.plan);
    handle.send(EngineCommand::Play).unwrap();
    // automation (a parameter event) moves X to corner B while the note plays
    handle.send(EngineCommand::Param { instance: rack, id: rawdawg_types::ParamId(PARAM_X), value: 1.0 }).unwrap();
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut out = Vec::new();
    for _ in 0..80 {
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    // an unrelated edit recompiles: the rack's state is unchanged, so the running rack continues
    p.channels[0].name = "Renamed".into();
    let second = compile(&p, 2, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap();
    assert!(handle.publish_plan(second.plan).is_ok());
    let swap_at = out.len();
    for _ in 0..80 {
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    assert!((dominant_frequency(&out[swap_at - 8192..swap_at], 48_000.0) - 440.0).abs() < 1.0, "at B before the edit");
    assert!((dominant_frequency(&out[swap_at + 1024..swap_at + 9216], 48_000.0) - 440.0).abs() < 1.0, "still at B after it (not back at the saved X)");
    for (k, block) in out[swap_at - 256..swap_at + 2048].chunks(256).enumerate() {
        assert!(rms(block) > 0.01, "the note keeps sounding through the swap (block {k})");
    }
}

/// An engine on the default project's synth channel, with its live input sender.
fn live_rig(block: usize) -> (Engine, rawdawg_audio_engine::EngineHandle, rawdawg_audio_engine::LiveInputSender, rawdawg_types::ChannelId) {
    live_rig_with(block, &EngineLimits::DEFAULT)
}

/// [`live_rig`] with other limits.
fn live_rig_with(block: usize, limits: &EngineLimits) -> (Engine, rawdawg_audio_engine::EngineHandle, rawdawg_audio_engine::LiveInputSender, rawdawg_types::ChannelId) {
    live_rig_notes(block, limits, &[])
}

/// [`live_rig_with`] on a pattern with these notes.
fn live_rig_notes(
    block: usize,
    limits: &EngineLimits,
    notes: &[(i64, i64, u8)],
) -> (Engine, rawdawg_audio_engine::EngineHandle, rawdawg_audio_engine::LiveInputSender, rawdawg_types::ChannelId) {
    assert!(limits.is_valid());
    let p = project_with_notes(notes);
    let ch = p.channels[0].id;
    let plan = compile(&p, 1, block, limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), block, limits);
    engine.install_plan(plan);
    let live = handle.take_live_input().expect("one live input");
    (engine, handle, live, ch)
}

fn render_peak(engine: &mut Engine, block: usize, blocks: usize) -> f32 {
    let (mut l, mut r) = (vec![0.0f32; block], vec![0.0f32; block]);
    let mut peak = 0.0f32;
    for _ in 0..blocks {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        peak = l.iter().chain(&r).fold(peak, |m, s| m.max(s.abs()));
    }
    peak
}

#[test]
fn a_controller_waits_for_those_put_off_on_however_many_channels() {
    use rawdawg_types::events::EventKind;
    // five instruments, 80 MIDI channels in all: a device with a full block moves the pedal on each, and
    // then another one on the last
    let mut p = project_with_notes(&[]);
    for _ in 0..4 {
        let mut more = p.channels[0].clone();
        (more.id, more.instrument.id) = (rawdawg_types::ChannelId::new(), rawdawg_types::InstanceId::new());
        p.channels.push(more);
    }
    let racks: Vec<_> = p.channels.iter().map(|c| c.id).collect();
    let limits = EngineLimits::DEFAULT;
    let pedal = |device, midi_channel, value| TimedEvent::new(0, EventSource::MidiDevice(device), midi_channel, EventKind::Control { cc: 64, value });
    for down in [false, true] {
        let (last, other) = if down { (1.0, 0.0) } else { (0.0, 1.0) };
        let plan = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(plan);
        let mut live = handle.take_live_input().unwrap();
        render_peak(&mut engine, 256, 4);
        for i in 0..256 {
            assert!(live.send_event(racks[0], TimedEvent::new(0, EventSource::MidiDevice(1), 0, EventKind::Control { cc: 1, value: 0.0 }), i));
        }
        for place in 0..80 {
            assert!(live.send_event(racks[place / 16], pedal(1, (place % 16) as u8, other), 1024));
        }
        assert!(live.send_event(racks[4], pedal(0, 15, last), 1025));
        render_peak(&mut engine, 256, 2);
        let probe = EventSource::MidiDevice(9);
        assert!(live.send_event(racks[4], TimedEvent::note_on(0, probe, 15, 1, 60, 0.9), 0));
        render_peak(&mut engine, 256, 20);
        assert!(live.send_event(racks[4], TimedEvent::note_off(0, probe, 15, 1, 60), 0));
        render_peak(&mut engine, 256, 1000);
        assert_eq!(handle.status.dropped_events.get(), 0);
        assert_eq!(render_peak(&mut engine, 256, 5) > 0.01, down);
    }
}

#[test]
fn late_controllers_of_several_devices_keep_the_order_they_came_in() {
    use rawdawg_types::events::EventKind;
    // review of 2026-12-31 (6571584108): the pedal messages of two keyboards came in after their
    // frames had passed; all at the block's start, they were played in the order of the devices
    let probe = EventSource::MidiDevice(9);
    // (device, MIDI channel, value, frame), one list a block
    let holds_on = |blocks: &[&[(u16, u8, f32, u64)]], midi_channel: u8| {
        let (mut engine, handle, mut live, ch) = live_rig(256);
        render_peak(&mut engine, 256, 4);
        for moves in blocks {
            for &(device, on, value, frame) in *moves {
                assert!(live.send_event(ch, TimedEvent::new(0, EventSource::MidiDevice(device), on, EventKind::Control { cc: 64, value }), frame));
            }
            render_peak(&mut engine, 256, 1);
        }
        assert!(live.send_event(ch, TimedEvent::note_on(0, probe, midi_channel, 1, 60, 0.9), 0));
        render_peak(&mut engine, 256, 20);
        assert!(live.send_event(ch, TimedEvent::note_off(0, probe, midi_channel, 1, 60), 0));
        render_peak(&mut engine, 256, 1000);
        assert_eq!(handle.status.dropped_events.get(), 0);
        render_peak(&mut engine, 256, 5) > 0.01
    };
    let holds = |moves: &[(u16, f32, u64)], midi_channel: u8| holds_on(&[&moves.iter().map(|&(device, value, frame)| (device, 0, value, frame)).collect::<Vec<_>>()], midi_channel);
    for (one, two) in [(0, 1), (1, 0)] {
        for last in [0.0, 1.0] {
            let other = 1.0 - last;
            assert_eq!(holds(&[(one, other, 10), (two, last, 11)], 0), last == 1.0, "{one}, {two}: {last}");
            // one of them has several, which take an offset each
            assert_eq!(holds(&[(one, last, 10), (one, other, 11), (one, other, 12), (two, last, 13)], 0), last == 1.0, "{one}, {two}: {last}");
            assert_eq!(holds(&[(one, other, 10), (two, last, 11), (one, other, 12), (two, last, 13)], 0), last == 1.0, "{one}, {two}: {last}");
            // the last one is just in time, for the start of the block
            assert_eq!(holds(&[(one, last, 10), (one, other, 11), (two, last, 4 * 256)], 0), last == 1.0, "{one}, {two}: {last}");
            // in time, their frames say it, not the order they came in
            assert_eq!(holds(&[(one, last, 4 * 256 + 100), (two, other, 4 * 256 + 50)], 0), last == 1.0, "{one}, {two}: {last}");
        }
    }
    assert!(!holds(&[(0, 0.0, 10), (1, 1.0, 11)], 1), "another MIDI channel has a pedal of its own");
    // and is not held up by what is late on this one
    let late = |frame| (1, 0, 0.5, frame);
    assert!(!holds_on(&[&[late(10), late(11), late(12), late(13), (0, 1, 1.0, 4 * 256), (2, 1, 0.0, 4 * 256 + 2)]], 1));
    // nor is anything by what was late in the block before
    assert!(!holds_on(&[&[late(10), late(11), late(12), late(13)], &[(0, 0, 1.0, 5 * 256), (2, 0, 0.0, 5 * 256 + 2)]], 0));
    // review of 2026-12-31 (6572903117): one in time that a late one had moved was not followed by the
    // next one, which its device sorted before it
    let block = 4 * 256;
    for down in [false, true] {
        let (last, other) = if down { (1.0, 0.0) } else { (0.0, 1.0) };
        let case = format!("{last}");
        // a late one moves the next, that one the one after, and so on, each from a device before it
        assert_eq!(holds(&[(2, other, block - 1), (1, other, block), (0, last, block + 1)], 0), down, "{case}");
        assert_eq!(holds(&[(3, last, block - 1), (2, other, block), (1, last, block + 1), (0, last, block + 2)], 0), down, "{case}");
        assert_eq!(holds(&[(3, other, block - 1), (2, last, block), (1, other, block + 1), (0, last, block + 2)], 0), down, "{case}");
        // moved by its own device's late ones, on another MIDI channel
        assert_eq!(holds_on(&[&[(1, 3, 1.0, 1), (1, 3, 1.0, 2), (1, 3, 1.0, 3), (1, 0, other, block), (0, 0, last, block + 1)]], 0), down, "{case}");
        // one asked for before a moved one goes by its frame, though it came in after it
        assert_eq!(holds(&[(2, other, block - 1), (1, last, block + 9), (1, last, block + 9), (0, other, block + 5)], 0), down, "{case}");
        // a block full of late ones: what has no room goes to the next one, and so does what follows it
        // there, also from a device with room
        let mut burst: Vec<(u16, f32, u64)> = (0..300).map(|i| (1, other, i)).collect();
        burst.push((0, last, block + 200));
        assert_eq!(holds(&burst, 0), down, "{case}, more than a block");
        burst.truncate(255);
        burst.extend([(1, other, block + 1), (0, last, block + 2)]);
        assert_eq!(holds(&burst, 0), down, "{case}, up to the block's end");
        // and what the device sends after that does not overtake it
        burst.extend([(1, other, block + 3), (0, other, block + 4), (0, last, block + 5)]);
        assert_eq!(holds(&burst, 0), down, "{case}, and on");
        // more of them moved in a block than are kept apart
        let mut moved: Vec<(u16, f32, u64)> = (0..100).map(|i| (3, other, i)).collect();
        moved.extend((0..90).map(|i| (1 + (i % 2) as u16, other, block + i)));
        moved.push((0, last, block + 90));
        assert_eq!(holds(&moved, 0), down, "{case}, many moved");
    }
}

#[test]
fn controllers_move_no_further_than_their_order_needs() {
    use rawdawg_types::events::EventKind;
    // where each of `moves` (device, MIDI channel, frame), one list a block from frame 1024 on, is
    // played: its number and its offset into its block, in the order of play
    let played = |blocks: &[&[(u16, u8, u64)]]| {
        let (mut engine, mut handle, mut live, ch) = live_rig(256);
        handle.send(EngineCommand::SetRecording(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render_peak(&mut engine, 256, 4);
        let mut sent = 0u8;
        for moves in blocks {
            for &(device, on, frame) in *moves {
                let event = TimedEvent::new(0, EventSource::MidiDevice(device), on, EventKind::Control { cc: 1, value: f32::from(sent) / 255.0 });
                assert!(live.send_event(ch, event, frame));
                sent += 1;
            }
            render_peak(&mut engine, 256, 1);
        }
        assert_eq!(handle.status.dropped_events.get(), 0);
        let of = |r: rawdawg_audio_engine::RecordedEvent| match r.event.kind {
            EventKind::Control { value, .. } => ((value * 255.0).round() as u8, r.clock % 256),
            other => panic!("{other:?}"),
        };
        let mut all: Vec<_> = std::iter::from_fn(|| handle.poll_recorded()).map(of).collect();
        all.sort_by_key(|&(number, _)| number);
        all.into_iter().map(|(_, offset)| offset as u64).collect::<Vec<_>>()
    };
    let block = 4 * 256;
    // one on another MIDI channel stays at its frame
    assert_eq!(played(&[&[(2, 0, 1), (2, 0, 2), (2, 0, 3), (1, 0, block + 1), (0, 1, block + 1)]]), [0, 1, 2, 3, 1]);
    // one asked for between two that were moved, whichever of them came in first, follows the one
    // before it and not the one after it
    assert_eq!(played(&[&[(2, 0, block + 9), (2, 0, block + 9), (2, 0, block + 9), (1, 0, block + 5), (1, 0, block + 5), (0, 0, block + 10)]]), [9, 10, 11, 5, 6, 12]);
    assert_eq!(played(&[&[(2, 0, 1), (2, 0, 2), (2, 0, 3), (1, 0, block + 5), (1, 0, block + 5), (0, 0, block + 2)]]), [0, 1, 2, 5, 6, 3]);
    // nothing of one block, however much was moved there, moves what is in the next
    let mut many: Vec<(u16, u8, u64)> = (0..100).map(|i| (3, 0, i)).collect();
    many.extend((0..90).map(|i| (1 + (i % 2) as u16, 0, block + i)));
    assert_eq!(played(&[&many, &[(0, 0, block + 256 + 120)]]).last(), Some(&120));
}

#[test]
fn what_a_device_sends_after_a_controller_that_was_put_off_does_not_overtake_it() {
    use rawdawg_types::events::EventKind;
    // the pedal of device 0 goes down after a block full of late controllers, and its key comes up
    // after that: the note is held
    let key = EventSource::MidiDevice(0);
    let block = 4 * 256;
    for late in [255, 300] {
        for pedal in [true, false] {
            let (mut engine, handle, mut live, ch) = live_rig(256);
            assert!(live.send_event(ch, TimedEvent::note_on(0, key, 0, 1, 60, 0.9), 0));
            render_peak(&mut engine, 256, 4);
            let control = |device, value| TimedEvent::new(0, EventSource::MidiDevice(device), 0, EventKind::Control { cc: 64, value });
            for i in 0..late {
                assert!(live.send_event(ch, control(1, 0.0), i));
            }
            assert!(live.send_event(ch, control(1, 0.0), block + 1));
            if pedal {
                assert!(live.send_event(ch, control(0, 1.0), block + 2));
            }
            assert!(live.send_event(ch, TimedEvent::note_off(0, key, 0, 1, 60), block + 3));
            render_peak(&mut engine, 256, 1000);
            assert_eq!(handle.status.dropped_events.get(), 0);
            assert_eq!(render_peak(&mut engine, 256, 5) > 0.01, pedal, "{late} late ones, pedal {pedal}");
        }
    }
}

#[test]
fn a_controller_asked_for_before_one_that_was_put_off_plays_at_its_frame() {
    use rawdawg_types::events::EventKind;
    // review of 2026-12-31 (6574112973): once a controller had no room in its block, every one that came
    // in after it waited too, also one asked for before it, and what follows that one did not
    let block = 4 * 64;
    let mut p = project_with_notes(&[]);
    for _ in 0..4 {
        let mut more = p.channels[0].clone();
        (more.id, more.instrument.id) = (rawdawg_types::ChannelId::new(), rawdawg_types::InstanceId::new());
        p.channels.push(more);
    }
    let racks: Vec<_> = p.channels.iter().map(|c| c.id).collect();
    let limits = EngineLimits::DEFAULT;
    let rig = || {
        let plan = compile(&p, 1, 64, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 64, &limits);
        engine.install_plan(plan);
        let live = handle.take_live_input().unwrap();
        (engine, handle, live)
    };
    let from = EventSource::MidiDevice;
    // device 1 has a late event for every frame of the block: what it sends next has no room there
    let fill = |live: &mut rawdawg_audio_engine::LiveInputSender| {
        (0..64).for_each(|i| assert!(live.send_event(racks[0], TimedEvent::new(0, from(1), 0, EventKind::PitchBend { value: 0.0 }), i)));
    };
    // the last of `moves` (device, place, offset it is asked for at), on places of 16 MIDI channels an
    // instrument: the offset it is played at, or `None` in the next block
    let last_of = |moves: &[(u16, usize, u64)]| {
        let (mut engine, mut handle, mut live) = rig();
        handle.send(EngineCommand::SetRecording(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render_peak(&mut engine, 64, 4);
        fill(&mut live);
        for (i, &(device, place, offset)) in moves.iter().enumerate() {
            let cc = if i + 1 == moves.len() { 64 } else { 1 };
            assert!(live.send_event(racks[place / 16], TimedEvent::new(0, from(device), (place % 16) as u8, EventKind::Control { cc, value: 1.0 }), block + offset));
        }
        render_peak(&mut engine, 64, 4);
        assert_eq!(handle.status.dropped_events.get(), 0);
        let played: Vec<_> = std::iter::from_fn(|| handle.poll_recorded()).filter(|r| matches!(r.event.kind, EventKind::Control { cc: 64, .. })).map(|r| r.clock as u64).collect();
        assert_eq!(played.len(), 1);
        Some(played[0] - block).filter(|offset| *offset < 64)
    };
    for (asked, plays) in [(4, Some(4)), (39, Some(39)), (40, None), (41, None)] {
        assert_eq!(last_of(&[(1, 0, 40), (0, 0, asked)]), plays, "one put off at 40, then one for {asked}");
    }
    // another MIDI channel, or another instrument, does not wait for it
    for place in [1, 16] {
        assert_eq!(last_of(&[(1, 0, 40), (0, place, 41)]), Some(41), "place {place}");
    }
    // of several that were put off the first counts, whichever came in first
    for both in [[20, 40], [40, 20]] {
        let two = |asked| last_of(&[(1, 0, both[0]), (1, 0, both[1]), (0, 0, asked)]);
        assert_eq!((two(19), two(30)), (Some(19), None), "{both:?}");
    }
    // also where there are more places than are kept apart
    let mut many: Vec<(u16, usize, u64)> = (0..70).map(|place| (1, place, if place == 68 { 20 } else { 40 })).collect();
    for (asked, plays) in [(19, Some(19)), (30, None)] {
        many.push((0, 79, asked));
        assert_eq!(last_of(&many), plays, "70 places put off, then one for {asked}");
        many.pop();
    }
    // the reviewer's case: a pedal goes down before the key of a third device comes up, and holds its note
    for pedal in [true, false] {
        let (mut engine, handle, mut live) = rig();
        assert!(live.send_event(racks[0], TimedEvent::note_on(0, from(2), 0, 1, 60, 0.9), 0));
        render_peak(&mut engine, 64, 4);
        fill(&mut live);
        assert!(live.send_event(racks[0], TimedEvent::new(0, from(1), 0, EventKind::Control { cc: 1, value: 0.0 }), block + 40));
        if pedal {
            assert!(live.send_event(racks[0], TimedEvent::new(0, from(0), 0, EventKind::Control { cc: 64, value: 1.0 }), block + 4));
        }
        assert!(live.send_event(racks[0], TimedEvent::note_off(0, from(2), 0, 1, 60), block + 5));
        render_peak(&mut engine, 64, 4000);
        assert_eq!(handle.status.dropped_events.get(), 0);
        assert_eq!(render_peak(&mut engine, 64, 20) > 0.01, pedal, "pedal: {pedal}");
    }
}

#[test]
fn a_burst_of_direct_input_is_rendered_without_allocating_and_in_bounded_batches() {
    use rawdawg_audio_engine::engine::{LIVE_CANCEL_RESERVE, MAX_INPUTS_PER_BLOCK};
    let (mut engine, handle, mut live, ch) = live_rig(64);
    render_peak(&mut engine, 64, 1);
    let capacity = live.free_slots();
    // every slot but the reserve, all due in the next block: notes, releases and controllers
    // from 24 devices (one source gets one frame per event: a block holds 64 of its events)
    let burst = capacity - LIVE_CANCEL_RESERVE;
    assert!(burst > 2 * MAX_INPUTS_PER_BLOCK, "the burst is larger than a block's batch");
    for k in 0..burst as u32 {
        let src = EventSource::MidiDevice((k / 3 % 24) as u16);
        let pitch = 36 + (k % 48) as u8;
        let event = match k % 3 {
            0 => TimedEvent::note_on(0, src, 0, k, pitch, 0.5),
            // (the release of the note before, on its key)
            1 => TimedEvent::note_off(0, src, 0, k - 1, 36 + ((k - 1) % 48) as u8),
            _ => TimedEvent::new(0, src, 0, rawdawg_types::events::EventKind::Control { cc: 1, value: (k % 128) as f32 / 127.0 }),
        };
        // a device's timestamps only move forward: spread over the next block in order
        assert!(live.send_event(ch, event, 64 + u64::from(k) * 64 / burst as u64), "event {k}");
    }
    assert!(!live.send_event(ch, TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 60, 0.5), 64), "the reserve is not for events");
    assert_eq!(handle.status.live_input_overflows.get(), 1, "and the refusal is counted");
    // one block takes one batch, and sorting and staging it allocate nothing
    let (mut l, mut r) = (vec![0.0f32; 64], vec![0.0f32; 64]);
    let (_, allocs) = measure_rt(|| engine.render_block(&mut l, &mut r));
    assert_eq!(allocs, 0, "the render thread allocated while taking a burst of direct input");
    assert_eq!(live.free_slots() - LIVE_CANCEL_RESERVE, MAX_INPUTS_PER_BLOCK, "one batch per block, not the whole queue");
    // the rest follows in later blocks, still without allocating
    let (_, allocs) = measure_rt(|| {
        for _ in 0..8 {
            engine.render_block(&mut l, &mut r);
        }
    });
    assert_eq!(allocs, 0);
    assert_eq!(live.free_slots(), capacity, "drained");
    assert_eq!(handle.status.dropped_events.get(), 0, "nothing was dropped on the way");
}

#[test]
fn a_cancel_on_the_live_queue_ends_every_note_sent_before_it_staged_held_or_sounding() {
    let src = EventSource::MidiDevice(0);
    let on = |id| TimedEvent::note_on(0, src, 0, id, 60, 0.9);
    // reference: without a cancel the notes sound
    let (mut engine, _h, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    assert!(live.send_event(ch, on(1), 256 + 100));
    assert!(render_peak(&mut engine, 256, 40) > 0.01);
    // staged in this block (frame 100 of it), then cancelled in the same drain: never starts
    let (mut engine, _h, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    assert!(live.send_event(ch, on(1), 256 + 100));
    assert!(live.send_cancel(src));
    assert_eq!(render_peak(&mut engine, 256, 40), 0.0, "a note staged before the cancel must not start after it");
    // held for a later block, then cancelled
    let (mut engine, _h, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    assert!(live.send_event(ch, on(1), 256 * 4));
    render_peak(&mut engine, 256, 1);
    assert!(live.send_cancel(src));
    assert_eq!(render_peak(&mut engine, 256, 40), 0.0, "a held note must not start after the cancel");
    // sounding, then cancelled: released
    let (mut engine, _h, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    assert!(live.send_event(ch, on(1), 256));
    assert!(render_peak(&mut engine, 256, 10) > 0.01);
    assert!(live.send_cancel(src));
    render_peak(&mut engine, 256, 400);
    assert!(render_peak(&mut engine, 256, 4) < 1e-4, "released");
    // only that source: another device's note plays on
    let (mut engine, _h, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    assert!(live.send_event(ch, TimedEvent::note_on(0, EventSource::MidiDevice(1), 0, 1, 60, 0.9), 256 + 100));
    assert!(live.send_cancel(src));
    assert!(render_peak(&mut engine, 256, 40) > 0.01, "another source is not cancelled");
}

#[test]
fn a_panic_also_drops_direct_notes_already_staged_in_its_block() {
    let src = EventSource::MidiDevice(0);
    for panic in [EngineCommand::Panic { source: Some(src) }, EngineCommand::Panic { source: None }] {
        let (mut engine, mut handle, mut live, ch) = live_rig(256);
        render_peak(&mut engine, 256, 1);
        // the direct note is drained into this block at frame 100; the panic comes after it
        assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 256 + 100));
        handle.send(panic.clone()).unwrap();
        assert_eq!(render_peak(&mut engine, 256, 40), 0.0, "{panic:?}: the note started after the panic");
    }
}

#[test]
fn a_cancel_is_an_exact_position_in_the_live_queue() {
    use rawdawg_audio_engine::engine::LIVE_CANCEL_RESERVE;
    let (mut engine, _handle, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    let noisy = EventSource::MidiDevice(1);
    let src = EventSource::MidiDevice(0);
    // a note of `src` four batches deep, then the queue fills completely
    while live.free_slots() > LIVE_CANCEL_RESERVE + 1 {
        assert!(live.send_event(ch, TimedEvent::new(0, noisy, 0, rawdawg_types::events::EventKind::PitchBend { value: 0.0 }), 256 + 100));
    }
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 256 + 100));
    while live.send_cancel(noisy) {}
    assert!(!live.send_cancel(src), "no room: the caller keeps it (the route owes it)");
    // a batch later there is room: queued now, behind the note
    render_peak(&mut engine, 256, 1);
    assert!(live.send_cancel(src));
    // and a key sent after it plays, though the queue is still full of other traffic
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 2, 64, 0.9), 0));
    let mut heard = 0.0f32;
    for _ in 0..40 {
        heard = heard.max(render_peak(&mut engine, 256, 1));
    }
    assert!(heard > 0.01, "the key after the cancellation was erased");
    assert!(live.send_event(ch, TimedEvent::note_off(0, src, 0, 2, 64), 0));
    render_peak(&mut engine, 256, 400);
    assert!(render_peak(&mut engine, 256, 4) < 1e-4, "the note before the cancellation still sounds");
}

#[test]
fn an_event_that_spills_over_twice_keeps_its_place_before_its_sources_later_events() {
    // the review's probe: 32-frame blocks, 64 late bends, then a note-on and its note-off of
    // the same source on later frames. The note-on spills into two later blocks; it used to be
    // appended behind its own held release and sound for good
    let (mut engine, handle, mut live, ch) = live_rig(32);
    render_peak(&mut engine, 32, 8);
    let src = EventSource::MidiDevice(0);
    for k in 0..64u64 {
        assert!(live.send_event(ch, TimedEvent::new(0, src, 0, rawdawg_types::events::EventKind::PitchBend { value: 0.0 }), 10 + k));
    }
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 200));
    // due in the block after the next one (320..352): still held while the note-on spills
    // the second time
    assert!(live.send_event(ch, TimedEvent::note_off(0, src, 0, 1, 60), 330));
    render_peak(&mut engine, 32, 6000);
    assert!(render_peak(&mut engine, 32, 20) < 1e-4, "the note-on was put behind its release");
    assert_eq!(handle.status.dropped_events.get(), 0, "nothing was dropped");
}

#[test]
fn a_release_never_overtakes_its_note_inside_the_engine() {
    let src = EventSource::MidiDevice(0);
    let sounding_after = |engine: &mut Engine| {
        render_peak(engine, 256, 400);
        render_peak(engine, 256, 4)
    };
    // both late: they used to land on frame 0 together, where the release sorts first
    let (mut engine, _h, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 4);
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 10));
    assert!(live.send_event(ch, TimedEvent::note_off(0, src, 0, 1, 60), 20));
    assert!(sounding_after(&mut engine) < 1e-4, "two late events: the release came first and the note stuck");
    assert_eq!(_h.status.late_events.get(), 2, "both were late");
    // both held for one later block: drained in the order they came, or the release (placed
    // first) would push its note-on behind it
    let (mut engine, _h2, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 256 * 4 + 10));
    assert!(live.send_event(ch, TimedEvent::note_off(0, src, 0, 1, 60), 256 * 4 + 20));
    assert!(sounding_after(&mut engine) < 1e-4, "a held pair was drained out of order and the note stuck");
    // the hold is full: the note-on is held, the release used to play at once
    let (mut engine, handle, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    let far = 256 * 30;
    for k in 0..rawdawg_audio_engine::engine::MAX_PENDING_LIVE as u64 - 1 {
        assert!(live.send_event(ch, TimedEvent::new(0, EventSource::MidiDevice(5), 0, rawdawg_types::events::EventKind::PitchBend { value: 0.0 }), far + 400 + k));
    }
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), far));
    assert!(live.send_event(ch, TimedEvent::note_off(0, src, 0, 1, 60), far + 300));
    render_peak(&mut engine, 256, 1);
    assert!(handle.status.dropped_events.get() >= 1, "the event that did not fit is counted");
    assert!(sounding_after(&mut engine) < 1e-4, "the held note started after its release");
    // the same pair through the UI's command queue, both late after a burst of other commands
    let (mut engine, mut handle, _live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 4);
    let instance = engine.plan().channels[0].instance_id;
    for _ in 0..rawdawg_audio_engine::engine::MAX_INPUTS_PER_BLOCK + 10 {
        handle.send(EngineCommand::Param { instance, id: rawdawg_types::ParamId(u32::MAX), value: 0.5 }).unwrap();
    }
    handle.send(EngineCommand::LiveAt { channel: ch, event: TimedEvent::note_on(0, src, 0, 1, 60, 0.9), stream_frame: 10 }).unwrap();
    handle.send(EngineCommand::LiveAt { channel: ch, event: TimedEvent::note_off(0, src, 0, 1, 60), stream_frame: 20 }).unwrap();
    assert!(sounding_after(&mut engine) < 1e-4, "a pair split across command batches stuck");
    // and a release lost to a full command queue becomes a cancellation of its source
    let (mut engine, mut handle, _live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    handle.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 60, 0.9) }).unwrap();
    while handle.send(EngineCommand::Param { instance, id: rawdawg_types::ParamId(u32::MAX), value: 0.5 }).is_ok() {}
    assert!(handle.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 1, 60) }).is_err());
    // its panic is owed: queued by the UI's next frame that finds room
    for _ in 0..400 {
        render_peak(&mut engine, 256, 1);
        handle.flush_panics();
    }
    assert!(render_peak(&mut engine, 256, 4) < 1e-4, "the note whose release did not fit is still sounding");
    // and a key typed after that panic plays
    handle.send(EngineCommand::Live { channel: ch, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 2, 64, 0.9) }).unwrap();
    assert!(render_peak(&mut engine, 256, 20) > 0.01, "the key after the owed panic was cut");
}

#[test]
fn two_writes_of_one_parameter_in_one_block_end_on_the_later_one() {
    // the review's probe: two edits of one parameter in one callback, the later one lower
    let (mut engine, mut handle, _live, _ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    let instance = engine.plan().channels[0].instance_id;
    let id = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    handle.send(EngineCommand::Param { instance, id, value: 0.9 }).unwrap();
    handle.send(EngineCommand::Param { instance, id, value: 0.1 }).unwrap();
    render_peak(&mut engine, 256, 1);
    let got = engine.plan_mut().channels[0].processor.param(id).expect("the synth has a master gain");
    assert!((got - 0.1).abs() < 1e-4, "the earlier write applied last: {got}");
}

#[test]
fn the_block_stamp_is_one_blocks_or_none() {
    use std::sync::atomic::Ordering::SeqCst;
    let (mut engine, handle, _live, _ch) = live_rig(256);
    let st = &handle.status;
    assert_eq!(st.block_stamp(), None, "nothing rendered yet: no stamp to place events with");
    render_peak(&mut engine, 256, 3);
    let stamp = st.block_stamp().expect("a consistent stamp");
    assert_eq!((stamp.start_frame, stamp.frames), (512, 256));
    // a reader that meets the writer halfway (new time written, frame and length not yet)
    // gets nothing rather than a mix of two blocks
    st.stamp_seq.fetch_add(1, SeqCst);
    st.block_wall_us.store(stamp.wall_us + 5_333, SeqCst);
    assert_eq!(st.block_stamp(), None);
    st.block_start_frame.store(768, SeqCst);
    st.stamp_seq.fetch_add(1, SeqCst);
    assert_eq!(st.block_stamp().map(|s| s.start_frame), Some(768), "complete again: the new block");
}

#[test]
fn a_panic_of_every_source_ends_exactly_the_direct_input_sent_before_it() {
    use rawdawg_audio_engine::engine::MAX_INPUTS_PER_BLOCK;
    use rawdawg_types::events::EventKind;
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let controller = |k: u32| TimedEvent::new(0, EventSource::MidiDevice(2 + (k % 16) as u16), 0, EventKind::Control { cc: 1, value: 0.0 });
    // the review's probe: a full batch of other traffic, a note behind it, then Escape. The
    // note was sent before the panic; it used to be drained a block after it and sound on
    let (mut engine, mut handle, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    for k in 0..MAX_INPUTS_PER_BLOCK as u32 {
        assert!(live.send_event(ch, controller(k), 0));
    }
    assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 1, 60, 0.9), 0));
    handle.send(EngineCommand::Panic { source: None }).unwrap();
    assert_eq!(render_peak(&mut engine, 256, 40), 0.0, "a note sent before the panic survived it");
    assert_eq!(handle.status.dropped_events.get(), 0);
    // the inverse: the panic first, then a direct note. The live queue is drained first, and
    // the panic used to erase the note sent after it
    let (mut engine, mut handle, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    handle.send(EngineCommand::Panic { source: None }).unwrap();
    assert!(live.send_event(ch, TimedEvent::note_on(0, b, 0, 1, 60, 0.9), 256 + 10));
    assert!(render_peak(&mut engine, 256, 40) > 0.01, "a note sent after the panic was erased by it");
    // a panic that waited for room in the command queue: a note sounding before it ends, a
    // note sent after it waits for it and then plays
    for later in [false, true] {
        let (mut engine, mut handle, mut live, ch) = live_rig(256);
        render_peak(&mut engine, 256, 1);
        assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 1, 60, 0.9), 256));
        assert!(render_peak(&mut engine, 256, 4) > 0.01);
        while handle.send(EngineCommand::SetMetronome(false)).is_ok() {}
        assert!(handle.send(EngineCommand::Panic { source: None }).is_ok(), "no room: the handle keeps the panic (nothing to retry)");
        if later {
            assert!(live.send_event(ch, TimedEvent::note_on(0, b, 0, 1, 64, 0.9), 0));
        }
        for _ in 0..400 {
            handle.flush_panics();
            render_peak(&mut engine, 256, 1);
        }
        let heard = render_peak(&mut engine, 256, 4);
        if later {
            assert!(heard > 0.01, "the note sent after the owed panic was erased by it");
        } else {
            assert!(heard < 1e-4, "the owed panic did not end the note sent before it");
        }
    }
}

#[test]
fn a_cancel_releases_its_notes_even_when_its_block_is_full() {
    use rawdawg_types::events::EventKind;
    // the smallest valid stage: 16 events per channel and block
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let bend = TimedEvent::new(0, b, 0, EventKind::PitchBend { value: 0.0 });
    let sounding_after = |engine: &mut Engine| {
        render_peak(engine, 256, 400);
        render_peak(engine, 256, 4)
    };
    // the review's probe: a sounding note, a block filled by another device, then the cancel.
    // Its release found no room and was dropped; the note sounded on. With a key sent after
    // the cancel, that key must wait behind the release, not be cut by it
    for later in [false, true] {
        let (mut engine, handle, mut live, ch) = live_rig_with(256, &limits);
        render_peak(&mut engine, 256, 1);
        assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 1, 60, 0.9), 256));
        assert!(render_peak(&mut engine, 256, 10) > 0.01);
        for _ in 0..16 {
            assert!(live.send_event(ch, bend, 0));
        }
        assert!(live.send_cancel(a));
        if later {
            assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 2, 64, 0.9), 0));
        }
        let heard = sounding_after(&mut engine);
        if later {
            assert!(heard > 0.01, "the key sent after the cancel was cut by its release");
        } else {
            assert!(heard < 1e-4, "the cancel's release was lost in a full block");
        }
        assert_eq!(handle.status.dropped_events.get(), 0, "nothing is dropped: the release waits a block");
    }
    // a note-off that finds the block full: its note still ends (the source's release follows
    // in the next block)
    let (mut engine, handle, mut live, ch) = live_rig_with(256, &limits);
    render_peak(&mut engine, 256, 1);
    assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 1, 60, 0.9), 256));
    assert!(render_peak(&mut engine, 256, 10) > 0.01);
    for _ in 0..16 {
        assert!(live.send_event(ch, bend, 0));
    }
    assert!(live.send_event(ch, TimedEvent::note_off(0, a, 0, 1, 60), 0));
    assert!(sounding_after(&mut engine) < 1e-4, "a note-off dropped in a full block left its note sounding");
    assert_eq!(handle.status.dropped_events.get(), 1, "the note-off that did not fit is counted");
    // the same for All Notes Off (CC 123), a note off for each note of its channel (MIDI 1.0)
    let (mut engine, handle, mut live, ch) = live_rig_with(256, &limits);
    render_peak(&mut engine, 256, 1);
    assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 1, 60, 0.9), 256));
    assert!(render_peak(&mut engine, 256, 10) > 0.01);
    for _ in 0..16 {
        assert!(live.send_event(ch, bend, 0));
    }
    assert!(live.send_event(ch, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 }), 0));
    assert!(sounding_after(&mut engine) < 1e-4, "an All Notes Off dropped in a full block left its note sounding");
    assert_eq!(handle.status.dropped_events.get(), 1, "the All Notes Off that did not fit is counted");
    // review 6163823108: a sustain pedal-up (or a Reset All Controllers) that finds the block
    // full was dropped and the pedal held its note for good. It is owed to its channel and
    // lifts the pedal at the start of the next block; the source's later events wait behind it
    let pedal = |value| TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value });
    for lift in [pedal(0.0), TimedEvent::new(0, a, 0, EventKind::Control { cc: 121, value: 0.0 })] {
        let (mut engine, handle, mut live, ch) = live_rig_with(256, &limits);
        render_peak(&mut engine, 256, 1);
        assert!(live.send_event(ch, pedal(1.0), 256));
        assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 1, 60, 0.9), 256));
        assert!(live.send_event(ch, TimedEvent::note_off(0, a, 0, 1, 60), 512));
        assert!(sounding_after(&mut engine) > 0.01, "the pedal holds the note");
        for _ in 0..16 {
            assert!(live.send_event(ch, bend, 0));
        }
        assert!(live.send_event(ch, lift, 0));
        // the next key of the device, sent after the lift, sounds after it: not held by the pedal
        assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 2, 64, 0.9), 0));
        assert!(live.send_event(ch, TimedEvent::note_off(0, a, 0, 2, 64), 0));
        assert!(sounding_after(&mut engine) < 1e-4, "{:?} dropped in a full block left the pedal holding its note", lift.kind);
        assert_eq!(handle.status.dropped_events.get(), 1, "the lift that did not fit is counted");
    }
    // review 6163823108: a lift owed when the device is cancelled in the same block was
    // dropped with the cancellation, and the pedal stayed down: the device's next note, played
    // with the pedal up, was held. A pedal-up survives a cancellation as a note-off does (a
    // hosted plugin learns of no per-device cancellation), a Reset All Controllers as the
    // pedal-up it owes; and the next note ends
    for lift in [pedal(0.0), TimedEvent::new(0, a, 0, EventKind::Control { cc: 121, value: 0.0 })] {
        let (mut engine, _handle, mut live, ch) = live_rig_with(256, &limits);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(1024)));
        engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
        render_peak(&mut engine, 256, 1);
        assert!(live.send_event(ch, pedal(1.0), 256));
        render_peak(&mut engine, 256, 2);
        for _ in 0..16 {
            assert!(live.send_event(ch, bend, 0));
        }
        assert!(live.send_event(ch, lift, 0));
        assert!(live.send_cancel(a));
        render_peak(&mut engine, 256, 4);
        let controls: Vec<EventKind> = seen.lock().unwrap().iter().map(|(_, k)| *k).filter(|k| matches!(k, EventKind::Control { cc: 64 | 121, .. })).collect();
        // (the channel's note stage lifts the device's pedal at the cancellation itself, review
        // 6337249090; the lift owed from the full block follows as the device sent it)
        assert_eq!(
            controls[..2],
            [EventKind::Control { cc: 64, value: 1.0 }, EventKind::Control { cc: 64, value: 0.0 }],
            "{:?}: the pedal lifts after the cancellation",
            lift.kind
        );
        assert!(controls[2..].iter().all(|k| *k == EventKind::Control { cc: 64, value: 0.0 }), "{:?}: nothing presses it again: {controls:?}", lift.kind);
    }
    // in the instrument: the cancellation itself lifts the device's pedal, so its next note,
    // played with the pedal up, ends
    let (mut engine, _handle, mut live, ch) = live_rig_with(256, &limits);
    render_peak(&mut engine, 256, 1);
    assert!(live.send_event(ch, pedal(1.0), 256));
    render_peak(&mut engine, 256, 2);
    assert!(live.send_cancel(a));
    render_peak(&mut engine, 256, 2);
    assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 3, 67, 0.9), 0));
    assert!(live.send_event(ch, TimedEvent::note_off(0, a, 0, 3, 67), 0));
    assert!(sounding_after(&mut engine) < 1e-4, "the next note was held by a pedal the cancellation left down");
}

#[test]
fn the_recorder_gets_the_notes_the_engine_played_and_the_releases_of_a_cancel() {
    use rawdawg_audio_engine::Take;
    use rawdawg_types::events::EventKind;
    let src = EventSource::MidiDevice(0);
    let (mut engine, mut handle, mut live, ch) = live_rig(256);
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    let mut take = Take::new(
        rawdawg_types::PatternId::new(),
        ch,
        1 << 20,
        0,
        false,
        rawdawg_transport::TempoMap::constant(rawdawg_types::units::UsPerQuarter(500_000)),
        SampleRate(48_000),
        0.0,
    );
    // the review's probe: a note staged at frame 100 of the next block and cancelled in the
    // same drain. It never plays, and it used to be recorded anyway
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 256 + 100));
    assert!(live.send_cancel(src));
    assert_eq!(render_peak(&mut engine, 256, 4), 0.0);
    while let Some(ev) = handle.poll_recorded() {
        assert!(!matches!(ev.event.kind, EventKind::NoteOn { .. }), "recorded a note the engine never played: {ev:?}");
        take.push(ev);
    }
    // a sounding note ended by a cancel ends there in the take too (25 frames per tick)
    let on_frame: u64 = 256 * 5;
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 2, 64, 0.9), on_frame));
    assert!(render_peak(&mut engine, 256, 10) > 0.01);
    let cancel_frame: u64 = 256 * 15;
    assert!(live.send_cancel(src));
    render_peak(&mut engine, 256, 40);
    while let Some(ev) = handle.poll_recorded() {
        take.push(ev);
    }
    take.finish(48_000 * 4);
    assert_eq!(take.notes.len(), 1, "{:?}", take.notes);
    assert_eq!(take.notes[0].pitch, 64);
    assert_eq!(take.notes[0].tick.0, on_frame as i64 / 25);
    assert_eq!(take.notes[0].duration_ticks.0, (cancel_frame - on_frame) as i64 / 25, "the note runs to the cancel, not to the end of the take");
}

#[test]
fn a_source_cancellation_under_pressure_never_becomes_a_release_of_every_source() {
    use rawdawg_audio_engine::engine::OWED_RELEASES;
    use rawdawg_types::events::EventKind;
    // the review's probe, past the boundary: the smallest valid stage filled by one device,
    // then more cancellations of other devices than the engine can owe at once. The ninth used
    // to turn into a release of every source and cut device 0's held note
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    // devices the synth tells apart from device 0 (it folds device numbers into a few voice
    // source slots; a device sharing device 0's slot would release its note by design)
    let slot = rawdawg_synthesizer::registry::source_slot;
    let devices: Vec<u16> = (1..).filter(|&d| slot(EventSource::MidiDevice(d)) != slot(EventSource::MidiDevice(0))).take(OWED_RELEASES + 8).collect();
    let run = |held: u16| {
        let (mut engine, handle, mut live, ch) = live_rig_with(256, &limits);
        render_peak(&mut engine, 256, 1);
        assert!(live.send_event(ch, TimedEvent::note_on(0, EventSource::MidiDevice(held), 0, 1, 60, 0.9), 256));
        assert!(render_peak(&mut engine, 256, 10) > 0.01);
        let filler = EventSource::MidiDevice(u16::MAX);
        for _ in 0..16 {
            assert!(live.send_event(ch, TimedEvent::new(0, filler, 0, EventKind::PitchBend { value: 0.0 }), 0));
        }
        for &d in &devices {
            assert!(live.send_cancel(EventSource::MidiDevice(d)), "cancel {d}");
        }
        render_peak(&mut engine, 256, 400);
        let heard = render_peak(&mut engine, 256, 4);
        assert_eq!(handle.status.dropped_events.get(), 0, "nothing dropped: the input waits");
        heard
    };
    assert!(run(0) > 0.01, "a device nobody cancelled was released");
    // and the cancellations past the boundary still happen, in later blocks
    assert!(run(*devices.last().unwrap()) < 1e-4, "the last cancellation was lost");
}

#[test]
fn a_panic_that_did_not_fit_is_kept_not_handed_back() {
    // the review's probe: a full command queue, Escape, a direct note after it, one block of
    // room. The returned (already numbered) panic used to be retried by the caller and applied
    // twice, the second time erasing the note
    let (mut engine, mut handle, mut live, ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    while handle.send(EngineCommand::SetMetronome(false)).is_ok() {}
    let sent = handle.send(EngineCommand::Panic { source: None });
    assert_eq!(sent, Ok(()), "nothing to retry: the handle keeps the panic");
    assert!(live.send_event(ch, TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 60, 0.9), 0));
    render_peak(&mut engine, 256, 1);
    // what a caller does with a refused command: send it again (here, nothing came back)
    if let Err(back) = sent {
        let _ = handle.send(back);
    }
    let mut heard = 0.0f32;
    for _ in 0..40 {
        handle.flush_panics();
        heard = heard.max(render_peak(&mut engine, 256, 1));
    }
    assert!(heard > 0.01, "the note sent after the panic was erased");
    // a source's panic is kept the same way
    while handle.send(EngineCommand::SetMetronome(false)).is_ok() {}
    assert_eq!(handle.send(EngineCommand::Panic { source: Some(EventSource::MidiDevice(0)) }), Ok(()));
}

#[test]
fn stop_moves_while_midi_cancellations_keep_the_owed_releases_full() {
    use rawdawg_audio_engine::engine::OWED_RELEASES;
    use rawdawg_types::events::EventKind;
    // the review's probe: the smallest valid stage, the owed releases filled, Stop queued, then
    // a new group of 16 cancellations every callback. The live queue refilled the list before
    // the commands were looked at, and Stop waited for as long as the MIDI traffic lasted
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let (mut engine, mut handle, mut live, ch) = live_rig_with(256, &limits);
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    assert!(engine.is_playing());
    for _ in 0..16 {
        assert!(live.send_event(ch, TimedEvent::new(0, EventSource::MidiDevice(u16::MAX), 0, EventKind::PitchBend { value: 0.0 }), 0));
    }
    let mut next = 0u16;
    let mut cancel_group = |live: &mut rawdawg_audio_engine::LiveInputSender, n: usize| {
        for _ in 0..n {
            // five groups of 16 sources in rotation: a group is no longer owed when it comes back
            assert!(live.send_cancel(EventSource::MidiDevice(next % 80)));
            next += 1;
        }
    };
    cancel_group(&mut live, OWED_RELEASES);
    render_peak(&mut engine, 256, 1);
    handle.send(EngineCommand::Stop).unwrap();
    let mut blocks = 0;
    while engine.is_playing() {
        assert!(blocks < 3, "Stop still waiting after {blocks} callbacks of MIDI cancellations");
        cancel_group(&mut live, 16);
        render_peak(&mut engine, 256, 1);
        blocks += 1;
    }
    assert_eq!(handle.status.dropped_events.get(), 0);
}

#[test]
fn stop_releases_a_sequenced_note_when_owed_midi_releases_fill_the_block() {
    use rawdawg_types::events::EventKind;
    // the review's probe: a sequenced note sounding, 16 MIDI releases owed from the previous
    // block, then Stop. The carried-over releases filled the 16-event stage, Stop dropped the
    // note's release with its entry, and the note sustained after the transport stopped
    // With `traffic`, 16 more cancellations arrive every callback after Stop: their releases
    // then fill each block's stage too, and the note's kept release must still come first
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    for (owed, traffic) in [(15u16, false), (16, false), (16, true)] {
        let (mut engine, mut handle, mut live, ch) = live_rig_notes(256, &limits, &[(0, 3840, 60)]);
        handle.send(EngineCommand::Play).unwrap();
        assert!(render_peak(&mut engine, 256, 10) > 0.01, "the sequenced note plays");
        // this block: another device fills the stage, so the cancellations' releases are owed
        for _ in 0..16 {
            assert!(live.send_event(ch, TimedEvent::new(0, EventSource::MidiDevice(u16::MAX), 0, EventKind::PitchBend { value: 0.0 }), 0));
        }
        for d in 0..owed {
            assert!(live.send_cancel(EventSource::MidiDevice(d)));
        }
        render_peak(&mut engine, 256, 1);
        // next block: the owed releases come first and fill its stage; Stop is handled after
        handle.send(EngineCommand::Stop).unwrap();
        let mut next = 0u16;
        let mut heard = 0.0f32;
        for k in 0..405 {
            if traffic {
                for _ in 0..16 {
                    // five groups of 16 sources in rotation: a group is no longer owed when it comes back
                    assert!(live.send_cancel(EventSource::MidiDevice(100 + next % 80)));
                    next += 1;
                }
            }
            let peak = render_peak(&mut engine, 256, 1);
            if k == 0 {
                assert!(!engine.is_playing());
            }
            if k >= 401 {
                heard = heard.max(peak);
            }
        }
        assert!(heard < 1e-4, "{owed} owed releases, traffic {traffic}: the sequenced note sustained after Stop (peak {heard})");
        assert_eq!(handle.status.dropped_events.get(), 0, "{owed} owed releases: nothing dropped");
    }
}

#[test]
fn a_live_event_after_a_song_loop_wrap_inside_a_block_is_recorded_after_the_loop_start() {
    use rawdawg_audio_engine::Take;
    use rawdawg_types::events::EventKind;
    // the review's probe: a Song loop from bar 1 beat 3 (tick 1920, frame 48 000) to bar 2
    // (tick 3840, frame 96 000), and a block that wraps it part way through. A note and a CC
    // after the wrap sound inside the loop; they used to be recorded past the loop end
    let mut p = project_with_notes(&[]);
    p.r#loop = Some(rawdawg_project::LoopRange { start_tick: Tick(1920), end_tick: Tick(3840), enabled: true });
    let ch = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let plan = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    let mut live = handle.take_live_input().expect("one live input");
    handle.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    // 25 frames per tick: block 1 plays frames 95 625..95 881; block 2 plays 95 881..96 000,
    // wraps at its offset 119 and plays 48 000..48 137
    handle.send(EngineCommand::SeekTick(3825)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    assert_eq!(engine.position_frame(), 95_881);
    let src = EventSource::MidiDevice(0);
    // a pitch bend before the wrap in the same block, then the note and the CC after it
    assert!(live.send_event(ch, TimedEvent::new(0, src, 0, EventKind::PitchBend { value: 0.25 }), 256 + 50));
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 256 + 200));
    assert!(live.send_event(ch, TimedEvent::new(0, src, 0, EventKind::Control { cc: 74, value: 0.5 }), 256 + 210));
    render_peak(&mut engine, 256, 1);
    assert_eq!(engine.position_frame(), 48_137, "the block wrapped the loop");
    assert!(live.send_event(ch, TimedEvent::note_off(0, src, 0, 1, 60), 256 * 4 + 10));
    render_peak(&mut engine, 256, 3);
    let recorded: Vec<_> = std::iter::from_fn(|| handle.poll_recorded()).collect();
    let at = |kind: fn(&EventKind) -> bool| recorded.iter().find(|r| kind(&r.event.kind)).map(|r| (r.frame, r.clock)).expect("recorded");
    // offset 50 is before the wrap: on the first span
    assert_eq!(at(|k| matches!(k, EventKind::PitchBend { .. })), (95_931, 306));
    // offset 200 is 81 frames after the wrap; the clock counts every frame played (block 1's 256)
    assert_eq!(at(|k| matches!(k, EventKind::NoteOn { .. })), (48_081, 456));
    assert_eq!(at(|k| matches!(k, EventKind::Control { .. })), (48_091, 466));
    // block 5 plays from 48 649
    assert_eq!(at(|k| matches!(k, EventKind::NoteOff { .. })), (48_659, 1034));
    // a Song take places them inside the loop, where they replay
    let tempo = p.tempo_map().unwrap();
    let mut take = Take::new(rawdawg_types::PatternId::new(), ch, i64::MAX / 4, 0, false, tempo, SampleRate(48_000), 0.0);
    for r in recorded {
        take.push(r);
    }
    assert_eq!(take.notes.len(), 1);
    assert_eq!(take.notes[0].tick.0, 48_081 / 25);
    assert_eq!(take.notes[0].duration_ticks.0, (48_081 + 578) / 25 - 48_081 / 25);
    let ticks: Vec<i64> = take.controllers.iter().map(|c| c.tick.0).collect();
    assert_eq!(ticks, [95_931 / 25, 48_091 / 25]);
    assert!(ticks.iter().chain([&take.notes[0].tick.0]).all(|t| (1920..3840).contains(t)), "everything sits inside the loop: {ticks:?}");
}

#[test]
fn a_block_that_wraps_a_short_loop_more_often_than_its_span_table_holds_records_every_event_inside_the_loop() {
    use rawdawg_types::events::EventKind;
    // the review's probe: a one-tick Song loop (25 frames at 120 BPM and 48 kHz) wraps ten
    // times in a 256-frame block; the span table keeps eight. An event on a dropped span was
    // recorded from the last span kept, at or past the loop end
    let mut p = project_with_notes(&[]);
    p.r#loop = Some(rawdawg_project::LoopRange { start_tick: Tick(1920), end_tick: Tick(1921), enabled: true });
    let ch = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let plan = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    let mut live = handle.take_live_input().expect("one live input");
    handle.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::SeekTick(1920)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    // block 1: 48 000 → 48 025 ten times, then 48 000 → 48 006
    assert_eq!(engine.position_frame(), 48_006);
    // block 2: 19 frames to the loop end, then passes from offsets 19, 44, … 169 (the eight
    // spans kept), 194 (the first dropped), 219 and 244
    let src = EventSource::MidiDevice(0);
    let sent = [(10, 48_016), (194, 48_000), (200, 48_006), (255, 48_011)];
    for (i, (offset, _)) in sent.iter().enumerate() {
        let ev = TimedEvent::new(0, src, 0, EventKind::Control { cc: 1 + i as u8, value: 0.5 });
        assert!(live.send_event(ch, ev, 256 + offset));
    }
    render_peak(&mut engine, 256, 1);
    let recorded: Vec<_> = std::iter::from_fn(|| handle.poll_recorded()).collect();
    let frames: Vec<(u64, i64)> = recorded.iter().map(|r| (r.clock as u64 - 256, r.frame)).collect();
    assert_eq!(frames, sent.map(|(o, f)| (o, f)), "each event on the pass of the loop it played in");
    assert!(recorded.iter().all(|r| (48_000..48_025).contains(&r.frame)), "inside the loop: {frames:?}");
}

#[test]
fn the_engine_ends_each_recording_on_its_record_queue_after_every_event_it_recorded() {
    use rawdawg_audio_engine::Recorded;
    use rawdawg_types::events::EventKind;
    let src = EventSource::MidiDevice(0);
    let cc = |n: u8| TimedEvent::new(0, src, 0, EventKind::Control { cc: n, value: 0.5 });
    let drain = |handle: &mut rawdawg_audio_engine::EngineHandle| std::iter::from_fn(|| handle.poll_record()).collect::<Vec<_>>();
    let ends = |rec: &[Recorded]| rec.iter().filter_map(|r| if let Recorded::End { clock } = r { Some(*clock) } else { None }).collect::<Vec<_>>();
    let starts = |rec: &[Recorded]| rec.iter().filter_map(|r| if let Recorded::Start { clock, .. } = r { Some(*clock) } else { None }).collect::<Vec<_>>();
    // a recording starts with the first block recorded; Rec off, Pause and Stop each end it at
    // the clock of the last block recorded
    let (mut engine, mut handle, mut live, ch) = live_rig(256);
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    assert!(live.send_event(ch, cc(1), 256 + 10));
    render_peak(&mut engine, 256, 1);
    handle.send(EngineCommand::SetRecording(false)).unwrap();
    render_peak(&mut engine, 256, 1);
    let rec = drain(&mut handle);
    assert!(
        matches!(rec.as_slice(), [Recorded::Start { frame: 0, clock: 0, mode: TransportMode::Pattern, revision: 1, latency: 0 }, Recorded::Event(e), Recorded::End { clock: 512 }] if e.clock == 266),
        "{rec:?}"
    );
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    render_peak(&mut engine, 256, 1);
    handle.send(EngineCommand::Pause).unwrap();
    render_peak(&mut engine, 256, 1);
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    handle.send(EngineCommand::Stop).unwrap();
    render_peak(&mut engine, 256, 1);
    let rec = drain(&mut handle);
    assert_eq!(starts(&rec), [768, 1024], "Rec on again, then Play after the Pause");
    assert_eq!(ends(&rec), [1024, 1280], "Pause after the block from 768, Stop after the one from 1024");
    // Rec off while nothing records ends nothing
    handle.send(EngineCommand::SetRecording(false)).unwrap();
    render_peak(&mut engine, 256, 1);
    assert!(drain(&mut handle).is_empty());

    // a full record queue: the end waits for room, and nothing recorded after it overtakes it
    // (48 slots: the live queue keeps 32 for cancellations)
    let limits = EngineLimits { max_control_messages_per_queue: 48, ..EngineLimits::DEFAULT };
    let (mut engine, mut handle, mut live, ch) = live_rig_with(256, &limits);
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    for block in 1..6u64 {
        for i in 0..10u64 {
            assert!(live.send_event(ch, cc(i as u8), block * 256 + i), "block {block} event {i}");
        }
        render_peak(&mut engine, 256, 1);
    }
    assert_eq!(handle.status.record_overflows.get(), 3, "the start and 47 of 50 fit");
    // Rec off and on again in one block, with a CC in it: the end has no room yet
    handle.send(EngineCommand::SetRecording(false)).unwrap();
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    assert!(live.send_event(ch, cc(50), 6 * 256 + 5));
    render_peak(&mut engine, 256, 1);
    let full = drain(&mut handle);
    assert_eq!(full.len(), 48);
    assert!(ends(&full).is_empty(), "no room for the end yet");
    assert!(live.send_event(ch, cc(60), 7 * 256 + 5));
    render_peak(&mut engine, 256, 1);
    let rec = drain(&mut handle);
    assert!(
        matches!(rec.as_slice(), [Recorded::End { clock: 1536 }, Recorded::Start { clock: 1792, .. }, Recorded::Event(e)] if e.clock == 7 * 256 + 5),
        "the end first, at the clock of Rec off, then the next recording: {rec:?}"
    );
    assert_eq!(handle.status.record_overflows.get(), 4, "the CC played while the end waited is counted");
}

#[test]
fn a_block_records_by_the_state_its_commands_leave_also_for_live_input_staged_before_them() {
    use rawdawg_audio_engine::Recorded;
    // the review's probe: playing with Rec off, then Rec on and a direct MIDI note due at
    // offset 50 of the same block. The live queue is read before the commands: the note was
    // staged while the engine still had Rec off, played, and never recorded
    let src = EventSource::MidiDevice(0);
    let (mut engine, mut handle, mut live, ch) = live_rig(256);
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 256 + 50));
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    assert!(render_peak(&mut engine, 256, 1) > 0.0, "the note plays in that block");
    let rec: Vec<_> = std::iter::from_fn(|| handle.poll_record()).collect();
    assert!(
        matches!(rec.as_slice(), [Recorded::Start { frame: 256, clock: 256, mode: TransportMode::Pattern, revision: 1, latency: 0 }, Recorded::Event(e)] if e.clock == 256 + 50 && matches!(e.event.kind, rawdawg_types::events::EventKind::NoteOn { .. })),
        "{rec:?}"
    );
    // and the other way: Rec off in the block of a note staged while recording: the block is
    // not recorded (the recording ended at its start), so the note is not either
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 2, 62, 0.9), 512 + 50));
    handle.send(EngineCommand::SetRecording(false)).unwrap();
    render_peak(&mut engine, 256, 1);
    let rec: Vec<_> = std::iter::from_fn(|| handle.poll_record()).collect();
    assert_eq!(rec, [Recorded::End { clock: 512 }]);
    assert_eq!(handle.status.record_overflows.get(), 0);
}

#[test]
fn applied_commands_are_published_after_what_their_block_recorded() {
    use rawdawg_audio_engine::Recorded;
    use rawdawg_types::events::EventKind;
    use std::sync::atomic::Ordering::Relaxed;
    // the app holds a recording session until the engine reports it applied the Rec switches
    // and transport commands sent (review 6145160539): that count goes out with the block's
    // transport state, after the block's recording is on the record queue, so a reader that
    // sees it and then drains the queue has the start of a recording the block began
    let src = EventSource::MidiDevice(0);
    let (mut engine, mut handle, mut live, ch) = live_rig(256);
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    assert!(live.send_event(ch, TimedEvent::new(0, src, 0, EventKind::Control { cc: 1, value: 0.5 }), 10));
    assert_eq!((handle.commands_sent(), handle.applied()), (2, 0), "nothing applied before a block");
    render_peak(&mut engine, 256, 1);
    assert_eq!(handle.applied(), handle.commands_sent(), "the block applied both");
    assert!(handle.status.playing.load(Relaxed), "with the transport it left");
    let rec: Vec<_> = std::iter::from_fn(|| handle.poll_record()).collect();
    assert!(matches!(rec.as_slice(), [Recorded::Start { .. }, Recorded::Event(_)]), "{rec:?}");
    // a command the next block takes is counted with that block
    handle.send(EngineCommand::SetRecording(false)).unwrap();
    assert_eq!(handle.applied() + 1, handle.commands_sent());
    render_peak(&mut engine, 256, 1);
    assert_eq!(handle.applied(), 3);
    assert!(matches!(std::iter::from_fn(|| handle.poll_record()).collect::<Vec<_>>().as_slice(), [Recorded::End { clock: 256 }]));
    // and the plan revision in use goes out after the starts recorded with earlier plans
    assert_eq!(handle.plan_in_use(), 1);
}

#[test]
fn stop_or_pause_during_a_count_in_cancels_it() {
    use rawdawg_audio_engine::Recorded;
    use std::sync::atomic::Ordering::Relaxed;
    // review 6145421552: Stop during a count-in left it counting; at its end the transport
    // started playing, and recording, though the user had stopped it
    for stop in [EngineCommand::Stop, EngineCommand::Pause] {
        let (mut engine, mut handle, _live, _ch) = live_rig(256);
        handle.send(EngineCommand::SetRecording(true)).unwrap();
        handle.send(EngineCommand::PlayWithCountIn { beats: 4 }).unwrap();
        render_peak(&mut engine, 256, 10);
        assert!(handle.status.count_in_frames.load(Relaxed) > 0, "counting in");
        handle.send(stop.clone()).unwrap();
        render_peak(&mut engine, 256, 1);
        assert_eq!(handle.status.count_in_frames.load(Relaxed), 0, "{stop:?} ends the count-in");
        // past where the four beats would have ended (375 blocks)
        let after = render_peak(&mut engine, 256, 400);
        assert!(!handle.status.playing.load(Relaxed), "{stop:?}: nothing starts playing");
        assert_eq!(after, 0.0, "{stop:?}: no click after it");
        assert!(std::iter::from_fn(|| handle.poll_record()).all(|r| !matches!(r, Recorded::Start { .. })), "{stop:?}: nothing recorded");
        // and Play with a count-in starts a new one
        handle.send(EngineCommand::PlayWithCountIn { beats: 1 }).unwrap();
        render_peak(&mut engine, 256, 1);
        assert!(handle.status.count_in_frames.load(Relaxed) > 0);
    }
}

#[test]
fn transport_commands_taken_in_one_block_move_the_playhead_in_their_order() {
    use rawdawg_project::TempoPoint;
    use rawdawg_types::units::UsPerQuarter;
    use std::sync::atomic::Ordering::Relaxed;
    // review 6145920113: a seek waited for the end of the block's commands while Stop moved the
    // playhead at once, so Seek then Stop in one block ended at the seek, and a count-in after a
    // seek was timed at the old position
    let at = |first: EngineCommand, second: EngineCommand| {
        let (mut engine, mut handle, _live, _ch) = live_rig(256);
        handle.send(EngineCommand::Play).unwrap();
        render_peak(&mut engine, 256, 4);
        handle.send(first).unwrap();
        handle.send(second).unwrap();
        render_peak(&mut engine, 256, 1);
        (handle.status.playing.load(Relaxed), handle.status.position_tick.load(Relaxed))
    };
    assert_eq!(at(EngineCommand::SeekTick(960), EngineCommand::Stop), (false, 0), "Stop last: back at the start");
    assert_eq!(at(EngineCommand::Stop, EngineCommand::SeekTick(960)), (false, 960), "the seek last: where it was clicked");
    // Song mode, 120 BPM in bar 1, 60 BPM from bar 2: a one-beat count-in after a seek to bar 2
    // lasts a beat at 60 BPM (48 000 frames), not at 120 (24 000)
    let mut p = Project::new_default("t", serde_json::json!({}));
    p.tempo.push(TempoPoint { tick: Tick(3840), us_per_quarter: UsPerQuarter(1_000_000) });
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    handle.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
    handle.send(EngineCommand::SeekTick(3840)).unwrap();
    handle.send(EngineCommand::PlayWithCountIn { beats: 1 }).unwrap();
    render_peak(&mut engine, 256, 1);
    assert_eq!(handle.status.count_in_frames.load(Relaxed), 48_000 - 256, "timed at the seek's tempo");
    assert_eq!(engine.position_frame(), 96_000, "and counting in from bar 2");
    // a seek back still ends the notes the transport was playing (their note-offs are far
    // ahead of the new position, and they start again where they are scheduled)
    let p = project_with_notes(&[(1000, 1000, 69)]);
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    handle.send(EngineCommand::Play).unwrap();
    // into the note: tick 1 000 is frame 25 000, block 98
    render_peak(&mut engine, 256, 110);
    assert_eq!(handle.status.active_voices.load(Relaxed), 1, "the note sounds");
    handle.send(EngineCommand::SeekTick(0)).unwrap();
    // 60 blocks: the synth's release is over (about 35 blocks after a Stop), the note's next
    // start (tick 1 000, about 98 blocks) not yet reached
    render_peak(&mut engine, 256, 60);
    assert!(handle.status.position_tick.load(Relaxed) < 1000);
    assert_eq!(handle.status.active_voices.load(Relaxed), 0, "released by the seek");
}

#[test]
fn pattern_mode_converts_ticks_and_frames_with_the_tempo_its_schedule_plays() {
    use rawdawg_project::TempoPoint;
    use rawdawg_types::units::UsPerQuarter;
    use std::sync::atomic::Ordering::Relaxed;
    // review 6146045732: Pattern mode plays (and a Pattern take is read) at the tempo at tick 0,
    // but a seek, the playhead and a count-in used the song's tempo map. 120 BPM from tick 0,
    // 60 BPM from tick 960, a seek to tick 1 920 in Pattern mode: frame 72 000 by the song's
    // map, skipping the pattern's note at tick 1 920 (frame 48 000 at 120 BPM)
    let mut p = project_with_notes(&[(1920, 480, 69)]);
    p.tempo.push(TempoPoint { tick: Tick(960), us_per_quarter: UsPerQuarter(1_000_000) });
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    handle.send(EngineCommand::SeekTick(1920)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    assert_eq!(engine.position_frame(), 48_000 + 256, "the seek at 120 BPM");
    assert_eq!(handle.status.position_tick.load(Relaxed), 1920 + 10, "the playhead reported at 120 BPM");
    assert_eq!(handle.status.active_voices.load(Relaxed), 1, "the note at the seek plays");
    // a count-in there is timed at 120 BPM too
    handle.send(EngineCommand::Stop).unwrap();
    handle.send(EngineCommand::SeekTick(1920)).unwrap();
    handle.send(EngineCommand::PlayWithCountIn { beats: 1 }).unwrap();
    render_peak(&mut engine, 256, 1);
    assert_eq!(handle.status.count_in_frames.load(Relaxed), 24_000 - 256);
    // switching to Song keeps the playhead's tick (each mode its own map): tick 1 920 is
    // frame 72 000 there
    handle.send(EngineCommand::Stop).unwrap();
    handle.send(EngineCommand::SeekTick(1920)).unwrap();
    handle.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
    render_peak(&mut engine, 256, 1);
    assert_eq!((engine.position_frame(), handle.status.position_tick.load(Relaxed)), (72_000, 1920));
    // the offline renderer starts a Pattern render at the same frame: the note at tick 1 920
    // sounds at the start of a render from there
    let opts = OfflineOptions { start_tick: Tick(1920), end_tick: Some(Tick(2400)), tail_seconds: 0.0, ..Default::default() };
    let (l, _r, _stats) = render_project(&p, &opts).unwrap();
    assert_eq!(l.len(), 12_000, "480 ticks at 120 BPM");
    assert!(peak(&l[..6_000]) > 0.1, "the note plays from the start");
}

/// An engine on `p` and how to give it another tempo (the whole song's, BPM) as an edit does.
struct TempoRig {
    project: Project,
    revision: u64,
    engine: Engine,
    handle: rawdawg_audio_engine::engine::EngineHandle,
}

impl TempoRig {
    fn new(project: Project, mode: TransportMode) -> Self {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &EngineLimits::DEFAULT);
        engine.install_plan(compile(&project, 1, 256, &EngineLimits::DEFAULT, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        handle.send(EngineCommand::SetMode(mode)).unwrap();
        Self { project, revision: 1, engine, handle }
    }

    fn plan_at(&mut self, bpm: f64) -> rawdawg_audio_engine::plan::Plan {
        self.project.tempo[0].us_per_quarter = rawdawg_types::units::UsPerQuarter::from_bpm(bpm).unwrap();
        self.revision += 1;
        compile(&self.project, self.revision, 256, &EngineLimits::DEFAULT, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan
    }

    fn set_tempo(&mut self, bpm: f64) {
        let plan = self.plan_at(bpm);
        assert!(self.handle.publish_plan(plan).is_ok());
    }

    fn render(&mut self, blocks: usize) -> f32 {
        let heard = render_peak(&mut self.engine, 256, blocks);
        self.handle.collect_retired();
        heard
    }

    fn tick(&self) -> i64 {
        self.handle.status.position_tick.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Issue #148: a tempo change leaves the playhead on its bar and beat. It kept its frame: bar 17
/// at 120 BPM was bar 19 at 140.
#[test]
fn a_tempo_change_leaves_a_stopped_playhead_where_it_is_in_the_music() {
    for mode in [TransportMode::Song, TransportMode::Pattern] {
        let mut rig = TempoRig::new(project_with_notes(&[]), mode);
        rig.handle.send(EngineCommand::SeekTick(16 * 3840)).unwrap();
        rig.render(1);
        assert_eq!((rig.tick(), rig.engine.position_frame()), (16 * 3840, 1_536_000));
        // as the BPM box is dragged: a plan for every step of it, up and down again
        for step in (0..=50).chain((0..50).rev()) {
            rig.set_tempo(120.0 + f64::from(step) * 0.4);
            let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
            let (_, allocs) = measure_rt(|| rig.engine.render_block(&mut l, &mut r));
            assert_eq!(allocs, 0, "the swap allocates");
            rig.handle.collect_retired();
            assert_eq!(rig.tick(), 16 * 3840, "{mode:?}, {step} steps");
        }
        assert_eq!(rig.engine.position_frame(), 1_536_000, "{mode:?}: back where it was");
        // the other way a plan gets in
        let plan = rig.plan_at(60.0);
        rig.engine.install_plan(plan);
        rig.render(1);
        assert_eq!((rig.tick(), rig.engine.position_frame()), (16 * 3840, 3_072_000), "{mode:?}");
    }
}

/// Issue #148, the other way a plan gets in: one installed while a block was prepared and not yet
/// rendered (an offline render waiting for a streamed clip) moves the playhead at the next block.
#[test]
fn a_tempo_change_deferred_to_the_next_block_keeps_the_playheads_place() {
    let mut rig = TempoRig::new(project_with_notes(&[]), TransportMode::Song);
    rig.handle.send(EngineCommand::SeekTick(3840)).unwrap();
    assert!(rig.engine.streams_ready(256));
    let plan = rig.plan_at(60.0);
    rig.engine.install_plan(plan);
    rig.render(1);
    assert_eq!(rig.engine.position_frame(), 96_000, "the prepared block is the old plan's");
    rig.render(1);
    assert_eq!((rig.tick(), rig.engine.position_frame()), (3840, 192_000));
}

/// Issue #148: each mode keeps its place by its own tempo. A later tempo change of the song moves
/// nothing in Pattern mode, which plays at the song's first tempo.
#[test]
fn a_later_tempo_change_of_the_song_moves_only_the_song_playheads_frame() {
    // 60 BPM from bar 2, then 120: the seek is to bar 3
    for (mode, before, after) in [(TransportMode::Pattern, 192_000, 192_000), (TransportMode::Song, 288_000, 192_000)] {
        let mut p = project_with_notes(&[]);
        p.tempo.push(rawdawg_project::TempoPoint { tick: Tick(3840), us_per_quarter: rawdawg_types::units::UsPerQuarter(1_000_000) });
        let mut rig = TempoRig::new(p, mode);
        rig.handle.send(EngineCommand::SeekTick(7680)).unwrap();
        rig.render(1);
        assert_eq!((rig.tick(), rig.engine.position_frame()), (7680, before), "{mode:?}");
        rig.project.tempo[1].us_per_quarter = rawdawg_types::units::UsPerQuarter(500_000);
        rig.set_tempo(120.0);
        rig.render(1);
        assert_eq!((rig.tick(), rig.engine.position_frame()), (7680, after), "{mode:?}");
    }
}

/// Issue #148 (ADR 0010, issue #52): a take reads its frames with the tempo it started at, so the
/// playhead keeps its frame while one records, and its bar and beat again once it has ended.
#[test]
fn a_take_in_progress_keeps_its_frames_through_a_tempo_change() {
    let mut rig = TempoRig::new(project_with_notes(&[]), TransportMode::Song);
    rig.handle.send(EngineCommand::SetRecording(true)).unwrap();
    // armed and stopped, nothing records yet: the playhead keeps its place
    rig.handle.send(EngineCommand::SeekTick(1920)).unwrap();
    rig.render(1);
    rig.set_tempo(60.0);
    rig.render(1);
    assert_eq!((rig.tick(), rig.engine.position_frame()), (1920, 96_000));
    rig.handle.send(EngineCommand::Play).unwrap();
    rig.render(4);
    rig.set_tempo(120.0);
    rig.render(4);
    assert_eq!(rig.engine.position_frame(), 96_000 + 8 * 256, "the take's frames go on");
    rig.handle.send(EngineCommand::Pause).unwrap();
    rig.render(1);
    let tick = rig.tick();
    rig.set_tempo(60.0);
    rig.render(1);
    assert_eq!(rig.tick(), tick, "the take has ended");
}

/// A processor that keeps the transport it was last given (tests of what hosted plugins see).
struct TransportSpy(std::sync::Arc<std::sync::Mutex<Option<rawdawg_dsp::processor::TransportView<'static>>>>);

impl rawdawg_dsp::processor::Processor for TransportSpy {
    fn type_id(&self) -> &'static str {
        "test.transport_spy"
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn descriptors(&self) -> &'static [rawdawg_types::params::ParamDescriptor] {
        &[]
    }
    fn prepare(&mut self, _spec: &rawdawg_dsp::processor::PrepareSpec) -> Result<(), rawdawg_dsp::processor::PrepareError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut rawdawg_dsp::processor::ProcessContext<'_>) {
        *self.0.lock().unwrap() = Some(rawdawg_dsp::processor::TransportView { segments: &[], ..*ctx.transport });
    }
    fn reset(&mut self) {}
    fn param(&self, _id: rawdawg_types::ParamId) -> Option<f32> {
        None
    }
    fn set_param(&mut self, _id: rawdawg_types::ParamId, _normalized: f32) -> bool {
        false
    }
    fn save_state(&self) -> Vec<u8> {
        Vec::new()
    }
    fn load_state(&mut self, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn processors_are_told_the_position_and_tempo_of_the_block_start_on_the_modes_tempo_map() {
    use rawdawg_project::TempoPoint;
    use rawdawg_types::units::UsPerQuarter;
    // review 6146045732 → 6146212520: hosted plugins were given the quarter-note position as
    // seconds times the tempo last published for the UI (refreshed on plan and mode changes
    // only), one tempo for the whole timeline. 120 BPM to tick 960, 60 BPM after it
    let mut p = Project::new_default("t", serde_json::json!({}));
    p.tempo.push(TempoPoint { tick: Tick(960), us_per_quarter: UsPerQuarter(1_000_000) });
    let limits = EngineLimits::DEFAULT;
    let rig = |p: &Project, max: usize| {
        let (mut engine, handle) = Engine::new(SampleRate(48_000), max, &limits);
        engine.install_plan(compile(p, 1, max, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        engine.plan_mut().channels[0].processor = Box::new(TransportSpy(seen.clone()));
        (engine, handle, seen)
    };
    let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
    // a seek to tick 1 920 in Pattern, then Song: the block starts at frame 72 000, quarter 2,
    // 60 BPM (not 1.5 s × 60 BPM = 1.5 quarters)
    let (mut engine, mut handle, seen) = rig(&p, 256);
    handle.send(EngineCommand::SeekTick(1920)).unwrap();
    handle.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    let t = seen.lock().unwrap().expect("processed");
    assert_eq!(t.block_start_frame, 72_000);
    assert!(close(t.position_quarters, 2.0) && close(t.tempo_bpm, 60.0), "{t:?}");
    // Song playback across the tempo step: block 99 starts at frame 25 344, tick 986.88
    let (mut engine, mut handle, seen) = rig(&p, 256);
    handle.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 100);
    let t = seen.lock().unwrap().expect("processed");
    assert_eq!(t.block_start_frame, 99 * 256);
    assert!(close(t.position_quarters, (960.0 + (99.0 * 256.0 - 24_000.0) / 50.0) / 960.0) && close(t.tempo_bpm, 60.0), "{t:?}");
    // Pattern mode (one bar at 120 BPM, 96 000 frames) in 333-frame blocks: block 288 starts at
    // 95 904 and wraps inside; it is told where it started, not where it ended minus its length
    let (mut engine, mut handle, seen) = rig(&p, 512);
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 333, 289);
    let t = seen.lock().unwrap().expect("processed");
    assert_eq!(t.block_start_frame, 95_904);
    assert!(close(t.position_quarters, 95_904.0 / 24_000.0) && close(t.tempo_bpm, 120.0), "{t:?}");
}

#[test]
fn the_metronome_clicks_on_both_sides_of_a_loop_wrap_inside_a_block() {
    // review 6146376622: the metronome looked for beats between the block's end and its length
    // before it, which after a wrap inside the block is the wrong stretch of the song. A pattern
    // of 964 ticks at 120 BPM loops at frame 24 100; a block from frame 23 950 crosses the beat
    // at 24 000 (offset 50), wraps at offset 150, and starts the next pass on its downbeat
    let limits = EngineLimits::DEFAULT;
    let mut p = Project::new_default("t", serde_json::json!({}));
    p.patterns[0].length_ticks = Tick(964);
    let block = |seek: i64| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        handle.send(EngineCommand::SetMetronome(true)).unwrap();
        handle.send(EngineCommand::SeekTick(seek)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        engine.render_block(&mut l, &mut r);
        l
    };
    // a click as it starts on a downbeat, for comparison: the pattern's first block. The output
    // comes later by the master limiter's look-ahead: a click starts with a zero sample, so the
    // first one heard is one after the delay
    let downbeat = block(0);
    let delay = downbeat.iter().position(|v| *v != 0.0).expect("a click") - 1;
    // tick 958 is frame 23 950
    let l = block(958);
    assert_eq!(peak(&l[..50 + delay]), 0.0, "nothing before the beat");
    assert!(peak(&l[50 + delay..150 + delay]) > 0.1, "the beat at frame 24 000, before the wrap");
    let after = &l[150 + delay..];
    let fresh = &downbeat[delay..delay + after.len()];
    assert!(after.iter().zip(fresh).all(|(a, b)| (a - b).abs() < 1e-6), "a new downbeat click where the loop starts again: {after:?}");
}

#[test]
fn the_metronome_clicks_on_the_rulers_beats_after_a_meter_change() {
    use rawdawg_project::MeterPoint;
    // review 6146515641: a bar of 7/8 then 4/4 from tick 3 360. The metronome rounded to
    // multiples of the beat from tick 0: nothing at the 4/4 downbeat (3 360), a click at 3 840
    // instead, and every 4/4 beat half a quarter off the ruler. 120 BPM: 25 frames a tick
    let limits = EngineLimits::DEFAULT;
    let render = |p: &Project, seek: i64, frames: usize| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        handle.send(EngineCommand::SetMetronome(true)).unwrap();
        handle.send(EngineCommand::SeekTick(seek)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        let mut out = Vec::with_capacity(frames);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        while out.len() < frames {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            out.extend_from_slice(&l);
        }
        out
    };
    let mut plain = Project::new_default("t", serde_json::json!({}));
    plain.patterns[0].length_ticks = Tick(3840 * 4);
    // a downbeat click and a beat click as they start, on a plain 4/4 grid; the output comes
    // later by the limiter's look-ahead (a click starts with a zero sample)
    let bar = render(&plain, 0, 256);
    let delay = bar.iter().position(|v| *v != 0.0).expect("a click") - 1;
    let beat = render(&plain, 960, 256);
    let same = |a: &[f32], b: &[f32]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-6);
    let mut p = plain.clone();
    p.meter = vec![MeterPoint { tick: Tick(0), numerator: 7, denominator: 8 }, MeterPoint { tick: Tick(3360), numerator: 4, denominator: 4 }];
    // from the 4/4 downbeat: a bar click at once, nothing at 3 840 (12 000 frames on), a beat
    // click at 4 320 (24 000 frames on)
    let out = render(&p, 3360, 24_000 + delay + 256);
    assert!(same(&out[delay..delay + 200], &bar[delay..delay + 200]), "the downbeat clicks where the new bar starts");
    assert!(peak(&out[delay + 11_900..delay + 23_900]) < 0.01, "no click off the ruler's grid");
    assert!(same(&out[delay + 24_000..delay + 24_200], &beat[delay..delay + 200]), "the second beat of the 4/4 bar");

    // one block across the change, its beats stepped through each meter: 400 BPM (7.5 frames a
    // tick), a bar of 3/32 (beats of 120 ticks, 900 frames) then 4/4 from tick 360. In an
    // 8 192-frame block: beats at frames 0, 900, 1 800, the 4/4 downbeat at 2 700, and the next
    // beat only at 2 700 + 7 200; stepping by the 3/32 beat clicked again at 3 600
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 8192, &limits);
    let fast = |mut p: Project| {
        p.tempo[0].us_per_quarter = rawdawg_types::units::UsPerQuarter(150_000);
        p
    };
    let block = |engine: &mut Engine, handle: &mut rawdawg_audio_engine::EngineHandle, p: &Project| {
        engine.install_plan(compile(p, 1, 8192, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        handle.send(EngineCommand::SetMetronome(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        let (mut l, mut r) = (vec![0.0f32; 8192], vec![0.0f32; 8192]);
        engine.render_block(&mut l, &mut r);
        l
    };
    let fast_bar = block(&mut engine, &mut handle, &fast(plain.clone()));
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 8192, &limits);
    let mut q = fast(plain.clone());
    q.meter = vec![MeterPoint { tick: Tick(0), numerator: 3, denominator: 32 }, MeterPoint { tick: Tick(360), numerator: 4, denominator: 4 }];
    let out = block(&mut engine, &mut handle, &q);
    for at in [0, 900, 1800] {
        assert!(peak(&out[delay + at..delay + at + 100]) > 0.1, "a 3/32 beat at frame {at}");
    }
    assert!(same(&out[delay + 2700..delay + 2700 + 1800], &fast_bar[delay..delay + 1800]), "the 4/4 downbeat, and no click a 3/32 beat after it");
}

#[test]
fn the_metronome_clicks_every_beat_of_the_largest_block() {
    use rawdawg_project::MeterPoint;
    // review 6146623830: the metronome collected at most eight clicks a block and dropped the
    // rest. 400 BPM (7.5 frames a tick) in 3/32 (beats of 120 ticks, 900 frames): an
    // 8 192-frame block holds ten beats, at offsets 0 … 8 100; the ninth and tenth were silent.
    // One such block must sound as the same timeline played in 256-frame blocks
    let limits = EngineLimits::DEFAULT;
    let mut p = Project::new_default("t", serde_json::json!({}));
    p.patterns[0].length_ticks = Tick(3840 * 4);
    p.tempo[0].us_per_quarter = rawdawg_types::units::UsPerQuarter(150_000);
    p.meter = vec![MeterPoint { tick: Tick(0), numerator: 3, denominator: 32 }];
    let render = |block: usize| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 8192, &limits);
        engine.install_plan(compile(&p, 1, 8192, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        handle.send(EngineCommand::SetMetronome(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        let mut out = Vec::with_capacity(8192);
        let (mut l, mut r) = (vec![0.0f32; block], vec![0.0f32; block]);
        while out.len() < 8192 {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            out.extend_from_slice(&l);
        }
        out
    };
    let large = render(8192);
    let small = render(256);
    assert_eq!(large.len(), small.len());
    let delay = small.iter().position(|v| *v != 0.0).expect("a click") - 1;
    // the ninth beat sounds in the small blocks: a new click at offset 7 200 (louder than the
    // eighth's tail there)
    assert!(peak(&small[delay + 7200..delay + 7300]) > 0.3, "the ninth beat, in 256-frame blocks");
    let worst = large.iter().zip(&small).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert!(worst < 1e-6, "one 8 192-frame block sounds as the same timeline in 256-frame blocks (difference {worst})");
}

#[test]
fn the_metronome_starts_with_the_first_block_played_after_a_count_in() {
    // review 6146779041: the count-in ends inside its last block and turns playback on there;
    // the metronome took that block (which played nothing of the song) as played and clicked
    // tick 0 at its start, then again where playback started: two downbeats 256 frames apart.
    // 120 BPM, a one-bar count-in (96 000 frames, 375 blocks of 256), the metronome on
    let limits = EngineLimits::DEFAULT;
    let mut p = Project::new_default("t", serde_json::json!({}));
    p.patterns[0].length_ticks = Tick(3840 * 4);
    let render = |count_in: bool, frames: usize| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        handle.send(EngineCommand::SetMetronome(true)).unwrap();
        handle.send(if count_in { EngineCommand::PlayWithCountIn { beats: 4 } } else { EngineCommand::Play }).unwrap();
        let mut out = Vec::with_capacity(frames);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        while out.len() < frames {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            out.extend_from_slice(&l);
        }
        out
    };
    // the downbeat as playback starts without a count-in (the output later by the limiter's
    // look-ahead; a click starts with a zero sample)
    let downbeat = render(false, 2048);
    let delay = downbeat.iter().position(|v| *v != 0.0).expect("a click") - 1;
    let out = render(true, 96_000 + 2048);
    assert_eq!(peak(&out[delay + 95_744..delay + 96_000]), 0.0, "the count-in's last block clicks no downbeat");
    let start = &out[delay + 96_000..delay + 96_000 + 1500];
    let worst = start.iter().zip(&downbeat[delay..]).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert!(worst < 1e-6, "one downbeat, where playback starts (difference {worst})");
}

#[test]
fn count_in_clicks_sound_like_the_metronomes_at_any_buffer_size() {
    // issue #145: a count-in click ended with the audio buffer it started in
    let limits = EngineLimits::DEFAULT;
    let clicks = |bpm: f64, metronome: bool, start: EngineCommand, block: usize, frames: usize| {
        let mut p = Project::new_default("t", serde_json::json!({}));
        p.tempo[0].us_per_quarter = rawdawg_types::units::UsPerQuarter::from_bpm(bpm).unwrap();
        p.patterns[0].length_ticks = Tick(3840 * 4);
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), block, &limits);
        engine.install_plan(compile(&p, 1, block, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        handle.send(EngineCommand::SetMetronome(metronome)).unwrap();
        handle.send(start).unwrap();
        let mut out = Vec::new();
        let (mut l, mut r) = (vec![0.0f32; block], vec![0.0f32; block]);
        while out.len() < frames {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            out.extend_from_slice(&l);
        }
        // (the output is later by the master limiter's look-ahead)
        out.split_off(48)
    };
    let same = |what: &str, a: &[f32], b: &[f32]| {
        assert_eq!(a.len(), b.len());
        let worst = a.iter().zip(b).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(worst < 1e-6, "{what}: difference {worst}");
    };
    // at 120 BPM a bar of 96 000 frames, counted in or played with the metronome
    let metronome = clicks(120.0, true, EngineCommand::Play, 256, 97_000);
    let rings = |from: usize| metronome[from..from + 24_000].iter().rposition(|v| *v != 0.0).unwrap();
    assert!(rings(0) > 12_000 && rings(24_000) > 12_000, "a click rings for a quarter of a second");
    for block in [64, 256, 1024, 4096] {
        let count_in = clicks(120.0, false, EngineCommand::PlayWithCountIn { beats: 4 }, block, 97_000);
        same(&format!("buffer {block}"), &count_in[..96_000], &metronome[..96_000]);
        // at 300 BPM a beat is 9 600 frames, shorter than a click: the fourth rings on over the
        // start of playback, which is the next buffer after the count-in's 38 400 frames
        let starts = 38_400usize.next_multiple_of(block);
        let count_in = |metronome| clicks(300.0, metronome, EngineCommand::PlayWithCountIn { beats: 4 }, block, 60_000);
        same(&format!("buffer {block}, into playback"), &count_in(false)[28_800..][..24_000], &metronome[24_000..][..24_000]);
        let with_metronome = count_in(true);
        same(&format!("buffer {block}, up to the downbeat"), &with_metronome[28_800..starts], &metronome[24_000..][..starts - 28_800]);
        same(&format!("buffer {block}, the downbeat"), &with_metronome[starts..][..9_600], &metronome[..9_600]);
    }
}

#[test]
fn a_count_in_in_bars_counts_the_bars_of_the_meter_where_playback_starts() {
    use rawdawg_project::MeterPoint;
    use std::sync::atomic::Ordering::Relaxed;
    // review 6154311609: the app turned the bar preference into beats with the project's first
    // meter and the engine counted them in the meter at the playhead: one bar after a bar of
    // 7/8, at the 4/4 downbeat (tick 3 360), was seven quarters (3.5 s at 120 BPM), its first
    // click unaccented. In bars, the engine counts the bar where playback starts
    let limits = EngineLimits::DEFAULT;
    let mut plain = Project::new_default("t", serde_json::json!({}));
    plain.patterns[0].length_ticks = Tick(3840 * 4);
    let mut p = plain.clone();
    p.meter = vec![MeterPoint { tick: Tick(0), numerator: 7, denominator: 8 }, MeterPoint { tick: Tick(3360), numerator: 4, denominator: 4 }];
    let first_block = |p: &Project, seek: i64| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        handle.send(EngineCommand::SeekTick(seek)).unwrap();
        handle.send(EngineCommand::PlayWithCountInBars { bars: 1 }).unwrap();
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        engine.render_block(&mut l, &mut r);
        (handle.status.count_in_frames.load(Relaxed), l)
    };
    let (left, click) = first_block(&p, 3360);
    assert_eq!(left, 96_000 - 256, "four quarters at 120 BPM");
    let (_, accented) = first_block(&plain, 0);
    assert!(click.iter().zip(&accented).all(|(a, b)| (a - b).abs() < 1e-6), "its first click accented, as a 4/4 bar's");
    // in the 7/8 bar: seven eighths (12 000 frames each)
    let (left, _) = first_block(&p, 0);
    assert_eq!(left, 7 * 12_000 - 256);
}

#[test]
fn a_count_in_at_a_meter_change_whose_frame_rounds_down_counts_the_new_meter() {
    use rawdawg_project::MeterPoint;
    use std::sync::atomic::Ordering::Relaxed;
    // review 6154618656: 44.1 kHz, 120 BPM, a bar of 5/32 then 4/4 from tick 600 (frame
    // 13 781.25, scheduled at 13 781). A seek to 600 landed on 13 781, read back as tick 599
    // (the exact inverse, floored): the count-in took 5/32's bar, five 32nds (0.31 s)
    let limits = EngineLimits::DEFAULT;
    let mut p = Project::new_default("t", serde_json::json!({}));
    p.sample_rate_hz = SampleRate(44_100);
    p.patterns[0].length_ticks = Tick(3840 * 4);
    p.meter = vec![MeterPoint { tick: Tick(0), numerator: 5, denominator: 32 }, MeterPoint { tick: Tick(600), numerator: 4, denominator: 4 }];
    let (mut engine, mut handle) = Engine::new(SampleRate(44_100), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    handle.send(EngineCommand::SeekTick(600)).unwrap();
    handle.send(EngineCommand::PlayWithCountInBars { bars: 1 }).unwrap();
    render_peak(&mut engine, 256, 1);
    assert_eq!(engine.position_frame(), 13_781);
    assert_eq!(handle.status.position_tick.load(Relaxed), 600, "the playhead reads back as the tick sought");
    assert_eq!(handle.status.count_in_frames.load(Relaxed), 4 * 22_050 - 256, "a bar of 4/4: four quarters at 120 BPM");
}

#[test]
fn a_take_saves_a_note_played_on_a_rounded_tick_at_that_tick() {
    use rawdawg_audio_engine::{Recorded, Take};
    use rawdawg_types::events::EventKind;
    // review 6154783297: 44.1 kHz, 120 BPM, tick 600 is frame 13 781.25, scheduled at 13 781.
    // After a seek to 600, a note and a CC played on the first frame were saved at tick 599
    // (the exact inverse, floored), which replays at 13 758, 23 samples early
    let limits = EngineLimits::DEFAULT;
    let mut p = Project::new_default("t", serde_json::json!({}));
    p.sample_rate_hz = SampleRate(44_100);
    let ch = p.channels[0].id;
    let (mut engine, mut handle) = Engine::new(SampleRate(44_100), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let mut live = handle.take_live_input().expect("one live input");
    handle.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
    handle.send(EngineCommand::SeekTick(600)).unwrap();
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    let src = EventSource::MidiDevice(0);
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 0));
    assert!(live.send_event(ch, TimedEvent::new(0, src, 0, EventKind::Control { cc: 1, value: 0.5 }), 0));
    // released on tick 1 544 (frame 35 463.75, played at 35 464: a tick whose frame rounds up,
    // so the duration is told apart from one measured from tick 599)
    assert!(live.send_event(ch, TimedEvent::note_off(0, src, 0, 1, 60), 35_464 - 13_781));
    render_peak(&mut engine, 256, 100);
    let tempo = p.tempo_map().unwrap();
    // the take as the app reads it: a Song take from where its recording started
    let mut take = Take::new(rawdawg_types::PatternId::new(), ch, i64::MAX / 4, 0, false, tempo.clone(), SampleRate(44_100), 0.0);
    let mut played_at = None;
    for r in std::iter::from_fn(|| handle.poll_record()) {
        match r {
            Recorded::Start { frame, .. } => assert_eq!(frame, 13_781, "recording starts where the seek put the playhead"),
            Recorded::Event(ev) => {
                if matches!(ev.event.kind, EventKind::NoteOn { .. }) {
                    played_at = Some(ev.frame);
                }
                take.push(ev);
            }
            Recorded::End { .. } | Recorded::ArpRelease { .. } => {}
        }
    }
    take.finish(100 * 256);
    assert_eq!(played_at, Some(13_781));
    assert_eq!(take.notes.len(), 1);
    let note = &take.notes[0];
    assert_eq!((note.tick.0, note.duration_ticks.0), (600, 944), "saved on the tick played, to the tick released");
    assert_eq!(tempo.tick_to_frame(note.tick, SampleRate(44_100)), 13_781, "and replayed on the frame it was played on");
    assert_eq!(take.controllers.iter().map(|c| c.tick.0).collect::<Vec<_>>(), [600], "the CC too");
}

/// A processor that keeps the events it was given, with the project frame each played on
/// (tests of what an instrument hears).
struct EventSpy(std::sync::Arc<std::sync::Mutex<Vec<(i64, rawdawg_types::events::EventKind)>>>);

impl rawdawg_dsp::processor::Processor for EventSpy {
    fn type_id(&self) -> &'static str {
        "test.event_spy"
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn descriptors(&self) -> &'static [rawdawg_types::params::ParamDescriptor] {
        &[]
    }
    fn prepare(&mut self, _spec: &rawdawg_dsp::processor::PrepareSpec) -> Result<(), rawdawg_dsp::processor::PrepareError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut rawdawg_dsp::processor::ProcessContext<'_>) {
        use rawdawg_types::events::EventKind;
        let mut seen = self.0.lock().unwrap();
        for e in ctx.events.iter() {
            if matches!(e.kind, EventKind::NoteOn { .. } | EventKind::NoteOff { .. } | EventKind::PitchBend { .. } | EventKind::Control { .. } | EventKind::ChannelPressure { .. })
            {
                seen.push((ctx.transport.block_start_frame + i64::from(e.frame), e.kind));
            }
        }
    }
    fn reset(&mut self) {}
    fn param(&self, _id: rawdawg_types::ParamId) -> Option<f32> {
        None
    }
    fn set_param(&mut self, _id: rawdawg_types::ParamId, _normalized: f32) -> bool {
        false
    }
    fn save_state(&self) -> Vec<u8> {
        Vec::new()
    }
    fn load_state(&mut self, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn recorded_controllers_play_back_in_pattern_and_song_mode() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    use rawdawg_types::events::EventKind;
    // review 6155028980: the expression a take records (CC, pitch bend, pressure) was stored in
    // the pattern's lane but no schedule read it: a note bent while recorded replayed unbent.
    // 120 BPM, 25 frames a tick: a note over ticks 0–1 920, bent up at 960 and back at 1 800, a
    // mod wheel at 480
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[(0, 1920, 60)]);
    p.patterns[0].length_ticks = Tick(3840);
    let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    p.patterns[0].lanes[0].controllers =
        vec![ctl(480, ControllerKind::Cc { cc: 1, value: 0.25 }), ctl(960, ControllerKind::PitchBend { value: 0.5 }), ctl(1800, ControllerKind::PitchBend { value: 0.0 })];
    let play = |p: &Project, mode: TransportMode, seek: i64, blocks: usize| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(4096)));
        engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
        handle.send(EngineCommand::SetMode(mode)).unwrap();
        handle.send(EngineCommand::SeekTick(seek)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render_peak(&mut engine, 256, blocks);
        seen.lock().unwrap().clone()
    };
    let bend = |v: f32| EventKind::PitchBend { value: v };
    let short = |events: Vec<(i64, EventKind)>| -> Vec<(i64, String)> {
        events
            .into_iter()
            .map(|(f, k)| {
                (
                    f,
                    match k {
                        EventKind::NoteOn { pitch, .. } => format!("on {pitch}"),
                        EventKind::NoteOff { pitch, .. } => format!("off {pitch}"),
                        EventKind::PitchBend { value } => format!("bend {value}"),
                        EventKind::Control { cc, value } => format!("cc{cc} {value}"),
                        k => format!("{k:?}"),
                    },
                )
            })
            .collect()
    };
    // Pattern mode, from the start: each at its frame, the note between them
    let events = short(play(&p, TransportMode::Pattern, 0, 200));
    assert_eq!(
        events,
        [(0, "on 60".to_string()), (12_000, "cc1 0.25".into()), (24_000, "bend 0.5".into()), (45_000, "bend 0".into()), (48_000, "off 60".into())],
        "replayed as recorded"
    );
    // a seek between the bends: the bend and the mod wheel in force there are set at once
    let events = play(&p, TransportMode::Pattern, 1200, 10);
    let at_start: Vec<_> = events.iter().filter(|(f, _)| *f == 30_000).map(|(_, k)| *k).collect();
    assert!(at_start.contains(&bend(0.5)) && at_start.contains(&EventKind::Control { cc: 1, value: 0.25 }), "chased at the seek: {at_start:?}");
    // Song mode: the pattern as a clip at bar 2 (tick 3 840): the same, 96 000 frames later
    let mut song = p.clone();
    let track = rawdawg_types::TrackId::new();
    song.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    song.clips.push(Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(3840),
        length_ticks: Tick(3840),
        muted: false,
        content: ClipContent::Pattern { pattern_id: song.patterns[0].id, source_offset_ticks: Tick(0), looped: false },
    });
    let events = short(play(&song, TransportMode::Song, 0, 600));
    assert_eq!(
        events,
        [(96_000, "on 60".to_string()), (108_000, "cc1 0.25".into()), (120_000, "bend 0.5".into()), (141_000, "bend 0".into()), (144_000, "off 60".into())],
        "replayed inside the clip"
    );
}

#[test]
fn a_recorded_pitch_bend_sounds_the_same_whatever_the_block_size() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    // review 6155028980, found replaying it: a voice took up a bend at its next control update
    // (every 16 samples) counted from wherever the synth's render call began, and those calls
    // begin at the block's start and at each event in it, so a bend inside a block was heard
    // a few samples earlier or later depending on the block size (HL-04 failed on the demo)
    let mut p = project_with_notes(&[(0, 3000, 60)]);
    p.patterns[0].lanes[0].controllers = (0..12)
        .map(|i| ControllerEvent {
            id: rawdawg_types::ControllerEventId::new(),
            tick: Tick(97 + i * 131),
            channel: 0,
            kind: ControllerKind::PitchBend { value: -0.5 + i as f32 / 12.0 },
        })
        .collect();
    let render = |block: usize| render_project(&p, &OfflineOptions { block_frames: block, tail_seconds: 0.1, ..Default::default() }).unwrap().0;
    let reference = render(2048);
    for block in [32, 127, 256, 511] {
        let other = render(block);
        let err = reference.iter().zip(&other).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(err <= 1e-5, "{block}-frame blocks differ from 2 048-frame blocks by {err}");
    }
}

#[test]
fn restoring_recorded_controllers_reads_a_bounded_index_however_long_the_recording() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // review 6155753843: the catch-up at a seek walked back through every recorded controller
    // before the playhead until it had seen each key, so one old mod wheel behind 100 000 bends
    // cost 100 000 reads in the audio callback (and again at every loop wrap)
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(3840 * 64);
    let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    let mut controllers = vec![ctl(10, ControllerKind::Cc { cc: 1, value: 0.7 })];
    controllers.extend((0..100_000).map(|i| ctl(100 + i * 2, ControllerKind::PitchBend { value: (i % 100) as f32 / 100.0 - 0.5 })));
    p.patterns[0].lanes[0].controllers = controllers;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(4096)));
    engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
    // tick 200 001: the last bend before it is number 99 950 (tick 199 999), value -0.5 + 50/100
    handle.send(EngineCommand::SeekTick(200_001)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    let at_seek: Vec<EventKind> = seen.lock().unwrap().iter().filter(|(f, _)| *f == 200_001 * 25).map(|(_, k)| *k).collect();
    assert!(at_seek.contains(&EventKind::Control { cc: 1, value: 0.7 }), "the old mod wheel restored: {at_seek:?}");
    assert!(at_seek.contains(&EventKind::PitchBend { value: 0.0 }), "the latest bend restored: {at_seek:?}");
    // two controllers, one binary search each: about log2 of their events, not their count
    let reads = engine.last_chase_reads();
    assert!(reads <= 2 * 18, "the catch-up read {reads} index entries");
}

#[test]
fn a_song_clip_entering_its_pattern_late_starts_with_the_expression_recorded_before_it() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    use rawdawg_types::events::EventKind;
    // review 6155753843: a clip entering its pattern at a source offset dropped the controllers
    // before that point: a bend at tick 240 and a note at 960, the clip entering at 480, played
    // the note unbent (or with whatever bend was left). At the clip's first frame the latest
    // value of each controller before the entry is set, before a controller recorded at the
    // entry itself and before the notes
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[(960, 480, 60)]);
    p.patterns[0].length_ticks = Tick(3840);
    let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    p.patterns[0].lanes[0].controllers =
        vec![ctl(100, ControllerKind::Cc { cc: 1, value: 0.2 }), ctl(240, ControllerKind::PitchBend { value: 0.5 }), ctl(480, ControllerKind::Cc { cc: 1, value: 0.8 })];
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.clips.push(Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(3840),
        length_ticks: Tick(2000),
        muted: false,
        content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(480), looped: false },
    });
    let play = |seek: i64, blocks: usize| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(4096)));
        engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
        handle.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
        handle.send(EngineCommand::SeekTick(seek)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render_peak(&mut engine, 256, blocks);
        seen.lock().unwrap().clone()
    };
    // through the clip's start (frame 96 000): the mod wheel recorded at the entry itself (0.8:
    // the value before the entry, 0.2, would be replaced at the same sample, so only the last
    // of the frame is kept), the bend from before the entry, then the note at tick 3 840 + 480
    // (frame 108 000), bent
    let events = play(0, 440);
    let start: Vec<EventKind> = events.iter().filter(|(f, _)| *f == 96_000).map(|(_, k)| *k).collect();
    let cc: Vec<f32> = start.iter().filter_map(|k| if let EventKind::Control { cc: 1, value } = k { Some(*value) } else { None }).collect();
    assert_eq!(cc, [0.8], "the value recorded at the entry wins over the one before it");
    assert!(start.contains(&EventKind::PitchBend { value: 0.5 }), "the bend in force at the entry: {start:?}");
    let on = events.iter().position(|(_, k)| matches!(k, EventKind::NoteOn { .. })).expect("the note");
    assert_eq!(events[on].0, 108_000);
    let bend = events.iter().position(|(_, k)| *k == EventKind::PitchBend { value: 0.5 }).unwrap();
    assert!(bend < on, "bent before it starts");
    // from a seek inside the clip, before the note: the same state at the seek
    let events = play(3840 + 300, 2);
    let at_seek: Vec<EventKind> = events.iter().filter(|(f, _)| *f == (3840 + 300) * 25).map(|(_, k)| *k).collect();
    assert!(at_seek.contains(&EventKind::PitchBend { value: 0.5 }) && at_seek.contains(&EventKind::Control { cc: 1, value: 0.8 }), "{at_seek:?}");
}

#[test]
fn dense_recorded_controllers_leave_room_for_notes_and_bounded_work_per_block() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // review 6156087506: playback staged every recorded controller of a block, however many,
    // and visited each one even once the stage was full: 4 096 updates of one CC at a note's
    // frame filled the default 4 096-slot stage, and the note-on was dropped
    let limits = EngineLimits::DEFAULT;
    let ctl = |tick: i64, channel: u8, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel, kind };
    let play = |p: &Project, blocks: usize| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(70_000)));
        engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
        handle.send(EngineCommand::Play).unwrap();
        render_peak(&mut engine, 256, blocks);
        let dropped = handle.status.dropped_events.get();
        (seen.lock().unwrap().clone(), dropped)
    };
    // one CC written 4 096 times at the note's frame (tick 100, frame 2 500): the last value and
    // the note
    let mut p = project_with_notes(&[(100, 480, 60)]);
    p.patterns[0].lanes[0].controllers = (0..4096).map(|i| ctl(100, 0, ControllerKind::Cc { cc: 1, value: i as f32 / 4095.0 })).collect();
    let (events, _) = play(&p, 12);
    let at: Vec<EventKind> = events.iter().filter(|(f, _)| *f == 2_500).map(|(_, k)| *k).collect();
    assert_eq!(at.iter().filter(|k| matches!(k, EventKind::Control { .. })).collect::<Vec<_>>(), [&EventKind::Control { cc: 1, value: 1.0 }], "one value: the last");
    assert!(at.iter().any(|k| matches!(k, EventKind::NoteOn { pitch: 60, .. })), "the note plays: {}", at.len());
    // 2 048 different controllers (CC 0–127 on MIDI channels 0–15) at the note's frame: the note
    // plays, at most the block's budget of controllers is staged, the rest is counted
    let mut p = project_with_notes(&[(100, 480, 60)]);
    p.patterns[0].lanes[0].controllers = (0..16u8).flat_map(|ch| (0..128u8).map(move |cc| (ch, cc))).map(|(ch, cc)| ctl(100, ch, ControllerKind::Cc { cc, value: 0.5 })).collect();
    let (events, dropped) = play(&p, 12);
    let block_of_note: Vec<&(i64, EventKind)> = events.iter().filter(|(f, _)| (2_304..2_560).contains(f)).collect();
    assert!(block_of_note.iter().any(|(_, k)| matches!(k, EventKind::NoteOn { pitch: 60, .. })), "the note plays");
    // (the channel's note stage keeps the two CC 123s among them, on MIDI channels 0 and 1, which
    // address its sender's notes alone: it sends their releases instead, review 6355865288)
    let staged = block_of_note.iter().filter(|(_, k)| matches!(k, EventKind::Control { .. })).count() + 2;
    assert!(block_of_note.iter().all(|(_, k)| !matches!(k, EventKind::Control { cc: 123, .. })), "CC 123 stays in the note stage");
    // All Sound Off (CC 120) on every MIDI channel plays all the same, past the budget too: it
    // ends every source's notes there, and no restore brings an action back (review 6378680775)
    let sound_offs = block_of_note.iter().filter(|(_, k)| matches!(k, EventKind::Control { cc: 120, .. })).count();
    assert_eq!(sound_offs, 16, "every CC 120 plays in its block");
    assert!(staged - sound_offs <= rawdawg_audio_engine::engine::MAX_CONTROLLERS_PER_BLOCK, "{staged} controllers staged in one block");
    assert!(dropped >= (2048 - staged) as u64, "the rest counted: {dropped}");
    // the next block restores the state of the first 256 restorable controllers, one write each,
    // at most 256 writes (the resets of all controllers among them, CC 121 on MIDI channels 0
    // and 1, are not sent: their defaults are, the bend and pressure among them)
    let next: usize = events
        .iter()
        .filter(|(f, k)| (2_560..2_816).contains(f) && matches!(k, EventKind::Control { .. } | EventKind::PitchBend { .. } | EventKind::ChannelPressure { .. }))
        .count();
    assert_eq!(next, rawdawg_audio_engine::schedule::MAX_CHASED_CONTROLLERS, "restored in the next block");
}

#[test]
fn a_song_whose_clips_repeat_a_tiny_pattern_too_often_is_refused_before_anything_is_placed() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    // review 6156087506: a one-tick pattern with a controller, looped by a clip 2^40 ticks long,
    // made the Song schedule place one controller per tick: memory ran out while compiling
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(1);
    p.patterns[0].lanes[0].controllers =
        vec![ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(0), channel: 0, kind: ControllerKind::Cc { cc: 1, value: 0.5 } }];
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.clips.push(Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(0),
        length_ticks: Tick(1 << 40),
        muted: false,
        content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: true },
    });
    let started = std::time::Instant::now();
    let err = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).err().expect("refused");
    assert!(started.elapsed() < std::time::Duration::from_secs(1), "at once, before placing anything");
    assert!(matches!(err, rawdawg_audio_engine::CompileError::Invalid(ref m) if m.contains("notes and controllers")), "{err}");
    // an empty lane looped as long walks no repetitions either
    p.patterns[0].lanes[0].controllers.clear();
    let started = std::time::Instant::now();
    assert!(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).is_ok());
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
}

#[test]
fn a_full_controller_restore_leaves_the_block_room_to_play_its_own_controllers() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // review 6156607936: the restore after a seek and the controllers a block plays shared one
    // budget: 256 controllers to restore used it all, the block's own bend was skipped and
    // another restore asked for, and so on every block: each bend a block late, the note on its
    // frame hearing the one before. 255 CCs (MIDI channels 0–14, CC 0–16 but 6) and the bend
    // set at tick 10; after a seek to 1 000 (frame 25 000, a block's start) a bend and a note in
    // that block and in each of the five after it (25 frames a tick, 256 a block)
    let limits = EngineLimits::DEFAULT;
    let ctl = |tick: i64, channel: u8, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel, kind };
    let ticks: Vec<i64> = (0..6).map(|k| (25_000 + 256 * k + 50 + 24) / 25).collect();
    for (k, t) in ticks.iter().enumerate() {
        assert!((25_000 + 256 * k as i64..25_256 + 256 * k as i64).contains(&(t * 25)), "one in each block");
    }
    let mut p = project_with_notes(&ticks.iter().enumerate().map(|(i, t)| (*t, 5, 60 + i as u8)).collect::<Vec<_>>());
    p.patterns[0].length_ticks = Tick(3840);
    let mut controllers: Vec<ControllerEvent> =
        (0..15u8).flat_map(|ch| (0..18u8).filter(|cc| *cc != 6).map(move |cc| (ch, cc))).take(255).map(|(ch, cc)| ctl(10, ch, ControllerKind::Cc { cc, value: 0.5 })).collect();
    controllers.push(ctl(10, 0, ControllerKind::PitchBend { value: -0.25 }));
    controllers.extend(ticks.iter().enumerate().map(|(i, t)| ctl(*t, 0, ControllerKind::PitchBend { value: i as f32 / 10.0 })));
    p.patterns[0].lanes[0].controllers = controllers;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    assert_eq!(engine.plan().pattern_schedule.controller_chase.len(), 256, "exactly 256 to restore");
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(4096)));
    engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
    handle.send(EngineCommand::SeekTick(1000)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 30);
    let events = seen.lock().unwrap().clone();
    assert!(events.iter().filter(|(f, _)| *f == 25_000).count() >= 256, "restored at the seek");
    for (i, t) in ticks.iter().enumerate() {
        let frame = t * 25;
        let here: Vec<EventKind> = events.iter().filter(|(f, _)| *f == frame).map(|(_, k)| *k).collect();
        let bend = here.iter().position(|k| *k == EventKind::PitchBend { value: i as f32 / 10.0 });
        let note = here.iter().position(|k| matches!(k, EventKind::NoteOn { .. }));
        assert!(bend.is_some() && note.is_some() && bend < note, "tick {t}: the bend on its frame, before the note: {here:?}");
    }
}

#[test]
fn a_pedal_lifted_and_pressed_again_at_one_frame_releases_the_notes_it_held() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use std::sync::atomic::Ordering::Relaxed;
    // review 6156607936: of a pedal lift and press at one frame only the press was kept (as if
    // a later value replaced an earlier one), so the note the pedal held went on sounding. A
    // note at 0–240 held by the pedal (down at 100); at 480 the pedal goes up and down again; a
    // note at 600–700 is then held by it. At tick 1 440 the first has faded, the second sounds
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[(0, 240, 60), (600, 100, 67)]);
    p.patterns[0].length_ticks = Tick(3840);
    let pedal = |tick: i64, value: f32| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind: ControllerKind::Cc { cc: 64, value } };
    p.patterns[0].lanes[0].controllers = vec![pedal(100, 1.0), pedal(480, 0.0), pedal(480, 1.0)];
    let sched = rawdawg_audio_engine::schedule::Schedule::for_pattern(&p, p.patterns[0].id, &p.tempo_map().unwrap(), SampleRate(48_000));
    assert_eq!(sched.controllers.iter().filter(|c| c.frame == 12_000).count(), 2, "both transitions kept, in order");
    // an action (all notes off, CC 123) plays where recorded but is never restored: at every
    // loop wrap it would cut the notes
    let mut q = p.clone();
    q.patterns[0].lanes[0].controllers.push(ControllerEvent {
        id: rawdawg_types::ControllerEventId::new(),
        tick: Tick(2000),
        channel: 0,
        kind: ControllerKind::Cc { cc: 123, value: 0.0 },
    });
    let sched = rawdawg_audio_engine::schedule::Schedule::for_pattern(&q, q.patterns[0].id, &q.tempo_map().unwrap(), SampleRate(48_000));
    assert_eq!((sched.controllers.len(), sched.controller_chase.len()), (4, 1), "played, not restored (only the pedal is)");
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 36_000 / 256);
    assert_eq!(handle.status.active_voices.load(Relaxed), 1, "the first note released by the lift, the second held by the press");
}

#[test]
fn a_muted_track_does_not_count_toward_the_songs_size() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    // review 6156607936: the size check counted clips on muted tracks, which are never placed,
    // so an oversized clip there refused the whole plan (Pattern playback too)
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(1);
    p.patterns[0].lanes[0].controllers =
        vec![ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(0), channel: 0, kind: ControllerKind::Cc { cc: 1, value: 0.5 } }];
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.clips.push(Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(0),
        length_ticks: Tick(1 << 40),
        muted: false,
        content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: true },
    });
    assert!(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).is_err(), "refused while the track plays");
    p.tracks[0].mute = true;
    let started = std::time::Instant::now();
    assert!(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).is_ok(), "the track muted: nothing of it is placed");
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
}

#[test]
fn a_late_clip_entry_carries_in_states_but_not_commands() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Note, Track};
    use rawdawg_types::events::EventKind;
    use std::sync::atomic::Ordering::Relaxed;
    // review 6156885115: the state a clip entering its pattern late starts with took every
    // controller recorded before the entry, commands too: an all-sound-off (CC 120) at tick 240,
    // the clip entering at 480, killed every voice of the instrument at the clip's first sample,
    // a note of another clip still sounding there included. The bend before the entry (at 100)
    // is still carried in
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[(960, 480, 60)]);
    p.patterns[0].length_ticks = Tick(3840);
    let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    p.patterns[0].lanes[0].controllers = vec![ctl(100, ControllerKind::PitchBend { value: 0.5 }), ctl(240, ControllerKind::Cc { cc: 120, value: 0.0 })];
    // another pattern on the same instrument: a long note across the late clip's start
    let mut held = p.patterns[0].clone();
    held.id = rawdawg_types::PatternId::new();
    held.lanes[0].controllers.clear();
    held.lanes[0].notes = vec![Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(3000),
        pitch: 48,
        velocity: 0.9,
        channel: 0,
    }];
    let held_id = held.id;
    p.patterns.push(held);
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    let clip = |start: i64, len: i64, pattern_id, offset: i64| Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(start),
        length_ticks: Tick(len),
        muted: false,
        content: ClipContent::Pattern { pattern_id, source_offset_ticks: Tick(offset), looped: false },
    };
    p.clips.push(clip(2000, 3000, held_id, 0));
    p.clips.push(clip(3840, 2000, p.patterns[0].id, 480));
    let render = |spy: bool, blocks: usize| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(4096)));
        if spy {
            engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
        }
        handle.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render_peak(&mut engine, 256, blocks);
        let voices = handle.status.active_voices.load(Relaxed);
        (seen.lock().unwrap().clone(), voices)
    };
    // the clip starts at frame 96 000 (block 375): what the instrument gets there
    let (events, _) = render(true, 380);
    let at_entry: Vec<EventKind> = events.iter().filter(|(f, _)| *f == 96_000).map(|(_, k)| *k).collect();
    assert!(at_entry.contains(&EventKind::PitchBend { value: 0.5 }), "the bend in force at the entry: {at_entry:?}");
    assert!(!at_entry.iter().any(|k| matches!(k, EventKind::Control { cc: 120, .. })), "no all-sound-off replayed: {at_entry:?}");
    // with the synth: the other clip's note still sounds just after the entry
    let (_, voices) = render(false, 380);
    assert_eq!(voices, 1, "the held note survives the late clip's start");
}

#[test]
fn same_frame_midi_controls_reach_the_processor_in_their_recorded_order() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // review 6156885115: the block's final sort ordered controls of one frame by CC number, so
    // an RPN select and its data entry recorded as CC 101, 100, 6, 38 reached the processor as
    // 6, 38, 100, 101: the data entry acted on the previous parameter. In recorded order now,
    // still before a note-on of that frame
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[(100, 480, 60)]);
    p.patterns[0].length_ticks = Tick(3840);
    let cc = |cc: u8, value: f32| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(100), channel: 0, kind: ControllerKind::Cc { cc, value } };
    p.patterns[0].lanes[0].controllers = vec![cc(101, 0.0), cc(100, 0.0), cc(6, 2.0 / 127.0), cc(38, 0.0)];
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(4096)));
    engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 12);
    let at: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(f, _)| *f == 2_500)
        .map(|(_, k)| match k {
            EventKind::Control { cc, .. } => format!("cc{cc}"),
            EventKind::NoteOn { .. } => "on".into(),
            k => format!("{k:?}"),
        })
        .collect();
    assert_eq!(at, ["cc101", "cc100", "cc6", "cc38", "on"]);
}

#[test]
fn splitting_a_looped_clip_charges_each_half_only_for_the_passes_it_plays() {
    use rawdawg_audio_engine::schedule::{MAX_SCHEDULED_EVENTS, Schedule};
    use rawdawg_project::{Clip, ClipContent, Track};
    // review 6156885115: the size check counted each looped clip's passes from the pattern's
    // first, so the right half of a split (entering at an offset) was charged for the left
    // half's passes too: 1 024 events over 1 500 passes is 1 536 000 in one clip, 2 304 000
    // once split, over the limit. Placement walked those passes as well
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&(0..1024).map(|i| (i, 1, 60)).collect::<Vec<_>>());
    p.patterns[0].length_ticks = Tick(1024);
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    let clip = |start: i64, len: i64, offset: i64, pattern_id| Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(start),
        length_ticks: Tick(len),
        muted: false,
        content: ClipContent::Pattern { pattern_id, source_offset_ticks: Tick(offset), looped: true },
    };
    let pid = p.patterns[0].id;
    let mut whole = p.clone();
    whole.clips.push(clip(0, 1500 * 1024, 0, pid));
    let mut split = p.clone();
    split.clips.push(clip(0, 750 * 1024, 0, pid));
    split.clips.push(clip(750 * 1024, 750 * 1024, 750 * 1024, pid));
    assert_eq!(Schedule::song_events(&whole), 1_536_000);
    assert_eq!(Schedule::song_events(&split), 1_536_000, "the halves together cover the same passes");
    assert!(Schedule::song_events(&split) <= MAX_SCHEDULED_EVENTS, "admissible after the split");
    // a clip entering after 2^40 ticks of passes, ten ticks long: ten passes counted and walked
    let mut late = p.clone();
    late.patterns[0].length_ticks = Tick(1);
    late.patterns[0].lanes[0].notes.truncate(1);
    late.clips.push(clip(0, 10, 1 << 40, pid));
    assert_eq!(Schedule::song_events(&late), 10);
    let started = std::time::Instant::now();
    assert!(compile(&late, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).is_ok());
    assert!(started.elapsed() < std::time::Duration::from_secs(1), "no walk through the passes before the entry");
}

#[test]
fn a_clip_split_where_a_controller_reset_preceded_it_sounds_as_the_whole_clip() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    // review 6157135988: the state a late entry carries in left out the commands but not their
    // effect: the synth's all-sound-off (CC 120) also centred the bend, so the whole clip played
    // its note at tick 960 unbent and the right half of a split at 480 bent it (the bend at 100
    // carried in). All sound off now leaves the controllers alone, as MIDI has it; a reset of
    // all controllers (CC 121) is carried in, in recorded order, and still cancels the bend
    for command in [120u8, 121] {
        let mut p = project_with_notes(&[(960, 480, 60)]);
        p.patterns[0].length_ticks = Tick(3840);
        let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
        p.patterns[0].lanes[0].controllers = vec![ctl(100, ControllerKind::PitchBend { value: 0.5 }), ctl(240, ControllerKind::Cc { cc: command, value: 0.0 })];
        let track = rawdawg_types::TrackId::new();
        p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
        let clip = |start: i64, len: i64, offset: i64, pattern_id| Clip {
            split_from: None,
            id: rawdawg_types::ClipId::new(),
            track_id: track,
            start_tick: Tick(start),
            length_ticks: Tick(len),
            muted: false,
            content: ClipContent::Pattern { pattern_id, source_offset_ticks: Tick(offset), looped: false },
        };
        let pid = p.patterns[0].id;
        let mut whole = p.clone();
        whole.clips.push(clip(0, 3840, 0, pid));
        let mut split = p.clone();
        split.clips.push(clip(0, 480, 0, pid));
        split.clips.push(clip(480, 3360, 480, pid));
        let opts = OfflineOptions { mode: TransportMode::Song, end_tick: Some(Tick(2400)), tail_seconds: 0.0, ..Default::default() };
        let (a, _, _) = render_project(&whole, &opts).unwrap();
        let (b, _, _) = render_project(&split, &opts).unwrap();
        assert!(peak(&a) > 0.05, "the note sounds");
        let err = a.iter().zip(&b).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
        assert!(err < 1e-6, "CC {command}: the split sounds as the whole clip (difference {err})");
    }
}

#[test]
fn a_seek_restores_the_state_a_controller_reset_left() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // review 6157135988: a bend at 100 then a reset of all controllers at 240: a seek to 480
    // restores the state they leave, the bend centred (review 6157979554: the reset itself is
    // not sent, its pedal-up would release notes a later pedal-down holds)
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(3840);
    let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    p.patterns[0].lanes[0].controllers = vec![ctl(100, ControllerKind::PitchBend { value: 0.5 }), ctl(240, ControllerKind::Cc { cc: 121, value: 0.0 })];
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(64)));
    engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
    handle.send(EngineCommand::SeekTick(480)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    let at: Vec<EventKind> = seen.lock().unwrap().iter().filter(|(f, _)| *f == 12_000).map(|(_, k)| *k).collect();
    // the reset's defaults (review 6158602133: also for controllers not set before it), the
    // bend among them (one write each, in no particular order)
    let mut at: Vec<String> = at.iter().map(|k| format!("{k:?}")).collect();
    at.sort();
    let mut want: Vec<String> = [
        EventKind::PitchBend { value: 0.0 },
        EventKind::ChannelPressure { value: 0.0 },
        EventKind::Control { cc: 1, value: 0.0 },
        EventKind::Control { cc: 11, value: 1.0 },
        EventKind::Control { cc: 64, value: 0.0 },
        EventKind::Control { cc: 65, value: 0.0 },
        EventKind::Control { cc: 66, value: 0.0 },
        EventKind::Control { cc: 67, value: 0.0 },
    ]
    .iter()
    .map(|k| format!("{k:?}"))
    .collect();
    want.sort();
    assert_eq!(at, want);
}

#[test]
fn the_songs_size_counts_what_partial_passes_keep_and_one_entry_value_per_controller() {
    use rawdawg_audio_engine::schedule::{MAX_SCHEDULED_EVENTS, Schedule};
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    // review 6157135988: a late entry was charged one value per controller event, though it
    // carries in one per controller: 1 025 samples of one bend over 2 046 passes is 2 097 150
    // (two under the limit); split at a pass boundary the right half was charged 1 025 more
    // and the song refused
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(1025);
    p.patterns[0].lanes[0].controllers = (0..1025)
        .map(|t| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(t), channel: 0, kind: ControllerKind::PitchBend { value: (t % 7) as f32 / 10.0 } })
        .collect();
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    let clip = |start: i64, len: i64, offset: i64, pattern_id| Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(start),
        length_ticks: Tick(len),
        muted: false,
        content: ClipContent::Pattern { pattern_id, source_offset_ticks: Tick(offset), looped: true },
    };
    let pid = p.patterns[0].id;
    let mut whole = p.clone();
    whole.clips.push(clip(0, 2046 * 1025, 0, pid));
    assert_eq!(Schedule::song_events(&whole), 2_097_150);
    let mut split = p.clone();
    split.clips.push(clip(0, 1023 * 1025, 0, pid));
    split.clips.push(clip(1023 * 1025, 1023 * 1025, 1023 * 1025, pid));
    // (review 6159062388: a split's right half continues the left half and carries in nothing)
    assert_eq!(Schedule::song_events(&split), 2_097_150, "the split costs what the whole clip did");
    assert!(Schedule::song_events(&split) <= MAX_SCHEDULED_EVENTS);
    // partial passes count what they keep: four controllers a pass at ticks 0–3, a clip entering
    // at 2 for 5 ticks keeps 2 and 3, then 0, 1, 2 (5), plus the one bend carried in
    let mut part = p.clone();
    part.patterns[0].length_ticks = Tick(4);
    part.patterns[0].lanes[0].controllers.truncate(4);
    part.clips.push(clip(0, 5, 2, pid));
    assert_eq!(Schedule::song_events(&part), 5 + 1);
}

#[test]
fn a_note_the_pedal_holds_across_a_split_rings_on_as_in_the_whole_clip() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    // review 6157979554: a reset of all controllers at 100, the pedal down at 200, a note from
    // 240 to 360 held by it; split at 480. The right half replayed the reset (pedal up: the held
    // note released) and then the pedal down: the note stopped at the split, though both its
    // ends belong to the left half. The entry now carries the state they leave (pedal down)
    let mut p = project_with_notes(&[(240, 120, 60)]);
    p.patterns[0].length_ticks = Tick(3840);
    let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    p.patterns[0].lanes[0].controllers = vec![ctl(100, ControllerKind::Cc { cc: 121, value: 0.0 }), ctl(200, ControllerKind::Cc { cc: 64, value: 1.0 })];
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    let clip = |start: i64, len: i64, offset: i64, pattern_id| Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(start),
        length_ticks: Tick(len),
        muted: false,
        content: ClipContent::Pattern { pattern_id, source_offset_ticks: Tick(offset), looped: false },
    };
    let pid = p.patterns[0].id;
    let mut whole = p.clone();
    whole.clips.push(clip(0, 3840, 0, pid));
    let mut split = p.clone();
    split.clips.push(clip(0, 480, 0, pid));
    split.clips.push(clip(480, 3360, 480, pid));
    let opts = OfflineOptions { mode: TransportMode::Song, end_tick: Some(Tick(960)), tail_seconds: 0.0, ..Default::default() };
    let (a, _, _) = render_project(&whole, &opts).unwrap();
    let (b, _, _) = render_project(&split, &opts).unwrap();
    assert!(peak(&a[600 * 25..]) > 0.05, "the note still rings after the split point (held by the pedal)");
    let err = a.iter().zip(&b).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
    assert!(err < 1e-6, "the split sounds as the whole clip (difference {err})");
}

#[test]
fn a_controller_at_the_patterns_end_counts_and_walks_no_pass() {
    use rawdawg_audio_engine::schedule::Schedule;
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    // review 6157979554: a controller exactly at the pattern's end (allowed by the project)
    // belongs to no pass, yet the middle passes counted it: a lane holding only that, looped
    // 2^30 times, was charged 2^30 events (and walked every pass)
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(4);
    p.patterns[0].lanes[0].controllers =
        vec![ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(4), channel: 0, kind: ControllerKind::Cc { cc: 1, value: 0.5 } }];
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.clips.push(Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(0),
        length_ticks: Tick(4 << 30),
        muted: false,
        content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: true },
    });
    assert_eq!(Schedule::song_events(&p), 0);
    let started = std::time::Instant::now();
    let plan = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    assert!(started.elapsed() < std::time::Duration::from_secs(1), "no walk through the passes");
    assert!(plan.song_schedule.controllers.is_empty(), "nothing placed");
}

#[test]
fn a_reset_before_the_first_bend_is_restored_at_a_seek_and_at_a_late_entry() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    use std::sync::atomic::Ordering::Relaxed;
    // review 6158602133: a reset of all controllers at 100, a note at 350, a bend at 700. Played
    // past 700 and sought back to 300, the restore sent nothing (no controller had a value
    // before the reset) and the synth kept the bend: the note at 350 played bent, though it
    // plays centred when reached through tick 100. A reset now writes the defaults of what it
    // covers, set before it or not
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[(350, 300, 60)]);
    p.patterns[0].length_ticks = Tick(3840);
    let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    p.patterns[0].lanes[0].controllers = vec![ctl(100, ControllerKind::Cc { cc: 121, value: 0.0 }), ctl(700, ControllerKind::PitchBend { value: 1.0 })];
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let note = |engine: &mut Engine| {
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut out = Vec::new();
        while out.len() < 6_000 {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            out.extend_from_slice(&l);
        }
        out
    };
    // straight through: from 300 the note at 350 (1 250 frames on)
    handle.send(EngineCommand::SeekTick(300)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    let straight = note(&mut engine);
    // on past the bend at 700 (tick 800), then back to 300
    while handle.status.position_tick.load(Relaxed) < 800 {
        render_peak(&mut engine, 256, 1);
    }
    handle.send(EngineCommand::SeekTick(300)).unwrap();
    let after_seek = note(&mut engine);
    let (f_straight, f_seek) = (dominant_frequency(&straight[2_000..], 48_000.0), dominant_frequency(&after_seek[2_000..], 48_000.0));
    assert!(peak(&after_seek[2_000..]) > 0.05, "the note sounds");
    assert!((f_straight - f_seek).abs() < 1.0, "the note at the pitch it has straight through: {f_straight} Hz, after the seek {f_seek} Hz");
    // a late clip entering after the reset starts with the same defaults
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.clips.push(Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(3840),
        length_ticks: Tick(2000),
        muted: false,
        content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(300), looped: false },
    });
    let song = rawdawg_audio_engine::schedule::Schedule::for_song(&p, &p.tempo_map().unwrap(), SampleRate(48_000)).unwrap();
    let at_entry: Vec<_> = song.controllers.iter().filter(|c| c.frame == 96_000).map(|c| c.kind).collect();
    assert!(at_entry.contains(&ControllerKind::PitchBend { value: 0.0 }) && at_entry.contains(&ControllerKind::Cc { cc: 64, value: 0.0 }), "{at_entry:?}");
}

#[test]
fn placing_a_loop_walks_only_its_playable_controllers() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    // review 6158602133: the size check counted only playable controllers, but each pass of the
    // placement filtered the whole lane again: one playable controller beside 100 000 at the
    // pattern's end, over 200 000 passes, tested the discarded ones 2 * 10^10 times. The lane is
    // filtered once now: work grows with the source plus what is placed
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(4);
    let ctl = |tick: i64| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind: ControllerKind::Cc { cc: 1, value: 0.5 } };
    let mut controllers = vec![ctl(0)];
    controllers.extend((0..100_000).map(|_| ctl(4)));
    p.patterns[0].lanes[0].controllers = controllers;
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.clips.push(Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(0),
        length_ticks: Tick(4 * 200_000),
        muted: false,
        content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: true },
    });
    let started = std::time::Instant::now();
    let plan = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let took = started.elapsed();
    assert_eq!(plan.song_schedule.controllers.len(), 200_000, "one per pass");
    assert!(took < std::time::Duration::from_secs(3), "{took:?}: no walk through the discarded events on every pass");
}

#[test]
fn a_split_continues_the_songs_controller_state_without_a_snapshot_at_the_seam() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    use rawdawg_types::events::EventKind;
    // review 6159062388: clip A resets all controllers at 100 and plays a note at 600; clip B,
    // on the same instrument, bends to 0.5 at 300. Whole, A's note plays bent (B's bend is the
    // latest). Split A at 480 and its right half injected A's own entry state (the reset's
    // default bend) at the seam: the note played centred. A split's right half continues the
    // left half: no snapshot at the seam, the song's merged timeline holds there
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[(600, 240, 60)]);
    p.patterns[0].length_ticks = Tick(1000);
    let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    p.patterns[0].lanes[0].controllers = vec![ctl(100, ControllerKind::Cc { cc: 121, value: 0.0 })];
    let mut bender = p.patterns[0].clone();
    bender.id = rawdawg_types::PatternId::new();
    bender.lanes[0].notes.clear();
    bender.lanes[0].controllers = vec![ctl(300, ControllerKind::PitchBend { value: 0.5 })];
    let (a_id, b_id) = (p.patterns[0].id, bender.id);
    p.patterns.push(bender);
    let (ta, tb) = (rawdawg_types::TrackId::new(), rawdawg_types::TrackId::new());
    for t in [ta, tb] {
        p.tracks.push(Track { id: t, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    }
    let clip = |track, start: i64, len: i64, offset: i64, pattern_id| Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(start),
        length_ticks: Tick(len),
        muted: false,
        content: ClipContent::Pattern { pattern_id, source_offset_ticks: Tick(offset), looped: false },
    };
    let mut whole = p.clone();
    whole.clips.push(clip(ta, 0, 1000, 0, a_id));
    whole.clips.push(clip(tb, 0, 1000, 0, b_id));
    let mut split = p.clone();
    split.clips.push(clip(ta, 0, 480, 0, a_id));
    split.clips.push(clip(ta, 480, 520, 480, a_id));
    split.clips.push(clip(tb, 0, 1000, 0, b_id));
    let opts = OfflineOptions { mode: TransportMode::Song, end_tick: Some(Tick(1000)), tail_seconds: 0.0, ..Default::default() };
    let (a, _, _) = render_project(&whole, &opts).unwrap();
    let (b, _, _) = render_project(&split, &opts).unwrap();
    assert!(peak(&a[600 * 25..]) > 0.05, "the note sounds");
    let err = a.iter().zip(&b).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
    assert!(err < 1e-6, "the split sounds as the whole clip (difference {err})");
    // a seek into the right half restores the merged timeline's state: B's bend, after A's reset
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&split, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(64)));
    engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
    handle.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
    handle.send(EngineCommand::SeekTick(550)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    let bends: Vec<EventKind> = seen.lock().unwrap().iter().filter(|(f, k)| *f == 550 * 25 && matches!(k, EventKind::PitchBend { .. })).map(|(_, k)| *k).collect();
    assert_eq!(bends, [EventKind::PitchBend { value: 0.5 }], "B's bend, the latest on that instrument");
}

#[test]
fn a_restore_of_many_resets_leaves_a_small_stage_room_for_the_note_at_the_seek() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // review 6159062388: a reset of all controllers expands into eight defaults with no budget:
    // with the stage set to 16 events a channel, the resets of a few MIDI channels filled it
    // before the note at the seek position. Review 6159616101: and a restore still took the room
    // of a bend due at that very frame, which was then lost. Restored and played controllers now
    // each have a quarter of a channel's stage (half stays for notes); a restore that does not
    // fit goes on at the next block; a bend at the seek frame arrives after the restored values
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let mut p = project_with_notes(&[(300, 240, 60)]);
    p.patterns[0].length_ticks = Tick(3840);
    let mut controllers: Vec<ControllerEvent> = (0..16u8)
        .map(|ch| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(10), channel: ch, kind: ControllerKind::Cc { cc: 121, value: 0.0 } })
        .collect();
    controllers.push(ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(300), channel: 0, kind: ControllerKind::PitchBend { value: 0.7 } });
    p.patterns[0].lanes[0].controllers = controllers;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(1024)));
    engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
    handle.send(EngineCommand::SeekTick(300)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    let at: Vec<EventKind> = seen.lock().unwrap().iter().filter(|(f, _)| *f == 300 * 25).map(|(_, k)| *k).collect();
    let note = at.iter().position(|k| matches!(k, EventKind::NoteOn { pitch: 60, .. })).unwrap_or_else(|| panic!("the note at the seek plays: {at:?}"));
    let last_bend = at[..note].iter().rev().find(|k| matches!(k, EventKind::PitchBend { .. }));
    assert_eq!(last_bend, Some(&EventKind::PitchBend { value: 0.7 }), "the bend recorded at the seek frame, after the restored values, before the note: {at:?}");
    let restored = at.iter().filter(|k| !matches!(k, EventKind::NoteOn { .. })).count() - 1;
    assert!(restored <= 4, "restored controllers took at most a quarter of the stage: {restored}");
    assert!(engine.last_chase_reads() <= 17 * 2, "a binary search per controller: {}", engine.last_chase_reads());
    // the rest of the restore follows in the next blocks: every channel's pedal up arrives
    render_peak(&mut engine, 256, 40);
    let pedals = seen.lock().unwrap().iter().filter(|(_, k)| *k == EventKind::Control { cc: 64, value: 0.0 }).count();
    assert_eq!(pedals, 16, "the whole restore, over several blocks");
}

#[test]
fn a_large_arrangement_compiles_without_a_scan_per_clip() {
    use rawdawg_audio_engine::schedule::{Schedule, SongClips};
    use rawdawg_project::{Clip, ClipContent, Track};
    // review 6159616101: whether a clip continues another was found by scanning every clip,
    // for each lane of each clip, in the size check and the placement: 100 000 one-note clips
    // made some 2 * 10^10 visits. One index of where the clips stop, built once, answers it
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[(0, 5, 60)]);
    p.patterns[0].length_ticks = Tick(10);
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    let pid = p.patterns[0].id;
    let clip = |i: i64, offset: i64, looped: bool| Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(i * 10),
        length_ticks: Tick(10),
        muted: false,
        content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(offset), looped },
    };
    // 100 000 clips each starting the pattern (source offset 0), and 100 000 pieces of one long
    // looped clip split every 10 ticks (each continuing the one before)
    for (name, clips) in [("fresh clips", (0..100_000).map(|i| clip(i, 0, false)).collect::<Vec<_>>()), ("split pieces", (0..100_000).map(|i| clip(i, i * 10, true)).collect())] {
        let mut q = p.clone();
        q.clips = clips;
        let started = std::time::Instant::now();
        assert_eq!(Schedule::song_events(&q), 100_000, "{name}");
        let plan = compile(&q, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        let took = started.elapsed();
        assert_eq!(plan.song_schedule.notes.len(), 100_000, "{name}");
        assert!(took < std::time::Duration::from_secs(3), "{name}: {took:?}");
        let index = SongClips::of(&q);
        let continuing = index.continues.iter().filter(|c| **c).count();
        assert_eq!(continuing, if name == "split pieces" { 99_999 } else { 0 }, "{name}");
    }
}

#[test]
fn a_played_controller_refused_for_room_is_restored_at_the_next_block() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // review 6159616101: a controller due in a block but refused by the stage advanced the
    // cursor and was lost until the next seek. Six controllers at one frame with a stage of 16
    // (a quarter, 4, for played controllers): two do not fit, and the next blocks restore them
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(3840);
    p.patterns[0].lanes[0].controllers =
        (20..26u8).map(|cc| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(100), channel: 0, kind: ControllerKind::Cc { cc, value: 0.5 } }).collect();
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(256)));
    engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 16);
    let got: std::collections::BTreeSet<u8> = seen.lock().unwrap().iter().filter_map(|(_, k)| if let EventKind::Control { cc, .. } = k { Some(*cc) } else { None }).collect();
    assert_eq!(got, (20..26).collect(), "every controller reaches the instrument");
}

#[test]
fn a_value_refused_during_an_unfinished_restore_is_still_restored() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // review 6160233863: a played value refused for room only asked for "a restore", which went
    // on from where an unfinished one had stopped, past the refused controller: its new value
    // never arrived. Stage of 16 (a quarter, 4, for restored and for played controllers): CC
    // 20–25 set at tick 10; a seek to 300 restores 20–23 and stops at 24; in that block CC 30–33
    // take the played quarter and a new CC 20 value (0.9) is refused. It is restored all the same
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(3840);
    let cc = |tick: i64, cc: u8, value: f32| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind: ControllerKind::Cc { cc, value } };
    let mut controllers: Vec<ControllerEvent> = (20..26).map(|n| cc(10, n, 0.5)).collect();
    controllers.extend((30..34).map(|n| cc(301, n, 0.5)));
    controllers.push(cc(302, 20, 0.9));
    p.patterns[0].lanes[0].controllers = controllers;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(256)));
    engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
    handle.send(EngineCommand::SeekTick(300)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 1);
    let first: Vec<EventKind> = seen.lock().unwrap().iter().map(|(_, k)| *k).collect();
    assert!(!first.contains(&EventKind::Control { cc: 20, value: 0.9 }), "the new CC 20 found no room in its block: {first:?}");
    render_peak(&mut engine, 256, 8);
    let last_20 = seen.lock().unwrap().iter().rev().find_map(|(_, k)| if let EventKind::Control { cc: 20, value } = k { Some(*value) } else { None });
    assert_eq!(last_20, Some(0.9), "CC 20's newest value reaches the instrument");
    let got: std::collections::BTreeSet<u8> = seen.lock().unwrap().iter().filter_map(|(_, k)| if let EventKind::Control { cc, .. } = k { Some(*cc) } else { None }).collect();
    assert!((20..26).all(|n| got.contains(&n)), "and the rest of the restore: {got:?}");
}

#[test]
fn a_loop_wrap_inside_a_block_restores_the_controllers_at_the_wrap() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, LoopRange, Track};
    use rawdawg_types::events::EventKind;
    // review 6160233863 (independent review): the restore marked all 256 controllers pending but
    // cleared only the ones there are, so it ran again at the start of every block and the
    // restore a loop wrap asks for waited for the next block. Song loop 960–3840, bend +0.5 at
    // 480 and -0.5 at 2 000, a note at 960; 255-frame blocks (the wrap falls inside one): at
    // each wrap the note starts after the +0.5 the loop start has
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[(960, 240, 60)]);
    p.patterns[0].length_ticks = Tick(3840);
    let ctl = |tick: i64, value: f32| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind: ControllerKind::PitchBend { value } };
    p.patterns[0].lanes[0].controllers = vec![ctl(480, 0.5), ctl(2000, -0.5)];
    let track = rawdawg_types::TrackId::new();
    p.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    p.clips.push(Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(0),
        length_ticks: Tick(3840),
        muted: false,
        content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: false },
    });
    p.r#loop = Some(LoopRange { start_tick: Tick(960), end_tick: Tick(3840), enabled: true });
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(4096)));
    engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
    handle.send(EngineCommand::SetMode(TransportMode::Song)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    // two passes and a half: 96 000 + 2 * 72 000 frames
    render_peak(&mut engine, 255, 250_000 / 255);
    let events = seen.lock().unwrap().clone();
    let ons: Vec<usize> = events.iter().enumerate().filter(|(_, (_, k))| matches!(k, EventKind::NoteOn { .. })).map(|(i, _)| i).collect();
    assert!(ons.len() >= 3, "the note at every pass: {}", ons.len());
    for &on in &ons[1..] {
        let bend = events[..on].iter().rev().find_map(|(_, k)| if let EventKind::PitchBend { value } = k { Some(*value) } else { None });
        assert_eq!(bend, Some(0.5), "the loop start's bend restored at the wrap, before the note");
    }
}

#[test]
fn playback_past_the_loops_end_goes_on_at_the_loops_start_at_once() {
    use EngineCommand::{Play, PlayWithCountIn, PlayWithCountInBars, SeekTick, SetLoopEnabled, SetMode, SetRecording};
    use rawdawg_audio_engine::{Recorded, engine::Playhead};
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, LoopRange, MeterPoint, TempoPoint, Track};
    use rawdawg_types::units::UsPerQuarter;
    // issue #156: Play with the playhead after the loop range played one buffer there first.
    // Three bars with a sound of their own, the third with the pedal down, a bend and its own
    // meter and tempo; the song loops bar 2. However the playhead comes to be past the loop,
    // it must sound as if it was moved to the loop's start
    let mut song = project_with_notes(&[(0, 1920, 45), (3840, 480, 57), (5760, 1920, 52), (7680, 960, 81), (8640, 2880, 76)]);
    song.patterns[0].length_ticks = Tick(3840 * 3);
    let ctl = |tick, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    song.patterns[0].lanes[0].controllers = vec![ctl(7680, ControllerKind::Cc { cc: 64, value: 1.0 }), ctl(7700, ControllerKind::PitchBend { value: 0.5 })];
    let track = rawdawg_types::TrackId::new();
    song.tracks.push(Track { id: track, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    song.clips.push(Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(0),
        length_ticks: Tick(3840 * 3),
        muted: false,
        content: ClipContent::Pattern { pattern_id: song.patterns[0].id, source_offset_ticks: Tick(0), looped: false },
    });
    song.tempo.push(TempoPoint { tick: Tick(7680), us_per_quarter: UsPerQuarter(400_000) });
    song.meter.push(MeterPoint { tick: Tick(7680), numerator: 3, denominator: 4 });
    let bar = |n: i64| Some(LoopRange { start_tick: Tick(3840 * (n - 1)), end_tick: Tick(3840 * n), enabled: true });
    song.r#loop = bar(2);
    let (mut looping_bar_3, mut no_range, mut short) = (song.clone(), song.clone(), song.clone());
    looping_bar_3.r#loop = bar(3);
    no_range.r#loop = None;
    short.patterns[0].length_ticks = Tick(3840);
    short.patterns[0].lanes[0].notes.truncate(1);
    short.patterns[0].lanes[0].controllers.clear();
    rawdawg_project::validate(&song).unwrap();

    enum Step<'a> {
        Do(EngineCommand),
        Edit(&'a Project),
    }
    use Step::{Do, Edit};
    const EARLY: usize = 24_000; // (frames played before the second part of a script)
    // what is heard and where the playhead is after each block, with what was recorded
    let play = |first: &Project, block: usize, start: &[Step], then: &[Step]| {
        let limits = EngineLimits::DEFAULT;
        let out = compile(first, 1, block, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
        let live = out.fingerprints;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), block, &limits);
        engine.install_plan(out.plan);
        let (mut l, mut r) = (vec![0.0f32; block], vec![0.0f32; block]);
        let (mut heard, mut at, mut recorded) = (Vec::new(), Vec::<Playhead>::new(), Vec::new());
        for b in 0..240_000 / block {
            let steps = if b == 0 {
                start
            } else if b == EARLY / block {
                then
            } else {
                &[]
            };
            for s in steps {
                match s {
                    Do(c) => assert!(handle.send(c.clone()).is_ok()),
                    Edit(p) => {
                        let plan = compile(p, 2, block, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap().plan;
                        assert!(handle.publish_plan(plan).is_ok());
                    }
                }
            }
            let ((), allocations) = measure_rt(|| engine.render_block(&mut l, &mut r));
            assert_eq!(allocations, 0);
            heard.extend_from_slice(&l);
            at.push(handle.status.playhead());
            recorded.extend(std::iter::from_fn(|| handle.poll_record()).filter_map(|r| if let Recorded::Start { frame, clock, .. } = r { Some((frame, clock)) } else { None }));
        }
        (heard, at, recorded)
    };
    let in_song = || Do(SetMode(TransportMode::Song));
    let in_pattern = || Do(SetMode(TransportMode::Pattern));
    let to = |t| Do(SeekTick(t));
    // each way past the loop, and the same with the playhead moved to the loop's start by hand
    type Script<'a> = (Vec<Step<'a>>, Vec<Step<'a>>);
    let cases: Vec<(&str, &Project, Script, Script)> = vec![
        ("Play in bar 3", &song, (vec![in_song(), to(9000), Do(Play)], vec![]), (vec![in_song(), to(3840), Do(Play)], vec![])),
        ("Play right at the loop's end", &song, (vec![in_song(), to(7680), Do(Play)], vec![]), (vec![in_song(), to(3840), Do(Play)], vec![])),
        ("a seek while it plays", &song, (vec![in_song(), to(3840), Do(Play)], vec![to(9000)]), (vec![in_song(), to(3840), Do(Play)], vec![to(3840)])),
        (
            "the loop turned on behind the playhead",
            &song,
            (vec![in_song(), Do(SetLoopEnabled(false)), to(7680), Do(Play)], vec![Do(SetLoopEnabled(true))]),
            (vec![in_song(), Do(SetLoopEnabled(false)), to(7680), Do(Play)], vec![Do(SetLoopEnabled(true)), to(3840)]),
        ),
        (
            "the loop range moved behind the playhead",
            &looping_bar_3,
            (vec![in_song(), to(7680), Do(Play)], vec![Edit(&song)]),
            (vec![in_song(), to(7680), Do(Play)], vec![Edit(&song), to(3840)]),
        ),
        ("the pattern made shorter", &song, (vec![in_pattern(), to(7680), Do(Play)], vec![Edit(&short)]), (vec![in_pattern(), to(7680), Do(Play)], vec![Edit(&short), to(0)])),
        (
            "from the song to a shorter pattern",
            &short,
            (vec![in_song(), Do(SetLoopEnabled(false)), to(5000), Do(Play)], vec![in_pattern(), Do(SetLoopEnabled(true))]),
            (vec![in_song(), Do(SetLoopEnabled(false)), to(5000), Do(Play)], vec![in_pattern(), Do(SetLoopEnabled(true)), to(0)]),
        ),
        (
            "after the end of a song that loops whole",
            &no_range,
            (vec![in_song(), Do(SetLoopEnabled(true)), to(20_000), Do(Play)], vec![]),
            (vec![in_song(), Do(SetLoopEnabled(true)), to(0), Do(Play)], vec![]),
        ),
        (
            "a take with a bar of count-in",
            &song,
            (vec![in_song(), to(9000), Do(SetRecording(true)), Do(PlayWithCountInBars { bars: 1 })], vec![]),
            (vec![in_song(), to(3840), Do(SetRecording(true)), Do(PlayWithCountInBars { bars: 1 })], vec![]),
        ),
        (
            "a take with beats of count-in",
            &song,
            (vec![in_song(), to(9000), Do(SetRecording(true)), Do(PlayWithCountIn { beats: 2 })], vec![]),
            (vec![in_song(), to(3840), Do(SetRecording(true)), Do(PlayWithCountIn { beats: 2 })], vec![]),
        ),
        ("a take without one", &song, (vec![in_song(), to(9000), Do(SetRecording(true)), Do(Play)], vec![]), (vec![in_song(), to(3840), Do(SetRecording(true)), Do(Play)], vec![])),
    ];
    for (what, project, past, by_hand) in &cases {
        for block in [255, 1024] {
            let (heard, at, recorded) = play(project, block, &past.0, &past.1);
            let (like, like_at, like_recorded) = play(project, block, &by_hand.0, &by_hand.1);
            assert!(peak(&like) > 0.05, "{what}: it sounds");
            let differs = heard.iter().zip(&like).position(|(a, b)| a != b);
            assert_eq!(differs, None, "{what}, blocks of {block}: the first frame that differs");
            // moved there, not come round: a pass of the loop is counted only at its end
            let passes = |at: &[Playhead]| at.iter().map(|p| (p.tick, p.loops)).collect::<Vec<_>>();
            assert_eq!(passes(&at), passes(&like_at), "{what}");
            let seeks = |s: &Script| s.0.iter().chain(&s.1).filter(|s| matches!(s, Do(SeekTick(_)))).count() as u16;
            assert_eq!(at.last().unwrap().jumps, like_at.last().unwrap().jumps + 1 + seeks(past) - seeks(by_hand), "{what}");
            assert_eq!(recorded, like_recorded, "{what}");
            assert_eq!(recorded.len(), usize::from(what.starts_with("a take")), "{what}");
        }
    }
    // with the loop off, playback goes on from where the playhead is
    let (_, at, _) = play(&song, 256, &[in_song(), Do(SetLoopEnabled(false)), to(9000), Do(Play)], &[]);
    assert!(at[0].tick > 9000 && at[1].tick > at[0].tick, "{:?}", &at[..2]);
    // from before the loop it plays up to it, then round it
    let (_, at, _) = play(&song, 256, &[in_song(), to(1920), Do(Play)], &[]);
    assert!((1921..1940).contains(&at[0].tick), "{:?}", at[0]);
    assert!(at.iter().all(|p| p.jumps == at[0].jumps && p.tick < 7680) && at.last().unwrap().loops == at[0].loops + 1);
}

#[test]
fn a_controller_reset_refused_for_room_writes_its_defaults_when_restored() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // review 6160233863 (independent review): a refused reset of all controllers was restored on
    // its own, and skipped every default whose controller had an earlier value of its own, as if
    // that controller's restore would write it, though only the reset was pending: the bend and
    // the pedal stayed. Stage of 16 (4 played a block): bend +0.5 and pedal down at 100; at 300
    // CC 2–5 fill the played quarter and a reset at 301 is refused
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(3840);
    let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    let mut controllers = vec![ctl(100, ControllerKind::PitchBend { value: 0.5 }), ctl(100, ControllerKind::Cc { cc: 64, value: 1.0 })];
    controllers.extend((2..6).map(|cc| ctl(300, ControllerKind::Cc { cc, value: 0.5 })));
    controllers.push(ctl(301, ControllerKind::Cc { cc: 121, value: 0.0 }));
    p.patterns[0].lanes[0].controllers = controllers;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(256)));
    engine.plan_mut().channels[0].processor = Box::new(EventSpy(seen.clone()));
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 40);
    let events = seen.lock().unwrap().clone();
    assert!(!events.iter().any(|(_, k)| matches!(k, EventKind::Control { cc: 121, .. })), "the reset found no room (and is never sent as such)");
    let last_bend = events.iter().rev().find_map(|(_, k)| if let EventKind::PitchBend { value } = k { Some(*value) } else { None });
    let last_pedal = events.iter().rev().find_map(|(_, k)| if let EventKind::Control { cc: 64, value } = k { Some(*value) } else { None });
    assert_eq!((last_bend, last_pedal), (Some(0.0), Some(0.0)), "its defaults written when it was restored");
}

#[test]
fn a_busy_rack_does_not_hold_back_another_racks_restore() {
    use rawdawg_project::{ControllerEvent, ControllerKind, Lane};
    use rawdawg_types::events::EventKind;
    // review 6160701540: the restore walked the controllers rack by rack and stopped at the
    // first that did not fit its rack's room: with rack A's controllers refused and pending again
    // every block, rack B's bend (after them in order) never arrived. Stage of 16 (a quarter, 4,
    // for restored values per rack): A has CC 20–24 to restore and, every block after a seek,
    // CC 30–33 fill its played quarter and new CC 20–23 values are refused; B has a bend
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(3840);
    let mut rack_b = p.channels[0].clone();
    rack_b.id = rawdawg_types::ChannelId::new();
    rack_b.instrument.id = rawdawg_types::InstanceId::new();
    let b_id = rack_b.id;
    p.channels.push(rack_b);
    let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    let mut a: Vec<ControllerEvent> = (20..25).map(|cc| ctl(10, ControllerKind::Cc { cc, value: 0.5 })).collect();
    // every 10 ticks (a block is 10.24): every block has its share of A's traffic
    for m in 0..30 {
        let t = 300 + 10 * m;
        a.extend((30..34).map(|cc| ctl(t, ControllerKind::Cc { cc, value: (m % 2) as f32 })));
        a.extend((20..24).map(|cc| ctl(t, ControllerKind::Cc { cc, value: (m % 3) as f32 / 2.0 })));
    }
    p.patterns[0].lanes[0].controllers = a;
    p.patterns[0].lanes.push(Lane { channel_id: b_id, notes: vec![], controllers: vec![ctl(10, ControllerKind::PitchBend { value: 0.5 })] });
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let seen_b = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(256)));
    engine.plan_mut().channels[1].processor = Box::new(EventSpy(seen_b.clone()));
    handle.send(EngineCommand::SeekTick(300)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 24);
    let bends: Vec<EventKind> = seen_b.lock().unwrap().iter().filter(|(_, k)| matches!(k, EventKind::PitchBend { .. })).map(|(_, k)| *k).collect();
    assert_eq!(bends.first(), Some(&EventKind::PitchBend { value: 0.5 }), "rack B's bend restored despite rack A's traffic");
}

#[test]
fn undoing_or_rolling_back_a_track_removal_keeps_the_clip_order_and_the_winning_value() {
    use rawdawg_audio_engine::schedule::Schedule;
    use rawdawg_project::{Clip, ClipContent, Command, ControllerEvent, ControllerKind, Track};
    // review 6160701540: removing a track re-added its clips at the end of the list when undone,
    // and the list's order decides, on one track, whose controller value plays at a shared moment.
    // [U, A, B]: U on another track, A and B on one track bending at 600 (B, later, wins). A batch
    // removing A then U's track, undone, gave [B, A, U]: A won. A batch that fails after them
    // rolled back the same way
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(1000);
    let ctl = |value: f32| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(600), channel: 0, kind: ControllerKind::PitchBend { value } };
    let mut b_pat = p.patterns[0].clone();
    b_pat.id = rawdawg_types::PatternId::new();
    p.patterns[0].lanes[0].controllers = vec![ctl(0.2)];
    b_pat.lanes[0].controllers = vec![ctl(0.8)];
    let (a_pat, b_pat_id) = (p.patterns[0].id, b_pat.id);
    p.patterns.push(b_pat);
    let (t1, t2) = (rawdawg_types::TrackId::new(), rawdawg_types::TrackId::new());
    // U's track above A and B's (the lower track wins a shared moment: A or B here)
    for t in [t2, t1] {
        p.tracks.push(Track { id: t, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    }
    let clip = |track, pattern_id| Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(0),
        length_ticks: Tick(1000),
        muted: false,
        content: ClipContent::Pattern { pattern_id, source_offset_ticks: Tick(0), looped: false },
    };
    let (u, a, b) = (clip(t2, a_pat), clip(t1, a_pat), clip(t1, b_pat_id));
    p.clips = vec![u.clone(), a.clone(), b.clone()];
    let order = |p: &rawdawg_project::Project| p.clips.iter().map(|c| c.id).collect::<Vec<_>>();
    let heard = |p: &rawdawg_project::Project| {
        let song = Schedule::for_song(p, &p.tempo_map().unwrap(), SampleRate(48_000)).unwrap();
        song.controllers.iter().filter(|c| c.frame == 600 * 25).map(|c| c.kind).collect::<Vec<_>>()
    };
    let before = (order(&p), heard(&p));
    assert_eq!(before.1, [ControllerKind::PitchBend { value: 0.8 }], "B wins");
    // the batch and its undo
    let inverse = Command::Batch { commands: vec![Command::RemoveClip { id: a.id }, Command::RemoveTrack { id: t2 }] }.apply(&mut p).unwrap();
    inverse.apply(&mut p).unwrap();
    assert_eq!((order(&p), heard(&p)), before, "undone: the same order, the same winner");
    // a batch failing after those two is rolled back to the same order
    let failing = Command::Batch { commands: vec![Command::RemoveClip { id: a.id }, Command::RemoveTrack { id: t2 }, Command::RemoveClip { id: rawdawg_types::ClipId::new() }] };
    assert!(failing.apply(&mut p).is_err());
    assert_eq!((order(&p), heard(&p)), before, "rolled back: the same order, the same winner");
}

#[test]
fn a_rack_that_fills_the_restore_cap_every_block_does_not_hold_back_a_later_rack() {
    use rawdawg_project::{ControllerEvent, ControllerKind, Lane};
    use rawdawg_types::events::EventKind;
    // review 6161024506: a restore that ran out of the block's writes (256) stopped, and the next
    // one started again from the first controller: rack A, filling the cap by itself (16 resets
    // of all controllers, 128 defaults, and 128 controllers of its own) and marked to restore
    // again every block (its playback over the block's budget), kept rack B's bend from ever
    // arriving. Each restore now starts where the last one stopped
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[]);
    p.patterns[0].length_ticks = Tick(3840);
    let mut rack_b = p.channels[0].clone();
    rack_b.id = rawdawg_types::ChannelId::new();
    rack_b.instrument.id = rawdawg_types::InstanceId::new();
    let b_id = rack_b.id;
    p.channels.push(rack_b);
    let ctl = |tick: i64, channel: u8, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel, kind };
    let mut a: Vec<ControllerEvent> = (0..16u8).map(|ch| ctl(10, ch, ControllerKind::Cc { cc: 121, value: 0.0 })).collect();
    let own = |tick: i64, value: f32| (0..16u8).flat_map(move |ch| (20..28u8).map(move |cc| (ch, cc))).map(move |(ch, cc)| ctl(tick, ch, ControllerKind::Cc { cc, value }));
    a.extend(own(20, 0.5));
    // after the seek, three frames of all 128 a block: over the block's 256 played controllers
    for m in 0..30 {
        for f in 0..3 {
            a.extend(own(300 + 10 * m + f, (m % 2) as f32));
        }
    }
    p.patterns[0].lanes[0].controllers = a;
    p.patterns[0].lanes.push(Lane { channel_id: b_id, notes: vec![], controllers: vec![ctl(10, 0, ControllerKind::PitchBend { value: 0.5 })] });
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    assert_eq!(engine.plan().pattern_schedule.controller_chase.len(), 16 + 128 + 1, "B's bend indexed, after A's");
    let seen_b = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(256)));
    engine.plan_mut().channels[1].processor = Box::new(EventSpy(seen_b.clone()));
    handle.send(EngineCommand::SeekTick(300)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 24);
    let bend = seen_b.lock().unwrap().iter().find_map(|(_, k)| if let EventKind::PitchBend { value } = k { Some(*value) } else { None });
    assert_eq!(bend, Some(0.5), "rack B's bend restored despite rack A filling the cap every block");
}

#[test]
fn stopping_lifts_the_pedal_a_pattern_pressed_and_play_presses_it_again() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // ADR 0012: one sustain pedal per MIDI channel, whoever presses it. A pattern that holds the
    // pedal down is stopped: its pedal must not hold the notes played live after, and Play
    // presses it again (the controllers are restored at the playhead)
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[]);
    p.patterns[0].lanes[0].controllers =
        vec![ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(0), channel: 0, kind: ControllerKind::Cc { cc: 64, value: 1.0 } }];
    let ch = p.channels[0].id;
    let plan = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    let mut live = handle.take_live_input().unwrap();
    let a = EventSource::MidiDevice(0);
    let key = |engine: &mut Engine, live: &mut rawdawg_audio_engine::LiveInputSender, id| {
        assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, id, 60, 0.9), 0));
        render_peak(engine, 256, 4);
        assert!(live.send_event(ch, TimedEvent::note_off(0, a, 0, id, 60), 0));
        render_peak(engine, 256, 400);
        render_peak(engine, 256, 4)
    };
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 8);
    assert!(key(&mut engine, &mut live, 1) > 0.01, "playing: the pattern's pedal holds the live note too (one pedal)");
    handle.send(EngineCommand::Stop).unwrap();
    render_peak(&mut engine, 256, 400);
    assert!(render_peak(&mut engine, 256, 4) < 1e-4, "stopping ends what the pedal held");
    assert!(key(&mut engine, &mut live, 2) < 1e-4, "stopped: the pattern's pedal no longer holds a live note");
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 8);
    assert!(key(&mut engine, &mut live, 3) > 0.01, "Play presses it again");
    // Stop silences the pattern's notes also while a live pedal is held (independent review:
    // the transport's cancellation is a forced release, a device's is a note off)
    let mut p = project_with_notes(&[(0, 3840, 64)]);
    p.patterns[0].lanes[0].controllers.clear();
    let ch = p.channels[0].id;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let mut live = handle.take_live_input().unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 8);
    assert!(live.send_event(ch, TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 1.0 }), 0));
    render_peak(&mut engine, 256, 4);
    handle.send(EngineCommand::Stop).unwrap();
    render_peak(&mut engine, 256, 400);
    assert!(render_peak(&mut engine, 256, 4) < 1e-4, "Stop left the pattern's note to the live pedal");
}

#[test]
fn an_edit_while_playing_does_not_lift_the_pedal_a_live_player_holds() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // independent review of ADR 0012: a plan swap (any edit while playing) restores the
    // pattern's controllers at the playhead; with one pedal per MIDI channel its pedal-up cut
    // the sustain a live player held. The pattern's pedal is up from tick 0; the player holds
    // the pedal and a note; an edit swaps the plan: the note is still held. Play and seeks
    // still restore the pedal
    let limits = EngineLimits::DEFAULT;
    let mut p = project_with_notes(&[]);
    p.patterns[0].lanes[0].controllers =
        vec![ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(0), channel: 0, kind: ControllerKind::Cc { cc: 64, value: 0.0 } }];
    let ch = p.channels[0].id;
    let first = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    // an edit that keeps the instrument: its voices and pedal carry over
    let second = compile(&p, 2, 256, &limits, &first.fingerprints, &rawdawg_audio_engine::NoAssets).unwrap();
    assert!(second.plan.channels[0].carry_over);
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(first.plan);
    let mut live = handle.take_live_input().unwrap();
    let a = EventSource::MidiDevice(0);
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 8);
    assert!(live.send_event(ch, TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 1.0 }), 0));
    assert!(live.send_event(ch, TimedEvent::note_on(0, a, 0, 1, 60, 0.9), 0));
    render_peak(&mut engine, 256, 4);
    assert!(live.send_event(ch, TimedEvent::note_off(0, a, 0, 1, 60), 0));
    render_peak(&mut engine, 256, 4);
    assert!(handle.publish_plan(second.plan).is_ok());
    // well past the 180 ms release, inside the pattern's first pass (96 000 frames: its own
    // pedal-up at tick 0 plays again at the wrap, as recorded)
    render_peak(&mut engine, 256, 60);
    assert!(render_peak(&mut engine, 256, 4) > 0.01, "the edit lifted the player's pedal");
    // a seek restores the pattern's pedal (up), also in the block of another edit: the held
    // note ends
    let third = compile(&p, 3, 256, &limits, &second.fingerprints, &rawdawg_audio_engine::NoAssets).unwrap();
    assert!(handle.publish_plan(third.plan).is_ok());
    handle.send(EngineCommand::SeekTick(10)).unwrap();
    render_peak(&mut engine, 256, 60);
    assert!(render_peak(&mut engine, 256, 4) < 1e-4, "a seek restores the pattern's pedal");
}

#[test]
fn after_an_edits_restore_a_refused_pattern_pedal_is_still_restored() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // the plan swap's restore leaves the pedal alone only while it runs: after it, a pattern
    // pedal that finds its block full is restored at the next block as any controller is. The
    // pattern presses the pedal at tick 200 (frame 5 000) and plays a note from tick 100 to 300;
    // an edit swaps the plan before, and another device fills the block of the press
    let limits = EngineLimits { max_scheduled_events_per_block: 16, ..EngineLimits::DEFAULT };
    let mut p = project_with_notes(&[(100, 200, 60)]);
    p.patterns[0].lanes[0].controllers =
        vec![ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(200), channel: 0, kind: ControllerKind::Cc { cc: 64, value: 1.0 } }];
    let ch = p.channels[0].id;
    let first = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    let second = compile(&p, 2, 256, &limits, &first.fingerprints, &rawdawg_audio_engine::NoAssets).unwrap();
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(first.plan);
    let mut live = handle.take_live_input().unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 2);
    assert!(handle.publish_plan(second.plan).is_ok());
    render_peak(&mut engine, 256, 2);
    // the press is due in block 19 (frames 4 864..5 120): fill that block's stage
    render_peak(&mut engine, 256, 15);
    let b = EventSource::MidiDevice(1);
    for _ in 0..16 {
        assert!(live.send_event(ch, TimedEvent::new(0, b, 0, EventKind::PitchBend { value: 0.0 }), 0));
    }
    // the note ends at tick 300 (frame 7 500) and, unheld, is silent 180 ms later (frame 16 140,
    // block 63); the restored pedal holds it. Checked in blocks 66..70, inside the pattern's
    // first pass (its loop wrap would restore the pedal anyway)
    render_peak(&mut engine, 256, 47);
    assert!(render_peak(&mut engine, 256, 4) > 0.01, "the pattern's pedal was lost after the edit's restore");
}

#[test]
fn a_recording_holds_the_live_events_of_its_blocks_and_no_state_from_before() {
    use rawdawg_project::{ControllerEvent, ControllerKind};
    use rawdawg_types::events::EventKind;
    // the recorder captures events, not inferred state (owner decision on review 6180048666,
    // ADR 0012): a pedal pressed before Rec and held through the recording's start and its loop
    // wrap puts nothing on the record queue; its lift, played while recording, is the one event.
    // The pattern (3 840 ticks, 96 000 frames) lifts its own pedal at tick 0: the snapshot this
    // replaces reported the live pedal down at a block-aligned wrap, before that lift played
    let limits = EngineLimits::DEFAULT;
    let a = EventSource::MidiDevice(0);
    let mut p = project_with_notes(&[]);
    p.patterns[0].lanes[0].controllers =
        vec![ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(0), channel: 0, kind: ControllerKind::Cc { cc: 64, value: 0.0 } }];
    let ch = p.channels[0].id;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let mut live = handle.take_live_input().unwrap();
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 9);
    assert!(live.send_event(ch, TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 1.0 }), 2_500));
    render_peak(&mut engine, 256, 351);
    // armed at frame 92 160: recording starts with the next block and wraps at 96 000
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    assert!(live.send_event(ch, TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 0.0 }), 96_000 + 17_500));
    render_peak(&mut engine, 256, 200);
    handle.send(EngineCommand::SetRecording(false)).unwrap();
    render_peak(&mut engine, 256, 2);
    let recorded: Vec<rawdawg_audio_engine::Recorded> = std::iter::from_fn(|| handle.poll_record()).collect();
    assert!(matches!(recorded.first(), Some(rawdawg_audio_engine::Recorded::Start { frame: 92_160, .. })), "{:?}", recorded.first());
    assert!(matches!(recorded.last(), Some(rawdawg_audio_engine::Recorded::End { .. })), "{:?}", recorded.last());
    let events: Vec<(i64, EventKind)> = recorded
        .iter()
        .filter_map(|r| match r {
            rawdawg_audio_engine::Recorded::Event(ev) => Some((ev.frame, ev.event.kind)),
            _ => None,
        })
        .collect();
    assert_eq!(events, vec![(17_500, EventKind::Control { cc: 64, value: 0.0 })], "the lift played while recording, where it sounded after the wrap; nothing else");
    assert_eq!(recorded.len(), 3, "a start, that event, an end: {recorded:?}");
}

#[test]
fn a_parameter_write_in_the_block_of_a_panic_is_applied() {
    // independent review of 6180048666: a panic of every source purges the block's stage of
    // everything but releases, and a parameter write staged in that block (a knob moved as
    // Escape is pressed, a mapped controller) went with it, uncounted: the processor kept the
    // old value under the new one the UI shows
    let (mut engine, mut handle, _live, _ch) = live_rig(256);
    render_peak(&mut engine, 256, 1);
    let instance = engine.plan().channels[0].instance_id;
    let id = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    handle.send(EngineCommand::Param { instance, id, value: 0.9 }).unwrap();
    render_peak(&mut engine, 256, 1);
    handle.send(EngineCommand::Param { instance, id, value: 0.1 }).unwrap();
    handle.send(EngineCommand::Panic { source: None }).unwrap();
    render_peak(&mut engine, 256, 1);
    let got = engine.plan_mut().channels[0].processor.param(id).expect("the synth has a master gain");
    assert!((got - 0.1).abs() < 1e-4, "the write before the panic was dropped with it: {got}");
}

#[test]
fn stop_with_more_racks_than_the_stage_holds_does_not_cut_the_notes_of_every_later_block() {
    // independent review of 6180048666: the live engine's stage has one list per mixer channel
    // the limits allow (128), a project may have more rack channels (up to the processing
    // nodes, 512), and a plan handed to the running engine does not grow the stage. Stop's
    // release of the transport's notes could not be staged on the racks past the stage, was
    // owed, and was owed again every block for good: an all-notes-off at the start of every
    // block from then on, on every rack. Here the stage holds as many racks as the project has
    // mixer channels, and the project has one rack more
    let mut p = project_with_notes(&[(0, 1920, 60)]);
    for _ in 0..p.mixer.channels.len() {
        let mut more = p.channels[0].clone();
        more.id = rawdawg_types::ChannelId::new();
        more.instrument = rawdawg_project::Instance::native("native.synth", serde_json::Value::Null);
        for pat in &mut p.patterns {
            pat.lanes.push(rawdawg_project::Lane { channel_id: more.id, notes: vec![], controllers: vec![] });
        }
        p.channels.push(more);
    }
    rawdawg_project::validate(&p).unwrap();
    let limits = EngineLimits { max_mixer_channels: p.mixer.channels.len() as u32, ..EngineLimits::DEFAULT };
    assert!(limits.is_valid() && (limits.max_mixer_channels as usize) < p.channels.len(), "more racks than the stage holds");
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    // handed over as the app does (no `install_plan`, which grows the stage off the audio thread)
    assert!(handle.publish_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan).is_ok());
    render_peak(&mut engine, 256, 1);
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 20);
    handle.send(EngineCommand::Stop).unwrap();
    render_peak(&mut engine, 256, 100);
    handle.send(EngineCommand::Play).unwrap();
    render_peak(&mut engine, 256, 2);
    // the note (2 s long) sounds on, well past the attack: not released at every block's start
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut quiet = 0;
    for _ in 0..120 {
        engine.render_block(&mut l, &mut r);
        if l.iter().fold(0.0f32, |m, s| m.max(s.abs())) < 1e-3 {
            quiet += 1;
        }
    }
    assert_eq!(quiet, 0, "the first rack's note was cut after Stop: {quiet} silent blocks of 120");
}

/// Issue 38, review 6185093348: every parameter change the engine takes in one block reaches
/// the processor in the order it was sent, whichever way it was sent. Changes of the synth's
/// Master from the mouse (`Live`, as the synth panel sends them) and from a mapped controller or
/// a retry (`Param`) are queued while the callback is late: the one sent last is what plays.
#[test]
fn parameter_changes_taken_in_one_block_apply_in_the_order_they_were_sent() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[(0, 3600, 48)]);
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
    let mouse =
        |db: f64| EngineCommand::Live { channel: p.channels[0].id, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: master, value: d.to_normalized(db) }) };
    let mapped = |db: f64| EngineCommand::Param { instance: p.channels[0].instrument.id, id: master, value: d.to_normalized(db) };
    let level_after = |changes: Vec<EngineCommand>| {
        let limits = EngineLimits::DEFAULT;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        assert!(handle.send(EngineCommand::Play).is_ok());
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            l.clone()
        };
        for _ in 0..20 {
            block(&mut engine);
        }
        // all taken by the next block
        for cmd in changes {
            assert!(handle.send(cmd).is_ok());
        }
        let out: Vec<f32> = (0..200).flat_map(|_| block(&mut engine)).collect();
        rms(&out[100 * 256..])
    };
    let mapped_last = level_after(vec![mouse(-3.0), mouse(-6.0), mapped(-60.0)]);
    assert!(mapped_last < 1e-3, "the mapped −60 dB, sent last, plays: {mapped_last}");
    let mouse_last = level_after(vec![mouse(-3.0), mapped(-6.0), mouse(-60.0)]);
    assert!(mouse_last < 1e-3, "the mouse's −60 dB, sent last, plays: {mouse_last}");
    let loud_last = level_after(vec![mouse(-60.0), mouse(-60.0), mapped(-3.0)]);
    assert!(loud_last > 0.02, "the mapped −3 dB, sent last, plays: {loud_last}");
    // review 6185392784: other sources and MIDI channels sort differently at one frame; the
    // order sent still decides
    let device = |db: f64| EngineCommand::Live {
        channel: p.channels[0].id,
        event: TimedEvent::new(0, EventSource::MidiDevice(0), 3, EventKind::Param { id: master, value: d.to_normalized(db) }),
    };
    let after_device = level_after(vec![device(-6.0), mapped(-60.0)]);
    assert!(after_device < 1e-3, "the mapped −60 dB, sent after a device's change, plays: {after_device}");
    let device_last = level_after(vec![mapped(-6.0), mouse(-3.0), device(-60.0)]);
    assert!(device_last < 1e-3, "the device's −60 dB, sent last, plays: {device_last}");
}

/// Issue 38, review 6185093348: a key's release the engine has no room to keep while a plan
/// waits does not leave the key sounding. With a plan that carries the synth over waiting for a
/// retirement slot, the queue of commands waiting for it is filled, then the key is released:
/// once the plan is in, the carried synth is silent.
#[test]
fn a_release_arriving_when_the_commands_waiting_for_a_plan_are_full_still_ends_the_key() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let on = EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 60, 0.9) };
    let (mut engine, mut handle, _) = engine_with_a_waiting_plan_that_adds_a_channel(&p, vec![on]);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        rms(&l)
    };
    for _ in 0..10 {
        block(&mut engine);
    }
    assert!(block(&mut engine) > 0.02, "the key sounds");
    // parameter changes after the waiting plan, as many as can wait for it, then the release
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
    let change = EngineCommand::Live { channel: key, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: master, value: d.default_normalized }) };
    let waiting = EngineLimits::DEFAULT.max_control_messages_per_queue as usize;
    let batch = rawdawg_audio_engine::engine::MAX_INPUTS_PER_BLOCK;
    for sent in (0..waiting).step_by(batch) {
        for _ in sent..(sent + batch).min(waiting) {
            assert!(handle.send(change.clone()).is_ok());
        }
        block(&mut engine);
    }
    assert_eq!(engine.status().dropped_events.get(), 0, "every change waits");
    assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 1, 60) }).is_ok());
    block(&mut engine);
    assert_eq!(engine.status().dropped_events.get(), 1, "the release had no room to wait (counted)");
    assert!(handle.collect_retired() > 0);
    let out: Vec<f32> = (0..100).map(|_| block(&mut engine)).collect();
    assert!(out[90..].iter().all(|&x| x < 1e-4), "the key ended: {:?}", &out[90..]);
}

/// Issue 38, review 6185093348: a panic cancels the keys of its source still waiting for their
/// plan, never their releases. A key's note-off waiting for a plan, then a panic of its source:
/// the note-off still reaches the synth once the plan is in (a hosted plugin's note ends only by
/// it; the recorder hears what the processors get).
#[test]
fn a_panic_keeps_the_releases_waiting_for_their_plan() {
    use rawdawg_audio_engine::commands::Recorded;
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let before = vec![
        EngineCommand::SetRecording(true),
        EngineCommand::Play,
        EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 60, 0.9) },
    ];
    let (mut engine, mut handle, _) = engine_with_a_waiting_plan_that_adds_a_channel(&p, before);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 1, 60) }).is_ok());
    assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::TypingKeyboard) }).is_ok());
    engine.render_block(&mut l, &mut r);
    assert!(handle.collect_retired() > 0);
    for _ in 0..4 {
        engine.render_block(&mut l, &mut r);
    }
    let kinds: Vec<EventKind> = std::iter::from_fn(|| handle.poll_record())
        .filter_map(|r| match r {
            Recorded::Event(e) => Some(e.event.kind),
            _ => None,
        })
        .collect();
    let off = kinds.iter().position(|k| matches!(k, EventKind::NoteOff { note_id: 1, .. }));
    let panic = kinds.iter().position(|k| matches!(k, EventKind::AllNotesOff { .. }));
    assert!(matches!((panic, off), (Some(a), Some(b)) if a < b), "the panic's release, then the waiting note-off: {kinds:?}");
}

/// Review 6378680775 (2): device A holds C4 on a rack; a plan is published and cannot be
/// installed yet, and the commands sent after it fill the queue of commands waiting for it.
/// Device B then sends All Sound Off (CC 120) on C4's MIDI channel: the full queue has no room for
/// it, and the CC 120 is owed to its rack instead, for the plan it was sent after. It waits for
/// that plan, then ends A's C4 (it was dropped: C4 sounded on). Device C's E4, queued for the plan
/// before the CC 120, is one it ends: it never starts.
/// Review 6379441534 (2): A also holds the sustain pedal down, and A's Reset All Controllers (CC
/// 121) is queued for the plan before the CC 120. The CC 120 ends notes, not controller state: the
/// reset stays queued and lifts the pedal (it was dropped with E4, and a note A played after the
/// swap sustained past its key-up). Review 6381333743 (2): the same with the reset sent by B, the
/// sender of the CC 120: the CC 120 is owed, not dropped, so B is not cancelled, and its reset stays
/// queued too (the cancellation of B dropped it, and lifted only B's pedals: A's held on).
/// Review 6381624428 (2): A's F4, queued for the plan before the CC 120 but timed for stream frame
/// 130 000, long after the plan is in and the CC 120 has played, is not one it ends: it plays at
/// its time (it was dropped with E4 for its place in the queue).
#[test]
fn all_sound_off_refused_by_a_full_plan_fence_ends_its_channels_notes_with_that_plan() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    for reset_by in [a, b] {
        let what = format!("the reset sent by {reset_by:?}");
        let a_pedal = EngineCommand::Live { channel: key, event: TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value: 1.0 }) };
        let a_on = EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, a, 0, 1, 60, 0.9) };
        let (mut engine, mut handle, _) = engine_with_a_waiting_plan_that_adds_a_channel(&p, vec![a_pedal, a_on]);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        // (the helper rendered five blocks)
        let rendered = std::cell::Cell::new(5 * 256u64);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            rendered.set(rendered.get() + 256);
            rms(&l)
        };
        // the queue of commands waiting for the plan, filled (parameter changes: they end no note)
        let fence = EngineLimits::DEFAULT.max_control_messages_per_queue as usize;
        let change = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: rawdawg_types::ParamId(rawdawg_synthesizer::params::VOICE_MODE), value: 0.0 });
        assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::MidiDevice(2), 0, 1, 64, 0.9) }).is_ok());
        assert!(handle.send(EngineCommand::LiveAt { channel: key, event: TimedEvent::note_on(0, a, 0, 3, 65, 0.9), stream_frame: 130_000 }).is_ok());
        assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::new(0, reset_by, 0, EventKind::Control { cc: 121, value: 0.0 }) }).is_ok());
        for i in 0..fence / 1024 {
            for _ in 0..1024 - 3 * usize::from(i == 0) {
                assert!(handle.send(EngineCommand::Live { channel: key, event: change }).is_ok());
            }
            block(&mut engine);
        }
        assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::new(0, b, 0, EventKind::Control { cc: 120, value: 0.0 }) }).is_ok());
        let dropped = engine.status().dropped_events.get();
        let waiting: Vec<f32> = (0..8).map(|_| block(&mut engine)).collect();
        assert_eq!(engine.status().dropped_events.get(), dropped, "{what}: the CC 120 is owed, not dropped");
        assert!(waiting.iter().all(|&x| x > 0.02), "{what}: it waits for its plan: C4 sounds on until then: {waiting:?}");
        // the app collects retired plans: the plan goes in, and the CC 120 with it
        assert!(handle.collect_retired() > 0);
        let tail: Vec<f32> = (0..20).map(|_| block(&mut engine)).collect();
        assert!(tail[10..].iter().all(|&x| x < 1e-4), "{what}: the CC 120 ended A's C4, and C's E4 never started: {:?}", &tail[10..]);
        // a note A plays now ends at its key-up: the reset lifted the pedal
        assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, a, 0, 2, 62, 0.9) }).is_ok());
        let played: Vec<f32> = (0..20).map(|_| block(&mut engine)).collect();
        assert!(played.iter().any(|&x| x > 0.02), "{what}: D4 plays");
        assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_off(0, a, 0, 2, 62) }).is_ok());
        let after: Vec<f32> = (0..400).map(|_| block(&mut engine)).collect();
        assert!(after[380..].iter().all(|&x| x < 1e-4), "{what}: D4 ends after its key-up, no pedal holding it: {:?}", &after[380..]);
        assert!(rendered.get() < 129_000, "{what}: (F4 is still to come: {})", rendered.get());
        while rendered.get() < 130_048 {
            block(&mut engine);
        }
        let f4: Vec<f32> = (0..20).map(|_| block(&mut engine)).collect();
        assert!(f4.iter().any(|&x| x > 0.02), "{what}: A's F4, due after the CC 120, plays at its time: {f4:?}");
    }
}

/// Issue 38, review 6185093348: a live event reaches the graph that was current when it was
/// sent, even when the engine reads it after a later plan: a key queued behind a full block of
/// commands for a synth that the next plan replaces on its channel does not start on the
/// replacement, while a release queued the same way still ends the key on a synth that plan
/// carries over.
#[test]
fn a_key_read_after_a_later_plan_reaches_only_the_processor_it_was_sent_to() {
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let on = EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 60, 0.9) };
    let off = EngineCommand::Live { channel: key, event: TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, 1, 60) };
    // plan A, a full block of commands, `cmd`, then plan B (`next`): the engine installs A and
    // takes the full block, then installs B before it reads `cmd`
    let tail_after = |sounding: bool, cmd: EngineCommand, next: &Project| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        let first = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
        let live = first.fingerprints.clone();
        assert!(handle.publish_plan(first.plan).is_ok());
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            rms(&l)
        };
        if sounding {
            assert!(handle.send(on.clone()).is_ok());
        }
        for _ in 0..10 {
            block(&mut engine);
        }
        assert!(handle.publish_plan(compile(&p, 2, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap().plan).is_ok());
        for _ in 0..rawdawg_audio_engine::engine::MAX_INPUTS_PER_BLOCK {
            assert!(handle.send(EngineCommand::SetMetronome(false)).is_ok());
        }
        assert!(handle.send(cmd).is_ok());
        assert!(handle.publish_plan(compile(next, 3, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap().plan).is_ok());
        let out: Vec<f32> = (0..100).map(|_| block(&mut engine)).collect();
        assert_eq!(engine.plan().revision, 3);
        out[90..].iter().copied().fold(0.0f32, f32::max)
    };
    let mut replaced = p.clone();
    replaced.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { name: "replacement".into(), ..Default::default() }).unwrap();
    let on_replacement = tail_after(false, on.clone(), &replaced);
    assert!(on_replacement < 1e-4, "the replacement does not play the key sent to the synth it replaced: {on_replacement}");
    let released = tail_after(true, off.clone(), &p);
    assert!(released < 1e-4, "the carried synth's key ended: {released}");
}

/// Issue 38, review 6185392784: a live reset or all-notes-off changes nothing unless it reaches
/// its channel, and there it cancels only what was sent before it. A reset held for a synth that
/// the next plan replaces is dropped without cancelling the note held for the replacement; a
/// reset that does play leaves the note sent after it, and the note held for another channel.
#[test]
fn a_held_reset_cancels_only_what_was_sent_before_it_to_the_channel_it_reaches() {
    use rawdawg_types::events::EventKind;
    let two = project_with_two_strips();
    let (key, other) = (two.channels[0].id, two.channels[1].id);
    let limits = EngineLimits::DEFAULT;
    // `ends` held for `key`, due in 4 blocks; then (with `replace`, a plan that replaces the
    // synth of `key`), a note for `key` due a block after it; the levels of both channels after.
    // With `direct`, the note for `key` comes from a device on the direct route instead, sent
    // just before `ends` (that route has no place in the command stream: no plan drops it)
    let levels = |ends: EventKind, replace: bool, direct: bool| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        let first = compile(&two, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
        let live = first.fingerprints.clone();
        assert!(handle.publish_plan(first.plan).is_ok());
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        engine.render_block(&mut l, &mut r);
        let start = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 256;
        let due = start + 4 * 256;
        if direct {
            let mut device = handle.take_live_input().unwrap();
            assert!(device.send_event(key, TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 60, 0.9), due + 256));
        }
        // a note for the other channel, sent before the reset and due after it
        assert!(handle.send(EngineCommand::LiveAt { channel: other, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 2, 64, 0.9), stream_frame: due + 256 }).is_ok());
        assert!(handle.send(EngineCommand::LiveAt { channel: key, event: TimedEvent::new(0, EventSource::TypingKeyboard, 0, ends), stream_frame: due }).is_ok());
        engine.render_block(&mut l, &mut r);
        if replace {
            let mut next = two.clone();
            next.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { name: "replacement".into(), ..Default::default() }).unwrap();
            let plan = compile(&next, 2, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap().plan;
            assert!(!plan.channels[0].carry_over);
            assert!(handle.publish_plan(plan).is_ok());
            engine.render_block(&mut l, &mut r);
            assert_eq!(engine.plan().revision, 2);
        }
        if !direct {
            assert!(
                handle.send(EngineCommand::LiveAt { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 60, 0.9), stream_frame: due + 256 }).is_ok()
            );
        }
        let mut stems = (0.0f32, 0.0f32);
        engine.enable_stems();
        for _ in 0..40 {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
        }
        let ids = engine.mixer_ids();
        let level = |engine: &Engine, ch: usize| {
            let strip = two.channels[ch].mixer_id;
            let index = ids.iter().position(|m| *m == strip).unwrap();
            engine.stem(index, 256).map_or(0.0, |(l, _)| rms(l))
        };
        stems.0 = level(&engine, 0);
        stems.1 = level(&engine, 1);
        stems
    };
    for ends in [EventKind::Reset, EventKind::AllNotesOff { source: Some(EventSource::TypingKeyboard) }, EventKind::AllNotesOff { source: None }] {
        let (key_level, other_level) = levels(ends, true, false);
        assert!(key_level > 0.02, "{ends:?} for the replaced synth leaves the replacement's note: {key_level}");
        assert!(other_level > 0.02, "{ends:?} for one channel leaves another's note: {other_level}");
        let (key_level, other_level) = levels(ends, false, false);
        assert!(key_level > 0.02, "{ends:?} leaves the note sent after it: {key_level}");
        assert!(other_level > 0.02, "{ends:?} for one channel leaves another's note: {other_level}");
    }
    // dropped for the replaced synth, a reset changes nothing, not even what was sent before it
    for ends in [EventKind::Reset, EventKind::AllNotesOff { source: None }] {
        let (key_level, _) = levels(ends, true, true);
        assert!(key_level > 0.02, "{ends:?} for the replaced synth leaves the device's note held for its channel: {key_level}");
    }
}

/// Issue 38, review 6186277358: a live reset or all-notes-off cancels the notes sent before it
/// only when it is admitted. With a 64-event stage, a note is held for a later block, then 64
/// parameter changes fill the synth's stage and a reset follows: the reset is dropped (counted)
/// and the held note still plays. An all-notes-off with no room is owed as its source's release
/// (never dropped), so it cancels the held note; a reset with room does too.
#[test]
fn a_reset_with_no_room_changes_nothing_and_an_owed_all_notes_off_still_cancels_the_held_note() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let mut limits = EngineLimits::DEFAULT;
    limits.max_scheduled_events_per_block = 64;
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
    // (dropped events, level once the held note is due) after `ends`, sent behind `fill`
    // parameter changes in the block before the note is due
    let after = |ends: EventKind, fill: usize| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            rms(&l)
        };
        block(&mut engine);
        let due = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 4 * 256;
        assert!(handle.send(EngineCommand::LiveAt { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 60, 0.9), stream_frame: due }).is_ok());
        block(&mut engine);
        for _ in 0..fill {
            assert!(handle.send(EngineCommand::Param { instance: p.channels[0].instrument.id, id: master, value: d.default_normalized }).is_ok());
        }
        assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::new(0, EventSource::TypingKeyboard, 0, ends) }).is_ok());
        block(&mut engine);
        let dropped = engine.status().dropped_events.get();
        let out: Vec<f32> = (0..40).map(|_| block(&mut engine)).collect();
        (dropped, out[30..].iter().copied().fold(0.0f32, f32::max))
    };
    let (dropped, level) = after(EventKind::Reset, 64);
    assert_eq!(dropped, 1, "the reset had no room (counted)");
    assert!(level > 0.02, "the dropped reset left the held note: {level}");
    let (dropped, level) = after(EventKind::AllNotesOff { source: Some(EventSource::TypingKeyboard) }, 64);
    assert_eq!(dropped, 1, "the all-notes-off had no room (counted, owed)");
    assert!(level < 1e-4, "the owed all-notes-off cancelled the held note: {level}");
    let (dropped, level) = after(EventKind::Reset, 0);
    assert_eq!(dropped, 0);
    assert!(level < 1e-4, "a reset with room cancelled the held note: {level}");
}

/// A project with no notes and two synth channels, each on a strip of its own (their levels
/// are read apart through the engine's stems; see [`strip_level`]).
fn project_with_two_strips() -> Project {
    let mut two = project_with_notes(&[]);
    let mut other = two.channels[0].clone();
    other.id = rawdawg_types::ChannelId::new();
    other.instrument.id = rawdawg_types::InstanceId::new();
    other.name = "Other".into();
    let mut strip = two.mixer.channels.iter().find(|m| m.id == two.channels[0].mixer_id).unwrap().clone();
    strip.id = rawdawg_types::MixerChannelId::new();
    strip.name = "Other".into();
    strip.output_id = Some(two.mixer.master_id);
    other.mixer_id = strip.id;
    two.mixer.channels.push(strip);
    two.channels.push(other);
    rawdawg_project::validate(&two).unwrap();
    two
}

/// The level of channel `ch`'s strip in the last block (stems enabled).
fn strip_level(engine: &Engine, p: &Project, ch: usize) -> f32 {
    let index = engine.mixer_ids().iter().position(|m| *m == p.channels[ch].mixer_id).unwrap();
    engine.stem(index, 256).map_or(0.0, |(l, _)| rms(l))
}

/// Issue 38, review 6186630301: a channel's all-notes-off ends that channel's notes only, also
/// when its block's stage is full. With a 64-event stage, a note sounds on each of two channels
/// from the typing keyboard; channel A's stage is filled, then A's all-notes-off for that
/// source follows. Filled with the source's own note-ons, the all-notes-off has their room (it
/// cancels them: none of them sounds); filled with parameter changes, it is owed to channel A
/// for the next block. Either way A falls silent and B's note sounds on. A note another source
/// sends to A after an all-notes-off of every source owed there waits for it, and plays.
#[test]
fn a_channels_all_notes_off_with_a_full_stage_ends_that_channels_notes_only() {
    use rawdawg_types::events::EventKind;
    let two = project_with_two_strips();
    let (a, b) = (two.channels[0].id, two.channels[1].id);
    let mut limits = EngineLimits::DEFAULT;
    limits.max_scheduled_events_per_block = 64;
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
    // (A's level in the block that takes the all-notes-off, A's and B's levels later)
    let levels = |fill: &dyn Fn(u32) -> EngineCommand, ends: Option<EventSource>, after: Option<EngineCommand>| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&two, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        engine.enable_stems();
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
        };
        assert!(handle.send(EngineCommand::Live { channel: a, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 60, 0.9) }).is_ok());
        assert!(handle.send(EngineCommand::Live { channel: b, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 2, 64, 0.9) }).is_ok());
        for _ in 0..10 {
            block(&mut engine);
        }
        let before = strip_level(&engine, &two, 0);
        assert!(before > 0.02 && strip_level(&engine, &two, 1) > 0.02, "both notes sound");
        for k in 0..64 {
            assert!(handle.send(fill(k)).is_ok());
        }
        assert!(handle.send(EngineCommand::Live { channel: a, event: TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::AllNotesOff { source: ends }) }).is_ok());
        if let Some(cmd) = after {
            assert!(handle.send(cmd).is_ok());
        }
        block(&mut engine);
        let during = strip_level(&engine, &two, 0) / before;
        for _ in 0..40 {
            block(&mut engine);
        }
        (during, strip_level(&engine, &two, 0), strip_level(&engine, &two, 1))
    };
    let typing = Some(EventSource::TypingKeyboard);
    let notes = |k: u32| EngineCommand::Live { channel: a, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 100 + k, 30 + (k % 60) as u8, 0.9) };
    let (during, on_a, on_b) = levels(&notes, typing, None);
    assert!(during < 1.05, "the cancelled notes never sounded: A at {during} of its level before");
    assert!(on_a < 1e-4, "the all-notes-off took the room of the notes it cancelled: A is silent ({on_a})");
    assert!(on_b > 0.02, "B's note sounds on: {on_b}");
    let params = |_| EngineCommand::Live { channel: a, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: master, value: d.default_normalized }) };
    let (_, on_a, on_b) = levels(&params, typing, None);
    assert!(on_a < 1e-4, "the all-notes-off owed to A ended A's note: {on_a}");
    assert!(on_b > 0.02, "B's note sounds on: {on_b}");
    let later = EngineCommand::Live { channel: a, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 7, 67, 0.9) };
    let (_, on_a, on_b) = levels(&params, None, Some(later));
    assert!(on_a > 0.02, "the note sent to A after the owed all-notes-off plays: {on_a}");
    assert!(on_b > 0.02, "B's note sounds on: {on_b}");
}

/// Issue 38, review 6186630301: a release owed to a channel reaches only the processor it was
/// sent to. A's all-notes-off is owed (its stage is full), then a plan that replaces A's synth
/// is installed before the next block: the release is not delivered to the replacement (the
/// recorder, which hears what the processors get, does not get it).
#[test]
fn a_release_owed_to_a_replaced_synth_is_not_delivered_to_its_replacement() {
    use rawdawg_audio_engine::commands::Recorded;
    use rawdawg_types::events::EventKind;
    let two = project_with_two_strips();
    let a = two.channels[0].id;
    let mut limits = EngineLimits::DEFAULT;
    limits.max_scheduled_events_per_block = 64;
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
    let delivered = |replace: bool| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        let first = compile(&two, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
        let live = first.fingerprints.clone();
        assert!(handle.publish_plan(first.plan).is_ok());
        assert!(handle.send(EngineCommand::SetRecording(true)).is_ok());
        assert!(handle.send(EngineCommand::Play).is_ok());
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        for _ in 0..4 {
            engine.render_block(&mut l, &mut r);
        }
        for _ in 0..64 {
            assert!(
                handle
                    .send(EngineCommand::Live { channel: a, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: master, value: d.default_normalized }) })
                    .is_ok()
            );
        }
        assert!(
            handle
                .send(EngineCommand::Live {
                    channel: a,
                    event: TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::AllNotesOff { source: Some(EventSource::TypingKeyboard) })
                })
                .is_ok()
        );
        engine.render_block(&mut l, &mut r);
        let next = if replace {
            let mut next = two.clone();
            next.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { name: "replacement".into(), ..Default::default() }).unwrap();
            next
        } else {
            two.clone()
        };
        let plan = compile(&next, 2, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap().plan;
        assert_eq!(plan.channels[0].carry_over, !replace);
        assert!(handle.publish_plan(plan).is_ok());
        for _ in 0..4 {
            engine.render_block(&mut l, &mut r);
        }
        assert_eq!(engine.plan().revision, 2);
        std::iter::from_fn(|| handle.poll_record()).any(|r| matches!(r, Recorded::Event(e) if matches!(e.event.kind, EventKind::AllNotesOff { .. })))
    };
    assert!(delivered(false), "owed to a synth the plan carries over, it is delivered");
    assert!(!delivered(true), "owed to a synth the plan replaced, it is not");
}

/// Issue 38, review 6187303019: a channel's all-notes-off of every source, owed because its
/// stage is full, is not taken away by a later panic of the source that sent it: that panic
/// releases only its own notes, and the owed release still ends the typing keyboard's note.
#[test]
fn a_source_panic_keeps_an_owed_all_notes_off_of_every_source() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let mut limits = EngineLimits::DEFAULT;
    limits.max_scheduled_events_per_block = 64;
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        rms(&l)
    };
    assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 60, 0.9) }).is_ok());
    for _ in 0..10 {
        block(&mut engine);
    }
    assert!(block(&mut engine) > 0.02, "the typing note sounds");
    for _ in 0..64 {
        assert!(
            handle
                .send(EngineCommand::Live { channel: key, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: master, value: d.default_normalized }) })
                .is_ok()
        );
    }
    assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None }) }).is_ok());
    assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::Mouse) }).is_ok());
    let out: Vec<f32> = (0..40).map(|_| block(&mut engine)).collect();
    assert!(out[30..].iter().all(|&x| x < 1e-4), "the owed release ended the typing note: {:?}", &out[30..]);
}

/// Issue 38, review 6194723090: a panic of every source ends what was sent before it, all-notes-
/// off held for later included, and leaves what was sent after it alone. An all-notes-off of
/// every source is held for a later block, then a panic of every source and a new typing note
/// follow: the note sounds on past the time the old release was due.
#[test]
fn a_panic_of_every_source_drops_a_held_all_notes_off_so_a_later_note_plays_on() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        rms(&l)
    };
    block(&mut engine);
    let due = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 6 * 256;
    let ends = TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::AllNotesOff { source: None });
    assert!(handle.send(EngineCommand::LiveAt { channel: key, event: ends, stream_frame: due }).is_ok());
    block(&mut engine);
    assert!(handle.send(EngineCommand::Panic { source: None }).is_ok());
    assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 60, 0.9) }).is_ok());
    let out: Vec<f32> = (0..30).map(|_| block(&mut engine)).collect();
    assert!(out[10..].iter().all(|&x| x > 0.02), "the note played after the panic sounds on: {:?}", &out[10..]);
}

/// Issue 38, review 6195053853: a panic of one source keeps a held release of every source (it
/// still ends the other sources' notes), and what that source plays after the panic is not
/// ended by it. A typing note sounds on A; a mouse-sent all-notes-off of every source is held
/// for a later block; a mouse panic follows, and (or not) a new mouse note: the typing note
/// ends when the release is due, the new mouse note plays on.
#[test]
fn a_release_kept_through_a_source_panic_ends_the_older_notes_but_not_the_sources_new_one() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let tail_after = |new_note: bool| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            rms(&l)
        };
        assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 48, 0.9) }).is_ok());
        for _ in 0..10 {
            block(&mut engine);
        }
        let due = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 6 * 256;
        let ends = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None });
        assert!(handle.send(EngineCommand::LiveAt { channel: key, event: ends, stream_frame: due }).is_ok());
        block(&mut engine);
        assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::Mouse) }).is_ok());
        if new_note {
            assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 2, 72, 0.9) }).is_ok());
        }
        let out: Vec<f32> = (0..40).map(|_| block(&mut engine)).collect();
        out[30..].to_vec()
    };
    let without = tail_after(false);
    assert!(without.iter().all(|&x| x < 1e-4), "the kept release ended the older typing note: {without:?}");
    let with = tail_after(true);
    assert!(with.iter().all(|&x| x > 0.02), "the mouse note played after the panic sounds on: {with:?}");
}

/// Issue 38, review 6195474097: the boundary of a source's panic holds for a kept release still
/// waiting for its plan too. A typing note sounds on A; a plan is waiting; a mouse-sent
/// all-notes-off of every source for A (due a few blocks later) waits for it; a mouse panic
/// follows, and (or not) a new mouse note. Once the plan is in, the release ends the typing note
/// and the mouse note plays on.
#[test]
fn a_release_waiting_for_its_plan_through_a_source_panic_spares_the_sources_new_note() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let tail_after = |new_note: bool| {
        let on = EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 48, 0.9) };
        let (mut engine, mut handle, _) = engine_with_a_waiting_plan_that_adds_a_channel(&p, vec![on]);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            rms(&l)
        };
        for _ in 0..4 {
            block(&mut engine);
        }
        assert!(block(&mut engine) > 0.02, "the typing note sounds");
        let due = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 8 * 256;
        let ends = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None });
        assert!(handle.send(EngineCommand::LiveAt { channel: key, event: ends, stream_frame: due }).is_ok());
        assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::Mouse) }).is_ok());
        if new_note {
            assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 2, 72, 0.9) }).is_ok());
        }
        block(&mut engine);
        block(&mut engine);
        assert!(handle.collect_retired() > 0, "the plan goes in");
        let out: Vec<f32> = (0..40).map(|_| block(&mut engine)).collect();
        out[30..].to_vec()
    };
    let without = tail_after(false);
    assert!(without.iter().all(|&x| x < 1e-4), "the kept release ended the typing note: {without:?}");
    let with = tail_after(true);
    assert!(with.iter().all(|&x| x > 0.02), "the mouse note played after the panic sounds on: {with:?}");
}

/// Issue 38, review 6195474097: a source's panic does not move the releases it kept. Two
/// mouse-sent all-notes-off of every source are held for A (in 4 and in 16 blocks), then a mouse
/// panic: the typing note on A ends at the first one, not at the second.
#[test]
fn releases_kept_through_a_source_panic_keep_their_times() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        rms(&l)
    };
    assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 48, 0.9) }).is_ok());
    for _ in 0..10 {
        block(&mut engine);
    }
    let start = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 256;
    let ends = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None });
    for at in [start + 4 * 256, start + 16 * 256] {
        assert!(handle.send(EngineCommand::LiveAt { channel: key, event: ends, stream_frame: at }).is_ok());
    }
    block(&mut engine);
    assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::Mouse) }).is_ok());
    // blocks from `start + 256` on; the first release is due in the fourth of them
    let out: Vec<f32> = (0..15).map(|_| block(&mut engine)).collect();
    assert!(out[..2].iter().all(|&x| x > 0.02), "the typing note sounds until the first release: {:?}", &out[..2]);
    // (released at the first: its release tail fades; held to the second, it would sound in full)
    assert!(out[10..].iter().all(|&x| x < 0.02) && out[14] < out[10], "it ended at the first release, before the second is due: {:?}", &out[10..]);
}

/// Issue 38, review 6196340347: the boundary holds until the kept release has been rendered,
/// not only until it leaves the hold: its offset in its block can follow the protected input's.
/// The typing keyboard sends a pitch bend and an all-notes-off of every source, both for sample
/// 10 of a later block (the release lands on sample 11, after the bend); a mouse panic and a new
/// mouse note follow. The typing note ends; the mouse note plays on.
#[test]
fn the_panic_boundary_holds_until_the_kept_release_is_rendered() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let tail_after = |new_note: bool| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            rms(&l)
        };
        assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 48, 0.9) }).is_ok());
        for _ in 0..10 {
            block(&mut engine);
        }
        let at = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 4 * 256 + 10;
        let bend = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::PitchBend { value: 0.0 });
        let ends = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::AllNotesOff { source: None });
        for ev in [bend, ends] {
            assert!(handle.send(EngineCommand::LiveAt { channel: key, event: ev, stream_frame: at }).is_ok());
        }
        block(&mut engine);
        assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::Mouse) }).is_ok());
        if new_note {
            assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 2, 72, 0.9) }).is_ok());
        }
        let out: Vec<f32> = (0..40).map(|_| block(&mut engine)).collect();
        out[30..].to_vec()
    };
    let without = tail_after(false);
    assert!(without.iter().all(|&x| x < 1e-4), "the kept release ended the typing note: {without:?}");
    let with = tail_after(true);
    assert!(with.iter().all(|&x| x > 0.02), "the mouse note played after the panic sounds on: {with:?}");
}

/// Issue 38, review 6196340347: repeated panics of one source keep one boundary per channel and
/// source, so they cannot use up the room for another source's; and panics of as many sources as
/// there is room for merge the channel's boundaries instead of refusing one. One all-notes-off of
/// every source is held for A; `MAX_PENDING_LIVE` mouse panics (or panics of that many MIDI
/// devices), then a typing panic and a new typing note follow: the typing note plays on past
/// the release.
#[test]
fn repeated_panics_of_one_source_leave_room_for_another_sources_boundary() {
    for devices in [false, true] {
        use rawdawg_audio_engine::engine::MAX_PENDING_LIVE;
        use rawdawg_types::events::EventKind;
        let p = project_with_notes(&[]);
        let key = p.channels[0].id;
        let limits = EngineLimits::DEFAULT;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            rms(&l)
        };
        block(&mut engine);
        let due = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 6 * 256;
        let ends = TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::AllNotesOff { source: None });
        assert!(handle.send(EngineCommand::LiveAt { channel: key, event: ends, stream_frame: due }).is_ok());
        block(&mut engine);
        for n in 0..MAX_PENDING_LIVE {
            let source = if devices { EventSource::MidiDevice(n as u16) } else { EventSource::Mouse };
            assert!(handle.send(EngineCommand::Panic { source: Some(source) }).is_ok());
        }
        assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::TypingKeyboard) }).is_ok());
        assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 60, 0.9) }).is_ok());
        let out: Vec<f32> = (0..30).map(|_| block(&mut engine)).collect();
        assert!(out[20..].iter().all(|&x| x > 0.02), "the typing note played after its panic sounds on (panics of many devices: {devices}): {:?}", &out[20..]);
        assert_eq!(engine.status().dropped_events.get(), 0, "no boundary was refused");
    }
}

/// Issue 38, review 6197222462: a release already staged in the block when a source's panic
/// runs is kept (it ends the other sources' notes) and holds that source's next input too. A
/// typing note sounds on A; in one block a typing-sent all-notes-off of every source for sample
/// 100, a mouse panic and (or not) a new mouse note arrive. The typing note ends; the mouse note
/// plays on.
#[test]
fn a_release_staged_in_the_block_of_a_source_panic_spares_the_sources_new_note() {
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let tail_after = |new_note: bool| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            rms(&l)
        };
        assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 48, 0.9) }).is_ok());
        for _ in 0..10 {
            block(&mut engine);
        }
        // the next block starts here
        let at = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 256 + 100;
        let ends = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::AllNotesOff { source: None });
        assert!(handle.send(EngineCommand::LiveAt { channel: key, event: ends, stream_frame: at }).is_ok());
        assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::Mouse) }).is_ok());
        if new_note {
            assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 2, 72, 0.9) }).is_ok());
        }
        let out: Vec<f32> = (0..40).map(|_| block(&mut engine)).collect();
        out[30..].to_vec()
    };
    let without = tail_after(false);
    assert!(without.iter().all(|&x| x < 1e-4), "the staged release ended the typing note: {without:?}");
    let with = tail_after(true);
    assert!(with.iter().all(|&x| x > 0.02), "the mouse note played after the panic sounds on: {with:?}");
}

/// Issue 38, review 6197222462: a full table of boundaries merges them without forgetting a
/// release any of them waited for. Release R1 is held for A and a MIDI device panics; R2 is held
/// for A later and the mouse panics; panics of other devices fill the table, and a typing panic
/// merges it. A new mouse note plays on past both releases.
#[test]
fn merged_panic_boundaries_still_wait_for_every_release_they_kept() {
    use rawdawg_audio_engine::engine::MAX_PENDING_LIVE;
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        rms(&l)
    };
    block(&mut engine);
    let start = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire);
    let ends = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::AllNotesOff { source: None });
    let device = |n: usize| EngineCommand::Panic { source: Some(EventSource::MidiDevice(n as u16)) };
    assert!(handle.send(EngineCommand::LiveAt { channel: key, event: ends, stream_frame: start + 6 * 256 }).is_ok());
    assert!(handle.send(device(1000)).is_ok());
    block(&mut engine);
    assert!(handle.send(EngineCommand::LiveAt { channel: key, event: ends, stream_frame: start + 16 * 256 }).is_ok());
    assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::Mouse) }).is_ok());
    block(&mut engine);
    // two fences so far: fill the rest of the table, then one more source merges it
    for n in 0..MAX_PENDING_LIVE - 2 {
        assert!(handle.send(device(n)).is_ok());
    }
    assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::TypingKeyboard) }).is_ok());
    assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 2, 72, 0.9) }).is_ok());
    let out: Vec<f32> = (0..30).map(|_| block(&mut engine)).collect();
    assert!(out[20..].iter().all(|&x| x > 0.02), "the mouse note plays on past both releases: {:?}", &out[20..]);
}

/// Issue 38, review 6197817574: a source's panic fences releases for any number of distinct
/// channels within its bound, without allocating or unwinding on the audio thread. The hold is
/// filled with releases of every source for `MAX_PENDING_LIVE` channels the plan does not have,
/// one more is staged for the synth's channel, and the mouse panics: the block allocates nothing,
/// and the engine plays on.
#[test]
fn a_panic_fencing_more_channels_than_fence_slots_allocates_nothing() {
    use rawdawg_audio_engine::engine::MAX_PENDING_LIVE;
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    for _ in 0..4 {
        engine.render_block(&mut l, &mut r);
    }
    let ends = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::AllNotesOff { source: None });
    let start = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 256;
    for _ in 0..MAX_PENDING_LIVE {
        assert!(handle.send(EngineCommand::LiveAt { channel: rawdawg_types::ChannelId::new(), event: ends, stream_frame: start + 8 * 256 }).is_ok());
    }
    engine.render_block(&mut l, &mut r);
    // in the next block: one staged for the synth, then the panic
    assert!(handle.send(EngineCommand::LiveAt { channel: key, event: ends, stream_frame: start + 256 + 100 }).is_ok());
    assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::Mouse) }).is_ok());
    let (_, allocs) = measure_rt(|| {
        for _ in 0..12 {
            engine.render_block(&mut l, &mut r);
        }
    });
    assert_eq!(allocs, 0, "the audio thread allocated");
    // and plays on: a new note sounds once the held releases have played
    assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 2, 72, 0.9) }).is_ok());
    let out: Vec<f32> = (0..20)
        .map(|_| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            rms(&l)
        })
        .collect();
    assert!(out[10..].iter().all(|&x| x > 0.02), "a later note sounds: {:?}", &out[10..]);
}

/// Issue 38, review 6197817574: a merged boundary does not hold back a release it waits for.
/// R1 (due late) is held for A and a device panics; R2 (due early, from another sender) is held
/// for A after that; panics of other devices fill the table and merge it. The typing note on A
/// ends at R2, not at R1.
#[test]
fn a_merged_boundary_keeps_the_time_of_a_release_sent_between_its_boundaries() {
    use rawdawg_audio_engine::engine::MAX_PENDING_LIVE;
    use rawdawg_types::events::EventKind;
    let p = project_with_notes(&[]);
    let key = p.channels[0].id;
    let limits = EngineLimits::DEFAULT;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
        rms(&l)
    };
    assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 48, 0.9) }).is_ok());
    for _ in 0..10 {
        block(&mut engine);
    }
    let start = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 256;
    let release = |from| TimedEvent::new(0, from, 0, EventKind::AllNotesOff { source: None });
    let device = |n: usize| EngineCommand::Panic { source: Some(EventSource::MidiDevice(n as u16)) };
    assert!(handle.send(EngineCommand::LiveAt { channel: key, event: release(EventSource::Mouse), stream_frame: start + 24 * 256 }).is_ok());
    assert!(handle.send(device(1000)).is_ok());
    block(&mut engine);
    assert!(handle.send(EngineCommand::LiveAt { channel: key, event: release(EventSource::Preview), stream_frame: start + 6 * 256 }).is_ok());
    for n in 0..MAX_PENDING_LIVE + 1 {
        assert!(handle.send(device(n)).is_ok());
    }
    // blocks from `start + 256` on; R2 is due in the fifth of them, R1 in the twenty-third
    let out: Vec<f32> = (0..22).map(|_| block(&mut engine)).collect();
    assert!(out[..3].iter().all(|&x| x > 0.02), "the typing note sounds until R2: {:?}", &out[..3]);
    assert!(out[12..].iter().all(|&x| x < 0.02) && out[20] < out[12], "it ended at R2, not at R1: {:?}", &out[12..]);
}

/// Issue 38, review 6197991504: while a merged boundary covers every channel and the hold is
/// full, a release for a real channel still plays, and releases for other channels (or channels
/// the plan does not have) hold nothing back. A typing note sounds on B; the hold is filled with
/// releases of every source, one for B far later and the rest for channels the plan lacks; one
/// is staged for A and the mouse panics (which merges the boundaries into one). Then the mouse sends an all-notes-off of every source for B (the typing
/// note ends), or (with no typing note) a new note for B (it plays).
#[test]
fn a_full_boundary_table_and_hold_still_let_a_real_channels_release_and_notes_through() {
    use rawdawg_audio_engine::engine::MAX_PENDING_LIVE;
    use rawdawg_types::events::EventKind;
    let two = project_with_two_strips();
    let (a, b) = (two.channels[0].id, two.channels[1].id);
    let limits = EngineLimits::DEFAULT;
    let ends = |from| TimedEvent::new(0, from, 0, EventKind::AllNotesOff { source: None });
    // (`typing`: whether the typing note sounds on B first)
    let b_after = |then: Vec<EngineCommand>, typing: bool| {
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&two, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        engine.enable_stems();
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
        };
        if typing {
            assert!(handle.send(EngineCommand::Live { channel: b, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 48, 0.9) }).is_ok());
        }
        for _ in 0..8 {
            block(&mut engine);
        }
        let start = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 256;
        for k in 0..MAX_PENDING_LIVE {
            // with the typing note, the first is for B (far later): a release the mouse sends B
            // after its panic must not wait behind it in the full hold
            let channel = if typing && k == 0 { b } else { rawdawg_types::ChannelId::new() };
            assert!(handle.send(EngineCommand::LiveAt { channel, event: ends(EventSource::TypingKeyboard), stream_frame: start + 200 * 256 }).is_ok());
        }
        block(&mut engine);
        assert!(handle.send(EngineCommand::LiveAt { channel: a, event: ends(EventSource::TypingKeyboard), stream_frame: start + 256 + 100 }).is_ok());
        assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::Mouse) }).is_ok());
        for cmd in then {
            assert!(handle.send(cmd).is_ok());
        }
        for _ in 0..40 {
            block(&mut engine);
        }
        strip_level(&engine, &two, 1)
    };
    let released = b_after(vec![EngineCommand::Live { channel: b, event: ends(EventSource::Mouse) }], true);
    assert!(released < 1e-4, "the mouse's release for B ended the typing note: {released}");
    let note = EngineCommand::Live { channel: b, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 2, 72, 0.9) };
    let played = b_after(vec![note.clone()], false);
    assert!(played > 0.02, "the mouse's new note for B plays: {played}");
    // review 6198226783: a release the mouse stages for B after its panic does not hold its next
    // note for B back (the staged release that does is A's, sent before the panic)
    let played = b_after(vec![EngineCommand::Live { channel: b, event: ends(EventSource::Mouse) }, note], false);
    assert!(played > 0.02, "the mouse's note for B after its release for B plays: {played}");
}

/// Issue 38, review 6198226783: a release owed to one channel does not hold back another
/// channel's release. With a 64-event stage and a typing note on B, the hold is full of later
/// parameter changes; A's stage is filled and the mouse's all-notes-off of its own notes for A is
/// owed; then the mouse sends an all-notes-off of every source for B, which has room: B's typing
/// note ends.
#[test]
fn a_release_owed_to_one_channel_does_not_hold_back_anothers_release() {
    use rawdawg_audio_engine::engine::MAX_PENDING_LIVE;
    use rawdawg_types::events::EventKind;
    let two = project_with_two_strips();
    let (a, b) = (two.channels[0].id, two.channels[1].id);
    let mut limits = EngineLimits::DEFAULT;
    limits.max_scheduled_events_per_block = 64;
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
    let change = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: master, value: d.default_normalized });
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compile(&two, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
    engine.enable_stems();
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
    };
    assert!(handle.send(EngineCommand::Live { channel: b, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, 1, 48, 0.9) }).is_ok());
    for _ in 0..8 {
        block(&mut engine);
    }
    assert!(strip_level(&engine, &two, 1) > 0.02, "the typing note sounds on B");
    let later = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 200 * 256;
    for _ in 0..MAX_PENDING_LIVE {
        assert!(handle.send(EngineCommand::LiveAt { channel: a, event: change, stream_frame: later }).is_ok());
    }
    block(&mut engine);
    for _ in 0..64 {
        assert!(handle.send(EngineCommand::Live { channel: a, event: change }).is_ok());
    }
    let mouse_off = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: Some(EventSource::Mouse) });
    assert!(handle.send(EngineCommand::Live { channel: a, event: mouse_off }).is_ok());
    let every_off = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::AllNotesOff { source: None });
    assert!(handle.send(EngineCommand::Live { channel: b, event: every_off }).is_ok());
    for _ in 0..40 {
        block(&mut engine);
    }
    let level = strip_level(&engine, &two, 1);
    assert!(level < 1e-4, "the release for B ended the typing note: {level}");
}

/// Issue 38, review 6198378108: a release a panic of every source drops holds nothing back. With
/// the hold full of later parameter changes, in one block a release of every source is staged
/// for sample 100 on A, the mouse panics (a boundary waiting for it), every source panics
/// (dropping it), and the mouse plays a new note on A: the note sounds. The same when the
/// release is dropped by a later release of every source for A instead of the panic.
#[test]
fn a_release_dropped_by_a_panic_of_every_source_holds_no_later_note_back() {
    for by_release in [false, true] {
        use rawdawg_audio_engine::engine::MAX_PENDING_LIVE;
        use rawdawg_types::events::EventKind;
        let p = project_with_notes(&[]);
        let key = p.channels[0].id;
        let limits = EngineLimits::DEFAULT;
        let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
        let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
        let change = TimedEvent::new(0, EventSource::Mouse, 0, EventKind::Param { id: master, value: d.default_normalized });
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut block = |engine: &mut Engine| {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            rms(&l)
        };
        block(&mut engine);
        let start = engine.status().block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 256;
        for _ in 0..MAX_PENDING_LIVE {
            assert!(handle.send(EngineCommand::LiveAt { channel: key, event: change, stream_frame: start + 200 * 256 }).is_ok());
        }
        block(&mut engine);
        let ends = TimedEvent::new(0, EventSource::TypingKeyboard, 0, EventKind::AllNotesOff { source: None });
        assert!(handle.send(EngineCommand::LiveAt { channel: key, event: ends, stream_frame: start + 256 + 100 }).is_ok());
        assert!(handle.send(EngineCommand::Panic { source: Some(EventSource::Mouse) }).is_ok());
        let drop_it = if by_release {
            EngineCommand::Live { channel: key, event: TimedEvent::new(0, EventSource::Preview, 0, EventKind::AllNotesOff { source: None }) }
        } else {
            EngineCommand::Panic { source: None }
        };
        assert!(handle.send(drop_it).is_ok());
        assert!(handle.send(EngineCommand::Live { channel: key, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 2, 72, 0.9) }).is_ok());
        let out: Vec<f32> = (0..20).map(|_| block(&mut engine)).collect();
        assert!(out[10..].iter().all(|&x| x > 0.02), "the note played after the panics sounds (dropped by a release: {by_release}): {:?}", &out[10..]);
    }
}

/// Issue 38, review 6198768576: a block the stream preflight prepared renders with the plan that
/// resolved its events. Two synths, A then B, each hold a note on a strip of its own; a Master
/// change to −60 dB for A is queued and taken by `streams_ready`; a plan with B first (both
/// carried over) is installed directly; the next blocks play A at −60 dB and B as before.
#[test]
fn a_plan_installed_after_the_preflight_does_not_move_its_prepared_events() {
    let two = project_with_two_strips();
    let (a, b) = (two.channels[0].id, two.channels[1].id);
    let limits = EngineLimits::DEFAULT;
    let master = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id == master).unwrap();
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    let first = compile(&two, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    let live = first.fingerprints.clone();
    engine.install_plan(first.plan);
    engine.enable_stems();
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut block = |engine: &mut Engine| {
        l.fill(0.0);
        r.fill(0.0);
        engine.render_block(&mut l, &mut r);
    };
    for (channel, pitch) in [(a, 48), (b, 55)] {
        assert!(handle.send(EngineCommand::Live { channel, event: TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, u32::from(pitch), pitch, 0.9) }).is_ok());
    }
    for _ in 0..10 {
        block(&mut engine);
    }
    let b_before = strip_level(&engine, &two, 1);
    assert!(strip_level(&engine, &two, 0) > 0.02 && b_before > 0.02, "both synths sound");
    let seq = handle.send_numbered(EngineCommand::Param { instance: two.channels[0].instrument.id, id: master, value: d.to_normalized(-60.0) }).unwrap();
    assert!(engine.streams_ready(256));
    let mut reordered = two.clone();
    reordered.channels.swap(0, 1);
    rawdawg_project::validate(&reordered).unwrap();
    let plan = compile(&reordered, 2, 256, &limits, &live, &rawdawg_audio_engine::NoAssets).unwrap().plan;
    assert!(plan.channels.iter().all(|c| c.carry_over), "both synths carry over");
    engine.install_plan(plan);
    for _ in 0..40 {
        block(&mut engine);
    }
    assert_eq!(engine.plan().revision, 2, "installed after the prepared block");
    assert_eq!(handle.poll_param_report(), Some(rawdawg_audio_engine::commands::ParamReport { seq, applied: true }));
    let (a_after, b_after) = (strip_level(&engine, &two, 0), strip_level(&engine, &two, 1));
    assert!(a_after < 1e-3, "A plays its −60 dB: {a_after}");
    assert!((b_after / b_before - 1.0).abs() < 0.2, "B plays as before: {b_after} against {b_before}");
}

/// Issue 38, review 6199423390: the latest direct install wins across the prepared block's
/// boundary. On revision 1, `streams_ready` prepares a block and revision 2 is installed
/// (deferred); the block renders; revision 3 is installed (at once): the blocks after play
/// revision 3, not the deferred revision 2.
#[test]
fn the_latest_direct_install_wins_over_one_deferred_by_the_preflight() {
    let p = project_with_notes(&[]);
    let limits = EngineLimits::DEFAULT;
    let plan = |revision| compile(&p, revision, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, _handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(plan(1));
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    engine.render_block(&mut l, &mut r);
    assert!(engine.streams_ready(256));
    engine.install_plan(plan(2));
    assert_eq!(engine.plan().revision, 1, "deferred while the block is prepared");
    engine.render_block(&mut l, &mut r);
    engine.install_plan(plan(3));
    assert_eq!(engine.plan().revision, 3, "installed at once");
    for _ in 0..3 {
        engine.render_block(&mut l, &mut r);
        assert_eq!(engine.plan().revision, 3, "the blocks after play the latest install");
    }
}

#[test]
fn a_choke_is_placed_in_song_clips_with_their_offset_and_repeats_and_cut_with_the_clip() {
    // the adversarial pass on review 6405732212: a note at tick 960 (480 long) choked 1440 ticks
    // from its start, in a looped clip at bar 3 entering 480 ticks into the pattern. 25 frames a
    // tick (120 BPM, 48 kHz)
    use rawdawg_audio_engine::schedule::{Owes, Schedule};
    use rawdawg_project::{Clip, ClipContent, Track};
    use rawdawg_types::{ClipId, TrackId};
    let mut p = Project::new_default("t", serde_json::json!({}));
    let pid = p.patterns[0].id;
    p.patterns[0].lanes[0].notes = vec![Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: Some(Tick(1440)),
        id: NoteId::new(),
        tick: Tick(960),
        duration_ticks: Tick(480),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    }];
    let tid = TrackId::new();
    p.tracks.push(Track { id: tid, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    let clip = |length: i64| Clip {
        split_from: None,
        id: ClipId::new(),
        track_id: tid,
        start_tick: Tick(7680),
        length_ticks: Tick(length),
        muted: false,
        content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(480), looped: true },
    };
    let ends = |p: &Project| -> Vec<(i64, i64, Owes)> {
        let s = Schedule::for_song(p, &p.tempo_map().unwrap(), SampleRate(48_000)).unwrap();
        s.notes.iter().map(|n| (n.on_frame, n.off_frame, n.owes)).collect()
    };
    // two passes: each choke after its key-up, placed as its note is
    p.clips.push(clip(7680));
    assert_eq!(ends(&p), [(8160 * 25, 8640 * 25, Owes::ReleaseThenChoke(9600 * 25)), (12_000 * 25, 12_480 * 25, Owes::ReleaseThenChoke(13_440 * 25))]);
    // a clip that ends before the second pass's key-up and choke cuts the note there, with its
    // choke (what still sounds of it stops with the clip)
    p.clips[0] = clip(4500);
    assert_eq!(ends(&p), [(8160 * 25, 8640 * 25, Owes::ReleaseThenChoke(9600 * 25)), (12_000 * 25, 12_180 * 25, Owes::Choke)]);
    // one that ends after a key-up but before its choke: the choke at the clip's end
    p.clips[0] = clip(1500);
    assert_eq!(ends(&p), [(8160 * 25, 8640 * 25, Owes::ReleaseThenChoke(9180 * 25))]);
    // a note lengthened past its choke is choked at its new end (a choke at or before the end
    // makes the end a choke, wherever it was recorded)
    use rawdawg_audio_engine::schedule::ScheduledNote;
    assert_eq!(ScheduledNote::ends(0, 1000, Some(500), None), (1000, Owes::Choke));
    assert_eq!(ScheduledNote::ends(0, 1000, Some(1500), None), (1000, Owes::ReleaseThenChoke(1500)));
    // an unlatch (a recorded All Notes Off) after the key-up; the earlier of it and a choke
    assert_eq!(ScheduledNote::ends(0, 1000, None, Some(1000)), (1000, Owes::ReleaseThenUnlatch(1000)));
    assert_eq!(ScheduledNote::ends(0, 1000, Some(1500), Some(1200)), (1000, Owes::ReleaseThenUnlatch(1200)));
    assert_eq!(ScheduledNote::ends(0, 1000, Some(1200), Some(1500)), (1000, Owes::ReleaseThenChoke(1200)));
    assert_eq!(ScheduledNote::ends(0, 1000, Some(800), Some(1500)), (1000, Owes::Choke));
    // the pattern on its own: the choke after the key-up, within the pattern
    let s = Schedule::for_pattern(&p, pid, &p.tempo_map().unwrap(), SampleRate(48_000));
    assert_eq!(s.notes.iter().map(|n| n.owes).collect::<Vec<_>>(), [Owes::ReleaseThenChoke(2400 * 25)]);
    // review 6406164792 (4): a choke past its pattern's end (tick 3600, 240 long, choked 480 from
    // its start: tick 4080) is never sent, in Pattern mode and in every pass of a Song clip
    p.patterns[0].lanes[0].notes = vec![Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: Some(Tick(480)),
        id: NoteId::new(),
        tick: Tick(3600),
        duration_ticks: Tick(240),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    }];
    let s = Schedule::for_pattern(&p, pid, &p.tempo_map().unwrap(), SampleRate(48_000));
    assert_eq!(s.notes.iter().map(|n| n.owes).collect::<Vec<_>>(), [Owes::Release]);
    p.clips[0] = Clip { content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick::ZERO, looped: true }, ..clip(7680) };
    assert_eq!(ends(&p).iter().map(|n| n.2).collect::<Vec<_>>(), [Owes::Release, Owes::Release]);
}

#[test]
fn an_edit_that_moves_a_choke_past_its_pattern_leaves_a_project_that_saves() {
    // the adversarial pass on review 6405732212: a note choked at its end, pasted near the
    // pattern's end with its length cut there: its choke falls past the end. The project stays
    // valid (it saves), and the choke is never sent
    use rawdawg_audio_engine::schedule::{Owes, Schedule};
    let mut p = Project::new_default("t", serde_json::json!({}));
    let pid = p.patterns[0].id;
    let ch = p.channels[0].id;
    let pasted = Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: Some(Tick(480)),
        id: NoteId::new(),
        tick: Tick(3600),
        duration_ticks: Tick(240),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    };
    let mut h = rawdawg_project::History::new();
    h.apply(&mut p, rawdawg_project::Command::AddNotes { pattern_id: pid, channel_id: ch, notes: vec![pasted] }).unwrap();
    assert_eq!(rawdawg_project::validate(&p), Ok(()));
    let s = Schedule::for_pattern(&p, pid, &p.tempo_map().unwrap(), SampleRate(48_000));
    assert_eq!(s.notes[0].owes, Owes::Release, "the choke past the pattern's end is never sent");
}

#[test]
fn clips_that_meet_without_a_split_keep_their_notes_to_their_own_ends() {
    // review 6416545368: two clips of one pattern on one track, [0, 480) entering at 0 and
    // [480, 960) entering at 480, placed and trimmed so (no split made them). A note from 100 to
    // 800 ends at 480, at its clip's end, as in projects made before Split recorded its halves.
    // When Split made them (the right half records the left), the note plays on to 800
    use rawdawg_audio_engine::schedule::Schedule;
    use rawdawg_project::{Clip, ClipContent, Track};
    use rawdawg_types::{ClipId, TrackId};
    let mut p = Project::new_default("t", serde_json::json!({}));
    let pid = p.patterns[0].id;
    p.patterns[0].lanes[0].notes = vec![Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(100),
        duration_ticks: Tick(700),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    }];
    let tid = TrackId::new();
    p.tracks.push(Track { id: tid, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    let clip = |start: i64| Clip {
        split_from: None,
        id: ClipId::new(),
        track_id: tid,
        start_tick: Tick(start),
        length_ticks: Tick(480),
        muted: false,
        content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(start), looped: false },
    };
    let (left, mut right) = (clip(0), clip(480));
    p.clips = vec![left.clone(), right.clone()];
    rawdawg_project::validate(&p).unwrap();
    let off = |p: &Project| Schedule::for_song(p, &p.tempo_map().unwrap(), SampleRate(48_000)).unwrap().notes.iter().map(|n| n.off_frame).collect::<Vec<_>>();
    assert_eq!(off(&p), [480 * 25], "placed clips: the note ends at its clip's end");
    right.split_from = Some(left.id);
    p.clips = vec![left.clone(), right.clone()];
    assert_eq!(off(&p), [800 * 25], "Split's halves: it plays on into the right half");
    // the right half moved away from its left half (or onto another track, or another pattern):
    // a clip of its own again, the note ends at its clip's end
    let other_track = TrackId::new();
    p.tracks.push(Track { id: other_track, name: "U".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    // (another pattern: Make unique on a half; another loop flag; a source that does not go on)
    let mut other = p.patterns[0].clone();
    other.id = rawdawg_types::PatternId::new();
    let other_pattern = other.id;
    p.patterns.push(other);
    let content = |pattern_id, offset: i64, looped| ClipContent::Pattern { pattern_id, source_offset_ticks: Tick(offset), looped };
    for moved in [
        Clip { start_tick: Tick(600), ..right.clone() },
        Clip { track_id: other_track, ..right.clone() },
        Clip { content: content(other_pattern, 480, false), ..right.clone() },
        Clip { content: content(pid, 480, true), ..right.clone() },
        Clip { content: content(pid, 500, false), ..right.clone() },
        Clip { muted: true, ..right.clone() },
    ] {
        p.clips = vec![left.clone(), moved.clone()];
        assert_eq!(off(&p), [480 * 25], "a right half that no longer carries on its left ({moved:?}): the note ends at 480");
    }
}

/// A copy of the song fixture in a folder of its own.
fn song_fixture(tag: &str) -> (std::path::PathBuf, Project) {
    let root = std::env::temp_dir().join(format!("rawdawg-render-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let from = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/demo-song.rawdawg");
    let mut todo = vec![(from.clone(), root.clone())];
    while let Some((a, b)) = todo.pop() {
        std::fs::create_dir_all(&b).unwrap();
        for e in std::fs::read_dir(a).unwrap().flatten() {
            let to = b.join(e.file_name());
            if e.path().is_dir() { todo.push((e.path(), to)) } else { std::fs::copy(e.path(), to).map(|_| ()).unwrap() }
        }
    }
    let p = rawdawg_project::load_project_dir(&root).unwrap();
    (root, p)
}

/// Issue #152: a new EQ was flat and reached its curve at the end of its first block, so the
/// start of the demo song depended on the block size.
#[test]
fn a_song_with_an_eq_starts_the_same_whatever_the_block_size() {
    let (dir, p) = song_fixture("eq-start");
    let eq = |i: &rawdawg_project::Instance| i.type_id.as_str() == rawdawg_effects::eq::TYPE_ID && !i.bypass;
    assert!(p.mixer.channels.iter().any(|c| c.inserts.iter().any(eq)), "the song has an EQ");
    let render = |block: usize| {
        let opts = OfflineOptions { mode: TransportMode::Song, block_frames: block, tail_seconds: 0.0, project_dir: Some(dir.clone()), ..Default::default() };
        render_project(&p, &opts).unwrap().0
    };
    // (two seconds: before the song's automation starts)
    let reference = render(64);
    let reference = &reference[..96_000];
    assert!(peak(&reference[..4_800]) > 0.05, "something plays at the start");
    for block in [256, 1024, 2048] {
        let err = reference.iter().zip(&render(block)).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(err <= 1e-5, "{block}-frame blocks differ from 64-frame blocks by {err}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Issue #102: a render of the whole song stopped at the end of the loop.
#[test]
fn a_loop_does_not_shorten_a_render_of_the_whole_song() {
    let (dir, mut p) = song_fixture("loop");
    let opts = OfflineOptions { mode: TransportMode::Song, tail_seconds: 0.0, project_dir: Some(dir.clone()), ..Default::default() };
    p.r#loop = None;
    let whole = render_project(&p, &opts).unwrap();
    // inside the song, and one that ends after it
    for (start, end) in [(3840, 7680), (3840, 40_000)] {
        p.r#loop = Some(rawdawg_project::LoopRange { start_tick: Tick(start), end_tick: Tick(end), enabled: true });
        let looped = render_project(&p, &opts).unwrap();
        assert_eq!((looped.2.frames, looped.0 == whole.0), (whole.2.frames, true), "loop {start}..{end}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Issues #101 and #110: what a render had to leave out was not said anywhere.
#[test]
fn a_render_names_the_plugins_and_files_it_had_to_leave_out() {
    let (dir, mut p) = song_fixture("left-out");
    let opts = OfflineOptions { mode: TransportMode::Song, tail_seconds: 0.0, project_dir: Some(dir.clone()), ..Default::default() };
    assert_eq!(render_project(&p, &opts).unwrap().2.warnings(), Vec::<String>::new());
    let mut fx = rawdawg_project::Instance::native("clap:example.fx", serde_json::json!({}));
    fx.format = rawdawg_project::PluginFormat::Clap;
    fx.display_name = "Example FX".into();
    p.mixer.channels[0].inserts.push(fx);
    let audio = p.assets.iter().find(|a| a.kind == rawdawg_project::AssetKind::Audio).unwrap().clone();
    let file = rawdawg_project::assets::asset_path(&dir, &audio).unwrap();
    std::fs::write(&file, b"not a sound").unwrap();
    let w = render_project(&p, &opts).unwrap().2.warnings();
    assert_eq!(w.len(), 2, "{w:?}");
    assert!(w[0].starts_with("plugin ") && w[0].contains("Example FX"), "{w:?}");
    assert!(w[1].contains(&audio.source_name) && w[1].contains("could not be loaded"), "{w:?}");
    std::fs::remove_file(&file).unwrap();
    let w = render_project(&p, &opts).unwrap().2.warnings();
    assert!(w.len() == 2 && w[1].contains(&audio.source_name) && w[1].contains("is missing"), "{w:?}");
    // the project plays sounds it has no entry for: only their ids are left to say
    let mut unknown = p.clone();
    unknown.mixer.channels[0].inserts.clear();
    unknown.assets.clear();
    rawdawg_project::validate(&unknown).unwrap();
    let gone = rawdawg_types::AssetId::from_digest(&[0xA1; 32]);
    let sampler = serde_json::to_value(rawdawg_sampler::SamplerPatch { asset_id: Some(gone.clone()), ..Default::default() }).unwrap();
    let font = serde_json::to_value(rawdawg_sampler::Sf2Patch { asset_id: Some(gone.clone()), ..Default::default() }).unwrap();
    for (type_id, kind, state) in [("native.sampler", "sample", sampler), ("native.sf2", "SoundFont", font)] {
        let mut p = unknown.clone();
        let instrument = rawdawg_project::Instance::native(type_id, state);
        // a channel that plays the first one's notes
        let id = rawdawg_types::ChannelId::new();
        p.channels.push(rawdawg_project::Channel { id, instrument, ..p.channels[0].clone() });
        let mut lane = p.patterns[0].lanes[0].clone();
        lane.channel_id = id;
        lane.notes.iter_mut().for_each(|n| n.id = NoteId::new());
        p.patterns[0].lanes.push(lane);
        let w = render_project(&p, &opts).unwrap().2.warnings();
        for id in [&audio.id, &gone] {
            let said = |w: &String| w.contains(&id.as_hex()[..12]) && w.contains("is missing from the project");
            assert_eq!(w.iter().filter(|w| said(w)).count(), 1, "{type_id}: {w:?}");
        }
        assert!(w.len() == 2 && w.iter().any(|w| w.starts_with(kind)), "{w:?}");
    }
    // a file that goes away while it streams, and the engine's own counters
    let stats = rawdawg_audio_engine::offline::RenderStats { stream_dropouts: 7, nonfinite_blocks: 2, dropped_events: 3, left_out: vec![], ..render_project(&p, &opts).unwrap().2 };
    let w = stats.warnings();
    assert!(w.len() == 3 && w[0].starts_with("7 frames") && w[1].starts_with("2 blocks") && w[2].starts_with("3 notes"), "{w:?}");
    let _ = std::fs::remove_dir_all(dir);
}

/// Review of 2026-12-31 (6569786974): what was missing anywhere in the project was missing from every
/// file, also from one that never plays it.
#[test]
fn a_render_names_only_what_it_was_to_play() {
    use rawdawg_audio_engine::offline::render_project_with;
    use rawdawg_project::{Channel, ClipContent, Instance, PluginFormat, Send, SendTap};
    let lacks = |p: &Project, opts: &OfflineOptions, stems: bool| {
        let mut buffers = Vec::new();
        render_project_with(p, opts, &mut |_, _| true, stems.then_some(&mut buffers)).unwrap().2.warnings()
    };
    let song =
        |start: i64, end: Option<i64>| OfflineOptions { mode: TransportMode::Song, tail_seconds: 0.0, start_tick: Tick(start), end_tick: end.map(Tick), ..Default::default() };
    let pattern = OfflineOptions { mode: TransportMode::Pattern, tail_seconds: 0.0, ..Default::default() };

    // a file that is missing, of an audio clip on the playlist at beat 9 (tick 7680), two beats long
    let (dir, mut p) = song_fixture("scope");
    let audio = p.assets.iter().position(|a| a.kind == rawdawg_project::AssetKind::Audio).unwrap();
    std::fs::remove_file(rawdawg_project::assets::asset_path(&dir, &p.assets[audio]).unwrap()).unwrap();
    let clip = p.clips.iter().position(|c| matches!(c.content, ClipContent::Audio { .. })).unwrap();
    (p.clips[clip].start_tick, p.clips[clip].length_ticks) = (Tick(7680), Tick(1920));
    let track = p.tracks.iter().position(|t| t.id == p.clips[clip].track_id).unwrap();
    let with_dir = |o: OfflineOptions| OfflineOptions { project_dir: Some(dir.clone()), ..o };
    let count = |p: &Project, o: OfflineOptions| lacks(p, &with_dir(o), false).iter().filter(|w| w.contains("sine_440_48k.wav")).count();
    assert_eq!(count(&p, song(0, None)), 1);
    let mut early = p.clone();
    early.clips[clip].start_tick = Tick(0);
    assert_eq!((count(&early, song(0, Some(3840))), count(&early, pattern.clone())), (1, 0), "the pattern has no audio clips");
    for (start, end, n) in [(0, 7680, 0), (0, 7681, 1), (9599, 11_520, 1), (9600, 11_520, 0)] {
        assert_eq!(count(&p, song(start, Some(end))), n, "{start}..{end}");
    }
    // what the project knows of the file says how long it plays: half a second here
    let mut known = p.clone();
    (known.assets[audio].original_rate_hz, known.assets[audio].frames) = (Some(48_000), Some(24_000));
    let (tempo, rate) = (known.tempo_map().unwrap(), known.sample_rate_hz);
    let frames = (rate.as_f64() / 2.0) as i64;
    let over = (7680..9600).find(|t| tempo.tick_to_frame(Tick(*t), rate) >= tempo.tick_to_frame(Tick(7680), rate) + frames).expect("before the clip's end on the playlist");
    assert_eq!((count(&known, song(over - 1, Some(11_520))), count(&known, song(over, Some(11_520)))), (1, 0));
    // muted: the clip, its track, the strip it plays on; or another strip has the solo
    let muted = |edit: &dyn Fn(&mut Project)| {
        let mut q = p.clone();
        edit(&mut q);
        count(&q, song(0, None))
    };
    let master = p.mixer.channels.iter().position(|m| m.id == p.mixer.master_id).unwrap();
    assert_eq!(muted(&|q| q.clips[clip].muted = true), 0);
    assert_eq!(muted(&|q| q.tracks[track].mute = true), 0);
    assert_eq!(muted(&|q| q.mixer.channels[master].mute = true), 0);
    let strip = p.mixer.channels.iter().position(|m| m.name == "Insert 1").unwrap();
    let on_strip = |q: &mut Project| q.tracks[track].mixer_id = Some(q.mixer.channels[strip].id);
    assert_eq!(muted(&|q| on_strip(q)), 1);
    let lead = p.mixer.channels.iter().position(|m| m.name == "Lead").unwrap();
    assert_eq!(muted(&|q| (on_strip(q), q.mixer.channels[lead].solo = true).0), 0);
    assert_eq!(muted(&|q| (on_strip(q), q.mixer.channels[strip].solo = true).0), 1);
    let _ = std::fs::remove_dir_all(&dir);

    // plugins, which no export has: an instrument with a note at beat 3 and one with none
    let foreign = |name: &str| Instance { format: PluginFormat::Clap, display_name: name.into(), ..Instance::native("clap:example", serde_json::json!({})) };
    let mut p = project_with_notes(&[(1920, 960, 69)]);
    p.channels[0].instrument = foreign("Plays");
    p.channels.push(Channel { id: rawdawg_types::ChannelId::new(), instrument: foreign("Idle"), name: "Idle".into(), ..p.channels[0].clone() });
    let names = |p: &Project, opts: &OfflineOptions, stems: bool| {
        let all = lacks(p, opts, stems);
        ["Plays", "Idle", "OnMaster", "OnPlays", "OnBus", "OnOther"].into_iter().filter(|n| all.iter().any(|w| w.contains(&format!(": {n} (")))).collect::<Vec<_>>()
    };
    let range = |start: i64, end: i64| OfflineOptions { start_tick: Tick(start), end_tick: Some(Tick(end)), ..pattern.clone() };
    assert_eq!(names(&p, &pattern, false), ["Plays"]);
    assert_eq!(names(&p, &range(0, 1920), false), [""; 0], "before its note");
    assert_eq!(names(&p, &range(1921, 3840), false), [""; 0], "a note that began earlier is not played");
    assert_eq!(names(&p, &song(0, Some(3840)), false), [""; 0], "the pattern is nowhere in the song");
    // effects: on the master, the strip that plays, a bus it sends to, and a strip with nothing on it
    let new_strip = |p: &mut Project, name: &str, fx: &str| {
        let like = p.mixer.channels.iter().find(|m| m.output_id.is_some()).unwrap().clone();
        let id = rawdawg_types::MixerChannelId::new();
        p.mixer.channels.push(rawdawg_project::MixerChannel { id, name: name.into(), inserts: vec![foreign(fx)], sends: vec![], ..like });
        (p.mixer.channels.len() - 1, id)
    };
    let master = p.mixer.channels.iter().position(|m| m.id == p.mixer.master_id).unwrap();
    p.mixer.channels[master].inserts = vec![foreign("OnMaster")];
    let (own, own_id) = new_strip(&mut p, "Own", "OnPlays");
    let (bus, bus_id) = new_strip(&mut p, "Bus", "OnBus");
    let (other, _) = new_strip(&mut p, "Other", "OnOther");
    p.channels[0].mixer_id = own_id;
    assert_eq!(names(&p, &pattern, false), ["Plays", "OnMaster", "OnPlays"], "nothing plays into the bus yet");
    assert_eq!(names(&p, &range(0, 1920), false), [""; 0]);
    let send = |tap, sidechain| Send { target_id: bus_id, level_db: rawdawg_types::units::Db::UNITY, tap, sidechain };
    p.mixer.channels[own].sends = vec![send(SendTap::PostFader, false)];
    assert_eq!(names(&p, &pattern, false), ["Plays", "OnMaster", "OnPlays", "OnBus"]);
    let after = |edit: &dyn Fn(&mut Project), stems: bool| {
        let mut q = p.clone();
        edit(&mut q);
        names(&q, &pattern, stems)
    };
    assert_eq!(after(&|q| q.mixer.channels[own].inserts[0].bypass = true, false), ["Plays", "OnMaster", "OnBus"]);
    assert_eq!(after(&|q| q.channels[0].mute = true, false), [""; 0]);
    assert_eq!(after(&|q| q.mixer.channels[own].mute = true, false), [""; 0]);
    // muted, it still sends what is taken before the fader
    let pre = |q: &mut Project| (q.mixer.channels[own].mute, q.mixer.channels[own].sends) = (true, vec![send(SendTap::PreFader, false)]);
    assert_eq!(after(&pre, false), ["Plays", "OnMaster", "OnPlays", "OnBus"]);
    assert_eq!(after(&|q| (pre(q), q.mixer.channels[bus].mute = true).0, false), [""; 0]);
    // solo on the strip with nothing on it: silence. On the bus: what feeds it only by a send is out
    assert_eq!(after(&|q| q.mixer.channels[other].solo = true, false), [""; 0]);
    assert_eq!(after(&|q| q.mixer.channels[own].solo = true, false), ["Plays", "OnMaster", "OnPlays"]);
    // with the master muted the mix has nothing in it, but the stems do
    let no_mix = |q: &mut Project| q.mixer.channels[master].mute = true;
    assert_eq!(after(&no_mix, false), [""; 0]);
    assert_eq!(after(&no_mix, true), ["Plays", "OnPlays", "OnBus"]);

    // review of 2026-12-31 (6571584095): a sidechain reaches a file only through an effect that listens
    // to it. "Plays" is muted and keys the bus, on which "Idle" plays or not
    use rawdawg_effects::dynamics::{compressor, gate};
    let effect = |ty: &str, switch: rawdawg_types::ParamId, on: bool| {
        let mut fx = rawdawg_effects::make_effect(ty, None).unwrap();
        fx.set_param(switch, f32::from(u8::from(on)));
        Instance::native(ty, serde_json::from_slice(&fx.save_state()).unwrap())
    };
    let switch = rawdawg_types::ParamId(compressor::P_SIDECHAIN);
    let ducker = |on: bool| effect(compressor::TYPE_ID, switch, on);
    let keyed = |q: &mut Project, inserts: Vec<Instance>| {
        q.mixer.channels[master].inserts.clear();
        (q.mixer.channels[own].mute, q.mixer.channels[own].sends) = (true, vec![send(SendTap::PreFader, true)]);
        q.mixer.channels[bus].inserts = inserts;
        q.channels[1].mixer_id = bus_id;
        let mut lane = q.patterns[0].lanes[0].clone();
        lane.channel_id = q.channels[1].id;
        lane.notes[0].id = NoteId::new();
        q.patterns[0].lanes.push(lane);
    };
    let key = ["Plays", "Idle", "OnPlays"];
    assert_eq!(after(&|q| keyed(q, vec![]), false), ["Idle"], "nothing listens");
    assert_eq!(after(&|q| keyed(q, vec![ducker(false)]), false), ["Idle"], "its switch is off");
    assert_eq!(after(&|q| keyed(q, vec![ducker(true)]), false), key);
    assert_eq!(after(&|q| keyed(q, vec![ducker(false), effect(gate::TYPE_ID, rawdawg_types::ParamId(gate::P_SIDECHAIN), true)]), false), key);
    assert_eq!(after(&|q| keyed(q, vec![Instance { bypass: true, ..ducker(true) }]), false), ["Idle"]);
    assert_eq!(after(&|q| keyed(q, vec![foreign("OnBus")]), false), ["Idle", "OnBus"], "a plugin that is not there listens to nothing");
    // nothing plays on the bus: there is nothing to duck, and nothing plays into what is on it
    let alone = |q: &mut Project| (keyed(q, vec![ducker(true), foreign("OnBus")]), q.patterns[0].lanes.truncate(1)).1;
    assert_eq!(after(&alone, false), [""; 0]);
    // what is ducked is not heard
    assert_eq!(after(&|q| (keyed(q, vec![ducker(true)]), q.mixer.channels[bus].mute = true).1, false), [""; 0]);
    // the master, where the bus plays, is keyed as well as any
    let on_master = |q: &mut Project, inserts: Vec<Instance>| {
        keyed(q, vec![]);
        q.mixer.channels[own].sends[0].target_id = q.mixer.master_id;
        q.mixer.channels[master].inserts = inserts;
    };
    assert_eq!(after(&|q| on_master(q, vec![]), false), ["Idle"]);
    assert_eq!(after(&|q| on_master(q, vec![ducker(true)]), false), key);
    // a soloed strip is heard with what keys it
    let solo = |q: &mut Project, on: bool| {
        keyed(q, vec![ducker(on)]);
        (q.mixer.channels[bus].solo, q.mixer.channels[own].mute) = (true, false);
    };
    assert_eq!(after(&|q| solo(q, true), false), key);
    assert_eq!(after(&|q| solo(q, false), false), ["Idle"]);
    // stems: each strip is written by itself, so what is on it is missing from its own
    assert_eq!(after(&|q| (keyed(q, vec![]), q.mixer.channels[own].mute = false).1, true), key);
    // the switch is automated: on from beat 2 (tick 960) to beat 4 (2880), the notes start at beat 3 (1920)
    let automated = |range: OfflineOptions, points: &[(i64, f32)], on: bool| {
        use rawdawg_project::{AutomationCurve, AutomationMode, AutomationPoint, AutomationTarget, Interpolation};
        let mut q = p.clone();
        keyed(&mut q, vec![ducker(on)]);
        q.automation.push(AutomationCurve {
            id: rawdawg_types::CurveId::new(),
            name: "listens".into(),
            target: AutomationTarget { instance_id: q.mixer.channels[bus].inserts[0].id, param_id: switch.0 },
            points: points.iter().map(|&(t, value)| AutomationPoint { id: rawdawg_types::PointId::new(), tick: Tick(t), value, interpolation: Interpolation::Step }).collect(),
            mode: AutomationMode::Read,
            disabled: false,
            pattern_id: Some(q.patterns[0].id),
        });
        names(&q, &range, false)
    };
    let on_then_off = [(0, 0.0), (960, 1.0), (2880, 0.0)];
    assert_eq!(automated(range(0, 3840), &on_then_off, false), key);
    assert_eq!(automated(range(1920, 3840), &on_then_off, false), key, "on since before the range");
    assert_eq!(automated(range(1920, 3840), &[(0, 1.0), (960, 0.0)], true), ["Idle"], "off since before the range");
    assert_eq!(automated(range(0, 2400), &[(0, 0.0), (2880, 1.0)], false), ["Idle"], "on after it");
    assert_eq!(automated(range(0, 3840), &[(0, 0.0)], true), ["Idle"], "always off");
}

/// Issue #106: a cancelled or failed export had already deleted the stems of the one before.
#[test]
fn an_export_whose_files_would_be_one_is_refused_before_it_starts() {
    use rawdawg_audio_engine::offline::{ExportFormat, export_stems, export_with_stems};
    let root = std::env::temp_dir().join(format!("rawdawg-export-one-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let p = project_with_notes(&[(0, 960, 69)]);
    let opts = OfflineOptions { tail_seconds: 0.1, ..Default::default() };
    let format = ExportFormat::Wav(WavFormat::Pcm16);
    // what the stems are called
    let first = root.join("first");
    let (stems, _) = export_stems(&p, &opts, format, &first, &mut |_| true).unwrap();
    let name = stems[0].path.file_name().unwrap().to_str().unwrap().to_owned();
    let left = |dir: &std::path::Path| std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect::<Vec<_>>());
    let refused = |mix: &std::path::Path, dir: &std::path::Path| {
        let e = export_with_stems(&p, &opts, format, mix, dir, &[], &mut |s| panic!("{s:?}: started")).unwrap_err().to_string();
        assert!(e.contains("two files of this export"), "{e}");
    };
    // the mix is a stem of a folder that is not there: nothing is made
    let dir = root.join("new");
    refused(&dir.join(&name), &dir);
    refused(&dir.join(name.to_uppercase()), &dir);
    assert!(!dir.exists());
    // spelled another way, which shows once the folder is made: it goes again
    let spelled = root.join("first").join("..").join("new").join(&name);
    let e = export_with_stems(&p, &opts, format, &spelled, &dir, &[], &mut |_| true).unwrap_err().to_string();
    assert!(e.contains("two files of this export") && !dir.exists(), "{e}");
    // of one that is there
    std::fs::create_dir(&dir).unwrap();
    refused(&spelled, &dir);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&dir, root.join("link")).unwrap();
        refused(&root.join("link").join(&name), &dir);
        // or a link to a stem, which an export would write through
        let (stem, link) = (dir.join(&name), root.join("mix.wav"));
        std::fs::write(&stem, b"earlier").unwrap();
        std::os::unix::fs::symlink(&stem, &link).unwrap();
        refused(&link, &dir);
        assert_eq!((left(&dir).unwrap(), std::fs::read(&stem).unwrap()), (vec![name.clone()], b"earlier".to_vec()));
        std::fs::remove_file(&stem).unwrap();
    }
    assert!(left(&dir).unwrap().is_empty());
    // another name in the stems' folder is fine
    export_with_stems(&p, &opts, format, &dir.join("mix.wav"), &dir, &[], &mut |_| true).unwrap();
    assert_eq!(left(&dir).unwrap().len(), stems.len() + 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_export_leaves_files_it_did_not_make_alone() {
    use rawdawg_audio_engine::offline::{ExportFormat, ExportStep, RenderError, export_project};
    let root = std::env::temp_dir().join(format!("rawdawg-export-siblings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let p = project_with_notes(&[(0, 960, 69)]);
    let opts = OfflineOptions { tail_seconds: 0.1, ..Default::default() };
    let mix = root.join("mix.wav");
    std::fs::write(&mix, b"earlier").unwrap();
    // someone else's, with the names an export would take first (left by an export that was killed,
    // of a process that had this one's number), and a folder
    let pid = std::process::id();
    let mut others: Vec<_> = ["part", "old"].iter().flat_map(|e| [format!("rawdawg-{pid}.{e}"), format!("rawdawg-{pid}-0.{e}")]).map(|n| root.join(n)).collect();
    others.sort();
    for o in &others {
        std::fs::write(o, b"mine").unwrap();
    }
    let folders = [root.join(format!("rawdawg-{pid}-1.part")), root.join(format!("rawdawg-{pid}-1.old"))];
    folders.iter().for_each(|f| std::fs::create_dir(f).unwrap());
    let alone = || {
        assert!(others.iter().all(|o| std::fs::read(o).is_ok_and(|b| b == b"mine")), "{others:?}");
        assert!(folders.iter().all(|f| f.is_dir()));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1 + others.len() + folders.len(), "nothing else is left");
    };
    for at in [ExportStep::Writing(0, 1), ExportStep::Publishing] {
        assert!(matches!(export_project(&p, &opts, ExportFormat::Flac16, &mix, &mut |s| s != at), Err(RenderError::Cancelled)), "{at:?}");
        alone();
        assert_eq!(std::fs::read(&mix).unwrap(), b"earlier");
    }
    export_project(&p, &opts, ExportFormat::Flac16, &mix, &mut |_| true).unwrap();
    alone();
    assert!(std::fs::read(&mix).unwrap().starts_with(b"fLaC"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_export_can_have_the_longest_name_a_file_can_have() {
    use rawdawg_audio_engine::offline::{ExportFormat, RenderError, export_project, export_with_stems};
    // review of 2026-12-28: the temporary names were made longer than the export's own
    let root = std::env::temp_dir().join(format!("rawdawg-export-long-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let p = project_with_notes(&[(0, 960, 69)]);
    let opts = OfflineOptions { tail_seconds: 0.1, ..Default::default() };
    let mix = root.join(format!("{}.wav", "m".repeat(251)));
    // (every file here is as long: 255 is the most a name can have on the usual file systems)
    std::fs::write(&mix, b"earlier").unwrap();
    let dir = root.join("stems");
    let (files, _) = export_with_stems(&p, &opts, ExportFormat::Flac16, &root.join("short.flac"), &dir, &[], &mut |_| true).unwrap();
    std::fs::remove_file(root.join("short.flac")).unwrap();
    let superseded = dir.join(format!("07-{}.wav", "s".repeat(248)));
    std::fs::write(&superseded, b"earlier").unwrap();
    let old = [superseded.clone()];
    // set aside, and given back when the last stem finds a folder in its place
    let taken = &files.last().unwrap().path;
    std::fs::remove_file(taken).unwrap();
    std::fs::create_dir(taken).unwrap();
    let refused = export_with_stems(&p, &opts, ExportFormat::Flac16, &mix, &dir, &old, &mut |_| true);
    assert!(matches!(&refused, Err(RenderError::WriteOther { reason, .. }) if reason.contains("a folder has that name")), "{:?}", refused.err());
    assert!([&mix, &superseded].iter().all(|f| std::fs::read(f).unwrap() == b"earlier"));
    std::fs::remove_dir(taken).unwrap();
    // replaced, alone and with stems
    export_project(&p, &opts, ExportFormat::Flac16, &mix, &mut |_| true).unwrap();
    assert!(std::fs::read(&mix).unwrap().starts_with(b"fLaC"));
    export_with_stems(&p, &opts, ExportFormat::Wav(WavFormat::Pcm16), &mix, &dir, &old, &mut |_| true).unwrap();
    assert!(std::fs::read(&mix).unwrap().starts_with(b"RIFF"));
    assert!(!superseded.exists());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2, "nothing else is left");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn two_exports_to_the_same_files_leave_the_whole_of_one_of_them() {
    use rawdawg_audio_engine::offline::{ExportFormat, ExportStep, RenderError, export_with_stems};
    use std::sync::mpsc::channel;
    // review of 2026-12-31 (6569786974): A put its mix there, B its mix and every stem, then A its
    // stems, and both had succeeded
    let root = std::env::temp_dir().join(format!("rawdawg-export-two-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("stems");
    std::fs::create_dir_all(&dir).unwrap();
    let p = project_with_notes(&[(0, 960, 69)]);
    let mix = root.join("mix.wav");
    // told apart by how long they are
    let export = |frames_of: f64, on_step: &mut dyn FnMut(ExportStep) -> bool| {
        let opts = OfflineOptions { tail_seconds: frames_of, ..Default::default() };
        export_with_stems(&p, &opts, ExportFormat::Wav(WavFormat::Pcm16), &mix, &dir, &[], on_step)
    };
    let (files, _) = export(0.1, &mut |_| true).unwrap();
    let files: Vec<_> = std::iter::once(mix.clone()).chain(files.into_iter().map(|f| f.path)).collect();
    let sizes = || files.iter().map(|f| std::fs::metadata(f).unwrap().len()).collect::<std::collections::BTreeSet<_>>();
    let earlier = sizes();
    assert_eq!(earlier.len(), 1, "a mix and its stems are as long");
    let written = files.len() - 1;
    // the first has its files written and is about to put them there (`go_on`: or gives up); the
    // second, started then, gets as far as that too, and does not go on while the first is at it
    for (go_on, first_took_its_turn) in [(true, true), (false, false)] {
        let before = sizes();
        let ((at_it, wait_for_it), (let_go, held), (waits, wait_for_second)) = (channel(), channel::<()>(), channel());
        std::thread::scope(|s| {
            let export = &export;
            let first = s.spawn(move || {
                export(0.2, &mut |step| {
                    if step == ExportStep::Publishing {
                        at_it.send(()).unwrap();
                        // (not for ever: a test that fails has to end)
                        let _ = held.recv_timeout(std::time::Duration::from_secs(20));
                        return go_on;
                    }
                    true
                })
            });
            wait_for_it.recv().unwrap();
            let second = s.spawn(move || {
                let mut published = false;
                export(0.3, &mut |step| {
                    published |= step == ExportStep::Publishing;
                    if matches!(step, ExportStep::Writing(n, of) if n == of) || published {
                        let _ = waits.send(published);
                    }
                    true
                })
            });
            for _ in 0..5 {
                assert!(!wait_for_second.recv().unwrap(), "it waits");
            }
            assert_eq!(sizes(), before, "nothing is replaced meanwhile");
            // another folder has nothing to do with it; and one that waits can be cancelled
            let elsewhere = root.join("elsewhere");
            let opts = OfflineOptions { tail_seconds: 0.1, ..Default::default() };
            export_with_stems(&p, &opts, ExportFormat::Wav(WavFormat::Pcm16), &elsewhere.join("mix.wav"), &elsewhere, &[], &mut |_| true).unwrap();
            // (this one has only the stems' folder in common with them)
            let waits = &mut |step| !matches!(step, ExportStep::Writing(n, of) if n == of);
            let cancelled = export_with_stems(&p, &opts, ExportFormat::Wav(WavFormat::Pcm16), &elsewhere.join("second.wav"), &dir, &[], waits);
            assert!(matches!(cancelled, Err(RenderError::Cancelled)));
            let_go.send(()).unwrap();
            assert_eq!(first.join().unwrap().is_ok(), first_took_its_turn);
            let (_, stats) = second.join().unwrap().unwrap();
            // the second is the last: all of it is there
            assert_eq!(sizes().into_iter().collect::<Vec<_>>(), [44 + 4 * stats.frames as u64]);
        });
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), written, "nothing else is left");
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_file_with_the_name_of_the_folders_lock_outlives_every_export() {
    use rawdawg_audio_engine::offline::{ExportFormat, ExportStep, RenderError, export_with_stems};
    // review of 2026-12-31 (6571584095): on Windows an export took such a file for its lock, and
    // deleted it, also when it was cancelled
    let root = std::env::temp_dir().join(format!("rawdawg-export-lock-name-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("stems");
    std::fs::create_dir_all(&dir).unwrap();
    let theirs = [root.join("rawdawg-export.lock"), dir.join("rawdawg-export.lock")];
    theirs.iter().for_each(|f| std::fs::write(f, b"theirs").unwrap());
    let p = project_with_notes(&[(0, 960, 69)]);
    let opts = OfflineOptions { tail_seconds: 0.1, ..Default::default() };
    let export = |on_step: &mut dyn FnMut(ExportStep) -> bool| export_with_stems(&p, &opts, ExportFormat::Wav(WavFormat::Pcm16), &root.join("mix.wav"), &dir, &[], on_step);
    let intact = || theirs.iter().all(|f| std::fs::read(f).is_ok_and(|b| b == b"theirs"));
    for go_on in [false, true] {
        let mut waited = false;
        let done = export(&mut |step| {
            if step != ExportStep::Publishing {
                return true;
            }
            // another one meanwhile waits, and is cancelled
            let other = export(&mut |step| {
                assert_ne!(step, ExportStep::Publishing, "both at it");
                waited |= matches!(step, ExportStep::Writing(n, of) if n == of);
                !waited
            });
            assert!(matches!(other, Err(RenderError::Cancelled)));
            go_on
        });
        assert!(waited && done.is_ok() == go_on);
        assert!(intact(), "went on: {go_on}");
        assert_eq!(root.join("mix.wav").exists(), go_on);
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_export_names_the_earlier_stems_it_could_not_remove() {
    use rawdawg_audio_engine::offline::{ExportFormat, export_with_stems};
    // review of 2026-12-28 (6526474417): it reported success, with a stem of a deleted strip beside
    // the new ones, and said nothing
    let root = std::env::temp_dir().join(format!("rawdawg-export-stuck-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (dir, held) = (root.join("stems"), root.join("held"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&held).unwrap();
    let p = project_with_notes(&[(0, 960, 69)]);
    let opts = OfflineOptions { tail_seconds: 0.1, ..Default::default() };
    let (mix, goes) = (root.join("mix.wav"), dir.join("08-gone.wav"));
    // one that cannot be renamed: another program has it open (Windows), its folder is locked (Linux)
    let stays = if cfg!(windows) { dir.join("07-open.wav") } else { held.join("07-open.wav") };
    std::fs::write(&stays, b"earlier").unwrap();
    std::fs::write(&goes, b"earlier").unwrap();
    #[cfg(windows)]
    let open = {
        use std::os::windows::fs::OpenOptionsExt;
        // (FILE_SHARE_READ | FILE_SHARE_WRITE, not DELETE)
        std::fs::OpenOptions::new().read(true).share_mode(3).open(&stays).unwrap()
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::os::unix::fs::symlink(dir.join("01-Master.wav"), held.join("01-again.wav")).unwrap();
        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(held.join("probe"), b"").is_ok() {
            eprintln!("skipped: this user (root) may write anywhere");
            let _ = std::fs::remove_dir_all(root);
            return;
        }
    }
    let export = |old: &[std::path::PathBuf]| export_with_stems(&p, &opts, ExportFormat::Wav(WavFormat::Pcm16), &mix, &dir, old, &mut |_| true).unwrap();
    // one that stays, but is a new stem now (here a link to it), is not left over
    let (files, stats) = export(&[]);
    assert!(stats.still_there.is_empty());
    let mut old = vec![goes.clone(), stays.clone()];
    if cfg!(unix) {
        old.push(held.join("01-again.wav"));
        assert_eq!(old[2].canonicalize().unwrap(), files[0].path.canonicalize().unwrap());
    }
    let (files, stats) = export(&old);
    assert_eq!(stats.still_there, std::slice::from_ref(&stays));
    assert!(stats.warnings().is_empty(), "the new files are complete");
    assert!(!goes.exists() && std::fs::read(&stays).unwrap() == b"earlier");
    let extra = usize::from(cfg!(windows));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), files.len() + extra, "nothing else is left");
    #[cfg(windows)]
    drop(open);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // let go: the next export removes it, and has nothing to say
    let old: Vec<_> = files.iter().map(|f| f.path.clone()).chain([stays.clone()]).collect();
    let (files, stats) = export(&old);
    assert!(stats.still_there.is_empty(), "{:?}", stats.still_there);
    assert!(!stays.exists());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), files.len());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_export_that_does_not_finish_leaves_the_earlier_files_as_they_were() {
    use rawdawg_audio_engine::offline::{ExportFormat, ExportStep, RenderError, export_project, export_with_stems};
    let root = std::env::temp_dir().join(format!("rawdawg-stems-kept-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let p = project_with_notes(&[(0, 960, 69)]);
    let opts = OfflineOptions { tail_seconds: 0.1, ..Default::default() };
    let format = ExportFormat::Wav(WavFormat::Pcm16);
    let (mix, dir) = (root.join("mix.wav"), root.join("mix-stems"));
    let listing = || {
        let mut all: Vec<_> = [&root, &dir]
            .iter()
            .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
            .filter(|e| e.path().is_file())
            .map(|e| (e.path(), std::fs::read(e.path()).unwrap()))
            .collect();
        all.sort();
        all
    };
    // a first export that fails leaves nothing: not even the folder
    assert!(export_with_stems(&p, &opts, format, &root.join("gone").join("mix.wav"), &dir, &[], &mut |_| true).is_err());
    assert!(listing().is_empty() && !dir.exists());
    let (files, _) = export_with_stems(&p, &opts, format, &mix, &dir, &[], &mut |_| true).unwrap();
    std::fs::write(dir.join("07-Gone.wav"), b"an earlier stem").unwrap();
    std::fs::write(dir.join("notes.txt"), b"mine").unwrap();
    let old: Vec<_> = files.iter().map(|f| f.path.clone()).chain([dir.join("07-Gone.wav")]).collect();
    let before = listing();
    assert_eq!(before.len(), 1 + files.len() + 2);
    // another sound, so that a file written by mistake shows
    let p = project_with_notes(&[(0, 960, 50)]);
    // cancelled while it renders, between the files it writes, and when all are written
    let last = files.len();
    for at in [ExportStep::Rendering(5 * 256, 0), ExportStep::Writing(0, 0), ExportStep::Writing(last, 0), ExportStep::Publishing] {
        let go_on = |step: ExportStep| match (step, at) {
            // (the first report from there on: which frames are reported is the renderer's business)
            (ExportStep::Rendering(a, _), ExportStep::Rendering(b, _)) => a < b,
            (ExportStep::Writing(a, _), ExportStep::Writing(b, _)) => a != b,
            _ => step != at,
        };
        let cancelled = export_with_stems(&p, &opts, format, &mix, &dir, &old, &mut |s| go_on(s));
        assert!(matches!(cancelled, Err(RenderError::Cancelled)), "{at:?}");
        assert!(listing() == before, "cancelled at {at:?}");
        if at != ExportStep::Writing(last, 0) {
            assert!(matches!(export_project(&p, &opts, format, &mix, &mut |s| go_on(s)), Err(RenderError::Cancelled)), "{at:?}");
            assert!(listing() == before, "the mix alone, cancelled at {at:?}");
        }
    }
    // the last stem cannot be written (its name is longer than a file's may be)
    let mut unnamable = p.clone();
    unnamable.mixer.channels.last_mut().unwrap().name = "x".repeat(300);
    assert!(export_with_stems(&unnamable, &opts, format, &mix, &dir, &old, &mut |_| true).is_err());
    assert!(listing() == before, "failed");
    // all are written, but the last cannot get its name: the user has a folder there. The mix and
    // the other stems were replaced by then, and come back
    let taken = files.last().unwrap().path.clone();
    let stem = std::fs::read(&taken).unwrap();
    std::fs::remove_file(&taken).unwrap();
    std::fs::create_dir(&taken).unwrap();
    std::fs::write(taken.join("mine.txt"), b"mine").unwrap();
    // (and one that had no earlier file is not left behind)
    std::fs::remove_file(&files[0].path).unwrap();
    let without = listing();
    let failed = export_with_stems(&p, &opts, format, &mix, &dir, &old, &mut |_| true).unwrap_err();
    assert!(failed.to_string().contains("a folder has that name"), "{failed}");
    assert!(listing() == without && taken.join("mine.txt").is_file(), "failed while the files were taking their places");
    std::fs::remove_dir_all(&taken).unwrap();
    std::fs::write(&taken, stem).unwrap();
    // one that finishes replaces them all, and nothing else
    let (new, _) = export_with_stems(&p, &opts, format, &mix, &dir, &old, &mut |_| true).unwrap();
    let after = listing();
    let names: Vec<_> = after.iter().map(|(p, _)| p.file_name().unwrap().to_string_lossy().to_string()).collect();
    assert_eq!(after.len(), 1 + new.len() + 1, "{names:?}");
    assert!(names.contains(&"notes.txt".to_string()) && !names.contains(&"07-Gone.wav".to_string()), "{names:?}");
    assert_ne!(after.iter().find(|(p, _)| *p == mix), before.iter().find(|(p, _)| *p == mix), "the new mix");
    #[cfg(unix)]
    {
        // a link stays one, and the file it names is what is replaced, or comes back
        let (elsewhere, link) = (root.join("elsewhere.wav"), root.join("link.wav"));
        std::fs::write(&elsewhere, b"earlier").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        std::fs::remove_file(&taken).unwrap();
        std::fs::create_dir(&taken).unwrap();
        assert!(export_with_stems(&p, &opts, format, &link, &dir, &[], &mut |_| true).is_err());
        assert_eq!(std::fs::read(&elsewhere).unwrap(), b"earlier");
        export_project(&p, &opts, format, &link, &mut |_| true).unwrap();
        assert!(link.is_symlink() && std::fs::read(&elsewhere).unwrap().starts_with(b"RIFF"));
        // so does a link whose file is gone
        std::fs::remove_file(&elsewhere).unwrap();
        assert!(export_with_stems(&p, &opts, format, &link, &dir, &[], &mut |_| true).is_err());
        assert!(link.is_symlink() && !elsewhere.exists());
        assert!(std::fs::read_dir(&root).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".old")));
    }
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(unix)]
#[test]
fn a_stem_that_is_a_link_is_written_through_and_stays_when_it_is_exported_again() {
    use rawdawg_audio_engine::offline::{ExportFormat, export_with_stems};
    use std::os::unix::fs::symlink;
    // review of 2026-12-31 (6574466776): the app names every stem that is there as one of the earlier
    // export; a link among them was set aside, written through all the same, and deleted
    let root = std::env::temp_dir().join(format!("rawdawg-export-linked-stems-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (dir, disk, mix) = (root.join("mix-stems"), root.join("disk"), root.join("mix.wav"));
    [&dir, &disk].iter().for_each(|d| std::fs::create_dir_all(d).unwrap());
    let mut p = project_with_notes(&[(0, 960, 69)]);
    while p.mixer.channels.len() < 5 {
        let mut more = p.mixer.channels.last().unwrap().clone();
        (more.id, more.name) = (rawdawg_types::MixerChannelId::new(), format!("More {}", p.mixer.channels.len()));
        p.mixer.channels.push(more);
    }
    let opts = OfflineOptions { tail_seconds: 0.1, ..Default::default() };
    let format = ExportFormat::Wav(WavFormat::Pcm16);
    let (files, _) = export_with_stems(&p, &opts, format, &mix, &dir, &[], &mut |_| true).unwrap();
    // one leads to another disk by another stem that is a link too, one there by a link in that folder,
    // and one to a stem that is left over
    let relink = |stem: &std::path::Path, to: &std::path::Path| {
        std::fs::remove_file(stem).unwrap();
        symlink(to, stem).unwrap();
    };
    for f in ["one.wav", "two.wav", "theirs.wav"] {
        std::fs::write(disk.join(f), b"earlier").unwrap();
    }
    symlink(disk.join("one.wav"), dir.join("66-Way.wav")).unwrap();
    relink(&files[0].path, "66-Way.wav".as_ref());
    symlink("two.wav", disk.join("to two.wav")).unwrap();
    relink(&files[1].path, "../disk/to two.wav".as_ref());
    std::fs::write(dir.join("77-Gone.wav"), b"earlier").unwrap();
    relink(&files[2].path, "77-Gone.wav".as_ref());
    // and one into a folder, by links to it that are called like stems (review 6577347888: they went,
    // and the stem led to no file). So is a link to a folder that no stem leads through
    std::fs::create_dir(disk.join("storage")).unwrap();
    std::fs::write(disk.join("storage/kick.wav"), b"earlier").unwrap();
    symlink("56-Storage.wav", dir.join("55-Storage.wav")).unwrap();
    symlink(disk.join("storage"), dir.join("56-Storage.wav")).unwrap();
    symlink(disk.join("storage"), dir.join("57-Storage.wav")).unwrap();
    relink(&files[3].path, "55-Storage.wav/kick.wav".as_ref());
    // a stem that is left over goes; of one that is a link, the link
    std::fs::write(dir.join("88-Gone.wav"), b"earlier").unwrap();
    symlink(disk.join("theirs.wav"), dir.join("99-Gone.wav")).unwrap();
    symlink("nowhere.wav", dir.join("98-Gone.wav")).unwrap();
    let listing = || {
        let all = [root.clone(), dir.clone(), disk.clone(), disk.join("storage")].into_iter().flat_map(|d| std::fs::read_dir(d).unwrap()).map(|e| e.unwrap().path());
        all.filter(|p| !p.is_dir()).map(|p| (p.clone(), std::fs::read_link(&p).ok(), std::fs::read(&p).ok())).collect::<std::collections::BTreeSet<_>>()
    };
    let old: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
    // one that fails at the last stem gives everything back
    let last = files.last().unwrap().path.clone();
    let was = std::fs::read(&last).unwrap();
    std::fs::remove_file(&last).unwrap();
    std::fs::create_dir(&last).unwrap();
    let before = listing();
    assert!(export_with_stems(&p, &opts, format, &mix, &dir, &old, &mut |_| true).is_err());
    assert!(listing() == before, "{:?}", listing().iter().map(|(p, ..)| p).collect::<Vec<_>>());
    std::fs::remove_dir(&last).unwrap();
    std::fs::write(&last, was).unwrap();
    // one that goes through, twice
    let by_a_link: Vec<_> = old.iter().map(|stem| root.join("stems by a link").join(stem.file_name().unwrap())).collect();
    symlink(&dir, root.join("stems by a link")).unwrap();
    for old in [&old, &by_a_link] {
        let (_, stats) = export_with_stems(&p, &opts, format, &mix, &dir, old, &mut |_| true).unwrap();
        assert!(stats.still_there.is_empty());
        for f in &files {
            assert!(std::fs::read(&f.path).unwrap().starts_with(b"RIFF"), "{}", f.path.display());
        }
        assert!(files[..4].iter().all(|f| f.path.is_symlink()) && !last.is_symlink(), "the links stay");
        assert!(["one.wav", "two.wav", "storage/kick.wav"].iter().all(|f| std::fs::read(disk.join(f)).unwrap().starts_with(b"RIFF")));
        assert_eq!(std::fs::read(disk.join("theirs.wav")).unwrap(), b"earlier");
        let mut names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
        names.sort();
        let stay = ["55-Storage.wav", "56-Storage.wav", "57-Storage.wav", "66-Way.wav", "77-Gone.wav"];
        assert_eq!(names, files.iter().map(|f| f.path.clone()).chain(stay.map(|f| dir.join(f))).collect::<Vec<_>>());
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_playhead_says_whether_the_transport_looped_or_was_moved() {
    let limits = EngineLimits::DEFAULT;
    let p = rawdawg_project::Project::new_default("P", serde_json::to_value(rawdawg_synthesizer::Patch::default()).unwrap());
    let length = p.patterns[0].length_ticks.0;
    let plan = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut run = |handle: &mut rawdawg_audio_engine::EngineHandle, command: Option<EngineCommand>| {
        if let Some(c) = command {
            assert!(handle.send(c).is_ok());
        }
        engine.render_block(&mut l, &mut r);
        let at = handle.status.playhead();
        assert_eq!(at.tick, handle.status.position_tick.load(std::sync::atomic::Ordering::Relaxed));
        at
    };
    run(&mut handle, Some(EngineCommand::SetMode(TransportMode::Pattern)));
    let start = run(&mut handle, Some(EngineCommand::Play));
    let mut before = start;
    // on, block after block, then round the end: one loop, no jump
    let round = loop {
        let at = run(&mut handle, None);
        if at.tick < before.tick {
            break at;
        }
        assert_eq!((at.loops, at.jumps), (start.loops, start.jumps), "playing on");
        before = at;
    };
    assert!(before.tick > length - 20 && round.tick < 20, "{before:?} {round:?}");
    assert_eq!((round.loops_since(&before), round.jumps), (1, before.jumps));
    // the same two places with a seek between them: a jump, no loop
    let near_the_end = run(&mut handle, Some(EngineCommand::SeekTick(length - 40)));
    assert_eq!((near_the_end.loops, near_the_end.jumps), (round.loops, round.jumps + 1));
    let back = run(&mut handle, Some(EngineCommand::SeekTick(0)));
    assert!(back.tick < 20 && back.loops == round.loops && back.jumps == round.jumps + 2, "{back:?}");
    // so are a Stop and a change of mode; a pause is neither
    let paused = run(&mut handle, Some(EngineCommand::Pause));
    let on = run(&mut handle, Some(EngineCommand::Play));
    assert_eq!((paused.jumps, on.jumps, on.loops), (back.jumps, back.jumps, back.loops));
    let song = run(&mut handle, Some(EngineCommand::SetMode(TransportMode::Song)));
    let stopped = run(&mut handle, Some(EngineCommand::Stop));
    assert_eq!((song.jumps, stopped.jumps, stopped.tick), (on.jumps + 1, on.jumps + 2, 0));
}
