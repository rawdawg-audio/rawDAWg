//! Export dialog (IO-06): scope, range, format, rate, tail, stems and path. The render runs
//! on a worker thread with the same offline engine as playback; progress and cancel are
//! shared through atomics, the result (clipped samples, path) is shown when done. No
//! normalization, no hidden processing.
//!
//! Third-party plugins play in it through copies made here, on the main thread, when the
//! export starts (ADR 0025): the worker gets their audio halves, the job keeps the rest until
//! the worker has ended. What the file will lack is asked about before anything is rendered.

use super::{App, TransportMode};
use crate::plugins::ExportPlugins;
use crate::theme;
use rawdawg_audio_engine::offline::{Export, ExportFormat, ExportStep, OfflineOptions, RenderStats, StemFile, is_stem_file};
use rawdawg_project::{LoopRange, Project};
use rawdawg_types::units::Tick;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExportRange {
    Whole,
    LoopRange,
}

pub(crate) struct ExportState {
    pub open: bool,
    pub song: bool,
    pub range: ExportRange,
    pub format: ExportFormat,
    pub sample_rate: Option<u32>,
    pub tail_seconds: f64,
    pub stems: bool,
    pub unprotected: bool,
    /// What the user typed; the extension follows the format when writing (see [`audio_path`]).
    pub path: String,
    /// Whose path it is: the project (by id), its folder and its name when it was set. Another
    /// project gets its own default path; a Save As or a rename of the same one keeps a path the
    /// user typed (and renews the proposed one).
    path_for: Option<(rawdawg_types::ProjectId, Option<PathBuf>, String)>,
    /// The user typed the path.
    path_custom: bool,
    /// An export waiting for "Replace" because its files exist.
    confirm: Option<(Pending, Vec<PathBuf>)>,
    job: Option<Job>,
    pub last_result: Option<String>,
    /// What the exported file lacks (shown under the result).
    pub warnings: Vec<String>,
    /// Files of the earlier export that could not be removed (shown under the result).
    pub still_there: Vec<PathBuf>,
}

/// What waits for the overwrite confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Audio,
    Midi,
}

impl ExportState {
    /// Tests: mark the path as typed by the user.
    #[cfg(test)]
    pub(crate) fn path_custom_for_tests(&mut self) {
        self.path_custom = true;
    }

    /// Tests: an export that is where `progress` says.
    #[cfg(test)]
    pub(crate) fn run_for_tests(&mut self, progress: Arc<Progress>) {
        self.job = Some(Job { progress, result: Arc::new(Mutex::new(None)), path: PathBuf::new(), handle: None, plugins: None });
    }

    /// Tests: the running export's progress, which its worker shares.
    #[cfg(test)]
    pub(crate) fn progress_for_tests(&self) -> Option<Arc<Progress>> {
        self.job.as_ref().map(|j| j.progress.clone())
    }

    pub fn running(&self) -> bool {
        self.job.is_some()
    }
}

impl Default for ExportState {
    fn default() -> Self {
        Self {
            open: false,
            song: true,
            range: ExportRange::Whole,
            format: ExportFormat::Wav(rawdawg_audio_engine::offline::WavFormat::Pcm24),
            sample_rate: None,
            tail_seconds: 1.0,
            stems: false,
            unprotected: false,
            path: String::new(),
            path_for: None,
            path_custom: false,
            confirm: None,
            job: None,
            last_result: None,
            warnings: Vec::new(),
            still_there: Vec::new(),
        }
    }
}

type JobResult = Result<(RenderStats, Vec<StemFile>), String>;

/// How far a running export is, shared with its worker.
#[derive(Default)]
pub(crate) struct Progress {
    done: AtomicUsize,
    total: AtomicUsize,
    state: AtomicU8,
    /// What the worker asks before it renders, and the answer.
    question: Mutex<Question>,
    answered: Condvar,
}

/// The worker's question: the file will lack these; go on without them?
#[derive(Default)]
struct Question {
    /// What the file will lack, a line each, while the answer is awaited.
    lines: Option<Vec<String>>,
    /// The answer: go on without them.
    go_on: bool,
}

/// Rendering; Cancel is taken.
const RENDERING: u8 = 0;
/// Writing the new files beside the earlier ones; Cancel is taken.
const WRITING: u8 = 1;
/// Cancelled: the worker stops at its next step, before anything is replaced.
const CANCELLED: u8 = 2;
/// The new files are taking their places: too late to cancel.
const PUBLISHING: u8 = 3;

impl Progress {
    /// Tests: the frames rendered so far.
    #[cfg(test)]
    pub(crate) fn rendered_for_tests(&self) -> usize {
        self.done.load(Ordering::Relaxed)
    }

    /// The worker's side: whether to go on. The change to `PUBLISHING` and a Cancel exclude each
    /// other, so an export that was cancelled never replaces anything.
    pub(crate) fn on_step(&self, step: ExportStep) -> bool {
        let state = match step {
            ExportStep::Rendering(done, total) => {
                self.done.store(done, Ordering::Relaxed);
                self.total.store(total, Ordering::Relaxed);
                RENDERING
            }
            ExportStep::Writing(done, total) => {
                self.done.store(done, Ordering::Relaxed);
                self.total.store(total, Ordering::Relaxed);
                WRITING
            }
            ExportStep::Publishing => PUBLISHING,
        };
        self.go_to(state)
    }

    /// Whether the export stops here (`false`: it is putting its files in place).
    pub(crate) fn cancel(&self) -> bool {
        let stops = self.go_to(CANCELLED);
        // (a worker that waits for an answer has it)
        self.answered.notify_all();
        stops
    }

    /// The worker's side, before it renders anything: the file will lack `lines`. Waits for the
    /// answer and gives it: whether to go on without them. A Cancel meanwhile is a no.
    pub(crate) fn ask(&self, lines: &[String]) -> bool {
        let cancelled = || self.state.load(Ordering::Acquire) == CANCELLED;
        let Ok(mut question) = self.question.lock() else { return false };
        *question = Question { lines: Some(lines.to_vec()), go_on: false };
        while question.lines.is_some() && !cancelled() {
            question = match self.answered.wait_timeout(question, std::time::Duration::from_millis(50)) {
                Ok((question, _)) => question,
                Err(_) => return false,
            };
        }
        question.lines = None;
        // (a Cancel left it unanswered)
        question.go_on
    }

    /// Tests: run `f` while the worker cannot get on with its question (it waits here).
    #[cfg(test)]
    pub(crate) fn hold_the_question_for_tests(&self, f: impl FnOnce()) {
        let _held = self.question.lock().unwrap();
        f();
    }

    /// What the export waits to be answered: what its file will lack.
    pub(crate) fn asked(&self) -> Option<Vec<String>> {
        // (a Cancel is its answer, also before the worker has taken it)
        let cancelled = self.state.load(Ordering::Acquire) == CANCELLED;
        self.question.lock().ok().filter(|_| !cancelled).and_then(|q| q.lines.clone())
    }

    /// The answer to what is asked: go on without them.
    pub(crate) fn go_on(&self) {
        if let Ok(mut question) = self.question.lock()
            && question.lines.take().is_some()
        {
            question.go_on = true;
        }
        self.answered.notify_all();
    }

    /// Nothing follows a cancelled export or one that publishes.
    fn go_to(&self, state: u8) -> bool {
        self.state.try_update(Ordering::AcqRel, Ordering::Acquire, |now| (now < CANCELLED).then_some(state)).is_ok()
    }

    /// What the dialog shows: the bar's fraction and text, and whether Cancel is offered.
    fn shown(&self) -> (f32, String, bool) {
        let (d, t) = (self.done.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed).max(1));
        let part = d as f32 / t as f32;
        match self.state.load(Ordering::Acquire) {
            RENDERING => (part, format!("{:.0} %", part * 100.0), true),
            WRITING => (part, format!("Writing file {} of {t}…", (d + 1).min(t)), true),
            CANCELLED => (part, "Cancelling…".into(), false),
            _ => (1.0, "Putting the files in place…".into(), false),
        }
    }
}

/// One running export.
struct Job {
    progress: Arc<Progress>,
    result: Arc<Mutex<Option<JobResult>>>,
    path: PathBuf,
    handle: Option<std::thread::JoinHandle<()>>,
    /// The copies of the project's third-party plugins the worker renders with: their
    /// main-thread halves, which outlive the worker (ADR 0025).
    plugins: Option<ExportPlugins>,
}

impl Drop for Job {
    fn drop(&mut self) {
        // An export that still runs when its job goes (rawDAWg closes) ends first: the copies of
        // its plugins are destroyed only once its thread has let go of them (ADR 0025, invariant
        // 2). One without plugins is left to end with the program, as before.
        if self.plugins.as_ref().is_some_and(|p| !p.is_empty())
            && let Some(worker) = self.handle.take()
        {
            self.progress.cancel();
            let _ = worker.join();
        }
    }
}

/// The part of the song an audio or MIDI export covers: the loop when it is chosen (and set), else
/// all of it (`None`). The loop is in the song's time, so a pattern is always exported whole
/// (issue #103).
fn loop_range(app: &App, st: &ExportState) -> Option<LoopRange> {
    app.project.r#loop.filter(|_| st.song && st.range == ExportRange::LoopRange)
}

pub(crate) fn options_for(app: &App, st: &ExportState) -> OfflineOptions {
    let range = loop_range(app, st);
    let (start_tick, end_tick) = (range.map_or(Tick::ZERO, |l| l.start_tick), range.map(|l| l.end_tick));
    OfflineOptions {
        mode: if st.song { TransportMode::Song } else { TransportMode::Pattern },
        start_tick,
        end_tick,
        tail_seconds: st.tail_seconds.max(0.0),
        block_frames: 256,
        sample_rate: st.sample_rate.and_then(rawdawg_types::SampleRate::supported),
        unprotected: st.unprotected,
        metronome: false,
        project_dir: app.project_path.clone(),
    }
}

/// A name that is a valid file name on Windows and Ubuntu (no `<>:"/\|?*`, control characters
/// or trailing dots and spaces), and no device's on Windows, whatever extension follows it
/// (`NUL` → `NUL_`, `aux.mix` → `aux_.mix`).
pub(crate) fn safe_file_name(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_control() || super::file_browser::FORBIDDEN_IN_NAMES.contains(c) { '_' } else { c }).collect();
    let mut s = s.trim_end_matches(['.', ' ']).trim().to_owned();
    if super::file_browser::names_a_device(&s) {
        let base = s.split('.').next().unwrap_or(&s).trim_end().len();
        s.insert(base, '_');
    }
    if s.is_empty() { "export".to_owned() } else { s }
}

/// Sanitize only the final component of an export path, preserving its parent directory.
fn sanitize_target_stem(mut stem: PathBuf) -> PathBuf {
    if let Some(name) = stem.file_name().map(|name| name.to_string_lossy().into_owned()) {
        stem.set_file_name(safe_file_name(&name));
    }
    stem
}

/// The typed text as a path. On Windows (`windows`) a path is on another drive only when a slash
/// follows the drive (`D:\Mixes\take`). `D:take` would mean the folder that drive was last used in,
/// which nobody sees here, and joined to the project folder it replaces it: its colon is one of the
/// characters a name cannot have, like any other.
fn typed_path(typed: &str, windows: bool) -> PathBuf {
    let after_drive = typed.strip_prefix(|c: char| c.is_ascii_alphabetic()).and_then(|rest| rest.strip_prefix(':'));
    match after_drive {
        Some(rest) if windows && !rest.starts_with(['/', '\\']) => PathBuf::from(format!("{}_{rest}", &typed[..1])),
        _ => PathBuf::from(typed),
    }
}

/// What the typed path means, without a known export extension (`mix.wav` → `mix`): a
/// relative path lies in the project folder (else the folder rawDAWg started in), a folder
/// gets the project's name inside it. The file's name is made a valid one, its folder is taken as
/// typed.
fn target_stem(app: &App) -> Option<PathBuf> {
    let typed = app.export.path.trim();
    if typed.is_empty() {
        return None;
    }
    let mut p = typed_path(typed, cfg!(windows));
    if p.is_relative() {
        let base = app.project_path.clone().or_else(|| std::env::current_dir().ok())?;
        p = base.join(p);
    }
    if typed.ends_with('/') || typed.ends_with('\\') || p.is_dir() {
        p = p.join(safe_file_name(&app.project.name));
    }
    let known = p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).is_some_and(|e| matches!(e.as_str(), "wav" | "flac" | "mid" | "midi"));
    let stem = if known { p.with_extension("") } else { p };
    Some(sanitize_target_stem(stem))
}

/// `stem` with `.ext` added (not replacing a dot already in the name).
fn with_ext(stem: &std::path::Path, ext: &str) -> PathBuf {
    let mut s = stem.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

/// The audio file an export writes: the typed path with the format's extension.
pub(crate) fn audio_path(app: &App) -> Option<PathBuf> {
    target_stem(app).map(|s| with_ext(&s, app.export.format.extension()))
}

/// The MIDI file "Export MIDI" writes: the typed path with `.mid`.
pub(crate) fn midi_path(app: &App) -> Option<PathBuf> {
    target_stem(app).map(|s| with_ext(&s, "mid"))
}

/// The stems folder next to the audio file.
fn stems_dir(audio: &std::path::Path) -> PathBuf {
    audio
        .parent()
        .map(|d| d.join(format!("{}-stems", audio.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "export".into()))))
        .unwrap_or_else(|| PathBuf::from("stems"))
}

/// The export path proposed for the open project (empty for an unsaved one).
fn default_path(app: &App) -> String {
    app.project_path.as_ref().map(|dir| dir.join(format!("{}.{}", safe_file_name(&app.project.name), app.export.format.extension())).display().to_string()).unwrap_or_default()
}

/// The files an export would replace (that exist now).
fn existing_targets(app: &App, pending: Pending) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    match pending {
        Pending::Audio => {
            if let Some(audio) = audio_path(app) {
                if app.export.stems {
                    targets.push(stems_dir(&audio));
                }
                targets.insert(0, audio);
            }
        }
        Pending::Midi => targets.extend(midi_path(app)),
    }
    targets.retain(|p| p.exists());
    targets
}

/// The range a MIDI export covers: the loop range when chosen (and set), else everything.
fn midi_view(app: &App) -> Option<Project> {
    let view = if app.export.song { app.project.clone() } else { rawdawg_project::smf::pattern_project(&app.project, app.project.selected_pattern?)? };
    Some(match loop_range(app, &app.export) {
        Some(l) => rawdawg_project::smf::range_view(&view, l.start_tick.0, l.end_tick.0),
        None => view,
    })
}

/// Export audio, asking first when it would replace files.
pub(crate) fn request_audio(app: &mut App) {
    if audio_path(app).is_none() {
        app.export.last_result = Some("Choose an output path first".into());
        return;
    }
    let existing = existing_targets(app, Pending::Audio);
    if existing.is_empty() {
        start(app);
    } else {
        app.export.confirm = Some((Pending::Audio, existing));
    }
}

/// Export MIDI for the chosen scope, refusing an empty result and asking before replacing.
pub(crate) fn request_midi(app: &mut App) {
    let Some(path) = midi_path(app) else {
        app.export.last_result = Some("Choose an output path first".into());
        return;
    };
    let notes = midi_view(app).map_or(0, |v| rawdawg_project::smf::song_note_count(&v));
    if notes == 0 {
        let in_range = loop_range(app, &app.export).is_some();
        app.export.last_result = Some(if !app.export.song && app.project.selected_pattern.is_none() {
            "Nothing to export: select a pattern first.".into()
        } else if !app.export.song {
            "Nothing to export: the selected pattern has no notes.".into()
        } else if in_range {
            "Nothing to export: no notes start inside the loop range.".into()
        } else {
            "Nothing to export: no unmuted pattern clip on the playlist has notes. Choose Scope Pattern to export the selected pattern.".into()
        });
        return;
    }
    if path.exists() {
        app.export.confirm = Some((Pending::Midi, vec![path]));
    } else {
        write_midi(app, &path);
    }
}

/// Create the folder a file goes into (as the command-line render does).
fn ensure_parent(path: &std::path::Path) -> Result<(), String> {
    match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(dir) => std::fs::create_dir_all(dir).map_err(|e| format!("Could not create the folder {}: {e}", dir.display())),
        None => Ok(()),
    }
}

fn write_midi(app: &mut App, path: &std::path::Path) {
    if let Err(e) = ensure_parent(path) {
        app.export.last_result = Some(e);
        return;
    }
    let bytes = match midi_view(app) {
        Some(view) => rawdawg_project::smf::export_song(&view),
        None => Err(rawdawg_project::smf::SmfError::Empty),
    };
    app.export.last_result = Some(match bytes {
        Ok(bytes) => match std::fs::write(path, bytes) {
            Ok(()) => format!("Wrote {}", path.display()),
            Err(e) => format!("Could not write {}: {e}", path.display()),
        },
        Err(e) => format!("MIDI export failed: {e}"),
    });
}

/// Start the export on a worker thread (the project is snapshotted; the UI stays live).
pub(crate) fn start(app: &mut App) {
    let Some(path) = audio_path(app) else {
        app.export.last_result = Some("Choose an output path first".into());
        return;
    };
    // a folder typed with the name (mixes/final) is created, as the command-line render does
    if let Err(e) = ensure_parent(&path) {
        app.export.last_result = Some(e);
        return;
    }
    // a replaced stems folder loses the stems of the earlier export (strips may have gone or
    // been renumbered) once the new ones are written; other files in it stay
    let superseded: Vec<PathBuf> = match std::fs::read_dir(stems_dir(&path)) {
        Ok(entries) if app.export.stems => entries.flatten().map(|e| e.path()).filter(|p| is_stem_file(p)).collect(),
        _ => Vec::new(),
    };
    let project: Project = app.project.clone();
    let opts = options_for(app, &app.export);
    let format = app.export.format;
    let stems = app.export.stems;
    // a copy of each third-party plugin, holding what the one that plays holds now (ADR 0025):
    // made here, on their main thread; the worker gets the audio halves
    let (plugins, prepared) = ExportPlugins::prepare(&mut app.plugin_host, &app.other_mirrors, &project, &opts.prepare_spec(&project));
    let progress = Arc::new(Progress::default());
    let result = Arc::new(Mutex::new(None));
    let (worker, r2, p2) = (progress.clone(), result.clone(), path.clone());
    let spawned = std::thread::Builder::new().name("rawdawg-export".into()).spawn(move || {
        let mut prepared = prepared;
        let mut on_step = |step| worker.on_step(step);
        let mut incomplete = |lines: &[String]| worker.ask(lines);
        let export = Export::of(&project, &opts, &mut prepared, &mut incomplete);
        let out = if stems {
            export.with_stems(format, &p2, &stems_dir(&p2), &superseded, &mut on_step).map(|(files, stats)| (stats, files))
        } else {
            export.to_file(format, &p2, &mut on_step).map(|stats| (stats, Vec::new()))
        };
        // (every audio half is on its way back before the result is seen)
        drop(prepared);
        if let Ok(mut r) = r2.lock() {
            *r = Some(out.map_err(|e| e.to_string()));
        }
    });
    app.export.warnings.clear();
    app.export.still_there.clear();
    match spawned {
        Ok(handle) => {
            app.export.job = Some(Job { progress, result, path, handle: Some(handle), plugins: Some(plugins) });
            app.export.last_result = None;
        }
        // (the audio halves went with the closure; the copies go here)
        Err(e) => app.export.last_result = Some(format!("Export failed: its thread could not be started ({e})")),
    }
}

/// Poll the running job (called every frame).
pub(crate) fn poll(app: &mut App) {
    let Some(job) = app.export.job.as_mut() else { return };
    // a question is seen: the dialog comes back when it was closed meanwhile, or the export
    // would wait for an answer nobody is asked for
    if job.progress.asked().is_some() {
        app.export.open = true;
    }
    // (a worker that ended without a result is over too)
    let finished = job.result.lock().ok().map(|r| r.is_some()).unwrap_or(false) || job.handle.as_ref().is_some_and(|h| h.is_finished());
    if !finished {
        return;
    }
    let mut job = app.export.job.take().unwrap();
    if let Some(h) = job.handle.take() {
        let _ = h.join();
    }
    let outcome = job.result.lock().ok().and_then(|mut r| r.take());
    // the worker has ended: the copies of the plugins take their audio halves back and go, here
    // where they were made. Those that played and had problems while rendering are named
    let played = outcome.as_ref().and_then(|o| o.as_ref().ok()).map(|(stats, _)| stats.plugins_played.clone()).unwrap_or_default();
    let failed = job.plugins.take().map(|plugins| plugins.finish(&played)).unwrap_or_default();
    app.export.warnings.clear();
    app.export.still_there.clear();
    app.export.last_result = Some(match outcome {
        Some(Ok((mut stats, files))) => {
            let stems = if files.is_empty() {
                String::new()
            } else {
                format!(", {} stems in {}", files.len(), files[0].path.parent().map(|p| p.display().to_string()).unwrap_or_default())
            };
            app.export.warnings = stats.warnings();
            app.export.warnings.extend(failed);
            app.export.still_there = std::mem::take(&mut stats.still_there);
            format!(
                "Exported {} frames at {} Hz to {} (peak {:.3}, clipped samples {}{}){}",
                stats.frames,
                stats.sample_rate,
                job.path.display(),
                stats.peak,
                stats.clipped_samples,
                if stats.clipped_samples > 0 { " — lower the master or use float" } else { "" },
                stems
            )
        }
        Some(Err(e)) => format!("Export failed: {e}"),
        None => "Export ended without a result".into(),
    });
}

/// What a file lacks, a line each: in a list of a bounded height, so that what comes below it (the
/// buttons that answer a question) stays in the window however many lines there are.
fn lacks_list(ui: &mut egui::Ui, salt: &str, lines: &[String]) {
    egui::ScrollArea::vertical().id_salt(salt).max_height(140.0).auto_shrink([false, true]).show(ui, |ui| {
        for line in lines {
            ui.colored_label(theme::WARNING, format!("• {line}"));
        }
    });
}

pub(crate) fn show(app: &mut App, ctx: &egui::Context) {
    let mut open = app.export.open;
    egui::Window::new("Export").id(egui::Id::unique("Export")).open(&mut open).default_size([520.0, 360.0]).resizable(true).collapsible(false).show(ctx, |ui| {
        let running = app.export.running();
        // nothing can change what an open Replace prompt is about
        let confirming = app.export.confirm.is_some();
        ui.add_enabled_ui(!running && !confirming, |ui| {
            ui.horizontal(|ui| {
                ui.label("Scope");
                ui.selectable_value(&mut app.export.song, true, "Song");
                ui.selectable_value(&mut app.export.song, false, "Pattern");
                ui.separator();
                ui.label("Range");
                // what will be exported is what shows as chosen; the choice itself is kept
                let looped = loop_range(app, &app.export).is_some();
                for (range, label, can) in [(ExportRange::Whole, "Whole", true), (ExportRange::LoopRange, "Loop range", app.project.r#loop.is_some())] {
                    let chosen = looped == (range == ExportRange::LoopRange);
                    let r = ui.add_enabled(app.export.song && can, egui::Button::selectable(chosen, label));
                    let why = if app.export.song { "No loop is set: drag on the playlist's ruler to set one" } else { "The loop belongs to the song: a pattern is exported whole" };
                    if r.on_disabled_hover_text(why).clicked() {
                        app.export.range = range;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label("Format");
                egui::ComboBox::from_id_salt("export-format").selected_text(app.export.format.label()).show_ui(ui, |ui| {
                    for f in ExportFormat::ALL {
                        ui.selectable_value(&mut app.export.format, f, f.label());
                    }
                });
                ui.label("Rate");
                let label = app.export.sample_rate.map(|r| format!("{r} Hz")).unwrap_or_else(|| format!("Project ({} Hz)", app.project.sample_rate_hz.0));
                egui::ComboBox::from_id_salt("export-rate").selected_text(label).show_ui(ui, |ui| {
                    ui.selectable_value(&mut app.export.sample_rate, None, "Project rate");
                    for r in [44_100u32, 48_000, 88_200, 96_000] {
                        ui.selectable_value(&mut app.export.sample_rate, Some(r), format!("{r} Hz"));
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.label("Tail");
                ui.add(egui::DragValue::new(&mut app.export.tail_seconds).range(0.0..=30.0).speed(0.1).suffix(" s"));
                ui.checkbox(&mut app.export.stems, "Stems (one file per mixer channel, post-fader)")
                    .on_hover_text("Written next to the main file in a “<name>-stems” folder; stems of channels that share sends need not sum to the master");
            });
            ui.checkbox(&mut app.export.unprotected, "Unprotected (bypass the master limiter; float output recommended)");
            // the path belongs to the open project: another project (also a never-saved one)
            // starts from its own default; a Save As of this one keeps a path the user typed
            let owner = (app.project.project_id, app.project_path.clone(), app.project.name.clone());
            let reset = match &app.export.path_for {
                Some((id, ..)) if *id != owner.0 => true,
                Some((_, dir, name)) => (*dir != owner.1 || *name != owner.2) && !app.export.path_custom,
                None => false,
            };
            if reset {
                app.export.path = default_path(app);
                app.export.path_custom = false;
                app.export.confirm = None;
                app.export.last_result = None;
            }
            app.export.path_for = Some(owner);
            if app.export.path.trim().is_empty() {
                app.export.path = default_path(app);
                app.export.path_custom = false;
            }
            ui.horizontal(|ui| {
                ui.label("File");
                if ui.add(egui::TextEdit::singleline(&mut app.export.path).hint_text("/path/to/mix").desired_width(f32::INFINITY)).changed() {
                    app.export.path_custom = true;
                }
            });
            // what will be written, in full (the extension follows the format; MIDI gets .mid)
            if let (Some(a), Some(m)) = (audio_path(app), midi_path(app)) {
                let stems = if app.export.stems { format!(" + {}", stems_dir(&a).display()) } else { String::new() };
                ui.label(egui::RichText::new(format!("Audio: {}{stems} · MIDI: {}", a.display(), m.display())).small().color(theme::TEXT_SECONDARY));
            }
        });
        ui.separator();
        if running {
            let job = app.export.job.as_ref().unwrap();
            if let Some(lacks) = job.progress.asked() {
                // asked before anything is rendered (ADR 0025): nothing has been written
                ui.colored_label(theme::WARNING, "The file will not be complete:");
                lacks_list(ui, "export-will-lack", &lacks);
                ui.horizontal(|ui| {
                    if ui.button("Export without them").clicked() {
                        job.progress.go_on();
                    }
                    if ui.button("Cancel").clicked() {
                        job.progress.cancel();
                    }
                });
            } else {
                let (part, text, can_cancel) = job.progress.shown();
                ui.add(egui::ProgressBar::new(part).text(text));
                if ui.add_enabled(can_cancel, egui::Button::new("Cancel")).clicked() {
                    job.progress.cancel();
                }
            }
        } else {
            match app.export.confirm.clone() {
                Some((pending, existing)) => {
                    let names: Vec<String> = existing.iter().map(|p| p.display().to_string()).collect();
                    ui.colored_label(theme::WARNING, format!("{} already exist{}. Replace?", names.join(" and "), if names.len() == 1 { "s" } else { "" }));
                    ui.horizontal(|ui| {
                        if ui.button("Replace").clicked() {
                            // replace exactly what the prompt names: if that changed meanwhile, ask again
                            let now = existing_targets(app, pending);
                            if now != existing && !now.is_empty() {
                                app.export.confirm = Some((pending, now));
                            } else {
                                app.export.confirm = None;
                                match pending {
                                    Pending::Audio => start(app),
                                    Pending::Midi => {
                                        if let Some(p) = midi_path(app) {
                                            write_midi(app, &p);
                                        }
                                    }
                                }
                            }
                        }
                        if ui.button("Keep the existing file").clicked() {
                            app.export.confirm = None;
                            app.export.last_result = Some("Nothing written: choose another file name".into());
                        }
                    });
                }
                None => {
                    ui.horizontal(|ui| {
                        if ui.button("Export").clicked() {
                            request_audio(app);
                        }
                        let what = if app.export.song { "The song (pattern clips on the playlist)" } else { "The selected pattern" };
                        if ui.button("Export MIDI (type 1)").on_hover_text(format!("{what} as a Standard MIDI File")).clicked() {
                            request_midi(app);
                        }
                    });
                }
            }
        }
        if let Some(r) = &app.export.last_result {
            ui.label(egui::RichText::new(r).color(if r.starts_with("Export failed") || r.starts_with("Could not") || r.starts_with("Nothing") {
                theme::ERROR
            } else {
                theme::TEXT_SECONDARY
            }));
            if r.starts_with("Exported") && !app.export.warnings.is_empty() {
                ui.colored_label(theme::WARNING, "The file is not complete:");
                lacks_list(ui, "export-lacks", &app.export.warnings);
            }
            if r.starts_with("Exported") && !app.export.still_there.is_empty() {
                ui.colored_label(theme::WARNING, "These files of the earlier export could not be removed and do not belong to this one (does another program have them open?):");
                for f in &app.export.still_there {
                    ui.colored_label(theme::WARNING, format!("• {}", f.display()));
                }
            }
        }
    });
    // closing the dialog at its question answers it: no export without an answer
    if !open
        && let Some(job) = &app.export.job
        && job.progress.asked().is_some()
    {
        job.progress.cancel();
    }
    app.export.open = open;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_without_a_slash_is_part_of_a_name_on_windows() {
        for (typed, windows, ubuntu) in [
            ("D:take.wav", "D_take.wav", "D:take.wav"),
            ("d:", "d_", "d:"),
            ("D:Mixes\\take.wav", "D_Mixes\\take.wav", "D:Mixes\\take.wav"),
            // another drive, a share, the project folder: as typed
            ("D:\\take.wav", "D:\\take.wav", "D:\\take.wav"),
            ("D:/take.wav", "D:/take.wav", "D:/take.wav"),
            ("\\\\server\\share\\take.wav", "\\\\server\\share\\take.wav", "\\\\server\\share\\take.wav"),
            ("Mixes/take: 2.wav", "Mixes/take: 2.wav", "Mixes/take: 2.wav"),
            ("Mix: final.wav", "Mix: final.wav", "Mix: final.wav"),
            ("ü:take.wav", "ü:take.wav", "ü:take.wav"),
        ] {
            assert_eq!(typed_path(typed, true), PathBuf::from(windows), "{typed} on Windows");
            assert_eq!(typed_path(typed, false), PathBuf::from(ubuntu), "{typed} on Ubuntu");
        }
    }

    #[test]
    fn names_are_safe_on_windows_and_old_stems_are_told_apart_from_other_files() {
        assert_eq!(safe_file_name("Mix: final?"), "Mix_ final_");
        assert_eq!(safe_file_name("a/b\\c<d>e|f*g\"h"), "a_b_c_d_e_f_g_h");
        assert_eq!(safe_file_name("trailing. . "), "trailing");
        assert_eq!(safe_file_name("..."), "export");
        for (name, safe) in
            [("NUL", "NUL_"), ("aux.mix", "aux_.mix"), ("Com1 .take.2", "Com1_ .take.2"), (" con. ", "con_"), ("LPT³", "LPT³_"), ("nullify", "nullify"), ("my.nul", "my.nul")]
        {
            assert_eq!(safe_file_name(name), safe, "{name}");
            assert!(!super::super::file_browser::names_a_device(&format!("{safe}.wav")), "{name}");
        }
        let typed_path = PathBuf::from("exports").join("Mix: final?");
        assert_eq!(sanitize_target_stem(typed_path), PathBuf::from("exports").join("Mix_ final_"));
        assert_eq!(with_ext(std::path::Path::new("/a/Song v1.2"), "wav"), PathBuf::from("/a/Song v1.2.wav"));
    }

    #[test]
    fn an_export_is_cancelled_until_its_files_take_their_places_and_not_after() {
        let steps = [ExportStep::Rendering(1, 2), ExportStep::Writing(0, 2), ExportStep::Writing(1, 2), ExportStep::Publishing];
        for before in 0..steps.len() {
            let p = Progress::default();
            assert!(steps[..before].iter().all(|s| p.on_step(*s)));
            assert!(p.cancel(), "before {:?}", steps[before]);
            assert!(!p.on_step(steps[before]), "stops at {:?}", steps[before]);
            assert!(!p.on_step(ExportStep::Publishing), "and never publishes");
        }
        let p = Progress::default();
        assert!(steps.iter().all(|s| p.on_step(*s)));
        assert!(!p.cancel(), "too late");
    }

    /// ADR 0025: the worker's question before it renders, and its two answers.
    #[test]
    fn the_question_before_a_render_waits_for_its_answer_and_a_cancel_is_a_no() {
        let lines = vec!["plugin Lead: Example (Clap)".to_owned()];
        for go_on in [true, false] {
            let p = Arc::new(Progress::default());
            assert!(p.asked().is_none());
            let (worker, asked) = (p.clone(), lines.clone());
            let answer = std::thread::spawn(move || worker.ask(&asked));
            let started = std::time::Instant::now();
            while p.asked().is_none() {
                assert!(started.elapsed().as_secs() < 10, "it never asked");
                std::thread::yield_now();
            }
            assert_eq!(p.asked(), Some(lines.clone()));
            assert!(!answer.is_finished(), "it waits");
            if go_on {
                p.go_on()
            } else {
                assert!(p.cancel())
            }
            assert_eq!(answer.join().unwrap(), go_on);
            assert!(p.asked().is_none(), "answered");
        }
        // a Cancel is the answer at once, also before the worker has taken it: nothing is asked
        // any more (the dialog is not brought back for it)
        let p = Progress::default();
        *p.question.lock().unwrap() = Question { lines: Some(lines), go_on: false };
        assert!(p.asked().is_some());
        assert!(p.cancel());
        assert!(p.asked().is_none());
    }
}
