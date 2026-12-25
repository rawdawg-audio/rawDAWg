//! Project files (DATA-01): New / Open / Save / Save As through dark dialogs of our own (Open
//! and Save As in windows of their own: `open_window`, `save_as`),
//! autosave every two minutes while dirty, crash recovery offer on open, advisory lock
//! (read-only when held elsewhere, with take-over), unsaved-changes prompt on close, and
//! asset relink. Everything here goes through `rawdawg_project::persist`.

use super::{App, EditorView, EngineCommand};
use crate::theme;
use rawdawg_project::lock::ProjectLock;
use rawdawg_project::persist::RecoveryCandidate;
use rawdawg_project::{Command, History, Project};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const AUTOSAVE_EVERY: Duration = Duration::from_secs(120);

/// What the system calls its trash.
pub(crate) const TRASH_NAME: &str = if cfg!(windows) { "Recycle Bin" } else { "trash" };

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileDialog {
    Open,
    SaveAs,
    New,
}

/// A project to open, as one request: its path and, when it was chosen from the Open window's
/// list, the id it had there (`None`: whatever project is at the path when it is opened). The
/// request is this one value through the unsaved-changes question, a "Save and open" that goes
/// through Save As, the question asked again after it, and every retry: each open of it checks
/// the id, and another request never takes the id from it. (It derefs to its path: what is shown
/// and compared of it is the path.)
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenChoice {
    pub path: PathBuf,
    pub expected: Option<rawdawg_types::ProjectId>,
}

impl OpenChoice {
    /// Whatever project is at `path` when it is opened.
    pub(crate) fn at(path: PathBuf) -> Self {
        Self { path, expected: None }
    }
}

impl std::ops::Deref for OpenChoice {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.path
    }
}

/// The unsaved-changes question about opening another project, as it is put to the user: the
/// request it is about, and that question's own arming. Each time the question is put (a new
/// request, also one replacing the question on screen, or the same request asked again with a
/// reason) it is a new value: its two answers that leave the project count only
/// `QUESTION_READY_AFTER` after it is first drawn, and its Cancel is given the keyboard then,
/// whatever the question it replaced had reached. (It derefs to its request.)
#[derive(Clone, Debug)]
pub(crate) struct OpenPrompt {
    pub choice: OpenChoice,
    /// When this question was first drawn (the clock of the window it is drawn in).
    shown_at: Option<f64>,
    /// Its Cancel has been given the keyboard (once, when it appears).
    focused: bool,
}

impl OpenPrompt {
    /// The question about `choice`, not drawn yet: not armed, Cancel not given the keyboard yet.
    pub(crate) fn new(choice: OpenChoice) -> Self {
        Self { choice, shown_at: None, focused: false }
    }

    /// For drawing it in `ui`'s window this frame: whether its answers that leave the project
    /// count yet, and whether to give its Cancel the keyboard now (the first time it is drawn).
    pub(crate) fn arming(&mut self, ui: &egui::Ui) -> (bool, bool) {
        let ready = super::file_window::question_ready(ui, &mut self.shown_at);
        let focus = !std::mem::replace(&mut self.focused, true);
        (ready, focus)
    }
}

impl std::ops::Deref for OpenPrompt {
    type Target = OpenChoice;
    fn deref(&self) -> &OpenChoice {
        &self.choice
    }
}

/// What a Save (`save_project_checked`) did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveResult {
    /// Written to the project's folder: what was unsaved is saved.
    Saved,
    /// A project never saved: Save As was opened to choose where (it saves later, or not).
    SaveAsOpened,
    /// Refused or failed (the status line says why): nothing was written.
    NotSaved,
}

#[derive(Default)]
pub(crate) struct ProjectFilesState {
    pub dialog: Option<FileDialog>,
    pub error: Option<String>,
    /// Recovery candidates found when the project was opened (newest first).
    pub recovery: Vec<RecoveryCandidate>,
    pub lock: Option<ProjectLock>,
    /// Another process holds the lock: edits allowed, saving refused until taken over.
    pub read_only: Option<String>,
    /// The read-only reason the user said "Stay read-only" to (its notice is not shown again).
    pub read_only_seen: Option<String>,
    pub close_prompt: bool,
    /// "Save and close" opened Save As: close once that save succeeds.
    pub close_after_save: bool,
    /// A project to open once the user answered what happens to unsaved changes: the question
    /// asked about it (in the Open window while that is open, else in the main window).
    pub open_prompt: Option<OpenPrompt>,
    /// "Save and open" opened Save As: open this once that save succeeds.
    pub open_after_save: Option<OpenChoice>,
    /// The recovery offer is for never-saved projects of an earlier session (found at start).
    pub recovery_unsaved: bool,
    /// Which offered candidate is chosen (the list's selection; Compare shows this one).
    pub recovery_selected: usize,
    /// A never-saved recovery offer's line per candidate (name and what it holds).
    pub recovery_labels: Vec<String>,
    /// Recover was clicked while the project has unsaved changes: ask before replacing them.
    pub recover_confirm: bool,
    /// Offer never-saved projects of earlier sessions once the current offer is answered.
    pub unsaved_offer_pending: bool,
    /// The autosave files this session wrote (or took over by recovering) for this project:
    /// the only ones removed when its work is saved or given up.
    pub session_autosaves: Vec<PathBuf>,
    /// Why "Save and close" / "Save and open" could not save (the prompt stays open).
    pub prompt_note: Option<String>,
    /// The window is asked to close (set when rawDAWg sends the close request; tests read it).
    pub closing: bool,
    pub last_autosave: Option<Instant>,
    /// The last autosave: when (unix ms) and where, or why it failed.
    pub last_autosave_note: Option<Result<(u64, PathBuf), String>>,
    /// The Rename project window, with the name being typed.
    pub rename: Option<String>,
    /// Give the file dialog's text field the keyboard focus (once, when it opens).
    pub focus_field: bool,
    /// The same for the Rename project window.
    pub focus_rename: bool,
    /// The file dialog and Rename window drawn last frame: Enter on the frame one opens (say,
    /// the Enter that chose the menu entry) does not confirm it.
    shown_dialog: Option<FileDialog>,
    shown_rename: bool,
    /// Relink: asset id → path typed by the user.
    pub relink: Option<(rawdawg_types::AssetId, String)>,
    /// The recovery offer's Compare view: the chosen autosave (`recovery_selected`), what it
    /// changes, and which version the engine plays.
    pub compare: Option<RecoveryCompare>,
    /// The Save As window's folder browser and name.
    pub save_as: super::save_as::SaveAsState,
    /// The Open window's folder browser and what is typed in it.
    pub open: super::open_window::OpenState,
    /// Where a replaced project goes (the system trash; tests use a folder of their own).
    pub trash: TrashHandle,
    /// Folders an interrupted Save As left beside the open or saved project, shown until answered.
    pub leftovers: Vec<rawdawg_project::replace::Leftover>,
    /// A Save As running on a worker thread.
    pub save_job: Option<SaveJob>,
    /// What writes a Save As (`run_save`; tests hold it on a gate).
    pub save_runner: SaveRunner,
}

#[derive(Clone)]
pub(crate) struct SaveRunner(pub std::sync::Arc<SaveFn>);

/// `run_save`'s shape: source folder, target, the project snapshot, a replace's check.
pub(crate) type SaveFn = dyn Fn(Option<PathBuf>, PathBuf, Project, Option<rawdawg_project::replace::ReplaceCheck>, TrashHandle) -> SaveOutcome + Send + Sync;

impl Default for SaveRunner {
    fn default() -> Self {
        Self(std::sync::Arc::new(run_save))
    }
}

#[derive(Clone)]
pub(crate) struct TrashHandle(pub std::sync::Arc<dyn rawdawg_project::replace::Trash>);

impl Default for TrashHandle {
    fn default() -> Self {
        Self(std::sync::Arc::new(rawdawg_project::replace::SystemTrash))
    }
}

/// A Save As running on a worker thread, and what the app does once it is done.
pub(crate) struct SaveJob {
    rx: std::sync::mpsc::Receiver<SaveOutcome>,
    plan: SavePlan,
    /// The worker thread (dropping it lets the thread run on; tests wait for it to end).
    #[cfg_attr(not(test), allow(dead_code))]
    worker: std::thread::JoinHandle<()>,
}

impl SaveJob {
    pub(crate) fn target(&self) -> &Path {
        &self.plan.dst
    }

    /// Whether the worker thread has ended: its answer (or, if it stopped unexpectedly, the
    /// closed channel) is there for the next frame's `poll_save`.
    #[cfg(test)]
    pub(crate) fn worker_ended(&self) -> bool {
        self.worker.is_finished()
    }
}

pub(crate) struct SavePlan {
    dst: PathBuf,
    revision: u64,
    src: Option<PathBuf>,
    unsaved_before: Option<PathBuf>,
    /// The project session it was started in (`App::session`).
    session: u64,
    old_name: String,
    /// The folder's name for a project still called "Untitled" (or after its old folder).
    new_name: Option<String>,
}

/// A finished Save As: the new project's lock and what became of the project it replaced, and
/// what an interrupted Save As left in that folder (to tell the user).
pub(crate) struct SaveOutcome {
    pub result: Result<rawdawg_project::replace::Saved, rawdawg_project::PersistError>,
    pub leftovers: Vec<rawdawg_project::replace::Leftover>,
}

/// Why a project chosen from a listing is not opened: another project is at its path now.
pub(crate) fn replaced_message(path: &Path) -> String {
    format!("Could not open {}: another project is there now, not the one you chose (it was moved or replaced since the folder was read). Choose it again.", path.display())
}

/// A whole Save As, one operation on a worker thread (no app state): staging, checking, the
/// replace and the replaced project's trash step, then a look for leftovers in that folder. The
/// app holds the project (and every other save and project switch) until it returns; the new
/// project's lock is handed over at the end, taken before anyone could open it.
pub(crate) fn run_save(src: Option<PathBuf>, dst: PathBuf, snapshot: Project, replacing: Option<rawdawg_project::replace::ReplaceCheck>, trash: TrashHandle) -> SaveOutcome {
    let result = rawdawg_project::replace::save(src.as_deref(), &dst, &snapshot, replacing, &*trash.0);
    let leftovers = dst.parent().map(rawdawg_project::replace::leftovers).unwrap_or_default();
    SaveOutcome { result, leftovers }
}

/// What became of a request to open a project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OpenRequest {
    Opened,
    /// Something else decides first: the unsaved-changes question, or the Save As that "Save
    /// and open" started.
    Waiting,
    /// Not tried: a recording or a save is under way (the status line says which).
    Refused,
    /// Tried, and it could not be opened (the status line says why); nothing changed.
    Failed,
}

/// Whether the autosave has third-party plugins the document has too: while it is compared they
/// play with their settings in the document (see [`App::auditioning_autosave`]).
pub(crate) fn keeps_live_plugins(document: &Project, autosave: &Project) -> bool {
    let inserts = autosave.mixer.channels.iter().flat_map(|m| m.inserts.iter());
    autosave.channels.iter().map(|c| &c.instrument).chain(inserts).any(|i| i.format != rawdawg_project::PluginFormat::Native && document.instance(i.id).is_some())
}

pub(crate) struct RecoveryCompare {
    pub autosave: Project,
    pub changes: Vec<String>,
    /// The engine plays the autosave instead of the saved project (listening only).
    pub listen_autosave: bool,
}

impl App {
    /// Open the project the user picked (Projects list, File › Open, Recent): with unsaved
    /// changes, ask first (Save / Discard / Cancel) instead of dropping them.
    pub(crate) fn request_open(&mut self, path: PathBuf) -> OpenRequest {
        self.request_open_choice(OpenChoice::at(path))
    }

    /// `request_open` for a project chosen from a listing: `expected` is the id it had there,
    /// and the open (now, or once the question is answered, and on every retry) is refused if
    /// another project has taken that path since.
    pub(crate) fn request_open_expecting(&mut self, path: PathBuf, expected: Option<rawdawg_types::ProjectId>) -> OpenRequest {
        self.request_open_choice(OpenChoice { path, expected })
    }

    /// Open `choice`, asking about unsaved changes first. A question already up is replaced by
    /// this one, asked afresh (`OpenPrompt::new`: not armed, its Cancel given the keyboard); a
    /// "Save and open" waiting for its Save As keeps its own request (with its id).
    pub(crate) fn request_open_choice(&mut self, choice: OpenChoice) -> OpenRequest {
        if self.project_busy() {
            return OpenRequest::Refused;
        }
        // a controller's or a plugin window's last change counts as unsaved work too
        self.commit_deferred_edits();
        if self.history.is_dirty() {
            self.files.open_prompt = Some(OpenPrompt::new(choice));
            OpenRequest::Waiting
        } else if self.open_choice_checked(choice) {
            OpenRequest::Opened
        } else {
            OpenRequest::Failed
        }
    }

    /// "Save and open", the answer to the unsaved-changes question about opening `next`: save
    /// the project, then open the other one, in that order. A project never saved goes through
    /// Save As first; a save that is refused asks again, with the reason. The save is what the
    /// user asked for and stands whether the open follows or not (another project at the chosen
    /// path is found by the open, under its lock): the status line then says both.
    pub(crate) fn save_and_open(&mut self, next: OpenChoice) -> OpenRequest {
        // a recording session that started while the question was up: nothing is saved or opened
        // until its take is in (checked before anything is changed); the question stays, saying why
        if self.recording_blocks() {
            self.files.open_prompt = Some(OpenPrompt::new(next));
            self.files.prompt_note = Some(self.status_line.clone());
            return OpenRequest::Waiting;
        }
        self.files.open_prompt = None;
        // on what this save did, not on a clean history (that may be from an earlier save)
        match self.save_project_checked() {
            SaveResult::Saved => {
                if self.open_choice_checked(next) {
                    OpenRequest::Opened
                } else {
                    // (the save is done, as asked; the open is what did not happen)
                    self.status_line = format!("Your project is saved. {}", self.status_line);
                    OpenRequest::Failed
                }
            }
            // a never-saved project: open once Save As succeeds (the same request, its id kept)
            SaveResult::SaveAsOpened => {
                self.files.open_after_save = Some(next);
                OpenRequest::Waiting
            }
            // not saved (read-only, or the save failed): stay, and say why
            SaveResult::NotSaved => {
                self.files.open_prompt = Some(OpenPrompt::new(next));
                self.files.prompt_note = Some(self.status_line.clone());
                OpenRequest::Waiting
            }
        }
    }

    /// This never-saved project's folder in the per-user area (its media and autosaves).
    pub(crate) fn unsaved_dir(&self) -> Option<PathBuf> {
        Some(self.unsaved_root.as_ref()?.join(format!("{}.rawdawg", self.project.project_id)))
    }

    /// The project has no folder of its own yet: none, or only its per-user working folder.
    pub(crate) fn is_never_saved(&self) -> bool {
        match &self.project_path {
            None => true,
            Some(p) => self.unsaved_root.as_ref().is_some_and(|r| p.starts_with(r)),
        }
    }

    /// Where autosaves go: the project's folder, or its per-user folder when never saved
    /// (locked there, so another running rawDAWg never takes it for a crashed session).
    fn autosave_dir(&mut self) -> Option<PathBuf> {
        if let Some(p) = &self.project_path {
            return Some(p.clone());
        }
        let dir = self.unsaved_dir()?;
        if self.files.lock.is_none() {
            self.files.lock = ProjectLock::acquire_working(&dir, false).ok();
        }
        // a folder another window holds is not ours to write into
        self.files.lock.as_ref().map(|_| dir)
    }

    /// The never-saved project's per-user folder (where its media and autosaves are, or would be).
    fn unsaved_folder(&self) -> Option<PathBuf> {
        if !self.is_never_saved() {
            return None;
        }
        self.project_path.clone().or_else(|| self.unsaved_dir())
    }

    /// Delete a never-saved project's per-user folder; nothing outside the per-user area.
    fn remove_unsaved_folder(&self, dir: &Path) {
        let Some(root) = &self.unsaved_root else { return };
        if dir.starts_with(root) && dir != root.as_path() && dir.extension().is_some_and(|e| e == "rawdawg") {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// This session is done with a never-saved project's folder: it is deleted, unless it holds the
    /// only copy of a recording that could not be placed (the status line said where it stays).
    /// Returns that recording's folder then.
    fn leave_unsaved_folder(&self, dir: &Path) -> Option<PathBuf> {
        if rawdawg_audio_io::capture_writer::scan_unplaced(dir).is_empty() {
            self.remove_unsaved_folder(dir);
            return None;
        }
        Some(rawdawg_audio_io::capture_writer::takes_dir(dir))
    }

    /// Delete the autosaves this session wrote: the work they protect was saved or given up.
    /// Older ones (a crash the user chose to keep) stay.
    fn forget_session_autosaves(&mut self) {
        for p in std::mem::take(&mut self.files.session_autosaves) {
            let _ = std::fs::remove_file(p);
        }
    }

    /// The work since the last save is given up (discarded, or the window closed with nothing
    /// unsaved): this session's autosaves go, and a never-saved project's folder with them, so
    /// the next start or open offers nothing as a crash.
    pub(crate) fn give_up_session_work(&mut self) {
        self.forget_session_autosaves();
        if let Some(dir) = self.unsaved_folder() {
            self.files.lock = None;
            let _ = self.leave_unsaved_folder(&dir);
        }
    }

    /// Never-saved projects of earlier sessions that ended without closing (their folder still
    /// holds the lock of a process that is gone) are offered for recovery, one line each.
    pub(crate) fn offer_unsaved_recovery(&mut self) {
        let Some(root) = self.unsaved_root.clone() else { return };
        let own = self.unsaved_dir();
        let mut found = Vec::new();
        for e in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            let dir = e.path();
            if !dir.is_dir() || Some(&dir) == own.as_ref() {
                continue;
            }
            // a clean exit removes the folder (or at least its lock); a running rawDAWg holds it
            if ProjectLock::read(&dir).is_none_or(|l| rawdawg_project::lock::is_live(&l)) {
                continue;
            }
            if let Some(c) = rawdawg_project::persist::latest_snapshot(&dir) {
                let label = rawdawg_project::persist::load_candidate(&c).map_or_else(|_| "A project".to_owned(), |p| summary(&p));
                found.push((c, label));
            }
        }
        found.sort_by_key(|(c, _)| std::cmp::Reverse(c.saved_unix_ms));
        if !found.is_empty() {
            (self.files.recovery, self.files.recovery_labels) = found.into_iter().unzip();
            self.files.recovery_unsaved = true;
            self.files.recovery_selected = 0;
            self.files.recover_confirm = false;
        }
    }

    /// `open_choice_checked` for whatever project is at `path`. (The app opens through requests,
    /// `OpenChoice`; tests open a folder directly.)
    #[cfg(test)]
    pub(crate) fn open_project_checked(&mut self, path: PathBuf) -> bool {
        self.open_choice_checked(OpenChoice::at(path))
    }

    /// Open a project folder: lock it, load, then look for newer autosaves. Whether it opened.
    /// With `choice.expected`, another project at its path is refused after the new lock is
    /// taken and before anything switches.
    pub(crate) fn open_choice_checked(&mut self, choice: OpenChoice) -> bool {
        let OpenChoice { path, expected } = choice;
        // (before any lock is touched)
        if self.project_busy() {
            return false;
        }
        let dir = match rawdawg_project::persist::resolve_project_dir(&path) {
            Ok(d) => crate::prefs::absolute(&d),
            Err(e) => {
                self.status_line = format!("Could not open {}: {e}", path.display());
                self.files.error = Some(e.to_string());
                // an interrupted Save As may have left it beside its name: say so
                self.notice_leftovers(&crate::prefs::absolute(&path));
                return false;
            }
        };
        // reopening this project keeps our lock (a second one would take the file with it if
        // the load failed); another project's lock is taken first, the current one kept if the
        // open fails
        let reopen = self.project_path.as_ref() == Some(&dir) && self.files.lock.as_ref().is_some_and(|l| ProjectLock::read(&dir).as_ref() == Some(&l.info));
        let acquired = (!reopen).then(|| ProjectLock::acquire(&dir, false));
        // what this session leaves behind once the other project is open
        let left_autosaves = std::mem::take(&mut self.files.session_autosaves);
        let left_unsaved = self.unsaved_folder().filter(|d| *d != dir);
        // the engine must play the opened project, not an autosave being compared
        let compare = self.files.compare.take();
        // (the other project's lock is held from here: what is checked is what is opened)
        if !self.open_project_expecting(dir.clone(), expected) {
            self.notice_leftovers(&dir);
            self.files.session_autosaves = left_autosaves;
            self.files.compare = compare;
            self.files.error = Some(self.status_line.clone());
            return false;
        }
        // the work left behind was saved, or the user chose to discard it
        for p in left_autosaves {
            let _ = std::fs::remove_file(p);
        }
        match acquired {
            Some(Ok(l)) => (self.files.lock, self.files.read_only) = (Some(l), None),
            Some(Err(e)) => (self.files.lock, self.files.read_only) = (None, Some(e.to_string())),
            None => {}
        }
        // takes a crash left in this project's folder, recovered only once this window holds it
        // (never in a folder another rawDAWg may be recording into)
        if self.files.lock.is_some() && self.files.read_only.is_none() {
            self.recover_takes();
        }
        if let Some(old) = left_unsaved {
            let _ = self.leave_unsaved_folder(&old);
        }
        // a copy open read-only beside a running one: that one's autosaves are not a crash
        self.files.recovery = if self.files.read_only.is_some() { Vec::new() } else { rawdawg_project::recovery_candidates(&dir) };
        self.files.recovery_unsaved = false;
        self.files.recovery_labels.clear();
        self.files.recovery_selected = 0;
        self.files.recover_confirm = false;
        self.files.open_prompt = None;
        self.files.prompt_note = None;
        self.files.last_autosave = Some(Instant::now());
        self.files.last_autosave_note = None;
        self.files.error = None;
        self.close_file_dialog();
        // what an interrupted Save As left beside it is told about, never acted on
        self.notice_leftovers(&dir);
        true
    }

    /// Take over a lock held elsewhere (the user's explicit choice).
    pub(crate) fn take_over_lock(&mut self) {
        let Some(dir) = self.project_path.clone() else { return };
        let taken = if self.is_never_saved() { ProjectLock::acquire_working(&dir, true) } else { ProjectLock::acquire(&dir, true) };
        if let Err(e) = &taken {
            self.status_line = format!("Could not take over the lock: {e}");
        }
        if let Ok(l) = taken {
            self.files.lock = Some(l);
            self.files.read_only = None;
            self.status_line = "Project lock taken over; saving enabled".into();
            // the holder's autosaves are offered now, as after a crash (it may be one elsewhere)
            if self.files.recovery.is_empty() && !self.is_never_saved() {
                self.files.recovery = rawdawg_project::recovery_candidates(&dir);
                self.files.recovery_unsaved = false;
                self.files.recovery_selected = 0;
            }
        }
    }

    /// Read a recovery candidate (large plugin states inlined from its folder's plugin-state/).
    fn load_candidate(&self, candidate: &RecoveryCandidate) -> Result<Project, String> {
        rawdawg_project::persist::load_candidate(candidate).map_err(|e| e.to_string())
    }

    /// Open the Compare view on recovery candidate `index` (what it changes; listen to either).
    pub(crate) fn compare_recovery(&mut self, index: usize) {
        let Some(c) = self.files.recovery.get(index).cloned() else { return };
        let listen_autosave = self.files.compare.as_ref().is_some_and(|x| x.listen_autosave);
        match self.load_candidate(&c) {
            Ok(autosave) => {
                let changes = rawdawg_project::compare::describe_changes(&self.project, &autosave);
                self.files.compare = Some(RecoveryCompare { autosave, changes, listen_autosave });
                self.files.recovery_selected = index;
                if listen_autosave {
                    self.recompile();
                }
            }
            Err(e) => self.status_line = format!("Could not read the autosave: {e}"),
        }
    }

    /// Switch which version the engine plays while comparing (the document is not touched).
    pub(crate) fn listen_to_autosave(&mut self, autosave: bool) {
        if let Some(c) = self.files.compare.as_mut()
            && c.listen_autosave != autosave
        {
            c.listen_autosave = autosave;
            self.send(EngineCommand::Panic { source: None });
            self.recompile();
        }
    }

    /// Leave the Compare view; the engine plays the document again.
    pub(crate) fn end_compare(&mut self) {
        if self.files.compare.take().is_some_and(|c| c.listen_autosave) {
            self.send(EngineCommand::Panic { source: None });
            self.recompile();
        }
    }

    /// Use a recovery candidate as the working project (dirty; the saved manifest stays until Save).
    pub(crate) fn recover_from(&mut self, candidate: &RecoveryCandidate) {
        if self.project_busy() {
            return;
        }
        let unsaved = self.files.recovery_unsaved;
        // a never-saved project's folder is taken with its lock or not at all: two windows
        // offered the same crash, and the other one recovered it first
        let lock = if unsaved {
            match ProjectLock::acquire_working(&candidate.dir, false) {
                Ok(l) => Some(l),
                Err(_) => {
                    self.status_line = "That project was recovered in another rawDAWg window".to_owned();
                    self.drop_offered(&candidate.dir);
                    return;
                }
            }
        } else {
            None
        };
        self.end_compare();
        match self.load_candidate(candidate) {
            Ok(p) => {
                self.send(EngineCommand::Panic { source: None });
                if unsaved {
                    // the project it replaces is given up (the user confirmed when it had changes)
                    self.give_up_session_work();
                    self.files.lock = lock;
                    self.files.read_only = None;
                    self.files.rename = None;
                    self.files.relink = None;
                    // its folder (media, autosaves) is this session's now; Save asks where to put it
                    self.project_path = Some(candidate.dir.clone());
                    self.files.session_autosaves = autosave_paths(&candidate.dir);
                } else {
                    // the crash's autosaves are taken over: saving or discarding this work removes them
                    let offered: Vec<PathBuf> = self.files.recovery.iter().map(|c| c.path.clone()).collect();
                    self.files.session_autosaves.extend(offered);
                }
                // later edits (and autosaves) number after the saved, the recovered and every kept autosave
                let floor = self.project.revision.max(p.revision).max(rawdawg_project::persist::highest_autosave_revision(&candidate.dir));
                self.history = History::continuing_from(floor);
                self.history.mark_dirty();
                self.session += 1;
                self.project = p;
                self.mixer.close_rename();
                super::piano_roll::close_quantize(self);
                self.selected_channel = self.project.channels.first().map(|c| c.id);
                self.rebuild_mirrors();
                self.recompile();
                self.files.last_autosave = Some(Instant::now());
                self.files.last_autosave_note = None;
                self.status_line = if unsaved {
                    // the recording the crash cut off comes back with its project
                    self.recover_takes();
                    "Recovered the never-saved project; File › Save As… to keep it".to_owned()
                } else {
                    format!("Recovered the autosave from {}; save to keep it", ago(candidate.saved_unix_ms))
                };
            }
            Err(e) => self.status_line = format!("Could not recover: {e}"),
        }
        if unsaved {
            // other never-saved projects stay offered
            self.drop_offered(&candidate.dir);
        } else {
            self.files.recovery.clear();
        }
        self.files.recover_confirm = false;
    }

    /// Remove one folder's entries from the recovery offer.
    fn drop_offered(&mut self, dir: &Path) {
        let keep: Vec<bool> = self.files.recovery.iter().map(|c| c.dir != dir).collect();
        let mut i = 0;
        self.files.recovery.retain(|_| (keep[i], i += 1).0);
        if self.files.recovery_labels.len() == keep.len() {
            let mut j = 0;
            self.files.recovery_labels.retain(|_| (keep[j], j += 1).0);
        }
        self.files.recovery_selected = 0;
        self.files.recover_confirm = false;
    }

    /// Discard autosaves: of this project, the offered ones; of never-saved projects, the
    /// selected one only (its whole folder).
    pub(crate) fn discard_recovery(&mut self) {
        self.end_compare();
        if self.files.recovery_unsaved {
            let Some(c) = self.files.recovery.get(self.files.recovery_selected).cloned() else { return };
            // not if another window took it meanwhile
            if ProjectLock::read(&c.dir).is_none_or(|l| !rawdawg_project::lock::is_live(&l)) {
                self.remove_unsaved_folder(&c.dir);
            }
            self.drop_offered(&c.dir);
        } else {
            for c in std::mem::take(&mut self.files.recovery) {
                let _ = std::fs::remove_file(&c.path);
            }
        }
        self.files.recover_confirm = false;
    }

    /// New empty project (unsaved working folder); the current one must be clean or confirmed.
    pub(crate) fn new_project(&mut self) {
        if self.project_busy() {
            return;
        }
        self.session += 1;
        self.send(EngineCommand::Panic { source: None });
        self.end_compare();
        // the user chose to lose the unsaved work: no crash offer for it later
        self.give_up_session_work();
        self.files.lock = None;
        self.files.read_only = None;
        self.files.rename = None;
        self.files.relink = None;
        self.project = Project::new_default("Untitled", serde_json::to_value(rawdawg_synthesizer::Patch::default()).unwrap_or(serde_json::Value::Null));
        self.mixer.close_rename();
        super::piano_roll::close_quantize(self);
        self.history = History::new();
        self.project_path = None;
        self.selected_channel = self.project.channels.first().map(|c| c.id);
        self.files.recovery.clear();
        self.files.recovery_unsaved = false;
        self.files.last_autosave_note = None;
        self.rebuild_mirrors();
        self.recompile();
        self.seek(0);
        self.status_line = "New project (unsaved — File › Save As… to choose a folder)".into();
    }

    /// Save to the current folder (revision stamped; autosaves cleared on success).
    pub(crate) fn save_project_checked(&mut self) -> SaveResult {
        // one save at a time: a Save As running (its trash step included) holds every other save
        if self.project_busy() {
            return SaveResult::NotSaved;
        }
        if let Some(r) = &self.files.read_only {
            self.status_line = format!("Read-only: {r} — take over the lock to save");
            return SaveResult::NotSaved;
        }
        // what a controller or a plugin window changed last is saved too
        self.commit_deferred_edits();
        // a never-saved project (also one with media in its per-user folder) asks where to go
        let Some(path) = self.project_path.clone().filter(|_| !self.is_never_saved()) else {
            // never the per-user folder, nor a path typed for something else
            self.open_save_as();
            return if self.files.dialog == Some(FileDialog::SaveAs) { SaveResult::SaveAsOpened } else { SaveResult::NotSaved };
        };
        let revision = self.history.revision();
        self.project.revision = revision;
        // the committed project (`History::committed`): a drag's preview is no edit yet (Escape
        // may still take it back), so the revision marked saved describes what is written
        let committed = self.history.committed(&self.project);
        // into the folder that is there: one that is gone is not made again as an empty shell
        match rawdawg_project::save_project_in_place(&path, &committed) {
            Ok(()) => {
                self.history.mark_saved_at(revision);
                self.forget_session_autosaves();
                self.files.last_autosave_note = None;
                self.status_line = format!("Saved {}", path.display());
                SaveResult::Saved
            }
            Err(_) if !path.is_dir() => {
                self.status_line = format!("Save failed: the project folder {} is gone; use File › Save As… to keep your work", path.display());
                SaveResult::NotSaved
            }
            Err(e) => {
                self.status_line = format!("Save failed: {e}");
                SaveResult::NotSaved
            }
        }
    }

    /// Save As into a new folder (assets copied); the new folder becomes the project path. Runs
    /// here and now (tests; the Save As window uses `start_save`, which runs on a worker thread).
    #[cfg(test)]
    pub(crate) fn save_project_as(&mut self, dst: PathBuf) {
        let (plan, snapshot) = self.plan_save(dst);
        let outcome = run_save(plan.src.clone(), plan.dst.clone(), snapshot, None, self.files.trash.clone());
        let _ = self.finish_save(plan, outcome);
    }

    /// Save As (onto a new folder, or over a project the user agreed to replace) on a worker
    /// thread: copying media and checking them can take long. `poll_save` finishes it.
    pub(crate) fn start_save(&mut self, dst: PathBuf, replacing: Option<rawdawg_project::replace::ReplaceCheck>) {
        if self.saving_blocks() {
            return;
        }
        // the project is held as it is until the save is done: what is written is what is open
        // and nothing is half-way into it: recording, writing automation, a drag on a control
        if self.recording_blocks() {
            self.files.error = Some("Stop recording first: Save As writes the project as it is".into());
            return;
        }
        if super::automation::capture_in_progress(self) {
            self.files.error = Some("Stop writing automation first (stop playback): Save As writes the project as it is".into());
            return;
        }
        if super::synth_panel::edit_in_progress(self) || super::waveform::edit_in_progress(self) {
            self.files.error = Some("Finish the edit first: Save As writes the project as it is".into());
            return;
        }
        // what a controller or a plugin window changed last goes into this copy
        self.commit_deferred_edits();
        if let Err(e) = self.history.hold() {
            self.files.error = Some(format!("Finish the edit first ({e})"));
            return;
        }
        let (plan, snapshot) = self.plan_save(replacing.as_ref().map_or(dst, |c| c.target.clone()));
        let (tx, rx) = std::sync::mpsc::channel();
        let (src, target) = (plan.src.clone(), plan.dst.clone());
        let (runner, trash) = (self.files.save_runner.clone(), self.files.trash.clone());
        let started = std::thread::Builder::new().name("rawdawg-save-as".into()).spawn(move || {
            let _ = tx.send((runner.0)(src, target, snapshot, replacing, trash));
        });
        match started {
            Ok(worker) => self.files.save_job = Some(SaveJob { rx, plan, worker }),
            Err(e) => {
                self.history.release();
                self.files.error = Some(format!("Could not start saving: {e}"));
            }
        }
    }

    /// What a Save As to `dst` writes, and the project as it is now (held unchanged while a Save
    /// As writes it, see `start_save`).
    fn plan_save(&mut self, dst: PathBuf) -> (SavePlan, Project) {
        // an absolute path, so the project (and its recent entry) opens from any folder later
        let dst = crate::prefs::absolute(&dst);
        // "Song v1.2" becomes "Song v1.2.rawdawg" (not "Song v1.rawdawg")
        let dst = super::file_browser::with_project_suffix(dst);
        let revision = self.history.revision();
        self.project.revision = revision;
        let src = self.project_path.clone();
        // a project still called "Untitled" (or after its old folder) takes the new folder's name
        let old_name = self.project.name.clone();
        let old_folder = src.as_ref().filter(|_| !self.is_never_saved()).and_then(|p| p.file_stem()).map(|s| s.to_string_lossy().into_owned());
        let new_name = dst
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|stem| (old_name == "Untitled" || old_folder.as_deref() == Some(old_name.as_str())) && !stem.trim().is_empty());
        let mut snapshot = self.project.clone();
        if let Some(n) = &new_name {
            snapshot.name = n.clone();
        }
        let plan = SavePlan { dst, revision, src, unsaved_before: self.unsaved_folder(), session: self.session, old_name, new_name };
        (plan, snapshot)
    }

    /// The app's side of a finished Save As: whether the project it replaced had to be kept
    /// (the user is told where, and nothing that waited for the save leaves before they saw it).
    fn finish_save(&mut self, plan: SavePlan, outcome: SaveOutcome) -> Result<bool, rawdawg_project::PersistError> {
        let SavePlan { dst, revision, unsaved_before, session, old_name, new_name, .. } = plan;
        if let Some(folder) = dst.parent() {
            self.show_leftovers(folder, outcome.leftovers);
        }
        // what became of the replaced project, said; whether it was kept
        let disposal = |old: &Option<rawdawg_project::replace::Disposal>| match old {
            None => (String::new(), false),
            Some(rawdawg_project::replace::Disposal::Trashed { name }) => (format!("; the project it replaced is in the {TRASH_NAME} as “{name}”"), false),
            Some(rawdawg_project::replace::Disposal::Kept { path, why }) => {
                (format!(", but the project it replaced could not go to the {TRASH_NAME} ({why}): it is still in {}", path.display()), true)
            }
            Some(rawdawg_project::replace::Disposal::Unconfirmed { path, why }) => {
                (format!(", but the project it replaced is not safely in the {TRASH_NAME} ({why}): it is in {}", path.display()), true)
            }
        };
        let outcome = outcome.result;
        // another project was opened meanwhile: the copy is on disk, but the open project is
        // not that one (its path, lock and history stay as they are)
        if session != self.session {
            return match outcome {
                Ok(saved) => {
                    drop(saved.lock);
                    let (said, kept) = disposal(&saved.old);
                    self.status_line = format!("Saved a copy as {} (another project was opened meanwhile){said}", dst.display());
                    Ok(kept)
                }
                Err(e) => {
                    self.status_line = format!("Save As to {} failed: {e}", dst.display());
                    Err(e)
                }
            };
        }
        match outcome {
            Ok(rawdawg_project::replace::Saved { lock, old }) => {
                // the saved name, unless the user renamed the project meanwhile
                if let Some(n) = new_name
                    && self.project.name == old_name
                {
                    self.project.name = n;
                }
                // saved for real now: this session's autosaves (in the old folder) are not a crash
                self.forget_session_autosaves();
                // the new folder was ours from before its manifest existed (no other rawDAWg could
                // open it first); the old folder's lock is let go here
                self.files.lock = Some(lock);
                self.files.read_only = None;
                self.files.last_autosave_note = None;
                // a never-saved project's per-user folder is done with (its media were copied; the
                // project was held while they were)
                let kept_takes = unsaved_before.and_then(|old| self.leave_unsaved_folder(&old));
                self.project_path = Some(dst.clone());
                self.history.mark_saved_at(revision);
                self.prefs.remember_project(dst.clone());
                self.prefs.last_save_folder = dst.parent().map(Path::to_path_buf);
                self.save_prefs();
                self.assets.sync(self.project_path.clone(), &self.project);
                self.files.error = None;
                self.files.dialog = None;
                let (said, kept) = disposal(&old);
                self.status_line = format!("Saved as {}{said}", dst.display());
                if let Some(takes) = kept_takes {
                    self.status_line.push_str(&format!("; a recording that could not be placed is still in {}", takes.display()));
                }
                Ok(kept)
            }
            Err(e) => {
                // (a replace that could not put the old project back keeps both: the notice shows
                // them with what else is left over there)
                self.files.error = Some(e.to_string());
                Err(e)
            }
        }
    }

    /// A Save As on its worker thread, once it is done: finish it, then what was waiting for it
    /// ("Save and close", "Save and open", the replace question asked again). Whether it just
    /// ended with a copy kept for the user (the replaced project, or both after a failed undo):
    /// this frame's close decision holds that back.
    fn poll_save(&mut self, ctx: &egui::Context) -> bool {
        let Some(job) = &self.files.save_job else { return false };
        let outcome = match job.rx.try_recv() {
            Ok(o) => o,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(30));
                return false;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                // the worker ended without an answer: what it left is listed, as after a replace
                // that could not be undone, and said before anything leaves the project
                let leftovers = job.plan.dst.parent().map(rawdawg_project::replace::leftovers).unwrap_or_default();
                let why = "the save stopped unexpectedly; nothing was deleted, and any folders it left are listed";
                SaveOutcome { result: Err(rawdawg_project::PersistError::BothKept(why.into())), leftovers }
            }
        };
        let Some(job) = self.files.save_job.take() else { return false };
        // the project can change again
        self.history.release();
        // a preset save that finished while the project was held changes its link now: it is a
        // revision after the one just written, so the project stays unsaved and a close waiting
        // for this save asks about it
        super::presets::settle_saved_presets(self);
        let finished = self.finish_save(job.plan, outcome);
        // a copy kept for the user to decide about (the replaced project the trash refused, or
        // both projects after a replace that could not be undone): said before anything leaves
        let kept = matches!(finished, Ok(true) | Err(rawdawg_project::PersistError::BothKept(_)));
        match finished {
            // rawDAWg stays as it is to say where (nothing that waited for the save leaves the
            // project before the user saw it)
            Ok(true) | Err(rawdawg_project::PersistError::BothKept(_)) => {
                // a close waiting for a preset save is given up as well
                self.keep_open();
                self.files.open_after_save = None;
            }
            Ok(false) => {
                // edits held while it wrote (a controller, a plugin window) go into this project
                // before anything leaves it; then it is left only if nothing is unsaved
                let leaving = self.files.close_after_save || self.files.open_after_save.is_some();
                if leaving {
                    self.commit_deferred_edits();
                }
                let note = "Changes came in while saving (a controller, a plugin window or a preset save); save them too?";
                if !self.history.is_dirty() {
                    // the whole operation is done (its trash step too): a close waiting for it is
                    // decided where every close that waited for saves is (it waits on for a preset
                    // save still to answer)
                    if self.files.close_after_save {
                        self.decide_close(ctx);
                    } else if let Some(next) = self.files.open_after_save.take()
                        && !self.open_choice_checked(next)
                    {
                        // (the save is done, as asked; the open is what did not happen)
                        self.status_line = format!("Your project is saved. {}", self.status_line);
                    }
                } else if self.files.close_after_save {
                    // the question again, for the changes saved nowhere yet
                    self.files.close_after_save = false;
                    self.files.close_prompt = true;
                    self.files.prompt_note = Some(note.into());
                } else if let Some(next) = self.files.open_after_save.take() {
                    self.files.open_prompt = Some(OpenPrompt::new(next));
                    self.files.prompt_note = Some(note.into());
                }
            }
            // changed or taken at the swap itself: nothing was replaced, ask again
            Err(rawdawg_project::PersistError::ReplaceTargetChanged(target)) if self.files.dialog == Some(FileDialog::SaveAs) => {
                self.files.error = None;
                super::save_as::ask_replace(self, target, true);
            }
            _ => {}
        }
        kept
    }

    /// What `leftovers` found in `folder` now, in the notice beside what other folders left.
    fn show_leftovers(&mut self, folder: &Path, found: Vec<rawdawg_project::replace::Leftover>) {
        self.files.leftovers.retain(|l| l.path.parent() != Some(folder));
        self.files.leftovers.extend(found);
    }

    /// Folders an interrupted Save As left where the project `requested` is (or was): beside a
    /// project folder, or beside the folder of a `project.json` or marker file. Also when the
    /// project is missing (an interrupted replace leaves its name empty): an open that fails is
    /// what sends the user looking. Shown to the user, who decides; never acted on.
    pub(crate) fn notice_leftovers(&mut self, requested: &Path) {
        let named = requested.file_name().and_then(|n| n.to_str());
        let in_project = matches!(named, Some(rawdawg_project::persist::PROJECT_FILE) | Some(rawdawg_project::persist::PROJECT_MARKER));
        let folder = if in_project { requested.parent().and_then(Path::parent) } else { requested.parent() };
        if let Some(folder) = folder.filter(|f| !f.as_os_str().is_empty()) {
            self.show_leftovers(folder, rawdawg_project::replace::leftovers(folder));
        }
    }

    /// The user's answer to the notice: each leftover becomes an ordinary project folder beside it.
    pub(crate) fn keep_leftovers_visible(&mut self) {
        let (mut kept, mut failed) = (Vec::new(), Vec::new());
        for l in std::mem::take(&mut self.files.leftovers) {
            match rawdawg_project::replace::keep_visible(&l) {
                Ok(p) => kept.push(p.display().to_string()),
                Err(e) => failed.push(e),
            }
        }
        self.status_line = match (kept.is_empty(), failed.is_empty()) {
            (false, true) => format!("Kept as project folders: {}", kept.join(", ")),
            (true, _) => format!("Could not keep them: {}", failed.join("; ")),
            (false, false) => format!("Kept as project folders: {}; not kept: {}", kept.join(", "), failed.join("; ")),
        };
    }

    /// Every frame: autosave when dirty and due; handle a close request while dirty.
    pub(crate) fn poll_project_files(&mut self, ctx: &egui::Context) {
        let kept = self.poll_save(ctx);
        // a never-saved project autosaves too (into its per-user folder); a copy open read-only
        // beside a running one does not write into that one's folder; nothing autosaves while a
        // Save As runs (it copies from the project's folder; every other save waits for it)
        if self.autosave_enabled
            && self.files.save_job.is_none()
            && self.files.read_only.is_none()
            && self.history.is_dirty()
            && self.files.last_autosave.is_none_or(|t| t.elapsed() >= AUTOSAVE_EVERY)
            && let Some(dir) = self.autosave_dir()
        {
            self.autosave_now(&dir);
        }
        self.guard_close(ctx, kept);
    }

    /// The one answer to the window system's close request this frame, given before the UI.
    /// While anything holds the close, every request is cancelled, a second click on the window's
    /// close button included: a Save As still writing (rawDAWg closes once it is done), a
    /// recording (nothing closes until its take is in), a preset save still running (rawDAWg
    /// closes once it is written), then unsaved project changes (the question decides). After the
    /// UI only a preset save started by it is added (`hold_close_for_new_preset_save`).
    fn guard_close(&mut self, ctx: &egui::Context, kept: bool) {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        // a Save As that ended this very frame with a copy kept for the user is said before
        // anything closes: a close request in the same frame is held back (the status line, the
        // error and the notice say where each copy is)
        if kept {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_taken_back = true;
            return;
        }
        // a Save As finishes first, its trash step included (stopping it halfway would leave its
        // folders for manual recovery); rawDAWg closes once it is done
        if self.files.save_job.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.files.close_after_save = true;
            self.status_line = "Saving… rawDAWg closes when the save is done".into();
            return;
        }
        // a recording session holds rawDAWg open until its take is in (a "Save and close" that
        // finished meanwhile included): nothing closes on a recording, and nothing waits to close
        // after it (this frame's close is answered; a preset save started later in the frame does
        // not take it up)
        if self.recording_blocks() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.files.closing = false;
            self.close_taken_back = true;
            return;
        }
        // a preset save finishes first too; rawDAWg closes once it is written
        if self.synth_panel.presets.save.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.synth_panel.presets.close_after_save = true;
            ctx.request_repaint();
            return;
        }
        // closing the main window gives up a Save As in progress first (also one "Save and
        // close" opened: asking again is the answer to a second close, not taking it back), and
        // an Open window
        if matches!(self.files.dialog, Some(FileDialog::SaveAs | FileDialog::Open)) {
            self.close_file_dialog();
        }
        if !self.files.closing {
            self.commit_deferred_edits();
        }
        // unsaved work waits for an answer: every close request is held back while it does (the
        // prompt being open already is no answer; Save or Discard is)
        if self.history.is_dirty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.files.close_prompt = true;
            ctx.request_repaint();
        }
    }

    /// After the UI: a Save pressed in this frame started its preset write after `guard_close`
    /// answered this frame's close request, and eframe decides the close after both; hold the
    /// close for that save too. Nothing else is decided again: a close the user took back in
    /// this frame (Don't close, Cancel, Escape) stays cancelled.
    pub(crate) fn hold_close_for_new_preset_save(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && !self.close_taken_back && self.synth_panel.presets.save.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.synth_panel.presets.close_after_save = true;
            ctx.request_repaint();
        }
    }

    /// The one place a close that waited for saves goes on (ADR 0016), at the end of each frame
    /// after the saves' answers and the frame's input: once no save it waited for (a project Save
    /// As, a preset save) is running, no question or Save As window it opened is open, and it is
    /// still asked for (an answer that needs the user took it back). The saves only report. The
    /// close then passes `guard_close` like any other, so unsaved changes are asked about.
    pub(crate) fn decide_close(&mut self, ctx: &egui::Context) {
        let after_save_as = self.files.close_after_save;
        if !after_save_as && !self.synth_panel.presets.close_after_save {
            return;
        }
        if self.files.save_job.is_some() || self.files.close_prompt || (after_save_as && self.files.dialog.is_some()) {
            return;
        }
        if self.synth_panel.presets.save.is_some() {
            // the Save As is done (its window with it): the close waits for the preset save alone,
            // whose answer is read at the end of the frame
            if after_save_as {
                self.files.close_after_save = false;
                self.synth_panel.presets.close_after_save = true;
            }
            return;
        }
        self.files.close_after_save = false;
        self.synth_panel.presets.close_after_save = false;
        // a Save As that ends a close has taken in the edits made while it wrote
        self.files.closing = after_save_as;
        ctx.send_viewport_cmd_to(egui::ViewportId::ROOT, egui::ViewportCommand::Close);
    }

    /// The user took the close back (Cancel or Escape on the unsaved-changes question, a Save As
    /// it opened, or the preset wait): forget every reason to close, so a save finishing later
    /// does not start the close again.
    pub(crate) fn keep_open(&mut self) {
        self.close_taken_back = true;
        self.files.close_prompt = false;
        self.files.close_after_save = false;
        self.synth_panel.presets.close_after_save = false;
    }

    /// A Save As ends without saving, or gives way to another dialog: when "Save and close"
    /// opened it, the close is taken back with it.
    fn forget_close_after_save(&mut self) {
        if std::mem::take(&mut self.files.close_after_save) {
            self.keep_open();
        }
    }

    /// The user closes the file dialog (Cancel, Escape, its window's close button): when "Save
    /// and close" opened its Save As, the close is taken back with it.
    pub(crate) fn cancel_file_dialog(&mut self) {
        if self.saving_blocks() {
            return;
        }
        let closing = self.files.close_after_save;
        self.close_file_dialog();
        if closing {
            self.keep_open();
        }
    }

    /// Close the file dialog (Save As without saving: rawDAWg stays open, nothing else opens).
    pub(crate) fn close_file_dialog(&mut self) {
        // a Save As that is writing is not given up halfway (from either window)
        if self.saving_blocks() {
            return;
        }
        // (a replace question ends with it: `show` lets go of the project it held)
        // the unsaved-changes question asked in the Open window ends with that window
        if self.files.dialog == Some(FileDialog::Open) {
            self.files.open_prompt = None;
            self.files.prompt_note = None;
        }
        self.files.dialog = None;
        self.files.close_after_save = false;
        self.files.open_after_save = None;
    }

    /// Another file dialog takes the Open window's place (possible only where that window is
    /// drawn inside the main window, which then is not held): the unsaved-changes question asked
    /// in the Open window ends with it, as when it is closed.
    pub(crate) fn leave_open_window(&mut self) {
        if self.files.dialog == Some(FileDialog::Open) {
            self.files.open_prompt = None;
            self.files.prompt_note = None;
        }
    }

    /// Commit what was held back while the project was held (controller changes, plugin windows'
    /// edits), now, instead of after their quiet time.
    pub(crate) fn commit_deferred_edits(&mut self) {
        self.commit_midi_changes(true);
        let pending: Vec<rawdawg_types::InstanceId> = self.plugin_editor_edits.keys().copied().collect();
        for id in pending {
            self.plugin_editor_edits.remove(&id);
            self.commit_plugin_state(id, "plugin window edit");
        }
    }

    /// A recording session is on ([`Self::recording_session`]): project persistence (Save,
    /// Save As, Open, New, Close) waits until the engine ended the recording and its take is
    /// committed (the two are exclusive; the take belongs to this project). Says so when it does.
    pub(crate) fn recording_blocks(&mut self) -> bool {
        if !self.recording_session() {
            return false;
        }
        // (a take that ended waits only for another edit's drag to end)
        self.status_line = if self.record.take.is_none() && self.record.audio.is_none() && !self.record.finished.is_empty() {
            "Finish the edit first: saving, opening and closing wait until the recording is in the project".into()
        } else {
            "Recording… stop recording first: saving, opening and closing wait until the take is in".into()
        };
        true
    }

    /// The piano roll's quantize preview is on: its result is shown in the project's notes but is
    /// no edit yet (Apply keeps it, Cancel takes it back), held in this project's history. Saving
    /// (in place, Save As), opening another project, a new one and recovering wait until it is
    /// applied or cancelled: no file would hold a preview, and none would carry it into the next
    /// project. Says so when it does. (Closing rawDAWg does not wait: the preview goes with it.)
    pub(crate) fn quantize_preview_blocks(&mut self) -> bool {
        if super::piano_roll::quantize_previewing(self) {
            self.status_line = "Apply or cancel the quantize preview first: saving and opening wait for it".into();
            true
        } else {
            false
        }
    }

    /// Saving or switching projects waits (`saving_blocks`, `recording_blocks`,
    /// `quantize_preview_blocks`): each says why.
    pub(crate) fn project_busy(&mut self) -> bool {
        self.saving_blocks() || self.recording_blocks() || self.quantize_preview_blocks()
    }

    /// A Save As is writing: closing it or switching projects waits until it is done (it copies
    /// from the open project's folder, and its result belongs to this project).
    pub(crate) fn saving_blocks(&mut self) -> bool {
        if self.files.save_job.is_some() {
            self.status_line = "Saving… wait until the save is done".into();
            true
        } else {
            false
        }
    }

    /// The project is held (a Save As writes it): media imports, recordings and other changes
    /// wait until the save is done. Says so when they do.
    /// An edit is open (a gesture: the quantize preview, a drag): an import's own edit would be
    /// refused until it ends (`History::apply`), so the import does not start, copies nothing
    /// into the project's folder, and says so.
    pub(crate) fn import_waits_for_an_edit(&mut self) -> bool {
        if self.history.gesture_active() {
            self.status_line = if super::piano_roll::quantize_previewing(self) {
                "Apply or cancel the quantize preview first: nothing was imported".into()
            } else {
                "Finish the edit first: nothing was imported".into()
            };
            true
        } else {
            false
        }
    }

    pub(crate) fn held_for_saving(&mut self) -> bool {
        if self.history.is_held() {
            self.status_line = "Saving… the project changes again once the save is done".into();
            true
        } else {
            false
        }
    }

    /// The Save As or the Open window is open in a window of its own: the main window waits
    /// for it (its editors take no input, typing plays nothing) as it does for a system dialog.
    pub(crate) fn file_window_blocks_main_window(&self, ctx: &egui::Context) -> bool {
        matches!(self.files.dialog, Some(FileDialog::SaveAs | FileDialog::Open)) && !ctx.embed_viewports()
    }

    /// The file window that is open in a window of its own, if one is.
    pub(crate) fn file_window_id(&self, ctx: &egui::Context) -> Option<egui::ViewportId> {
        match self.files.dialog.filter(|_| !ctx.embed_viewports())? {
            FileDialog::SaveAs => Some(super::save_as::viewport_id()),
            FileDialog::Open => Some(super::open_window::viewport_id()),
            FileDialog::New => None,
        }
    }

    pub(crate) fn autosave_now(&mut self, dir: &Path) {
        // a never-saved project's folder too: only while this window holds it
        if self.is_never_saved() && !self.files.lock.as_ref().is_some_and(|l| ProjectLock::read(dir).as_ref() == Some(&l.info)) {
            self.files.last_autosave = Some(Instant::now());
            self.files.last_autosave_note = Some(Err(format!("{}: this window does not hold that folder; use Save As to keep your work", dir.display())));
            return;
        }
        // (a folder that is gone: the autosave below fails and the File menu says so)
        self.project.revision = self.history.revision();
        self.files.last_autosave = Some(Instant::now());
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        // the committed project: an open gesture's preview (a drag, the quantize preview) is no
        // edit, and is never recovered as work (`History::committed`)
        let committed = self.history.committed(&self.project);
        self.files.last_autosave_note = Some(match rawdawg_project::autosave(dir, &committed).map_err(|e| e.to_string()) {
            Ok(p) => {
                // the ring prunes old files: keep the list to the ones still there
                self.files.session_autosaves.retain(|f| f.is_file());
                self.files.session_autosaves.push(p.clone());
                Ok((now, p))
            }
            Err(e) => Err(e),
        });
    }

    /// The File menu's autosave line: short ("Autosaved 2 min ago"), the file (or the error) on
    /// hover, and whether it failed.
    pub(crate) fn autosave_summary(&self) -> Option<(String, String, bool)> {
        self.files.last_autosave_note.as_ref().map(|n| match n {
            Ok((at, path)) => (format!("Autosaved {}", ago(*at)), path.display().to_string(), false),
            Err(e) => ("Autosave failed (hover for why)".to_owned(), e.clone(), true),
        })
    }

    /// Rename the project (one undo step); the name proposes export file names and titles MIDI files.
    pub(crate) fn rename_project(&mut self, name: &str) {
        let name = name.trim();
        if !name.is_empty() && name != self.project.name {
            self.apply(Command::RenameProject { name: name.to_owned() });
        }
    }

    /// Close the dialog window drawn on `layer`, if it is one Escape closes. The focus route and
    /// the window-order route of `close_top_dialog` both use this one set.
    fn close_dialog_layer(&mut self, layer: egui::LayerId) -> bool {
        if let Some(kind) = self.files.dialog
            && layer == file_dialog_layer_id(kind)
        {
            self.cancel_file_dialog();
            return true;
        }
        if self.files.rename.is_some() && layer == project_rename_layer_id() {
            self.files.rename = None;
            return true;
        }
        if self.mixer.has_rename() && layer == super::mixer::rename_window_layer_id() {
            self.mixer.close_rename();
            return true;
        }
        if self.show_settings && layer == egui::LayerId::new(egui::Order::Middle, egui::Id::unique("Settings")) {
            self.show_settings = false;
            return true;
        }
        if self.export.open && !self.export.running() && layer == egui::LayerId::new(egui::Order::Middle, egui::Id::unique("Export")) {
            self.export.open = false;
            return true;
        }
        false
    }

    /// Close the frontmost dialog (Escape): modal prompts first, then the dialog owning keyboard
    /// focus (any widget: text field or button), then the topmost open dialog window in egui's
    /// window order (file dialogs, renames, Settings, Export), then the add-effect search.
    pub(crate) fn close_top_dialog(&mut self, ctx: &egui::Context) -> bool {
        // the Save As or Open window is in front of everything in the main window
        if self.file_window_blocks_main_window(ctx) {
            self.cancel_file_dialog();
            return true;
        }
        if self.files.open_prompt.take().is_some() {
            return true;
        }
        // the unsaved-changes question, or a close waiting for a preset save: Escape is Cancel
        // ("Don't close"), for both
        if self.files.close_prompt || self.synth_panel.presets.close_after_save {
            self.keep_open();
            return true;
        }
        // Check whichever dialog window owns keyboard focus (recorded before Escape cleared focus
        // in begin_pass, covering text fields, buttons, and any other focusable control).
        if let Some(layer) = self.focused_layer
            && self.close_dialog_layer(layer)
        {
            self.focused_layer = None;
            return true;
        }
        // Next, egui's window order, front to back.
        let layers: Vec<egui::LayerId> = ctx.memory(|m| m.layer_ids().collect());
        for layer in layers.into_iter().rev() {
            if self.close_dialog_layer(layer) {
                return true;
            }
        }
        if self.files.dialog.is_some() {
            self.cancel_file_dialog();
            return true;
        }
        if self.files.rename.take().is_some() {
            return true;
        }
        if self.mixer.close_rename() {
            return true;
        }
        if self.show_settings {
            self.show_settings = false;
            return true;
        }
        // the add-effect search is a dialog only where it is drawn
        if self.mixer.add_open && self.editor_view == EditorView::Mixer {
            self.mixer.add_open = false;
            return true;
        }
        if self.export.open && !self.export.running() {
            self.export.open = false;
            return true;
        }
        false
    }

    /// Relink a missing asset: same content restores the file; different content replaces
    /// the asset and rewrites every reference (undoable).
    pub(crate) fn relink_asset(&mut self, id: &rawdawg_types::AssetId, source: &Path) {
        if self.import_waits_for_an_edit() {
            return;
        }
        if let Some(r) = &self.files.read_only {
            self.status_line = format!("Read-only: {r} — the file was not copied in");
            return;
        }
        let Some(dir) = self.working_dir() else { return };
        match rawdawg_project::assets::import_asset(&dir, source) {
            Ok(asset) if &asset.id == id => {
                self.assets.sync(self.project_path.clone(), &self.project);
                self.recompile();
                self.status_line = format!("Relinked {} (same content)", asset.source_name);
            }
            Ok(asset) => {
                let name = asset.source_name.clone();
                self.apply(Command::ReplaceAsset { old: id.clone(), new: asset });
                self.status_line = format!("Replaced the missing asset with {name} (different content; undoable)");
            }
            Err(e) => self.status_line = format!("Relink failed: {e}"),
        }
        self.files.relink = None;
    }

    pub(crate) fn asset_is_missing(&self, asset: &rawdawg_project::Asset) -> bool {
        match &self.project_path {
            Some(dir) => rawdawg_project::assets::asset_path(dir, asset).is_none_or(|p| !p.is_file()),
            None => true,
        }
    }
}

fn file_dialog_title(kind: FileDialog) -> &'static str {
    match kind {
        FileDialog::Open => "Open project",
        FileDialog::SaveAs => "Save project as",
        FileDialog::New => "New project",
    }
}

fn file_dialog_layer_id(kind: FileDialog) -> egui::LayerId {
    match kind {
        // drawn in the main window only where the backend cannot open the window of its own
        FileDialog::SaveAs => super::save_as::embedded_layer_id(),
        FileDialog::Open => super::open_window::embedded_layer_id(),
        FileDialog::New => egui::LayerId::new(egui::Order::Middle, egui::Id::unique(file_dialog_title(kind))),
    }
}

fn file_dialog_field_id(kind: FileDialog) -> egui::Id {
    match kind {
        FileDialog::SaveAs => super::save_as::name_field_id(),
        FileDialog::Open => super::open_window::field_id(),
        FileDialog::New => egui::Id::unique(("file-dialog-path", file_dialog_title(kind))),
    }
}

fn project_rename_layer_id() -> egui::LayerId {
    egui::LayerId::new(egui::Order::Middle, egui::Id::unique("Rename project"))
}

fn project_rename_field_id() -> egui::Id {
    egui::Id::unique("project-rename-field")
}

pub(crate) fn show(app: &mut App, ctx: &egui::Context) {
    // a prompt's note belongs to that prompt
    if app.files.open_prompt.is_none() && !app.files.close_prompt {
        app.files.prompt_note = None;
    }
    // "Save and close" belongs to the Save As it opened: leaving that for another dialog (New,
    // Open) forgets it, or a later ordinary Save As would quit
    if !matches!(app.files.dialog, Some(FileDialog::SaveAs)) {
        app.forget_close_after_save();
        app.files.open_after_save = None;
        // a replace question ends with its window (and lets go of the project it held), and so
        // do the checks it had running
        app.files.save_as.forget_checks();
    }
    if !matches!(app.files.dialog, Some(FileDialog::Open)) {
        app.files.open.forget_checks();
    }
    // ---- file dialogs (dark: Save As and Open in windows of their own, New in the main window)
    let just_opened = (app.files.dialog != app.files.shown_dialog).then_some(());
    app.files.shown_dialog = app.files.dialog;
    let rename_just_opened = app.files.rename.is_some() && !app.files.shown_rename;
    app.files.shown_rename = app.files.rename.is_some();
    if app.files.dialog == Some(FileDialog::SaveAs) {
        let field_id = file_dialog_field_id(FileDialog::SaveAs);
        if just_opened.is_some()
            && let Some(mut state) = egui::TextEdit::load_state(ctx, field_id)
        {
            state.clear_undoer();
            state.store(ctx, field_id);
        }
        super::save_as::show(app, ctx, just_opened.is_some());
        if app.file_window_blocks_main_window(ctx) {
            super::save_as::main_window_waits(app, ctx);
        }
    } else if app.files.dialog == Some(FileDialog::Open) {
        let field_id = file_dialog_field_id(FileDialog::Open);
        if just_opened.is_some()
            && let Some(mut state) = egui::TextEdit::load_state(ctx, field_id)
        {
            state.clear_undoer();
            state.store(ctx, field_id);
        }
        let asked = super::open_window::show(app, ctx, just_opened.is_some());
        // the main window's answer of this frame first: **Cancel Open** wins over an open the
        // window asked for in the same frame (a lookup that answered just then)
        let cancelled = app.file_window_blocks_main_window(ctx) && super::open_window::main_window_waits(app, ctx);
        if let Some(action) = asked.filter(|_| !cancelled) {
            super::open_window::apply(app, action);
        }
    } else if let Some(kind) = app.files.dialog {
        let title = file_dialog_title(kind);
        let field_id = file_dialog_field_id(kind);
        if just_opened.is_some()
            && let Some(mut state) = egui::TextEdit::load_state(ctx, field_id)
        {
            state.clear_undoer();
            state.store(ctx, field_id);
        }
        let mut open = true;
        egui::Window::new(title).id(file_dialog_layer_id(kind).id).open(&mut open).collapsible(false).resizable(true).default_size([520.0, 300.0]).show(ctx, |ui| {
            match kind {
                FileDialog::New => {
                    // no Enter here: it throws the unsaved changes away, so only a click does
                    ui.label("Start a new empty project? Unsaved changes in the current project will be lost.");
                    ui.horizontal(|ui| {
                        if ui.button("New project").clicked() {
                            app.new_project();
                            app.files.dialog = None;
                        }
                        if ui.button("Cancel").clicked() {
                            app.files.dialog = None;
                        }
                    });
                }
                // drawn in a window of its own (save_as.rs)
                FileDialog::SaveAs => {}
                // drawn in a window of its own (open_window.rs)
                FileDialog::Open => {}
            }
            if let Some(e) = &app.files.error {
                ui.colored_label(theme::ERROR, e);
            }
        });
        if !open {
            app.files.dialog = None;
            app.forget_close_after_save();
            app.files.open_after_save = None;
        }
    }
    // ---- recovery offer (another of never-saved projects may follow once this one is answered)
    if app.files.recovery.is_empty() && std::mem::take(&mut app.files.unsaved_offer_pending) {
        app.offer_unsaved_recovery();
    }
    if !app.files.recovery.is_empty() {
        let mut keep_saved = false;
        let mut recover: Option<RecoveryCandidate> = None;
        let mut discard = false;
        let mut compare_index: Option<usize> = None;
        let mut pick: Option<usize> = None;
        let mut listen: Option<bool> = None;
        let unsaved = app.files.recovery_unsaved;
        let title = if unsaved { "Recover a project that was never saved?" } else { "Recover unsaved changes?" };
        egui::Window::new(title).collapsible(false).resizable(false).show(ctx, |ui| {
            let selected = app.files.recovery_selected.min(app.files.recovery.len() - 1);
            let c = app.files.recovery[selected].clone();
            let label = |i: usize, r: &RecoveryCandidate| match app.files.recovery_labels.get(i).filter(|_| unsaved) {
                Some(l) => format!("{l} · {}", ago(r.saved_unix_ms)),
                None => format!("{} (revision {})", ago(r.saved_unix_ms), r.revision),
            };
            ui.label(if unsaved {
                format!(
                    "rawDAWg did not close normally: {} never saved, last autosaved {}. Recover one (then Save As to keep it), leave them for the next start, or discard the chosen one.",
                    if app.files.recovery.len() == 1 { "a project was".to_owned() } else { format!("{} projects were", app.files.recovery.len()) },
                    ago(c.saved_unix_ms)
                )
            } else {
                format!(
                    "rawDAWg did not close normally: an autosave from {} has changes that are not in the saved project ({} autosave(s)). Compare them, recover it, keep the saved version, or discard the autosaves.",
                    ago(c.saved_unix_ms),
                    app.files.recovery.len()
                )
            });
            if app.files.recovery.len() > 1 || unsaved {
                egui::ComboBox::from_id_salt("recovery-candidate").width(420.0).selected_text(label(selected, &c)).show_ui(ui, |ui| {
                    for (i, r) in app.files.recovery.iter().enumerate() {
                        if ui.selectable_label(i == selected, label(i, r)).clicked() {
                            pick = Some(i);
                        }
                    }
                });
            }
            // comparing a never-saved project with the current one says nothing useful
            match &app.files.compare {
                None if unsaved => {}
                None => {
                    if ui.button("Compare").on_hover_text("What the autosave changes, and listen to either version before choosing").clicked() {
                        compare_index = Some(selected);
                    }
                }
                Some(cmp) => {
                    ui.separator();
                    if cmp.changes.is_empty() {
                        ui.label(egui::RichText::new("No difference from the current project.").color(theme::TEXT_SECONDARY));
                    } else {
                        ui.label(egui::RichText::new("The autosave, compared with the current project:").strong());
                        egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                            for line in &cmp.changes {
                                ui.label(format!("• {line}"));
                            }
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.label("Listen to");
                        if ui.selectable_label(!cmp.listen_autosave, "Saved").on_hover_text("The project as it is now (the saved version plus any edits since opening)").clicked() {
                            listen = Some(false);
                        }
                        if ui.selectable_label(cmp.listen_autosave, "Autosave").clicked() {
                            listen = Some(true);
                        }
                        ui.label(egui::RichText::new("(Play/Stop as usual; nothing is changed until you choose)").small().color(theme::TEXT_SECONDARY));
                    });
                    // said before listening: one live instance of a third-party plugin serves
                    // both versions (review 6186630301)
                    if keeps_live_plugins(&app.project, &cmp.autosave) {
                        ui.label(
                            egui::RichText::new("Third-party plugins your project has play the autosave with their settings in your project now, not with the autosave's.")
                                .small()
                                .color(theme::TEXT_SECONDARY),
                        );
                    }
                    ui.separator();
                }
            }
            if app.files.recover_confirm {
                ui.colored_label(theme::WARNING, "The current project has unsaved changes: recovering replaces them.");
            }
            ui.horizontal(|ui| {
                let recover_label = if app.files.recover_confirm { "Replace my changes and recover" } else { "Recover" };
                if ui.button(recover_label).clicked() {
                    // edits made while this offer was open are not replaced without asking (also
                    // ones a controller or a plugin window has not handed in yet)
                    app.commit_deferred_edits();
                    if app.history.is_dirty() && !app.files.recover_confirm {
                        app.files.recover_confirm = true;
                    } else {
                        recover = Some(c.clone());
                    }
                }
                if ui.button(if unsaved { "Not now (ask at the next start)" } else { "Keep saved version (keep autosaves)" }).clicked() {
                    keep_saved = true;
                }
                if ui.button(if unsaved { "Discard this project" } else { "Discard autosaves" }).clicked() {
                    discard = true;
                }
            });
        });
        if let Some(i) = pick {
            app.files.recovery_selected = i;
            app.files.recover_confirm = false;
            if app.files.compare.is_some() {
                app.compare_recovery(i);
            }
        }
        if let Some(i) = compare_index {
            app.compare_recovery(i);
        }
        if let Some(l) = listen {
            app.listen_to_autosave(l);
        }
        if let Some(c) = recover {
            app.recover_from(&c);
        } else if keep_saved {
            app.end_compare();
            app.files.recovery.clear();
            app.files.recover_confirm = false;
        } else if discard {
            app.discard_recovery();
        }
        if app.files.recovery.is_empty() {
            app.files.recovery_unsaved = false;
            app.files.recovery_labels.clear();
        }
    }
    // ---- folders an interrupted Save As left (never moved or deleted on their own)
    if !app.files.leftovers.is_empty() {
        let (mut keep, mut later) = (false, false);
        egui::Window::new("Left over from an interrupted Save As").collapsible(false).resizable(false).show(ctx, |ui| {
            ui.label("A Save As in this folder did not finish. rawDAWg has not moved or deleted anything; these folders are still there:");
            for l in &app.files.leftovers {
                let what = match l.kind {
                    rawdawg_project::replace::LeftoverKind::NewCopy => "a new copy that was never put in place",
                    rawdawg_project::replace::LeftoverKind::MovedAside => "a project moved aside to be replaced",
                };
                ui.label(format!("“{}”, {what}: {}", l.name.as_deref().unwrap_or("a project that does not read"), l.path.display()));
            }
            ui.label("Keep them as ordinary project folders beside it, to open, compare or delete them yourself.");
            ui.horizontal(|ui| {
                keep = ui.button("Keep as project folders").clicked();
                later = ui.button("Not now").clicked();
            });
        });
        if keep {
            app.keep_leftovers_visible();
        } else if later {
            app.files.leftovers.clear();
        }
    }
    // ---- read-only banner
    if let Some(r) = app.files.read_only.clone().filter(|r| app.files.read_only_seen.as_ref() != Some(r)) {
        egui::Window::new("Project is open elsewhere").collapsible(false).resizable(false).show(ctx, |ui| {
            ui.label(format!("{r}. You can look and edit, but saving is refused so the other copy is not overwritten."));
            ui.horizontal(|ui| {
                if ui.button("Take over the lock").clicked() {
                    app.take_over_lock();
                }
                if ui.button("Stay read-only").clicked() {
                    app.files.read_only_seen = Some(r.clone());
                }
            });
        });
    }
    // ---- a close waiting for a preset save
    super::presets::close_wait_window(app, ctx);
    // ---- unsaved changes on close
    /// A prompt's answer waits while a recording session is on (it may have started while the
    /// prompt was open): the prompt stays, saying why.
    fn prompt_waits_for_recording(app: &mut App) -> bool {
        let waits = app.recording_blocks();
        if waits {
            app.files.prompt_note = Some(app.status_line.clone());
        }
        waits
    }
    if app.files.close_prompt {
        egui::Window::new("Unsaved changes").collapsible(false).resizable(false).show(ctx, |ui| {
            ui.label("Save the project before closing?");
            ui.horizontal(|ui| {
                // a recording that started while the prompt was open: nothing is saved, given
                // up or closed until it is in (checked before anything is changed)
                if ui.button("Save and close").clicked() && !prompt_waits_for_recording(app) {
                    app.save_project_checked();
                    app.files.close_prompt = false;
                    if !app.history.is_dirty() {
                        app.files.closing = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    } else if app.files.dialog == Some(FileDialog::SaveAs) {
                        // a never-saved project: close once Save As succeeds
                        app.files.close_after_save = true;
                    } else {
                        // not saved (read-only, or the save failed): stay, and say why
                        app.files.close_prompt = true;
                        app.files.prompt_note = Some(app.status_line.clone());
                    }
                }
                if ui.button("Discard and close").clicked() && !prompt_waits_for_recording(app) {
                    app.give_up_session_work();
                    app.history.mark_saved();
                    app.files.close_prompt = false;
                    app.files.closing = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.button("Cancel").clicked() {
                    app.keep_open();
                }
            });
            if let Some(n) = &app.files.prompt_note {
                ui.colored_label(theme::WARNING, n);
            }
        });
    }
    // ---- unsaved changes before opening another project (asked in the Open window while the
    // choice is made there)
    if let Some(next) = app.files.open_prompt.as_ref().map(|p| p.choice.clone()).filter(|_| app.files.dialog != Some(FileDialog::Open)) {
        let name = next.file_name().map_or_else(|| next.display().to_string(), |n| n.to_string_lossy().into_owned());
        egui::Window::new("Unsaved changes").id(egui::Id::unique("open-unsaved-prompt")).collapsible(false).resizable(false).show(ctx, |ui| {
            ui.label(format!("Save the current project before opening {name}?"));
            // the rule of the Open window's question (and of Save As's Replace): Cancel has the
            // keyboard; the two answers that leave the project take only a deliberate act (a
            // click, Space on the button, an accessibility tool's click), and only a moment
            // after this question appeared (its own moment: a question that replaced another
            // one on screen waits again); Enter on them answers no
            let (ready, focus) = app.files.open_prompt.as_mut().map_or((false, false), |p| p.arming(ui));
            let mut cancel = false;
            ui.horizontal(|ui| {
                let save = ui.add_enabled(ready, egui::Button::new("Save and open"));
                match super::file_window::answered(ui, &save, ready) {
                    // a recording that started while the prompt was open: nothing is saved or
                    // opened until it is in (checked before anything is changed)
                    super::file_window::Answered::Chosen => {
                        if !prompt_waits_for_recording(app) {
                            app.save_and_open(next.clone());
                        }
                    }
                    super::file_window::Answered::Declined => cancel = true,
                    super::file_window::Answered::No => {}
                }
                // the current work goes only once the other project opened (see open_choice_checked)
                let discard = ui.add_enabled(ready, egui::Button::new("Discard and open"));
                match super::file_window::answered(ui, &discard, ready) {
                    super::file_window::Answered::Chosen => {
                        if !app.open_choice_checked(next.clone()) {
                            // asked again, with the reason: a question to read again
                            app.files.open_prompt = Some(OpenPrompt::new(next.clone()));
                            app.files.prompt_note = Some(app.status_line.clone());
                        }
                    }
                    super::file_window::Answered::Declined => cancel = true,
                    super::file_window::Answered::No => {}
                }
                let no = ui.button("Cancel");
                if focus {
                    no.request_focus();
                }
                cancel |= no.clicked();
            });
            if cancel {
                app.files.open_prompt = None;
            }
            if let Some(n) = &app.files.prompt_note {
                ui.colored_label(theme::WARNING, n);
            }
        });
    }
    // ---- rename the project
    if let Some(mut name) = app.files.rename.clone() {
        let field_id = project_rename_field_id();
        if rename_just_opened && let Some(mut state) = egui::TextEdit::load_state(ctx, field_id) {
            state.clear_undoer();
            state.store(ctx, field_id);
        }
        let mut open = true;
        let mut done = false;
        let takes_keys = app.main_window_takes_keys(ctx);
        egui::Window::new("Rename project").id(project_rename_layer_id().id).open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
            ui.label("The name proposes export file names and titles exported MIDI files.");
            let field = ui.add(egui::TextEdit::singleline(&mut name).id(field_id).desired_width(320.0));
            if std::mem::take(&mut app.files.focus_rename) {
                field.request_focus();
            }
            // Enter in the field (still holding the keyboard, or just giving it up to that
            // Enter), only while the main window takes keys and only from a field the user left:
            // a loss of the keyboard a file window caused is no Enter's (`field_left_by_the_user`)
            let left = app.suspended_fields.left_by_the_user(takes_keys, &field);
            let enter = !rename_just_opened && takes_keys && ui.input(|i| i.key_pressed(egui::Key::Enter)) && (left || field.has_focus());
            ui.horizontal(|ui| {
                if ui.button("Rename").clicked() || enter {
                    app.rename_project(&name);
                    done = true;
                }
                if ui.button("Cancel").clicked() {
                    done = true;
                }
            });
        });
        app.files.rename = if done || !open { None } else { Some(name) };
    }
    // ---- relink
    if let Some((id, mut path)) = app.files.relink.clone() {
        let name = app.project.assets.iter().find(|a| a.id == id).map(|a| a.source_name.clone()).unwrap_or_default();
        let mut open = true;
        egui::Window::new("Relink asset").open(&mut open).collapsible(false).show(ctx, |ui| {
            ui.label(format!("“{name}” is missing. Pick the file (same content restores it; different content replaces it everywhere, undoable):"));
            if ui.add(egui::TextEdit::singleline(&mut path).hint_text("/path/to/file.wav").desired_width(f32::INFINITY)).changed() {
                app.files.relink = Some((id.clone(), path.clone()));
            }
            if ui.button("Relink").clicked() && !path.trim().is_empty() {
                let p = PathBuf::from(path.trim());
                app.relink_asset(&id, &p);
            }
        });
        if !open {
            app.files.relink = None;
        }
    }
}

/// One line for an offered never-saved project: its name and what it holds.
fn summary(p: &Project) -> String {
    let notes: usize = p.patterns.iter().flat_map(|pat| pat.lanes.iter()).map(|l| l.notes.len()).sum();
    let plural = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    format!("{} — {}, {}, {}", p.name, plural(p.channels.len(), "channel"), plural(notes, "note"), plural(p.clips.len(), "clip"))
}

/// Every autosave file in a project folder.
fn autosave_paths(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir.join(rawdawg_project::persist::AUTOSAVE_DIR))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect()
}

/// "3 min ago" for a unix-millisecond time stamp.
fn ago(unix_ms: u64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(unix_ms);
    let s = now.saturating_sub(unix_ms) / 1000;
    match s {
        0..=59 => format!("{s} s ago"),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86_400),
    }
}
