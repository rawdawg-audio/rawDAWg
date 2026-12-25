//! An effect with latency makes everything later by the same amount, and nothing else: each
//! project is played with the latency and without it, and must sound the same, shifted
//! (ADR 0024; issues #138, #141, #143, #144, #146).

use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
use rawdawg_audio_engine::engine::Engine;
use rawdawg_audio_engine::offline::{OfflineOptions, render_project, render_project_with};
use rawdawg_audio_engine::plan::compile;
use rawdawg_dsp::math::peak;
use rawdawg_project::{AutomationCurve, Clip, ClipContent, Instance, Interpolation, LoopRange, MixerChannel, Note, Project, Send, SendTap, Track};
use rawdawg_rt::alloc_guard::{GuardAllocator, measure_rt};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::{Db, Pan, SampleRate, Tick};
use rawdawg_types::{ClipId, MixerChannelId, NoteId, TrackId};
use std::path::{Path, PathBuf};

#[global_allocator]
static GUARD: GuardAllocator = GuardAllocator;

const LATENCY: u32 = 1024;

fn latency_insert(frames: u32) -> Instance {
    Instance::native(rawdawg_effects::testfx::TYPE_ID, serde_json::json!({ "version": 1, "params": { "latency": f64::from(frames) / 4096.0 } }))
}

/// The same project (the same ids, which the synth's phases come from) without its latency.
fn prompt(late: &Project) -> Project {
    let mut p = late.clone();
    for i in p.mixer.channels.iter_mut().flat_map(|m| m.inserts.iter_mut()).filter(|i| i.type_id.as_str() == rawdawg_effects::testfx::TYPE_ID) {
        i.state = latency_insert(0).state;
    }
    p
}

fn note(tick: i64, duration: i64, pitch: u8) -> Note {
    Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(tick),
        duration_ticks: Tick(duration),
        pitch,
        velocity: 0.9,
        channel: 0,
    }
}

fn strip(p: &mut Project, name: &str, inserts: Vec<Instance>) -> MixerChannelId {
    let id = MixerChannelId::new();
    let master = p.mixer.master_id;
    p.mixer.channels.push(MixerChannel {
        id,
        name: name.into(),
        color: None,
        gain_db: Db::UNITY,
        pan: Pan::CENTER,
        mute: false,
        solo: false,
        inserts,
        sends: vec![],
        output_id: Some(master),
    });
    id
}

/// One synth on a strip with `inserts`, playing `notes` in a one-bar pattern.
fn synth(notes: &[(i64, i64, u8)], inserts: Vec<Instance>) -> (Project, MixerChannelId) {
    let mut p = Project::new_default("t", serde_json::json!({}));
    p.patterns[0].lanes[0].notes = notes.iter().map(|(t, d, k)| note(*t, *d, *k)).collect();
    let id = strip(&mut p, "Strip", inserts);
    p.channels[0].mixer_id = id;
    (p, id)
}

/// A folder with a 0.5 s tone, and a clip of it at `start` on a track of its own per mixer channel.
fn add_clips(tag: &str, p: &mut Project, to: &[Option<MixerChannelId>], start: i64) -> PathBuf {
    let root = std::env::temp_dir().join(format!("rawdawg-latency-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let wav = root.join("tone.wav");
    let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(&wav, spec).unwrap();
    for i in 0..24_000 {
        w.write_sample(((std::f64::consts::TAU * 440.0 * f64::from(i) / 48_000.0).cos() * 8000.0) as i16).unwrap();
    }
    w.finalize().unwrap();
    let dir = root.join("A.rawdawg");
    rawdawg_project::save_project_dir(&dir, p).unwrap();
    let asset = rawdawg_project::assets::import_asset(&dir, &wav).unwrap();
    p.assets.push(asset.clone());
    for mixer_id in to {
        let track_id = TrackId::new();
        p.tracks.push(Track { id: track_id, name: "Audio".into(), color: None, mute: false, solo: false, height: None, mixer_id: *mixer_id });
        p.clips.push(Clip {
            split_from: None,
            id: ClipId::new(),
            track_id,
            start_tick: Tick(start),
            length_ticks: Tick(960),
            muted: false,
            content: ClipContent::Audio {
                asset_id: asset.id.clone(),
                source_offset_frames: 0,
                source_length_frames: 24_000,
                gain_db: Db(0.0),
                fade_in_frames: 0,
                fade_out_frames: 0,
                playback_rate: 1.0,
                fade_in_offset_frames: 0,
                fade_out_offset_frames: 0,
            },
        });
    }
    dir
}

/// What a device would get: `frames` frames after `commands`, the plan published again (as an
/// edit elsewhere does) before the blocks in `swaps`.
fn played(p: &Project, dir: Option<&Path>, commands: Vec<EngineCommand>, frames: usize, swaps: &[usize]) -> Vec<f32> {
    let limits = EngineLimits::DEFAULT;
    // (the master limiter looks ahead 48 frames)
    let p = &Project { mixer: rawdawg_project::Mixer { master_protection: false, ..p.mixer.clone() }, ..p.clone() };
    let mut cache = rawdawg_audio_engine::ProjectAssetCache::new(dir.map(Path::to_path_buf));
    cache.sync(dir.map(Path::to_path_buf), p);
    let first = compile(p, 1, 256, &limits, &Default::default(), &cache).unwrap();
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(first.plan);
    for c in commands {
        handle.send(c).ok().unwrap();
    }
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut out = Vec::with_capacity(frames + 256);
    let mut b = 0;
    while out.len() < frames {
        if swaps.contains(&b) {
            let next = compile(p, 2 + b as u64, 256, &limits, &first.fingerprints, &cache).unwrap();
            handle.publish_plan(next.plan).ok().unwrap();
        }
        let (_, allocations) = measure_rt(|| engine.render_block(&mut l, &mut r));
        assert_eq!(allocations, 0, "block {b} allocates");
        out.extend_from_slice(&l);
        handle.collect_retired();
        b += 1;
    }
    assert_eq!(engine.status().dropped_events.get(), 0);
    out
}

/// `late` is `prompt`, `by` frames later.
fn assert_shifted(what: &str, late: &[f32], prompt: &[f32], by: usize) {
    assert!(peak(prompt) > 0.05, "{what}: something plays");
    assert_eq!(peak(&late[..by]), 0.0, "{what}: nothing before");
    let (at, worst) = late[by..].iter().zip(prompt).map(|(a, b)| (a - b).abs()).enumerate().fold((0, 0.0f32), |m, x| if x.1 > m.1 { x } else { m });
    assert!(worst < 1e-4, "{what}: differs by {worst} at frame {at}");
}

#[test]
fn audio_clips_stay_with_the_synths_they_play_beside() {
    // a synth late on its strip, a clip on the master and one on the late strip's own input
    let (late, dir) = {
        let (mut p, _) = synth(&[(0, 240, 69), (1920, 960, 64)], vec![latency_insert(LATENCY)]);
        let late_bus = strip(&mut p, "Bus", vec![]);
        p.mixer.channels.iter_mut().find(|m| m.name == "Strip").unwrap().output_id = Some(late_bus);
        let dir = add_clips("clips", &mut p, &[None, Some(late_bus)], 480);
        let track_id = p.tracks[0].id;
        p.clips.push(Clip {
            split_from: None,
            id: ClipId::new(),
            track_id,
            start_tick: Tick(0),
            length_ticks: Tick(3840),
            muted: false,
            content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: false },
        });
        (p, dir)
    };
    // also when the project is edited while the clips play (at 12 000 frames, block 47, for 0.5 s)
    for swaps in [&[][..], &[48, 60, 61, 100]] {
        let play = |p: &Project| played(p, Some(&dir), vec![EngineCommand::SetMode(TransportMode::Song), EngineCommand::Play], 96_000, swaps);
        assert_shifted("clips", &play(&late), &play(&prompt(&late)), LATENCY as usize);
    }
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn the_metronome_and_the_count_in_click_with_the_music_that_is_heard() {
    let late = synth(&[(0, 240, 69), (960, 240, 69), (1920, 240, 69)], vec![latency_insert(LATENCY)]).0;
    for (what, start) in [("metronome", EngineCommand::Play), ("count-in", EngineCommand::PlayWithCountIn { beats: 2 })] {
        for swaps in [&[][..], &[3, 5, 95, 190]] {
            // (a swap in the middle of a click too)
            let play = |p: &Project| played(p, None, vec![EngineCommand::SetMetronome(true), start.clone()], 120_000, swaps);
            assert_shifted(what, &play(&late), &play(&prompt(&late)), LATENCY as usize);
        }
    }
}

#[test]
fn a_sidechain_reaches_each_insert_with_the_audio_it_acts_on() {
    let gate = || {
        let on = serde_json::json!({ "version": 1, "params": { "sidechain": 1.0, "attack": 0.0, "hold": 0.2, "release": 0.2 } });
        Instance::native("native.fx.gate", on)
    };
    // a held pad through the gate, opened by a kick on another strip that is not heard itself;
    // latency before, between and after the gates, and bypassed
    let project = |a: u32, b: u32, bypass: bool| {
        let mut first = latency_insert(a);
        first.bypass = bypass;
        let (mut p, pad) = synth(&[(0, 3840, 57)], vec![first, gate(), latency_insert(b), gate()]);
        let kick = strip(&mut p, "Kick", vec![]);
        let mut ch = p.channels[0].clone();
        ch.id = rawdawg_types::ChannelId::new();
        ch.instrument.id = rawdawg_types::InstanceId::new();
        ch.mixer_id = kick;
        p.patterns[0].lanes.push(rawdawg_project::Lane { channel_id: ch.id, notes: vec![note(960, 120, 45), note(2880, 120, 45)], controllers: vec![] });
        p.channels.push(ch);
        let k = p.mixer.channels.iter_mut().find(|m| m.id == kick).unwrap();
        k.mute = true;
        k.sends.push(Send { target_id: pad, level_db: Db::UNITY, tap: SendTap::PreFader, sidechain: true });
        p
    };
    for (a, b, bypass) in [(LATENCY, 0, false), (LATENCY, 512, false), (0, 512, false), (LATENCY, 256, true)] {
        let late = project(a, b, bypass);
        for swaps in [&[][..], &[95, 96, 97, 300]] {
            let play = |p: &Project| played(p, None, vec![EngineCommand::Play], 110_000, swaps);
            let reference = play(&prompt(&late));
            assert!(peak(&reference[20_000..23_900]) < 0.01 && peak(&reference[24_500..26_000]) > 0.05, "the kick on beat 2 opens the pad");
            assert_shifted(&format!("sidechain, latency {a} and {b}, bypassed {bypass}"), &play(&late), &reference, (a + b) as usize);
        }
    }
}

#[test]
fn automation_reaches_each_insert_with_the_audio_it_acts_on() {
    let gain = || Instance::native("native.fx.stereo", serde_json::json!({}));
    // a held note, its gain drawn over the pattern up to its very end: at the loop's end the last
    // values are still on their way to the insert when the transport is back at the start. The
    // second insert is on the bus the late strip feeds
    let late = {
        let (mut p, id) = synth(&[(0, 3840, 57)], vec![latency_insert(LATENCY), gain()]);
        let bus = strip(&mut p, "Bus", vec![gain()]);
        p.mixer.channels.iter_mut().find(|m| m.id == id).unwrap().output_id = Some(bus);
        for (mixer, points) in [
            (id, [(0, 0.2, Interpolation::Linear), (1920, 0.8, Interpolation::Linear), (3800, 0.3, Interpolation::Linear), (3835, 0.75, Interpolation::Step)]),
            (bus, [(0, 0.7, Interpolation::Linear), (700, 0.4, Interpolation::Step), (2000, 0.7, Interpolation::Step), (3830, 0.5, Interpolation::Step)]),
        ] {
            let instance_id = p.mixer.channels.iter().find(|m| m.id == mixer).unwrap().inserts.last().unwrap().id;
            p.automation.push(AutomationCurve {
                id: rawdawg_types::CurveId::new(),
                name: "gain".into(),
                target: rawdawg_project::AutomationTarget { instance_id, param_id: rawdawg_effects::stereo::P_GAIN },
                points: points
                    .map(|(t, value, interpolation)| rawdawg_project::AutomationPoint { id: rawdawg_types::PointId::new(), tick: Tick(t), value, interpolation })
                    .to_vec(),
                mode: rawdawg_project::AutomationMode::Read,
                disabled: false,
                pattern_id: Some(p.patterns[0].id),
            });
        }
        p
    };
    for swaps in [&[][..], &[100, 374, 375, 376, 377, 500]] {
        // three passes of the loop (96 000 frames each: it wraps in block 375)
        let play = |p: &Project| played(p, None, vec![EngineCommand::Play], 260_000, swaps);
        assert_shifted("automation", &play(&late), &play(&prompt(&late)), LATENCY as usize);
    }
}

#[test]
fn an_export_and_its_stems_start_with_the_song_and_hold_its_end() {
    let (late, dir) = {
        let (mut p, _) = synth(&[(0, 240, 69), (3360, 480, 64)], vec![latency_insert(LATENCY)]);
        let dry = strip(&mut p, "Dry", vec![]);
        let (s, d) = (p.mixer.channels.iter().find(|m| m.name == "Strip").unwrap().id, dry);
        let dir = add_clips("export", &mut p, &[Some(s), Some(d)], 0);
        let track_id = p.tracks[0].id;
        p.clips.push(Clip {
            split_from: None,
            id: ClipId::new(),
            track_id,
            start_tick: Tick(0),
            length_ticks: Tick(3840),
            muted: false,
            content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(0), looped: false },
        });
        p.r#loop = Some(LoopRange { start_tick: Tick(0), end_tick: Tick(3840), enabled: false });
        (p, dir)
    };
    for (unprotected, start, block) in [(true, 0, 256), (false, 0, 256), (true, 240, 256), (true, 0, 333)] {
        let render = |p: &Project, stems: bool| {
            let opts = OfflineOptions {
                mode: TransportMode::Song,
                start_tick: Tick(start),
                tail_seconds: 0.0,
                block_frames: block,
                unprotected,
                project_dir: Some(dir.to_path_buf()),
                ..Default::default()
            };
            if !stems {
                return (render_project(p, &opts).unwrap().0, Vec::new());
            }
            let mut buffers = Vec::new();
            let (l, _, stats) = render_project_with(p, &opts, &mut |_, _| true, Some(&mut buffers)).unwrap();
            assert_eq!(stats.frames, l.len());
            let names: Vec<String> = p.mixer.channels.iter().map(|m| m.name.clone()).collect();
            (l, buffers.into_iter().zip(names).map(|((_, l, _), n)| (n, l)).collect())
        };
        let what = format!("unprotected {unprotected}, from {start}, blocks of {block}");
        let ((a, a_stems), (b, b_stems)) = (render(&late, true), render(&prompt(&late), true));
        assert_eq!(a.len(), 96_000 - start as usize * 25);
        assert_shifted(&what, &a, &b, 0);
        assert!(peak(&a[..64]) > 0.05, "{what}: the first frames are the song's");
        assert!(peak(&a[a.len() - 64..]) > 0.01, "{what}: so are the last");
        assert_eq!(a_stems.len(), late.mixer.channels.len());
        for ((name, x), (_, y)) in a_stems.iter().zip(&b_stems) {
            if name != "Insert 1" {
                // (nothing plays on it)
                assert_shifted(&format!("{what}: stem {name}"), x, y, 0);
            }
        }
        // the mix is the same with and without stems
        assert!(render(&late, false).0 == a, "{what}");
    }
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[test]
fn a_loop_shorter_than_the_latency_keeps_all_its_automation() {
    use rawdawg_effects::stereo::{P_BALANCE, P_GAIN, P_PAN, P_WIDTH};
    // 600 frames a pass, 4 096 late: the values of seven passes wait at once
    let (mut p, id) = synth(&[(0, 24, 57)], vec![latency_insert(4096), Instance::native("native.fx.stereo", serde_json::json!({}))]);
    p.patterns[0].length_ticks = Tick(24);
    let instance_id = p.mixer.channels.iter().find(|m| m.id == id).unwrap().inserts[1].id;
    for param_id in [P_GAIN, P_PAN, P_BALANCE, P_WIDTH] {
        p.automation.push(AutomationCurve {
            id: rawdawg_types::CurveId::new(),
            name: "dense".into(),
            target: rawdawg_project::AutomationTarget { instance_id, param_id },
            points: (0..24)
                .map(|t| rawdawg_project::AutomationPoint { id: rawdawg_types::PointId::new(), tick: Tick(t), value: 0.3 + 0.02 * t as f32, interpolation: Interpolation::Step })
                .collect(),
            mode: rawdawg_project::AutomationMode::Read,
            disabled: false,
            pattern_id: Some(p.patterns[0].id),
        });
    }
    let play = |p: &Project| played(p, None, vec![EngineCommand::Play], 60_000, &[]);
    assert_shifted("short loop", &play(&p), &play(&prompt(&p)), 4096);
}

#[test]
fn monitored_input_is_heard_at_once() {
    use rawdawg_audio_io::capture::CaptureBlock;
    let (mut p, _) = synth(&[], vec![latency_insert(LATENCY)]);
    p.mixer.master_protection = false;
    let limits = EngineLimits::DEFAULT;
    let compiled = compile(&p, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap();
    assert_eq!(compiled.output_latency, LATENCY);
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(compiled.plan);
    let (mut input, queue) = rawdawg_rt::ControlQueue::create::<CaptureBlock>(4);
    engine.set_monitor_queue(Some(queue));
    let master = engine.master_index();
    handle.send(EngineCommand::SetMonitor(Some(master))).ok().unwrap();
    let mut block = CaptureBlock { frames: 64, ..Default::default() };
    block.left[..64].fill(0.25);
    input.push(block).ok().unwrap();
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    engine.render_block(&mut l, &mut r);
    assert!(l[..64].iter().all(|v| (*v - 0.25).abs() < 1e-6), "{:?}", &l[..4]);
}
