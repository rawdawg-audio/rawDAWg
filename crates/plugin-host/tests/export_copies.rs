//! ADR 0025: the copy of a hosted plugin that an export plays.
//!
//! rawDAWg's own CLAP and VST3 modules are hosted twice. One instance plays in a live engine,
//! as in the app. A second one is made the way an export makes it (offline mode, the playing
//! instance's state, the export's sample rate and block size) and is rendered by the offline
//! renderer on another thread, while the first goes on playing.

use rawdawg_audio_engine::commands::EngineCommand;
use rawdawg_audio_engine::engine::Engine;
use rawdawg_audio_engine::externals::{ExternalPlugins, PluginRole, PreparedExternals};
use rawdawg_audio_engine::offline::{Export, OfflineOptions, RenderError, render_project};
use rawdawg_audio_engine::plan::{compile, compile_with};
use rawdawg_dsp::BusLayout;
use rawdawg_dsp::math::rms;
use rawdawg_dsp::processor::{PrepareSpec, Processor};
use rawdawg_plugin_host::clap::{ClapInstance, ModuleCache};
use rawdawg_plugin_host::vst3::{Vst3Instance, Vst3ModuleCache, Vst3Processor, describe_vst3_module};
use rawdawg_plugin_host::{HostedInstance, hosted_mut};
use rawdawg_project::{Instance, Note, PluginFormat, Project};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::{SampleRate, Tick};
use rawdawg_types::{InstanceId, NoteId};
use std::collections::HashMap;
use std::path::PathBuf;

/// Playback's block size.
const BLOCK: usize = 256;

fn built_module(package: &str, name: &str) -> PathBuf {
    let status = std::process::Command::new(env!("CARGO")).args(["build", "-q", "-p", package]).status().expect("cargo build");
    assert!(status.success());
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    let p = dir.join(if cfg!(target_os = "windows") { format!("{name}.dll") } else { format!("lib{name}.so") });
    assert!(p.is_file(), "{}", p.display());
    p
}

/// A `.vst3` bundle of our module (written under a temporary name: tests run in parallel and
/// none may load a file another is still copying).
fn vst3_bundle() -> PathBuf {
    static BUNDLE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUNDLE
        .get_or_init(|| {
            let module = built_module("rawdawg-plugin-vst3", "rawdawg_vst3");
            let base = std::env::temp_dir().join(format!("rawdawg-export-copies-{}", std::process::id()));
            let arch = if cfg!(target_os = "windows") { "x86_64-win" } else { "x86_64-linux" };
            let dir = base.join("rawDAWg.vst3").join("Contents").join(arch);
            std::fs::create_dir_all(&dir).unwrap();
            let target = dir.join(if cfg!(target_os = "windows") { "rawDAWg.vst3" } else { "rawDAWg.so" });
            let tmp = dir.join("partial.tmp");
            std::fs::copy(&module, &tmp).unwrap();
            std::fs::rename(&tmp, &target).unwrap();
            base.join("rawDAWg.vst3")
        })
        .clone()
}

/// Makes instances of our delay and our synth in one format: the main-thread instance, and the
/// project instance that names it.
type Make<'a> = &'a mut dyn FnMut(&str) -> (Box<dyn Processor>, Instance);

fn with_clap(test: impl FnOnce(Make<'_>)) {
    let path = built_module("rawdawg-plugin-clap", "rawdawg_clap");
    // SAFETY: our own freshly built module.
    let library = unsafe { rawdawg_plugin_host::describe::describe_clap_library(&path) }.expect("describe");
    let mut cache = ModuleCache::default();
    test(&mut |kind| {
        let id = if kind == "delay" { "rawdawg.fx.delay" } else { "rawdawg.synth" };
        let desc = library.plugins.iter().find(|p| p.plugin_id == id).unwrap().clone();
        // SAFETY: described above.
        let module = unsafe { cache.load(&library.path) }.expect("load");
        (Box::new(ClapInstance::new(module, &desc).expect("instantiate")), Instance::external(PluginFormat::Clap, id, &desc.name, &desc.vendor, &desc.version, None))
    });
}

fn with_vst3(test: impl FnOnce(Make<'_>)) {
    // SAFETY: our own freshly built module.
    let library = unsafe { describe_vst3_module(&vst3_bundle()) }.expect("describe");
    let mut cache = Vst3ModuleCache::default();
    test(&mut |kind| {
        let name = if kind == "delay" { "rawDAWg Delay" } else { "rawDAWg Synth" };
        let desc = library.plugins.iter().find(|p| p.name == name).unwrap().clone();
        // SAFETY: described above.
        let module = unsafe { cache.load(&library.path) }.expect("load");
        (Box::new(Vst3Instance::new(module, &desc).expect("instantiate")), Instance::external(PluginFormat::Vst3, &desc.plugin_id, &desc.name, &desc.vendor, &desc.version, None))
    });
}

fn hosted(p: &mut Box<dyn Processor>) -> &mut dyn HostedInstance {
    hosted_mut(p.as_mut()).expect("a hosted plugin")
}

/// The instances that play, as the app's mirrors are.
struct Live(HashMap<InstanceId, Box<dyn Processor>>);

impl ExternalPlugins for Live {
    fn instantiate(&mut self, inst: &Instance, _role: PluginRole, spec: &PrepareSpec) -> Result<Option<Box<dyn Processor>>, String> {
        match self.0.get_mut(&inst.id) {
            Some(live) => hosted(live).activate_for_rt(spec).map(Some),
            None => Ok(None),
        }
    }
}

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

fn play(engine: &mut Engine, blocks: usize) -> Vec<f32> {
    let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
    let mut out = Vec::with_capacity(blocks * BLOCK);
    for _ in 0..blocks {
        engine.render_block(&mut l, &mut r);
        out.extend_from_slice(&l);
    }
    out
}

fn max_diff(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max)
}

/// The copy of `live` that an export makes: in offline mode, with the state `live` holds now,
/// activated for `spec`. The instance and its audio half.
fn export_copy(make: Make<'_>, kind: &str, live: &dyn Processor, spec: &PrepareSpec) -> (Box<dyn Processor>, Box<dyn Processor>) {
    let (mut copy, _) = make(kind);
    hosted(&mut copy).set_offline().expect("offline");
    let state = live.save_state();
    assert!(!state.is_empty());
    copy.load_state(&state).expect("state");
    let half = hosted(&mut copy).activate_for_rt(spec).expect("activate");
    (copy, half)
}

/// An export of a project whose delay is a hosted plugin, made while that plugin plays: the file
/// is the native delay's, with the setting the playing one has, and playback goes on untouched.
fn an_export_plays_its_copy_while_the_plugin_plays_on(format: PluginFormat, make: Make<'_>) {
    let limits = EngineLimits::DEFAULT;
    // the native delay with more feedback than it starts with, as the reference
    let feedback = rawdawg_effects::make_effect("native.fx.delay", None).unwrap().descriptors().iter().find(|d| d.key == "feedback").map(|d| d.id).unwrap();
    let mut set = rawdawg_effects::make_effect("native.fx.delay", None).unwrap();
    assert!(set.set_param(feedback, 0.7));
    let mut native = project_with_notes(&[(0, 960, 69), (1920, 480, 72)]);
    native.mixer.channels[0].inserts.push(Instance::native("native.fx.delay", serde_json::from_slice(&set.save_state()).unwrap()));
    // the hosted one: the project stores nothing of the setting, only the plugin that plays has it
    let (mut live, ext) = make("delay");
    let id = ext.id;
    assert!(live.set_param(feedback, 0.7));
    let mut project = native.clone();
    project.mixer.channels[0].inserts[0] = ext;
    assert!(project.instance(id).unwrap().state.is_null());

    // playback, at 48 kHz: the hosted project beside the native one
    let mut mirrors = Live(HashMap::from([(id, live)]));
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), BLOCK, &limits);
    drop(engine.install_plan(compile_with(&project, 1, BLOCK, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets, &mut mirrors).unwrap().plan));
    let (mut engine_n, mut handle_n) = Engine::new(SampleRate(48_000), BLOCK, &limits);
    drop(engine_n.install_plan(compile(&native, 1, BLOCK, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan));
    handle.send(EngineCommand::Play).unwrap();
    handle_n.send(EngineCommand::Play).unwrap();
    let d = max_diff(&play(&mut engine, 60), &play(&mut engine_n, 60));
    assert!(d < 1e-5, "playback of the hosted delay is the native delay's (max diff {d})");

    // Export is pressed: at another rate, with a tail
    let opts = OfflineOptions { sample_rate: Some(SampleRate(44_100)), tail_seconds: 1.0, ..Default::default() };
    let reference = render_project(&native, &opts).unwrap().0;
    assert!(rms(&reference[60_000..]) > 1e-3, "the reference has echoes");
    let (mut copy, mut half) = export_copy(&mut *make, "delay", mirrors.0[&id].as_ref(), &opts.prepare_spec(&project));
    if format == PluginFormat::Vst3 {
        assert!(half.as_any_mut().downcast_mut::<Vst3Processor>().expect("the VST3 half").renders_offline(), "told to process offline");
    }
    let mut prepared = PreparedExternals::default();
    prepared.insert(id, half);
    // the render runs on a thread of its own, with the audio half only
    let (snapshot, options) = (project.clone(), opts.clone());
    let worker = std::thread::spawn(move || {
        let (l, _, stats) = Export::of(&snapshot, &options, &mut prepared, &mut |_| false).render(&mut |_, _| true, None).unwrap();
        (l, stats)
    });
    // meanwhile the plugin plays on
    let d = max_diff(&play(&mut engine, 60), &play(&mut engine_n, 60));
    assert!(d < 1e-5, "playback during the export (max diff {d})");
    let (exported, stats) = worker.join().unwrap();
    assert!(stats.left_out.is_empty(), "{:?}", stats.left_out);
    let d = max_diff(&exported, &reference);
    assert!(d < 1e-5, "the export is the native delay's, with the playing plugin's feedback (max diff {d})");

    // the render's thread has ended: the copy takes its audio half back and goes, here
    assert!(hosted(&mut copy).is_active(), "active until its half is back");
    hosted(&mut copy).collect_returns();
    assert!(!hosted(&mut copy).is_active());
    assert_eq!(hosted(&mut copy).problem_count(), 0);
    drop(copy);
    // and the one that plays is as it was
    let live = mirrors.0.get_mut(&id).unwrap();
    assert!(hosted(live).is_active());
    let d = max_diff(&play(&mut engine, 60), &play(&mut engine_n, 60));
    assert!(d < 1e-5, "playback after the export (max diff {d})");
}

#[test]
fn a_clap_plugin_plays_in_an_export_through_a_copy_while_it_plays_on() {
    with_clap(|make| an_export_plays_its_copy_while_the_plugin_plays_on(PluginFormat::Clap, make));
}

#[test]
fn a_vst3_plugin_plays_in_an_export_through_a_copy_while_it_plays_on() {
    with_vst3(|make| an_export_plays_its_copy_while_the_plugin_plays_on(PluginFormat::Vst3, make));
}

/// A hosted instrument's copy plays the export's notes, at the level the playing one is set to.
fn an_instruments_copy_plays_the_notes_with_the_playing_ones_setting(make: Make<'_>) {
    let mut project = project_with_notes(&[(0, 960, 69)]);
    let (mut live, ext) = make("synth");
    let id = ext.id;
    project.channels[0].instrument = ext;
    let opts = OfflineOptions { tail_seconds: 0.5, ..Default::default() };
    let spec = opts.prepare_spec(&project);
    let mut export = |live: &dyn Processor| {
        let (mut copy, half) = export_copy(&mut *make, "synth", live, &spec);
        let mut prepared = PreparedExternals::default();
        prepared.insert(id, half);
        let (snapshot, options) = (project.clone(), opts.clone());
        let (l, stats) = std::thread::spawn(move || {
            let (l, _, stats) = Export::of(&snapshot, &options, &mut prepared, &mut |_| false).render(&mut |_, _| true, None).unwrap();
            (l, stats)
        })
        .join()
        .unwrap();
        assert!(stats.left_out.is_empty(), "{:?}", stats.left_out);
        hosted(&mut copy).collect_returns();
        assert!(!hosted(&mut copy).is_active() && hosted(&mut copy).problem_count() == 0);
        l
    };
    let loud = export(live.as_ref());
    assert!(rms(&loud[4_096..40_000]) > 0.02, "the hosted synth plays the note");
    let f = rawdawg_dsp::analysis::dominant_frequency(&loud[4_096..40_000], 48_000.0);
    assert!((f - 440.0).abs() < 0.5, "{f}");
    // its level is turned down in the plugin that plays: the next export has that
    let gain = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let was = live.param(gain).expect("the synth has a master gain");
    assert!(live.set_param(gain, was * 0.5));
    let quiet = export(live.as_ref());
    let (a, b) = (rms(&loud[4_096..40_000]), rms(&quiet[4_096..40_000]));
    assert!(b > 0.0 && b < a * 0.8, "quieter: {b} after {a}");
}

#[test]
fn a_clap_instruments_copy_plays_the_notes_with_the_playing_ones_setting() {
    with_clap(an_instruments_copy_plays_the_notes_with_the_playing_ones_setting);
}

#[test]
fn a_vst3_instruments_copy_plays_the_notes_with_the_playing_ones_setting() {
    with_vst3(an_instruments_copy_plays_the_notes_with_the_playing_ones_setting);
}

/// Invariant 3: a copy made for another sample rate, or for smaller blocks, fails the export;
/// it never plays. And it is put in offline mode before it is activated, not after.
fn a_copy_made_for_another_configuration_fails_the_export(make: Make<'_>) {
    let mut project = project_with_notes(&[(0, 960, 69)]);
    let (live, ext) = make("delay");
    let id = ext.id;
    project.mixer.channels[0].inserts.push(ext);
    let opts = OfflineOptions { sample_rate: Some(SampleRate(44_100)), ..Default::default() };
    let right = opts.prepare_spec(&project);
    assert_eq!((right.sample_rate, right.max_frames), (44_100.0, 256));
    for wrong in [PrepareSpec { sample_rate: 48_000.0, ..right }, PrepareSpec { max_frames: 128, ..right }, PrepareSpec::new(48_000.0, BLOCK, BusLayout::Stereo)] {
        let (mut copy, half) = export_copy(&mut *make, "delay", live.as_ref(), &wrong);
        assert!(hosted(&mut copy).set_offline().is_err(), "not once it is active");
        let mut prepared = PreparedExternals::default();
        prepared.insert(id, half);
        let mut rendered = false;
        let r = Export::of(&project, &opts, &mut prepared, &mut |_| true).render(
            &mut |_, _| {
                rendered = true;
                true
            },
            None,
        );
        assert!(matches!(r, Err(RenderError::Compile(_))), "{:?}", r.map(|r| r.2));
        assert!(!rendered);
        drop(prepared);
        hosted(&mut copy).collect_returns();
        assert!(!hosted(&mut copy).is_active(), "its half came back");
    }
}

#[test]
fn a_clap_copy_made_for_another_configuration_fails_the_export() {
    with_clap(a_copy_made_for_another_configuration_fails_the_export);
}

#[test]
fn a_vst3_copy_made_for_another_configuration_fails_the_export() {
    with_vst3(a_copy_made_for_another_configuration_fails_the_export);
}

/// Issue #247: a setting made while the plugin is not active waits for it. A state loaded since
/// replaces it, for the plugin itself and for the copy an export makes of it.
fn a_loaded_state_replaces_the_settings_that_waited(make: Make<'_>) {
    let gain = rawdawg_types::ParamId(rawdawg_synthesizer::params::MASTER_GAIN);
    let (mut live, ext) = make("synth");
    let was = live.param(gain).unwrap();
    let before = live.save_state();
    assert!(live.set_param(gain, was * 0.5));
    let turned_down = live.save_state();
    live.load_state(&before).unwrap();
    let mut project = project_with_notes(&[(0, 960, 69)]);
    let id = ext.id;
    project.channels[0].instrument = ext;
    let opts = OfflineOptions { tail_seconds: 0.0, ..Default::default() };
    let spec = opts.prepare_spec(&project);
    let mut level = |state: &[u8]| {
        let (mut of, _) = make("synth");
        of.load_state(state).unwrap();
        let (mut copy, half) = export_copy(&mut *make, "synth", of.as_ref(), &spec);
        let mut prepared = PreparedExternals::default();
        prepared.insert(id, half);
        let (l, _, _) = Export::of(&project, &opts, &mut prepared, &mut |_| false).render(&mut |_, _| true, None).unwrap();
        drop(prepared);
        hosted(&mut copy).collect_returns();
        rms(&l[4_096..40_000])
    };
    let (loud, quiet) = (level(&before), level(&turned_down));
    assert!(quiet > 0.0 && quiet < loud * 0.8, "a setting that waits is in the state: {quiet}, {loud}");
    let after = level(&live.save_state());
    assert!((after - loud).abs() < loud * 0.01, "{after}, not {loud}");
}

#[test]
fn a_state_loaded_into_a_clap_plugin_replaces_the_settings_that_waited() {
    with_clap(a_loaded_state_replaces_the_settings_that_waited);
}

#[test]
fn a_state_loaded_into_a_vst3_plugin_replaces_the_settings_that_waited() {
    with_vst3(a_loaded_state_replaces_the_settings_that_waited);
}
