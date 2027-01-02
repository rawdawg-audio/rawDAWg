//! CLAP export of rawDAWg native processors (PLUGIN_API.md §2, PLUG-01).
//!
//! The format layer is thin: CLAP note/param events are translated into
//! [`TimedEvent`]s and the shared [`Processor`] renders audio. No DSP lives here.
//! One generic plugin type ([`RawPlugin`]) wraps any native processor; the
//! factory ([`RawFactory`]) exposes the flagship synth (`rawdawg.synth`) and
//! every listed effect family (`rawdawg.fx.<family>`) from the format-neutral
//! catalogue in `rawdawg_plugin_api`. Supported extensions: audio ports (stereo
//! main in/out, stereo sidechain where the effect reads one), note ports
//! (instrument), params, state, latency and tail.
//!
//! Effects additionally expose the wrapper parameters `Bypass` and `Mix`
//! (`rawdawg_plugin_api::wrap`), shared with the VST3 export, so an exported
//! reverb behaves like its insert in rawDAWg and its state loads in both formats.

mod gui;

use clack_extensions::audio_ports::{AudioPortFlags, AudioPortInfo, AudioPortInfoWriter, AudioPortType, PluginAudioPorts, PluginAudioPortsImpl};
use clack_extensions::latency::{HostLatency, PluginLatency, PluginLatencyImpl};
use clack_extensions::note_ports::{NoteDialect, NoteDialects, NotePortInfo, NotePortInfoWriter, PluginNotePorts, PluginNotePortsImpl};
use clack_extensions::params::{
    HostParams, ParamDisplayWriter, ParamInfo, ParamInfoFlags, ParamInfoWriter, ParamRescanFlags, PluginAudioProcessorParams, PluginMainThreadParams, PluginParams,
};
use clack_extensions::state::{PluginState, PluginStateImpl};
use clack_extensions::tail::{PluginTail, PluginTailImpl, TailLength};
use clack_plugin::entry::prelude::*;
use clack_plugin::prelude::*;
use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, Tail, TransportSegment, TransportView};
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_plugin_api::ExportedPlugin;
use rawdawg_plugin_api::wrap::{EffectWrapper, parse_state, save_envelope, wrapper_descriptors};
use rawdawg_rt::mailbox::{Mailbox, MailboxReceiver, MailboxSender};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent, sort_delivery_with};
use rawdawg_types::{ParamDescriptor, ParamId, ParamMapping};
use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

pub use rawdawg_plugin_api::exported::{FX_CLAP_ID_PREFIX, SYNTH_CLAP_ID, URL, VENDOR, clap_id_for_native, native_type_id_for_clap};
pub use rawdawg_plugin_api::wrap::{WRAP_BYPASS, WRAP_MIX};

/// Maximum events translated per process call (bounded, preallocated): other events and
/// releases, each within its own allowance.
const MAX_EVENTS: usize = rawdawg_types::limits::MAX_BLOCK_EVENTS + rawdawg_types::limits::RELEASE_ALLOWANCE;
/// Transport segments taken from one block: its start and a segment for each transport event
/// among the events inspected (review 6404702383: a cap of its own below that dropped a stop
/// after 63 updates). Preallocated at activation.
const MAX_SEGMENTS: usize = rawdawg_types::limits::MAX_INSPECTED_EVENTS + 1;
/// Maximum frames per process call we prepare for; larger host blocks are split.
const MAX_FRAMES: usize = 8192;
/// Hard cap for host-provided state blobs.
const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;

/// One plugin the entry exposes: the catalogue entry plus its CLAP descriptor.
pub struct Exported {
    pub plugin: ExportedPlugin,
    descriptor: PluginDescriptor,
    /// Owned feature strings the descriptor was built from (kept for the entry's lifetime).
    _features: Vec<CString>,
}

impl std::ops::Deref for Exported {
    type Target = ExportedPlugin;
    fn deref(&self) -> &ExportedPlugin {
        &self.plugin
    }
}

impl Exported {
    fn new(plugin: ExportedPlugin) -> Self {
        let features: Vec<CString> = plugin.clap_features().into_iter().filter_map(|f| CString::new(f).ok()).collect();
        let descriptor = PluginDescriptor::new(&plugin.clap_id, &plugin.name)
            .with_vendor(VENDOR)
            .with_url(URL)
            .with_version(rawdawg_types::VERSION)
            .with_description(plugin.description)
            .with_features(features.iter().map(|c| c.as_c_str()));
        Self { plugin, descriptor, _features: features }
    }
    pub fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }
    /// Display name as the host sees it (`rawDAWg Reverb`).
    pub fn display_name(&self) -> String {
        self.plugin.name.clone()
    }
}

/// Every plugin the entry exports (synth first, then the catalogue effects).
pub fn exported_plugins() -> Vec<Exported> {
    rawdawg_plugin_api::exported_plugins().into_iter().map(Exported::new).collect()
}

/// The generic plugin type: every exported plugin is an instance of it.
pub struct RawPlugin;

/// State the main thread, the audio thread and the editor share. Behind an `Arc` so the
/// editor (which outlives no plugin call but must be `'static`) can hold it.
///
/// The main thread and the audio thread each have the plugin's state: `main` is what a host
/// saves and reads and the editor shows, the audio thread's processor and wrapper are what
/// plays. Changes cross between them tagged ([`gui::Tag`]) with a load generation, the number of
/// states loaded so far, so a state the host loads replaces the changes made before it on both
/// sides, and with a count of the editor's edits per parameter, so both sides settle on the
/// value the audio thread applied last:
/// - an edit made in the editor is in `main` at once, counted, and goes to the audio thread in
///   [`Self::edits`], tagged with the generation it was made in and its count; the audio thread
///   plays it in a block of that generation;
/// - the host's parameter changes reach the audio thread alone. It applies a block's editor
///   edits first, then the host's changes by time, and passes those to `main` in
///   [`Self::played`], tagged with the generation of its block ([`AudioLink::begin`]) and the
///   count of the last edit of that parameter it applied. `main` takes on a value of its own
///   generation that includes its latest edit of the parameter: an edit still on its way to the
///   audio thread is applied after that value, so it wins on both sides;
/// - a state loaded while active goes to the audio thread whole (processor and wrapper values)
///   in a mailbox ([`Shared::load_state`]), which it installs at its next block. A state with
///   another latency waits for the host to restart the plugin: only its generation goes, in
///   place of a state still in the mailbox. The latency of an activation never changes, a
///   replaced state never plays, and every load reaches the audio thread, in order.
pub struct Core {
    /// The state a host saves and reads, and the editor shows ([`Self::main`]).
    main: Mutex<MainState>,
    /// Loads so far: the generation of `main`. Changed only with `main` locked (main thread
    /// only). The audio thread learns of each from the mailbox ([`Handoff`]).
    generation: AtomicU16,
    is_synth: bool,
    has_mix: bool,
    /// Parameter edits made in the editor, for the audio thread (or an inactive flush) to
    /// apply and report to the host.
    edits: gui::PendingEdits,
    /// The values the audio thread played, for `main` to take on (same slots as `edits`).
    played: gui::PendingEdits,
}

/// The main thread's copy of the plugin's state. Its processor is made exactly as the audio
/// thread's is, from the same state and prepared with the same spec ([`Shared::prepared`]):
/// both accept the same parameter writes (a processor's limits can follow its preparation, the
/// synth's voice pool for one), so applying the same writes keeps them equal.
struct MainState {
    processor: Box<dyn Processor>,
    /// The preparation of `processor`: the active one's, or the last one's.
    spec: PrepareSpec,
    bypass: bool,
    /// Wet/dry, 0..=1.
    mix: f32,
    is_synth: bool,
    has_mix: bool,
    /// The editor's edits so far, per slot of [`Core::edits`].
    edit_seq: Vec<u16>,
}

impl MainState {
    /// Set a visible parameter, the wrapper's or the processor's.
    fn set(&mut self, id: u32, value: f32) {
        match id {
            WRAP_BYPASS if !self.is_synth => self.bypass = value >= 0.5,
            WRAP_MIX if self.has_mix => self.mix = value.clamp(0.0, 1.0),
            id => {
                self.processor.set_param(ParamId(id), value);
            }
        }
    }
    /// Current normalized value of a visible parameter (wrapper or processor).
    fn value(&self, id: u32) -> Option<f32> {
        match id {
            WRAP_BYPASS if !self.is_synth => Some(if self.bypass { 1.0 } else { 0.0 }),
            WRAP_MIX if self.has_mix => Some(self.mix),
            id => self.processor.param(ParamId(id)),
        }
    }
}

impl Core {
    /// The main-thread state, with every change the host made while the plugin was active since
    /// the last load (main thread only).
    fn main(&self) -> Option<std::sync::MutexGuard<'_, MainState>> {
        let mut main = self.main.lock().ok()?;
        self.played.drain(self.generation.load(Ordering::Relaxed), |i, id, flags, n, tag| {
            if flags & gui::VALUE != 0 && tag.seq == main.edit_seq[i] {
                main.set(id, n);
            }
        });
        Some(main)
    }

    /// Current normalized value of a visible parameter (wrapper or processor).
    fn value(&self, id: u32) -> Option<f32> {
        self.main()?.value(id)
    }

    /// An edit made in the editor: in the main-thread state now, as `main` takes it (a processor
    /// may cap a write, as the synth caps its voice count, or refuse it: `main` keeps the value
    /// taken as the one asked for, which is what the editor shows), and queued as taken, in the
    /// order the edits are made, for the audio thread, which takes it again where it plays it
    /// ([`AudioLink::take_edits`]): the host and `main` get the value taken there, as what
    /// `main` had may have changed meanwhile.
    fn edit(&self, id: u32, value: f32) {
        let Some(mut main) = self.main() else { return };
        main.set(id, value);
        let Some(i) = self.edits.slot(id) else { return };
        let Some(taken) = main.value(id) else { return };
        if taken != value {
            main.set(id, taken);
        }
        main.edit_seq[i] = gui::next_seq(main.edit_seq[i]);
        self.edits.push_value(i, taken, gui::Tag { generation: self.generation.load(Ordering::Relaxed), seq: main.edit_seq[i] });
    }
}

/// Thread-safe shared state: the authoritative processor state for the main
/// thread (parameters, save/load). The audio processor owns a separate
/// prepared instance; parameter changes flow through CLAP events.
pub struct Shared<'a> {
    exported: &'a Exported,
    core: Arc<Core>,
    /// Latency of the active (or default-prepared) processor, for the latency extension: fixed
    /// from one activation to its deactivation.
    latency: AtomicU32,
    /// While active: the main thread's end of the mailbox to the audio thread.
    loader: Mutex<Option<Loader>>,
}

/// The main thread's end of the handoff to the active audio processor.
struct Loader {
    mailbox: MailboxSender<Handoff>,
}

/// A load, for the audio thread.
enum Handoff {
    /// A state to play from the next block.
    Play(Loaded),
    /// Load `generation` waits for the restart: the activation plays on, and the changes made
    /// from now on belong to that load.
    Restart { generation: u16 },
}

/// A state loaded while active, prepared for the audio thread.
struct Loaded {
    processor: Box<dyn Processor>,
    bypass: bool,
    mix: f32,
    generation: u16,
}

/// What became of a state the host loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadOutcome {
    /// Inactive: the next activation plays it.
    Inactive,
    /// The audio thread plays it from its next block.
    Playing,
    /// It has another latency: the host's restart plays it.
    AtRestart,
}

impl std::ops::Deref for Shared<'_> {
    type Target = Core;
    fn deref(&self) -> &Core {
        &self.core
    }
}

impl<'a> PluginShared<'a> for Shared<'a> {}

impl<'a> Shared<'a> {
    fn new(exported: &'a Exported) -> Result<Self, PluginError> {
        let mut main = exported.make().map_err(|_| PluginError::Message("processor construction failed"))?;
        // A default preparation gives hosts a sensible latency before activation.
        let spec = PrepareSpec::new(48_000.0, 512, BusLayout::Stereo);
        let _ = main.prepare(&spec);
        let latency = main.latency_frames();
        let wrapper = wrapper_descriptors(exported.is_synth(), exported.has_mix);
        let ids: Vec<u32> = main.descriptors().iter().filter(|d| !d.flags.hidden).chain(wrapper.iter()).map(|d| d.id.0).collect();
        let (is_synth, has_mix) = (exported.is_synth(), exported.has_mix);
        let core = Core {
            main: Mutex::new(MainState { processor: main, spec, bypass: false, mix: 1.0, is_synth, has_mix, edit_seq: vec![0; ids.len()] }),
            generation: AtomicU16::new(0),
            is_synth,
            has_mix,
            edits: gui::PendingEdits::new(ids.iter().copied()),
            played: gui::PendingEdits::new(ids.into_iter()),
        };
        let core = Arc::new(core);
        #[cfg(test)]
        host_tests::created(&core);
        Ok(Self { exported, core, latency: AtomicU32::new(latency), loader: Mutex::new(None) })
    }
    fn wrapper_descriptors(&self) -> &'static [ParamDescriptor] {
        wrapper_descriptors(self.exported.is_synth(), self.exported.has_mix)
    }
    fn native_descriptors(&self) -> &'static [ParamDescriptor] {
        self.main.lock().map(|m| m.processor.descriptors()).unwrap_or(&[])
    }
    /// Only non-hidden descriptors are exposed to hosts; wrapper params come last.
    fn visible(&self) -> impl Iterator<Item = &'static ParamDescriptor> {
        self.native_descriptors().iter().filter(|d| !d.flags.hidden).chain(self.wrapper_descriptors().iter())
    }
    fn descriptor_by_id(&self, id: u32) -> Option<&'static ParamDescriptor> {
        self.native_descriptors().iter().chain(self.wrapper_descriptors().iter()).find(|d| d.id.0 == id)
    }
    /// Serialized state: raw processor state for the synth; the shared envelope for effects.
    fn save_state(&self) -> Result<Vec<u8>, PluginError> {
        let main = self.main().ok_or(PluginError::Message("state lock poisoned"))?;
        let bytes = main.processor.save_state();
        if self.exported.is_synth() {
            return Ok(bytes);
        }
        save_envelope(self.exported.native_type_id, &bytes, main.bypass, main.mix).map_err(|_| PluginError::Message("state serialization failed"))
    }
    /// Accepts both the envelope and a bare processor state (app preset). A state the audio
    /// thread could not take changes nothing. While active, the audio thread plays the state
    /// from its next block, unless its latency differs from the activation's: then it waits for
    /// the host's restart, and the audio thread goes on with what it plays.
    fn load_state(&self, bytes: &[u8]) -> Result<LoadOutcome, PluginError> {
        let parsed = if self.exported.is_synth() {
            rawdawg_plugin_api::wrap::ParsedState { processor: bytes.to_vec(), bypass: None, mix: None }
        } else {
            parse_state(self.exported.native_type_id, bytes).map_err(|_| PluginError::Message("state belongs to a different rawDAWg plugin or is malformed"))?
        };
        let poisoned = || PluginError::Message("state lock poisoned");
        let mut main = self.main().ok_or_else(poisoned)?;
        let mut loader = self.loader.lock().map_err(|_| poisoned())?;
        // the main copy made as the audio thread's (see `MainState`)
        let fresh = self.prepared(&parsed.processor, &main.spec)?;
        let prepared = match loader.as_ref() {
            Some(_) => Some(self.prepared(&parsed.processor, &main.spec)?),
            None => None,
        };
        main.processor = fresh;
        if let Some(b) = parsed.bypass {
            main.bypass = b;
        }
        if let Some(m) = parsed.mix {
            main.mix = m.clamp(0.0, 1.0);
        }
        let generation = self.generation.load(Ordering::Relaxed).wrapping_add(1);
        let outcome = match (loader.as_mut(), prepared) {
            (Some(l), Some(processor)) if processor.latency_frames() == self.latency.load(Ordering::Relaxed) => {
                l.mailbox.send(Handoff::Play(Loaded { processor, bypass: main.bypass, mix: main.mix, generation }));
                LoadOutcome::Playing
            }
            (Some(l), Some(_)) => {
                // in place of a state sent before: it plays no more than this one before the
                // restart, and the changes made for it are replaced on both sides
                l.mailbox.send(Handoff::Restart { generation });
                LoadOutcome::AtRestart
            }
            _ => LoadOutcome::Inactive,
        };
        self.generation.store(generation, Ordering::Relaxed);
        Ok(outcome)
    }
    /// A processor with the processor state `state`, prepared with `spec`: how the audio
    /// thread's and the main copy's are made, so they accept the same parameter writes.
    fn prepared(&self, state: &[u8], spec: &PrepareSpec) -> Result<Box<dyn Processor>, PluginError> {
        let mut p = self.exported.make().map_err(|_| PluginError::Message("processor construction failed"))?;
        p.load_state(state).map_err(|_| PluginError::Message("invalid state rejected; current state kept"))?;
        p.prepare(spec).map_err(|_| PluginError::Message("prepare failed"))?;
        Ok(p)
    }
    /// Start an activation: the audio thread's state, the main thread's prepared for it, and its
    /// end of the mailbox.
    fn link(&self, spec: PrepareSpec) -> Result<(Loaded, AudioLink), PluginError> {
        let poisoned = || PluginError::Message("state lock poisoned");
        let mut main = self.main().ok_or_else(poisoned)?;
        let state = main.processor.save_state();
        let processor = self.prepared(&state, &spec)?;
        // the main copy made as the audio thread's (see `MainState`)
        main.processor = self.prepared(&state, &spec)?;
        main.spec = spec;
        let (mailbox, loads) = Mailbox::create();
        *self.loader.lock().map_err(|_| poisoned())? = Some(Loader { mailbox });
        let generation = self.generation.load(Ordering::Relaxed);
        let link = AudioLink { loads, installed: generation, applied: main.edit_seq.clone(), batch: Vec::with_capacity(main.edit_seq.len()) };
        Ok((Loaded { processor, bypass: main.bypass, mix: main.mix, generation }, link))
    }
}

/// The audio thread's end of the state handoff ([`Core`]).
struct AudioLink {
    loads: MailboxReceiver<Handoff>,
    /// The generation of the last load the audio thread took: of the state it plays, or of a
    /// load that waits for the restart.
    installed: u16,
    /// The count of the last editor edit applied, per slot of [`Core::edits`].
    applied: Vec<u16>,
    /// The editor's edits a block took, to say what each took once all are written: slot, id,
    /// flags, the value written. Room for every slot, so taking never allocates.
    batch: Vec<(usize, u32, u8, f32)>,
}

/// A step of taking the editor's edits ([`AudioLink::take_edits`]).
#[derive(Debug, Clone, Copy)]
enum Play {
    /// Write the value of an edit (at the block's start).
    Write(u32, f32),
    /// Once every edit of the block is written: the value the processor took for one, written
    /// as that value (`None`: the parameter has no value).
    Taken(u32, f32),
}

impl AudioLink {
    /// At the start of a block or an active flush: take the last load made while active and go
    /// on with its state, from silence, as a plugin activated with it would (allocates and frees
    /// nothing); or, for a load that waits for the restart, on with the state that plays.
    /// Returns the generation the block's parameter changes belong to: the last load's.
    ///
    /// Every load sends ([`Shared::load_state`]), the latest in place of those not taken yet, so
    /// a block knows of every load before the edits made after it, and plays none of the edits
    /// a later load replaced.
    fn begin(&mut self, processor: &mut Box<dyn Processor>, wrapper: Option<&mut EffectWrapper>) -> u16 {
        let installed = &mut self.installed;
        self.loads.receive(|handoff| match handoff {
            Handoff::Play(loaded) => {
                std::mem::swap(processor, &mut loaded.processor);
                // (with the keys the player holds: an arpeggio goes on)
                processor.keep_playing_from(loaded.processor.as_mut());
                if let Some(w) = wrapper {
                    // a fresh activation's: no audio from before the load, the mix at once
                    w.bypass = loaded.bypass;
                    w.reset(loaded.mix);
                }
                *installed = loaded.generation;
            }
            Handoff::Restart { generation } => *installed = *generation,
        });
        self.installed
    }

    /// Take the editor's edits for a block of generation `block`, where the block plays them (at
    /// its start, before the host's changes): `play(Play::Write(id, value))` writes each, then,
    /// once all are written, `play(Play::Taken(id, value))` gives the value the processor took
    /// for each (it may cap or refuse a write; `None`: the parameter has no value), which
    /// `report(id, flags, value)` sends to the host and which goes to `main`. The values are
    /// `main`'s, which took the edits in the order they were made; the processor takes the
    /// edits of a block together, whatever order its slots come in, so a block holding two
    /// edits ends as two blocks holding one each would. The host's changes the block plays
    /// later follow, on both sides.
    fn take_edits(&mut self, core: &Core, block: u16, mut play: impl FnMut(Play) -> Option<f32>, mut report: impl FnMut(u32, u8, f32)) {
        let (applied, batch) = (&mut self.applied, &mut self.batch);
        core.edits.drain(block, |i, id, flags, n, tag| {
            // a replaced edit counts too: `main` has it, then the load
            if flags & (gui::VALUE | gui::REPLACED) != 0 {
                applied[i] = tag.seq;
            }
            if flags & gui::VALUE != 0 {
                play(Play::Write(id, n));
            }
            if batch.len() < batch.capacity() {
                batch.push((i, id, flags, n));
            }
        });
        for (i, id, flags, n) in self.batch.drain(..) {
            if flags & gui::VALUE == 0 {
                report(id, flags, n);
                continue;
            }
            match play(Play::Taken(id, n)) {
                Some(v) => {
                    core.played.push_played(i, v, gui::Tag { generation: block, seq: self.applied[i] });
                    report(id, flags, v);
                }
                None => report(id, flags & !gui::VALUE, n),
            }
        }
    }

    /// A value of the host's, played in a block of generation `block`, for `main` (lock-free).
    fn note_played(&self, core: &Core, block: u16, id: u32, value: f32) {
        if let Some(i) = core.played.slot(id) {
            core.played.push_played(i, value, gui::Tag { generation: block, seq: self.applied[i] });
        }
    }
}

pub struct MainThread<'a> {
    shared: &'a Shared<'a>,
    host: HostMainThreadHandle<'a>,
    /// The editor, when the host opened one (main thread only).
    gui: std::cell::RefCell<gui::GuiState>,
}

impl<'a> PluginMainThread<'a, Shared<'a>> for MainThread<'a> {}

impl Plugin for RawPlugin {
    type AudioProcessor<'a> = AudioProcessor<'a>;
    type Shared<'a> = Shared<'a>;
    type MainThread<'a> = MainThread<'a>;

    fn declare_extensions(builder: &mut PluginExtensions<Self>, _shared: Option<&Shared<'_>>) {
        builder
            .register::<PluginAudioPorts>()
            .register::<PluginNotePorts>()
            .register::<PluginParams>()
            .register::<PluginState>()
            .register::<PluginLatency>()
            .register::<PluginTail>()
            .register::<clack_extensions::gui::PluginGui>()
            .register::<clack_extensions::timer::PluginTimer>();
    }
}

/// Factory exposing every [`exported_plugins`] entry.
pub struct RawFactory {
    plugins: Vec<Exported>,
}

impl RawFactory {
    pub fn plugins(&self) -> &[Exported] {
        &self.plugins
    }
}

impl PluginFactoryImpl for RawFactory {
    fn plugin_count(&self) -> u32 {
        self.plugins.len() as u32
    }

    fn plugin_descriptor(&self, index: u32) -> Option<&PluginDescriptor> {
        self.plugins.get(index as usize).map(|p| &p.descriptor)
    }

    fn create_plugin<'a>(&'a self, host_info: HostInfo<'a>, plugin_id: &CStr) -> Option<PluginInstance<'a>> {
        let exported = self.plugins.iter().find(|p| p.clap_id.as_bytes() == plugin_id.to_bytes())?;
        Some(PluginInstance::new::<RawPlugin>(
            host_info,
            &exported.descriptor,
            move |_host| Shared::new(exported),
            |host, shared| Ok(MainThread { shared, host, gui: Default::default() }),
        ))
    }
}

/// The exported CLAP entry.
pub struct RawdawgEntry {
    factory: PluginFactoryWrapper<RawFactory>,
}

impl Entry for RawdawgEntry {
    fn new(_bundle_path: Option<&CStr>) -> Result<Self, EntryLoadError> {
        Ok(Self { factory: PluginFactoryWrapper::new(RawFactory { plugins: exported_plugins() }) })
    }

    fn declare_factories<'a>(&'a self, builder: &mut EntryFactories<'a>) {
        builder.register_factory(&self.factory);
    }
}

clack_export_entry!(RawdawgEntry);

pub struct AudioProcessor<'a> {
    processor: Box<dyn Processor>,
    /// States loaded while active ([`Shared::load_state`]).
    link: AudioLink,
    events: Vec<TimedEvent>,
    /// Scratch of the events' sort, as large as they can be: sorting allocates nothing on the
    /// audio thread (review 6323958831).
    sort_scratch: Vec<TimedEvent>,
    /// The block's transport segments, and those of the chunk being played (preallocated).
    segments: Vec<TransportSegment>,
    chunk_segments: Vec<TransportSegment>,
    /// Scratch copies of the host inputs (handles in-place and mono hosts uniformly).
    in_l: Vec<f32>,
    in_r: Vec<f32>,
    sc_l: Vec<f32>,
    sc_r: Vec<f32>,
    /// Scratch outputs for hosts offering fewer than two output channels.
    out_l: Vec<f32>,
    out_r: Vec<f32>,
    wrapper: EffectWrapper,
    is_synth: bool,
    has_sidechain: bool,
    sample_rate: f64,
    /// Integer-stepped parameters (id, low, high) for plain-value conversion on the audio thread.
    discrete: Vec<(u32, f64, f64)>,
    shared: &'a Shared<'a>,
}

/// CLAP plain values. CLAP's `IS_STEPPED` means integer values (hosts truncate a stepped
/// 0..1 range to its two ends), so a parameter with integer steps (a discrete choice, or a
/// stepped linear range such as lookahead 1–10 ms) is exposed in those integer units;
/// every other parameter is exposed as its normalized 0..1 value.
fn integer_range(d: &ParamDescriptor) -> Option<(f64, f64)> {
    match d.mapping {
        ParamMapping::Discrete { steps } if steps >= 2 => Some((0.0, f64::from(steps - 1))),
        ParamMapping::Linear { min, max } if d.flags.stepped && min.fract() == 0.0 && max.fract() == 0.0 && max > min => Some((min, max)),
        _ => None,
    }
}

fn plain_bounds(d: &ParamDescriptor) -> (f64, f64) {
    integer_range(d).unwrap_or((0.0, 1.0))
}

fn to_plain(d: &ParamDescriptor, normalized: f32) -> f64 {
    if integer_range(d).is_some() { d.to_physical(normalized).round() } else { f64::from(normalized.clamp(0.0, 1.0)) }
}

/// Integer plain value → normalized: the step's position in its range.
fn step_to_normalized(value: f64, lo: f64, hi: f64) -> f32 {
    ((value.round().clamp(lo, hi) - lo) / (hi - lo)) as f32
}

/// Plain value from a host → normalized; `None` for non-finite values.
fn from_plain(d: Option<&ParamDescriptor>, value: f64) -> Option<f32> {
    if !value.is_finite() {
        return None;
    }
    Some(match d.and_then(integer_range) {
        Some((lo, hi)) => step_to_normalized(value, lo, hi),
        None => (value as f32).clamp(0.0, 1.0),
    })
}

/// Integer ranges of a processor's stepped parameters (id, low, high), sorted by id, for
/// allocation-free lookup on the audio thread.
fn integer_table(descriptors: &[ParamDescriptor]) -> Vec<(u32, f64, f64)> {
    let mut t: Vec<(u32, f64, f64)> = descriptors.iter().filter_map(|d| integer_range(d).map(|(lo, hi)| (d.id.0, lo, hi))).collect();
    t.sort_unstable_by_key(|e| e.0);
    t
}

/// Normalized → plain on the audio thread (`table` from [`integer_table`]).
fn to_plain_rt(table: &[(u32, f64, f64)], id: u32, normalized: f32) -> f64 {
    match table.binary_search_by_key(&id, |e| e.0) {
        Ok(i) => (table[i].1 + f64::from(normalized.clamp(0.0, 1.0)) * (table[i].2 - table[i].1)).round(),
        Err(_) => f64::from(normalized.clamp(0.0, 1.0)),
    }
}

/// A step of the synth's editor edits ([`AudioLink::take_edits`]): its setter and its parameter
/// events are one function, so it writes them at the block's start; once all are written, it
/// reads back what it took for each and writes that value again when it differs (a capped
/// write), so the synth keeps it as the one asked for, as `main` does.
fn synth_play(processor: &mut dyn Processor, discrete: &[(u32, f64, f64)], step: Play) -> Option<f32> {
    match step {
        Play::Write(id, value) => {
            processor.set_param(ParamId(id), value);
            None
        }
        Play::Taken(id, asked) => {
            let taken = processor.param(ParamId(id))?;
            let same = match discrete.binary_search_by_key(&id, |e| e.0) {
                Ok(_) => to_plain_rt(discrete, id, taken) == to_plain_rt(discrete, id, asked),
                Err(_) => (taken - asked).abs() <= 1e-6,
            };
            if !same {
                processor.set_param(ParamId(id), taken);
            }
            Some(taken)
        }
    }
}

/// The value an effect takes for a write of `asked` to `id`, known without writing it: its
/// parameters take any value in range (`Params::set` clamps) and the wrapper's bypass is on or
/// off. An effect's setter can reconfigure what its events do not (the distortion's
/// oversampling), and its latency is fixed per activation, so its edits play as events.
fn effect_takes(id: u32, asked: f32) -> f32 {
    if id == WRAP_BYPASS { if asked >= 0.5 { 1.0 } else { 0.0 } } else { asked.clamp(0.0, 1.0) }
}

/// Report editor edits to the host: gesture begin, the latest value, gesture end.
fn report_edits(output: &mut OutputEvents, id: u32, flags: u8, plain: f64) {
    use clack_plugin::events::event_types::{ParamGestureBeginEvent, ParamGestureEndEvent, ParamValueEvent};
    let cid = ClapId::new(id);
    if flags & gui::BEGIN != 0 {
        let _ = output.try_push(ParamGestureBeginEvent::new(0, cid));
    }
    if flags & gui::VALUE != 0 {
        let _ = output.try_push(ParamValueEvent::new(0, cid, Pckn::match_all(), plain));
    }
    if flags & gui::END != 0 {
        let _ = output.try_push(ParamGestureEndEvent::new(0, cid));
    }
}

/// Plain → normalized on the audio thread (`table` from [`integer_table`]).
fn from_plain_rt(table: &[(u32, f64, f64)], id: u32, value: f64) -> Option<f32> {
    if !value.is_finite() {
        return None;
    }
    Some(match table.binary_search_by_key(&id, |e| e.0) {
        Ok(i) => step_to_normalized(value, table[i].1, table[i].2),
        Err(_) => (value as f32).clamp(0.0, 1.0),
    })
}

fn note_id_of(raw_note_id: i32, pitch: u8) -> u32 {
    if raw_note_id < 0 { rawdawg_types::events::pitch_note_id(pitch) } else { raw_note_id as u32 }
}

/// The start of CLAP's `clap_event_note_expression` (header, then the expression id), as laid
/// out by the CLAP ABI.
#[repr(C)]
struct RawExpressionPrefix {
    size: u32,
    time: u32,
    space_id: u16,
    event_type: u16,
    flags: u32,
    expression_id: i32,
}

/// `CLAP_NOTE_EXPRESSION_EXPRESSION`.
const CLAP_NOTE_EXPRESSION_EXPRESSION: i32 = 4;

/// clack 0.2.0's `NoteExpressionType::from_raw` has no case for
/// `CLAP_NOTE_EXPRESSION_EXPRESSION` (its `expression_type()` returns `None` for it), so that
/// one type is read from the raw event.
fn raw_expression(ev: &clack_plugin::events::UnknownEvent) -> Option<rawdawg_types::events::NoteExpression> {
    let header = ev.as_raw();
    // SAFETY: `ev` is a live event from the host's input list, which starts with a
    // `clap_event_header` (`size` first); the prefix is read only when the event says it is at
    // least that large, and `read_unaligned` makes no alignment assumption.
    let prefix = unsafe {
        if (header.cast::<u32>().read_unaligned() as usize) < std::mem::size_of::<RawExpressionPrefix>() {
            return None;
        }
        header.cast::<RawExpressionPrefix>().read_unaligned()
    };
    (prefix.expression_id == CLAP_NOTE_EXPRESSION_EXPRESSION).then_some(rawdawg_types::events::NoteExpression::Expression)
}

/// CLAP note expressions use the ranges rawDAWg's events are documented in.
fn note_expression_of(t: clack_plugin::events::event_types::NoteExpressionType) -> Option<rawdawg_types::events::NoteExpression> {
    use clack_plugin::events::event_types::NoteExpressionType as T;
    use rawdawg_types::events::NoteExpression as E;
    Some(match t {
        T::Volume => E::Volume,
        T::Pan => E::Pan,
        T::Tuning => E::Tuning,
        T::Vibrato => E::Vibrato,
        T::Expression => E::Expression,
        T::Brightness => E::Brightness,
        T::Pressure => E::Pressure,
        _ => return None,
    })
}

/// Whether a translated host event ends a voice (a note-off or choke, a hold pedal lifted, All
/// Sound Off, Reset All Controllers, All Notes Off): what the release allowance admits. Read from
/// the event as [`translate_one`] gives it, so admission and delivery agree on what an event is
/// (review 6385876717: a native note-on of velocity 0, which CLAP defines as an attack, was
/// admitted as a release and delivered as a note-off).
fn is_release(kind: &EventKind) -> bool {
    match *kind {
        EventKind::NoteOff { .. } | EventKind::AllNotesOff { .. } => true,
        EventKind::Control { cc: 64 | 66 | 69, value } => value < 0.5,
        EventKind::Control { cc, .. } => matches!(cc, 120 | 121 | 123),
        _ => false,
    }
}

/// One host event as the instrument gets it, at `time`; `None` for an event it takes nothing
/// from. A native CLAP note-on is an attack whatever its velocity (CLAP: velocity 0 is a valid
/// note-on, not a note-off); a raw MIDI note-on of velocity 0 is a release, as MIDI defines it.
fn translate_one(ev: &clack_plugin::events::UnknownEvent, time: u32, discrete: &[(u32, f64, f64)]) -> Option<TimedEvent> {
    use clack_plugin::events::Match;
    use clack_plugin::events::event_types::{MidiEvent, NoteExpressionEvent, NoteOnEvent, ParamValueEvent};
    if let Some(n) = ev.as_event::<NoteOnEvent>() {
        let raw = n.as_raw();
        if raw.key < 0 || raw.channel < 0 {
            // (a note-on has one key on one channel: a wildcard there addresses nothing)
            return None;
        }
        let pitch = raw.key.clamp(0, 127) as u8;
        let velocity = raw.velocity as f32;
        if !velocity.is_finite() {
            return None;
        }
        Some(TimedEvent::note_on(time, EventSource::Host, raw.channel.clamp(0, 15) as u8, note_id_of(raw.note_id, pitch), pitch, velocity.clamp(0.0, 1.0)))
    } else if let Some(x) = ev.as_event::<NoteExpressionEvent>() {
        // a note by its id, or (no id) by its key on its channel; whole-channel wildcards are ignored
        let channel = match x.channel() {
            Match::Specific(c) => c.min(15) as u8,
            Match::All => 0,
        };
        let note_id = match (x.note_id(), x.key()) {
            (Match::Specific(id), _) => id,
            (Match::All, Match::Specific(key)) if matches!(x.channel(), Match::Specific(_)) => rawdawg_types::events::pitch_note_id(key.min(127) as u8),
            _ => return None,
        };
        let expression = x.expression_type().and_then(note_expression_of).or_else(|| raw_expression(ev))?;
        x.value().is_finite().then(|| TimedEvent::new(time, EventSource::Host, channel, EventKind::NoteExpression { note_id, expression, value: x.value() as f32 }))
    } else if let Some(p) = ev.as_event::<ParamValueEvent>() {
        let id = p.param_id()?;
        let v = from_plain_rt(discrete, id.get(), p.value())?;
        Some(TimedEvent::new(time, EventSource::Host, 0, EventKind::Param { id: ParamId(id.get()), value: v }))
    } else if let Some(m) = ev.as_event::<MidiEvent>() {
        let data = m.data();
        let status = data[0];
        let note_id = u32::from(data[1] & 0x7F) | 0x8000_0000;
        rawdawg_types::events::midi_message_to_kind(status, data[1], data[2], note_id).map(|kind| TimedEvent::new(time, EventSource::Host, status & 0x0F, kind))
    } else {
        None
    }
}

/// A host's note-off or choke: its channel, key and note id (CLAP's wildcards, -1, kept), and
/// whether it is a choke.
fn note_end_of(ev: &clack_plugin::events::UnknownEvent) -> Option<(i16, i16, i32, bool)> {
    use clack_plugin::events::event_types::{NoteChokeEvent, NoteOffEvent};
    if let Some(n) = ev.as_event::<NoteOffEvent>() {
        let raw = n.as_raw();
        Some((raw.channel, raw.key, raw.note_id, false))
    } else {
        ev.as_event::<NoteChokeEvent>().map(|n| {
            let raw = n.as_raw();
            (raw.channel, raw.key, raw.note_id, true)
        })
    }
}

/// A host's note-off (`choke`: a choke) as the notes it addresses (CLAP's wildcards, -1, match
/// every channel, key or note id): on its channel or on each of the 16; by its note id, or by its
/// key when it gives no id. One that gives neither ends every note of the host on the channel: a
/// key-up of each for a release (the pedal holds them, as it holds a note-off; review
/// 6426295402), All Sound Off for a choke. Review 6365021479.
fn note_end(out: &mut Vec<TimedEvent>, time: u32, channel: i16, key: i16, note_id: i32, choke: bool) {
    let channels = if channel < 0 {
        0..16u8
    } else {
        let c = channel.min(15) as u8;
        c..c + 1
    };
    for ch in channels {
        let kind = if key < 0 && note_id < 0 && choke {
            // (a choke of every note on the channel: All Sound Off, the emergency stop it is)
            EventKind::Control { cc: 120, value: 0.0 }
        } else {
            // (a note-off of every note on the channel is a key-up of each, not All Notes Off, a
            // channel-mode message that also ends an arpeggiator's steps: review 6426295402)
            // a key without an id: every note on it (CLAP's wildcard, unlike MIDI's note-off, which
            // ends one); an id without a key: the note with that id, whatever its key
            use rawdawg_types::events::{ANY_KEY, any_note_id};
            let pitch = if key < 0 { ANY_KEY } else { key.min(127) as u8 };
            let note_id = if note_id >= 0 { note_id as u32 } else { any_note_id(pitch) };
            if choke { EventKind::NoteChoke { note_id, pitch } } else { EventKind::NoteOff { note_id, pitch } }
        };
        out.push(TimedEvent::new(time, EventSource::Host, ch, kind));
    }
}

fn translate_events(input: &InputEvents<'_>, out: &mut Vec<TimedEvent>, scratch: &mut Vec<TimedEvent>, frames: u32, discrete: &[(u32, f64, f64)]) {
    out.clear();
    // a bounded look at the host's list: past `MAX_INSPECTED_EVENTS` the rest is not read, and
    // the block ends every note and lifts every pedal instead (a release there would be missed);
    // so does a block whose release found the reserve full (review 6323692355)
    let mut over = input.len() as usize > rawdawg_types::limits::MAX_INSPECTED_EVENTS;
    // releases and other events each have an allowance of their own (review 6324340546: the
    // note-offs a host adds at a panic never take the room of an attack after them)
    let (mut others, mut releases) = (0usize, 0usize);
    for ev in input.iter().take(rawdawg_types::limits::MAX_INSPECTED_EVENTS) {
        let time = ev.header().time().min(frames.saturating_sub(1));
        if let Some((channel, key, note_id, choke)) = note_end_of(ev) {
            // (a release on every channel is one on each)
            let n = if channel < 0 { 16 } else { 1 };
            if releases + n > rawdawg_types::limits::RELEASE_ALLOWANCE {
                // a release with no room: the block ends every note instead
                over = true;
                continue;
            }
            releases += n;
            note_end(out, time, channel, key, note_id, choke);
            continue;
        }
        // one reading of the event, for admission and delivery alike
        let Some(event) = translate_one(ev, time, discrete) else { continue };
        if is_release(&event.kind) {
            if releases >= rawdawg_types::limits::RELEASE_ALLOWANCE {
                // a release with no room: the block ends every note instead
                over = true;
                continue;
            }
            releases += 1;
        } else {
            if others >= rawdawg_types::limits::MAX_BLOCK_EVENTS {
                continue;
            }
            others += 1;
        }
        out.push(event);
    }
    // in time, keeping the host's order within a frame (parameter values first): a mono patch
    // lets the notes of a frame go in the order they come, not by key, and a pedal pressed
    // before a release holds it, one pressed after does not
    sort_delivery_with(out, scratch);
    if over {
        // its own room past `MAX_EVENTS`: always taken, and last, after every event of the final
        // frame (an attack or a pedal press there would otherwise outlive it)
        out.push(TimedEvent::new(frames.saturating_sub(1), EventSource::Host, 0, EventKind::AllNotesOff { source: None }));
    }
}

/// Where a transport event leaves the song from `offset` on: moving from its position (playing,
/// with a position), or standing still (stopped, or no position), at its tempo and tempo ramp.
fn segment_of(tr: &clack_plugin::events::event_types::TransportEvent, offset: u32, last_tempo: f64) -> TransportSegment {
    use clack_plugin::events::event_types::TransportFlags as F;
    let position_quarters = tr.song_pos_beats.to_float();
    let moves = tr.flags.contains(F::IS_PLAYING | F::HAS_BEATS_TIMELINE) && position_quarters.is_finite();
    let has_tempo = tr.flags.contains(F::HAS_TEMPO) && tr.tempo.is_finite() && tr.tempo > 0.0;
    let tempo_bpm = if has_tempo { tr.tempo.clamp(1.0, 999.0) } else { last_tempo };
    let tempo_ramp = if has_tempo && tr.tempo_inc.is_finite() { tr.tempo_inc } else { 0.0 };
    let s = if moves { TransportSegment::moving(offset, position_quarters, tempo_bpm) } else { TransportSegment::still(offset, tempo_bpm) };
    TransportSegment { tempo_ramp, ..s }
}

/// The block's transport segments into `out`: the host's transport at its start, then every
/// transport event inside it (a loop wrap, a tempo change or ramp, a stop or a start), at its
/// sample offset, among the events the plugin inspects (`out` has room for all of them). The last
/// update at an offset stands for it: it replaces those before it there.
fn transport_segments(process: &Process, input: &InputEvents<'_>, out: &mut Vec<TransportSegment>) {
    out.clear();
    out.extend(process.transport.map(|tr| segment_of(tr, 0, 120.0)));
    for ev in input.iter().take(rawdawg_types::limits::MAX_INSPECTED_EVENTS) {
        let Some(tr) = ev.as_event::<clack_plugin::events::event_types::TransportEvent>() else { continue };
        let at = ev.header().time();
        let last = out.last().copied();
        if last.is_some_and(|l| l.offset > at) {
            // (out of order: the host's events are sorted by time)
            continue;
        }
        let s = segment_of(tr, at, last.map_or(120.0, |l| l.tempo_after(f64::from(at - l.offset))));
        if let Some(l) = out.last_mut().filter(|l| l.offset == at) {
            *l = s;
        } else if out.len() < out.capacity() {
            out.push(s);
        } else {
            // (room for one a transport event inspected: never reached)
            debug_assert!(false, "a transport segment for every inspected event");
        }
    }
}

fn transport_view(process: &Process, sample_rate: f64) -> TransportView<'static> {
    use clack_plugin::events::event_types::TransportFlags;
    let mut t = TransportView::stopped(sample_rate);
    t.block_start_frame = process.steady_time.map(|s| s.min(i64::MAX as u64) as i64).unwrap_or(0);
    if let Some(tr) = process.transport {
        t.playing = tr.flags.contains(TransportFlags::IS_PLAYING);
        if tr.flags.contains(TransportFlags::HAS_TEMPO) && tr.tempo.is_finite() && tr.tempo > 0.0 {
            t.tempo_bpm = tr.tempo.clamp(1.0, 999.0);
        }
        if tr.flags.contains(TransportFlags::HAS_BEATS_TIMELINE) {
            let q = tr.song_pos_beats.to_float();
            if q.is_finite() {
                t.position_quarters = q.max(0.0);
            }
        }
        if tr.flags.contains(TransportFlags::HAS_TIME_SIGNATURE) && tr.time_signature_numerator > 0 && tr.time_signature_denominator > 0 {
            t.meter_numerator = tr.time_signature_numerator.min(32) as u8;
            t.meter_denominator = tr.time_signature_denominator.min(32) as u8;
        }
    }
    t
}

impl<'a> AudioProcessor<'a> {
    /// Start a block or an active flush ([`AudioLink::begin`]): returns its generation.
    fn begin(&mut self) -> u16 {
        let wrapper = (!self.is_synth).then_some(&mut self.wrapper);
        self.link.begin(&mut self.processor, wrapper)
    }

    /// Copy frames `start..start + frames` of the host's input port `index` into `(l, r)`;
    /// mono inputs feed both. Returns false when the port is absent or empty.
    fn copy_input(audio: &Audio, index: usize, start: usize, frames: usize, l: &mut [f32], r: &mut [f32]) -> bool {
        let Some(port) = audio.input_port(index) else { return false };
        let Ok(channels) = port.channels() else { return false };
        let Some(channels) = channels.into_f32() else { return false };
        let end = start + frames;
        match (channels.channel(0), channels.channel(1)) {
            (Some(a), Some(b)) if a.len() >= end && b.len() >= end => {
                l[..frames].copy_from_slice(&a[start..end]);
                r[..frames].copy_from_slice(&b[start..end]);
                true
            }
            (Some(a), None) if a.len() >= end => {
                l[..frames].copy_from_slice(&a[start..end]);
                r[..frames].copy_from_slice(&a[start..end]);
                true
            }
            _ => false,
        }
    }

    /// Render one prepared chunk of an effect from the scratch inputs (offset 0) into `out`.
    fn process_effect_chunk(&mut self, n: usize, events: &[TimedEvent], transport: &TransportView, sidechain_fed: bool, out: [&mut [f32]; 2]) {
        let Self { processor, wrapper, in_l, in_r, sc_l, sc_r, .. } = self;
        let sidechain = sidechain_fed.then_some([&sc_l[..n], &sc_r[..n]]);
        wrapper.process_chunk(processor.as_mut(), n, events, transport, [&in_l[..n], &in_r[..n]], sidechain, out);
    }

    fn status(&self) -> ProcessStatus {
        if self.is_synth {
            // (an arpeggiator that is on starts notes after a silence of its own making)
            let goes_on = self.processor.active_voices() > 0 || self.processor.tail() == Tail::Infinite;
            return if goes_on { ProcessStatus::Continue } else { ProcessStatus::ContinueIfNotQuiet };
        }
        match self.wrapper.tail_frames(self.processor.as_ref()) {
            Some(0) => ProcessStatus::ContinueIfNotQuiet,
            Some(_) => ProcessStatus::Tail,
            None => ProcessStatus::Continue,
        }
    }
}

impl<'a> PluginAudioProcessor<'a, Shared<'a>, MainThread<'a>> for AudioProcessor<'a> {
    fn activate(_host: HostAudioProcessorHandle<'a>, main_thread: &MainThread<'a>, shared: &'a Shared<'a>, config: PluginAudioConfiguration) -> Result<Self, PluginError> {
        // Copy the authoritative main-thread state into a fresh processor instance.
        let max_frames = (config.max_frames_count as usize).clamp(1, MAX_FRAMES);
        let spec = PrepareSpec::new(config.sample_rate, max_frames, BusLayout::Stereo);
        let (Loaded { processor, bypass, mix, .. }, link) = shared.link(spec)?;
        let latency = processor.latency_frames();
        // CLAP: a latency changes only here, and the host is told here (a state loaded while
        // active that changed it asked for the restart that brings us here)
        if shared.latency.swap(latency, Ordering::Relaxed) != latency
            && let Some(host_latency) = main_thread.host.get_extension::<HostLatency>()
        {
            host_latency.changed(&main_thread.host);
        }
        let is_synth = shared.exported.is_synth();
        let scratch = |len: usize| vec![0.0f32; len];
        let fx_len = if is_synth { 0 } else { max_frames };
        let mut wrapper = EffectWrapper::new(shared.exported.has_mix);
        if !is_synth {
            wrapper.prepare(latency, config.sample_rate, max_frames, mix);
            wrapper.bypass = bypass;
        }
        let discrete = integer_table(processor.descriptors());
        Ok(Self {
            processor,
            link,
            // the host's events, the block's ending of every note, and one per editor slot
            // (`process`)
            events: Vec::with_capacity(MAX_EVENTS + 1 + shared.edits.len()),
            sort_scratch: Vec::with_capacity(MAX_EVENTS + 1),
            segments: Vec::with_capacity(MAX_SEGMENTS),
            chunk_segments: Vec::with_capacity(MAX_SEGMENTS),
            in_l: scratch(fx_len),
            in_r: scratch(fx_len),
            sc_l: scratch(fx_len),
            sc_r: scratch(fx_len),
            out_l: scratch(fx_len),
            out_r: scratch(fx_len),
            wrapper,
            is_synth,
            has_sidechain: shared.exported.has_sidechain,
            sample_rate: config.sample_rate,
            discrete,
            shared,
        })
    }

    fn deactivate(self, _main_thread: &MainThread<'a>) {
        if let Ok(mut l) = self.shared.loader.lock() {
            *l = None;
        }
    }

    fn process(&mut self, process: Process, mut audio: Audio, events: Events) -> Result<ProcessStatus, PluginError> {
        let block = self.begin();
        let frames = audio.frames_count();
        let total = frames as usize;
        translate_events(events.input, &mut self.events, &mut self.sort_scratch, frames, &self.discrete);
        // edits made in the editor (`main` has them): applied at the start of this block, before
        // the host's changes, and reported to the host
        let Self { link, events: evs, processor, discrete, shared, is_synth, .. } = self;
        let mut edits = 0;
        let play = |step: Play| match step {
            _ if *is_synth => synth_play(processor.as_mut(), discrete, step),
            Play::Write(id, n) => {
                // an effect's edits are events, as the host's are: the buffer has room for one
                // per editor slot beyond the host's `MAX_EVENTS` (see `activate`), so the
                // insert never allocates
                debug_assert!(evs.len() < evs.capacity());
                evs.insert(edits, TimedEvent::new(0, EventSource::Host, 0, EventKind::Param { id: ParamId(id), value: effect_takes(id, n) }));
                edits += 1;
                None
            }
            Play::Taken(id, n) => Some(effect_takes(id, n)),
        };
        link.take_edits(shared, block, play, |id, flags, v| report_edits(events.output, id, flags, to_plain_rt(discrete, id, v)));
        // then what the host changed, in the order it plays
        for e in &evs[edits..] {
            if let EventKind::Param { id, value } = e.kind {
                link.note_played(shared, block, id.0, value);
            }
        }
        if !self.is_synth {
            self.wrapper.take_wrapper_events(&mut self.events);
        }
        let block_transport = transport_view(&process, self.sample_rate);
        transport_segments(&process, events.input, &mut self.segments);
        // Split oversized host blocks into prepared chunks; events keep their offsets.
        let mut done = 0usize;
        let mut ev_cursor = 0usize;
        while done < total {
            let n = (total - done).min(MAX_FRAMES);
            let end = done + n;
            let start_idx = ev_cursor;
            while ev_cursor < self.events.len() && (self.events[ev_cursor].frame as usize) < end {
                ev_cursor += 1;
            }
            let slice_end = ev_cursor;
            for e in &mut self.events[start_idx..slice_end] {
                e.frame -= done as u32;
            }
            // Borrow juggling: events are moved out of self for the chunk and restored after.
            let chunk_events = std::mem::take(&mut self.events);
            let chunk = &chunk_events[start_idx..slice_end];
            let mut chunk_segments = std::mem::take(&mut self.chunk_segments);
            TransportSegment::part(&self.segments, done as u32, end as u32, self.sample_rate, &mut chunk_segments);
            let transport = TransportView { segments: &chunk_segments, ..block_transport.advanced(done) };
            if self.is_synth {
                if let Some(mut port) = audio.output_port(0)
                    && let Some(mut channels) = port.channels()?.into_f32()
                {
                    let mut iter = channels.iter_mut();
                    if let (Some(l), Some(r)) = (iter.next(), iter.next()) {
                        let mut outs: [&mut [f32]; 2] = [&mut l[done..end], &mut r[done..end]];
                        let mut ctx = ProcessContext { audio: AudioBlock::output_only(n, &mut outs), events: chunk, transport: &transport };
                        self.processor.process(&mut ctx);
                    }
                }
            } else {
                if !Self::copy_input(&audio, 0, done, n, &mut self.in_l, &mut self.in_r) {
                    self.in_l[..n].fill(0.0);
                    self.in_r[..n].fill(0.0);
                }
                let sidechain_fed = self.has_sidechain && Self::copy_input(&audio, 1, done, n, &mut self.sc_l, &mut self.sc_r);
                let mut wrote = false;
                if let Some(mut port) = audio.output_port(0)
                    && let Some(mut channels) = port.channels()?.into_f32()
                {
                    let count = channels.channel_count();
                    if count >= 2 {
                        let (mut a, mut b) = channels.split_at_mut(1);
                        if let (Some(l), Some(r)) = (a.channel_mut(0), b.channel_mut(0)) {
                            self.process_effect_chunk(n, chunk, &transport, sidechain_fed, [&mut l[done..end], &mut r[done..end]]);
                            wrote = true;
                        }
                    } else if count == 1 {
                        let mut ol = std::mem::take(&mut self.out_l);
                        let mut or = std::mem::take(&mut self.out_r);
                        self.process_effect_chunk(n, chunk, &transport, sidechain_fed, [&mut ol[..n], &mut or[..n]]);
                        if let Some(m) = channels.channel_mut(0) {
                            for i in 0..n {
                                m[done + i] = 0.5 * (ol[i] + or[i]);
                            }
                        }
                        self.out_l = ol;
                        self.out_r = or;
                        wrote = true;
                    }
                }
                if !wrote {
                    // No usable output: still advance the effect so its state follows time.
                    let mut ol = std::mem::take(&mut self.out_l);
                    let mut or = std::mem::take(&mut self.out_r);
                    self.process_effect_chunk(n, chunk, &transport, sidechain_fed, [&mut ol[..n], &mut or[..n]]);
                    self.out_l = ol;
                    self.out_r = or;
                }
            }
            self.chunk_segments = chunk_segments;
            self.events = chunk_events;
            done = end;
        }
        Ok(self.status())
    }

    fn reset(&mut self) {
        self.processor.reset();
        let mix = self.wrapper.mix_target();
        self.wrapper.reset(mix);
    }
}

impl PluginAudioPortsImpl for MainThread<'_> {
    fn count(&self, is_input: bool) -> u32 {
        let e = self.shared.exported;
        match (is_input, e.is_synth()) {
            (false, _) => 1,
            (true, true) => 0,
            (true, false) => 1 + u32::from(e.has_sidechain),
        }
    }
    fn get(&self, index: u32, is_input: bool, writer: &mut AudioPortInfoWriter) {
        let e = self.shared.exported;
        let main_pair = if e.is_synth() { None } else { Some(ClapId::new(0)) };
        match (is_input, index) {
            (false, 0) => writer.set(&AudioPortInfo {
                id: ClapId::new(0),
                name: b"Output",
                channel_count: 2,
                flags: AudioPortFlags::IS_MAIN,
                port_type: Some(AudioPortType::STEREO),
                in_place_pair: main_pair,
            }),
            (true, 0) if !e.is_synth() => writer.set(&AudioPortInfo {
                id: ClapId::new(0),
                name: b"Input",
                channel_count: 2,
                flags: AudioPortFlags::IS_MAIN,
                port_type: Some(AudioPortType::STEREO),
                in_place_pair: main_pair,
            }),
            (true, 1) if e.has_sidechain => writer.set(&AudioPortInfo {
                id: ClapId::new(1),
                name: b"Sidechain",
                channel_count: 2,
                flags: AudioPortFlags::empty(),
                port_type: Some(AudioPortType::STEREO),
                in_place_pair: None,
            }),
            _ => {}
        }
    }
}

impl PluginNotePortsImpl for MainThread<'_> {
    fn count(&self, is_input: bool) -> u32 {
        if is_input && self.shared.exported.is_synth() { 1 } else { 0 }
    }
    fn get(&self, index: u32, is_input: bool, writer: &mut NotePortInfoWriter) {
        if is_input && index == 0 && self.shared.exported.is_synth() {
            writer.set(&NotePortInfo {
                id: ClapId::new(0),
                name: b"Notes",
                supported_dialects: NoteDialects::CLAP | NoteDialects::MIDI,
                preferred_dialect: Some(NoteDialect::Clap),
            });
        }
    }
}

impl PluginLatencyImpl for MainThread<'_> {
    fn get(&self) -> u32 {
        self.shared.latency.load(Ordering::Relaxed)
    }
}

impl PluginTailImpl for AudioProcessor<'_> {
    fn get(&self) -> TailLength {
        if self.is_synth {
            return TailLength::Finite(0);
        }
        match self.wrapper.tail_frames(self.processor.as_ref()) {
            Some(n) => TailLength::Finite(n),
            None => TailLength::Infinite,
        }
    }
}

impl PluginMainThreadParams for MainThread<'_> {
    fn count(&self) -> u32 {
        self.shared.visible().count() as u32
    }

    fn get_info(&self, param_index: u32, info: &mut ParamInfoWriter) {
        let Some(d) = self.shared.visible().nth(param_index as usize) else { return };
        let mut flags = ParamInfoFlags::empty();
        if d.flags.automatable {
            flags |= ParamInfoFlags::IS_AUTOMATABLE;
        }
        if d.flags.modulatable {
            flags |= ParamInfoFlags::IS_MODULATABLE;
        }
        if d.flags.stepped || integer_range(d).is_some() {
            flags |= ParamInfoFlags::IS_STEPPED;
        }
        if d.flags.is_bypass {
            flags |= ParamInfoFlags::IS_BYPASS;
        }
        let module: &[u8] = if self.shared.exported.is_synth() {
            module_of(d.key)
        } else if d.id.0 >= WRAP_BYPASS {
            b"Wrapper"
        } else {
            b""
        };
        info.set(&ParamInfo {
            id: ClapId::new(d.id.0),
            flags,
            cookie: Default::default(),
            name: d.name.as_bytes(),
            module,
            min_value: plain_bounds(d).0,
            max_value: plain_bounds(d).1,
            default_value: to_plain(d, d.default_normalized),
        });
    }

    fn get_value(&self, param_id: ClapId) -> Option<f64> {
        let s = self.shared.main()?;
        match param_id.get() {
            // the wrapper's are plain 0..=1
            id @ (WRAP_BYPASS | WRAP_MIX) if (id == WRAP_BYPASS && !s.is_synth) || (id == WRAP_MIX && s.has_mix) => s.value(id).map(f64::from),
            id => {
                let d = s.processor.descriptors().iter().find(|d| d.id.0 == id)?;
                s.processor.param(ParamId(id)).map(|n| to_plain(d, n))
            }
        }
    }

    fn value_to_text(&self, param_id: ClapId, value: f64, writer: &mut ParamDisplayWriter) -> std::fmt::Result {
        use std::fmt::Write;
        let d = self.shared.descriptor_by_id(param_id.get()).ok_or(std::fmt::Error)?;
        let n = from_plain(Some(d), value).ok_or(std::fmt::Error)?;
        write!(writer, "{}", d.format(n))
    }

    fn text_to_value(&self, param_id: ClapId, text: &CStr) -> Option<f64> {
        let d = self.shared.descriptor_by_id(param_id.get())?;
        d.parse(text.to_str().ok()?).map(|n| to_plain(d, n))
    }

    fn flush(&self, input: &InputEvents, output: &mut OutputEvents) {
        let Some(mut s) = self.shared.main() else { return };
        // Inactive flush: editor edits (already in the main-thread state) go to the host ...
        let discrete = integer_table(s.processor.descriptors());
        // (as `main` took them: `Core::edit` settled each)
        self.shared.edits.drain(self.shared.generation.load(Ordering::Relaxed), |_, id, flags, _, _| match s.value(id) {
            Some(v) => report_edits(output, id, flags, to_plain_rt(&discrete, id, v)),
            None => report_edits(output, id, flags & !gui::VALUE, 0.0),
        });
        // ... and parameter events from the host apply to the main-thread state.
        for ev in input.iter() {
            if let Some(p) = ev.as_event::<clack_plugin::events::event_types::ParamValueEvent>()
                && let Some(id) = p.param_id()
                && let Some(v) = from_plain(s.processor.descriptors().iter().find(|d| d.id.0 == id.get()), p.value())
            {
                s.set(id.get(), v);
            }
        }
    }
}

fn module_of(key: &str) -> &'static [u8] {
    match key.split('.').next().unwrap_or("") {
        "amp" => b"Envelope",
        "filter" | "fenv" => b"Filter",
        "voice" | "tuning" => b"Voice",
        k if k.starts_with("layer") => b"Layers",
        _ => b"Main",
    }
}

impl PluginAudioProcessorParams for AudioProcessor<'_> {
    fn flush(&mut self, input: &InputEvents, output: &mut OutputEvents) {
        let block = self.begin();
        // editor edits while active but not processing, then the host's changes: applied in that
        // order, and the edits reported
        let Self { link, processor, wrapper, discrete, shared, is_synth, .. } = self;
        link.take_edits(
            shared,
            block,
            |step| match step {
                _ if *is_synth => synth_play(processor.as_mut(), discrete, step),
                Play::Write(id, n) => {
                    let taken = effect_takes(id, n);
                    if !wrapper.apply_param(id, taken) {
                        processor.set_param(ParamId(id), taken);
                    }
                    None
                }
                Play::Taken(id, n) => Some(effect_takes(id, n)),
            },
            |id, flags, v| report_edits(output, id, flags, to_plain_rt(discrete, id, v)),
        );
        let mut play = |id: u32, n: f32| {
            if *is_synth || !wrapper.apply_param(id, n) {
                processor.set_param(ParamId(id), n);
            }
        };
        for ev in input.iter() {
            if let Some(p) = ev.as_event::<clack_plugin::events::event_types::ParamValueEvent>()
                && let Some(id) = p.param_id()
                && let Some(v) = from_plain_rt(discrete, id.get(), p.value())
            {
                link.note_played(shared, block, id.get(), v);
                play(id.get(), v);
            }
        }
    }
}

impl PluginStateImpl for MainThread<'_> {
    fn save(&self, output: &mut clack_plugin::stream::OutputStream) -> Result<(), PluginError> {
        let bytes = self.shared.save_state()?;
        output.write_all(&bytes).map_err(|_| PluginError::Message("state write failed"))?;
        Ok(())
    }

    fn load(&self, input: &mut clack_plugin::stream::InputStream) -> Result<(), PluginError> {
        let mut bytes = Vec::new();
        input.take(MAX_STATE_BYTES).read_to_end(&mut bytes).map_err(|_| PluginError::Message("state read failed"))?;
        let outcome = self.shared.load_state(&bytes)?;
        // hosts that keep the values read them again (CLAP params: a preset load is a values rescan)
        if let Some(params) = self.host.get_extension::<HostParams>() {
            params.rescan(&self.host, ParamRescanFlags::VALUES);
        }
        match outcome {
            LoadOutcome::AtRestart => self.host.shared().request_restart(),
            // the audio thread takes it at its next block or active flush: a host that stopped
            // processing a quiet instance (CLAP lets it, after `ContinueIfNotQuiet`) is asked
            // for one, as the loaded state may sound without a note (a global graph)
            LoadOutcome::Playing => self.host.shared().request_process(),
            LoadOutcome::Inactive => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! The orderings between a state the host loads, the host's changes and the editor's edits,
    //! driven step by step through the functions `process` uses: what the audio thread plays,
    //! what the host reads and what it saves agree.
    use super::*;
    use rawdawg_synthesizer::params::FILTER_RESONANCE as RES;

    fn spec() -> PrepareSpec {
        PrepareSpec::new(48_000.0, 512, BusLayout::Stereo)
    }

    fn synth() -> Exported {
        exported_plugins().into_iter().find(|e| e.clap_id == SYNTH_CLAP_ID).unwrap()
    }

    /// A synth state with resonance `value`.
    fn state_with(exported: &Exported, value: f32) -> Vec<u8> {
        let mut p = exported.make().unwrap();
        p.set_param(ParamId(RES), value);
        p.save_state()
    }

    /// Played (by the audio processor), read (by the host) and saved resonance.
    fn resonance(shared: &Shared, playing: &dyn Processor) -> [f32; 3] {
        let mut saved = shared.exported.make().unwrap();
        saved.load_state(&shared.save_state().unwrap()).unwrap();
        [playing.param(ParamId(RES)).unwrap(), shared.value(RES).unwrap(), saved.param(ParamId(RES)).unwrap()]
    }

    /// The audio thread's side, one step at a time.
    struct Audio {
        processor: Box<dyn Processor>,
        link: AudioLink,
        block: u16,
    }

    impl Audio {
        fn new(shared: &Shared) -> Self {
            let (Loaded { processor, .. }, link) = shared.link(spec()).unwrap();
            Self { processor, link, block: 0 }
        }
        /// A block starts.
        fn begin(&mut self) {
            self.block = self.link.begin(&mut self.processor, None);
        }
        /// It takes the editor's edits and applies them at its start.
        fn take_edits(&mut self, shared: &Shared) {
            let processor = &mut self.processor;
            let table = integer_table(processor.descriptors());
            self.link.take_edits(shared, self.block, |step| synth_play(processor.as_mut(), &table, step), |_, _, _| {});
        }
        /// It plays a host change (later in the block than the edits).
        fn host(&mut self, shared: &Shared, value: f32) {
            self.link.note_played(shared, self.block, RES, value);
            self.processor.set_param(ParamId(RES), value);
        }
        /// A whole block with no host change.
        fn block(&mut self, shared: &Shared) {
            self.begin();
            self.take_edits(shared);
        }
    }

    #[test]
    fn a_host_change_in_a_block_that_began_before_a_load_is_replaced_by_it() {
        let exported = synth();
        let shared = Shared::new(&exported).unwrap();
        let mut audio = Audio::new(&shared);
        audio.block(&shared);
        // the main thread loads a state while that block runs, and the block plays a host change
        assert_eq!(shared.load_state(&state_with(&exported, 0.25)).unwrap(), LoadOutcome::Playing);
        audio.host(&shared, 0.9);
        audio.block(&shared);
        assert_eq!(resonance(&shared, audio.processor.as_ref()), [0.25; 3]);
        // the host's changes after the load count
        audio.host(&shared, 0.75);
        assert_eq!(resonance(&shared, audio.processor.as_ref()), [0.75; 3]);
    }

    #[test]
    fn an_editor_edit_made_before_a_load_is_not_played_after_it() {
        let exported = synth();
        let shared = Shared::new(&exported).unwrap();
        let mut audio = Audio::new(&shared);
        audio.block(&shared);
        shared.edit(RES, 0.9);
        shared.load_state(&state_with(&exported, 0.25)).unwrap();
        audio.block(&shared);
        assert_eq!(resonance(&shared, audio.processor.as_ref()), [0.25; 3]);
        assert!(!shared.edits.pending());
        // and the host's changes after it still reach the main copy
        audio.host(&shared, 0.75);
        assert_eq!(resonance(&shared, audio.processor.as_ref()), [0.75; 3]);
    }

    #[test]
    fn an_editor_edit_made_after_a_load_waits_for_the_block_that_plays_the_load() {
        let exported = synth();
        let shared = Shared::new(&exported).unwrap();
        let mut audio = Audio::new(&shared);
        audio.begin();
        let before = audio.processor.param(ParamId(RES));
        // while the block runs: a load, then an edit
        shared.load_state(&state_with(&exported, 0.25)).unwrap();
        shared.edit(RES, 0.9);
        audio.take_edits(&shared);
        assert_eq!(audio.processor.param(ParamId(RES)), before, "not played on the state the load replaces");
        audio.block(&shared);
        assert_eq!(resonance(&shared, audio.processor.as_ref()), [0.9; 3]);
    }

    #[test]
    fn an_editor_edit_and_a_later_host_change_in_one_block_end_on_the_host_change_on_both_sides() {
        // review 6365868331: the editor's edit plays at the block's start, the host's change later
        let exported = synth();
        let shared = Shared::new(&exported).unwrap();
        let mut audio = Audio::new(&shared);
        audio.begin();
        shared.edit(RES, 0.25);
        audio.take_edits(&shared);
        audio.host(&shared, 0.9);
        assert_eq!(resonance(&shared, audio.processor.as_ref()), [0.9; 3]);
    }

    #[test]
    fn a_host_change_played_before_an_edit_reached_the_audio_thread_does_not_override_it() {
        let exported = synth();
        let shared = Shared::new(&exported).unwrap();
        let mut audio = Audio::new(&shared);
        // the block took no edit, then the editor edits, then the block plays the host's change
        audio.begin();
        audio.take_edits(&shared);
        shared.edit(RES, 0.25);
        audio.host(&shared, 0.9);
        // the edit plays from the next block on, so the main copy keeps it
        assert_eq!(shared.value(RES), Some(0.25));
        audio.block(&shared);
        assert_eq!(resonance(&shared, audio.processor.as_ref()), [0.25; 3]);
        // also when the main thread reads only once the next block has taken the edit
        audio.begin();
        audio.take_edits(&shared);
        shared.edit(RES, 0.5);
        audio.host(&shared, 0.9);
        audio.block(&shared);
        assert_eq!(resonance(&shared, audio.processor.as_ref()), [0.5; 3]);
    }

    #[test]
    fn an_edit_the_editor_makes_while_the_audio_thread_takes_the_one_before_plays_once() {
        // review 6366749667: edit 2 is written just after the block took edit 1, and the block
        // then plays a host change
        let exported = synth();
        let shared = Shared::new(&exported).unwrap();
        let mut audio = Audio::new(&shared);
        audio.block(&shared);
        shared.edit(RES, 0.5);
        let core = shared.core.clone();
        gui::tests::after_next_take(shared.edits.slot(RES).unwrap(), move || core.edit(RES, 0.25));
        audio.begin();
        audio.take_edits(&shared);
        assert_eq!(audio.processor.param(ParamId(RES)), Some(0.5), "the block plays the edit it took");
        audio.host(&shared, 0.9);
        // edit 2 reached the audio thread after the host's change: it plays from the next block,
        // once, and both sides end on it
        assert_eq!(shared.value(RES), Some(0.25));
        audio.block(&shared);
        assert_eq!(resonance(&shared, audio.processor.as_ref()), [0.25; 3]);
        audio.host(&shared, 0.9);
        audio.block(&shared);
        assert_eq!(resonance(&shared, audio.processor.as_ref()), [0.9; 3], "edit 2 does not play again");
    }

    #[test]
    fn an_edit_made_for_a_state_that_a_load_waiting_for_the_restart_replaced_never_plays() {
        // review 6366749667: A (same latency), a bypass edit for A, then B (another latency, not
        // bypassed), before any block takes A
        use rawdawg_effects::dynamics::limiter::{P_LOOKAHEAD, TYPE_ID};
        let exported = exported_plugins().into_iter().find(|e| e.native_type_id == TYPE_ID).unwrap();
        let shared = Shared::new(&exported).unwrap();
        let (Loaded { mut processor, .. }, mut link) = shared.link(spec()).unwrap();
        let mut wrapper = EffectWrapper::new(exported.has_mix);
        link.begin(&mut processor, Some(&mut wrapper));
        let envelope = |p: &dyn Processor| save_envelope(TYPE_ID, &p.save_state(), false, 1.0).unwrap();
        assert_eq!(shared.load_state(&envelope(exported.make().unwrap().as_ref())).unwrap(), LoadOutcome::Playing);
        shared.edit(WRAP_BYPASS, 1.0);
        let mut b = exported.make().unwrap();
        b.set_param(ParamId(P_LOOKAHEAD), 1.0);
        assert_eq!(shared.load_state(&envelope(b.as_ref())).unwrap(), LoadOutcome::AtRestart);
        for _ in 0..2 {
            let block = link.begin(&mut processor, Some(&mut wrapper));
            link.take_edits(
                &shared,
                block,
                |step| match step {
                    Play::Write(id, n) => {
                        let taken = effect_takes(id, n);
                        if !wrapper.apply_param(id, taken) {
                            processor.set_param(ParamId(id), taken);
                        }
                        None
                    }
                    Play::Taken(id, n) => Some(effect_takes(id, n)),
                },
                |_, _, _| {},
            );
        }
        assert!(!wrapper.bypass, "the edit for A does not play on the activation's state");
        assert!(!shared.edits.pending(), "nor waits for a load that never comes");
        assert_eq!(parse_state(TYPE_ID, &shared.save_state().unwrap()).unwrap().bypass, Some(false), "the host has B");
    }

    #[test]
    fn the_main_copy_accepts_the_writes_the_audio_thread_accepts_across_loads_and_activations() {
        // review 6382669581: a patch without modulation routes, and a voice pool sized by an
        // earlier activation
        use rawdawg_synthesizer::params::{MAX_VOICES, MOD_DEPTH, mod_param};
        let exported = synth();
        let shared = Shared::new(&exported).unwrap();
        let normalized = |id: u32, phys: f64| shared.descriptor_by_id(id).unwrap().to_normalized(phys);
        let host = |shared: &Shared, audio: &mut Audio, id: u32, n: f32| {
            audio.link.note_played(shared, audio.block, id, n);
            audio.processor.set_param(ParamId(id), n);
        };
        let agree = |shared: &Shared, audio: &Audio, id: u32| {
            assert_eq!(shared.value(id), audio.processor.param(ParamId(id)), "parameter {id}");
            let mut saved = exported.make().unwrap();
            saved.load_state(&shared.save_state().unwrap()).unwrap();
            assert_eq!(saved.param(ParamId(id)), audio.processor.param(ParamId(id)), "saved parameter {id}");
        };
        let mut audio = Audio::new(&shared);
        audio.block(&shared);
        shared.load_state(&rawdawg_synthesizer::Patch::default().to_json()).unwrap();
        audio.block(&shared);
        let depth = mod_param(0, MOD_DEPTH);
        host(&shared, &mut audio, depth, 0.8);
        agree(&shared, &audio, depth);
        host(&shared, &mut audio, MAX_VOICES, normalized(MAX_VOICES, 7.0));
        agree(&shared, &audio, MAX_VOICES);
        // the next activation's pool is sized for 8 voices
        let mut audio = Audio::new(&shared);
        audio.block(&shared);
        host(&shared, &mut audio, MAX_VOICES, normalized(MAX_VOICES, 15.0));
        agree(&shared, &audio, MAX_VOICES);
        shared.edit(MAX_VOICES, normalized(MAX_VOICES, 31.0));
        audio.block(&shared);
        agree(&shared, &audio, MAX_VOICES);
    }

    #[test]
    fn a_whole_editor_gesture_written_while_the_audio_thread_takes_edits_reaches_the_host_in_order() {
        // review 6382669581: begin, value and end of a resonance gesture are written right after
        // the block took the resonance slot, with another edit pending
        use clack_plugin::events::event_types::{ParamGestureBeginEvent, ParamGestureEndEvent, ParamValueEvent};
        use clack_plugin::events::io::EventBuffer;
        use rawdawg_synthesizer::params::PORTAMENTO;
        let exported = synth();
        let shared = Shared::new(&exported).unwrap();
        let mut audio = Audio::new(&shared);
        audio.block(&shared);
        shared.edit(PORTAMENTO, 0.5);
        let core = shared.core.clone();
        gui::tests::after_next_take(shared.edits.slot(RES).unwrap(), move || {
            core.edits.push_gesture(RES, gui::BEGIN);
            core.edit(RES, 0.3);
            core.edits.push_gesture(RES, gui::END);
        });
        // what the host gets from a block: (kind, parameter) in order
        let block = |audio: &mut Audio| {
            let mut buffer = EventBuffer::new();
            let mut output = OutputEvents::from_buffer(&mut buffer);
            audio.begin();
            let processor = &mut audio.processor;
            let table = integer_table(processor.descriptors());
            audio.link.take_edits(&shared, audio.block, |step| synth_play(processor.as_mut(), &table, step), |id, flags, n| report_edits(&mut output, id, flags, f64::from(n)));
            buffer
                .iter()
                .map(|e| {
                    if let Some(b) = e.as_event::<ParamGestureBeginEvent>() {
                        ("begin", b.param_id().unwrap().get())
                    } else if let Some(v) = e.as_event::<ParamValueEvent>() {
                        ("value", v.param_id().unwrap().get())
                    } else if let Some(x) = e.as_event::<ParamGestureEndEvent>() {
                        ("end", x.param_id().unwrap().get())
                    } else {
                        ("other", 0)
                    }
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(block(&mut audio), vec![("value", PORTAMENTO)]);
        assert_eq!(block(&mut audio), vec![("begin", RES), ("value", RES), ("end", RES)]);
        assert_eq!(resonance(&shared, audio.processor.as_ref()), [0.3; 3]);
    }

    #[test]
    fn an_editor_edit_the_plugin_caps_or_refuses_reaches_the_host_as_the_value_it_took() {
        // review 6384993661: 32 voices chosen in an activation with a pool of 8; a waveform for a
        // wavetable layer, which has none to choose
        use clack_plugin::events::event_types::ParamValueEvent;
        use clack_plugin::events::io::EventBuffer;
        use rawdawg_synthesizer::params::{L_WAVE, MAX_VOICES, layer_param};
        let exported = synth();
        let shared = Shared::new(&exported).unwrap();
        let wave = layer_param(0, L_WAVE);
        let descriptor = |id: u32| shared.descriptor_by_id(id).unwrap();
        shared.edit(MAX_VOICES, descriptor(MAX_VOICES).to_normalized(7.0));
        let mut audio = Audio::new(&shared);
        let discrete = integer_table(audio.processor.descriptors());
        // the parameter values a block sends the host, as `process` sends them
        let sent = |audio: &mut Audio| {
            let mut buffer = EventBuffer::new();
            let mut output = OutputEvents::from_buffer(&mut buffer);
            audio.begin();
            let processor = &mut audio.processor;
            let table = integer_table(processor.descriptors());
            audio.link.take_edits(
                &shared,
                audio.block,
                |step| synth_play(processor.as_mut(), &table, step),
                |id, flags, n| report_edits(&mut output, id, flags, to_plain_rt(&discrete, id, n)),
            );
            buffer.iter().filter_map(|e| e.as_event::<ParamValueEvent>().map(|v| (v.param_id().unwrap().get(), v.value()))).collect::<Vec<_>>()
        };
        sent(&mut audio);
        shared.edit(MAX_VOICES, descriptor(MAX_VOICES).to_normalized(31.0));
        shared.edit(wave, descriptor(wave).to_normalized(2.0));
        let out = sent(&mut audio);
        assert_eq!(out, vec![(MAX_VOICES, 7.0), (wave, 0.0)], "8 voices, and no waveform");
        for (id, plain) in out {
            let read = to_plain(descriptor(id), shared.value(id).unwrap());
            let played = to_plain(descriptor(id), audio.processor.param(ParamId(id)).unwrap());
            assert_eq!((read, played), (plain, plain), "parameter {id}: sent, read back and played agree");
        }
        // 64 voices chosen where the oscillator budget leaves 60: both copies take 60 as the
        // count asked for, so one unison voice fewer leaves 60 on both sides
        use rawdawg_synthesizer::params::L_UNISON;
        let mut p = rawdawg_synthesizer::Patch { max_voices: 64, ..Default::default() };
        p.layers = (0..4).map(|_| rawdawg_synthesizer::patch::Layer { unison: 4, ..rawdawg_synthesizer::patch::Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw) }).collect();
        shared.load_state(&p.to_json()).unwrap();
        let mut audio = Audio::new(&shared); // a pool of 64
        sent(&mut audio);
        let unison = layer_param(0, L_UNISON);
        let host = |audio: &mut Audio, phys: f64| {
            let n = descriptor(unison).to_normalized(phys);
            audio.link.note_played(&shared, audio.block, unison, n);
            audio.processor.set_param(ParamId(unison), n);
        };
        host(&mut audio, 4.0); // five on layer 0: the budget leaves 60
        shared.edit(MAX_VOICES, descriptor(MAX_VOICES).to_normalized(63.0));
        assert_eq!(sent(&mut audio), vec![(MAX_VOICES, 59.0)]);
        host(&mut audio, 3.0);
        assert_eq!(shared.value(MAX_VOICES), audio.processor.param(ParamId(MAX_VOICES)));
        assert_eq!(to_plain(descriptor(MAX_VOICES), shared.value(MAX_VOICES).unwrap()), 59.0);
    }

    #[test]
    fn an_editor_edit_is_sent_to_the_host_as_the_audio_thread_took_it_after_a_change_the_main_copy_had_not_seen() {
        // review 6385591635: a pool of 64, 16 oscillators a note, 62 voices. Block A takes the
        // editor's slots (none), the editor chooses 63 (`main` still counts 16 a note), then
        // block A plays the host's fifth unison voice on layer 0 (17 a note: 60 voices at most).
        // Block B, with no host change, plays the edit.
        use clack_plugin::events::event_types::ParamValueEvent;
        use clack_plugin::events::io::EventBuffer;
        use rawdawg_synthesizer::params::{L_UNISON, MAX_VOICES, layer_param};
        let exported = synth();
        let shared = Shared::new(&exported).unwrap();
        let descriptor = |id: u32| shared.descriptor_by_id(id).unwrap();
        let mut p = rawdawg_synthesizer::Patch { max_voices: 64, ..Default::default() };
        p.layers = (0..4).map(|_| rawdawg_synthesizer::patch::Layer { unison: 4, ..rawdawg_synthesizer::patch::Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw) }).collect();
        shared.load_state(&p.to_json()).unwrap();
        let mut audio = Audio::new(&shared);
        let table = integer_table(audio.processor.descriptors());
        audio.block(&shared);
        let voices = |n: f64| descriptor(MAX_VOICES).to_normalized(n - 1.0);
        audio.link.note_played(&shared, audio.block, MAX_VOICES, voices(62.0));
        audio.processor.set_param(ParamId(MAX_VOICES), voices(62.0));
        audio.block(&shared);
        assert_eq!(to_plain(descriptor(MAX_VOICES), shared.value(MAX_VOICES).unwrap()), 61.0);
        // block A
        audio.begin();
        audio.take_edits(&shared);
        shared.edit(MAX_VOICES, voices(63.0));
        let unison = layer_param(0, L_UNISON);
        let five = descriptor(unison).to_normalized(4.0);
        audio.link.note_played(&shared, audio.block, unison, five);
        audio.processor.set_param(ParamId(unison), five);
        // block B: what the host is sent
        let mut buffer = EventBuffer::new();
        let mut output = OutputEvents::from_buffer(&mut buffer);
        audio.begin();
        let processor = &mut audio.processor;
        audio.link.take_edits(
            &shared,
            audio.block,
            |step| synth_play(processor.as_mut(), &table, step),
            |id, flags, v| report_edits(&mut output, id, flags, to_plain_rt(&table, id, v)),
        );
        let sent: Vec<_> = buffer.iter().filter_map(|e| e.as_event::<ParamValueEvent>().map(|v| (v.param_id().unwrap().get(), v.value()))).collect();
        assert_eq!(sent, vec![(MAX_VOICES, 59.0)], "60 voices, as the audio thread took it");
        let read = to_plain(descriptor(MAX_VOICES), shared.value(MAX_VOICES).unwrap());
        let played = to_plain(descriptor(MAX_VOICES), audio.processor.param(ParamId(MAX_VOICES)).unwrap());
        let saved = rawdawg_synthesizer::Patch::from_json(&shared.save_state().unwrap()).unwrap().max_voices;
        assert_eq!((read, played, saved), (59.0, 59.0, 60));
        // and both copies took 60 as the count asked for: one unison voice fewer keeps 60
        let four = descriptor(unison).to_normalized(3.0);
        audio.link.note_played(&shared, audio.block, unison, four);
        audio.processor.set_param(ParamId(unison), four);
        assert_eq!(shared.value(MAX_VOICES), audio.processor.param(ParamId(MAX_VOICES)));
        assert_eq!(to_plain(descriptor(MAX_VOICES), shared.value(MAX_VOICES).unwrap()), 59.0);
    }

    #[test]
    fn editor_unison_edits_taken_in_one_block_or_two_end_no_held_note() {
        // review 6386542344: 64 notes held at the budget; the editor lowers layer 1 to three
        // unison voices, then raises layer 0 to five: before one block, or with a block between
        use rawdawg_synthesizer::params::{L_UNISON, layer_param};
        use rawdawg_types::events::TimedEvent;
        let exported = synth();
        let mut p = rawdawg_synthesizer::Patch { max_voices: 64, ..Default::default() };
        p.layers = (0..4).map(|_| rawdawg_synthesizer::patch::Layer { unison: 4, ..rawdawg_synthesizer::patch::Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw) }).collect();
        let run = |together: bool| {
            let shared = Shared::new(&exported).unwrap();
            shared.load_state(&p.to_json()).unwrap();
            let mut audio = Audio::new(&shared);
            let play = |audio: &mut Audio, events: &[TimedEvent]| {
                let (mut l, mut r) = (vec![0.0f32; 64], vec![0.0f32; 64]);
                let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
                let transport = TransportView::stopped(48_000.0);
                audio.processor.process(&mut ProcessContext { audio: AudioBlock::output_only(64, &mut outs), events, transport: &transport });
            };
            let notes: Vec<TimedEvent> = (0..64u32).map(|i| TimedEvent::note_on(0, EventSource::Host, 0, i + 1, 24 + i as u8, 0.8)).collect();
            play(&mut audio, &notes);
            let unison = |l: u32, phys: f64| (layer_param(l, L_UNISON), shared.descriptor_by_id(layer_param(l, L_UNISON)).unwrap().to_normalized(phys));
            let (one, zero) = (unison(1, 2.0), unison(0, 4.0));
            shared.edit(one.0, one.1);
            if !together {
                audio.block(&shared);
                play(&mut audio, &[]);
            }
            shared.edit(zero.0, zero.1);
            audio.block(&shared);
            play(&mut audio, &[]);
            let synth = audio.processor.as_any_mut().downcast_mut::<rawdawg_synthesizer::Synth>().unwrap();
            (synth.rendering_voices(), synth.stats().stolen_voices)
        };
        assert_eq!(run(true), ((64, 0), 0), "one block: every held note plays on");
        assert_eq!(run(false), ((64, 0), 0), "two blocks");
    }

    #[test]
    fn while_a_load_waits_for_the_restart_the_activation_plays_on_and_changes_count_for_both() {
        use rawdawg_effects::dynamics::limiter::{P_CEILING, P_LOOKAHEAD, P_RELEASE, TYPE_ID};
        let exported = exported_plugins().into_iter().find(|e| e.native_type_id == TYPE_ID).unwrap();
        let shared = Shared::new(&exported).unwrap();
        let (Loaded { mut processor, .. }, mut link) = shared.link(spec()).unwrap();
        let mut wrapper = EffectWrapper::new(exported.has_mix);
        link.begin(&mut processor, Some(&mut wrapper));
        let latency = processor.latency_frames();
        // a state of the same latency, bypassed, then one with more lookahead before any block:
        // neither plays before the restart
        let bypassed = save_envelope(TYPE_ID, &exported.make().unwrap().save_state(), true, 1.0).unwrap();
        assert_eq!(shared.load_state(&bypassed).unwrap(), LoadOutcome::Playing);
        let mut longer = exported.make().unwrap();
        longer.set_param(ParamId(P_LOOKAHEAD), 1.0);
        let envelope = save_envelope(TYPE_ID, &longer.save_state(), true, 1.0).unwrap();
        assert_eq!(shared.load_state(&envelope).unwrap(), LoadOutcome::AtRestart);
        let block = link.begin(&mut processor, Some(&mut wrapper));
        assert_eq!(processor.latency_frames(), latency, "the activation's state plays on");
        assert!(!wrapper.bypass, "with its wrapper values");
        // the host and the editor go on: played now, and in the state the restart plays
        link.note_played(&shared, block, P_CEILING, 0.5);
        processor.set_param(ParamId(P_CEILING), 0.5);
        shared.edit(P_RELEASE, 0.25);
        let block = link.begin(&mut processor, Some(&mut wrapper));
        link.take_edits(
            &shared,
            block,
            |step| match step {
                Play::Write(id, n) => {
                    processor.set_param(ParamId(id), effect_takes(id, n));
                    None
                }
                Play::Taken(id, n) => Some(effect_takes(id, n)),
            },
            |_, _, _| {},
        );
        assert_eq!(processor.param(ParamId(P_RELEASE)), Some(0.25));
        assert!(!shared.edits.pending());
        let saved = parse_state(TYPE_ID, &shared.save_state().unwrap()).unwrap();
        assert_eq!(saved.bypass, Some(true));
        let mut restarted = exported.make().unwrap();
        restarted.load_state(&saved.processor).unwrap();
        for (id, value) in [(P_LOOKAHEAD, 1.0), (P_CEILING, 0.5), (P_RELEASE, 0.25)] {
            assert_eq!(restarted.param(ParamId(id)), Some(value), "parameter {id}");
        }
    }
}

#[cfg(test)]
mod host_tests {
    //! Editor edits through `process`, as a host drives it, beside the host's own changes. The
    //! editor's side is the plugin's shared state, as the editor window has it.
    use super::{Core, RawdawgEntry, SYNTH_CLAP_ID, gui};
    use clack_extensions::latency::PluginLatency;
    use clack_extensions::state::PluginState;
    use clack_host::events::event_types::*;
    use clack_host::prelude::*;
    use rawdawg_synthesizer::params;
    use std::cell::RefCell;
    use std::sync::Arc;

    thread_local! {
        static CREATED: RefCell<Option<Arc<Core>>> = const { RefCell::new(None) };
    }

    /// The state of the instance created last on this thread (`Shared::new`).
    pub(super) fn created(core: &Arc<Core>) {
        CREATED.with(|c| *c.borrow_mut() = Some(core.clone()));
    }

    struct HostShared;
    impl<'a> SharedHandler<'a> for HostShared {
        fn request_restart(&self) {}
        fn request_process(&self) {}
        fn request_callback(&self) {}
    }
    struct HostMain;
    impl<'a> MainThreadHandler<'a> for HostMain {}
    struct Host;
    impl HostHandlers for Host {
        type Shared<'a> = HostShared;
        type MainThread<'a> = HostMain;
        type AudioProcessor<'a> = ();
    }

    const BLOCK: usize = 256;

    struct Rig {
        instance: PluginInstance<Host>,
        audio: Option<StartedPluginAudioProcessor<Host>>,
        core: Arc<Core>,
    }

    impl Rig {
        fn new(id: &str) -> Self {
            let entry = PluginEntry::load_from_clack::<RawdawgEntry>(c"/test").unwrap();
            let info = HostInfo::new("test", "rawDAWg", "https://github.com/rawdawg-audio/rawDAWg", "0.1.0").unwrap();
            let id = std::ffi::CString::new(id).unwrap();
            let instance = PluginInstance::<Host>::new(|_| HostShared, |_| HostMain, &entry, &id, &info).unwrap();
            let core = CREATED.with(|c| c.borrow_mut().take()).unwrap();
            let mut rig = Self { instance, audio: None, core };
            rig.activate();
            rig
        }
        fn activate(&mut self) {
            let config = PluginAudioConfiguration { sample_rate: 48_000.0, min_frames_count: 1, max_frames_count: BLOCK as u32 };
            self.audio = Some(self.instance.activate(|_, _| (), config).unwrap().start_processing().unwrap());
        }
        fn restart(&mut self) {
            let audio = self.audio.take().unwrap();
            self.instance.deactivate(audio.stop_processing());
            self.activate();
        }
        fn load(&mut self, bytes: &[u8]) {
            let h = self.instance.plugin_handle();
            h.get_extension::<PluginState>().unwrap().load(&h, &mut std::io::Cursor::new(bytes)).unwrap();
        }
        fn save(&mut self) -> Vec<u8> {
            let mut bytes = Vec::new();
            let h = self.instance.plugin_handle();
            h.get_extension::<PluginState>().unwrap().save(&h, &mut bytes).unwrap();
            bytes
        }
        fn latency(&mut self) -> u32 {
            let h = self.instance.plugin_handle();
            h.get_extension::<PluginLatency>().unwrap().get(&h)
        }
        /// An edit in the editor: a gesture with one value, as the editor window makes it.
        fn edit(&self, id: u32, value: f32) {
            self.core.edits.push_gesture(id, gui::BEGIN);
            self.core.edit(id, value);
            self.core.edits.push_gesture(id, gui::END);
        }
        /// One block of `input` (both channels; `BLOCK` frames) with the host's parameter
        /// changes `(frame, id, plain value)`: the left output, and what the plugin sent as
        /// `(kind, id, value)` in order.
        fn block(&mut self, input: &[f32], changes: &[(u32, u32, f64)]) -> (Vec<f32>, Vec<(&'static str, u32, f64)>) {
            let mut events = EventBuffer::new();
            for &(at, id, value) in changes {
                events.push(&ParamValueEvent::new(at, ClapId::new(id), Pckn::match_all(), value));
            }
            let (mut il, mut ir) = (input.to_vec(), input.to_vec());
            let (mut ol, mut or) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
            let (mut in_ports, mut out_ports) = (AudioPorts::with_capacity(2, 1), AudioPorts::with_capacity(2, 1));
            let ins = in_ports.with_input_buffers([AudioPortBuffer {
                latency: 0,
                channels: AudioPortBufferType::f32_input_only([il.as_mut_slice(), ir.as_mut_slice()].into_iter().map(InputChannel::variable)),
            }]);
            let mut outs =
                out_ports.with_output_buffers([AudioPortBuffer { latency: 0, channels: AudioPortBufferType::f32_output_only([ol.as_mut_slice(), or.as_mut_slice()].into_iter()) }]);
            let mut sent = EventBuffer::with_capacity(64);
            let evs = InputEvents::from_buffer(&events);
            let mut output = OutputEvents::from_buffer(&mut sent);
            self.audio.as_mut().unwrap().process(&ins, &mut outs, &evs, &mut output, None, None).unwrap();
            let sent = sent
                .iter()
                .filter_map(|e| {
                    if let Some(b) = e.as_event::<ParamGestureBeginEvent>() {
                        Some(("begin", b.param_id()?.get(), 0.0))
                    } else if let Some(v) = e.as_event::<ParamValueEvent>() {
                        Some(("value", v.param_id()?.get(), v.value()))
                    } else {
                        e.as_event::<ParamGestureEndEvent>().and_then(|x| Some(("end", x.param_id()?.get(), 0.0)))
                    }
                })
                .collect();
            (ol, sent)
        }
        fn silence(&mut self) -> Vec<(&'static str, u32, f64)> {
            self.block(&[0.0; BLOCK], &[]).1
        }
        /// The value the host reads, plain as CLAP has it.
        fn plain(&self, id: u32) -> f64 {
            let main = self.core.main().unwrap();
            let d = main.processor.descriptors().iter().find(|d| d.id.0 == id).unwrap();
            super::to_plain(d, main.value(id).unwrap())
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            if let Some(a) = self.audio.take() {
                self.instance.deactivate(a.stop_processing());
            }
        }
    }

    #[test]
    fn an_editor_gesture_and_a_later_host_change_in_one_block_go_to_the_host_and_on_as_played() {
        // review 6385876837: resonance 0.25 in the editor, the host's 0.9 at frame 100
        let mut rig = Rig::new(SYNTH_CLAP_ID);
        rig.silence();
        rig.edit(params::FILTER_RESONANCE, 0.25);
        let (_, sent) = rig.block(&[0.0; BLOCK], &[(100, params::FILTER_RESONANCE, 0.9)]);
        let res = params::FILTER_RESONANCE;
        assert_eq!(sent, vec![("begin", res, 0.0), ("value", res, 0.25), ("end", res, 0.0)], "the editor's gesture, as the musician made it");
        rig.silence();
        assert_eq!(rig.plain(res), f64::from(0.9f32), "the host's later change goes on");
        let saved = rawdawg_synthesizer::Patch::from_json(&rig.save()).unwrap();
        let played = rawdawg_synthesizer::Synth::new(saved);
        assert_eq!(rawdawg_dsp::processor::Processor::param(&played, rawdawg_types::ParamId(res)), Some(0.9));
    }

    #[test]
    fn a_voice_count_the_host_asks_for_after_an_editor_edit_in_the_block_stays_the_one_asked_for() {
        // review 6385876837: a pool of 64 the unison limits to 60; 50 in the editor, the host's
        // 64 later in the block; then one unison voice fewer
        let mut p = rawdawg_synthesizer::Patch { max_voices: 64, ..Default::default() };
        p.layers = (0..4).map(|_| rawdawg_synthesizer::patch::Layer { unison: 4, ..rawdawg_synthesizer::patch::Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw) }).collect();
        let mut rig = Rig::new(SYNTH_CLAP_ID);
        rig.load(&p.to_json());
        rig.restart();
        let (voices, unison) = (params::MAX_VOICES, params::layer_param(0, params::L_UNISON));
        rig.block(&[0.0; BLOCK], &[(0, unison, 4.0)]);
        assert_eq!(rig.plain(voices), 59.0);
        let d = rig.core.main().unwrap().processor.descriptors().iter().find(|d| d.id.0 == voices).copied().unwrap();
        rig.edit(voices, d.to_normalized(49.0));
        let (_, sent) = rig.block(&[0.0; BLOCK], &[(100, voices, 63.0)]);
        assert_eq!(sent, vec![("begin", voices, 0.0), ("value", voices, 49.0), ("end", voices, 0.0)]);
        assert_eq!(rig.plain(voices), 59.0, "the host's 64, as the budget leaves 60");
        rig.block(&[0.0; BLOCK], &[(0, unison, 3.0)]);
        rig.silence();
        assert_eq!(rig.plain(voices), 63.0, "the host's 64 again");
        assert_eq!(rawdawg_synthesizer::Patch::from_json(&rig.save()).unwrap().max_voices, 64);
    }

    #[test]
    fn an_editor_and_a_host_oversampling_change_in_one_block_keep_the_activations_delay() {
        // review 6385876837: 2× at activation; 1× in the editor, 4× from the host, one block
        // (and the other way round: 2× and 4× have the same delay, so 1× is the one that shows)
        use rawdawg_effects::distortion::single::P_OVERSAMPLE;
        // where an impulse is heard (the oversampling filters' peak), before and after
        let mut impulse = [0.0f32; BLOCK];
        impulse[0] = 0.5;
        let heard = |rig: &mut Rig| {
            let (out, _) = rig.block(&impulse, &[]);
            for _ in 0..4 {
                rig.silence();
            }
            out.iter().enumerate().fold((0, 0.0f32), |best, (i, s)| if s.abs() > best.1 { (i, s.abs()) } else { best }).0
        };
        for (editor, host) in [(0.0, 2.0), (2.0, 0.0)] {
            let mut rig = Rig::new("rawdawg.fx.distortion");
            let latency = rig.latency();
            assert!(latency > 0);
            let before = heard(&mut rig);
            let d = rig.core.main().unwrap().processor.descriptors().iter().find(|d| d.id.0 == P_OVERSAMPLE).copied().unwrap();
            rig.edit(P_OVERSAMPLE, d.to_normalized(editor));
            let (_, sent) = rig.block(&[0.0; BLOCK], &[(10, P_OVERSAMPLE, host)]);
            assert_eq!(sent, vec![("begin", P_OVERSAMPLE, 0.0), ("value", P_OVERSAMPLE, editor), ("end", P_OVERSAMPLE, 0.0)]);
            for _ in 0..4 {
                rig.silence();
            }
            assert_eq!((heard(&mut rig), rig.latency()), (before, latency), "editor {editor}, host {host}: heard and reported with the activation's delay");
        }
    }

    /// The review's patch: a pool of 64, four layers of four unison voices, then a fifth on
    /// layer 0 from the host (17 oscillators a note: 60 voices).
    fn at_the_budget_with_a_fifth_unison_voice() -> Rig {
        let mut p = rawdawg_synthesizer::Patch { max_voices: 64, ..Default::default() };
        p.layers = (0..4).map(|_| rawdawg_synthesizer::patch::Layer { unison: 4, ..rawdawg_synthesizer::patch::Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw) }).collect();
        let mut rig = Rig::new(SYNTH_CLAP_ID);
        rig.load(&p.to_json());
        rig.restart();
        rig.block(&[0.0; BLOCK], &[(0, params::layer_param(0, params::L_UNISON), 4.0)]);
        assert_eq!(rig.plain(params::MAX_VOICES), 59.0);
        rig
    }

    #[test]
    fn two_editor_edits_that_depend_on_each_other_end_the_same_in_one_block_or_two() {
        // review 6386166498: one unison voice fewer and 63 voices, in either order, made before
        // one block or with a block between them
        let (voices, unison) = (params::MAX_VOICES, params::layer_param(0, params::L_UNISON));
        let descriptor = |rig: &Rig, id: u32| rig.core.main().unwrap().processor.descriptors().iter().find(|d| d.id.0 == id).copied().unwrap();
        for (order, expected) in [([unison, voices], 62.0), ([voices, unison], 59.0)] {
            let mut ends = Vec::new();
            for together in [true, false] {
                let mut rig = at_the_budget_with_a_fifth_unison_voice();
                let mut sent_voices = None;
                for (k, &id) in order.iter().enumerate() {
                    let value = if id == voices { descriptor(&rig, voices).to_normalized(62.0) } else { descriptor(&rig, unison).to_normalized(3.0) };
                    rig.edit(id, value);
                    if !together || k == 1 {
                        let (_, sent) = rig.block(&[0.0; BLOCK], &[]);
                        sent_voices = sent.iter().find(|e| e.0 == "value" && e.1 == voices).map(|e| e.2).or(sent_voices);
                    }
                }
                rig.silence();
                let saved = rawdawg_synthesizer::Patch::from_json(&rig.save()).unwrap().max_voices;
                ends.push((sent_voices, rig.plain(voices), saved));
            }
            assert_eq!(ends[0], ends[1], "{order:?}: one block and two end the same");
            assert_eq!(ends[0], (Some(expected), expected, expected as u32 + 1), "{order:?}: as the editor showed it");
        }
    }

    #[test]
    fn an_editor_edit_in_a_block_full_of_host_events_plays_as_an_event_and_keeps_the_delay() {
        // review 6386166498: 2× at activation; 1× in the editor, and 4 096 Drive events from the
        // host in the same block
        use rawdawg_effects::distortion::single::{P_DRIVE, P_OVERSAMPLE};
        let mut rig = Rig::new("rawdawg.fx.distortion");
        let latency = rig.latency();
        let mut impulse = [0.0f32; BLOCK];
        impulse[0] = 0.5;
        let heard = |rig: &mut Rig| {
            let (out, _) = rig.block(&impulse, &[]);
            for _ in 0..4 {
                rig.silence();
            }
            out.iter().enumerate().fold((0, 0.0f32), |best, (i, s)| if s.abs() > best.1 { (i, s.abs()) } else { best }).0
        };
        let before = heard(&mut rig);
        let d = rig.core.main().unwrap().processor.descriptors().iter().find(|d| d.id.0 == P_OVERSAMPLE).copied().unwrap();
        rig.edit(P_OVERSAMPLE, d.to_normalized(0.0));
        let drive: Vec<(u32, u32, f64)> = (0..super::MAX_EVENTS).map(|k| ((k * BLOCK / super::MAX_EVENTS) as u32, P_DRIVE, 0.5)).collect();
        let (_, sent) = rig.block(&[0.0; BLOCK], &drive);
        assert_eq!(sent, vec![("begin", P_OVERSAMPLE, 0.0), ("value", P_OVERSAMPLE, 0.0), ("end", P_OVERSAMPLE, 0.0)]);
        for _ in 0..4 {
            rig.silence();
        }
        assert_eq!((heard(&mut rig), rig.latency()), (before, latency), "heard and reported with the activation's delay");
    }
}

#[cfg(test)]
mod velocity_zero_tests {
    use super::*;
    use clack_plugin::events::Pckn;
    use clack_plugin::events::event_types::{MidiEvent, NoteOnEvent};
    use clack_plugin::events::io::{EventBuffer, InputEvents};
    use rawdawg_types::limits::{MAX_BLOCK_EVENTS, RELEASE_ALLOWANCE};

    fn translated(buf: &EventBuffer) -> Vec<TimedEvent> {
        let room = MAX_BLOCK_EVENTS + RELEASE_ALLOWANCE + 1;
        let (mut out, mut scratch) = (Vec::with_capacity(room), Vec::with_capacity(room));
        translate_events(&InputEvents::from_buffer(buf), &mut out, &mut scratch, 512, &[]);
        out
    }

    #[test]
    fn a_native_note_on_of_velocity_zero_is_an_attack_and_a_midi_one_a_release() {
        // review 6385876717: CLAP defines a note-on of velocity 0 as an attack (it went in as a
        // note-off); MIDI's note-on of velocity 0 stays a release
        let mut buf = EventBuffer::new();
        buf.push(&NoteOnEvent::new(0, Pckn::new(0u16, 0u16, 60u16, 1u32), 0.0));
        buf.push(&MidiEvent::new(1, 0, [0x90, 62, 0]));
        let out = translated(&buf);
        assert!(matches!(out[0].kind, EventKind::NoteOn { pitch: 60, velocity: 0.0, .. }), "{out:?}");
        assert!(out[0].is_valid(512), "an attack of velocity 0 is a valid event");
        assert!(matches!(out[1].kind, EventKind::NoteOff { pitch: 62, .. }), "{out:?}");
        assert_eq!(out.len(), 2, "{out:?}");
    }

    #[test]
    fn a_batch_of_attacks_past_the_release_allowance_ends_no_note() {
        // review 6385876717: more note-ons of velocity 0 than the releases' allowance, and no
        // release: they are attacks, taken up to the other events' allowance, and the block ends
        // no note (they were admitted as releases, and the block ended every note)
        let mut buf = EventBuffer::new();
        for k in 0..RELEASE_ALLOWANCE + 1 {
            buf.push(&NoteOnEvent::new(0, Pckn::new(0u16, 1u16, (k % 128) as u16, k as u32), 0.0));
        }
        let out = translated(&buf);
        assert!(!out.iter().any(|e| matches!(e.kind, EventKind::AllNotesOff { .. })), "no note is ended");
        assert!(out.iter().all(|e| matches!(e.kind, EventKind::NoteOn { .. })), "every event is an attack");
        assert_eq!(out.len(), MAX_BLOCK_EVENTS, "the attacks the other events' allowance takes");
    }
}
