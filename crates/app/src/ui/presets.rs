//! Preset browser (SYN-08): factory presets by character, user presets in the
//! per-user data dir, audition on click (live preview), save / rename /
//! favorite, import/export as `.rawdawgpreset`.

use super::synth_panel::AuditionSource;
use super::{App, EditorView};
use crate::theme;
use rawdawg_project::{Command, PresetRef};
use rawdawg_synthesizer::Patch;
use rawdawg_synthesizer::presets::{Character, factory_presets};
use rawdawg_types::{InstanceId, PresetId};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

pub(crate) struct UserPreset {
    pub path: PathBuf,
    pub name: String,
    /// The file name, shown as a badge beside the name when another user preset has the same
    /// name (saved before names had to be unique, or copied into the folder). Kept apart from
    /// the name, so no preset name can look like a name with its badge.
    pub file_badge: Option<String>,
    pub character: String,
    pub patch: Patch,
    /// The manifest's preset id: what a link to this preset names (ADR 0016).
    pub preset_id: PresetId,
    /// The preset's revision when it was read, from the same read as `patch`.
    pub revision: String,
    /// The fingerprint of `patch` (`sound_print`), taken on the library thread.
    pub print: Option<SoundPrint>,
}

impl UserPreset {
    /// The link a Load of this preset records: this file, at the revision of the listed sound.
    /// `None` for a file name that is not valid Unicode, which a link cannot name exactly.
    pub(crate) fn link(&self) -> Option<PresetRef> {
        Some(PresetRef { preset_id: self.preset_id, name: self.name.clone(), file: exact_file_name(&self.path)?.to_owned(), revision: self.revision.clone() })
    }
}

/// The file name of `path` exactly, or `None` when it is not valid Unicode (a lossy conversion
/// could make two different names equal).
fn exact_file_name(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()
}

/// What tells two sounds apart without keeping them (ADR 0016): the fingerprint of a patch's
/// state with its name (the preset's label) left out, so equal sounds have equal prints.
pub(crate) type SoundPrint = [u8; 32];

/// The [`SoundPrint`] of `patch`; `None` if it cannot be written (never for a valid patch).
pub(crate) fn sound_print(patch: &Patch) -> Option<SoundPrint> {
    if patch.name.is_empty() {
        return rawdawg_project::preset::state_fingerprint(patch);
    }
    let mut unnamed = patch.clone();
    unnamed.name.clear();
    rawdawg_project::preset::state_fingerprint(&unnamed)
}

/// Whether `path` is the file a link names: exactly its file name, compared without any lossy
/// conversion (ADR 0016). Nothing else identifies the file: a copy carrying the same id and
/// content is another preset.
fn is_linked_file(path: &Path, link: &PresetRef) -> bool {
    path.file_name() == Some(std::ffi::OsStr::new(&link.file))
}

/// A preset a save wrote.
#[derive(Debug, PartialEq)]
pub(crate) struct SavedPreset {
    pub path: PathBuf,
    pub preset_id: PresetId,
    pub name: String,
    /// The revision written (`manifest_revision` of its manifest).
    pub revision: String,
    /// The print of the sound written: what the instrument is unchanged against from now on.
    pub print: Option<SoundPrint>,
}

/// What a save on the library thread came to.
#[derive(Debug, PartialEq)]
pub(crate) enum SaveOutcome {
    Saved(SavedPreset),
    /// Save as: a factory preset or a preset in the folder already has the name; nothing was
    /// written.
    Taken,
    /// Save into: the file is not the revision the sound came from (it changed elsewhere):
    /// `revision` is what it is now. Nothing was written.
    Changed {
        revision: String,
    },
    /// Save into: no file of the link's name carrying its id is in the folder (deleted, renamed,
    /// or replaced by another preset). Nothing was written.
    Gone,
    /// Cancelled (closing the app) before anything was written.
    Cancelled,
    Failed(String),
}

/// What a running save does, and for which instrument.
#[derive(Clone, Debug)]
pub(crate) enum SaveKind {
    /// Save as preset: a new preset, linked to `instance` once written (owner decision 4), if the
    /// instrument still has the link it had when the save started (`linked_before`): a preset
    /// loaded while the save waited is not replaced by it.
    New { instance: InstanceId, linked_before: Option<PresetRef> },
    /// Save preset: the sound into the preset `link` names (the instrument's link when the save
    /// started; its revision advances on the instrument only if it still has that link).
    Into { instance: InstanceId, link: PresetRef },
}

/// The row under the preset header that a Save preset opens.
#[derive(Clone, Debug)]
pub(crate) enum ConfirmRow {
    /// "Replace the sound saved in 👤 … with this one?", with why the last try failed, if it did.
    Replace { instance: InstanceId, link: PresetRef, error: Option<String> },
    /// The preset changed elsewhere since it was loaded (`found`: its revision now).
    Changed { instance: InstanceId, link: PresetRef, found: String },
    /// The preset cannot be saved into (its file is gone): why.
    Missing { instance: InstanceId, why: String },
}

impl ConfirmRow {
    fn instance(&self) -> InstanceId {
        match self {
            ConfirmRow::Replace { instance, .. } | ConfirmRow::Changed { instance, .. } | ConfirmRow::Missing { instance, .. } => *instance,
        }
    }
}

/// Where a save stands, shared by the app and the save thread: it may be cancelled only while
/// it is waiting, and once it starts writing it is never cancelled (the app waits for it).
#[derive(Clone, Default)]
pub(crate) struct SaveTicket(Arc<AtomicU8>);

const WAITING: u8 = 0;
const WRITING: u8 = 1;
const CANCELLED: u8 = 2;

impl SaveTicket {
    /// Cancel a save that has not started writing; false when it has (it then completes).
    pub(crate) fn cancel(&self) -> bool {
        self.0.compare_exchange(WAITING, CANCELLED, Ordering::AcqRel, Ordering::Acquire).is_ok() || self.0.load(Ordering::Acquire) == CANCELLED
    }

    /// The save thread, right before writing: false when the save was cancelled.
    fn start_writing(&self) -> bool {
        self.0.compare_exchange(WAITING, WRITING, Ordering::AcqRel, Ordering::Acquire).is_ok()
    }

    #[cfg(test)]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == CANCELLED
    }
}

/// A library read: the presets that can be offered, and why some files could not be read.
pub(crate) type Library = (Vec<UserPreset>, Option<String>);

/// Reads the user preset library on the library thread.
#[derive(Clone)]
pub(crate) struct LibraryReader(pub Arc<dyn Fn(&Path) -> Library + Send + Sync>);

impl Default for LibraryReader {
    fn default() -> Self {
        Self(Arc::new(read_library))
    }
}

/// A save running on its own thread.
pub(crate) struct PendingSave {
    pub name: String,
    pub rx: Receiver<SaveOutcome>,
    pub ticket: SaveTicket,
    pub kind: SaveKind,
    /// The project session it was started in (`App::session`): its answer changes nothing in
    /// another project opened meanwhile (the preset file is written all the same).
    pub session: u64,
    /// How many times the instrument's preset link had been set when it started
    /// (`History::preset_link_sets`): a load meanwhile (even a factory one, which leaves no link)
    /// replaced the sound's source, and the answer does not link it.
    pub link_sets: u64,
}

/// What a finished save changes in the instrument's link, at the first frame the project takes
/// edits (no slider gesture, no Save As holding it): only in the project session the save was
/// started in, and only if the instrument still has the link `expected`.
#[derive(Clone, Debug)]
pub(crate) struct AfterSave {
    pub session: u64,
    /// `PendingSave::link_sets`: the instrument is linked only if its link was not set since.
    pub link_sets: u64,
    pub instance: InstanceId,
    pub expected: Option<PresetRef>,
    pub link: PresetRef,
    /// Save as preset's new link is a step of its own (undoable). Save preset's advanced
    /// revision is not: the file write cannot be undone, and undoing to before it must not hide
    /// the change from a save. It is still a project change (a new revision), so a project save
    /// of an earlier revision leaves the project unsaved.
    pub undoable: bool,
}

#[derive(Default)]
pub(crate) struct PresetBrowserState {
    pub search: String,
    pub character: Option<Character>,
    pub favorites_only: bool,
    /// Folder of the user's presets (`None`: this system has no per-user data folder).
    pub dir: Option<PathBuf>,
    pub user: Vec<UserPreset>,
    pub scanned: bool,
    pub save_name: String,
    pub save_character: usize,
    pub show_save: bool,
    /// Why the last Save was refused; shown under the name until the name changes.
    pub save_error: Option<String>,
    pub import_path: String,
    pub export_path: String,
    /// The library read in progress (off the UI thread); the list shown is the previous one.
    /// One at a time: every archive is read whole, so reads are not stacked up.
    pub scan_rx: Option<Receiver<Library>>,
    /// The library was asked to be read again while a read ran (Rescan, a published save): one
    /// more read follows it, so what changed meanwhile is listed.
    pub rescan_after: bool,
    /// What reads the library on its thread (`read_library`; tests hold a read in flight).
    pub reader: LibraryReader,
    /// Why the last library read is incomplete (shown under the list).
    pub library_error: Option<String>,
    /// The save in progress (off the UI thread). The app polls it every frame, whichever
    /// editor is shown; the save row is held and closing the app waits until it answers.
    pub save: Option<PendingSave>,
    /// The window was asked to close while a save ran: it closes when the save is written.
    pub close_after_save: bool,
    /// A library read has completed (until then a link cannot be told to be gone).
    pub listed: bool,
    /// The print of the sound of each preset revision this window has read or written
    /// (revision → print; 32 bytes each, never the sound). An instrument is unchanged when its
    /// sound's print is its link's revision's: never compared with a newer listing, which another
    /// window's save may have changed (ADR 0016).
    pub prints: HashMap<String, SoundPrint>,
    /// The print of the instrument sound last compared, with that sound: worked out again only
    /// when the sound changes (a large wavetable is not hashed every frame).
    pub sound_print_memo: Option<(InstanceId, Patch, Option<SoundPrint>)>,
    /// The Save preset row (the question before replacing, or an answer that needs one), and the
    /// project session it was opened in (another project open now does not show it).
    pub confirm: Option<ConfirmRow>,
    pub confirm_session: u64,
    /// Link changes of finished saves, in the order the saves finished (`settle_saved_presets`).
    pub after_save: Vec<AfterSave>,
}

/// Shown when a save would give a second preset the same name.
pub(crate) const DUPLICATE_NAME: &str = "A preset with this name already exists.";

pub(crate) fn user_preset_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", rawdawg_types::PACKAGE_NAME).map(|d| d.data_dir().join("presets"))
}

/// The preset name field of the save row.
pub(crate) fn save_name_id() -> egui::Id {
    egui::Id::unique("preset-save-name")
}

/// The form in which preset names are compared: letter case and extra spaces do not make two
/// names different (they would look alike in the browser, and on Windows their files collide).
/// Case is removed by full Unicode case folding, not lowercasing: lowercase keeps "ς" apart from
/// "σ" (the lowercase of "Σ") and "ß" apart from "ss", though both pairs differ only in case.
pub(crate) fn name_key(name: &str) -> String {
    unicase::UniCase::new(name.split_whitespace().collect::<Vec<_>>().join(" ")).to_folded_case()
}

/// Write a preset file at a path the user chose (Export, rack and effect presets), never into the
/// user preset library `library`: only Save as preset writes there (under the folder's lock,
/// after the name check, never over another file), and these writers could add a second preset
/// of a taken name or replace one. The check is made where the file will really be written
/// (`write_preset_outside`), also when the library or a folder on the way is still to be created.
pub(crate) fn write_preset_file(
    library: Option<&Path>,
    path: &Path,
    manifest: &rawdawg_project::preset::PresetManifest,
    assets: &[(String, Vec<u8>)],
) -> Result<(), rawdawg_project::preset::PresetError> {
    match library {
        Some(library) => rawdawg_project::preset::write_preset_outside(path, manifest, assets, library),
        None => rawdawg_project::preset::write_preset(path, manifest, assets),
    }
}

/// The effects of a rack preset, ready to add to a mixer channel, or why they cannot be. A
/// native effect this version does not have is refused here: in the project it would stop the
/// whole song from playing (a plugin that is not available is a stand-in instead).
pub(crate) fn rack_inserts(file: &rawdawg_project::preset::PresetFile) -> Result<Vec<rawdawg_project::Instance>, String> {
    let inserts = file.rack_inserts().map_err(|e| e.to_string())?;
    match inserts.iter().find(|i| i.format == rawdawg_project::PluginFormat::Native && rawdawg_effects::info(i.type_id.as_str()).is_none()) {
        Some(unknown) => Err(format!("it has an effect this version does not know ({})", unknown.type_id.as_str())),
        None => Ok(inserts),
    }
}

/// The `.rawdawgpreset` files in `dir`, sorted; an error when the folder cannot be listed.
fn preset_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
    let mut files = Vec::new();
    for entry in rd {
        let path = entry.map_err(|e| format!("cannot list {}: {e}", dir.display()))?.path();
        if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e == "rawdawgpreset") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Read the user preset library for the browser (runs on the library thread). Each archive is
/// read and validated whole, as Import reads it (entries, sizes, every embedded asset against its
/// manifest hash), so the browser holds only the patches that passed: preview and Load play
/// exactly what was validated. What cannot be read is left out and reported. (The save's name
/// check reads manifests only: a preset whose archive is broken still holds its name.)
pub(crate) fn read_library(dir: &Path) -> Library {
    let files = match preset_files(dir) {
        Ok(f) => f,
        // a folder not created yet holds no presets
        Err(_) if !dir.exists() => return (Vec::new(), None),
        Err(e) => return (Vec::new(), Some(e)),
    };
    let mut unreadable = Vec::new();
    let mut user = Vec::new();
    for path in files {
        match rawdawg_project::preset::read_preset(&path).map(|p| (p.manifest, p.revision)) {
            Ok((m, revision)) if m.type_id == rawdawg_synthesizer::TYPE_ID => match Patch::from_json(&serde_json::to_vec(&m.state).unwrap_or_default()) {
                Ok(patch) => {
                    let print = sound_print(&patch);
                    user.push(UserPreset {
                        path,
                        name: m.name,
                        file_badge: None,
                        character: m.tags.first().cloned().unwrap_or_default(),
                        patch,
                        preset_id: m.preset_id,
                        revision,
                        print,
                    })
                }
                // a sound that cannot be decoded is reported like a damaged archive (Import
                // refuses it too); its readable name stays taken for saving
                Err(e) => {
                    log::warn!("skipping preset {}: its sound cannot be read: {e}", path.display());
                    unreadable.push(path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default());
                }
            },
            Ok(_) => {}
            Err(e) => {
                log::warn!("skipping preset {}: {e}", path.display());
                unreadable.push(path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default());
            }
        }
    }
    // presets that share a name are told apart by their file names (the files always differ)
    let mut uses: HashMap<String, usize> = HashMap::new();
    for p in &user {
        *uses.entry(name_key(&p.name)).or_default() += 1;
    }
    for p in &mut user {
        if uses[&name_key(&p.name)] > 1 {
            p.file_badge = p.path.file_name().map(|f| f.to_string_lossy().into_owned());
        }
    }
    let error = (!unreadable.is_empty()).then(|| format!("Could not read {}", unreadable.join(", ")));
    (user, error)
}

/// Whether a synth preset in `dir` has the name `key` (`name_key`). Unlike the browser's list,
/// this is the guard of a save: a folder or a preset file that cannot be read is an error,
/// since its name could be the one being saved.
/// A readable preset with the name settles it (`Ok(true)`) even when other files cannot be
/// read; without one, the first read error is returned.
fn name_in_folder(dir: &Path, key: &str) -> Result<bool, String> {
    let mut unreadable = None;
    for path in preset_files(dir)? {
        match rawdawg_project::preset::read_preset_manifest(&path) {
            Ok(m) if m.type_id == rawdawg_synthesizer::TYPE_ID && name_key(&m.name) == key => return Ok(true),
            Ok(_) => {}
            Err(e) => {
                unreadable.get_or_insert_with(|| format!("cannot read {}: {e}", path.display()));
            }
        }
    }
    unreadable.map_or(Ok(false), Err)
}

/// Reread the library on a thread of its own; `poll_library` takes the result.
fn scan_user_presets(st: &mut PresetBrowserState) {
    st.scanned = true;
    let Some(dir) = st.dir.clone() else {
        st.user.clear();
        return;
    };
    // one read at a time: asked again while one runs, one more read follows it (`poll_library`)
    if st.scan_rx.is_some() {
        st.rescan_after = true;
        return;
    }
    let (tx, rx) = channel::<Library>();
    let reader = st.reader.clone();
    match std::thread::Builder::new().name("preset-library".into()).spawn(move || {
        let _ = tx.send((reader.0)(&dir));
    }) {
        Ok(_) => st.scan_rx = Some(rx),
        Err(e) => {
            log::warn!("could not start the preset library reader: {e}");
            // no read is coming: say so, rather than "Reading your presets…" for ever
            st.library_error = Some(format!("Could not read your presets ({e})"));
            st.listed = true;
        }
    }
}

/// Save `patch` as a user preset named `name` in `dir`, unless a factory preset or a synth
/// preset in `dir` already has that name. The check and the publication happen under the
/// folder's lock, so two saves (also from two rawDAWg windows) cannot both claim one name, and
/// the file is published without replacing any other. Different names that make the same file
/// name ("A/B", "A_B") get numbered files. A folder or preset that cannot be read refuses the
/// save (the name cannot be shown to be free). A `ticket` cancelled before the writing starts
/// writes nothing. `checked` runs between the check and the publication (tests interleave a
/// second save there).
pub(crate) fn save_unique(dir: &Path, patch: &Patch, name: &str, character: &str, ticket: &SaveTicket, checked: impl FnOnce()) -> SaveOutcome {
    let key = name_key(name);
    if factory_presets().iter().any(|p| name_key(p.name) == key) {
        return SaveOutcome::Taken;
    }
    let _lock = match rawdawg_project::preset::lock_preset_dir(dir) {
        Ok(l) => l,
        Err(e) => return SaveOutcome::Failed(e.to_string()),
    };
    match name_in_folder(dir, &key) {
        Ok(true) => return SaveOutcome::Taken,
        Ok(false) => {}
        Err(e) => return SaveOutcome::Failed(format!("could not check that the name is free: {e}")),
    }
    checked();
    if !ticket.start_writing() {
        return SaveOutcome::Cancelled;
    }
    let mut p = patch.clone();
    p.name = name.to_owned();
    let manifest = rawdawg_project::preset::PresetManifest::new_synth(name, &p, &[character.to_owned()]);
    let revision = match rawdawg_project::preset::manifest_revision(&manifest) {
        Ok(r) => r,
        Err(e) => return SaveOutcome::Failed(e.to_string()),
    };
    let safe: String = name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' { c } else { '_' }).collect();
    let stem = safe.trim();
    for n in 1..=1000 {
        let path = if n == 1 { dir.join(format!("{stem}.rawdawgpreset")) } else { dir.join(format!("{stem} {n}.rawdawgpreset")) };
        match rawdawg_project::preset::write_preset_new(&path, &manifest, &[]) {
            Ok(()) => return SaveOutcome::Saved(SavedPreset { path, preset_id: manifest.preset_id, name: name.to_owned(), revision, print: sound_print(&p) }),
            Err(rawdawg_project::preset::PresetError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return SaveOutcome::Failed(e.to_string()),
        }
    }
    SaveOutcome::Failed(format!("too many presets named like “{name}” in {}", dir.display()))
}

/// The listed preset a link names: the file with exactly the link's name, carrying its id (the
/// browser's view; a save looks again under the lock).
pub(crate) fn resolve<'a>(list: &'a [UserPreset], link: &PresetRef) -> Option<&'a UserPreset> {
    list.iter().find(|p| is_linked_file(&p.path, link) && p.preset_id == link.preset_id)
}

/// Save `patch` into the user preset `link` names (Save preset, ADR 0016), under the folder's
/// lock. The preset is the file with exactly the link's name ([`is_linked_file`]), which must
/// carry the link's id and still be the revision `expected` (the one the sound came from, or the
/// one the user chose to replace); otherwise nothing is written. A copy under another name, or a
/// renamed file, is never taken for it: by content the two cannot be told apart. Only the sound
/// changes: the preset keeps its file, id, name, character, author, description and embedded
/// assets, and no file is ever created. The archive is staged and renamed over the preset
/// (`write_preset`), so the file is always whole. A `ticket` cancelled before the writing starts
/// writes nothing; `checked` runs right before it (tests interleave a second save there).
pub(crate) fn save_into(dir: &Path, link: &PresetRef, expected: &str, patch: &Patch, ticket: &SaveTicket, checked: impl FnOnce()) -> SaveOutcome {
    use rawdawg_project::preset::{manifest_revision, read_preset, write_preset};
    let _lock = match rawdawg_project::preset::lock_preset_dir(dir) {
        Ok(l) => l,
        Err(e) => return SaveOutcome::Failed(e.to_string()),
    };
    let files = match preset_files(dir) {
        Ok(f) => f,
        Err(e) => return SaveOutcome::Failed(e),
    };
    let Some(path) = files.into_iter().find(|p| is_linked_file(p, link)) else { return SaveOutcome::Gone };
    // the whole archive (its assets are carried over), and its revision, from one read
    let old = match read_preset(&path) {
        Ok(f) => f,
        Err(e) => return SaveOutcome::Failed(format!("cannot read {}: {e}", path.display())),
    };
    if old.manifest.type_id != rawdawg_synthesizer::TYPE_ID || old.manifest.preset_id != link.preset_id {
        return SaveOutcome::Gone;
    }
    if old.revision != expected {
        return SaveOutcome::Changed { revision: old.revision };
    }
    checked();
    if !ticket.start_writing() {
        return SaveOutcome::Cancelled;
    }
    let mut sound = patch.clone();
    sound.name = old.manifest.name.clone();
    let manifest = old.manifest.with_synth_state(&sound);
    let revision = match manifest_revision(&manifest) {
        Ok(r) => r,
        Err(e) => return SaveOutcome::Failed(e.to_string()),
    };
    match write_preset(&path, &manifest, &old.assets) {
        Ok(()) => SaveOutcome::Saved(SavedPreset { path, preset_id: manifest.preset_id, name: manifest.name, revision, print: sound_print(&sound) }),
        Err(e) => SaveOutcome::Failed(e.to_string()),
    }
}

/// Whether two patches are the same sound: every field but the name (the preset's label). An
/// exhaustive destructuring, so a field added to `Patch` must be compared here before it builds.
pub(crate) fn same_sound(a: &Patch, b: &Patch) -> bool {
    let Patch {
        version,
        name: _,
        layers,
        amp_env,
        filter,
        filter_env,
        voice_mode,
        portamento_s,
        max_voices,
        tuning,
        master_db,
        velocity_sensitivity,
        cc74_brightness,
        lfos,
        mod_routes,
        mutation,
        graph,
        arp,
    } = a;
    *version == b.version
        && *amp_env == b.amp_env
        && *filter == b.filter
        && *filter_env == b.filter_env
        && *voice_mode == b.voice_mode
        && *portamento_s == b.portamento_s
        && *max_voices == b.max_voices
        && *tuning == b.tuning
        && *master_db == b.master_db
        && *velocity_sensitivity == b.velocity_sensitivity
        && *cc74_brightness == b.cc74_brightness
        && *lfos == b.lfos
        && *mod_routes == b.mod_routes
        && *mutation == b.mutation
        && *graph == b.graph
        && *arp == b.arp
        && *layers == b.layers
}

/// Every frame, whichever editor is shown: take a new list the library thread finished.
pub(crate) fn poll_library(app: &mut App, ctx: &egui::Context) {
    let st = &mut app.synth_panel.presets;
    if let Some(rx) = &st.scan_rx {
        match rx.try_recv() {
            Ok((list, error)) => {
                st.user = list;
                st.library_error = error;
                st.scan_rx = None;
                st.listed = true;
                // the print of every revision read: a link to one of them knows its sound
                for p in &st.user {
                    if let Some(print) = p.print {
                        st.prints.entry(p.revision.clone()).or_insert(print);
                    }
                }
            }
            Err(TryRecvError::Empty) => ctx.request_repaint_after(std::time::Duration::from_millis(30)),
            Err(TryRecvError::Disconnected) => {
                st.scan_rx = None;
                st.library_error = Some("Could not read your presets (the reader stopped)".into());
                st.listed = true;
            }
        }
        if st.scan_rx.is_none() && std::mem::take(&mut st.rescan_after) {
            scan_user_presets(st);
        }
    }
}

/// Open the Save preset row `row` in this project session.
fn ask(app: &mut App, row: ConfirmRow) {
    app.synth_panel.presets.confirm = Some(row);
    app.synth_panel.presets.confirm_session = app.session;
}

/// Every frame, at its end (after the close guard): take the answer to a running save. Only
/// now, once this frame's input is handled: a **Don't close** click or an Escape in the frame
/// the save finishes has taken the close back before the answer decides whether to close.
pub(crate) fn take_save_answer(app: &mut App, ctx: &egui::Context) {
    settle_saved_presets(app);
    let st = &mut app.synth_panel.presets;
    let (outcome, kind, session, link_sets) = match &st.save {
        None => return,
        Some(pending) => match pending.rx.try_recv() {
            Ok(o) => (o, pending.kind.clone(), pending.session, pending.link_sets),
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(30));
                return;
            }
            Err(TryRecvError::Disconnected) => (SaveOutcome::Failed("the save stopped unexpectedly".into()), pending.kind.clone(), pending.session, pending.link_sets),
        },
    };
    st.save = None;
    // a close waiting for this save stays asked for (`App::decide_close` closes once nothing it
    // waited for runs) unless this answer needs the user
    let close = st.close_after_save;
    // a close waiting for this save (and for a project Save As running beside it: a close request
    // while both run is held for both in its frame): an answer that needs the user (a question, a
    // taken name, a failure) takes the close back for both, so the Save As finishing later does
    // not close the window over it
    let needs_the_user = !matches!(outcome, SaveOutcome::Saved(_) | SaveOutcome::Cancelled);
    // the next frame shows the answer (the row, the error, the list)
    ctx.request_repaint();
    // another project was opened meanwhile: the file is what it is (written or not), but the
    // project open now was not saved from, so nothing in it changes and no question is asked
    // about it (its instrument may have the same id and link: a Save As copy)
    let here = session == app.session;
    let not_closed = |why: &str| if close { format!("Not closed: the preset was not saved ({why})") } else { format!("Not saved: {why}") };
    match (outcome, kind) {
        (SaveOutcome::Saved(saved), kind) => {
            if let Some(print) = saved.print {
                st.prints.insert(saved.revision.clone(), print);
            }
            match kind {
                SaveKind::New { instance, linked_before } => {
                    app.status_line = format!("Saved preset to {}", saved.path.display());
                    st.show_save = false;
                    st.save_error = None;
                    // the instrument now saves into the new preset (owner decision 4), unless the
                    // window closes for this save (accepted limitation 8); save_unique names files
                    // in Unicode, so the exact name is always there
                    if let (false, Some(file)) = (close, exact_file_name(&saved.path)) {
                        let link = PresetRef { preset_id: saved.preset_id, name: saved.name, file: file.to_owned(), revision: saved.revision };
                        st.after_save.push(AfterSave { session, link_sets, instance, expected: linked_before, link, undoable: true });
                    }
                }
                SaveKind::Into { instance, link } => {
                    app.status_line = format!("Saved your changes into 👤 {}", link.name);
                    st.confirm = None;
                    // the instrument's sound now comes from the revision written, if it still
                    // links to the source the save started from; any other source (a sound an
                    // undo or a load brought back meanwhile) keeps its own revision, so a later
                    // save from it asks first
                    let advanced = PresetRef { revision: saved.revision, ..link.clone() };
                    st.after_save.push(AfterSave { session, link_sets, instance, expected: Some(link), link: advanced, undoable: false });
                }
            }
            if !here {
                app.status_line.push_str(" (another project is open now: it is unchanged)");
            }
            scan_user_presets(st);
            // the link changes are in the project before the close is decided: a project the
            // revision advance left unsaved is asked about when the close comes
            settle_saved_presets(app);
        }
        (SaveOutcome::Taken, _) => {
            st.save_error = Some(DUPLICATE_NAME.to_owned());
            app.status_line = if close { format!("Not closed: the preset was not saved. {DUPLICATE_NAME}") } else { DUPLICATE_NAME.to_owned() };
            // the click took the keyboard from the name: give it back for the new name
            ctx.memory_mut(|m| m.request_focus(save_name_id()));
        }
        (SaveOutcome::Changed { revision }, SaveKind::Into { instance, link }) => {
            app.status_line = not_closed(&format!("👤 {} was changed elsewhere since you loaded it", link.name));
            if here {
                ask(app, ConfirmRow::Changed { instance, link, found: revision });
            }
        }
        (SaveOutcome::Gone, SaveKind::Into { instance, link }) => {
            app.status_line = not_closed(&format!("👤 {} is no longer in your preset folder", link.name));
            if here {
                let why = format!("👤 {} is no longer in your preset folder, so nothing was saved. Rescan if you put it back.", link.name);
                ask(app, ConfirmRow::Missing { instance, why });
            }
        }
        (SaveOutcome::Cancelled, _) => {}
        (SaveOutcome::Failed(e), SaveKind::Into { instance, link }) => {
            app.status_line = not_closed(&e);
            if here {
                ask(app, ConfirmRow::Replace { instance, link, error: Some(format!("Not saved: {e}")) });
            }
        }
        (SaveOutcome::Failed(e), SaveKind::New { .. }) => {
            st.save_error = Some(format!("Not saved: {e}"));
            app.status_line = if close { format!("Not closed: the preset was not saved ({e})") } else { format!("Could not save preset: {e}") };
        }
        // a Save as never answers these
        (SaveOutcome::Changed { .. } | SaveOutcome::Gone, SaveKind::New { .. }) => {}
    }
    if close && needs_the_user {
        app.keep_open();
    }
}

/// Make the link changes of finished saves (`AfterSave`), in order, at the first frame the project
/// takes edits (a slider gesture or a Save As holding the project refuses them; the Save As calls
/// this once it lets go, before it decides on a close waiting for it). The sound is not touched:
/// an edit made while a save waited reads as a change to the preset.
pub(crate) fn settle_saved_presets(app: &mut App) {
    if app.history.gesture_active() || app.history.is_held() {
        return;
    }
    for change in std::mem::take(&mut app.synth_panel.presets.after_save) {
        // another project open now, an instrument deleted meanwhile, or one whose sound's source
        // was replaced while the save waited (a load of any preset, a factory one too, an import,
        // or the undo or redo of one, even back to the same link): left as it is. Sound edits
        // meanwhile do not count: they read as changes to the preset
        if change.session != app.session
            || app.history.preset_link_sets(change.instance) != change.link_sets
            || app.project.instance(change.instance).map(|i| &i.preset) != Some(&change.expected)
        {
            continue;
        }
        let cmd = Command::SetInstancePreset { instance_id: change.instance, preset: Some(change.link) };
        // the sound does not change, so nothing is recompiled
        let applied = if change.undoable { app.history.apply(&mut app.project, cmd) } else { app.history.apply_without_undo(&mut app.project, cmd) };
        if let Err(e) = applied {
            log::warn!("could not update the preset link: {e}");
        }
    }
}

/// While a close waits for a preset save: say so, and offer to close without it (only while
/// nothing is being written) or not to close.
pub(crate) fn close_wait_window(app: &mut App, ctx: &egui::Context) {
    let st = &mut app.synth_panel.presets;
    let Some(pending) = &st.save else { return };
    // the unsaved-project question (or the Save As it opened) is answered first
    if !st.close_after_save || app.files.close_prompt || app.files.close_after_save {
        return;
    }
    let name = pending.name.clone();
    let ticket = pending.ticket.clone();
    let (mut close_now, mut stay) = (false, false);
    egui::Window::new("Saving preset").id(close_wait_id()).collapsible(false).resizable(false).pivot(egui::Align2::CENTER_CENTER).default_pos(ctx.content_rect().center()).show(
        ctx,
        |ui| {
            ui.label(format!("rawDAWg closes as soon as the preset “{name}” is saved."));
            ui.label(egui::RichText::new("It is waiting for another rawDAWg window that is saving presets.").small().color(theme::TEXT_SECONDARY));
            ui.horizontal(|ui| {
                close_now = ui.button("Close without saving the preset").clicked();
                stay = ui.button("Don't close").clicked();
            });
        },
    );
    if close_now {
        if ticket.cancel() {
            st.save = None;
            st.close_after_save = false;
            app.status_line = format!("Closed without saving the preset “{name}”");
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else {
            // already writing: it is done in a moment, and the window closes then
            app.status_line = format!("Finishing the preset “{name}”, then closing");
        }
    } else if stay {
        app.keep_open();
    }
}

/// The window shown while a close waits for a preset save.
pub(crate) fn close_wait_id() -> egui::Id {
    egui::Id::unique("preset-close-wait")
}

/// Play `patch` on `instance` without keeping it (Load keeps it); `from` is the 👤 preset it is,
/// if it is one.
pub(crate) fn preview(app: &mut App, instance: InstanceId, patch: &Patch, from: Option<PresetRef>) {
    // the preview bar's Load links a 👤 preset (a factory one clears the link)
    if super::synth_panel::start_audition(app, instance, patch.clone(), AuditionSource::Preset(from)) {
        app.status_line = format!("Previewing “{}” — play to hear it; Load keeps it (undoable)", patch.name);
    }
}

/// Load `patch` onto `instance` as one undo step, with the 👤 preset it came from (`from`;
/// `None`: a factory preset or an imported file, which clears the instrument's link).
fn load(app: &mut App, instance: InstanceId, patch: &Patch, from: Option<PresetRef>) {
    if let Some(link) = &from
        && !app.synth_panel.presets.prints.contains_key(&link.revision)
        && let Some(print) = sound_print(patch)
    {
        // the sound of the revision loaded: the instrument is unchanged against it
        app.synth_panel.presets.prints.insert(link.revision.clone(), print);
    }
    // (the commit ends the audition on the instrument; the project never had the auditioned
    // sound, so the undo step goes back to the sound kept before it)
    if super::synth_panel::commit_preset(app, instance, patch.clone(), from) {
        app.status_line = format!("Loaded “{}”", patch.name);
    }
}

pub(crate) fn cancel_preview(app: &mut App) {
    super::synth_panel::cancel_audition(app);
}

/// The save row's Save button: save the current sound under the typed name on the library
/// thread; the row is held until it answers (`take_save_answer`).
fn save_user_preset(app: &mut App, instance: InstanceId) {
    let st = &mut app.synth_panel.presets;
    let name = st.save_name.trim().to_owned();
    let Some(dir) = st.dir.clone() else {
        app.status_line = "Could not save preset: this system has no user data folder".to_owned();
        return;
    };
    let patch = app.synth_mirrors[&instance].patch().clone();
    let character = Character::ALL[st.save_character].key().to_owned();
    let (tx, rx) = channel();
    let ticket = SaveTicket::default();
    let spawned = std::thread::Builder::new().name("preset-save".into()).spawn({
        let (name, ticket) = (name.clone(), ticket.clone());
        move || {
            let _ = tx.send(save_unique(&dir, &patch, &name, &character, &ticket, || {}));
        }
    });
    match spawned {
        Ok(_) => {
            let linked_before = app.project.instance(instance).and_then(|i| i.preset.clone());
            let link_sets = app.history.preset_link_sets(instance);
            st.save = Some(PendingSave { name: name.clone(), rx, ticket, kind: SaveKind::New { instance, linked_before }, session: app.session, link_sets });
            app.status_line = format!("Saving preset “{name}”…");
        }
        Err(e) => app.status_line = format!("Could not save preset: {e}"),
    }
}

/// The Save preset row's Replace (or Replace it anyway, with `expected` the revision found): save
/// the current sound into the linked preset on the library thread; the row is held until it
/// answers (`take_save_answer`).
fn start_save_into(app: &mut App, instance: InstanceId, link: PresetRef, expected: String) {
    let st = &mut app.synth_panel.presets;
    let Some(dir) = st.dir.clone() else {
        app.status_line = "Could not save preset: this system has no user data folder".to_owned();
        return;
    };
    let patch = app.synth_mirrors[&instance].patch().clone();
    let (tx, rx) = channel();
    let ticket = SaveTicket::default();
    let spawned = std::thread::Builder::new().name("preset-save".into()).spawn({
        let (link, ticket) = (link.clone(), ticket.clone());
        move || {
            let _ = tx.send(save_into(&dir, &link, &expected, &patch, &ticket, || {}));
        }
    });
    match spawned {
        Ok(_) => {
            app.status_line = format!("Saving your changes into 👤 {}…", link.name);
            let link_sets = app.history.preset_link_sets(instance);
            st.save = Some(PendingSave { name: link.name.clone(), rx, ticket, kind: SaveKind::Into { instance, link }, session: app.session, link_sets });
        }
        Err(e) => app.status_line = format!("Could not save preset: {e}"),
    }
}

/// Whether the instrument's sound differs from the sound of the revision its link came from:
/// `None` when this window has not read that revision (a reopened project whose preset file
/// changed since), which cannot be told. A newer listing of the file is never the reference.
fn changed_since_source(app: &mut App, instance: InstanceId, link: &PresetRef) -> Option<bool> {
    let source = *app.synth_panel.presets.prints.get(&link.revision)?;
    let Some(mirror) = app.synth_mirrors.get(&instance) else { return Some(false) };
    let st = &mut app.synth_panel.presets;
    let known = matches!(&st.sound_print_memo, Some((i, sound, _)) if *i == instance && same_sound(sound, mirror.patch()));
    if !known {
        st.sound_print_memo = Some((instance, mirror.patch().clone(), sound_print(mirror.patch())));
    }
    let now = st.sound_print_memo.as_ref().and_then(|(_, _, print)| *print)?;
    Some(now != source)
}

/// Whether Save preset can save `instance`'s sound into its linked preset now: the link and the
/// revision it expects (the one its sound came from), or why not (shown on the disabled button).
pub(crate) fn save_into_target(app: &mut App, instance: InstanceId) -> Result<(PresetRef, String), String> {
    let Some(link) = app.project.instance(instance).and_then(|i| i.preset.clone()) else {
        return Err("Load one of your presets (👤) to save changes into it. Factory presets can't be changed: use Save as preset…".into());
    };
    let st = &app.synth_panel.presets;
    if st.dir.is_none() {
        return Err("This system has no user data folder for your presets".into());
    }
    if !st.listed {
        return Err("Reading your presets…".into());
    }
    if resolve(&st.user, &link).is_none() {
        return Err(format!(
            "👤 {} is no longer in your preset folder (deleted, renamed or replaced), or its file can't be read. Use Save as preset…, or Rescan if you put it back.",
            link.name
        ));
    }
    // an audition: the sound heard is not the instrument's (one on another instrument holds this
    // too: Load or Cancel it first)
    if app.synth_panel.audition.is_some() {
        return Err("Load or cancel the preview first".into());
    }
    if st.save.is_some() {
        return Err("A preset is being saved".into());
    }
    // a sound whose source this window has not read is offered: the save asks if the file changed
    if changed_since_source(app, instance, &link) == Some(false) {
        return Err(format!("No changes since 👤 {} was loaded or saved", link.name));
    }
    let expected = link.revision.clone();
    Ok((link, expected))
}

/// The Save preset row under the header, for the instrument it was opened for: the question
/// before replacing, or an answer that needs one. Held while a save runs.
fn confirm_row(app: &mut App, ui: &mut egui::Ui, instance: InstanceId, saving: bool) {
    enum Act {
        Replace,
        ReplaceAnyway,
        SaveAsNew,
        Cancel,
    }
    // a row of another project session (a project opened since) is not this project's
    let Some(row) = app.synth_panel.presets.confirm.clone().filter(|r| r.instance() == instance && app.synth_panel.presets.confirm_session == app.session) else { return };
    // a question about a preset the instrument no longer links to (a load or an undo since) is
    // gone: its answer would go to another preset (a row held by a running save waits for it)
    let current = app.project.instance(instance).and_then(|i| i.preset.clone());
    if let ConfirmRow::Replace { link, .. } | ConfirmRow::Changed { link, .. } = &row
        && current.as_ref() != Some(link)
        && !saving
    {
        app.synth_panel.presets.confirm = None;
        return;
    }
    let mut act = None;
    ui.horizontal_wrapped(|ui| {
        if saving {
            ui.disable();
        }
        match &row {
            ConfirmRow::Replace { link, .. } => {
                ui.label(format!("Replace the sound saved in 👤 {} with this one? This can't be undone.", link.name));
                if ui.button("Replace").clicked() {
                    act = Some(Act::Replace);
                }
            }
            ConfirmRow::Changed { link, .. } => {
                ui.colored_label(
                    theme::WARNING,
                    format!("👤 {} was changed elsewhere since you loaded it (another rawDAWg window may have saved into it). Nothing was saved.", link.name),
                );
                if ui.button("Save as new preset…").on_hover_text("Keep both: save this sound under a new name").clicked() {
                    act = Some(Act::SaveAsNew);
                }
                if ui.button("Replace it anyway").on_hover_text("Replace the other version with this sound (can't be undone)").clicked() {
                    act = Some(Act::ReplaceAnyway);
                }
            }
            ConfirmRow::Missing { why, .. } => {
                ui.colored_label(theme::WARNING, why.as_str());
                if ui.button("Save as preset…").clicked() {
                    act = Some(Act::SaveAsNew);
                }
            }
        }
        if ui.button("Cancel").clicked() {
            act = Some(Act::Cancel);
        }
    });
    if let ConfirmRow::Replace { error: Some(e), .. } = &row {
        ui.colored_label(theme::ERROR, e.as_str());
    }
    match act {
        None => {}
        Some(Act::Cancel) => app.synth_panel.presets.confirm = None,
        Some(Act::SaveAsNew) => {
            let st = &mut app.synth_panel.presets;
            st.confirm = None;
            st.show_save = true;
            st.save_name = app.synth_mirrors[&instance].patch().name.clone();
            st.save_error = None;
            ui.ctx().memory_mut(|m| m.request_focus(save_name_id()));
        }
        // what Save preset checks is checked again: an undo or a preview since the question may
        // have changed the link or the sound
        // (the row was dropped above if the instrument no longer links to the preset it names)
        Some(Act::Replace) => match save_into_target(app, instance) {
            Ok((link, expected)) => start_save_into(app, instance, link, expected),
            Err(why) => {
                app.synth_panel.presets.confirm = None;
                app.status_line = format!("Not saved: {why}");
            }
        },
        Some(Act::ReplaceAnyway) => {
            // (the row was dropped above unless the instrument still has the link it names)
            let ConfirmRow::Changed { link, found, .. } = row else { return };
            if app.synth_panel.audition.is_some() {
                app.synth_panel.presets.confirm = None;
                app.status_line = "Not saved: load or cancel the preview first".into();
                return;
            }
            // the user chose to replace the version found: a further change is asked about again
            start_save_into(app, instance, link, found);
        }
    }
}

pub(crate) fn show(app: &mut App, ui: &mut egui::Ui, instance: InstanceId) {
    if !app.synth_panel.presets.scanned {
        scan_user_presets(&mut app.synth_panel.presets);
    }
    let saving = app.synth_panel.presets.save.is_some();
    // an auditioned sound is not the instrument's: Save as preset would link the instrument to a
    // preset of a sound it does not have (Load it first)
    let held = super::synth_panel::auditioned(app) == Some(instance);
    let target = save_into_target(app, instance);
    let link = app.project.instance(instance).and_then(|i| i.preset.clone());
    let changed = link.as_ref().and_then(|l| changed_since_source(app, instance, l));
    let mut ask_replace = None;
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Presets").strong());
        if let Some(link) = &link {
            let st = &app.synth_panel.presets;
            let previewing = app.synth_panel.audition.is_some();
            let text = if st.listed && resolve(&st.user, link).is_none() {
                format!("Current: 👤 {} (not found)", link.name)
            } else if !previewing && changed == Some(true) {
                format!("Current: 👤 {} • changed", link.name)
            } else {
                format!("Current: 👤 {}", link.name)
            };
            // never wider than this, so the row fits a 1024-point window
            ui.scope(|ui| {
                ui.set_max_width(180.0);
                ui.add(egui::Label::new(egui::RichText::new(text).small().color(theme::TEXT_SECONDARY)).truncate())
                    .on_hover_text(format!("This sound was loaded from your preset 👤 {}: Save preset saves changes into it", link.name));
            });
        }
        ui.add(egui::TextEdit::singleline(&mut app.synth_panel.presets.search).hint_text("search").desired_width(120.0));
        let st = &mut app.synth_panel.presets;
        egui::ComboBox::from_id_salt("preset-char").selected_text(st.character.map(|c| c.label()).unwrap_or("All")).show_ui(ui, |ui| {
            ui.selectable_value(&mut st.character, None, "All");
            for c in Character::ALL {
                ui.selectable_value(&mut st.character, Some(c), c.label());
            }
        });
        ui.checkbox(&mut st.favorites_only, "★ only");
        let r = ui.add_enabled(target.is_ok(), egui::Button::new("Save preset"));
        let r = match &target {
            Ok((link, _)) => r.on_hover_text(format!("Save your changes into 👤 {} (asks first: it can't be undone)", link.name)),
            Err(why) => r.on_disabled_hover_text(why.as_str()),
        };
        if r.clicked()
            && let Ok((link, _)) = &target
        {
            ask_replace = Some(link.clone());
        }
        let r = ui.add_enabled(!saving && !held, egui::Button::new("Save as preset…"));
        if held {
            r.clone().on_disabled_hover_text("Load or Cancel the preview first: Save as preset saves this instrument's sound");
        }
        if r.clicked() {
            st.show_save = !st.show_save;
            st.save_name = app.synth_mirrors[&instance].patch().name.clone();
            st.save_error = None;
        }
        if ui.button("Rescan").clicked() {
            scan_user_presets(st);
        }
    });
    if let Some(link) = ask_replace {
        ask(app, ConfirmRow::Replace { instance, link, error: None });
    }
    confirm_row(app, ui, instance, saving);
    if app.synth_panel.presets.show_save {
        let mut save = false;
        ui.horizontal(|ui| {
            // held while the save runs: the answer is about the name as it was sent
            if saving {
                ui.disable();
            }
            let st = &mut app.synth_panel.presets;
            ui.label("Name");
            if ui.add(egui::TextEdit::singleline(&mut st.save_name).id(save_name_id())).changed() {
                st.save_error = None;
            }
            egui::ComboBox::from_id_salt("preset-save-char").selected_text(Character::ALL[st.save_character].label()).show_ui(ui, |ui| {
                for (i, c) in Character::ALL.iter().enumerate() {
                    ui.selectable_value(&mut st.save_character, i, c.label());
                }
            });
            save = ui.add_enabled(!st.save_name.trim().is_empty() && !held, egui::Button::new("Save")).clicked();
        });
        if save {
            save_user_preset(app, instance);
        }
        if let Some(e) = &app.synth_panel.presets.save_error {
            ui.colored_label(theme::ERROR, e);
        }
        ui.horizontal(|ui| {
            let st = &mut app.synth_panel.presets;
            ui.label("Export to");
            ui.add(egui::TextEdit::singleline(&mut st.export_path).hint_text("/path/My Sound.rawdawgpreset").desired_width(260.0));
            if ui.button("Export").clicked() && !st.export_path.trim().is_empty() {
                let path = PathBuf::from(st.export_path.trim());
                let library = st.dir.clone();
                let patch = app.synth_mirrors[&instance].patch().clone();
                let manifest = rawdawg_project::preset::PresetManifest::new_synth(&patch.name, &patch, &[]);
                app.status_line = match write_preset_file(library.as_deref(), &path, &manifest, &[]) {
                    Ok(()) => format!("Exported {}", path.display()),
                    Err(rawdawg_project::preset::PresetError::InLibrary) => "Not exported: that is the preset library folder. To add this sound there, use Save as preset…".into(),
                    Err(e) => format!("Not exported: {e}"),
                };
            }
            ui.label("Import");
            ui.add(egui::TextEdit::singleline(&mut st.import_path).hint_text("/path/Sound.rawdawgpreset").desired_width(260.0));
            if ui.button("Import").clicked() && !st.import_path.trim().is_empty() {
                let path = PathBuf::from(st.import_path.trim());
                match rawdawg_project::preset::read_preset(&path)
                    .map_err(|e| e.to_string())
                    .and_then(|p| Patch::from_json(&serde_json::to_vec(&p.manifest.state).unwrap_or_default()))
                {
                    Ok(patch) => {
                        // an imported file is not one of your presets: it clears the link
                        load(app, instance, &patch, None);
                    }
                    Err(e) => app.status_line = format!("Import failed: {e}"),
                }
            }
        });
    }
    let search = app.synth_panel.presets.search.to_lowercase();
    let character = app.synth_panel.presets.character;
    let favorites_only = app.synth_panel.presets.favorites_only;
    let fav_names: Vec<String> = app.synth_panel.evolve.favorites.iter().map(|p| p.name.clone()).collect();
    // a sound to preview or load, with the 👤 preset it is (`None`: a factory preset)
    let mut to_preview: Option<(Patch, Option<PresetRef>)> = None;
    let mut to_load: Option<(Patch, Option<PresetRef>)> = None;
    let mut to_fav: Option<Patch> = None;
    egui::ScrollArea::horizontal().id_salt("preset-list").max_height(96.0).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            for fp in factory_presets() {
                if character.is_some_and(|c| c != fp.character)
                    || (!search.is_empty() && !fp.name.to_lowercase().contains(&search) && !fp.description.to_lowercase().contains(&search))
                {
                    continue;
                }
                let fav = fav_names.iter().any(|n| n == fp.name);
                if favorites_only && !fav {
                    continue;
                }
                let label = format!("{}{}", if fav { "★ " } else { "" }, fp.name);
                let r = ui.button(label).on_hover_text(format!("{} — {}\nClick: preview · Double-click: load · Right-click: favorite", fp.character.label(), fp.description));
                if r.double_clicked() {
                    to_load = Some((fp.patch.clone(), None));
                } else if r.clicked() {
                    to_preview = Some((fp.patch.clone(), None));
                }
                if r.secondary_clicked() {
                    to_fav = Some(fp.patch.clone());
                }
            }
            for up in &app.synth_panel.presets.user {
                if favorites_only {
                    continue;
                }
                if !search.is_empty() && !up.name.to_lowercase().contains(&search) {
                    continue;
                }
                if character.is_some_and(|c| c.key() != up.character) {
                    continue;
                }
                let r = ui
                    .horizontal(|ui| {
                        let r = ui.button(format!("👤 {}", up.name)).on_hover_text(format!("User preset {}\nClick: preview · Double-click: load", up.path.display()));
                        if let Some(file) = &up.file_badge {
                            ui.label(egui::RichText::new(file).small().color(theme::TEXT_SECONDARY)).on_hover_text("Another preset has the same name: this is its file");
                        }
                        r
                    })
                    .inner;
                if r.double_clicked() {
                    to_load = Some((up.patch.clone(), up.link()));
                } else if r.clicked() {
                    to_preview = Some((up.patch.clone(), up.link()));
                }
            }
        });
    });
    if let Some(p) = to_fav {
        let favs = &mut app.synth_panel.evolve.favorites;
        if let Some(i) = favs.iter().position(|f| f.name == p.name) {
            favs.remove(i);
        } else {
            favs.push(p);
        }
    }
    if let Some((p, from)) = to_load {
        load(app, instance, &p, from);
    } else if let Some((p, from)) = to_preview {
        preview(app, instance, &p, from);
    }
    if let Some(e) = &app.synth_panel.presets.library_error {
        ui.label(egui::RichText::new(format!("{e} (Rescan to try again)")).small().color(theme::WARNING));
    }
    if let Some(a) = app.synth_panel.audition.clone()
        && let AuditionSource::Preset(from) = a.source
    {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Previewing a preset").color(theme::WARNING));
            // onto the instrument it plays on (shown in its panel or another one)
            if ui.button("Load").clicked() {
                load(app, a.instance, &a.patch, from);
            }
            if ui.button("Cancel").clicked() {
                cancel_preview(app);
            }
        });
    }
}

impl App {
    /// Import a `.rawdawgpreset` file (`rawdawg --open Sound.rawdawgpreset`, file association):
    /// synth patches load onto the selected synth channel (or the first one), effect presets
    /// become an insert on the selected mixer channel (or the master), rack presets add their
    /// whole chain there. Every change is one undoable step.
    pub(crate) fn import_preset_file(&mut self, path: &std::path::Path) {
        let file = match rawdawg_project::preset::read_preset(path) {
            Ok(f) => f,
            Err(e) => {
                self.status_line = format!("Could not open preset {}: {e}", path.display());
                return;
            }
        };
        let m = &file.manifest;
        let asset_note = if file.assets.is_empty() { String::new() } else { format!(" ({} embedded asset(s) not imported; relink them in the panel)", file.assets.len()) };
        let target_mixer = self.mixer.selected.unwrap_or(self.project.mixer.master_id);
        match m.kind.as_str() {
            "synth" => {
                let patch = match Patch::from_json(&serde_json::to_vec(&m.state).unwrap_or_default()) {
                    Ok(p) => p,
                    Err(e) => {
                        self.status_line = format!("Preset {} is not a valid synth patch: {e}", path.display());
                        return;
                    }
                };
                let synth = rawdawg_types::ids::native_types::SYNTH;
                let selected = self.selected_channel.and_then(|id| self.project.channels.iter().find(|c| c.id == id && c.instrument.type_id.as_str() == synth));
                let Some(instance) = selected.or_else(|| self.project.channels.iter().find(|c| c.instrument.type_id.as_str() == synth)).map(|c| c.instrument.id) else {
                    self.status_line = "No rawDAWg Synth channel to load the preset onto".to_owned();
                    return;
                };
                if !self.synth_mirrors.contains_key(&instance) {
                    self.rebuild_mirrors();
                }
                // a file opened from outside is not one of your presets: it clears the link
                load(self, instance, &patch, None);
                self.editor_view = EditorView::Synth;
                self.status_line = format!("Loaded synth preset “{}”{asset_note}", m.name);
            }
            "effect" => {
                let Some(info) = rawdawg_effects::info(&m.type_id).filter(|i| i.listed) else {
                    self.status_line = format!("Preset {} is for an unknown effect ({})", path.display(), m.type_id);
                    return;
                };
                let mut inst = rawdawg_project::Instance::native(info.type_id, m.state.clone());
                inst.display_name = info.name.to_owned();
                let iid = inst.id;
                if !self.try_apply(Command::AddInsert { mixer_id: target_mixer, instance: inst, index: None }) {
                    return;
                }
                self.effect_editor = Some(iid);
                self.editor_view = EditorView::Effect;
                self.status_line = format!("Added effect preset “{}”{asset_note}", m.name);
            }
            "rack" => {
                let inserts = match rack_inserts(&file) {
                    Ok(inserts) => inserts,
                    Err(e) => {
                        self.status_line = format!("Could not open preset {}: {e}", path.display());
                        return;
                    }
                };
                if inserts.is_empty() {
                    self.status_line = format!("Rack preset {} has no effects", path.display());
                    return;
                }
                let n = inserts.len();
                let plugins = inserts.iter().filter(|i| i.format != rawdawg_project::PluginFormat::Native);
                let missing: Vec<String> = plugins.filter_map(|i| self.plugin_host.unavailable_reason(i).map(|why| format!("{} — {why}", i.display_name))).collect();
                if !self.try_apply(Command::Batch { commands: inserts.into_iter().map(|instance| Command::AddInsert { mixer_id: target_mixer, instance, index: None }).collect() })
                {
                    return;
                }
                self.editor_view = EditorView::Mixer;
                self.status_line = format!("Added rack preset “{}” ({n} effects)", m.name);
                if !missing.is_empty() {
                    self.status_line += &format!("; {} plugin(s) not available (state preserved): {}", missing.len(), missing.join("; "));
                }
            }
            other => self.status_line = format!("Presets of kind “{other}” cannot be opened here"),
        }
    }
}
