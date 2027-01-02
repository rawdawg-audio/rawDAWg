//! Third-party plugin wiring for the app (PLUGIN_API.md §3): catalog location and
//! persistence, background scans through the isolated scanner, crash marker, live
//! CLAP instances as main-thread mirrors, and the engine's externals provider.

use rawdawg_audio_engine::externals::{ExternalPlugins, PluginRole, PreparedExternals};
use rawdawg_dsp::processor::{PrepareSpec, Processor};
use rawdawg_plugin_host::clap::{ClapInstance, ModuleCache};
use rawdawg_plugin_host::hosted_mut;
use rawdawg_plugin_host::marker::Marker;
use rawdawg_plugin_host::scan::{ScanOptions, ScanReport};
use rawdawg_plugin_host::vst3::{Vst3Instance, Vst3ModuleCache};
use rawdawg_plugin_host::{Catalog, Format};
use rawdawg_project::{Instance, PluginFormat};
use rawdawg_types::InstanceId;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};

/// Per-user catalog file (preferences directory), or the override given on the CLI.
pub fn catalog_path(override_path: Option<PathBuf>) -> Option<PathBuf> {
    override_path.or_else(|| directories::ProjectDirs::from("", "", rawdawg_types::PACKAGE_NAME).map(|d| d.config_dir().join("plugins.json")))
}

/// Crash marker next to the catalog.
pub fn marker_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", rawdawg_types::PACKAGE_NAME).map(|d| d.config_dir().join("plugins-live.json"))
}

/// Scanner children run this very executable with `--scan-plugin`.
pub fn scan_options(timeout_secs: u64) -> anyhow::Result<ScanOptions> {
    let exe = std::env::current_exe()?;
    Ok(ScanOptions::new(exe, timeout_secs))
}

pub enum ScanMsg {
    Progress { path: PathBuf, index: usize, total: usize },
    Done { catalog: Catalog, report: ScanReport },
}

pub struct ScanJob {
    rx: Receiver<ScanMsg>,
    pub current: String,
}

/// The app's plugin host: catalog, loaded modules, scan state and crash marker.
pub struct PluginHost {
    pub catalog: Catalog,
    pub catalog_path: Option<PathBuf>,
    pub modules: ModuleCache,
    pub vst3_modules: Vst3ModuleCache,
    pub safe_mode: bool,
    /// Persist the catalog and marker (false for headless tests).
    pub persist: bool,
    pub scan: Option<ScanJob>,
    pub last_report: Option<ScanReport>,
    pub last_error: Option<String>,
    /// Plugins that were live when the previous session ended without a clean shutdown.
    pub previous_crash: Option<Vec<String>>,
    marker_written: bool,
}

impl PluginHost {
    pub fn load(safe_mode: bool, persist: bool, catalog_override: Option<PathBuf>) -> Self {
        let catalog_path = if persist || catalog_override.is_some() { catalog_path(catalog_override) } else { None };
        let catalog = catalog_path.as_deref().map(Catalog::load).unwrap_or_default();
        let previous_crash = if persist { marker_path().and_then(|p| Marker::read(&p)).map(|m| m.plugins) } else { None };
        Self {
            catalog,
            catalog_path,
            modules: ModuleCache::default(),
            vst3_modules: Vst3ModuleCache::default(),
            safe_mode,
            persist,
            scan: None,
            last_report: None,
            last_error: None,
            previous_crash,
            marker_written: false,
        }
    }

    /// The host of a command-line render: the user's catalog (or the one named), read and never
    /// written, and no crash marker.
    pub fn for_render(safe_mode: bool, catalog_override: Option<PathBuf>) -> Self {
        let catalog = catalog_path(catalog_override).as_deref().map(Catalog::load).unwrap_or_default();
        Self { catalog, ..Self::load(safe_mode, false, None) }
    }

    pub fn save(&self) {
        if let Some(p) = &self.catalog_path
            && let Err(e) = self.catalog.save(p)
        {
            log::warn!("could not save the plugin catalog: {e}");
        }
    }

    pub fn scanning(&self) -> bool {
        self.scan.is_some()
    }

    /// Start a catalog refresh on a worker thread (each module in its own child process).
    pub fn start_scan(&mut self) {
        if self.scan.is_some() {
            return;
        }
        let opts = match scan_options(self.catalog.timeout_secs) {
            Ok(o) => o,
            Err(e) => {
                self.last_error = Some(format!("cannot start the scanner: {e}"));
                return;
            }
        };
        let mut catalog = self.catalog.clone();
        let (tx, rx) = channel();
        let progress_tx = tx.clone();
        std::thread::Builder::new()
            .name("plugin-scan".into())
            .spawn(move || {
                let mut report = ScanReport::default();
                for format in [Format::Clap, Format::Vst3] {
                    let r = rawdawg_plugin_host::scan::refresh(&mut catalog, format, &opts, |p, i, n| {
                        let _ = progress_tx.send(ScanMsg::Progress { path: p.to_path_buf(), index: i, total: n });
                    });
                    report.candidates += r.candidates;
                    report.scanned += r.scanned;
                    report.quarantined += r.quarantined;
                    report.unchanged += r.unchanged;
                    report.pruned += r.pruned;
                }
                let _ = tx.send(ScanMsg::Done { catalog, report });
            })
            .ok();
        self.scan = Some(ScanJob { rx, current: "starting…".into() });
        self.last_error = None;
    }

    /// Drain scan messages; returns true when the catalog changed.
    pub fn poll(&mut self) -> bool {
        let Some(job) = self.scan.as_mut() else { return false };
        let mut changed = false;
        let mut done = false;
        while let Ok(msg) = job.rx.try_recv() {
            match msg {
                ScanMsg::Progress { path, index, total } => {
                    job.current = format!("{}/{} {}", index + 1, total, path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
                }
                ScanMsg::Done { catalog, report } => {
                    // keep user edits made meanwhile (paths, retries) by re-applying them on top
                    let user_paths = self.catalog.user_paths.clone();
                    let timeout = self.catalog.timeout_secs;
                    self.catalog = catalog;
                    self.catalog.user_paths = user_paths;
                    self.catalog.timeout_secs = timeout;
                    self.last_report = Some(report);
                    changed = true;
                    done = true;
                }
            }
        }
        if done {
            self.scan = None;
            self.save();
        }
        changed
    }

    /// Catalog entry for a project instance (format + stable id, path hint preferred).
    pub fn lookup(&self, inst: &Instance) -> Option<(&rawdawg_plugin_host::ScannedLibrary, &rawdawg_plugin_host::PluginDescription)> {
        let format = match inst.format {
            PluginFormat::Clap => Format::Clap,
            PluginFormat::Vst3 => Format::Vst3,
            PluginFormat::Native => return None,
        };
        self.catalog.find(format, inst.type_id.as_str(), inst.path_hint.as_deref().map(std::path::Path::new))
    }

    /// Why an instance cannot be hosted right now, or `None` when it can.
    pub fn unavailable_reason(&self, inst: &Instance) -> Option<String> {
        if self.safe_mode {
            return Some("safe mode: third-party plugins are not loaded".into());
        }
        match inst.format {
            PluginFormat::Native => None,
            PluginFormat::Clap | PluginFormat::Vst3 => {
                // a saved state that could not be read back from plugin-state/ keeps the instance
                // a stand-in: hosting it with defaults would overwrite the saved state on the next edit
                if let Some(file) = rawdawg_project::plugin_state::unresolved_reference(&inst.state) {
                    return Some(format!("its saved state file {file} is missing or damaged; the stand-in keeps the reference until the file is back"));
                }
                if self.lookup(inst).is_some() {
                    None
                } else if let Some(q) = inst.path_hint.as_deref().and_then(|p| self.catalog.quarantined(std::path::Path::new(p))) {
                    Some(format!("quarantined: {}", q.reason.summary()))
                } else {
                    Some("not in the plugin catalog (scan your plugin folders in Settings › Plugins)".into())
                }
            }
        }
    }

    /// A new main-thread instance of the plugin of a project instance, as the plugin starts out.
    fn new_instance(&mut self, inst: &Instance) -> Result<Box<dyn Processor>, String> {
        if let Some(reason) = self.unavailable_reason(inst) {
            return Err(reason);
        }
        let (path, desc) = self.lookup(inst).map(|(l, d)| (l.path.clone(), d.clone())).ok_or_else(|| "not in the plugin catalog".to_owned())?;
        // SAFETY: the module passed the isolated scan and the user placed it in the project.
        Ok(match desc.format {
            Format::Clap => Box::new(ClapInstance::new(unsafe { self.modules.load(&path) }?, &desc)?),
            Format::Vst3 => Box::new(Vst3Instance::new(unsafe { self.vst3_modules.load(&path) }?, &desc)?),
        })
    }

    /// Create the main-thread instance for a project instance and load its saved state.
    pub fn create_instance(&mut self, inst: &Instance) -> Result<Box<dyn Processor>, String> {
        let mut live = self.new_instance(inst)?;
        if !inst.state.is_null() {
            let bytes = serde_json::to_vec(&inst.state).map_err(|e| e.to_string())?;
            // PLUGIN_API.md §3: a state that fails to restore keeps its bytes and shows a
            // placeholder, instead of a live plugin with defaults that a later edit would save
            live.load_state(&bytes).map_err(|e| format!("its saved state could not be restored ({e}); the stand-in keeps the state"))?;
        }
        Ok(live)
    }

    /// A second instance of the plugin of `inst`, for an export to play (ADR 0025): in offline
    /// mode, with the state the `live` instance holds now (the state the project stores where
    /// there is none), activated for `spec`. Gives the instance, which stays on this thread, and
    /// its audio half, which the export's render plays; or why the export has to do without.
    fn export_copy(&mut self, inst: &Instance, live: Option<&dyn Processor>, spec: &PrepareSpec) -> Result<ExportCopy, String> {
        let live = live.filter(|m| rawdawg_plugin_host::is_hosted(*m));
        let mut copy =
            self.new_instance(inst).map_err(|e| if self.unavailable_reason(inst).is_some() { e } else { format!("a second copy of it could not be made for the export ({e})") })?;
        fn hosted(copy: &mut Box<dyn Processor>) -> Result<&mut dyn rawdawg_plugin_host::HostedInstance, String> {
            hosted_mut(copy.as_mut()).ok_or_else(|| "not a hosted plugin".to_owned())
        }
        // before its state: a plugin that waits for its samples in offline mode does so from here
        hosted(&mut copy)?.set_offline()?;
        let refused = |e: String| format!("its copy for the export did not take the plugin's state ({e})");
        match (live.map(|m| m.save_state()).filter(|state| !state.is_empty()), live) {
            // what is heard, also what has not reached the project yet
            (Some(state), _) => copy.load_state(&state).map_err(refused)?,
            // a plugin that gives no state: what its parameters are set to
            (None, Some(live)) => {
                for d in live.descriptors() {
                    if let Some(v) = live.param(d.id) {
                        copy.set_param(d.id, v);
                    }
                }
            }
            (None, None) if !inst.state.is_null() => copy.load_state(&serde_json::to_vec(&inst.state).map_err(|e| e.to_string())?).map_err(refused)?,
            (None, None) => {}
        }
        let half = hosted(&mut copy)?.activate_for_rt(spec).map_err(|e| format!("its copy for the export could not be started ({e})"))?;
        Ok(ExportCopy { instance: copy, audio: half })
    }

    /// Write/refresh the crash marker with the live plugin ids (clean exit clears it).
    pub fn mark_live(&mut self, live: Vec<String>) {
        if !self.persist {
            return;
        }
        let Some(p) = marker_path() else { return };
        if live.is_empty() {
            if self.marker_written {
                Marker::clear(&p);
                self.marker_written = false;
            }
            return;
        }
        let marker = Marker { plugins: live, written_at_unix: rawdawg_plugin_host::catalog::now_unix() };
        if marker.write(&p).is_ok() {
            self.marker_written = true;
        }
    }

    /// Clean shutdown: no crash to report next time.
    pub fn clear_marker(&mut self) {
        if self.persist
            && let Some(p) = marker_path()
        {
            Marker::clear(&p);
            self.marker_written = false;
        }
    }

    pub fn acknowledge_previous_crash(&mut self) {
        self.previous_crash = None;
        self.clear_marker();
    }
}

/// Make sure `mirrors` holds the live main-thread instance for an external `inst`.
pub fn ensure_external_mirror(host: &mut PluginHost, mirrors: &mut HashMap<InstanceId, Box<dyn Processor>>, inst: &Instance) -> Result<(), String> {
    if mirrors.get(&inst.id).is_some_and(|p| rawdawg_plugin_host::is_hosted(p.as_ref())) {
        return Ok(());
    }
    let live = host.create_instance(inst)?;
    mirrors.insert(inst.id, live);
    Ok(())
}

/// Engine provider backed by the app's host and mirror map (borrowed for one compile).
pub struct AppExternals<'a> {
    pub host: &'a mut PluginHost,
    pub mirrors: &'a mut HashMap<InstanceId, Box<dyn Processor>>,
    pub live_fingerprints: &'a HashMap<InstanceId, u64>,
    /// Hosted instances that play the state they hold now, whatever the project being compiled
    /// stores for them: while a recovery autosave is compared, the document's plugins (one live
    /// instance serves both versions; loading the autosave's state would replace the document's
    /// unsaved edits in it).
    pub keep_live: Option<&'a std::collections::HashSet<InstanceId>>,
    /// Instances that could not be hosted this time, with the reason.
    pub unavailable: Vec<String>,
    /// Plugin ids that are live after this compile.
    pub live_ids: Vec<String>,
}

impl ExternalPlugins for AppExternals<'_> {
    fn instantiate(&mut self, inst: &Instance, _role: PluginRole, spec: &PrepareSpec) -> Result<Option<Box<dyn Processor>>, String> {
        let name = if inst.display_name.is_empty() { inst.type_id.as_str().to_owned() } else { inst.display_name.clone() };
        if let Err(reason) = ensure_external_mirror(self.host, self.mirrors, inst) {
            self.unavailable.push(format!("{name}: {reason}"));
            return Ok(None);
        }
        let Some(live) = self.mirrors.get_mut(&inst.id).and_then(|p| hosted_mut(p.as_mut())) else {
            return Ok(None);
        };
        // the project's stored state changed underneath the live instance (undo, preset load)
        let fingerprint = rawdawg_audio_engine::fingerprint_state(inst.type_id.as_str(), &inst.state);
        let kept = self.keep_live.is_some_and(|k| k.contains(&inst.id));
        if !kept && !inst.state.is_null() && self.live_fingerprints.get(&inst.id) != Some(&fingerprint) && !inst.state.as_object().is_some_and(|o| o.is_empty()) {
            let bytes = serde_json::to_vec(&inst.state).unwrap_or_default();
            if let Err(e) = live.load_state(&bytes) {
                log::warn!("{name}: plugin state not applied: {e}");
            }
        }
        match live.activate_for_rt(spec) {
            Ok(p) => {
                self.live_ids.push(live.live_id());
                Ok(Some(p))
            }
            Err(e) => {
                self.unavailable.push(format!("{name}: {e}"));
                Ok(None)
            }
        }
    }
}

/// A second instance of a plugin, made for an export to play.
struct ExportCopy {
    /// Its main-thread half, which stays on the thread that made it.
    instance: Box<dyn Processor>,
    /// Its audio half, which the export's render plays.
    audio: Box<dyn Processor>,
}

/// The copies of a project's third-party plugins that one export plays (ADR 0025).
///
/// Each is a second instance of a plugin of the project, made on the main thread, as the live
/// ones are (ADR 0004). Its audio half is in the [`PreparedExternals`] the export's render is
/// given, and plays on the render's thread. Its main-thread half is here: on the thread that made
/// it, until the render has ended and that thread with it. Only then may this be finished or
/// dropped: the halves come back, and the copies are deactivated and destroyed here.
pub struct ExportPlugins {
    /// The main-thread half of each copy, with its instance and its plugin as messages name it.
    copies: Vec<(InstanceId, String, Box<dyn Processor>)>,
}

impl ExportPlugins {
    /// A copy of every third-party plugin of `project`, for a render with `spec`
    /// (`OfflineOptions::prepare_spec`). `live` are the instances that play now (the app's
    /// mirrors; none on the command line): a copy starts with what its live instance holds. A
    /// plugin that gets no copy is left out of the render, with the reason.
    pub fn prepare(host: &mut PluginHost, live: &HashMap<InstanceId, Box<dyn Processor>>, project: &rawdawg_project::Project, spec: &PrepareSpec) -> (Self, PreparedExternals) {
        let mut copies = Vec::new();
        let mut prepared = PreparedExternals::default();
        let instruments = project.channels.iter().map(|c| (&c.instrument, c.name.clone()));
        let inserts = project.mixer.channels.iter().flat_map(|m| m.inserts.iter().map(|i| (i, format!("{} / {}", m.name, i.display_name))));
        for (inst, owner) in instruments.chain(inserts).filter(|(i, _)| i.format != PluginFormat::Native) {
            match host.export_copy(inst, live.get(&inst.id).map(|m| m.as_ref()), spec) {
                Ok(copy) => {
                    copies.push((inst.id, rawdawg_audio_engine::plan::plugin_label(inst, &owner), copy.instance));
                    prepared.insert(inst.id, copy.audio);
                }
                Err(reason) => prepared.leave_out(inst.id, reason),
            }
        }
        (Self { copies }, prepared)
    }

    pub fn is_empty(&self) -> bool {
        self.copies.is_empty()
    }

    /// Tests: the main-thread half of each copy.
    #[cfg(test)]
    pub(crate) fn copies_for_tests(&mut self) -> impl Iterator<Item = &mut Box<dyn Processor>> {
        self.copies.iter_mut().map(|(_, _, copy)| copy)
    }

    /// The render has ended, and its thread: the copies take their audio halves back and go.
    /// Gives a line for each plugin among `played` (`RenderStats::plugins_played`: those the
    /// chosen range plays) whose adapter counted problems: a block the plugin failed or filled
    /// with invalid samples is muted, a note or a setting it could not take is dropped, so the
    /// file lacks them. What a plugin that the range does not play did is not missing from it.
    pub fn finish(mut self, played: &[InstanceId]) -> Vec<String> {
        let mut lines = Vec::new();
        for (id, name, copy) in &mut self.copies {
            let problems = hosted_mut(copy.as_mut()).map_or(0, |h| h.problem_count());
            if problems > 0 && played.contains(id) {
                let s = if problems == 1 { "" } else { "s" };
                lines.push(format!("plugin {name} had {problems} problem{s} while rendering: a block it failed is silent, a note or a setting it could not take is missing"));
            }
        }
        lines
    }
}

/// Tests: the copies that were leaked because their audio half was still out.
#[cfg(test)]
pub(crate) static LEAKED_COPIES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Drop for ExportPlugins {
    fn drop(&mut self) {
        for (_, name, mut copy) in self.copies.drain(..) {
            let still_out = hosted_mut(copy.as_mut()).is_some_and(|h| {
                h.collect_returns();
                h.is_active()
            });
            if still_out {
                // never destroyed under a render that may still call it (ADR 0025, invariant 2)
                log::warn!("{name}: the export's copy did not get its audio half back; leaking it");
                #[cfg(test)]
                LEAKED_COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                std::mem::forget(copy);
            }
        }
    }
}

#[derive(serde::Serialize)]
struct CliReport<'a> {
    catalog: &'a std::path::Path,
    candidates: usize,
    scanned: usize,
    quarantined: usize,
    unchanged: usize,
    pruned: usize,
    plugins: Vec<CliPlugin>,
    quarantine: Vec<CliQuarantine>,
}

#[derive(serde::Serialize)]
struct CliPlugin {
    format: Format,
    id: String,
    name: String,
    vendor: String,
    version: String,
    path: PathBuf,
    instrument: bool,
    effect: bool,
    gui: bool,
}

#[derive(serde::Serialize)]
struct CliQuarantine {
    path: PathBuf,
    reason: String,
}

/// `rawdawg --scan-plugins [--catalog FILE]`: refresh the CLAP catalog and print a JSON report.
pub fn scan_cli(catalog_override: Option<PathBuf>) -> anyhow::Result<i32> {
    let path = catalog_path(catalog_override).ok_or_else(|| anyhow::anyhow!("no configuration directory available"))?;
    let mut catalog = Catalog::load(&path);
    let opts = scan_options(catalog.timeout_secs)?;
    let mut report = ScanReport::default();
    for format in [Format::Clap, Format::Vst3] {
        let r = rawdawg_plugin_host::scan::refresh(&mut catalog, format, &opts, |p, i, n| eprintln!("scanning {} {}/{}: {}", format.label(), i + 1, n, p.display()));
        report.candidates += r.candidates;
        report.scanned += r.scanned;
        report.quarantined += r.quarantined;
        report.unchanged += r.unchanged;
        report.pruned += r.pruned;
    }
    catalog.save(&path).map_err(|e| anyhow::anyhow!("saving catalog {}: {e}", path.display()))?;
    let out = CliReport {
        catalog: &path,
        candidates: report.candidates,
        scanned: report.scanned,
        quarantined: report.quarantined,
        unchanged: report.unchanged,
        pruned: report.pruned,
        plugins: catalog
            .plugins()
            .map(|(l, p)| CliPlugin {
                format: p.format,
                id: p.plugin_id.clone(),
                name: p.name.clone(),
                vendor: p.vendor.clone(),
                version: p.version.clone(),
                path: l.path.clone(),
                instrument: p.is_instrument,
                effect: p.is_effect,
                gui: p.has_gui,
            })
            .collect(),
        quarantine: catalog.quarantine.iter().map(|q| CliQuarantine { path: q.path.clone(), reason: q.reason.summary() }).collect(),
    };
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(0)
}

/// Pause after the last edit in a plugin's own editor before its state is committed to the
/// project (one undo step per burst of edits).
pub const EDITOR_COMMIT_AFTER: std::time::Duration = std::time::Duration::from_millis(400);

impl crate::ui::App {
    /// Service open plugin editors (timers, input, resize, close) and commit the state of
    /// plugins whose editor changed parameters, once the editing pauses.
    pub(crate) fn poll_plugin_editors(&mut self, ctx: &egui::Context) {
        let open: Vec<InstanceId> = self.other_mirrors.iter_mut().filter_map(|(id, m)| hosted_mut(m.as_mut()).filter(|h| h.editor_is_open()).map(|_| *id)).collect();
        let now = std::time::Instant::now();
        for id in &open {
            let Some(h) = self.other_mirrors.get_mut(id).and_then(|m| hosted_mut(m.as_mut())) else { continue };
            let idle = h.editor_idle();
            // VST3 editors edit through the host: their values reach the running processor here
            for (param, value) in idle.forward {
                self.send(rawdawg_audio_engine::commands::EngineCommand::Param { instance: *id, id: param, value });
            }
            if idle.edited {
                self.plugin_editor_edits.insert(*id, now);
            }
            if !idle.open {
                // closed: commit right away
                self.plugin_editor_edits.entry(*id).and_modify(|t| *t = now - EDITOR_COMMIT_AFTER);
            }
        }
        if !open.is_empty() {
            // plugin timers run from this loop
            ctx.request_repaint_after(std::time::Duration::from_millis(15));
        }
        // (while a Save As holds the project, `commit_plugin_state` puts each one back in the
        // queue: plugin windows are outside the modal main window)
        let due: Vec<InstanceId> = self.plugin_editor_edits.iter().filter(|(_, t)| now.duration_since(**t) >= EDITOR_COMMIT_AFTER).map(|(id, _)| *id).collect();
        for id in due {
            self.plugin_editor_edits.remove(&id);
            self.commit_plugin_state(id, "plugin window edit");
        }
    }

    /// Store a hosted plugin's current state in the project as one undo step.
    pub(crate) fn commit_plugin_state(&mut self, id: InstanceId, what: &str) {
        // held (a Save As writes the project) or another edit's drag holds the history: the edit
        // goes back in the queue, not lost
        if self.history.is_held() || self.history.gesture_active() {
            self.plugin_editor_edits.insert(id, std::time::Instant::now() - EDITOR_COMMIT_AFTER);
            return;
        }
        let (Some(m), Some(inst)) = (self.other_mirrors.get(&id), self.project.instance(id)) else { return };
        let state: serde_json::Value = serde_json::from_slice(&m.save_state()).unwrap_or(serde_json::Value::Null);
        if state.is_null() || state == inst.state {
            return;
        }
        let type_id = inst.type_id.as_str().to_owned();
        self.mark_live_state(id, &type_id, &state);
        match self.history.apply(&mut self.project, rawdawg_project::Command::SetInstanceState { instance_id: id, state_version: 1, state }) {
            Ok(()) => self.status_line = format!("Recorded {what} ({})", inst_name(&self.project, id)),
            Err(e) => self.status_line = format!("Edit rejected: {e}"),
        }
    }
}

fn inst_name(p: &rawdawg_project::Project, id: InstanceId) -> String {
    p.instance(id).map(|i| if i.display_name.is_empty() { i.type_id.as_str().to_owned() } else { i.display_name.clone() }).unwrap_or_default()
}

/// "Open plugin window" for a hosted plugin with an editor (shown in its panel header).
pub(crate) fn plugin_window_button(app: &mut crate::ui::App, ui: &mut egui::Ui, id: InstanceId, title: &str) {
    let Some(h) = app.other_mirrors.get_mut(&id).and_then(|m| hosted_mut(m.as_mut())) else { return };
    if !h.has_editor() {
        ui.label(egui::RichText::new("no plugin window on this system: the controls below edit it").small().color(crate::theme::TEXT_SECONDARY));
        return;
    }
    if h.editor_is_open() {
        if ui.button("Close plugin window").clicked() {
            h.close_editor();
            app.commit_plugin_state(id, "plugin window edit");
        }
    } else if ui.button("Open plugin window").on_hover_text("The plugin's own editor, in its own window").clicked()
        && let Err(e) = h.open_editor(title)
    {
        app.status_line = format!("Cannot open the plugin window: {e}");
    }
}
