//! ADR 0025: what a CLAP plugin is told when it becomes the copy an export plays.
//!
//! rawDAWg's own CLAP plugins have no use for CLAP's `render` extension, so a plugin of this
//! test stands in for the third-party ones that do: it records the render mode it is given, and
//! comes in three kinds: one that takes offline mode, one that declines it, and one that says it
//! can only run in real time.

use clack_extensions::render::{PluginRender, PluginRenderImpl, RenderMode};
use clack_host::prelude::PluginEntry;
use clack_plugin::entry::prelude::*;
use clack_plugin::prelude::*;
use rawdawg_dsp::BusLayout;
use rawdawg_dsp::processor::PrepareSpec;
use rawdawg_plugin_host::catalog::PluginDescription;
use rawdawg_plugin_host::clap::{ClapInstance, LoadedModule};
use std::ffi::CStr;
use std::sync::Mutex;

/// Every render mode a plugin of this test was given: (plugin id, mode).
static TOLD: Mutex<Vec<(&'static str, RenderMode)>> = Mutex::new(Vec::new());

const TAKES: &str = "test.render.takes";
const DECLINES: &str = "test.render.declines";
const REAL_TIME: &str = "test.render.realtime";

struct Probe;
struct Shared {
    id: &'static str,
}
struct MainThread<'a> {
    shared: &'a Shared,
}
struct Audio;

impl<'a> PluginShared<'a> for Shared {}
impl<'a> PluginMainThread<'a, Shared> for MainThread<'a> {}

impl<'a> PluginAudioProcessor<'a, Shared, MainThread<'a>> for Audio {
    fn activate(_host: HostAudioProcessorHandle<'a>, _main_thread: &MainThread<'a>, _shared: &'a Shared, _config: PluginAudioConfiguration) -> Result<Self, PluginError> {
        Ok(Audio)
    }
    fn process(&mut self, _process: Process, _audio: clack_plugin::prelude::Audio, _events: Events) -> Result<ProcessStatus, PluginError> {
        Ok(ProcessStatus::ContinueIfNotQuiet)
    }
}

impl PluginRenderImpl for MainThread<'_> {
    fn has_hard_realtime_requirement(&self) -> bool {
        self.shared.id == REAL_TIME
    }
    fn set(&self, mode: RenderMode) -> Result<(), PluginError> {
        TOLD.lock().unwrap().push((self.shared.id, mode));
        if self.shared.id == DECLINES { Err(PluginError::Message("no offline mode")) } else { Ok(()) }
    }
}

impl Plugin for Probe {
    type AudioProcessor<'a> = Audio;
    type Shared<'a> = Shared;
    type MainThread<'a> = MainThread<'a>;

    fn declare_extensions(builder: &mut PluginExtensions<Self>, _shared: Option<&Shared>) {
        builder.register::<PluginRender>();
    }
}

struct Factory {
    plugins: Vec<(&'static str, PluginDescriptor)>,
}

impl PluginFactoryImpl for Factory {
    fn plugin_count(&self) -> u32 {
        self.plugins.len() as u32
    }
    fn plugin_descriptor(&self, index: u32) -> Option<&PluginDescriptor> {
        self.plugins.get(index as usize).map(|p| &p.1)
    }
    fn create_plugin<'a>(&'a self, host_info: HostInfo<'a>, plugin_id: &CStr) -> Option<PluginInstance<'a>> {
        let (id, descriptor) = self.plugins.iter().find(|p| p.0.as_bytes() == plugin_id.to_bytes())?;
        let id = *id;
        Some(PluginInstance::new::<Probe>(host_info, descriptor, move |_host| Ok(Shared { id }), |_host, shared| Ok(MainThread { shared })))
    }
}

struct ProbeEntry {
    factory: PluginFactoryWrapper<Factory>,
}

impl Entry for ProbeEntry {
    fn new(_bundle_path: Option<&CStr>) -> Result<Self, EntryLoadError> {
        let plugins = [TAKES, DECLINES, REAL_TIME].into_iter().map(|id| (id, PluginDescriptor::new(id, id))).collect();
        Ok(Self { factory: PluginFactoryWrapper::new(Factory { plugins }) })
    }
    fn declare_factories<'a>(&'a self, builder: &mut EntryFactories<'a>) {
        builder.register_factory(&self.factory);
    }
}

fn instance(id: &str) -> ClapInstance {
    let module = LoadedModule::linked(PluginEntry::load_from_clack::<ProbeEntry>(c"/test").expect("entry"));
    let described: PluginDescription =
        serde_json::from_value(serde_json::json!({ "format": "clap", "plugin_id": id, "name": id, "is_instrument": false, "is_effect": true })).unwrap();
    ClapInstance::new(module, &described).expect("instantiate")
}

fn told(id: &str) -> Vec<RenderMode> {
    TOLD.lock().unwrap().iter().filter(|t| t.0 == id).map(|t| t.1).collect()
}

#[test]
fn a_copy_for_an_export_is_told_offline_before_it_is_activated_and_a_real_time_plugin_refuses() {
    let spec = PrepareSpec::new(48_000.0, 256, BusLayout::Stereo);
    // a plugin that plays is told nothing: it renders in real time, which is where a plugin starts
    let mut playing = instance(TAKES);
    let half = playing.activate_for_rt(&spec).expect("activate");
    assert!(told(TAKES).is_empty(), "{:?}", told(TAKES));
    // not once it is active: the mode is for the next activation
    assert!(playing.set_offline().is_err());
    assert!(told(TAKES).is_empty());
    drop(half);
    playing.collect_returns();
    // the copy an export plays is told offline, then activated
    let mut copy = instance(TAKES);
    copy.set_offline().expect("offline");
    assert_eq!(told(TAKES), [RenderMode::Offline]);
    let half = copy.activate_for_rt(&spec).expect("activate");
    assert_eq!(told(TAKES), [RenderMode::Offline], "once");
    drop(half);
    copy.collect_returns();
    assert!(!copy.is_active());

    // a plugin that declines offline mode renders as it plays: the export has it all the same
    let mut declines = instance(DECLINES);
    declines.set_offline().expect("it still plays");
    assert_eq!(told(DECLINES), [RenderMode::Offline]);
    drop(declines.activate_for_rt(&spec).expect("activate"));
    declines.collect_returns();

    // a plugin that can only run in real time cannot be in an export, and is not switched
    let mut real_time = instance(REAL_TIME);
    let why = real_time.set_offline().expect_err("refused");
    assert!(why.contains("real time"), "{why}");
    assert!(told(REAL_TIME).is_empty());
}
