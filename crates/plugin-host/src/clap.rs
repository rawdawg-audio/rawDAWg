//! In-process CLAP bridge (PLUGIN_API.md §3, PLUG-02).
//!
//! One plugin instance per project instance, split the way the ABI wants:
//! [`ClapInstance`] owns the main-thread half (`PluginInstance`: parameters,
//! state, latency, activation) and lives in the app's mirror map as a
//! `Box<dyn Processor>`; [`ClapProcessor`] owns the audio half
//! (`StartedPluginAudioProcessor`) inside the realtime plan. The audio half is
//! created by [`ClapInstance::activate_for_rt`] during plan compilation (main
//! thread), moves to the RT thread with the plan, migrates between plans without
//! re-activation, and returns through a channel when the retired plan is dropped
//! (off RT) so the main thread can deactivate it.
//!
//! Third-party plugins are untrusted native code: a crash or hang inside
//! `process` cannot be contained in-process (PLUGIN_API.md §3); non-finite output
//! and processing errors are caught, zeroed and counted.

use crate::catalog::PluginDescription;
use crate::hosted::{MAX_PARAM_TEXT_CHARS, ParamTextCache};
use crate::main_thread::MainThreadCell;
use clack_extensions::audio_ports::{AudioPortInfoBuffer, PluginAudioPorts};
use clack_extensions::latency::PluginLatency;
use clack_extensions::note_ports::{NoteDialects, NotePortInfoBuffer, PluginNotePorts};
use clack_extensions::params::{ParamInfoBuffer, ParamInfoFlags, PluginParams};
use clack_extensions::render::{PluginRender, RenderMode};
use clack_extensions::state::PluginState;
use clack_extensions::tail::PluginTail;
use clack_host::events::event_types::{
    MidiEvent, NoteChokeEvent, NoteExpressionEvent, NoteExpressionType, NoteOffEvent, NoteOnEvent, ParamValueEvent, TransportEvent, TransportFlags,
};
use clack_host::events::{EventFlags, EventHeader, Match};
use clack_host::prelude::*;
use clack_host::utils::{BeatTime, SecondsTime};
use rawdawg_dsp::processor::{PrepareError, PrepareSpec, ProcessContext, Processor, Tail, sanitize_display_text};
use rawdawg_types::events::{EventKind, NoteExpression, TimedEvent};
use rawdawg_types::params::ParamCategory;
use rawdawg_types::{ParamDescriptor, ParamId, ParamMapping, ParamUnit};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};

use crate::host::{MainThread, Shared};

/// Host handlers used for live instances.
pub struct RawdawgHost;

impl HostHandlers for RawdawgHost {
    type Shared<'a> = Shared;
    type MainThread<'a> = MainThread;
    type AudioProcessor<'a> = ();

    fn declare_extensions(builder: &mut HostExtensions<Self>, _shared: &Shared) {
        crate::host::declare_editor_extensions(builder);
    }
}

/// Opaque state larger than this is refused (PROJECT_FORMAT.md: 64 MiB per instance).
pub const MAX_STATE_BYTES: usize = 64 * 1024 * 1024;
/// Parameters above this count are not exposed as descriptors (the plugin's GUI still works).
pub const MAX_PARAMS: usize = 4096;

/// A loaded module, shared by every instance created from it (keeps the library mapped).
pub struct LoadedModule {
    pub path: PathBuf,
    entry: PluginEntry,
}

impl LoadedModule {
    /// A module that is part of this program instead of a file (`PluginEntry::load_from_clack`):
    /// tests host a plugin of their own through it.
    pub fn linked(entry: PluginEntry) -> Arc<Self> {
        Arc::new(Self { path: PathBuf::new(), entry })
    }
}

/// Per-process cache of loaded modules by canonical path.
#[derive(Default)]
pub struct ModuleCache {
    modules: HashMap<PathBuf, Arc<LoadedModule>>,
}

impl ModuleCache {
    /// Load (or reuse) the module at `path`.
    ///
    /// # Safety
    /// Executes native code from `path`. Only call for modules the user chose to use
    /// (catalog entries that passed the isolated scan).
    pub unsafe fn load(&mut self, path: &Path) -> Result<Arc<LoadedModule>, String> {
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if let Some(m) = self.modules.get(&key) {
            return Ok(m.clone());
        }
        // SAFETY: forwarded from the caller's contract.
        let entry = unsafe { PluginEntry::load(path) }.map_err(|e| format!("cannot load {}: {e}", path.display()))?;
        let m = Arc::new(LoadedModule { path: key.clone(), entry });
        self.modules.insert(key, m.clone());
        Ok(m)
    }

    pub fn loaded(&self) -> impl Iterator<Item = &Arc<LoadedModule>> {
        self.modules.values()
    }
}

/// File descriptors that are ready now (non-blocking `poll`).
#[cfg(unix)]
fn poll_fds(fds: &[(std::os::fd::RawFd, clack_extensions::posix_fd::FdFlags)]) -> Vec<(std::os::fd::RawFd, clack_extensions::posix_fd::FdFlags)> {
    use clack_extensions::posix_fd::FdFlags;
    let mut pfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|(fd, f)| libc::pollfd {
            fd: *fd,
            events: (if f.contains(FdFlags::READ) { libc::POLLIN } else { 0 }) | (if f.contains(FdFlags::WRITE) { libc::POLLOUT } else { 0 }),
            revents: 0,
        })
        .collect();
    if pfds.is_empty() {
        return Vec::new();
    }
    // SAFETY: a valid array of pollfd for its length; timeout 0 never blocks.
    let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, 0) };
    if n <= 0 {
        return Vec::new();
    }
    pfds.iter()
        .filter(|p| p.revents != 0)
        .map(|p| {
            let mut f = FdFlags::empty();
            if p.revents & libc::POLLIN != 0 {
                f |= FdFlags::READ;
            }
            if p.revents & libc::POLLOUT != 0 {
                f |= FdFlags::WRITE;
            }
            if p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                f |= FdFlags::ERROR;
            }
            (p.fd, f)
        })
        .collect()
}

/// Static parameter descriptors for one plugin id, leaked once per process so they can be
/// handed out as `&'static` (bounded by the number of distinct plugins ever instantiated).
fn descriptor_cache() -> &'static Mutex<HashMap<String, &'static [ParamDescriptor]>> {
    static CACHE: OnceLock<Mutex<HashMap<String, &'static [ParamDescriptor]>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn leak_str(s: &str) -> &'static str {
    static CACHE: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut c = cache.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(v) = c.get(s) {
        return v;
    }
    let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
    c.insert(s.to_owned(), leaked);
    leaked
}

/// Internal processor type id of a hosted CLAP plugin (`clap:<plugin id>`).
pub fn type_id_for(plugin_id: &str) -> &'static str {
    leak_str(&format!("clap:{plugin_id}"))
}

/// Build (or fetch) the descriptor table for a plugin from its live parameter info.
fn descriptors_for(plugin_id: &str, handle: &PluginMainThreadHandle, params: Option<&PluginParams>) -> &'static [ParamDescriptor] {
    let mut cache = descriptor_cache().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(d) = cache.get(plugin_id) {
        return d;
    }
    let mut out = Vec::new();
    if let Some(params) = params {
        let count = (params.count(handle) as usize).min(MAX_PARAMS);
        for i in 0..count as u32 {
            let mut buf = ParamInfoBuffer::new();
            let Some(info) = params.get_info(handle, i, &mut buf) else { continue };
            let name = leak_str(&String::from_utf8_lossy(info.name));
            let module = String::from_utf8_lossy(info.module);
            let key =
                leak_str(&if module.is_empty() { format!("p{}", info.id.get()) } else { format!("{}.{}", module.replace(['/', ' '], "_").to_ascii_lowercase(), info.id.get()) });
            let (min, max) =
                if info.min_value.is_finite() && info.max_value.is_finite() && info.max_value > info.min_value { (info.min_value, info.max_value) } else { (0.0, 1.0) };
            let default = (((info.default_value - min) / (max - min)) as f32).clamp(0.0, 1.0);
            let mapping = stepped_mapping(info.flags.contains(ParamInfoFlags::IS_STEPPED), min, max);
            let mut d = ParamDescriptor::continuous(info.id.get(), key, name, ParamUnit::None, mapping, if default.is_finite() { default } else { 0.0 }, ParamCategory::Effects);
            d.flags.automatable = info.flags.contains(ParamInfoFlags::IS_AUTOMATABLE);
            d.flags.modulatable = info.flags.contains(ParamInfoFlags::IS_MODULATABLE);
            d.flags.stepped = info.flags.contains(ParamInfoFlags::IS_STEPPED);
            d.flags.hidden = info.flags.contains(ParamInfoFlags::IS_HIDDEN);
            d.flags.read_only = info.flags.contains(ParamInfoFlags::IS_READONLY);
            d.flags.is_bypass = info.flags.contains(ParamInfoFlags::IS_BYPASS);
            out.push(d);
        }
    }
    let leaked: &'static [ParamDescriptor] = Box::leak(out.into_boxed_slice());
    cache.insert(plugin_id.to_owned(), leaked);
    leaked
}

/// Largest integer range shown as discrete steps; wider stepped ranges stay linear (rounded).
pub const MAX_DISCRETE_STEPS: u32 = 1024;

/// Mapping for a plugin parameter's plain range. CLAP stepped parameters take integer
/// values: 0..1 is a switch, 0..N (N ≤ [`MAX_DISCRETE_STEPS`] − 1) a choice of N + 1 steps,
/// anything else a linear range that is rounded when sent.
fn stepped_mapping(stepped: bool, min: f64, max: f64) -> ParamMapping {
    if stepped && min == 0.0 && max <= 1.0 {
        ParamMapping::Toggle
    } else if stepped && min == 0.0 && max.fract() == 0.0 && max < f64::from(MAX_DISCRETE_STEPS) {
        ParamMapping::Discrete { steps: max as u32 + 1 }
    } else {
        ParamMapping::Linear { min, max }
    }
}

/// Audio port layout as declared by the plugin (channel counts per port).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PortLayout {
    pub inputs: Vec<u32>,
    pub outputs: Vec<u32>,
    pub note_inputs: u32,
    pub accepts_clap_notes: bool,
    pub accepts_midi: bool,
}

/// What the RT half returns when its plan is dropped.
struct Returned(StartedPluginAudioProcessor<RawdawgHost>);

/// Main-thread half of a hosted CLAP plugin; also the app's parameter/state mirror.
pub struct ClapInstance {
    module: Arc<LoadedModule>,
    cell: MainThreadCell<RefCell<PluginInstance<RawdawgHost>>>,
    plugin_id: String,
    type_id: &'static str,
    descriptors: &'static [ParamDescriptor],
    layout: PortLayout,
    /// Cached normalized values (refreshed from the plugin on the main thread).
    values: Vec<f32>,
    /// Readouts from the plugin's `value_to_text`.
    texts: ParamTextCache,
    /// Activation currently out on the RT thread, if any.
    active: Option<(f64, usize)>,
    latency: u32,
    return_tx: Sender<Returned>,
    return_rx: Receiver<Returned>,
    pub info: PluginDescription,
    /// Processing problems reported by RT halves (non-finite output, process errors).
    pub problems: Arc<std::sync::atomic::AtomicU32>,
    /// The plugin's own editor, open in a rawDAWg window. The window is a main-thread object
    /// (an `HWND` on Windows), so it sits in a [`MainThreadCell`] like the plugin instance.
    editor: Option<MainThreadCell<OpenEditor>>,
}

/// A plugin editor shown in a top-level rawDAWg window.
struct OpenEditor {
    window: rawdawg_ui::window::NativeWindow,
    resizable: bool,
}

/// Result of servicing an open plugin editor ([`ClapInstance::editor_idle`],
/// [`crate::vst3::Vst3Instance::editor_idle`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EditorIdle {
    /// The editor is still open.
    pub open: bool,
    /// Parameter values changed since the last call (edits in the plugin's editor).
    pub edited: bool,
    /// Edits the owner must forward to the running audio processor as parameter events
    /// (VST3: the editor's `performEdit`; CLAP plugins apply their own editor's edits).
    pub forward: Vec<(ParamId, f32)>,
}

/// The embedded editor API of this platform.
fn editor_config() -> clack_extensions::gui::GuiConfiguration<'static> {
    use clack_extensions::gui::{GuiApiType, GuiConfiguration};
    GuiConfiguration { api_type: if cfg!(target_os = "windows") { GuiApiType::WIN32 } else { GuiApiType::X11 }, is_floating: false }
}

impl ClapInstance {
    /// Instantiate `plugin_id` from `module` (main thread). Does not activate.
    pub fn new(module: Arc<LoadedModule>, info: &PluginDescription) -> Result<Self, String> {
        let plugin_id = info.plugin_id.clone();
        let id_c = std::ffi::CString::new(plugin_id.as_str()).map_err(|_| "plugin id contains NUL".to_owned())?;
        let mut instance = PluginInstance::<RawdawgHost>::new(|_| Shared::default(), |_| MainThread::default(), &module.entry, &id_c, &crate::host::host_info())
            .map_err(|e| format!("cannot instantiate {plugin_id}: {e}"))?;
        let (descriptors, layout, latency, values) = {
            let mut handle = instance.plugin_handle();
            let params = handle.get_extension::<PluginParams>();
            let descriptors = descriptors_for(&plugin_id, &handle, params.as_ref());
            let mut layout = PortLayout::default();
            if let Some(ports) = handle.get_extension::<PluginAudioPorts>() {
                for is_input in [true, false] {
                    let count = ports.count(&handle, is_input).min(16);
                    for i in 0..count {
                        let mut buf = AudioPortInfoBuffer::new();
                        let ch = ports.get(&handle, i, is_input, &mut buf).map(|p| p.channel_count).unwrap_or(0).min(64);
                        if is_input { layout.inputs.push(ch) } else { layout.outputs.push(ch) }
                    }
                }
            }
            if let Some(notes) = handle.get_extension::<PluginNotePorts>() {
                layout.note_inputs = notes.count(&handle, true);
                let mut buf = NotePortInfoBuffer::new();
                if let Some(p) = notes.get(&handle, 0, true, &mut buf) {
                    layout.accepts_clap_notes = p.supported_dialects.contains(NoteDialects::CLAP);
                    layout.accepts_midi = p.supported_dialects.contains(NoteDialects::MIDI);
                }
            }
            let latency = handle.get_extension::<PluginLatency>().map(|l| l.get(&handle)).unwrap_or(0);
            let values: Vec<f32> = descriptors
                .iter()
                .map(|d| params.as_ref().and_then(|p| p.get_value(&handle, ClapId::new(d.id.0))).map(|v| to_normalized(d, v)).unwrap_or(d.default_normalized))
                .collect();
            let _ = &mut handle;
            (descriptors, layout, latency, values)
        };
        let (return_tx, return_rx) = channel();
        Ok(Self {
            module,
            cell: MainThreadCell::new(RefCell::new(instance)),
            type_id: type_id_for(&plugin_id),
            plugin_id,
            descriptors,
            layout,
            values,
            texts: ParamTextCache::default(),
            active: None,
            latency,
            return_tx,
            return_rx,
            info: info.clone(),
            problems: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            editor: None,
        })
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }
    pub fn module_path(&self) -> &Path {
        &self.module.path
    }
    pub fn layout(&self) -> &PortLayout {
        &self.layout
    }

    /// Send notes as CLAP note events only and no MIDI (no controllers either), as to a plugin
    /// that takes only the CLAP dialect. False (nothing changed) when the plugin takes no CLAP
    /// notes. Lets the adapter's CLAP-only path be tested with a plugin that takes both.
    pub fn use_clap_dialect_only(&mut self) -> bool {
        if self.layout.accepts_clap_notes {
            self.layout.accepts_midi = false;
        }
        self.layout.accepts_clap_notes
    }

    /// Send notes as MIDI messages (channel and key) rather than CLAP note events, as to a
    /// plugin that takes only the MIDI dialect: notes are then addressed by key, not by id.
    /// Applies to the audio half activated after it; false (nothing changed) when the plugin
    /// takes no MIDI. Lets the adapter's MIDI path be tested with a plugin that takes both.
    pub fn use_midi_dialect(&mut self) -> bool {
        if self.layout.accepts_midi {
            self.layout.accepts_clap_notes = false;
        }
        self.layout.accepts_midi
    }
    pub fn is_instrument(&self) -> bool {
        self.info.is_instrument
    }
    /// Whether an audio half is currently out on the RT thread.
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }
    pub fn problem_count(&self) -> u32 {
        self.problems.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Run `f` with the main-thread handle (owner thread only; `None` elsewhere).
    fn with_handle<R>(&self, f: impl FnOnce(&mut PluginMainThreadHandle) -> R) -> Option<R> {
        let inst = self.cell.get()?;
        let mut inst = inst.borrow_mut();
        let mut handle = inst.plugin_handle();
        Some(f(&mut handle))
    }

    /// The normalized value the plugin reads from typed `text` (its `text_to_value`), or `None`
    /// when it does not understand the text (main thread).
    pub fn param_from_text(&self, id: ParamId, text: &str) -> Option<f32> {
        let d = self.descriptors.iter().find(|d| d.id == id)?;
        let text = std::ffi::CString::new(text).ok()?;
        let value = self.with_handle(|handle| handle.get_extension::<PluginParams>()?.text_to_value(handle, ClapId::new(id.0), &text)).flatten()?;
        value.is_finite().then(|| d.to_normalized(value))
    }

    /// Run `f` with the plugin instance itself (owner thread only).
    fn with_instance<R>(&self, f: impl FnOnce(&mut PluginInstance<RawdawgHost>) -> R) -> Option<R> {
        let inst = self.cell.get()?;
        Some(f(&mut inst.borrow_mut()))
    }

    /// Whether the plugin offers an embedded editor rawDAWg can show on this platform.
    pub fn has_editor(&self) -> bool {
        self.with_handle(|h| h.get_extension::<clack_extensions::gui::PluginGui>().is_some_and(|g| g.is_api_supported(h, editor_config()))).unwrap_or(false)
    }

    pub fn editor_is_open(&self) -> bool {
        self.editor.is_some()
    }

    /// The native id of the window holding the plugin's editor (X11 window id / HWND).
    pub fn editor_window_id(&self) -> Option<u64> {
        self.editor.as_ref().and_then(|e| e.get()).map(|e| e.window.raw_id())
    }

    /// Open the plugin's editor in a new top-level window titled `title` (main thread).
    pub fn open_editor(&mut self, title: &str) -> Result<(), String> {
        use clack_extensions::gui::{GuiSize, PluginGui, Window as ClapWindow};
        use rawdawg_ui::window::{NativeWindow, Parent};
        if self.editor.is_some() {
            return Ok(());
        }
        let opened = self.with_handle(|h| -> Result<OpenEditor, String> {
            let gui = h.get_extension::<PluginGui>().ok_or("the plugin has no editor")?;
            if !gui.is_api_supported(h, editor_config()) {
                return Err("the plugin's editor does not support an embedded window on this platform".into());
            }
            gui.create(h, editor_config()).map_err(|e| format!("the plugin could not create its editor: {e:?}"))?;
            let _ = gui.set_scale(h, 1.0);
            let size = gui.get_size(h).filter(|s| s.width > 0 && s.height > 0 && s.width <= 16_384 && s.height <= 16_384).unwrap_or(GuiSize { width: 640, height: 480 });
            let resizable = gui.can_resize(h);
            let window = match NativeWindow::open(Parent::TopLevel, size.width, size.height, title) {
                Ok(w) => w,
                Err(e) => {
                    gui.destroy(h);
                    return Err(format!("cannot open a window for the editor: {e}"));
                }
            };
            #[cfg(target_os = "windows")]
            // SAFETY: a live HWND of ours that outlives the editor (destroyed after gui.destroy).
            let parent = unsafe { ClapWindow::from_win32_hwnd(window.raw_id() as usize as *mut std::ffi::c_void) };
            #[cfg(not(target_os = "windows"))]
            let parent = ClapWindow::from_x11_handle(window.raw_id() as std::ffi::c_ulong);
            // SAFETY: `parent` is a live window of ours; it stays alive until after the
            // plugin's editor is destroyed (`close_editor` calls `gui.destroy` first).
            if let Err(e) = unsafe { gui.set_parent(h, parent) } {
                gui.destroy(h);
                return Err(format!("the plugin refused the editor window: {e:?}"));
            }
            let _ = gui.show(h);
            Ok(OpenEditor { window, resizable })
        });
        self.editor = Some(MainThreadCell::new(opened.ok_or("the plugin instance is not available on this thread")??));
        Ok(())
    }

    /// Close the editor (main thread). The plugin destroys its window first, then ours goes.
    pub fn close_editor(&mut self) {
        let Some(editor) = self.editor.take() else { return };
        self.with_handle(|h| {
            if let Some(gui) = h.get_extension::<clack_extensions::gui::PluginGui>() {
                gui.destroy(h);
            }
        });
        drop(editor);
        self.with_instance(|inst| {
            inst.access_handler(|mt| {
                mt.timers.borrow_mut().clear();
                #[cfg(unix)]
                mt.fds.borrow_mut().clear();
            })
        });
    }

    /// Service the open editor (main thread, every UI frame): window events, the plugin's
    /// timers and file descriptors, resize / close / flush requests. Reports whether the
    /// plugin's parameter values changed.
    pub fn editor_idle(&mut self) -> EditorIdle {
        use clack_extensions::gui::{GuiSize, PluginGui};
        use rawdawg_ui::window::WindowEvent;
        let Some(editor) = self.editor.as_mut().and_then(|e| e.get_mut()) else { return EditorIdle::default() };
        let mut close = false;
        let mut resize: Option<(u32, u32)> = None;
        for e in editor.window.poll() {
            match e {
                WindowEvent::CloseRequested | WindowEvent::Destroyed => close = true,
                WindowEvent::Resized(w, h) if editor.resizable => resize = Some((w, h)),
                _ => {}
            }
        }
        if close {
            self.close_editor();
            return EditorIdle::default();
        }
        let now = std::time::Instant::now();
        let Some(inst) = self.cell.get() else { return EditorIdle { open: true, ..Default::default() } };
        let (requested_size, closed_by_plugin, flush) = {
            let mut inst = inst.borrow_mut();
            let due = inst.access_handler(|mt| mt.due_timers(now));
            #[cfg(unix)]
            let ready: Vec<(std::os::fd::RawFd, clack_extensions::posix_fd::FdFlags)> = inst.access_handler(|mt| poll_fds(&mt.fds.borrow()));
            let handle = inst.plugin_handle();
            if let Some(timer) = handle.get_extension::<clack_extensions::timer::PluginTimer>() {
                for id in due {
                    timer.on_timer(&handle, id);
                }
            }
            #[cfg(unix)]
            if let Some(posix) = handle.get_extension::<clack_extensions::posix_fd::PluginPosixFd>() {
                for (fd, flags) in ready {
                    posix.on_fd(&handle, fd, flags);
                }
            }
            if let (Some((w, h)), Some(gui)) = (resize, handle.get_extension::<PluginGui>()) {
                let adjusted = gui.adjust_size(&handle, GuiSize { width: w, height: h }).unwrap_or(GuiSize { width: w, height: h });
                let _ = gui.set_size(&handle, adjusted);
            }
            inst.access_shared_handler(|s| {
                (
                    s.gui_resize.lock().ok().and_then(|mut r| r.take()),
                    s.gui_closed.swap(false, std::sync::atomic::Ordering::Relaxed),
                    s.flush_requested.swap(false, std::sync::atomic::Ordering::Relaxed),
                )
            })
        };
        if closed_by_plugin {
            self.close_editor();
            return EditorIdle::default();
        }
        if let Some(size) = requested_size
            && let Some(editor) = self.editor.as_mut().and_then(|e| e.get_mut())
        {
            let _ = editor.window.set_size(size.width, size.height);
            self.with_handle(|h| {
                if let Some(gui) = h.get_extension::<PluginGui>() {
                    let _ = gui.set_size(h, size);
                }
            });
        }
        if flush && self.active.is_none() {
            // the editor changed parameters while the plugin is idle: let it report them
            self.with_instance(|inst| {
                let params = inst.plugin_handle().get_extension::<PluginParams>();
                if let (Some(params), Some(mut handle)) = (params, inst.inactive_plugin_handle()) {
                    let input = EventBuffer::new();
                    let mut out = EventBuffer::new();
                    params.flush(&mut handle, &input.as_input(), &mut out.as_output());
                }
            });
        }
        let before = self.values.clone();
        self.refresh_values();
        EditorIdle { open: true, edited: before != self.values, forward: Vec::new() }
    }

    /// Refresh the cached parameter values from the plugin (main thread; call at UI rate).
    pub fn refresh_values(&mut self) {
        let descriptors = self.descriptors;
        let fresh: Option<Vec<Option<f32>>> = self.with_handle(|handle| {
            let params = handle.get_extension::<PluginParams>();
            descriptors.iter().map(|d| params.as_ref().and_then(|p| p.get_value(handle, ClapId::new(d.id.0))).map(|val| to_normalized(d, val))).collect()
        });
        if let Some(fresh) = fresh {
            for (v, f) in self.values.iter_mut().zip(fresh) {
                if let Some(f) = f {
                    *v = f;
                }
            }
        }
    }

    /// Take back every audio half that a dropped plan returned, and deactivate it.
    pub fn collect_returns(&mut self) {
        while let Ok(Returned(started)) = self.return_rx.try_recv() {
            let stopped = started.stop_processing();
            self.with_instance(|inst| inst.deactivate(stopped));
            self.active = None;
        }
    }

    /// Render without real-time limits from the next activation on: for the copy an export plays
    /// (ADR 0025). A plugin that has CLAP's `render` extension is told so, and may then take the
    /// time it needs (wait for its samples, use its best quality); one that has not renders as it
    /// plays, and so does one that declines. `Err` for a plugin that says it can only run in real
    /// time (a proxy of hardware): an export cannot play it. Main thread, before activation.
    pub fn set_offline(&mut self) -> Result<(), String> {
        if self.active.is_some() {
            return Err("the plugin is already active".into());
        }
        self.with_handle(|handle| {
            let Some(render) = handle.get_extension::<PluginRender>() else { return Ok(()) };
            if render.has_realtime_requirement(handle) {
                return Err("it can only run in real time".to_owned());
            }
            let _ = render.set(handle, RenderMode::Offline);
            Ok(())
        })
        .unwrap_or_else(|| Err("plugin instance used off its main thread".to_owned()))
    }

    /// Produce the RT half for a plan compiled with `spec`. If an audio half is already out
    /// (a previous plan still running), a carrying shell is returned and takes the running
    /// processor over in `migrate_from`; otherwise the plugin is activated now.
    pub fn activate_for_rt(&mut self, spec: &PrepareSpec) -> Result<ClapProcessor, String> {
        self.collect_returns();
        let wanted = (spec.sample_rate, spec.max_frames);
        if let Some(active) = self.active
            && active != wanted
        {
            // The old plan still holds a processor activated for another configuration; it
            // comes back once that plan is dropped. Until then we cannot re-activate.
            return Err("plugin is still active at another sample rate or block size; try again after the engine switched".into());
        }
        let shell = |audio: Option<StartedPluginAudioProcessor<RawdawgHost>>, this: &Self| {
            let in_ch: usize = this.layout.inputs.iter().map(|&c| c as usize).sum();
            let out_ch: usize = this.layout.outputs.iter().map(|&c| c as usize).sum();
            ClapProcessor {
                audio,
                return_tx: this.return_tx.clone(),
                type_id: this.type_id,
                descriptors: this.descriptors,
                layout: this.layout.clone(),
                in_bufs: (0..in_ch).map(|_| vec![0.0f32; spec.max_frames]).collect(),
                out_bufs: (0..out_ch).map(|_| vec![0.0f32; spec.max_frames]).collect(),
                in_ports: AudioPorts::with_capacity(in_ch, this.layout.inputs.len()),
                out_ports: AudioPorts::with_capacity(out_ch, this.layout.outputs.len()),
                events_in: EventBuffer::with_capacity(spec.max_events + this.descriptors.len()),
                max_events_in: spec.max_events + this.descriptors.len(),
                pending: crate::hosted::QueuedParams::new(this.descriptors.len()),
                steady_time: 0,
                latency: this.latency,
                tail: this.with_handle(|h| h.get_extension::<PluginTail>()).flatten(),
                sample_rate: spec.sample_rate,
                max_frames: spec.max_frames,
                problems: this.problems.clone(),
                values: this.values.clone(),
                pitch_ids: crate::hosted::PitchIds::new(),
            }
        };
        if self.active.is_some() {
            return Ok(shell(None, self));
        }
        let config = PluginAudioConfiguration { sample_rate: spec.sample_rate, min_frames_count: 1, max_frames_count: spec.max_frames as u32 };
        let (started, latency) = self
            .with_instance(|inst| {
                let stopped = inst.activate(|_, _| (), config).map_err(|e| format!("activation failed: {e}"))?;
                // latency is valid once activated
                let latency = {
                    let handle = inst.plugin_handle();
                    handle.get_extension::<PluginLatency>().map(|l| l.get(&handle)).unwrap_or(0)
                };
                match stopped.start_processing() {
                    Ok(s) => Ok((s, latency)),
                    Err(e) => {
                        inst.deactivate(e.into_stopped_processor());
                        Err("start_processing failed".to_owned())
                    }
                }
            })
            .ok_or_else(|| "plugin instance used off its main thread".to_owned())??;
        self.latency = latency;
        self.active = Some(wanted);
        let mut p = shell(None, self);
        p.latency = latency;
        p.audio = Some(started);
        Ok(p)
    }

    /// Opaque plugin state bytes (main thread).
    pub fn plugin_state(&mut self) -> Option<Vec<u8>> {
        self.with_handle(|handle| {
            let state = handle.get_extension::<PluginState>()?;
            let mut out = Vec::new();
            state.save(handle, &mut out).ok()?;
            Some(out)
        })
        .flatten()
    }

    /// Load opaque plugin state bytes (main thread).
    pub fn load_plugin_state(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() > MAX_STATE_BYTES {
            return Err(format!("plugin state is {} bytes (limit {MAX_STATE_BYTES})", bytes.len()));
        }
        let r = self.with_handle(|handle| {
            let state = handle.get_extension::<PluginState>().ok_or("plugin has no state extension")?;
            state.load(handle, &mut std::io::Cursor::new(bytes)).map_err(|e| format!("plugin rejected the state: {e}"))
        });
        let r = r.unwrap_or_else(|| Err("plugin instance used off its main thread".to_owned()));
        if r.is_ok() {
            self.refresh_values();
        }
        r
    }

    /// Mark the instance as returned if the plan that held its audio half was dropped
    /// before collection (defensive; `collect_returns` handles the normal path).
    pub fn poll(&mut self) {
        self.collect_returns();
    }
}

fn to_normalized(d: &ParamDescriptor, value: f64) -> f32 {
    match d.mapping {
        ParamMapping::Linear { min, max } if max > min => (((value - min) / (max - min)) as f32).clamp(0.0, 1.0),
        ParamMapping::Toggle => {
            if value >= 0.5 {
                1.0
            } else {
                0.0
            }
        }
        ParamMapping::Discrete { .. } => d.to_normalized(value.round()),
        _ => (value as f32).clamp(0.0, 1.0),
    }
}

fn to_plugin_value(d: &ParamDescriptor, normalized: f32) -> f64 {
    let v = d.to_physical(normalized);
    if d.flags.stepped { v.round() } else { v }
}

/// Project-side JSON envelope for an external instance's state.
pub const STATE_KEY: &str = "clap_state_b64";

/// Error for a state blob that is still a `plugin-state/` file reference (unreadable file).
pub(crate) const NOT_INLINE: &str = "the saved plugin state is still a plugin-state file reference (the file could not be read)";

impl Drop for ClapInstance {
    fn drop(&mut self) {
        // the plugin's editor goes before the plugin and before our parent window
        self.close_editor();
    }
}

impl Processor for ClapInstance {
    fn type_id(&self) -> &'static str {
        self.type_id
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn descriptors(&self) -> &'static [ParamDescriptor] {
        self.descriptors
    }
    fn prepare(&mut self, _spec: &PrepareSpec) -> Result<(), PrepareError> {
        // The mirror never processes; activation happens in `activate_for_rt`.
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        ctx.audio.copy_input_to_output();
    }
    fn reset(&mut self) {}
    fn latency_frames(&self) -> u32 {
        self.latency
    }
    fn tail(&self) -> Tail {
        Tail::Unknown
    }
    fn param(&self, id: ParamId) -> Option<f32> {
        self.descriptors.iter().position(|d| d.id == id).map(|i| self.values[i])
    }
    fn param_text(&self, id: ParamId, normalized: f32) -> Option<String> {
        let d = self.descriptors.iter().find(|d| d.id == id)?;
        let value = to_plugin_value(d, normalized.clamp(0.0, 1.0));
        self.texts.get_or(id.0, normalized, || {
            self.with_handle(|handle| {
                let params = handle.get_extension::<PluginParams>()?;
                let mut buf = [0u8; 256];
                let text = params.value_to_text(handle, ClapId::new(id.0), value, &mut buf).ok()?;
                sanitize_display_text(&String::from_utf8_lossy(text), MAX_PARAM_TEXT_CHARS)
            })
            .flatten()
        })
    }
    fn set_param(&mut self, id: ParamId, normalized: f32) -> bool {
        let Some(i) = self.descriptors.iter().position(|d| d.id == id) else { return false };
        let v = normalized.clamp(0.0, 1.0);
        self.values[i] = v;
        if self.active.is_none() {
            // inactive: the main-thread flush is the only way to reach the plugin
            let value = to_plugin_value(&self.descriptors[i], v);
            self.with_instance(|inst| {
                let params = inst.plugin_handle().get_extension::<PluginParams>();
                if let (Some(params), Some(mut handle)) = (params, inst.inactive_plugin_handle()) {
                    let mut buf = EventBuffer::with_capacity(1);
                    buf.push(&ParamValueEvent::new(0, ClapId::new(id.0), Pckn::match_all(), value));
                    let mut out = EventBuffer::new();
                    params.flush(&mut handle, &buf.as_input(), &mut out.as_output());
                }
            });
        }
        // active: the RT half receives the same change as an `EventKind::Param` event
        true
    }
    fn save_state(&self) -> Vec<u8> {
        let Some(bytes) = self
            .with_handle(|handle| {
                let state = handle.get_extension::<PluginState>()?;
                let mut bytes = Vec::new();
                state.save(handle, &mut bytes).ok()?;
                Some(bytes)
            })
            .flatten()
        else {
            return Vec::new();
        };
        let env = serde_json::json!({ "format": "clap", "plugin_id": self.plugin_id, STATE_KEY: crate::b64::encode(&bytes) });
        serde_json::to_vec(&env).unwrap_or_default()
    }
    fn load_state(&mut self, bytes: &[u8]) -> Result<(), String> {
        let v: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| format!("external state envelope is not JSON: {e}"))?;
        let Some(obj) = v.as_object() else { return Err("external state envelope is not an object".into()) };
        if let Some(id) = obj.get("plugin_id").and_then(|p| p.as_str())
            && id != self.plugin_id
        {
            return Err(format!("state belongs to {id}, not {}", self.plugin_id));
        }
        let Some(field) = obj.get(STATE_KEY) else { return Ok(()) };
        let Some(b64) = field.as_str() else { return Err(NOT_INLINE.into()) };
        let raw = crate::b64::decode(b64)?;
        self.texts.clear();
        self.load_plugin_state(&raw)
    }
}

/// Realtime half of a hosted CLAP plugin.
pub struct ClapProcessor {
    audio: Option<StartedPluginAudioProcessor<RawdawgHost>>,
    return_tx: Sender<Returned>,
    type_id: &'static str,
    descriptors: &'static [ParamDescriptor],
    layout: PortLayout,
    in_bufs: Vec<Vec<f32>>,
    out_bufs: Vec<Vec<f32>>,
    in_ports: AudioPorts,
    out_ports: AudioPorts,
    events_in: EventBuffer,
    /// The events `events_in` holds (preallocated): every event a block of the plan's budget
    /// passes (`PrepareSpec::max_events`), after the parameter writes queued before it (one a
    /// parameter at most). The adapter adds nothing to what the stage sends (a panic is not
    /// expanded: the stage sends every release and pedal lift itself), so a release is never cut
    /// off behind other events and the list never grows on the audio thread (review 6384937060: the list was sized for the
    /// default budget, and a larger one's release behind automation was cut off).
    max_events_in: usize,
    /// Parameter writes made between blocks, the latest a parameter (`hosted::QueuedParams`).
    pending: crate::hosted::QueuedParams,
    steady_time: u64,
    latency: u32,
    /// Its tail extension, which the audio thread may ask ([`Processor::holds_sound`]).
    tail: Option<PluginTail>,
    sample_rate: f64,
    max_frames: usize,
    problems: Arc<std::sync::atomic::AtomicU32>,
    values: Vec<f32>,
    /// The ids given the attacks known only by their pitch, sent as CLAP notes
    /// ([`crate::hosted::PitchIds`]).
    pitch_ids: crate::hosted::PitchIds,
}

/// A note on `pitch`: with its id (one per source: `host_note_id`), or (a pitch id: the note
/// has none) with "any id", as CLAP expects for notes without ids.
fn note_target(ch: u16, pitch: u8, source: rawdawg_types::events::EventSource, note_id: u32) -> Pckn {
    // a release of a note by its id on any key (`ANY_KEY`) is CLAP's key wildcard, -1, not key
    // 255 (review 6405504064)
    let key = if pitch == rawdawg_types::events::ANY_KEY { Match::<u16>::All } else { Match::Specific(u16::from(pitch & 0x7F)) };
    if note_id & rawdawg_types::events::PITCH_NOTE_ID != 0 {
        Pckn::new(0u16, ch, key, Match::<u32>::All)
    } else {
        Pckn::new(0u16, ch, key, rawdawg_types::events::host_note_id(source, note_id))
    }
}

/// Who a per-note event addresses: the note with that id, or (a pitch id) the note on that key.
fn expression_target(ch: u16, source: rawdawg_types::events::EventSource, note_id: u32) -> Pckn {
    if note_id & rawdawg_types::events::PITCH_NOTE_ID != 0 {
        Pckn::new(0u16, ch, (note_id & 0x7F) as u16, Match::<u32>::All)
    } else {
        Pckn::new(0u16, ch, Match::<u16>::All, rawdawg_types::events::host_note_id(source, note_id))
    }
}

impl ClapProcessor {
    /// CLAP's reset (audio thread): kills every voice the plugin holds and keeps its parameters.
    /// The notes it ended take their pitch ids with them (review 6381333743), whichever way the
    /// reset came: a panic in the events, or a direct [`Processor::reset`] (review 6382623717:
    /// the direct one kept them, and a retrigger's key-up went out under the dead voice's id).
    fn reset_plugin(&mut self) {
        if let Some(a) = self.audio.as_mut() {
            a.reset();
        }
        self.pitch_ids.clear();
    }

    /// Where the plugin's output events go: nowhere. The adapter reads none of them (a parameter
    /// the plugin changes itself is read from its main thread), and a sink that kept them would
    /// grow on the audio thread past what it reserved (review 6385370290 (1): an `EventBuffer`
    /// appends without a capacity check). It takes any number of events and allocates nothing.
    pub fn output_sink() -> OutputEvents<'static> {
        OutputEvents::void()
    }

    /// The events the adapter passes the plugin in one block: the plan's event budget
    /// (`PrepareSpec::max_events`) and the parameter writes queued between blocks (one a parameter).
    pub fn event_capacity(&self) -> usize {
        self.max_events_in
    }

    /// Pass the plugin no notes from now on, as to an instrument with no note input: for tests,
    /// where a note it was given before plays on as a plugin's own sequencer would.
    pub fn ignore_note_input(&mut self) {
        self.layout.accepts_clap_notes = false;
        self.layout.accepts_midi = false;
    }

    /// The note events the plugin got in the last block, in order: ("on", "off" or "choke", MIDI channel,
    /// key, note id; -1 for "any", as CLAP writes a wildcard), from CLAP note events and MIDI
    /// note messages alike. What the adapter delivered, for tests of its release rule.
    pub fn delivered_notes(&self) -> Vec<(&'static str, i16, i16, i32)> {
        self.events_in
            .iter()
            .filter_map(|e| {
                if let Some(n) = e.as_event::<NoteOnEvent>() {
                    let r = n.as_raw();
                    Some(("on", r.channel, r.key, r.note_id))
                } else if let Some(n) = e.as_event::<NoteOffEvent>() {
                    let r = n.as_raw();
                    Some(("off", r.channel, r.key, r.note_id))
                } else if let Some(n) = e.as_event::<NoteChokeEvent>() {
                    let r = n.as_raw();
                    Some(("choke", r.channel, r.key, r.note_id))
                } else if let Some(m) = e.as_event::<MidiEvent>() {
                    let d = m.data();
                    match d[0] & 0xF0 {
                        0x90 if d[2] > 0 => Some(("on", i16::from(d[0] & 0x0F), i16::from(d[1]), -1)),
                        0x80 | 0x90 => Some(("off", i16::from(d[0] & 0x0F), i16::from(d[1]), -1)),
                        0xB0 if d[1] == 120 || d[1] == 123 => Some(("off", i16::from(d[0] & 0x0F), -1, -1)),
                        _ => None,
                    }
                } else {
                    None
                }
            })
            .collect()
    }

    /// The parameter values the plugin got in the last block: for tests of the adapter's room.
    pub fn delivered_params(&self) -> usize {
        self.events_in.iter().filter(|e| e.as_event::<ParamValueEvent>().is_some()).count()
    }

    fn push_note_events(&mut self, events: &[TimedEvent], start: usize) {
        for e in events {
            if self.events_in.len() as usize >= self.max_events_in {
                break;
            }
            let t = e.frame - start as u32;
            let ch = u16::from(e.channel & 0x0F);
            match e.kind {
                // an attack known only by its pitch gets an id of its own, its release that id (a
                // pitch id would be a wildcard: every note on the key, review 6379441534); with
                // no id left it is refused (counted)
                EventKind::NoteOn { note_id, pitch, velocity } if self.layout.accepts_clap_notes && note_id & rawdawg_types::events::PITCH_NOTE_ID != 0 => {
                    match self.pitch_ids.attack(e.source, ch as u8, pitch & 0x7F) {
                        Some(id) => self.events_in.push(&NoteOnEvent::new(t, Pckn::new(0u16, ch, u16::from(pitch & 0x7F), id), f64::from(velocity))),
                        None => {
                            self.problems.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
                // a choke goes as one to a plugin that takes CLAP notes (it cuts the note, release
                // and all), and as a note-off in MIDI, which has none (review 6366749168)
                EventKind::NoteOff { note_id, pitch } | EventKind::NoteChoke { note_id, pitch }
                    if self.layout.accepts_clap_notes && note_id & rawdawg_types::events::PITCH_NOTE_ID != 0 =>
                {
                    if let Some(id) = self.pitch_ids.release(e.source, ch as u8, pitch & 0x7F) {
                        let at = Pckn::new(0u16, ch, u16::from(pitch & 0x7F), id);
                        if matches!(e.kind, EventKind::NoteChoke { .. }) {
                            self.events_in.push(&NoteChokeEvent::new(t, at));
                        } else {
                            self.events_in.push(&NoteOffEvent::new(t, at, 0.0));
                        }
                    }
                }
                EventKind::NoteOn { note_id, pitch, velocity } if self.layout.accepts_clap_notes => {
                    self.events_in.push(&NoteOnEvent::new(t, note_target(ch, pitch, e.source, note_id), f64::from(velocity)));
                }
                EventKind::NoteOn { pitch, velocity, .. } if self.layout.accepts_midi => {
                    self.events_in.push(&MidiEvent::new(t, 0, [0x90 | ch as u8, pitch & 0x7F, (velocity * 127.0).round().clamp(1.0, 127.0) as u8]));
                }
                EventKind::NoteOff { note_id, pitch } if self.layout.accepts_clap_notes => {
                    self.events_in.push(&NoteOffEvent::new(t, note_target(ch, pitch, e.source, note_id), 0.0));
                }
                EventKind::NoteChoke { note_id, pitch } if self.layout.accepts_clap_notes => {
                    self.events_in.push(&NoteChokeEvent::new(t, note_target(ch, pitch, e.source, note_id)));
                }
                EventKind::NoteOff { pitch, .. } | EventKind::NoteChoke { pitch, .. } if self.layout.accepts_midi => {
                    self.events_in.push(&MidiEvent::new(t, 0, [0x80 | ch as u8, pitch & 0x7F, 0]));
                }
                // a plugin whose note input takes neither dialect we speak (or that has none)
                // gets no note: none is addressed to a port it never declared (review 6366759220)
                EventKind::NoteOn { .. } | EventKind::NoteOff { .. } | EventKind::NoteChoke { .. } => {}
                // one source's all-notes-off (a MIDI device ended) cannot be told to a plugin:
                // CLAP addresses notes by channel and key, not by who played them, so passing
                // it on would also cut the other devices' notes. The device's own note-offs
                // come before it; only an all-notes-off of every source (a panic) goes through.
                EventKind::AllNotesOff { source: Some(_) } => {}
                // a panic: the channel's note stage sends a release for every note the plugin
                // got and a lift for every pedal it pressed (ADR 0019), so nothing is added here:
                // an all-notes-off or a note-off for every note would end each attack a second
                // time (review 6346498604). The plugin is reset at it (`process`)
                EventKind::AllNotesOff { source: None } | EventKind::Reset => {}
                EventKind::Control { cc, value } if self.layout.accepts_midi => {
                    let byte = (value * 127.0).round().clamp(0.0, 127.0) as u8;
                    self.events_in.push(&MidiEvent::new(t, 0, [0xB0 | ch as u8, cc & 0x7F, byte]));
                }
                EventKind::PitchBend { value } if self.layout.accepts_midi => {
                    let v = rawdawg_types::events::bend_to_midi(value);
                    self.events_in.push(&MidiEvent::new(t, 0, [0xE0 | ch as u8, (v & 0x7F) as u8, (v >> 7) as u8]));
                }
                EventKind::ChannelPressure { value } if self.layout.accepts_midi => {
                    self.events_in.push(&MidiEvent::new(t, 0, [0xD0 | ch as u8, (value * 127.0).round().clamp(0.0, 127.0) as u8, 0]));
                }
                EventKind::NotePressure { note_id, value } if self.layout.accepts_clap_notes => {
                    self.events_in.push(&NoteExpressionEvent::new(t, expression_target(ch, e.source, note_id), NoteExpressionType::Pressure, f64::from(value.clamp(0.0, 1.0))));
                }
                EventKind::NoteExpression { note_id, expression, value } if self.layout.accepts_clap_notes => {
                    let (kind, v) = match expression {
                        NoteExpression::Volume => (NoteExpressionType::Volume, f64::from(value.clamp(0.0, 4.0))),
                        NoteExpression::Pan => (NoteExpressionType::Pan, f64::from(value.clamp(0.0, 1.0))),
                        NoteExpression::Tuning => (NoteExpressionType::Tuning, f64::from(value.clamp(-120.0, 120.0))),
                        NoteExpression::Vibrato => (NoteExpressionType::Vibrato, f64::from(value.clamp(0.0, 1.0))),
                        NoteExpression::Expression => (NoteExpressionType::Expression, f64::from(value.clamp(0.0, 1.0))),
                        NoteExpression::Brightness => (NoteExpressionType::Brightness, f64::from(value.clamp(0.0, 1.0))),
                        NoteExpression::Pressure => (NoteExpressionType::Pressure, f64::from(value.clamp(0.0, 1.0))),
                    };
                    self.events_in.push(&NoteExpressionEvent::new(t, expression_target(ch, e.source, note_id), kind, v));
                }
                EventKind::Param { id, value } => {
                    if let Some(i) = self.descriptors.iter().position(|d| d.id == id) {
                        self.values[i] = value.clamp(0.0, 1.0);
                        self.events_in.push(&ParamValueEvent::new(t, ClapId::new(id.0), Pckn::match_all(), to_plugin_value(&self.descriptors[i], value)));
                    }
                }
                _ => {}
            }
        }
    }

    /// Play frames `start..end` of the block: one `process` call of the plugin.
    fn process_span(&mut self, ctx: &mut ProcessContext<'_>, start: usize, end: usize) {
        let frames = end - start;
        self.events_in.clear();
        // queued non-RT sets first (bypassed inserts, UI), then this block's events
        for k in 0..self.pending.len() {
            if let Some((i, v)) = self.pending.get(k) {
                let d = &self.descriptors[i];
                self.events_in.push(&ParamValueEvent::new(0, ClapId::new(d.id.0), Pckn::match_all(), to_plugin_value(d, v)));
            }
        }
        self.pending.clear();
        self.push_note_events(crate::hosted::span_events(ctx.events, start, end), start);
        // inputs: main port gets the chain audio (mono downmix when the port is mono),
        // the second port the sidechain when fed, further ports silence
        let mut ch_i = 0usize;
        for (pi, &chans) in self.layout.inputs.iter().enumerate() {
            let src: Option<(&[f32], &[f32])> = match pi {
                0 if ctx.audio.inputs.len() >= 2 => Some((&ctx.audio.inputs[0][start..end], &ctx.audio.inputs[1][start..end])),
                0 if ctx.audio.inputs.len() == 1 => Some((&ctx.audio.inputs[0][start..end], &ctx.audio.inputs[0][start..end])),
                1 if ctx.audio.sidechain.len() >= 2 => Some((&ctx.audio.sidechain[0][start..end], &ctx.audio.sidechain[1][start..end])),
                _ => None,
            };
            for c in 0..chans as usize {
                let buf = &mut self.in_bufs[ch_i + c][..frames];
                match (src, chans, c) {
                    (Some((l, r)), 1, _) => {
                        for i in 0..frames {
                            buf[i] = 0.5 * (l[i] + r[i]);
                        }
                    }
                    (Some((l, _)), _, 0) => buf.copy_from_slice(l),
                    (Some((_, r)), _, 1) => buf.copy_from_slice(r),
                    _ => buf.fill(0.0),
                }
            }
            ch_i += chans as usize;
        }
        for b in &mut self.out_bufs {
            b[..frames].fill(0.0);
        }
        let transport = self.transport_event(ctx, start);
        let Self { audio, layout, in_bufs, out_bufs, in_ports, out_ports, events_in, steady_time, .. } = self;
        let status = {
            let input_audio = in_ports.with_input_buffers(PortChunks::new(in_bufs, &layout.inputs).map(|chunk| AudioPortBuffer {
                latency: 0,
                channels: AudioPortBufferType::f32_input_only(chunk.iter_mut().map(move |b| InputChannel::variable(&mut b[..frames]))),
            }));
            let mut output_audio = out_ports.with_output_buffers(
                PortChunks::new(out_bufs, &layout.outputs)
                    .map(|chunk| AudioPortBuffer { latency: 0, channels: AudioPortBufferType::f32_output_only(chunk.iter_mut().map(move |b| &mut b[..frames])) }),
            );
            let in_events = events_in.as_input();
            let mut out_events = ClapProcessor::output_sink();
            audio.as_mut().expect("checked above").process(&input_audio, &mut output_audio, &in_events, &mut out_events, Some(*steady_time), Some(&transport))
        };
        self.steady_time = self.steady_time.wrapping_add(frames as u64);
        let mut bad = status.is_err();
        // main output port → chain outputs (mono out duplicated), non-finite → silence
        let main_out = self.layout.outputs.first().copied().unwrap_or(0) as usize;
        for (oi, out) in ctx.audio.outputs.iter_mut().enumerate() {
            let src = if main_out == 0 { None } else { Some(&self.out_bufs[oi.min(main_out - 1)][..frames]) };
            match src {
                Some(s) if !bad => out[start..end].copy_from_slice(s),
                _ => out[start..end].fill(0.0),
            }
        }
        if !bad && ctx.audio.outputs.iter().any(|out| out[start..end].iter().any(|v| !v.is_finite())) {
            bad = true;
            for out in ctx.audio.outputs.iter_mut() {
                out[start..end].fill(0.0);
            }
        }
        if bad {
            self.problems.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The transport at frame `start` of the block.
    fn transport_event(&self, ctx: &ProcessContext<'_>, start: usize) -> TransportEvent {
        let t = &ctx.transport.advanced(start);
        let mut flags = TransportFlags::HAS_TEMPO | TransportFlags::HAS_BEATS_TIMELINE | TransportFlags::HAS_SECONDS_TIMELINE | TransportFlags::HAS_TIME_SIGNATURE;
        if t.playing {
            flags |= TransportFlags::IS_PLAYING;
        }
        let beats_per_bar = f64::from(t.meter_numerator.max(1)) * 4.0 / f64::from(t.meter_denominator.max(1));
        let bar_number = (t.position_quarters / beats_per_bar).floor();
        TransportEvent {
            header: EventHeader::new_core(0, EventFlags::empty()),
            flags,
            song_pos_beats: BeatTime::from_float(t.position_quarters),
            song_pos_seconds: SecondsTime::from_float(t.block_start_frame.max(0) as f64 / self.sample_rate.max(1.0)),
            tempo: t.tempo_bpm,
            tempo_inc: 0.0,
            loop_start_beats: BeatTime::from_int(0),
            loop_end_beats: BeatTime::from_int(0),
            loop_start_seconds: SecondsTime::from_int(0),
            loop_end_seconds: SecondsTime::from_int(0),
            bar_start: BeatTime::from_float(bar_number * beats_per_bar),
            bar_number: bar_number.clamp(0.0, i32::MAX as f64) as i32,
            time_signature_numerator: u16::from(t.meter_numerator),
            time_signature_denominator: u16::from(t.meter_denominator),
        }
    }
}

impl Processor for ClapProcessor {
    fn type_id(&self) -> &'static str {
        self.type_id
    }
    /// CLAP notes carry the sender's note id (`note_target`); MIDI only a key.
    fn addresses_notes_by_id(&self) -> bool {
        self.layout.accepts_clap_notes
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn carries_live_state(&self) -> bool {
        true
    }
    fn migrate_from(&mut self, old: &mut dyn Processor) {
        if let Some(prev) = old.as_any_mut().downcast_mut::<ClapProcessor>()
            && self.audio.is_none()
            && prev.sample_rate == self.sample_rate
            && prev.max_frames == self.max_frames
        {
            self.audio = prev.audio.take();
            self.steady_time = prev.steady_time;
            self.latency = prev.latency;
            // (the plugin goes on with the notes it holds: their ids with it; both preallocated
            // to the same capacity, no allocation)
            std::mem::swap(&mut self.pitch_ids, &mut prev.pitch_ids);
            // the parameter writes queued for its next block, and the values the host reads back
            // with them, go on with the plugin (review 6385706150: they stayed in the retired
            // plan, and a write made while it was bypassed never reached the plugin; one slot a
            // parameter and one value a parameter on both sides, swapped: no allocation)
            std::mem::swap(&mut self.pending, &mut prev.pending);
            std::mem::swap(&mut self.values, &mut prev.values);
        }
    }
    fn descriptors(&self) -> &'static [ParamDescriptor] {
        self.descriptors
    }
    fn prepare(&mut self, spec: &PrepareSpec) -> Result<(), PrepareError> {
        if spec.sample_rate != self.sample_rate {
            return Err(PrepareError::UnsupportedSampleRate);
        }
        if spec.max_frames > self.max_frames {
            return Err(PrepareError::BlockTooLarge { max: self.max_frames });
        }
        Ok(())
    }
    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let frames = ctx.audio.frames.min(self.max_frames);
        if self.audio.is_none() {
            // carrying shell before migration, or audio half lost: pass through
            ctx.audio.copy_input_to_output();
            return;
        }
        let (mut start, mut from, mut last) = (0, 0, None);
        while let Some((at, next)) = crate::hosted::next_panic(ctx.events, from, last, frames) {
            // a panic stops everything the plugin plays, what its own latch or sequencer holds
            // included, which note-offs do not end: CLAP's reset (audio thread) kills every
            // voice and keeps the parameters. At each panic's own frame, so what comes between
            // two panics plays, and stops at the second. Whatever its note ports: an instrument
            // with none can still play by itself (review 6365889652). Panics reach rack
            // instruments only, so an effect's tail is never cut
            if at > start {
                self.process_span(ctx, start, at);
            }
            self.reset_plugin();
            (start, from, last) = (at, next, Some(at));
        }
        self.process_span(ctx, start, frames);
    }
    fn reset(&mut self) {
        self.reset_plugin();
        self.pending.clear();
    }
    fn silence(&mut self) {
        // (CLAP's reset keeps the parameters; the queued writes are the next block's)
        self.reset_plugin();
    }
    fn holds_sound(&mut self) -> bool {
        // (`tail()` says unknown for every plugin; this is what the plugin itself says)
        match (self.tail, self.audio.as_mut()) {
            (Some(tail), Some(audio)) => tail.get(&audio.plugin_handle()).is_infinite(),
            _ => false,
        }
    }
    fn latency_frames(&self) -> u32 {
        self.latency
    }
    fn tail(&self) -> Tail {
        Tail::Unknown
    }
    fn param(&self, id: ParamId) -> Option<f32> {
        self.descriptors.iter().position(|d| d.id == id).map(|i| self.values[i])
    }
    fn set_param(&mut self, id: ParamId, normalized: f32) -> bool {
        let Some(i) = self.descriptors.iter().position(|d| d.id == id) else { return false };
        self.values[i] = normalized.clamp(0.0, 1.0);
        // always admitted: one slot a parameter, the latest value (review 6385555528)
        self.pending.set(i, self.values[i]);
        true
    }
    fn save_state(&self) -> Vec<u8> {
        Vec::new()
    }
    fn load_state(&mut self, _bytes: &[u8]) -> Result<(), String> {
        Err("the realtime half of a plugin has no state; use the main-thread instance".into())
    }
}

impl Drop for ClapProcessor {
    fn drop(&mut self) {
        // Plans are dropped off the RT thread (`Engine::collect_retired`); hand the audio
        // half back so the main thread can stop and deactivate it.
        if let Some(a) = self.audio.take() {
            let _ = self.return_tx.send(Returned(a));
        }
    }
}

/// Splits the flat per-channel scratch list into one mutable sub-slice per port, without
/// allocating (the plan's buffers are fixed for its lifetime).
struct PortChunks<'a> {
    rest: &'a mut [Vec<f32>],
    sizes: std::slice::Iter<'a, u32>,
}

impl<'a> PortChunks<'a> {
    fn new(bufs: &'a mut [Vec<f32>], sizes: &'a [u32]) -> Self {
        Self { rest: bufs, sizes: sizes.iter() }
    }
}

impl<'a> Iterator for PortChunks<'a> {
    type Item = &'a mut [Vec<f32>];
    fn next(&mut self) -> Option<Self::Item> {
        let n = (*self.sizes.next()? as usize).min(self.rest.len());
        let rest = std::mem::take(&mut self.rest);
        let (head, tail) = rest.split_at_mut(n);
        self.rest = tail;
        Some(head)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.sizes.size_hint()
    }
}

impl ExactSizeIterator for PortChunks<'_> {}
