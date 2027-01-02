//! GUI shell (M1): dark workspace skeleton, transport, typing/MIDI/on-screen
//! keyboards, synth parameter panel, settings, status.

/// The running engine's handle as `Option<&mut EngineHandle>` (in tests also `App::test_engine`),
/// borrowing only the fields it reads, so the caller can use the app's other fields beside it.
macro_rules! engine_handle {
    ($app:expr) => {
        match &mut $app.audio {
            $crate::ui::AudioState::Running(s) => Some(&mut s.handle),
            _ => test_engine!($app),
        }
    };
}
#[cfg(test)]
macro_rules! test_engine {
    ($app:expr) => {
        $app.test_engine.as_mut()
    };
}
#[cfg(not(test))]
macro_rules! test_engine {
    ($app:expr) => {
        None
    };
}

mod app_icon;
mod automation;
mod channels;
mod effect_panel;
mod evolve;
mod export;
mod file_browser;
mod file_window;
mod graph_editor;
mod held;
mod instrument_panel;
mod keyboard;
mod mixer;
mod open_window;
mod piano_roll;
mod playlist;
mod presets;
mod project_files;
mod recording;
mod save_as;
mod sequencer;
mod settings;
mod synth_panel;
#[cfg(test)]
mod tests;
mod waveform;

use crate::audio::AudioSystem;
use crate::prefs::Preferences;
use crate::theme;
use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
use rawdawg_audio_io::DeviceSnapshot;
use rawdawg_audio_io::stream::StreamConfigRequest;
use rawdawg_dsp::processor::Processor;
use rawdawg_midi::MidiInputManager;
use rawdawg_project::{Command, History, Project};
use rawdawg_synthesizer::Synth;
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::{ChannelId, PRODUCT_NAME, TAGLINE, VERSION};
use std::collections::HashMap;
use std::path::PathBuf;

pub struct GuiOptions {
    pub open: Option<PathBuf>,
    pub safe_mode: bool,
    pub device: Option<String>,
    pub buffer: Option<u32>,
    pub no_audio: bool,
    /// Capture a screenshot to this path after the delay, then exit.
    pub screenshot: Option<(PathBuf, std::time::Duration)>,
    /// Initial UI state preset (`advanced`, `graph`).
    pub ui_preset: Option<String>,
    /// Plugin catalog file override (tests, portable setups).
    pub catalog: Option<PathBuf>,
    /// Folder for never-saved projects and their autosaves (default: `unsaved` in the per-user
    /// data folder; tests use their own).
    pub recovery_dir: Option<PathBuf>,
    /// Folder for the user's synth presets (default: `presets` in the per-user data folder;
    /// tests use their own).
    pub presets_dir: Option<PathBuf>,
}

pub fn run_gui(opts: GuiOptions) -> anyhow::Result<()> {
    eframe::run_native(PRODUCT_NAME, native_options(), Box::new(move |cc| Ok(Box::new(App::new(cc, opts))))).map_err(|e| anyhow::anyhow!("GUI failed to start: {e}"))?;
    Ok(())
}

/// The main window. Its icon is the rawDAWg icon ([`app_icon`]); the Save As and Open windows
/// inherit it from the main window (eframe gives a child viewport without an icon its parent's).
fn native_options() -> eframe::NativeOptions {
    let viewport = egui::ViewportBuilder::default()
        .with_title(PRODUCT_NAME)
        .with_app_id("rawdawg")
        .with_inner_size([1440.0, 900.0])
        .with_min_inner_size([1024.0, 720.0])
        .with_icon(app_icon::window_icon());
    eframe::NativeOptions { viewport, centered: true, ..Default::default() }
}

/// A parameter change on its way to a processor ([`App::params_in_flight`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParamInFlight {
    pub instance: rawdawg_types::InstanceId,
    pub id: rawdawg_types::ParamId,
    pub value: f32,
    /// Number of its last send in the command stream; `None` until it is (re)sent.
    pub seq: Option<u64>,
}

/// The parameter values to send again after `plan` (review 6185392784): of the parameters
/// changed live (`live_edits`), those whose processor the plan builds anew from the project
/// with another value than its control shows (its mirror). A change confirmed by the processor
/// the plan replaces was confirmed for that processor only; until the project has it (a mapped
/// controller commits once it rests, a drag when it ends) the new processor is built without it.
/// A parameter the new processor already has is the project's: it leaves `live_edits`, as do
/// those of instances the plan no longer has. A processor carried over keeps what it applied,
/// unless `all` (see [`App::replay_all_edits`]): then every processor is checked as built (the
/// plan holds each processor built from the project, whether or not it is swapped for a live one).
fn replays_for(
    plan: &rawdawg_audio_engine::Plan,
    live_edits: &mut std::collections::HashSet<(rawdawg_types::InstanceId, rawdawg_types::ParamId)>,
    all: bool,
    synths: &HashMap<rawdawg_types::InstanceId, Synth>,
    others: &HashMap<rawdawg_types::InstanceId, Box<dyn Processor>>,
) -> Vec<(rawdawg_types::InstanceId, rawdawg_types::ParamId, f32)> {
    let mut replays = Vec::new();
    live_edits.retain(|&(instance, id)| {
        let Some((processor, carried)) = plan.processor_of(instance) else { return false };
        if carried && !all {
            return true;
        }
        let shown = synths.get(&instance).and_then(|m| m.param(id)).or_else(|| others.get(&instance).and_then(|m| m.param(id)));
        match shown {
            Some(value) if processor.param(id) != Some(value) => {
                replays.push((instance, id, value));
                true
            }
            _ => false,
        }
    });
    replays
}

pub(crate) enum AudioState {
    Disabled,
    Running(Box<AudioSystem>),
    Failed(String),
}

/// Pointer snapshot for custom editors (press/release are edge events of this frame).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PointerState {
    pub pos: Option<egui::Pos2>,
    pub primary_pressed: bool,
    pub secondary_pressed: bool,
    pub primary_down: bool,
    pub secondary_down: bool,
    pub primary_released: bool,
    pub secondary_released: bool,
}

impl PointerState {
    pub fn read(ui: &egui::Ui) -> Self {
        ui.input(|i| Self {
            pos: i.pointer.latest_pos(),
            primary_pressed: i.pointer.button_pressed(egui::PointerButton::Primary),
            secondary_pressed: i.pointer.button_pressed(egui::PointerButton::Secondary),
            primary_down: i.pointer.primary_down(),
            secondary_down: i.pointer.secondary_down(),
            primary_released: i.pointer.button_released(egui::PointerButton::Primary),
            secondary_released: i.pointer.button_released(egui::PointerButton::Secondary),
        })
    }
    pub fn any_down(&self) -> bool {
        self.primary_down || self.secondary_down
    }
    pub fn any_released(&self) -> bool {
        self.primary_released || self.secondary_released
    }
    /// `button` held (primary or secondary; others count as never held).
    pub fn down(&self, button: egui::PointerButton) -> bool {
        match button {
            egui::PointerButton::Primary => self.primary_down,
            egui::PointerButton::Secondary => self.secondary_down,
            _ => false,
        }
    }
    pub fn pressed(&self, button: egui::PointerButton) -> bool {
        match button {
            egui::PointerButton::Primary => self.primary_pressed,
            egui::PointerButton::Secondary => self.secondary_pressed,
            _ => false,
        }
    }
    pub fn released(&self, button: egui::PointerButton) -> bool {
        match button {
            egui::PointerButton::Primary => self.primary_released,
            egui::PointerButton::Secondary => self.secondary_released,
            _ => false,
        }
    }
}

/// Which custom editor receives editing keys when the pointer is not over one.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum KeyTarget {
    #[default]
    None,
    Playlist,
    PianoRoll,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EditorView {
    Rack,
    PianoRoll,
    Synth,
    Automation,
    Mixer,
    Effect,
}

/// Who opens the history's gesture (`rawdawg_project::GestureOwner`): only that owner previews
/// into it, commits or cancels it, so an edit whose own gesture was refused (the quantize preview
/// or a drag is open) never resolves another one's preview.
pub(crate) mod gesture_owner {
    use rawdawg_project::GestureOwner;
    /// The piano roll's note drags (draw, move, resize).
    pub(crate) const PIANO_ROLL: GestureOwner = GestureOwner(1);
    /// The quantize dialog's preview.
    pub(crate) const QUANTIZE: GestureOwner = GestureOwner(2);
    /// The playlist's clip drags.
    pub(crate) const PLAYLIST: GestureOwner = GestureOwner(3);
    /// Controls' owners carry this bit (the editors' never do).
    const CONTROL: u64 = 1 << 63;
    /// The owner for the widget egui drags with `id`.
    pub(crate) fn control(id: egui::Id) -> GestureOwner {
        GestureOwner(id.value() | CONTROL)
    }
    /// The owner of the drag `r` itself is in: a control's gesture (a fader, a knob, the tempo)
    /// is owned by the widget egui drags for it (a slider's rail or its value field: not always
    /// the id of the response the control reads), as egui reports it while that response is
    /// dragged (from the frame its drag starts) and in the frame its drag stops. `None` when `r`
    /// is in no drag of its own this frame, even while another control is dragged: a change it
    /// reports then (a typed value, a key, a screen reader's Increment) is an ordinary edit, which
    /// an open gesture refuses, never a step of another control's gesture. The end-of-frame check
    /// tells when egui no longer drags that very widget (`App::end_control_gestures_left_open`).
    pub(crate) fn of_control(r: &egui::Response) -> Option<GestureOwner> {
        let dragged = if r.drag_stopped() {
            r.ctx.drag_stopped_id()
        } else if r.dragged() {
            r.ctx.dragged_id()
        } else {
            None
        };
        dragged.map(control)
    }
    /// Whether `owner` is a control's (`control`).
    pub(crate) fn is_control(owner: GestureOwner) -> bool {
        owner.0 & CONTROL != 0
    }
}

/// The main-window fields that held or lost the keyboard while a file window held the main
/// window (ADR 0013 invariant 6). egui reports a focus loss for two frames after it happened
/// (`Response::lost_focus` looks back two frames), so a loss the file window caused (Escape while
/// Save As holds the main window clears the focus) would still read as one once the main window
/// takes keys again, and commit the draft without the user touching the field. A suspended field
/// commits nothing on a focus loss until it has the keyboard again in a frame the main window
/// takes keys: a fresh interaction with it (a click into it, or the keyboard it kept through the
/// hold). One record for every such field, so no field reads the stale loss on its own.
#[derive(Debug, Default)]
pub(crate) struct SuspendedFields(std::collections::HashSet<egui::Id>);

impl SuspendedFields {
    /// Whether `field` lost the keyboard to the user, in a frame the main window takes keys
    /// (`takes_keys`, `App::main_window_takes_keys`), since it last had it in such a frame. In a
    /// held frame never, and a field that has or loses the keyboard then is suspended.
    pub(crate) fn left_by_the_user(&mut self, takes_keys: bool, field: &egui::Response) -> bool {
        if !takes_keys {
            if field.has_focus() || field.lost_focus() {
                self.0.insert(field.id);
            }
            return false;
        }
        if field.has_focus() {
            self.0.remove(&field.id);
        }
        field.lost_focus() && !self.0.contains(&field.id)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub(crate) struct App {
    pub project: Project,
    pub history: History,
    /// Folder of never-saved projects (`<project id>.rawdawg` each, with their autosaves).
    pub unsaved_root: Option<PathBuf>,
    /// Autosave and crash recovery run (not in `--ui-preset` / `--screenshot` runs, which must
    /// neither write into nor offer anyone's work).
    pub(crate) autosave_enabled: bool,
    pub project_path: Option<PathBuf>,
    pub piano_roll: piano_roll::PianoRollState,
    pub playlist: playlist::PlaylistState,
    pub sequencer: sequencer::StepState,
    pub transport_mode: TransportMode,
    pub loop_enabled: bool,
    pub record: recording::RecordState,
    pub automation: automation::AutomationState,
    pub key_target: KeyTarget,
    /// A file window (Save As, Open) held the main window as this frame began (`step` sets it
    /// first thing each frame): the main window's keys of this frame are not its editors'.
    pub held_this_frame: bool,
    /// A pointer button was down on the main window as this frame began (`step`): a drag, or a
    /// press that may become one, is under way (`main_window_mid_gesture`).
    pub pointer_held: bool,
    /// Main-window fields whose draft waits for a fresh interaction (`field_left_by_the_user`).
    pub suspended_fields: SuspendedFields,
    pub mixer: mixer::MixerState,
    pub effect_panel: effect_panel::EffectPanelState,
    pub effect_editor: Option<rawdawg_types::InstanceId>,
    /// Initial editor panel height requested by a `--ui-preset`.
    pub editor_height_hint: Option<f32>,
    /// Processor slot of every instance in the live plan (meters, automation).
    pub slots: HashMap<rawdawg_types::InstanceId, usize>,
    pub midi_learn: Option<rawdawg_project::AutomationTarget>,
    pub midi_dirty: HashMap<rawdawg_types::InstanceId, std::time::Instant>,
    /// Enabled MIDI devices whose velocity setting waits for the user's choice, by id.
    midi_unsettled: Vec<String>,
    /// A velocity setting was changed and the preferences are not saved yet (the pointer is down).
    velocity_unsaved: bool,
    persist_prefs: bool,
    /// How many times the preferences were to be saved (tests never write the user's file).
    #[cfg(test)]
    pub(crate) prefs_saves: std::cell::Cell<usize>,
    pub devices: DeviceSnapshot,
    pub audio: AudioState,
    pub limits: EngineLimits,
    pub plan_revision: u64,
    pub plan_error: Option<String>,
    /// The engine does not play the project as edited yet (its plan handoff was full, or a
    /// processor missed a parameter change): rebuild from the project once a plan fits.
    pub recompile_pending: bool,
    /// Parameter changes the engine has not confirmed yet, the latest per (instance, parameter),
    /// in the order they were made: kept until a processor applied them, and sent again with the
    /// value the control shows when the queue refused them or the engine dropped them (see
    /// [`Self::settle_params`]). The running processor keeps its notes.
    pub params_in_flight: Vec<ParamInFlight>,
    /// Parameters changed live (through the engine, before the project has the value): a plan
    /// that builds their processor anew from the project gets the value each control shows sent
    /// again after it ([`replays_for`]).
    pub live_edits: std::collections::HashSet<(rawdawg_types::InstanceId, rawdawg_types::ParamId)>,
    /// The processors the next plan of the document carries over may hold none of the live
    /// edits: a new engine started (no processor of the old one lives on, whatever the
    /// fingerprints say), or a recovery autosave played meanwhile. That plan checks every
    /// remembered live edit against what it built, carried over or not ([`replays_for`]).
    pub replay_all_edits: bool,
    /// The document session (`session`) the waiting changes and live edits were made in: they
    /// are dropped once another document is open, or the same one reopened.
    edits_session: u64,
    pub prefs: Preferences,
    pub typing_enabled: bool,
    /// Held typing notes: key → (note id, pitch) so release uses the original pitch.
    held: HashMap<egui::Key, (u32, u8)>,
    pub next_note_id: u32,
    pub safe_mode: bool,
    pub status_line: String,
    pub midi: MidiInputManager,
    pub midi_activity: u64,
    pub selected_channel: Option<ChannelId>,
    pub show_settings: bool,
    pub show_help: bool,
    pub(crate) export: export::ExportState,
    pub(crate) files: project_files::ProjectFilesState,
    /// Browser search text (filters samples and effects).
    pub browser_search: String,
    /// Assets handed to the engine for preview: held here until the preview ended so the
    /// audio thread never drops the last reference.
    preview_held: Vec<std::sync::Arc<rawdawg_sampler::SampleAsset>>,
    /// Decoding worker of the live plan's streamed audio clips (replaced on recompile).
    stream_worker: Option<rawdawg_audio_engine::stream::StreamWorker>,
    pub editor_view: EditorView,
    /// Main-thread mirrors of native synth state per instance (param edits, commits).
    pub synth_mirrors: HashMap<rawdawg_types::InstanceId, Synth>,
    /// Fingerprint of the state each live processor is known to hold (carry-over decisions).
    pub live_fingerprints: HashMap<rawdawg_types::InstanceId, u64>,
    /// The voice count each running synth was built with, the most it can play: live changes keep
    /// within it, and a higher count takes a rebuild.
    pub voice_pools: HashMap<rawdawg_types::InstanceId, u64>,
    /// Live wavetable channels into running synth instances.
    pub table_senders: HashMap<rawdawg_types::InstanceId, rawdawg_synthesizer::TableSender>,
    /// The plan the engine took last, whose synths `table_senders` reach, plays a recovery
    /// autosave being compared: nothing of the document's goes to them (`document_table_sender`;
    /// reviews 6234443166, 6234620738).
    pub(crate) senders_play_autosave: bool,
    /// Decoded project assets (samples, SoundFonts), synced to the open project.
    pub assets: rawdawg_audio_engine::ProjectAssetCache,
    /// Main-thread mirrors for non-synth native instruments.
    pub other_mirrors: HashMap<rawdawg_types::InstanceId, Box<dyn rawdawg_dsp::processor::Processor>>,
    /// Hosted plugins whose own editor changed parameters, with the time of the last change;
    /// their state is committed to the project once the editing pauses.
    pub plugin_editor_edits: HashMap<rawdawg_types::InstanceId, std::time::Instant>,
    /// Rack channel being dragged by its grip to a new place.
    pub rack_drag: Option<ChannelId>,
    /// The name being typed in a rack channel's menu (reset each time the menu opens).
    rack_rename: Option<(ChannelId, String)>,
    /// Third-party plugin catalog, loaded modules and scan state.
    pub plugin_host: crate::plugins::PluginHost,
    plugin_refresh_counter: u32,
    pub instrument_panel: instrument_panel::InstrumentPanelState,
    pub import_path: String,
    pub synth_panel: synth_panel::SynthPanelState,
    pub keyboard: keyboard::KeyboardState,
    /// Keys being played now (typing keys, MIDI, on-screen piano, piano-roll keys).
    pub held_notes: held::HeldNotes,
    /// The part of the editor panel (under the playlist) that is visible this frame.
    pub editor_clip: egui::Rect,
    pub settings: settings::SettingsState,
    midi_rescan_counter: u32,
    /// Per MIDI device: its clock mapped onto the process clock, and its latency (timestamped
    /// input, `rawdawg_audio_engine::timing`).
    midi_clocks: HashMap<u16, (rawdawg_midi::MidiClock, rawdawg_audio_engine::timing::JitterBuffer)>,
    /// MIDI device threads send notes straight to the engine through this (the UI thread only
    /// shows them); it follows the running engine, the selected channel and the mapped CCs.
    pub(crate) live_route: std::sync::Arc<crate::live_route::LiveRoute>,
    /// An unplugged device's note-offs, kept until its all-notes-off ends it (same `poll`).
    ending_releases: Vec<TimedEvent>,
    /// The playhead while no engine runs (set by seeking).
    offline_playhead: i64,
    /// Deterministic tests only: every live event sent to the engine.
    #[cfg(test)]
    pub live_log: Vec<TimedEvent>,
    /// Tests only: when set, opening audio records the request here and opens nothing.
    #[cfg(test)]
    pub audio_opens: Option<Vec<StreamConfigRequest>>,
    /// Tests only: with `audio_opens`, the input each of those opens asked for.
    #[cfg(test)]
    pub audio_input_opens: Vec<Option<rawdawg_audio_io::capture::InputConfigRequest>>,
    /// The input the user's last own open asked for (startup, Apply, Retry audio, Start audio;
    /// `None`: no input): what rawDAWg reopens by itself, never an input chosen in Settings
    /// and not applied yet. Its rate and buffer follow the output at each open.
    applied_input: Option<rawdawg_audio_io::capture::InputConfigRequest>,
    /// Tests only: an engine the test renders itself, used as a running stream's engine is
    /// (commands, the record queue, the status) while no stream runs.
    #[cfg(test)]
    pub test_engine: Option<rawdawg_audio_engine::EngineHandle>,
    /// Set after the one automatic retry with the device-default buffer.
    buffer_fallback_tried: bool,
    /// Waiting for the system's default output to come back: a stream applied as "System
    /// default" ended with no output to follow (the request to open, and when to try next).
    /// Ends with a stream, or when the user opens audio themselves.
    pub(crate) follow_default: Option<(StreamConfigRequest, std::time::Instant)>,
    /// The metronome as the user set it: kept here, so a new engine gets it even when the old
    /// one is gone before the new one opens.
    pub(crate) metronome: bool,
    /// The Loop toggle was changed by the user (a new engine then gets it; until then it plays
    /// its schedule's own setting, as at start).
    loop_set_by_user: bool,
    screenshot: Option<(PathBuf, std::time::Duration)>,
    started: std::time::Instant,
    screenshot_requested: bool,
    /// Set when a same-frame `Ctrl+S` follows `Enter` in the mixer rename dialog and must run after it commits.
    deferred_save: bool,
    /// The input time of the last frame whose UI ran (`draw_parts`). A UI frame starts an egui
    /// pass, which gives the input a new time before `logic` runs; a logic-only frame (hidden
    /// window) runs no pass and leaves it as it was. So `logic` sees this time again exactly when
    /// no UI runs after it in the same frame.
    ui_input_time: Option<f64>,
    /// The user took a close back in this frame (`keep_open`): this frame's close request stays
    /// cancelled, whatever looks at it later in the frame.
    close_taken_back: bool,
    /// Layer of the widget that held keyboard focus at the end of the previous pass (for Escape dialog routing).
    focused_layer: Option<egui::LayerId>,
    /// Which project session this is: counted up whenever another project becomes the open one
    /// (a Save As that finishes belongs to the session it started in).
    pub(crate) session: u64,
}

/// Copy a media file into the project folder. A SoundFont that cannot be read is refused here,
/// before the project has it. `known`: the project's assets.
fn import_media(dir: &std::path::Path, path: &std::path::Path, known: &[rawdawg_project::Asset]) -> Result<rawdawg_project::assets::Imported, String> {
    let check = |copy: &std::path::Path, kind| if kind == rawdawg_project::AssetKind::Sf2 { check_soundfont(copy) } else { Ok(()) };
    rawdawg_project::assets::import_asset_checked(dir, path, known, check).map_err(|e| e.to_string())
}

/// Why a sampler with the file `id` is silent, when the file is all right and too big to be kept
/// in memory, and where it does play (issue #177).
pub(crate) fn too_big_for_a_sampler(assets: &rawdawg_audio_engine::ProjectAssetCache, id: &rawdawg_types::AssetId) -> Option<String> {
    let why = assets.too_big_for(id, "a sampler")?;
    Some(format!("{why}. Place it on the playlist instead: click it in the browser, then click a lane"))
}

fn check_soundfont(path: &std::path::Path) -> Result<(), String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if size > rawdawg_sampler::sf2::MAX_SF2_BYTES {
        return Err(rawdawg_sampler::sf2::Sf2Error::TooLarge(size).to_string());
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    rawdawg_sampler::sf2::parse(&bytes).map(|_| ()).map_err(|e| e.to_string())
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, opts: GuiOptions) -> Self {
        Self::build(&cc.egui_ctx, opts, Preferences::load(), true)
    }

    /// Build the app for a context; `persist_prefs` is false for headless UI tests.
    pub(crate) fn build(ctx: &egui::Context, opts: GuiOptions, prefs: Preferences, persist_prefs: bool) -> Self {
        theme::apply(ctx);
        let limits = EngineLimits::DEFAULT;
        let mut prefs = prefs;
        // a preset file opens the default project and is imported once the app is built
        let preset_to_import = opts.open.clone().filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("rawdawgpreset")));
        let project_to_open = opts.open.clone().filter(|_| preset_to_import.is_none()).map(|p| crate::prefs::absolute(&p));
        // locked first, then read under that lock (as File › Open does): what this session edits is
        // the project in the folder it holds
        let unsaved_root = opts.recovery_dir.clone().or_else(|| directories::ProjectDirs::from("", "", rawdawg_types::PACKAGE_NAME).map(|d| d.data_dir().join("unsaved")));
        let (project, project_path, mut status_line, startup_lock) = match project_to_open.as_deref().map(|p| open_at_start(p, unsaved_root.as_deref(), &|| {})) {
            Some(StartupOpen { project, dir: Some(dir), status, lock }) => {
                prefs.remember_project(dir.clone());
                (project, Some(dir), status, lock)
            }
            Some(StartupOpen { project, dir: None, status, .. }) => (project, None, status, None),
            None => (default_project(), None, "Ready — hold Z X C V B N M to play".to_owned(), None),
        };
        // edits of an opened project are numbered after its saved revision and its autosaves (crash recovery)
        let start_revision = project.revision.max(project_path.as_deref().map_or(0, rawdawg_project::persist::highest_autosave_revision));
        let autosave_enabled = opts.ui_preset.is_none() && opts.screenshot.is_none();
        let device_id = opts.device.clone().or(prefs.audio_device_id.clone());
        // ASIO drivers are third-party code loaded just to be listed: only when ASIO is in use
        // (otherwise when the user chooses ASIO or presses Rescan in Settings)
        let devices = rawdawg_audio_io::enumerate_for(&[device_id.as_deref(), prefs.input_device_id.as_deref().filter(|_| prefs.input_enabled)]);
        let req = StreamConfigRequest {
            // no size chosen: one the device offers (never a request it would have to refuse)
            buffer_frames: opts.buffer.or(prefs.buffer_frames).or_else(|| crate::audio::default_buffer_request(&devices, device_id.as_deref(), prefs.sample_rate_hz)),
            device_id,
            sample_rate_hz: prefs.sample_rate_hz,
        };
        let audio = if opts.no_audio {
            AudioState::Disabled
        } else {
            let input_req = input_request(&prefs).map(|i| rawdawg_audio_io::capture::InputConfigRequest { buffer_frames: req.buffer_frames, ..i });
            match AudioSystem::start(&req, input_req.as_ref(), &limits) {
                Ok(sys) => {
                    if let Some(n) = sys.note() {
                        status_line = n.to_owned();
                    }
                    AudioState::Running(Box::new(sys))
                }
                Err(e) => {
                    status_line = format!("Audio unavailable: {e:#}");
                    AudioState::Failed(format!("{e:#}"))
                }
            }
        };
        let live_route = crate::live_route::LiveRoute::new();
        let mut midi = MidiInputManager::with_tap(live_route.tap_factory());
        midi.load_velocities(prefs.midi_velocity.iter().map(Into::into).collect());
        for id in prefs.midi_enabled.clone() {
            if let Err(e) = midi.enable(&id) {
                log::info!("MIDI device {id} not enabled: {e}");
            }
        }
        let selected_channel = project.channels.first().map(|c| c.id);
        let opened_dir = project_path.clone();
        let mut app = Self {
            project,
            history: History::continuing_from(start_revision),
            unsaved_root,
            autosave_enabled,
            project_path,
            devices,
            audio,
            limits,
            plan_revision: 0,
            plan_error: None,
            recompile_pending: false,
            params_in_flight: Vec::new(),
            live_edits: Default::default(),
            replay_all_edits: false,
            edits_session: 0,
            typing_enabled: true,
            held: HashMap::new(),
            next_note_id: 1,
            safe_mode: opts.safe_mode,
            status_line,
            midi,
            midi_activity: 0,
            selected_channel,
            show_settings: false,
            show_help: false,
            export: export::ExportState::default(),
            files: project_files::ProjectFilesState::default(),
            browser_search: String::new(),
            preview_held: Vec::new(),
            stream_worker: None,
            editor_view: EditorView::Synth,
            synth_mirrors: HashMap::new(),
            live_fingerprints: HashMap::new(),
            voice_pools: HashMap::new(),
            table_senders: HashMap::new(),
            senders_play_autosave: false,
            assets: rawdawg_audio_engine::ProjectAssetCache::new(None),
            other_mirrors: HashMap::new(),
            plugin_editor_edits: HashMap::new(),
            rack_drag: None,
            rack_rename: None,
            plugin_host: crate::plugins::PluginHost::load(opts.safe_mode, persist_prefs, opts.catalog.clone()),
            plugin_refresh_counter: 0,
            instrument_panel: Default::default(),
            import_path: String::new(),
            synth_panel: Default::default(),
            keyboard: Default::default(),
            held_notes: Default::default(),
            editor_clip: egui::Rect::NOTHING,
            settings: settings::SettingsState::from_request(&req),
            midi_rescan_counter: 0,
            midi_clocks: HashMap::new(),
            live_route,
            ending_releases: Vec::new(),
            offline_playhead: 0,
            #[cfg(test)]
            live_log: Vec::new(),
            #[cfg(test)]
            audio_opens: None,
            #[cfg(test)]
            audio_input_opens: Vec::new(),
            applied_input: input_request(&prefs),
            #[cfg(test)]
            test_engine: None,
            buffer_fallback_tried: false,
            follow_default: None,
            loop_set_by_user: false,
            metronome: false,
            screenshot: opts.screenshot.clone(),
            started: std::time::Instant::now(),
            screenshot_requested: false,
            deferred_save: false,
            ui_input_time: None,
            close_taken_back: false,
            focused_layer: None,
            session: 0,
            prefs,
            piano_roll: Default::default(),
            playlist: Default::default(),
            sequencer: Default::default(),
            transport_mode: TransportMode::Pattern,
            loop_enabled: true,
            record: Default::default(),
            automation: Default::default(),
            key_target: KeyTarget::None,
            held_this_frame: false,
            pointer_held: false,
            suspended_fields: SuspendedFields::default(),
            mixer: mixer::MixerState::new(),
            effect_panel: Default::default(),
            effect_editor: None,
            editor_height_hint: None,
            slots: HashMap::new(),
            midi_learn: None,
            midi_dirty: HashMap::new(),
            midi_unsettled: Vec::new(),
            velocity_unsaved: false,
            persist_prefs,
            #[cfg(test)]
            prefs_saves: Default::default(),
        };
        app.synth_panel.presets.dir = opts.presets_dir.clone().or_else(presets::user_preset_dir);
        app.rebuild_mirrors();
        app.recompile();
        app.midi_devices_changed();
        if let Some(path) = &preset_to_import {
            app.import_preset_file(path);
        }
        match opts.ui_preset.as_deref() {
            Some("advanced") => app.synth_panel.advanced = true,
            Some("rack") => app.editor_view = EditorView::Rack,
            Some("song") => {
                app.editor_view = EditorView::Rack;
                app.transport_mode = TransportMode::Song;
            }
            Some("piano-roll") => app.editor_view = EditorView::PianoRoll,
            Some("mixer") => {
                app.editor_view = EditorView::Mixer;
                app.editor_height_hint = Some(620.0);
                app.mixer.selected = app.project.mixer.channels.iter().find(|m| !m.inserts.is_empty()).map(|m| m.id);
            }
            Some("effect") => {
                app.editor_height_hint = Some(520.0);
                app.effect_editor = app.project.mixer.channels.iter().flat_map(|m| m.inserts.iter()).map(|i| i.id).next();
                app.editor_view = EditorView::Effect;
            }
            Some(p) if p.starts_with("effect:") => {
                // open a fresh insert of the named effect on the first mixer channel (demo/screenshot aid)
                let type_id = &p["effect:".len()..];
                if let (Some(fx), Some(mixer_id)) = (rawdawg_effects::CATALOG.iter().find(|f| f.type_id == type_id), app.project.mixer.channels.first().map(|m| m.id)) {
                    let mut inst = rawdawg_project::Instance::native(fx.type_id, serde_json::Value::Null);
                    inst.display_name = fx.name.to_owned();
                    let iid = inst.id;
                    app.apply(rawdawg_project::Command::AddInsert { mixer_id, instance: inst, index: None });
                    app.effect_editor = Some(iid);
                    app.editor_height_hint = Some(560.0);
                    app.editor_view = EditorView::Effect;
                } else {
                    app.status_line = format!("Unknown effect {type_id}");
                }
            }
            Some("save-as") => app.open_save_as(),
            Some("open-dialog") => app.show_open_window(),
            Some("settings") => {
                app.show_settings = true;
                app.prefs.input_enabled = true;
            }
            Some("plugins") => {
                // Settings › Plugins with the browser filtered to the catalog (screenshot aid)
                app.show_settings = true;
                app.browser_search = "rawDAWg".into();
                app.editor_view = EditorView::Mixer;
                app.mixer.add_open = true;
            }
            Some("export") => {
                app.export.open = true;
                app.export.stems = true;
                app.transport_mode = TransportMode::Song;
            }
            Some("automation") => {
                app.editor_view = EditorView::Automation;
                app.automation.curve = app.project.automation.first().map(|c| c.id);
                app.transport_mode = TransportMode::Song;
            }
            Some("graph") => {
                app.synth_panel.advanced = true;
                app.synth_panel.graph.scope = rawdawg_synthesizer::graph::Scope::Voice;
                app.synth_panel.graph.focus_frames = 4;
            }
            Some(other) => app.status_line = format!("Unknown --ui-preset {other}"),
            None => {}
        }
        if let (None, Some(p)) = (&opened_dir, &project_to_open) {
            // it did not open: an interrupted Save As may have left it beside its name
            app.notice_leftovers(p);
        }
        if let Some(dir) = opened_dir {
            // the lock it was read under (or why it opens read-only), and the recovery check
            match startup_lock {
                Some(Ok(l)) => app.files.lock = Some(l),
                Some(Err(e)) => app.files.read_only = Some(e.to_string()),
                None => {}
            }
            // a copy open read-only beside a running one: that one's autosaves are not a crash
            if app.files.read_only.is_none() && app.autosave_enabled {
                app.files.recovery = rawdawg_project::recovery_candidates(&dir);
            }
            app.notice_leftovers(&dir);
            app.files.last_autosave = Some(std::time::Instant::now());
            // its takes that a crash left out, as when it is opened later
            app.files.takes_owed = app.files.lock.is_some() && app.files.read_only.is_none() && app.autosave_enabled;
            app.settle_takes();
        }
        // never-saved projects of an earlier session that ended without closing: now, or once
        // the opened project's own offer is answered
        if app.autosave_enabled {
            if app.files.recovery.is_empty() {
                app.offer_unsaved_recovery();
            } else {
                app.files.unsaved_offer_pending = true;
            }
        }
        app
    }

    /// Recreate main-thread synth mirrors from the project's instrument states.
    pub(crate) fn rebuild_mirrors(&mut self) {
        // assets must resolve even when no audio device is open (editing/offline mode)
        self.assets.sync(self.project_path.clone(), &self.project);
        self.synth_mirrors.clear();
        // another document (open, new, recover since): its plugins hold what it stores, not what
        // one of the same id held in the last document. An engine's next plan loads that into
        // them; without one they are made anew when they are needed
        if self.edits_session != self.session && !matches!(self.audio, AudioState::Running(_)) {
            let fingerprints = &mut self.live_fingerprints;
            self.other_mirrors.retain(|id, p| {
                let hosted = rawdawg_plugin_host::is_hosted(p.as_ref());
                if hosted {
                    fingerprints.remove(id);
                }
                !hosted
            });
        }
        // hosted plugin instances stay alive while their project instance exists
        let project = &self.project;
        self.other_mirrors.retain(|id, p| rawdawg_plugin_host::is_hosted(p.as_ref()) && project.instance(*id).is_some());
        for c in &self.project.channels {
            if c.instrument.type_id.as_str() == rawdawg_types::ids::native_types::SYNTH {
                let mut s = Synth::default();
                if let Ok(bytes) = serde_json::to_vec(&c.instrument.state)
                    && !c.instrument.state.is_null()
                    && c.instrument.state.as_object().is_some_and(|o| !o.is_empty())
                    && let Err(e) = s.load_state(&bytes)
                {
                    log::warn!("instrument state for {} invalid: {e}; using default patch", c.name);
                }
                self.synth_mirrors.insert(c.instrument.id, s);
            }
        }
        // an audition keeps showing on its instrument; one of another document (open, new,
        // recover since), or whose instrument is gone, ends
        if self.edits_session != self.session {
            self.synth_panel.audition = None;
        }
        if let Some(a) = &self.synth_panel.audition {
            match self.synth_mirrors.get_mut(&a.instance) {
                Some(m) => {
                    let _ = m.set_patch(a.patch.clone());
                }
                None => self.synth_panel.audition = None,
            }
        }
    }

    /// Compile the project and hand the plan to the engine (off the audio thread).
    /// The project as the engine plays it: the document plus listening-only adjustments that
    /// are never saved (a sound being auditioned and an Evolve preview's level match, or an
    /// autosave being compared).
    pub(crate) fn engine_project(&self) -> rawdawg_project::Project {
        // comparing a recovery candidate: the engine plays the autosave (listening only)
        if let Some(c) = self.files.compare.as_ref().filter(|_| self.auditioning_autosave()) {
            return c.autosave.clone();
        }
        let mut project = self.project.clone();
        // the audition plays in place of its instrument's sound, which the document keeps
        if let Some(a) = &self.synth_panel.audition
            && let Some(ch) = project.channels.iter_mut().find(|c| c.instrument.id == a.instance)
        {
            ch.instrument.state = serde_json::to_value(&a.patch).unwrap_or(serde_json::Value::Null);
            if let Some(trim) = self.synth_panel.evolve.preview_trim_db.filter(|_| a.source == synth_panel::AuditionSource::Evolve) {
                ch.gain_db.0 += f64::from(trim);
            }
        }
        project
    }

    /// The table sender of `instance`'s running synth when that synth plays the document. Every
    /// live table producer (the wave editor, the morph pad) sends through it: while the plan the
    /// engine took plays a recovery autosave being compared, its synths are the autosave's, which
    /// must sound as it was saved, so there is none (reviews 6234443166, 6234620738).
    pub(crate) fn document_table_sender(&mut self, instance: rawdawg_types::InstanceId) -> Option<&mut rawdawg_synthesizer::TableSender> {
        if self.senders_play_autosave {
            return None;
        }
        self.table_senders.get_mut(&instance)
    }

    /// Whether the engine plays a recovery autosave being compared instead of the document:
    /// the document's live edits are not delivered meanwhile (they wait, and are sent once the
    /// document plays again), so the autosave sounds as it was saved.
    pub(crate) fn auditioning_autosave(&self) -> bool {
        self.files.compare.as_ref().is_some_and(|c| c.listen_autosave) && !self.files.recovery.is_empty()
    }

    /// A new engine plays (a device change, a restart): it has none of the old engine's
    /// processors and none of its command numbers. Every change still on its way is sent to the
    /// new one, its first plan is checked against every live edit, and it is told how to play.
    pub(crate) fn engine_started(&mut self) {
        self.forget_engine_bindings();
        self.sync_live_route();
        self.replay_all_edits = true;
        for p in &mut self.params_in_flight {
            p.seq = None;
        }
        self.recompile();
        // the new engine starts where the playhead is (set while audio was off, too),
        // with the controls the old one had (it starts in Pattern mode, stopped)
        self.send(EngineCommand::SeekTick(self.offline_playhead));
        for cmd in self.engine_controls() {
            self.send(cmd);
        }
    }

    /// The engine that played is gone (stopped or replaced): none of its processors is reachable
    /// any more. Their table senders go, and so do the native processors' fingerprints, so the
    /// next engine's first plan builds each of them anew and hands out its new sender (a
    /// carry-over would keep the old engine's sender, whose synth is gone, and the waiting wave
    /// edits would never reach the new one; review 6235180368). A hosted plugin keeps its
    /// fingerprint: its one live instance outlives engines.
    fn forget_engine_bindings(&mut self) {
        self.table_senders.clear();
        self.senders_play_autosave = false;
        let others = &self.other_mirrors;
        self.live_fingerprints.retain(|id, _| others.get(id).is_some_and(|m| rawdawg_plugin_host::is_hosted(m.as_ref())));
    }

    pub(crate) fn recompile(&mut self) {
        // a rebuild from the project as it is now supersedes any that is waiting
        self.recompile_pending = false;
        self.forget_edits_of_other_documents();
        let auditioning = self.auditioning_autosave();
        let mut project = self.engine_project();
        // the assets of the project the engine plays (an autosave being compared may have more)
        self.assets.sync(self.project_path.clone(), &project);
        let AudioState::Running(sys) = &mut self.audio else { return };
        project.sample_rate_hz = sys.sample_rate;
        self.plan_revision += 1;
        // a take is read with the tempo its recording started under (its plan's revision)
        let tempo = project.tempo_map().ok();
        // retired plans are dropped here (off RT): hosted plugins hand their audio halves back
        sys.handle.collect_retired();
        for m in self.other_mirrors.values_mut() {
            if let Some(live) = rawdawg_plugin_host::hosted_mut(m.as_mut()) {
                live.collect_returns();
            }
        }
        // an autosave is played as it was saved: a native processor holding the document's live
        // edits is built from the autosave, not carried over into it, and so is one a wave editor
        // table has still to reach (its fingerprint says it holds that edit; the table is held
        // back while the autosave plays; review 6234939784)
        let fingerprints = if auditioning {
            let mut f = self.live_fingerprints.clone();
            for (instance, _) in &self.live_edits {
                if self.synth_mirrors.contains_key(instance) || self.other_mirrors.get(instance).is_some_and(|m| !rawdawg_plugin_host::is_hosted(m.as_ref())) {
                    f.remove(instance);
                }
            }
            f.retain(|instance, _| !self.synth_panel.waveform.has_waiting_table(*instance));
            std::borrow::Cow::Owned(f)
        } else {
            std::borrow::Cow::Borrowed(&self.live_fingerprints)
        };
        // the document's hosted plugins play as they are now while the autosave is compared: one
        // live instance serves both versions, and the autosave's state loaded into it would
        // replace the document's unsaved edits (the Compare view says so; review 6186630301)
        let keep_live: Option<std::collections::HashSet<rawdawg_types::InstanceId>> = auditioning.then(|| {
            let project = &self.project;
            self.other_mirrors.iter().filter(|(id, m)| rawdawg_plugin_host::is_hosted(m.as_ref()) && project.instance(**id).is_some()).map(|(id, _)| *id).collect()
        });
        let mut externals = crate::plugins::AppExternals {
            host: &mut self.plugin_host,
            mirrors: &mut self.other_mirrors,
            live_fingerprints: &self.live_fingerprints,
            keep_live: keep_live.as_ref(),
            unavailable: Vec::new(),
            live_ids: Vec::new(),
        };
        let compiled =
            rawdawg_audio_engine::compile_with(&project, self.plan_revision, rawdawg_audio_io::stream::MAX_CHUNK_FRAMES, &self.limits, &fingerprints, &self.assets, &mut externals);
        let unavailable = std::mem::take(&mut externals.unavailable);
        let live_ids = std::mem::take(&mut externals.live_ids);
        match compiled {
            Ok(out) => {
                sys.handle.collect_retired();
                // the autosave being compared gets none of the document's live edits
                let replays = if auditioning { Vec::new() } else { replays_for(&out.plan, &mut self.live_edits, self.replay_all_edits, &self.synth_mirrors, &self.other_mirrors) };
                match self.record.publish_plan(&mut sys.handle, out.plan, tempo) {
                    Ok(_) => {
                        self.plan_error = None;
                        // the document's processors hold its live edits again once this plan
                        // (and the changes sent after it) plays; an autosave's never do
                        self.replay_all_edits = auditioning;
                        // sent after the plan: they wait for it and reach the processors it built
                        for (instance, id, value) in replays {
                            self.params_in_flight.retain(|p| (p.instance, p.id) != (instance, id));
                            self.params_in_flight.push(ParamInFlight { instance, id, value, seq: None });
                        }
                        // the old worker stops when replaced; the retired plan's streams go with it
                        self.stream_worker = out.stream_worker;
                        if !out.missing_plugins.is_empty() {
                            let why = if unavailable.is_empty() { out.missing_plugins.join("; ") } else { unavailable.join("; ") };
                            self.status_line = format!("{} plugin(s) not available (state preserved): {why}", out.missing_plugins.len());
                        }
                        self.plugin_host.mark_live(live_ids);
                        let before = std::mem::replace(&mut self.live_fingerprints, out.fingerprints);
                        // a kept plugin still holds the document's state: the plan after the
                        // comparison does not load the document's saved state over its edits
                        for id in keep_live.iter().flatten() {
                            match before.get(id) {
                                Some(f) => self.live_fingerprints.insert(*id, *f),
                                None => self.live_fingerprints.remove(id),
                            };
                        }
                        self.slots = out.slots;
                        let rebuilt: Vec<rawdawg_types::InstanceId> = out.table_senders.iter().map(|(id, _)| *id).collect();
                        for id in &rebuilt {
                            self.voice_pools.insert(*id, project.instance(*id).map_or(0, |i| voice_count(&i.state)));
                        }
                        for (id, sender) in out.table_senders {
                            self.table_senders.insert(id, sender);
                        }
                        self.senders_play_autosave = auditioning;
                        waveform::forget_superseded_table(self, &rebuilt);
                        waveform::replay_open_edit(self, &rebuilt);
                        self.table_senders.retain(|id, _| self.live_fingerprints.contains_key(id));
                        self.voice_pools.retain(|id, _| self.live_fingerprints.contains_key(id));
                    }
                    Err(_) => {
                        // rebuilt from the project once the audio thread has taken the earlier plans
                        self.plan_error = Some("engine busy; change not applied yet".to_owned());
                        self.recompile_pending = true;
                    }
                }
            }
            Err(e) => {
                if matches!(e, rawdawg_audio_engine::CompileError::Limit(_)) {
                    // a project the engine cannot play must not go on sounding like the last one
                    // that fitted: play nothing until it is edited back within the budget
                    let empty = rawdawg_audio_engine::Plan::empty(sys.sample_rate, rawdawg_audio_io::stream::MAX_CHUNK_FRAMES);
                    if sys.handle.publish_plan(empty).is_ok() {
                        self.live_fingerprints.clear();
                        self.table_senders.clear();
                    } else {
                        self.recompile_pending = true;
                    }
                }
                self.plan_error = Some(e.to_string());
            }
        }
    }

    /// How many sends `cmd` adds to the mixer (negative: removes).
    fn sends_added(&self, cmd: &Command) -> isize {
        match cmd {
            Command::SetMixerSends { id, sends } => sends.len() as isize - self.project.mixer_channel(*id).map_or(0, |m| m.sends.len()) as isize,
            Command::AddMixerChannel { channel, .. } => channel.sends.len() as isize,
            Command::Batch { commands } => commands.iter().map(|c| self.sends_added(c)).sum(),
            _ => 0,
        }
    }

    /// Persist preferences unless this is a headless test instance.
    pub(crate) fn save_prefs(&self) {
        #[cfg(test)]
        self.prefs_saves.set(self.prefs_saves.get() + 1);
        if self.persist_prefs
            && let Err(e) = self.prefs.save()
        {
            log::warn!("could not save preferences: {e}");
        }
    }

    /// Record that the live processor already holds `state` (applied through live events or
    /// table handoff), so the next recompile carries it over. Call it before committing `state`:
    /// the processor holds it only when it already held the committed state the edit started
    /// from. When that state never reached the engine (a preset load whose plan is still waiting
    /// to be rebuilt), the processor plays an older one, and the rebuild replaces it instead.
    pub(crate) fn mark_live_state(&mut self, instance_id: rawdawg_types::InstanceId, type_id: &str, state: &serde_json::Value) {
        // the processors that play are the autosave's being compared: they hold none of it
        if self.auditioning_autosave() {
            return;
        }
        // a synth plays with the voices it was built with: more of them take a rebuild, or a sound
        // saved with 64 voices would play 32 until the project is opened again (issue #124)
        if type_id == rawdawg_synthesizer::TYPE_ID && self.voice_pools.get(&instance_id).is_some_and(|built| voice_count(state) > *built) {
            self.recompile_pending = true;
            return;
        }
        let committed = self.project.instance(instance_id).map(|i| rawdawg_audio_engine::fingerprint_state(type_id, &i.state));
        if committed.is_some() && self.live_fingerprints.get(&instance_id) == committed.as_ref() {
            self.live_fingerprints.insert(instance_id, rawdawg_audio_engine::fingerprint_state(type_id, state));
        }
    }

    /// Rebuild the plan when one is waiting and the engine has room for it (once per UI frame).
    fn retry_recompile(&mut self) {
        // retired plans make room for the next swap; commands sent after a waiting plan wait for it
        if let AudioState::Running(sys) = &mut self.audio
            && sys.handle.collect_retired() > 0
        {
            // hosted plugins in a retired plan hand their audio halves back (as in `recompile`)
            for m in self.other_mirrors.values_mut() {
                if let Some(live) = rawdawg_plugin_host::hosted_mut(m.as_mut()) {
                    live.collect_returns();
                }
            }
        }
        if self.recompile_pending && matches!(&self.audio, AudioState::Running(sys) if sys.handle.can_publish_plan()) {
            self.recompile();
        }
    }

    /// Send `cmd` to the engine. A transport command (Play, Stop, Pause, a Rec switch, the mode)
    /// waits its turn behind those the engine's full queue refused, and is sent again until it
    /// is taken; `false` only when too many already wait (the click is refused, and says so).
    pub(crate) fn send(&mut self, cmd: EngineCommand) -> bool {
        match &cmd {
            // a panic lets go of every key the display shows
            EngineCommand::Panic { source: None } => self.held_notes.clear(),
            EngineCommand::Panic { source: Some(s) } => self.held_notes.track(&TimedEvent::new(0, *s, 0, rawdawg_types::events::EventKind::AllNotesOff { source: Some(*s) })),
            EngineCommand::Live { event, .. } | EngineCommand::LiveAt { event, .. } if event.source == EventSource::Mouse => self.held_notes.track(event),
            _ => {}
        }
        if !recording::is_transport(&cmd) {
            let param = self.param_of(&cmd);
            let auditioning = self.auditioning_autosave();
            if let Some(engine) = engine_handle!(self) {
                match param {
                    // numbered: kept until a report says a processor applied it (settle_params)
                    Some((instance, id, value)) => {
                        self.live_edits.insert((instance, id));
                        // not to the autosave being compared: sent once the document plays again
                        let seq = if auditioning { None } else { engine.send_numbered(cmd).ok() };
                        // the newest change of a parameter is the one that has to arrive
                        self.params_in_flight.retain(|p| (p.instance, p.id) != (instance, id));
                        self.params_in_flight.push(ParamInFlight { instance, id, value, seq });
                    }
                    None => {
                        let _ = engine.send(cmd);
                    }
                }
            }
            return true;
        }
        // a Rec switch, or Play, Stop or Pause while a recording is armed, starting or open,
        // starts or ends one: the session holds until the engine applied it (RecordState::fence)
        let fences = matches!(cmd, EngineCommand::SetRecording(_))
            || (matches!(
                cmd,
                EngineCommand::Play | EngineCommand::PlayWithCountIn { .. } | EngineCommand::PlayWithCountInBars { .. } | EngineCommand::Stop | EngineCommand::Pause
            ) && (self.record.armed || self.record.start_sent || self.record.take.is_some()));
        let stops = matches!(cmd, EngineCommand::Stop | EngineCommand::Pause);
        if !self.record.queue_transport(cmd, fences) {
            self.status_line = "The audio engine is not taking commands: try again in a moment".into();
            return false;
        }
        if stops {
            // a recording asked to start (Play with Rec on) is not starting any more
            self.record.start_sent = false;
        }
        if let Some(engine) = engine_handle!(self) {
            self.record.deliver_pending(engine);
        }
        true
    }

    /// The instance, parameter and value a command changes, if it changes one.
    fn param_of(&self, cmd: &EngineCommand) -> Option<(rawdawg_types::InstanceId, rawdawg_types::ParamId, f32)> {
        match cmd {
            EngineCommand::Param { instance, id, value } => Some((*instance, *id, *value)),
            EngineCommand::Live { channel, event } | EngineCommand::LiveAt { channel, event, .. } => match event.kind {
                rawdawg_types::events::EventKind::Param { id, value } => self.project.channel(*channel).map(|c| (c.instrument.id, id, value)),
                _ => None,
            },
            _ => None,
        }
    }

    /// Settle parameter changes with the engine (once per UI frame): forget those a processor
    /// applied, and send again, oldest first and with the value each control shows now, those the
    /// queue refused or the engine dropped (stops when the queue is full again).
    fn settle_params(&mut self) {
        let Some(engine) = engine_handle!(self) else {
            self.params_in_flight.clear();
            return;
        };
        while let Some(r) = engine.poll_param_report() {
            // a report on an older send of a parameter changed since is not about the latest value
            if let Some(k) = self.params_in_flight.iter().position(|p| p.seq == Some(r.seq)) {
                if r.applied {
                    self.params_in_flight.remove(k);
                } else {
                    self.params_in_flight[k].seq = None;
                }
            }
        }
        // a change is sent again with the value its control shows now, or its own when no control
        // shows it (a mapped effect whose editor never opened). Undo, Redo and another document
        // drop the changes they supersede explicitly (`drop_superseded`,
        // `forget_edits_of_other_documents`; reviews 6186630301, 6187303019)
        self.forget_edits_of_other_documents();
        let project = &self.project;
        self.params_in_flight.retain(|p| project.instance(p.instance).is_some());
        // the autosave being compared plays: the document's changes wait until it plays again
        if self.auditioning_autosave() {
            return;
        }
        for k in 0..self.params_in_flight.len() {
            let ParamInFlight { instance, id, value, seq } = self.params_in_flight[k];
            if seq.is_some() {
                continue;
            }
            let shown = self.synth_mirrors.get(&instance).and_then(|m| m.param(id)).or_else(|| self.other_mirrors.get(&instance).and_then(|m| m.param(id))).unwrap_or(value);
            let Some(engine) = engine_handle!(self) else { return };
            match engine.send_numbered(EngineCommand::Param { instance, id, value: shown }) {
                Ok(n) => self.params_in_flight[k] = ParamInFlight { instance, id, value: shown, seq: Some(n) },
                Err(_) => return,
            }
        }
    }

    /// Apply a persistent command as one undo entry and recompile.
    pub(crate) fn apply(&mut self, cmd: Command) {
        let _ = self.try_apply(cmd);
    }

    /// Apply a persistent command as one undo entry and recompile; returns whether it was accepted.
    pub(crate) fn try_apply(&mut self, cmd: Command) -> bool {
        let added = self.sends_added(&cmd);
        let total: usize = self.project.mixer.channels.iter().map(|m| m.sends.len()).sum();
        if added > 0 && total as isize + added > self.limits.max_sends as isize {
            self.status_line = format!("Edit rejected: a project plays at most {} sends ({total} now); remove one first", self.limits.max_sends);
            return false;
        }
        match self.history.apply(&mut self.project, cmd) {
            Ok(()) => {
                piano_roll::reconcile_selection(self);
                self.rebuild_mirrors_if_needed();
                self.recompile();
                if !matches!(self.audio, AudioState::Running(_)) {
                    // no plan is compiled without a device: report stand-ins from the model instead
                    let missing = missing_plugin_notes(&self.project, &self.plugin_host);
                    if !missing.is_empty() {
                        self.status_line = format!("{} plugin(s) not available (state preserved): {}", missing.len(), missing.join("; "));
                    }
                }
                true
            }
            Err(e) => {
                self.status_line = format!("Edit rejected: {e}");
                false
            }
        }
    }

    fn rebuild_mirrors_if_needed(&mut self) {
        self.other_mirrors.retain(|id, _| self.project.instance(*id).is_some());
        let synth_ids: Vec<_> =
            self.project.channels.iter().filter(|c| c.instrument.type_id.as_str() == rawdawg_types::ids::native_types::SYNTH).map(|c| c.instrument.id).collect();
        if synth_ids.len() != self.synth_mirrors.len() || synth_ids.iter().any(|i| !self.synth_mirrors.contains_key(i)) {
            self.rebuild_mirrors();
        }
    }

    /// Folder that holds this project's managed assets; unsaved projects get a
    /// per-user working folder so imports never depend on naming the project first.
    pub(crate) fn working_dir(&mut self) -> Option<PathBuf> {
        if let Some(p) = self.project_path.clone() {
            if let Some(why) = self.not_ours(&p) {
                self.status_line = why;
                return None;
            }
            return Some(p);
        }
        // a never-saved project keeps its media in its per-user folder (Save still asks where)
        let dir = self.unsaved_dir()?;
        // locked before anything is written into it (another window may hold it)
        if self.files.lock.is_none() {
            match rawdawg_project::lock::ProjectLock::acquire_working(&dir, false) {
                Ok(l) => self.files.lock = Some(l),
                Err(e) => {
                    self.status_line = format!("The working folder {} cannot be used ({e}); use Save As", dir.display());
                    return None;
                }
            }
        }
        if let Some(why) = self.not_ours(&dir) {
            self.status_line = why;
            return None;
        }
        // the committed project, as an autosave (`History::committed`): an open gesture's preview
        // is no edit, and this manifest is offered for recovery like one
        let committed = self.history.committed(&self.project);
        if let Err(e) = rawdawg_project::save_project_dir(&dir, &committed) {
            self.status_line = format!("The working folder {} cannot be written ({e}); use Save As", dir.display());
            return None;
        }
        self.project_path = Some(dir.clone());
        self.status_line = format!("Working folder {}", dir.display());
        Some(dir)
    }

    /// What to say when [`Self::working_dir`] had no folder: its own reason, if it gave one.
    pub(crate) fn why_no_folder(&self, for_what: &str) -> String {
        if self.status_line.is_empty() { format!("No writable folder for {for_what}") } else { self.status_line.clone() }
    }

    /// Import a WAV/FLAC/MP3 as a sampler channel or an .sf2 as a SoundFont channel.
    /// Sample rate used for display when audio is off.
    pub(crate) fn audio_sample_rate(&self) -> f32 {
        match &self.audio {
            AudioState::Running(s) => s.sample_rate.0 as f32,
            _ => 48_000.0,
        }
    }

    /// Import a Standard MIDI File: one synth channel (and mixer channel) per imported
    /// track, one pattern holding every track's notes/controllers, a playlist track with
    /// the pattern as a clip, and — when the project has no notes yet — its tempo and
    /// meter maps. One undo step. Warnings go to the status line.
    pub(crate) fn import_midi_file(&mut self, path: &std::path::Path) {
        if self.held_for_saving() || self.import_waits_for_an_edit() {
            return;
        }
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                self.status_line = format!("Could not read {}: {e}", path.display());
                return;
            }
        };
        let name = path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "MIDI".into());
        let imp = match rawdawg_project::smf::import(&bytes, &name) {
            Ok(i) => i,
            Err(e) => {
                self.status_line = format!("MIDI import failed: {e}");
                return;
            }
        };
        let master = self.project.mixer.master_id;
        let patch = serde_json::to_value(rawdawg_synthesizer::Patch::default()).unwrap_or(serde_json::Value::Null);
        let mut commands = Vec::new();
        let mut lanes = Vec::new();
        for t in &imp.tracks {
            let mixer = rawdawg_project::MixerChannel {
                id: rawdawg_types::MixerChannelId::new(),
                name: t.name.clone(),
                color: None,
                gain_db: rawdawg_types::units::Db::UNITY,
                pan: rawdawg_types::units::Pan::CENTER,
                mute: false,
                solo: false,
                inserts: vec![],
                sends: vec![],
                output_id: Some(master),
            };
            let label = match t.program {
                Some(pg) => format!("{} (program {})", t.name, pg + 1),
                None => t.name.clone(),
            };
            let channel = rawdawg_project::Channel {
                id: rawdawg_types::ChannelId::new(),
                name: label,
                color: None,
                instrument: rawdawg_project::Instance::native(rawdawg_types::ids::native_types::SYNTH, patch.clone()),
                gain_db: rawdawg_types::units::Db::UNITY,
                pan: rawdawg_types::units::Pan::CENTER,
                mute: false,
                solo: false,
                mixer_id: mixer.id,
            };
            lanes.push(rawdawg_project::Lane { channel_id: channel.id, notes: t.notes.clone(), controllers: t.controllers.clone() });
            commands.push(Command::AddMixerChannel { channel: mixer, index: None });
            commands.push(Command::AddChannel { channel, index: None });
        }
        let pattern = rawdawg_project::Pattern {
            id: rawdawg_types::PatternId::new(),
            name: name.clone(),
            color: None,
            length_ticks: imp.length_ticks,
            steps: 16,
            step_ticks: rawdawg_types::units::Tick(rawdawg_types::units::PPQ / 4),
            lanes,
        };
        let pid = pattern.id;
        commands.push(Command::AddPattern { pattern });
        let track = rawdawg_project::Track { id: rawdawg_types::TrackId::new(), name: name.clone(), color: None, mute: false, solo: false, height: None, mixer_id: None };
        let tid = track.id;
        commands.push(Command::AddTrack { track, index: None });
        commands.push(Command::AddClip {
            clip: rawdawg_project::Clip {
                split_from: None,
                id: rawdawg_types::ClipId::new(),
                track_id: tid,
                start_tick: rawdawg_types::units::Tick::ZERO,
                length_ticks: imp.length_ticks,
                muted: false,
                content: rawdawg_project::ClipContent::Pattern { pattern_id: pid, source_offset_ticks: rawdawg_types::units::Tick::ZERO, looped: false },
            },
        });
        let project_empty = self.project.patterns.iter().all(|p| p.lanes.iter().all(|l| l.notes.is_empty()));
        let mut took_maps = false;
        if project_empty {
            commands.push(Command::SetTempoMap { tempo: imp.tempo.clone() });
            commands.push(Command::SetMeterMap { meter: imp.meter.clone() });
            took_maps = true;
        }
        // (shown as part of the import: its Undo shows the pattern before it again, and the roll's
        // selection follows both switches; review 6470233535)
        commands.push(Command::SelectPattern { id: Some(pid) });
        let import = Command::Batch { commands };
        // all of it or nothing: a file can hold more than a project may (tracks, notes), and with
        // that in it no save would accept the project
        let mut with_it = self.project.clone();
        let fits = import.clone().apply(&mut with_it).map_err(|e| e.to_string()).and_then(|_| rawdawg_project::validate(&with_it).map_err(|e| e.to_string()));
        if let Err(e) = fits {
            self.status_line = format!("MIDI import failed: the project could not be saved with it ({e})");
            return;
        }
        if !self.try_apply(import) {
            return;
        }
        let mut msg = format!("Imported {} MIDI track(s) from {} as pattern “{name}” on a new playlist track", imp.tracks.len(), path.display());
        if took_maps {
            msg.push_str("; tempo and meter maps taken from the file");
        } else if imp.tempo.len() > 1 || imp.meter.len() > 1 {
            msg.push_str("; the file's tempo/meter changes were not applied (project already has notes)");
        }
        // (what became of the file's maps is of interest only where they are used)
        let warnings: Vec<String> = imp.warnings.into_iter().chain(imp.map_warnings.into_iter().filter(|_| took_maps)).collect();
        if !warnings.is_empty() {
            msg.push_str(&format!(" — {}", warnings.join("; ")));
        }
        self.status_line = msg;
    }

    /// [`import_media`] into the open project. A sound it has, whose file was missing or damaged,
    /// plays again.
    fn import_media(&mut self, dir: &std::path::Path, path: &std::path::Path) -> Result<rawdawg_project::Asset, String> {
        let imported = import_media(dir, path, &self.project.assets)?;
        if imported.restored {
            self.asset_restored(&imported.asset.id);
        }
        Ok(imported.asset)
    }

    /// The file of one of the project's assets was missing or damaged and is whole again: what
    /// was read from it before goes, and whatever plays it is built anew (a processor carried
    /// over into the next plan would keep the old sound, or none).
    pub(crate) fn asset_restored(&mut self, id: &rawdawg_types::AssetId) {
        // a controller's change still resting is only in the control dropped below
        self.commit_midi_changes(true);
        self.files.damaged.retain(|(_, damaged)| damaged != id);
        self.assets.forget(id);
        self.playlist.forget_waveform(id);
        // (the engine may play an autosave being compared: its instances are the document's)
        let playing = self.engine_project();
        for p in [&self.project, &playing] {
            for i in p.channels.iter().map(|c| &c.instrument).chain(p.mixer.channels.iter().flat_map(|m| &m.inserts)) {
                if i.format == rawdawg_project::PluginFormat::Native && rawdawg_project::commands::refers_to_asset(&i.state, id) {
                    self.live_fingerprints.remove(&i.id);
                    self.other_mirrors.remove(&i.id);
                }
            }
        }
        self.recompile();
    }

    /// Import a file into the project's managed assets (no channel). Returns the asset id.
    pub(crate) fn import_asset_only(&mut self, path: &std::path::Path) -> Result<String, String> {
        if self.held_for_saving() || self.import_waits_for_an_edit() {
            return Err(self.status_line.clone());
        }
        self.status_line.clear();
        let Some(dir) = self.working_dir() else { return Err(self.why_no_folder("assets")) };
        let asset = self.import_media(&dir, path).map_err(|e| format!("Import failed: {e}"))?;
        let id = asset.id.to_string();
        if self.project.assets.iter().all(|a| a.id != asset.id) {
            self.apply(Command::AddAsset { asset });
        }
        Ok(id)
    }

    /// Import a sound as a new channel that plays it (a MIDI file as the tracks it has).
    pub(crate) fn import_file_as_channel(&mut self, path: &std::path::Path) {
        if self.held_for_saving() || self.import_waits_for_an_edit() {
            return;
        }
        self.status_line.clear();
        let Some(dir) = self.working_dir() else {
            self.status_line = self.why_no_folder("assets");
            return;
        };
        let asset = match self.import_media(&dir, path) {
            Ok(a) => a,
            Err(e) => {
                self.status_line = format!("Import failed: {e}");
                return;
            }
        };
        let name = path.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "Sample".into());
        let (type_id, state) = match asset.kind {
            rawdawg_project::AssetKind::Sf2 => (
                rawdawg_types::ids::native_types::SF2,
                serde_json::to_value(rawdawg_sampler::Sf2Patch { asset_id: Some(asset.id.clone()), ..Default::default() }).unwrap_or(serde_json::Value::Null),
            ),
            rawdawg_project::AssetKind::Audio => (
                rawdawg_types::ids::native_types::SAMPLER,
                serde_json::to_value(rawdawg_sampler::SamplerPatch { asset_id: Some(asset.id.clone()), name: name.clone(), ..Default::default() })
                    .unwrap_or(serde_json::Value::Null),
            ),
            rawdawg_project::AssetKind::Midi => {
                self.import_midi_file(path);
                return;
            }
            _ => {
                self.status_line = format!("{} is not a sound, SoundFont or MIDI file", path.display());
                return;
            }
        };
        let master = self.project.mixer.master_id;
        let mixer = rawdawg_project::MixerChannel {
            id: rawdawg_types::MixerChannelId::new(),
            name: name.clone(),
            color: None,
            gain_db: rawdawg_types::units::Db::UNITY,
            pan: rawdawg_types::units::Pan::CENTER,
            mute: false,
            solo: false,
            inserts: vec![],
            sends: vec![],
            output_id: Some(master),
        };
        let channel = rawdawg_project::Channel {
            id: rawdawg_types::ChannelId::new(),
            name,
            color: None,
            instrument: rawdawg_project::Instance::native(type_id, state),
            gain_db: rawdawg_types::units::Db::UNITY,
            pan: rawdawg_types::units::Pan::CENTER,
            mute: false,
            solo: false,
            mixer_id: mixer.id,
        };
        let new_id = channel.id;
        let sampled = (asset.kind == rawdawg_project::AssetKind::Audio).then(|| asset.id.clone());
        self.apply(Command::Batch {
            commands: vec![Command::AddAsset { asset }, Command::AddMixerChannel { channel: mixer, index: None }, Command::AddChannel { channel, index: None }],
        });
        self.selected_channel = Some(new_id);
        self.editor_view = EditorView::Synth;
        let problems = rawdawg_audio_engine::AssetResolver::problems(&self.assets);
        self.status_line = if let Some(why) = sampled.and_then(|id| too_big_for_a_sampler(&self.assets, &id)) {
            format!("Imported, but the new channel is silent: {why}")
        } else if problems.is_empty() {
            format!("Imported {}", path.display())
        } else {
            problems.join("; ")
        };
    }

    /// The project states of the instances that changes are waiting for or were made live on.
    fn pending_states(&self) -> Vec<(rawdawg_types::InstanceId, Option<serde_json::Value>)> {
        let mut ids: Vec<rawdawg_types::InstanceId> = self.params_in_flight.iter().map(|p| p.instance).chain(self.live_edits.iter().map(|(i, _)| *i)).collect();
        ids.sort_unstable_by_key(|i| i.to_string());
        ids.dedup();
        ids.into_iter().map(|id| (id, self.project.instance(id).map(|i| i.state.clone()))).collect()
    }

    /// Undo or Redo changed the project under the changes waiting to be sent and the live edits:
    /// those of an instance whose state the step replaced are superseded (the project says what
    /// it plays now) and dropped, whether or not a control shows them (review 6187303019). Those
    /// of other instances stay.
    fn drop_superseded(&mut self, before: Vec<(rawdawg_types::InstanceId, Option<serde_json::Value>)>) {
        let project = &self.project;
        let replaced: Vec<rawdawg_types::InstanceId> =
            before.into_iter().filter(|(id, state)| project.instance(*id).map(|i| &i.state) != state.as_ref()).map(|(id, _)| id).collect();
        self.params_in_flight.retain(|p| !replaced.contains(&p.instance));
        self.live_edits.retain(|(i, _)| !replaced.contains(i));
    }

    /// Changes waiting to be sent and live edits belong to the document they were made in:
    /// dropped once another one is open (or the same one reopened, or a new one started).
    fn forget_edits_of_other_documents(&mut self) {
        if self.edits_session != self.session {
            self.params_in_flight.clear();
            self.live_edits.clear();
            // an audition belongs to the document it was started in (another one may have an
            // instrument of the same id: a Save As copy)
            self.synth_panel.audition = None;
            self.synth_panel.evolve.preview_trim_db = None;
            // and so do the wave editor's tables waiting for its synths (review 6235180368)
            waveform::forget_waiting_tables(self);
            self.edits_session = self.session;
        }
    }

    /// The project states of the instances that have controls (mirrors).
    fn mirrored_states(&self) -> Vec<(rawdawg_types::InstanceId, serde_json::Value)> {
        let ids = self.synth_mirrors.keys().chain(self.other_mirrors.keys());
        ids.filter_map(|id| self.project.instance(*id).map(|i| (*id, i.state.clone()))).collect()
    }

    /// Rebuild the controls after Undo or Redo from the project, keeping those of every instance
    /// whose state the step did not change (`before`): they hold its live values the project
    /// does not have yet (a mapped controller's change waiting to be committed), which the
    /// processor plays, and which a retry sends and the commit saves (review 6194723090).
    fn rebuild_mirrors_after_step(&mut self, before: Vec<(rawdawg_types::InstanceId, serde_json::Value)>) {
        let mut synths = std::mem::take(&mut self.synth_mirrors);
        let mut others = std::mem::take(&mut self.other_mirrors);
        // hosted instances are the live plugins: `rebuild_mirrors` keeps them itself
        let hosted: Vec<rawdawg_types::InstanceId> = others.iter().filter(|(_, m)| rawdawg_plugin_host::is_hosted(m.as_ref())).map(|(id, _)| *id).collect();
        for id in hosted {
            if let Some(m) = others.remove(&id) {
                self.other_mirrors.insert(id, m);
            }
        }
        self.rebuild_mirrors();
        for (id, state) in before {
            if self.project.instance(id).map(|i| &i.state) != Some(&state) {
                self.reload_hosted_without_engine(id);
                continue;
            }
            if let Some(m) = synths.remove(&id)
                && self.synth_mirrors.contains_key(&id)
            {
                self.synth_mirrors.insert(id, m);
            }
            if let Some(m) = others.remove(&id) {
                self.other_mirrors.entry(id).or_insert(m);
            }
        }
    }

    /// The project's state of hosted plugin `id` changed under its live instance. With an engine
    /// the plan compiled next loads it (`AppExternals`); without one nothing else would, and the
    /// plugin's controls, its next commit and an export would go on with the state that was undone.
    /// An instance with nothing to load (the project stores no state: as added), or that refuses
    /// it, goes: it is made anew from the project when it is needed.
    fn reload_hosted_without_engine(&mut self, id: rawdawg_types::InstanceId) {
        if matches!(self.audio, AudioState::Running(_)) {
            return;
        }
        let Some(live) = self.other_mirrors.get_mut(&id).and_then(|m| rawdawg_plugin_host::hosted_mut(m.as_mut())) else { return };
        let Some(inst) = self.project.instance(id) else { return };
        // (its audio half came back with the last engine's plan)
        live.collect_returns();
        let stored = inst.state.as_object().is_some_and(|o| !o.is_empty());
        let loaded = stored && serde_json::to_vec(&inst.state).is_ok_and(|bytes| live.load_state(&bytes).is_ok());
        if loaded {
            self.live_fingerprints.insert(id, rawdawg_audio_engine::fingerprint_state(inst.type_id.as_str(), &inst.state));
        } else {
            self.other_mirrors.remove(&id);
            self.live_fingerprints.remove(&id);
        }
    }

    /// Undo and redo step through the project, which never holds an audition: one playing ends
    /// first (its instrument shows the sound the step changes).
    fn end_previews_for_history(&mut self) {
        if !self.history.is_held() && !self.history.gesture_active() {
            synth_panel::cancel_audition(self);
        }
    }

    pub(crate) fn undo(&mut self) {
        if !self.history.can_undo() {
            return;
        }
        self.end_previews_for_history();
        let before = self.pending_states();
        let controls = self.mirrored_states();
        if let Ok(label) = self.history.undo(&mut self.project) {
            self.drop_superseded(before);
            piano_roll::reconcile_selection(self);
            self.status_line = format!("Undid: {label}");
            // the document changed under any preview: its level match no longer applies
            self.synth_panel.evolve.preview_trim_db = None;
            self.rebuild_mirrors_after_step(controls);
            self.recompile();
        }
    }

    pub(crate) fn redo(&mut self) {
        if !self.history.can_redo() {
            return;
        }
        self.end_previews_for_history();
        let before = self.pending_states();
        let controls = self.mirrored_states();
        if let Ok(label) = self.history.redo(&mut self.project) {
            self.drop_superseded(before);
            piano_roll::reconcile_selection(self);
            self.status_line = format!("Redid: {label}");
            // the document changed under any preview: its level match no longer applies
            self.synth_panel.evolve.preview_trim_db = None;
            self.rebuild_mirrors_after_step(controls);
            self.recompile();
        }
    }

    pub(crate) fn alloc_note_id(&mut self) -> u32 {
        let id = self.next_note_id;
        self.next_note_id = self.next_note_id.wrapping_add(1).max(1);
        id
    }

    pub(crate) fn live(&mut self, event: TimedEvent) {
        #[cfg(test)]
        self.live_log.push(event);
        // every key press and release, whether or not a channel plays it (tracking twice
        // through `send` is harmless: it is idempotent)
        self.held_notes.track(&event);
        if let Some(channel) = self.selected_channel {
            self.send(EngineCommand::Live { channel, event });
        }
    }

    /// A timestamped MIDI event the device's thread left to the UI (a controller the UI did not
    /// map after all): placed on the audio
    /// stream at the time it was sent plus a steady latency, so delivery jitter (USB, the MIDI
    /// thread, the UI frame) does not move it. Notes normally never come this way
    /// (`crate::live_route`): the UI frame would be part of their latency.
    fn live_timed(&mut self, event: TimedEvent, time: rawdawg_midi::MidiTime) {
        let EventSource::MidiDevice(dev) = event.source else { return self.live(event) };
        if time.is_untimed() {
            return self.live(event);
        }
        let AudioState::Running(sys) = &self.audio else { return self.live(event) };
        // no consistent stamp (no block rendered yet, or the reader kept meeting the writer):
        // as soon as possible
        let Some(stamp) = sys.handle.status.block_stamp() else { return self.live(event) };
        let sr = sys.sample_rate.0;
        let (clock, jitter) = self.midi_clocks.entry(dev).or_default();
        let wall = clock.wall_time(time);
        let target = rawdawg_audio_engine::timing::place_event(jitter, stamp.start_frame, stamp.wall_us, stamp.frames, sr, wall, rawdawg_rt::clock::now_us());
        #[cfg(test)]
        self.live_log.push(event);
        self.held_notes.track(&event);
        if let Some(channel) = self.selected_channel {
            self.send(EngineCommand::LiveAt { channel, event, stream_frame: target });
        }
    }

    /// Add a fresh synth channel below the selected one and select it (one undo step).
    pub(crate) fn add_synth_channel(&mut self) {
        let (cmd, id) = channels::new_synth_channel(&self.project, self.selected_channel);
        self.apply(cmd);
        if self.project.channel(id).is_some() {
            self.selected_channel = Some(id);
            let name = self.project.channel(id).map(|c| c.name.clone()).unwrap_or_default();
            self.status_line = format!("Added {name}: play it on the keys, or open it in the Synth view");
        }
    }

    fn typing_pitch(key: egui::Key) -> Option<i32> {
        use egui::Key::*;
        Some(match key {
            Z => 0,
            S => 1,
            X => 2,
            D => 3,
            C => 4,
            V => 5,
            G => 6,
            B => 7,
            H => 8,
            N => 9,
            J => 10,
            M => 11,
            Comma => 12,
            L => 13,
            Period => 14,
            Semicolon => 15,
            Slash => 16,
            _ => return None,
        })
    }

    /// The typing keyboard: plays nothing (and lets go of its notes) while the main window takes
    /// no keys (`main_window_takes_keys`: also when this frame's Escape closed the file window).
    fn handle_typing(&mut self, ctx: &egui::Context) {
        let text_focused = ctx.memory(|m| m.focused().is_some());
        let modifiers = ctx.input(|i| i.modifiers);
        let release_all = !self.typing_enabled || text_focused || !ctx.input(|i| i.focused) || self.selected_channel.is_none() || !self.main_window_takes_keys(ctx);
        let mut to_send: Vec<TimedEvent> = Vec::new();
        if release_all {
            for (_, (id, pitch)) in self.held.drain() {
                to_send.push(TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, id, pitch));
            }
        } else {
            let events: Vec<egui::Event> = ctx.input(|i| i.events.clone());
            for ev in events {
                if let egui::Event::Key { key, pressed, repeat, .. } = ev {
                    if repeat {
                        continue;
                    }
                    if pressed {
                        if modifiers.ctrl || modifiers.alt || modifiers.command {
                            continue;
                        }
                        let Some(semitone) = Self::typing_pitch(key) else { continue };
                        if self.held.contains_key(&key) {
                            continue;
                        }
                        let pitch = 60 + self.prefs.typing_octave * 12 + semitone;
                        if !(0..=127).contains(&pitch) {
                            continue;
                        }
                        let id = self.alloc_note_id();
                        self.held.insert(key, (id, pitch as u8));
                        to_send.push(TimedEvent::note_on(0, EventSource::TypingKeyboard, 0, id, pitch as u8, self.prefs.typing_velocity));
                    } else if let Some((id, pitch)) = self.held.remove(&key) {
                        to_send.push(TimedEvent::note_off(0, EventSource::TypingKeyboard, 0, id, pitch));
                    }
                }
            }
        }
        for ev in to_send {
            self.live(ev);
        }
    }

    /// The one rule for every reader of the main window's keys (Ctrl+S and the other shortcuts,
    /// the typing keyboard, and the playlist's and piano roll's own keys, which they read while
    /// they are drawn): a key counts only when no file window (Save As, Open) held the main
    /// window as this frame began (`held_this_frame`: also when that window closed during the
    /// frame) and none is open when the key is read. Of the keys of a frame in which a file
    /// window opens, the readers that ran before it opened take theirs (`step` runs before the
    /// menu is drawn: a Ctrl+S in the frame File › Open… is clicked saves, then Open opens) and
    /// those after it none. (egui gives no widget behind the wait box the keyboard focus; these
    /// readers read keys without it.)
    pub(crate) fn main_window_takes_keys(&self, ctx: &egui::Context) -> bool {
        !self.held_this_frame && !self.file_window_blocks_main_window(ctx)
    }

    /// Whether the main window is in the middle of a gesture: a pointer button held on it (a drag,
    /// or a press egui may still turn into one), or an editor's drag not yet ended (a note, clip
    /// or automation drag, a synth control or waveform stroke). A file window opens only from a
    /// main window at rest (ADR 0013 invariant 6): egui keeps a drag going behind a modal layer,
    /// and the editors' gestures would go on changing the project behind the wait box and commit
    /// on release. Once no button is down no drag outlives its frame, also one whose editor was
    /// hidden before the release (`finish_abandoned_gestures`). (The quantize preview holds an
    /// undo gesture without any drag, until its dialog applies or cancels it: no gesture here.)
    pub(crate) fn main_window_mid_gesture(&self) -> bool {
        self.pointer_held
            || self.piano_roll.gesture_active()
            || self.playlist.gesture_active()
            || self.automation.gesture_active()
            || synth_panel::edit_in_progress(self)
            || waveform::edit_in_progress(self)
    }

    /// Ends every editor drag whose release the editor did not see (it was hidden with the
    /// button still down: F6 to F9, a view tab), as its release would have; called at the end of
    /// a frame in which no pointer button is down. Each editor ends its own (its undo gesture,
    /// auditioned notes and working copy with it). Controls' gestures are ended by
    /// `end_control_gestures_left_open`, every frame. The piano roll's drag is the exception: it
    /// follows its own button, so `piano_roll::follow_unseen_gesture` ends it, every frame, also
    /// while another button is held; here the roll only stops its auditioned notes.
    fn finish_abandoned_gestures(&mut self) {
        synth_panel::finish_abandoned(self);
        waveform::finish_abandoned(self);
        piano_roll::finish_abandoned(self);
        automation::finish_abandoned(self);
    }

    /// A control's gesture (a fader, a knob, the tempo: `gesture_owner::of_control`) whose
    /// widget egui no longer drags is over (let go, Escape, which ends egui's drag with the
    /// button still down, or a drag that ended unseen because the control was hidden), and is
    /// committed as the control's release commits it. Called at the end of every frame: a
    /// control drawn when its drag ends commits as it is drawn, before this; one hidden does not
    /// see it, and the frame its drag ended in need not be one with the button up. Only the
    /// widget that owns the gesture counts (one drag at a time), and no other owner's gesture is
    /// touched (the quantize preview's stays, for its dialog).
    fn end_control_gestures_left_open(&mut self, ctx: &egui::Context) {
        if let Some(owner) = self.history.gesture_owner().filter(|o| gesture_owner::is_control(*o))
            && ctx.dragged_id().map(gesture_owner::control) != Some(owner)
        {
            let _ = self.history.commit_gesture(owner);
            self.recompile();
        }
    }

    /// Refuses to open the file window `what` (Save As, the Open window) in the middle of a
    /// gesture (`main_window_mid_gesture`), and says so.
    pub(crate) fn file_window_waits_for_a_gesture(&mut self, what: &str) -> bool {
        let mid = self.main_window_mid_gesture();
        if mid {
            self.status_line = format!("Let go first: {what} does not open in the middle of a drag or an edit");
        }
        mid
    }

    /// Whether a main-window field that commits its draft when it loses the keyboard (alone, or
    /// with Enter) has been left by the user (`SuspendedFields::left_by_the_user`). Read every
    /// frame the field is drawn, in place of its `lost_focus()`.
    pub(crate) fn field_left_by_the_user(&mut self, ctx: &egui::Context, field: &egui::Response) -> bool {
        let takes_keys = self.main_window_takes_keys(ctx);
        self.suspended_fields.left_by_the_user(takes_keys, field)
    }

    /// The input of a frame in which a file window opened (in the frame's logic: Ctrl+S on a
    /// project never saved; while drawing: the File menu, the toolbar's Save, Save and open):
    /// its accessibility actions, keys and typed text still unread when the window opened reach
    /// nothing drawn after it (a rename field's Enter would commit), as in a frame that begins
    /// held (`step`). Called before the main window's first part, between its parts and after
    /// the file dialogs are drawn.
    fn fence_input_after_a_file_window_opened(&self, ctx: &egui::Context) {
        if !self.held_this_frame && self.file_window_blocks_main_window(ctx) {
            file_window::drop_background_accesskit_actions(ctx);
            file_window::keep_keys_for_the_wait_box(ctx);
        }
    }

    /// The main window's shortcuts, under `main_window_takes_keys`. A frame that began with a file
    /// window holding the main window takes none, also when that window closed earlier in the
    /// frame (a Save As that finished, its answer taken before this): only Escape counts, as
    /// that window's Cancel.
    /// The frame's F-keys choose the editor shown, then one decision says whether the piano roll
    /// takes the frame's keys (`piano_roll::takes_keys`), made before any reader takes a key: the
    /// roll then runs Ctrl+S, Undo and Redo in the order they came with its own edits (reviews
    /// 6446538227, 6446893811, 6447185166: a Paste then a Ctrl+S saves the paste; an F7, a Paste
    /// and a Ctrl+Z undo the paste). No key is taken while a file window holds the main window
    /// or a text field has the focus.
    fn decide_editor_keys(&mut self, ctx: &egui::Context) {
        self.piano_roll.takes_keys = false;
        if !self.main_window_takes_keys(ctx) || ctx.memory(|m| m.focused().is_some()) {
            return;
        }
        let (f6, f7, f8, f9) = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::F6),
                i.consume_key(egui::Modifiers::NONE, egui::Key::F7),
                i.consume_key(egui::Modifiers::NONE, egui::Key::F8),
                i.consume_key(egui::Modifiers::NONE, egui::Key::F9),
            )
        });
        if f6 {
            self.editor_view = EditorView::Rack;
        }
        if f7 {
            self.editor_view = EditorView::PianoRoll;
        }
        if f8 {
            self.editor_view = EditorView::Synth;
        }
        if f9 {
            self.editor_view = EditorView::Mixer;
        }
        self.piano_roll.takes_keys = piano_roll::takes_keys(self, ctx);
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        // Escape (a fresh press: holding it does not close one dialog after the other) cancels,
        // in this order: an editor gesture (the editor takes it), an open menu or list (egui
        // closes it), the frontmost dialog (also while its text field has the focus); with none
        // of those it is the panic key below
        let fresh_escape = ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Key { key: egui::Key::Escape, pressed: true, repeat: false, .. })));
        let gesture = self.piano_roll.gesture_active() || self.playlist.gesture_active() || self.automation.gesture_active();
        let escape_cancels = fresh_escape && !gesture && !egui::Popup::is_any_open(ctx);
        if self.held_this_frame {
            // Cancel of the file window that held the main window, if it is still open (once
            // it closed in this frame, the press meant for it closes nothing else)
            if escape_cancels && self.file_window_blocks_main_window(ctx) {
                self.cancel_file_dialog();
                ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            }
            return;
        }
        if escape_cancels && self.close_top_dialog(ctx) {
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            return;
        }
        // Save As or Open opened in its own window during this frame: no shortcuts here either
        if !self.main_window_takes_keys(ctx) {
            return;
        }
        let text_focused = ctx.memory(|m| m.focused().is_some());
        if text_focused {
            return;
        }
        // AltGr arrives as Ctrl+Alt on Windows: a Ctrl+Alt chord is typing, not undo/redo
        let alt = ctx.input(|i| i.modifiers.alt);
        // read before the input lock below (egui's memory and input share the context lock)
        let popup_open = egui::Popup::is_any_open(ctx);
        let (space, esc) = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::Space),
                // Escape cancels a piano-roll gesture first; otherwise it is the panic key
                if self.piano_roll.gesture_active() || self.playlist.gesture_active() || self.automation.gesture_active() || popup_open {
                    false
                } else {
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                },
            )
        });
        // the piano roll, when it takes this frame's keys (`decide_editor_keys`), runs Undo and
        // Redo in order with its own edits
        let roll = self.piano_roll.takes_keys;
        let (redo, undo) = ctx.input_mut(|i| {
            let alt = alt || roll;
            (
                // redo first: egui matches Ctrl+Z "logically", so it also takes Ctrl+Shift+Z
                !alt && (i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::Z))
                    || i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::CTRL, egui::Key::Y))),
                !alt && i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::CTRL, egui::Key::Z)),
            )
        });
        if redo {
            self.redo();
        } else if undo {
            self.undo();
        }
        if space {
            if self.transport_running() {
                self.send(EngineCommand::Stop);
            } else {
                self.play_pressed();
            }
        }
        if esc {
            self.send(EngineCommand::Panic { source: None });
        }
    }

    /// The velocity settings to keep, from the devices as they are now. Whether that is news.
    pub(crate) fn keep_midi_velocities(&mut self) -> bool {
        let now: Vec<_> = self.midi.saved_velocities().into_iter().map(Into::into).collect();
        let changed = self.prefs.midi_velocity != now;
        self.prefs.midi_velocity = now;
        changed
    }

    /// After MIDI devices may have come, gone or been enabled: keep what is new about their
    /// velocity settings (a second device of one name), and say when one plays without its
    /// setting because rawDAWg cannot tell which of several it is.
    pub(crate) fn midi_devices_changed(&mut self) {
        if self.keep_midi_velocities() {
            self.save_prefs();
        }
        let unsettled = |d: &rawdawg_midi::MidiDeviceInfo| d.enabled && d.connected && !self.midi.velocity_choices(&d.id).is_empty();
        let now: Vec<String> = self.midi.devices().into_iter().filter(unsettled).map(|d| d.id).collect();
        if now.iter().any(|id| !self.midi_unsettled.contains(id)) {
            self.status_line = "Several velocity settings fit a MIDI device: choose its own in Settings › MIDI input".into();
        }
        self.midi_unsettled = now;
    }

    fn poll_midi(&mut self) {
        self.midi_rescan_counter += 1;
        if self.midi_rescan_counter.is_multiple_of(60) {
            self.midi.rescan();
            self.midi_devices_changed();
        }
        self.sync_live_route();
        // cancellations still owed (a stopped device's, a full queue's) go out as soon as
        // there is room, without waiting for an event of theirs
        self.live_route.flush();
        if let AudioState::Running(sys) = &mut self.audio {
            sys.handle.flush_panics();
        }
        let events = self.midi.poll();
        if !events.is_empty() {
            self.midi_activity = self.midi_activity.wrapping_add(events.len() as u64);
        }
        let ended = events.iter().any(|e| e.time.is_untimed());
        for input in events {
            self.midi_event(input);
        }
        // a device ended, and its source is cancelled now: another one that took its address is
        // connected at once, not at the next scan
        if ended {
            self.midi.rescan();
            self.midi_devices_changed();
        }
    }

    /// One MIDI event on the UI thread. What the device's thread already sent to the engine
    /// (`routed`) is only shown here; the rest is the UI's to map or play.
    pub(crate) fn midi_event(&mut self, input: rawdawg_midi::MidiEvent) {
        if input.routed {
            #[cfg(test)]
            self.live_log.push(input.event);
            self.held_notes.track(&input.event);
            return;
        }
        // an unplugged device's releases (rawDAWg makes them, untimed: a note-off for each key
        // it held, then its all-notes-off): end the source where its notes went, after
        // everything it sent, with those note-offs
        if input.time.is_untimed()
            && let EventSource::MidiDevice(_) = input.event.source
        {
            if let EventKind::AllNotesOff { source: Some(source) } = input.event.kind {
                let mut releases = std::mem::take(&mut self.ending_releases);
                releases.retain(|e| e.source == source);
                self.end_midi_source(source, &releases);
            } else if self.ending_releases.len() < 4096 {
                self.ending_releases.push(input.event);
            }
            return;
        }
        if self.handle_midi_control(&input.event) {
            return;
        }
        self.live_timed(input.event, input.time);
    }

    /// A MIDI device ended (disabled, or unplugged), its thread stopped: release its held
    /// notes and cancel everything it sent, on the queue its notes travel on so both come after
    /// all of them (without an engine on the direct route: the releases and a panic of that
    /// source through the commands), and let go of its keys in the display.
    pub(crate) fn end_midi_source(&mut self, source: EventSource, releases: &[TimedEvent]) {
        for ev in releases {
            #[cfg(test)]
            self.live_log.push(*ev);
            self.held_notes.track(ev);
        }
        self.held_notes.track(&TimedEvent::new(0, source, 0, EventKind::AllNotesOff { source: Some(source) }));
        if !self.live_route.end_source(source, releases) {
            if let Some(channel) = self.selected_channel {
                for ev in releases {
                    self.send(EngineCommand::Live { channel, event: *ev });
                }
            }
            self.send(EngineCommand::Panic { source: Some(source) });
        }
    }

    /// Keep the direct MIDI route pointed at the running engine, the selected channel and the
    /// controllers the UI handles itself (mapped ones; all of them while MIDI learn waits).
    pub(crate) fn sync_live_route(&mut self) {
        match &mut self.audio {
            AudioState::Running(sys) => {
                if let Some(sender) = sys.handle.take_live_input() {
                    self.live_route.connect(sender, sys.sample_rate.0);
                }
            }
            _ => self.live_route.disconnect(),
        }
        let ui_controls = crate::live_route::UiControls {
            learn: self.midi_learn.is_some(),
            mapped: self.project.midi_mappings.iter().map(|m| crate::live_route::UiControl { device: m.device.clone(), channel: m.channel, cc: m.cc }).collect(),
        };
        self.live_route.set_destination(self.selected_channel, &ui_controls);
    }

    /// What the running engine reports, if one runs.
    pub(crate) fn engine_status(&self) -> Option<&rawdawg_audio_engine::EngineStatus> {
        match &self.audio {
            AudioState::Running(s) => Some(&s.handle.status),
            #[cfg(test)]
            _ => self.test_engine.as_ref().map(|e| &*e.status),
            #[cfg(not(test))]
            _ => None,
        }
    }

    /// The transport plays or counts in: what Stop ends (the toolbar's Stop, Space).
    pub(crate) fn transport_running(&self) -> bool {
        self.engine_status().is_some_and(|s| s.count_in_frames.load(std::sync::atomic::Ordering::Relaxed) > 0 || s.playing.load(std::sync::atomic::Ordering::Relaxed))
    }

    pub(crate) fn is_playing(&self) -> bool {
        match &self.audio {
            AudioState::Running(s) => s.handle.status.playing.load(std::sync::atomic::Ordering::Relaxed),
            _ => false,
        }
    }

    /// The playhead in project ticks: the engine's, or (no engine running) the position set by
    /// the last seek, so seeking and "at the playhead" edits work with audio off too.
    pub(crate) fn playhead_tick(&self) -> Option<i64> {
        match &self.audio {
            AudioState::Running(s) => Some(s.handle.status.position_tick.load(std::sync::atomic::Ordering::Relaxed)),
            _ => Some(self.offline_playhead),
        }
    }

    /// Move the playhead (the engine's when it runs; ours either way), in order with the
    /// transport commands given before it; nothing moves when the engine refuses the click.
    pub(crate) fn seek(&mut self, tick: i64) {
        if self.send(EngineCommand::SeekTick(tick.max(0))) {
            self.offline_playhead = tick.max(0);
        }
    }

    /// Restart audio with the given request (settings Apply / retry). Persists the
    /// request as the user's preference.
    pub(crate) fn restart_audio(&mut self, req: &StreamConfigRequest) {
        self.buffer_fallback_tried = false;
        // the user's own choice ends any wait for the system default to come back
        self.follow_default = None;
        self.restart_audio_with(req, true);
    }

    /// Look for audio devices again. A single-driver audio system (ASIO) cannot list its
    /// drivers while one of them is open, so its entries are kept as they were then.
    pub(crate) fn rescan_audio_devices(&mut self) {
        let busy = self.single_driver_backends_in_use();
        self.devices = self.devices.refreshed(&busy);
    }

    /// The single-driver audio systems (ASIO) a running stream uses, output or input: their
    /// drivers cannot be listed meanwhile.
    pub(crate) fn single_driver_backends_in_use(&self) -> Vec<rawdawg_audio_io::AudioBackend> {
        use rawdawg_audio_io::AudioBackend;
        let mut busy: Vec<AudioBackend> = Vec::new();
        if let AudioState::Running(sys) = &self.audio {
            busy.push(sys.stream.config.backend);
            if let Some(input) = &sys.input {
                busy.push(input.stream.backend);
            }
        }
        busy.retain(|b| b.single_driver());
        busy
    }

    fn restart_audio_with(&mut self, req: &StreamConfigRequest, persist: bool) {
        // the old stream's notes end with it: forget the keys (no release will come for them)
        self.held.clear();
        self.held_notes.clear();
        self.live_route.disconnect(); // the old engine's input ends with it
        // the old streams stop first, then the takes end with what their engine left: the
        // playhead survives the device change, a MIDI take ends at the engine's last frame,
        // an audio take with the input that recorded it (its queue never goes to the new one)
        if let AudioState::Running(sys) = std::mem::replace(&mut self.audio, AudioState::Disabled) {
            self.forget_engine_bindings();
            let rate = sys.sample_rate;
            let (_, _, end) = sys.retire();
            self.offline_playhead = end.playhead_tick;
            self.end_midi_take(end.recorded, end.clock, rate);
        }
        if self.record.audio.is_some() {
            self.finish_audio_take();
        }
        // the user's own open takes the input chosen in Settings; a reopen rawDAWg does by
        // itself keeps the input the last such open asked for (the applied configuration, as
        // for the output: never a choice not applied yet)
        if persist {
            self.applied_input = input_request(&self.prefs);
        }
        let input_req = self.applied_input.clone().map(|i| rawdawg_audio_io::capture::InputConfigRequest { buffer_frames: req.buffer_frames, ..i });
        #[cfg(test)]
        if let Some(opens) = self.audio_opens.as_mut() {
            opens.push(req.clone());
            self.audio_input_opens.push(input_req);
            self.status_line = "Audio unavailable: not opened in this test".into();
            self.audio = AudioState::Failed("not opened in this test".into());
            return;
        }
        match AudioSystem::start(req, input_req.as_ref(), &self.limits) {
            Ok(sys) => {
                self.status_line = match sys.note() {
                    Some(n) => n.to_owned(),
                    None => format!("Audio: {} ({}) at {} Hz", sys.stream.config.device_name, sys.stream.config.backend.label(), sys.stream.config.sample_rate_hz),
                };
                self.audio = AudioState::Running(Box::new(sys));
                if persist {
                    self.prefs.audio_device_id = req.device_id.clone();
                    self.prefs.sample_rate_hz = req.sample_rate_hz;
                    self.prefs.buffer_frames = req.buffer_frames;
                    self.save_prefs();
                }
                self.engine_started();
            }
            Err(e) => {
                self.status_line = format!("Audio unavailable: {e:#}");
                self.audio = AudioState::Failed(format!("{e:#}"));
            }
        }
    }

    /// What a new engine is told so it plays as the old one did: the transport mode the toolbar
    /// shows, the Loop toggle when the user set it, the metronome, the record arm and input
    /// monitoring. (It starts stopped: playback does not resume on its own.)
    pub(crate) fn engine_controls(&self) -> Vec<EngineCommand> {
        let mut cmds = vec![EngineCommand::SetMode(self.transport_mode)];
        if self.loop_set_by_user {
            cmds.push(EngineCommand::SetLoopEnabled(self.loop_enabled));
        }
        cmds.push(EngineCommand::SetMetronome(self.metronome));
        cmds.push(EngineCommand::SetRecording(self.record.armed));
        if self.prefs.monitor_input {
            let master = self.project.mixer.channels.iter().position(|m| m.id == self.project.mixer.master_id).unwrap_or(0);
            cmds.push(EngineCommand::SetMonitor(Some(master)));
        }
        cmds
    }

    /// Open the system default for a "System default" stream that ended with its device
    /// (`why`): on success audio is there again; with no output to open, wait and try again
    /// every [`FOLLOW_DEFAULT_EVERY`] ([`Self::poll_default_follow`]).
    fn follow_default_output(&mut self, req: StreamConfigRequest, why: &str, now: std::time::Instant) {
        self.restart_audio_with(&req, false);
        match &self.audio {
            AudioState::Running(sys) => {
                self.follow_default = None;
                self.status_line = match sys.note() {
                    Some(note) => format!("The system's default output changed: audio moved to {} ({note})", sys.stream.config.device_name),
                    None => format!("The system's default output changed: audio moved to {}", sys.stream.config.device_name),
                };
            }
            AudioState::Failed(e) => {
                self.status_line = format!("The system's default output changed ({why}); no output to play on yet ({e}). rawDAWg opens the next one, or use Retry audio.");
                self.follow_default = Some((req, now + FOLLOW_DEFAULT_EVERY));
            }
            AudioState::Disabled => self.follow_default = None,
        }
    }

    /// Every frame: while waiting for the system's default output to come back, try it again
    /// once [`FOLLOW_DEFAULT_EVERY`] has passed (a closed default leaves no notification to wait
    /// for: CPAL's monitor ended with the stream).
    pub(crate) fn poll_default_follow(&mut self, now: std::time::Instant) {
        let Some((req, at)) = &self.follow_default else { return };
        if matches!(self.audio, AudioState::Running(_)) {
            self.follow_default = None;
            return;
        }
        if now < *at {
            return;
        }
        let req = req.clone();
        self.follow_default_output(req, "waiting for an output", now);
    }

    /// A running stream ended (`ended`: what was read from it and its engine before they go).
    /// The takes end with that engine: the MIDI take with the events it still had for the
    /// recorder, at its last frame (a note held across the failure ends there, not at frame 0
    /// once a later poll finds no engine), the audio take with its stream. Then the engine is
    /// gone and rawDAWg reopens what it may ([`Self::after_stream_failure`]).
    pub(crate) fn stream_ended(&mut self, ended: EndedStream) {
        let EndedStream { msg, applied, device_changed, playhead_tick, clock, recorded } = ended;
        self.offline_playhead = playhead_tick;
        self.end_midi_take(recorded, clock, rawdawg_types::units::SampleRate(applied.sample_rate_hz));
        if self.record.audio.is_some() {
            self.finish_audio_take();
        }
        self.audio = AudioState::Failed(msg.clone());
        self.held.clear();
        self.held_notes.clear();
        self.after_stream_failure(&msg, &applied, device_changed);
    }

    /// A running stream failed with the backend's error `msg`; `applied` is the configuration
    /// it ran with. When it ran with a fixed buffer, one automatic attempt: reopen the same
    /// device, audio system and rate with the device's own buffer (a failure while running
    /// does not show that the size was the cause, so the note says it was tried). Never the
    /// Settings draft: only Apply turns that into a stream. Preferences stay as the user set
    /// them, and the backend's error stays in what the user reads.
    ///
    /// A stream applied as "System default" that the backend ended because the system's default
    /// output changed or went away (`device_changed`: WASAPI never moves a running stream to
    /// the new default, and with no default left it ends the stream) is reopened on the system
    /// default, with the same buffer request, every time, and while there is no output rawDAWg
    /// keeps trying ([`Self::poll_default_follow`]): that is how "System default" follows
    /// Windows' default device (ADR 0010, Scope). It is no buffer retry and leaves the one-shot
    /// one alone.
    pub(crate) fn after_stream_failure(&mut self, msg: &str, applied: &rawdawg_audio_io::stream::ActualConfig, device_changed: bool) {
        if applied.system_default && device_changed {
            let req = StreamConfigRequest { device_id: None, sample_rate_hz: Some(applied.sample_rate_hz), buffer_frames: applied.buffer.requested_frames };
            self.follow_default_output(req, msg, std::time::Instant::now());
            return;
        }
        let attempt = applied.buffer.asked_frames.zip(crate::audio::automatic_recovery(applied));
        let Some((frames, req)) = attempt.filter(|_| !self.buffer_fallback_tried) else {
            self.status_line = format!("Audio stream lost ({msg}); notes released. Use Retry audio.");
            return;
        };
        self.buffer_fallback_tried = true;
        // let the backend tear the failed stream down before reopening
        std::thread::sleep(std::time::Duration::from_millis(300));
        self.restart_audio_with(&req, false);
        match &mut self.audio {
            AudioState::Running(sys) => {
                // the running stream says what happened to the request, in Settings too
                let note = crate::audio::retried_buffer_note(frames, msg, applied.system_default);
                sys.stream.config.buffer.requested_frames = applied.buffer.requested_frames.or(Some(frames));
                sys.stream.config.buffer.note = Some(note.clone());
                self.status_line = format!("{note}. Change it in Settings.");
            }
            AudioState::Failed(again) => {
                let again = again.clone();
                let what = if applied.system_default { "the system default output".to_owned() } else { format!("{} ({})", applied.device_name, applied.backend.label()) };
                self.status_line = format!("Audio stream lost ({msg}); reopening {what} with its own buffer failed too: {again}. Use Retry audio.");
            }
            AudioState::Disabled => {}
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        // the status on the right takes its place first; the controls fill what is left and wrap
        // onto a second line in a narrow window instead of running under it (UI_UX: 1024×720)
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.toolbar_status(ui);
                ui.separator();
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true), |ui| self.toolbar_controls(ui));
            });
        });
        ui.horizontal(|ui| {
            let mut song = self.transport_mode == TransportMode::Song;
            let mode_label = if song { "Song" } else { "Pattern" };
            if ui.toggle_value(&mut song, mode_label).on_hover_text("Pattern mode loops the selected pattern; Song mode plays the playlist").changed() {
                // the toolbar shows the mode once the engine is sure to get it (a click the busy
                // engine's backlog refuses changes nothing)
                let mode = if song { TransportMode::Song } else { TransportMode::Pattern };
                if self.send(EngineCommand::SetMode(mode)) {
                    self.transport_mode = mode;
                }
            }
            let mut lp = self.loop_enabled;
            if ui.toggle_value(&mut lp, "Loop").on_hover_text("Repeat the pattern (or the loop range / song)").changed() {
                self.loop_enabled = lp;
                self.loop_set_by_user = true;
                self.send(EngineCommand::SetLoopEnabled(lp));
            }
            let mut cmds = Vec::new();
            sequencer::pattern_selector(self, ui, &mut cmds);
            for c in cmds {
                self.apply(c);
            }
            ui.separator();
            let mut armed = self.record.armed;
            let rec_label = if self.record.take.is_some() { egui::RichText::new("● REC").color(theme::ERROR) } else { egui::RichText::new("Rec") };
            if ui
                .toggle_value(&mut armed, rec_label)
                .on_hover_text("Arm recording: notes/controllers you play while the transport runs go into the selected pattern (song mode: a new take pattern + clip)")
                .changed()
            {
                self.set_record_armed(armed);
            }
            egui::ComboBox::from_id_salt("count-in").selected_text(format!("Count-in {}", self.prefs.count_in_bars)).width(96.0).show_ui(ui, |ui| {
                for b in 0..=2u32 {
                    ui.selectable_value(&mut self.prefs.count_in_bars, b, format!("{b} bar{}", if b == 1 { "" } else { "s" }));
                }
            });
            ui.add(egui::DragValue::new(&mut self.prefs.record_offset_ms).range(-100.0..=100.0).speed(0.5).suffix(" ms"))
                .on_hover_text("Recording offset: positive moves recorded notes earlier (compensates input/buffer latency)");
            if self.input_open() {
                ui.label(egui::RichText::new("In").small().color(theme::TEXT_SECONDARY));
                recording::input_meter(self, ui, 64.0);
            }
            if let AudioState::Running(sys) = &self.audio {
                let left = sys.handle.status.count_in_frames.load(std::sync::atomic::Ordering::Relaxed);
                if left > 0 {
                    ui.label(egui::RichText::new(format!("count-in {:.1} s", left as f64 / f64::from(sys.sample_rate.0))).color(theme::WARNING));
                }
            }
            ui.separator();
            ui.selectable_value(&mut self.editor_view, EditorView::Rack, "Rack").on_hover_text("F6");
            ui.selectable_value(&mut self.editor_view, EditorView::PianoRoll, "Piano roll").on_hover_text("F7");
            ui.selectable_value(&mut self.editor_view, EditorView::Synth, "Synth").on_hover_text("F8");
            ui.selectable_value(&mut self.editor_view, EditorView::Automation, "Automation").on_hover_text("Parameter curves (right-click a parameter → Create automation clip)");
            ui.selectable_value(&mut self.editor_view, EditorView::Mixer, "Mixer").on_hover_text("F9");
            if self.effect_editor.is_some() {
                ui.selectable_value(&mut self.editor_view, EditorView::Effect, "Effect");
            }
        });
    }

    /// Audition a project sample through the master at −12 dB (browser preview).
    pub(crate) fn preview_asset(&mut self, id: &rawdawg_types::AssetId) {
        use rawdawg_audio_engine::AssetResolver;
        let Some(asset) = self.assets.sample(id) else {
            self.status_line = self.assets.too_big_for(id, "a preview").unwrap_or_else(|| "That sample cannot be read".into());
            return;
        };
        self.preview_held.push(asset.clone());
        if self.preview_held.len() > 8 {
            self.preview_held.remove(0);
        }
        self.send(EngineCommand::PreviewSample { asset, gain: rawdawg_dsp::math::db_to_lin(-12.0) });
    }

    /// The toolbar's controls, most important first (transport, tempo, undo), so a narrow
    /// window wraps the typing-keys group, not Undo/Redo.
    fn toolbar_controls(&mut self, ui: &mut egui::Ui) {
        rawdawg_ui::params::wordmark(ui, 18.0);
        ui.separator();
        // a count-in is stopped like playback (it would start playing, and recording)
        let playing = self.transport_running();
        if ui.add_enabled(!playing, egui::Button::new("Play")).on_hover_text("Space").clicked() {
            self.play_pressed();
        }
        if ui.add_enabled(playing, egui::Button::new("Stop")).on_hover_text("Space").clicked() {
            self.send(EngineCommand::Stop);
        }
        if ui.button("Panic").on_hover_text("All notes off (Esc)").clicked() {
            self.send(EngineCommand::Panic { source: None });
        }
        ui.separator();
        self.tempo_control(ui);
        // the playhead's bar and beat, also with audio off (it moves with ruler clicks then)
        let (bar, beat) =
            self.playhead_tick().and_then(|tick| self.project.meter_map().ok().map(|m| m.position(rawdawg_types::units::Tick(tick)))).map_or((1, 1), |p| (p.bar + 1, p.beat + 1));
        ui.label(egui::RichText::new(format!("{bar}:{beat}")).monospace());
        let mut metro = self.metronome;
        if ui.toggle_value(&mut metro, "Metronome").changed() {
            self.metronome = metro;
            self.send(EngineCommand::SetMetronome(metro));
        }
        ui.separator();
        let undo_label = self.history.undo_label();
        if ui.add_enabled(self.history.can_undo(), egui::Button::new("Undo")).on_hover_text(undo_label.unwrap_or("Nothing to undo")).clicked() {
            self.undo();
        }
        let redo_label = self.history.redo_label();
        if ui.add_enabled(self.history.can_redo(), egui::Button::new("Redo")).on_hover_text(redo_label.unwrap_or("Nothing to redo")).clicked() {
            self.redo();
        }
        ui.separator();
        // the typing-keys group wraps as one piece (its width is known from the last frame)
        let group = ui.scope_id().with("typing-keys-group");
        if ui.available_size_before_wrap().x < ui.data(|d| d.get_temp::<f32>(group).unwrap_or(0.0)) {
            ui.end_row();
        }
        let r = ui.horizontal(|ui| {
            ui.checkbox(&mut self.typing_enabled, "Typing keys").on_hover_text("Z S X D C V G B H N J M , L . ; /  play notes on the selected channel");
            if ui.button("−").on_hover_text("Octave down").clicked() {
                self.prefs.typing_octave = (self.prefs.typing_octave - 1).max(-4);
            }
            ui.label(format!("C{}", 4 + self.prefs.typing_octave));
            if ui.button("+").on_hover_text("Octave up").clicked() {
                self.prefs.typing_octave = (self.prefs.typing_octave + 1).min(4);
            }
            ui.add(rawdawg_ui::params::slider(ui, &mut self.prefs.typing_velocity, 0.05..=1.0).text("Vel").fixed_decimals(2))
                .on_hover_text("Velocity of the typing keys and the on-screen piano. A MIDI keyboard has its own in Settings › MIDI input");
            // the keys being played, by name (C4 is middle C), and the chord they form; a fixed
            // width so the toolbar does not move while playing
            let text = held::describe(&self.held_notes.pitches());
            ui.allocate_ui_with_layout(egui::vec2(HELD_LABEL_W, ui.spacing().interact_size.y), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.set_min_width(HELD_LABEL_W);
                ui.add(egui::Label::new(egui::RichText::new(text).monospace().color(theme::KEY_HELD)).truncate())
                    .on_hover_text("The keys you are playing (typing keys, MIDI, on-screen piano; C4 is middle C) and the chord they form");
            });
        });
        ui.data_mut(|d| d.insert_temp(group, r.response.rect.width()));
    }

    /// The toolbar's right end, drawn right to left: Settings, the audio device, MIDI.
    fn toolbar_status(&mut self, ui: &mut egui::Ui) {
        let full = ui.available_width();
        if ui.button("Settings").clicked() {
            self.show_settings = !self.show_settings;
        }
        match &self.audio {
            AudioState::Running(sys) => {
                let st = &sys.stream.status;
                let load = f64::from(st.last_load.load()) * 100.0;
                ui.label(egui::RichText::new(format!("CPU {load:.0}%")).color(if load > 80.0 { theme::WARNING } else { theme::TEXT_SECONDARY }))
                    .on_hover_text("Time the last audio callback took, as a share of its deadline");
                // glitches: the driver's own count, plus callbacks that came too late to be on time
                let (xruns, late) = (st.xruns.get(), st.late_callbacks.get());
                if xruns + late > 0 {
                    ui.label(egui::RichText::new(format!("xruns {}", xruns + late)).color(theme::WARNING))
                        .on_hover_text(format!("{xruns} reported by the audio driver, {late} late callbacks measured by rawDAWg. Details in Settings."));
                }
                let frames = st.last_callback_frames.load(std::sync::atomic::Ordering::Relaxed);
                // a long device name is cut (it is on hover), so it never runs under the controls
                let c = &sys.stream.config;
                // no callback yet: not a size of zero
                let size = if frames > 0 { format!("{frames} frames") } else { "starting".to_owned() };
                let text = format!("{} · {} · {} Hz · {size}", c.device_name, c.backend.label(), c.sample_rate_hz);
                bounded_label(ui, egui::RichText::new(&text).color(theme::TEXT_SECONDARY), full * 0.22).on_hover_text(format!("{text}\nActual device callback size"));
            }
            AudioState::Disabled => {
                ui.label(egui::RichText::new("Audio off").color(theme::WARNING));
            }
            AudioState::Failed(_) => {
                ui.label(egui::RichText::new("Audio unavailable").color(theme::ERROR));
            }
        }
        let midi_label = if self.midi.is_available() { format!("MIDI {}", self.midi.enabled_ids().len()) } else { "MIDI n/a".to_owned() };
        ui.label(egui::RichText::new(midi_label).color(theme::TEXT_SECONDARY)).on_hover_text(format!("{} messages received", self.midi_activity));
        if self.safe_mode {
            ui.label(egui::RichText::new("Safe mode").color(theme::WARNING));
        }
    }

    fn browser(&mut self, ui: &mut egui::Ui) {
        ui.heading("Browser");
        ui.add(egui::TextEdit::singleline(&mut self.browser_search).hint_text("search samples and effects…").desired_width(f32::INFINITY));
        ui.separator();
        egui::CollapsingHeader::new("Instruments").default_open(true).show(ui, |ui| {
            if ui.add(egui::Button::new("rawDAWg Synth").frame(false)).on_hover_text("Click: add a new rawDAWg Synth channel to the rack (the flagship instrument)").clicked() {
                self.add_synth_channel();
            }
        });
        egui::CollapsingHeader::new("Projects").default_open(true).show(ui, |ui| {
            if self.prefs.recent_projects.is_empty() {
                ui.label(egui::RichText::new("No recent projects").color(theme::TEXT_SECONDARY));
            }
            let recent = self.prefs.recent_projects.clone();
            for p in recent {
                let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                if ui.button(&name).on_hover_text(p.display().to_string()).clicked() {
                    // like File › Open: asks about unsaved changes, locks the project, offers recovery
                    self.request_open(p);
                }
            }
        });
        let needle = self.browser_search.trim().to_lowercase();
        egui::CollapsingHeader::new("Effects").show(ui, |ui| {
            ui.label(egui::RichText::new("Click to add to the selected mixer channel (or the master)").color(theme::TEXT_SECONDARY).small());
            let target = self.mixer.selected.unwrap_or(self.project.mixer.master_id);
            let mut rows: Vec<(bool, &rawdawg_effects::EffectInfo)> =
                rawdawg_effects::CATALOG.iter().filter(|f| f.listed).map(|f| (self.prefs.favorites.iter().any(|x| x == f.type_id), f)).collect();
            rows.sort_by_key(|(fav, _)| !*fav);
            for (fav, fx) in rows {
                if !browser_matches(&needle, &[fx.name, fx.family]) {
                    continue;
                }
                ui.horizontal(|ui| {
                    if ui.small_button(if fav { "fav" } else { "+fav" }).on_hover_text(if fav { "Remove from favorites" } else { "Add to favorites (listed first)" }).clicked() {
                        self.toggle_favorite(fx.type_id);
                    }
                    if ui.button(fx.name).on_hover_text(fx.description).clicked() {
                        let mut inst = rawdawg_project::Instance::native(fx.type_id, serde_json::Value::Null);
                        inst.display_name = fx.name.to_owned();
                        let iid = inst.id;
                        if self.try_apply(Command::AddInsert { mixer_id: target, instance: inst, index: None }) {
                            self.effect_editor = Some(iid);
                            self.editor_view = EditorView::Effect;
                        }
                    }
                });
            }
        });
        egui::CollapsingHeader::new("Plugins").show(ui, |ui| {
            let count = self.plugin_host.catalog.plugins().count();
            if count == 0 {
                ui.label(egui::RichText::new("No third-party plugins in the catalog yet — scan in Settings › Plugins").color(theme::TEXT_SECONDARY).small());
            } else {
                ui.label(
                    egui::RichText::new("Effects go to the selected mixer channel; instruments replace the selected channel's instrument").color(theme::TEXT_SECONDARY).small(),
                );
            }
            if self.plugin_host.safe_mode {
                ui.label(egui::RichText::new("Safe mode: plugins are listed but not loaded").color(theme::WARNING).small());
            }
            let target = self.mixer.selected.unwrap_or(self.project.mixer.master_id);
            let rows: Vec<(rawdawg_plugin_host::PluginDescription, PathBuf)> = self.plugin_host.catalog.plugins().map(|(l, p)| (p.clone(), l.path.clone())).collect();
            for (desc, path) in rows {
                if !browser_matches(&needle, &[&desc.name, &desc.vendor, &desc.plugin_id]) {
                    continue;
                }
                let kind = if desc.is_instrument && !desc.is_effect { "instrument" } else { "effect" };
                let label = format!("{} ({} {kind})", desc.name, desc.format.label());
                let hover = format!("{} — {} {}\n{}\n{}", desc.plugin_id, desc.vendor, desc.version, desc.description, path.display());
                if ui.button(label).on_hover_text(hover).clicked() {
                    self.add_catalog_plugin(&desc, &path, target);
                }
            }
        });
        egui::CollapsingHeader::new("Samples & SoundFonts").default_open(true).show(ui, |ui| {
            // project audio assets: click to arm for the playlist, "+ channel" for a sampler
            let audio: Vec<(rawdawg_types::AssetId, String)> =
                self.project.assets.iter().filter(|a| a.kind == rawdawg_project::AssetKind::Audio).map(|a| (a.id.clone(), a.source_name.clone())).collect();
            if !audio.is_empty() {
                ui.label(
                    egui::RichText::new("Project samples — click one, then click a playlist lane to place it; drop a file on a lane to do both at once")
                        .color(theme::TEXT_SECONDARY)
                        .small(),
                );
            }
            let previewing = match &self.audio {
                AudioState::Running(s) => s.handle.status.preview_active.load(std::sync::atomic::Ordering::Relaxed),
                _ => false,
            };
            if !previewing {
                self.preview_held.clear();
            }
            let mut rows: Vec<(bool, rawdawg_types::AssetId, String)> =
                audio.into_iter().map(|(id, name)| (self.prefs.favorites.iter().any(|x| x == &id.to_string()), id, name)).collect();
            rows.sort_by_key(|(fav, _, _)| !*fav);
            for (fav, id, name) in rows {
                if !browser_matches(&needle, &[&name]) {
                    continue;
                }
                ui.horizontal(|ui| {
                    if ui.small_button(if fav { "fav" } else { "+fav" }).on_hover_text(if fav { "Remove from favorites" } else { "Add to favorites (listed first)" }).clicked() {
                        self.toggle_favorite(&id.to_string());
                    }
                    let can_play = matches!(self.audio, AudioState::Running(_));
                    if previewing {
                        if ui.small_button("stop").on_hover_text("Stop the preview").clicked() {
                            self.send(EngineCommand::StopPreview);
                        }
                    } else if ui
                        .add_enabled(can_play, egui::Button::new("play").small())
                        .on_hover_text("Preview at a safe level (−12 dB) through the master; needs audio on")
                        .clicked()
                    {
                        self.preview_asset(&id);
                    }
                    let fault = self.project.assets.iter().find(|a| a.id == id).and_then(|a| self.asset_fault(a));
                    if let Some(fault) = fault {
                        self.relink_button(ui, &id, fault);
                    }
                    let armed = self.playlist.place_asset.as_ref() == Some(&id);
                    if ui
                        .selectable_label(armed, fault.map_or_else(|| name.clone(), |f| format!("{name} ({})", f.label())))
                        .on_hover_text("Arm for placement in the playlist")
                        .clicked()
                    {
                        self.playlist.place_asset = if armed { None } else { Some(id.clone()) };
                        if !armed {
                            self.editor_view = EditorView::Rack;
                        }
                    }
                });
            }
            // SoundFonts are chosen by the channels that play them; one that needs its file is here
            let fonts = self.project.assets.iter().filter(|a| a.kind == rawdawg_project::AssetKind::Sf2);
            let faulty: Vec<_> = fonts.filter_map(|a| self.asset_fault(a).map(|f| (a.id.clone(), a.source_name.clone(), f))).collect();
            for (id, name, fault) in faulty {
                if browser_matches(&needle, &[&name]) {
                    ui.horizontal(|ui| {
                        self.relink_button(ui, &id, fault);
                        ui.label(format!("{name} ({})", fault.label()));
                    });
                }
            }
            ui.label(egui::RichText::new("Drop a .wav/.flac/.mp3 or .sf2 onto the window, or type a path:").color(theme::TEXT_SECONDARY));
            ui.add(egui::TextEdit::singleline(&mut self.import_path).hint_text("/path/to/sound.wav").desired_width(f32::INFINITY));
            if ui.button("Import as new channel").clicked() && !self.import_path.trim().is_empty() {
                let p = PathBuf::from(self.import_path.trim());
                self.import_file_as_channel(&p);
            }
        });
    }

    /// Load the project folder at `path` (no lock, no recovery check: see `open_project_checked`).
    /// Returns whether it opened. (The app opens through `open_project_checked`; tests load
    /// directly.)
    #[cfg(test)]
    pub(crate) fn open_project(&mut self, path: PathBuf) -> bool {
        self.open_project_expecting(path, None)
    }

    /// `open_project`, refused (nothing switched) when `expected` is given and the project
    /// loaded from `path` is another one: the one the user chose was replaced at that path.
    pub(crate) fn open_project_expecting(&mut self, path: PathBuf, expected: Option<rawdawg_types::ProjectId>) -> bool {
        if self.project_busy() {
            return false;
        }
        let path = crate::prefs::absolute(&path);
        match rawdawg_project::load_project_dir(&path) {
            Ok(p) if expected.is_some_and(|id| id != p.project_id) => {
                self.status_line = project_files::replaced_message(&path);
                false
            }
            Ok(p) => {
                self.session += 1;
                automation::forget_captures(self);
                self.send(EngineCommand::Panic { source: None });
                // numbered after the saved revision and every autosave left in the folder
                self.history = History::continuing_from(p.revision.max(rawdawg_project::persist::highest_autosave_revision(&path)));
                self.project = p;
                self.project_path = Some(path.clone());
                self.mixer.close_rename();
                piano_roll::close_quantize(self);
                self.selected_channel = self.project.channels.first().map(|c| c.id);
                self.prefs.remember_project(path.clone());
                self.save_prefs();
                self.status_line = format!("Opened {}", path.display());
                self.rebuild_mirrors();
                self.recompile();
                // (takes left by a crash are recovered by `open_project_checked`, only once this
                // session holds the project: never in a folder another rawDAWg is recording into)
                // windows that act on the project they were opened for close with it
                self.files.rename = None;
                self.files.relink = None;
                // the next autosave is due a full interval after opening
                self.files.last_autosave = Some(std::time::Instant::now());
                // a song opens at its start, not where the previous one's playhead was
                self.seek(0);
                true
            }
            Err(e) => {
                self.status_line = format!("Could not open {}: {e}", path.display());
                false
            }
        }
    }

    fn rack(&mut self, ui: &mut egui::Ui) {
        let takes_keys = self.main_window_takes_keys(ui.ctx());
        ui.horizontal(|ui| {
            ui.heading("Channel rack");
            if ui.button("+ Synth").on_hover_text("Add a new rawDAWg Synth channel (the default sound) below the selected one").clicked() {
                self.add_synth_channel();
            }
        });
        if self.project.channels.is_empty() {
            ui.label(egui::RichText::new("No channels yet: + Synth adds an instrument, or drop a sample or a MIDI file onto the window.").color(theme::TEXT_SECONDARY));
        }
        ui.separator();
        let mut cmds: Vec<Command> = Vec::new();
        let mut select: Option<ChannelId> = None;
        let channels = self.project.channels.clone();
        let mut rows: Vec<egui::Rect> = Vec::with_capacity(channels.len());
        let mut dropped = false;
        let mut duplicate: Option<(ChannelId, bool)> = None;
        for (ci, ch) in channels.iter().enumerate() {
            let row = ui.horizontal(|ui| {
                // drag grip: move the channel up or down the rack (one undo step)
                let grip = mixer::drag_grip(ui, rack_grip_id(ch.id), self.rack_drag == Some(ch.id), "Drag to move this channel up or down the rack");
                if grip.drag_started() {
                    self.rack_drag = Some(ch.id);
                }
                if grip.drag_stopped() {
                    dropped = true;
                }
                let selected = self.selected_channel == Some(ch.id);
                if ui.selectable_label(selected, "IN").on_hover_text("Route typing/MIDI/on-screen keys here").clicked() {
                    select = Some(ch.id);
                }
                let mut mute = ch.mute;
                if ui.toggle_value(&mut mute, "M").on_hover_text("Mute").changed() {
                    cmds.push(Command::SetChannelMute { id: ch.id, mute });
                }
                let mut solo = ch.solo;
                if ui.toggle_value(&mut solo, "S").on_hover_text("Solo: only soloed channels play").changed() {
                    cmds.push(Command::SetChannelSolo { id: ch.id, solo });
                }
                if ui.button(egui::RichText::new(&ch.name).strong()).on_hover_text("Open the instrument editor").clicked() {
                    select = Some(ch.id);
                    self.editor_view = EditorView::Synth;
                }
                let r = ui.small_button("…").on_hover_text("Rename, duplicate, move or delete this channel");
                // left or right click opens it; it stays open while typing a new name (every entry closes it)
                let toggle = (r.clicked() || r.secondary_clicked()).then_some(egui::SetOpenCommand::Toggle);
                if toggle.is_some() {
                    self.rack_rename = None;
                }
                egui::Popup::menu(&r).open_memory(toggle).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                    ui.label("Rename (Enter applies)");
                    if self.rack_rename.as_ref().is_none_or(|(id, _)| *id != ch.id) {
                        self.rack_rename = Some((ch.id, ch.name.clone()));
                    }
                    let Some((_, name)) = self.rack_rename.as_mut() else { return };
                    let field = ui.add(egui::TextEdit::singleline(name).id(rack_rename_id(ch.id)));
                    // (left by the user, not by a file window holding the main window)
                    if self.suspended_fields.left_by_the_user(takes_keys, &field) && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        let name = name.trim().to_owned();
                        if !name.is_empty() && name != ch.name {
                            cmds.push(Command::RenameChannel { id: ch.id, name });
                        }
                        self.rack_rename = None;
                        ui.close();
                    }
                    if ui.button("Duplicate").on_hover_text("A copy of this channel's sound and settings, below it").clicked() {
                        duplicate = Some((ch.id, false));
                        ui.close();
                    }
                    if ui.button("Duplicate with notes").on_hover_text("The copy also gets this channel's notes in every pattern").clicked() {
                        duplicate = Some((ch.id, true));
                        ui.close();
                    }
                    if ci > 0 && ui.button("Move up").clicked() {
                        cmds.push(Command::MoveChannel { id: ch.id, to_index: ci - 1 });
                        ui.close();
                    }
                    if ci + 1 < channels.len() && ui.button("Move down").clicked() {
                        cmds.push(Command::MoveChannel { id: ch.id, to_index: ci + 1 });
                        ui.close();
                    }
                    if ui.button("Delete channel (undoable)").on_hover_text("Its mixer strip goes too when nothing else plays into it and it holds no effects").clicked() {
                        let (cmd, strip) = rawdawg_project::routing::remove_channel(&self.project, ch.id);
                        self.status_line = match strip.and_then(|s| self.project.mixer_channel(s)) {
                            Some(s) => format!("Deleted {} and its mixer strip {} (Undo brings both back)", ch.name, s.name),
                            None => format!("Deleted {}", ch.name),
                        };
                        cmds.push(cmd);
                        ui.close();
                    }
                });
                let mut gain = ch.gain_db.0;
                let r = ui.add(rawdawg_ui::params::slider(ui, &mut gain, -60.0..=12.0).suffix(" dB").fixed_decimals(1).show_value(true));
                mixer::gesture_slider(self, &r, || Command::SetChannelGain { id: ch.id, gain_db: rawdawg_types::units::Db(gain) }, &mut cmds);
                let mut pan = ch.pan.0;
                let r = ui.add(rawdawg_ui::params::slider(ui, &mut pan, -1.0..=1.0).text("Pan").fixed_decimals(2));
                mixer::gesture_slider(self, &r, || Command::SetChannelPan { id: ch.id, pan: rawdawg_types::units::Pan(pan) }, &mut cmds);
                let kind = match ch.instrument.type_id.as_str() {
                    rawdawg_types::ids::native_types::SYNTH => "synth",
                    rawdawg_types::ids::native_types::SAMPLER => "sample",
                    rawdawg_types::ids::native_types::SF2 => "soundfont",
                    rawdawg_types::ids::native_types::MORPH => "morph",
                    other => other,
                };
                ui.label(egui::RichText::new(kind).color(theme::TEXT_SECONDARY));
                if synth_panel::arp_on(self, ch.instrument.id)
                    && ui
                        .small_button(egui::RichText::new("ARP").strong().color(theme::ACCENT))
                        .on_hover_text("This synth's arpeggiator is on: click to open its controls")
                        .clicked()
                {
                    select = Some(ch.id);
                    self.editor_view = EditorView::Synth;
                }
                let mixer_name = self.project.mixer_channel(ch.mixer_id).map(|m| m.name.clone()).unwrap_or_else(|| "?".into());
                egui::ComboBox::from_id_salt(("ch-mixer", ch.id)).selected_text(format!("→ {mixer_name}")).width(90.0).show_ui(ui, |ui| {
                    for m in &self.project.mixer.channels {
                        if ui.selectable_label(m.id == ch.mixer_id, &m.name).clicked() && m.id != ch.mixer_id {
                            cmds.push(Command::SetChannelMixer { id: ch.id, mixer_id: m.id });
                        }
                    }
                });
                ui.separator();
                sequencer::step_row(self, ui, ch.id, &mut cmds);
            });
            rows.push(row.response.rect);
        }
        // while dragging: a line shows where the channel will land; release moves it
        if let Some(dragged) = self.rack_drag
            && let Some(from) = channels.iter().position(|c| c.id == dragged)
        {
            let width = rows.first().map_or(200.0, |r| r.width());
            let target = mixer::drop_target(ui, &rows, from, width);
            if dropped {
                if let Some(to_index) = target {
                    cmds.push(Command::MoveChannel { id: dragged, to_index });
                }
                self.rack_drag = None;
            }
        } else if dropped {
            self.rack_drag = None;
        }
        if let Some((id, with_notes)) = duplicate {
            // a plugin window's latest edits belong to the sound being copied
            if let Some(inst) = channels.iter().find(|c| c.id == id).map(|c| c.instrument.id)
                && self.plugin_editor_edits.remove(&inst).is_some()
            {
                self.commit_plugin_state(inst, "plugin window edit");
            }
            if let Some((cmd, new_id)) = channels::duplicate_channel(&self.project, id, with_notes) {
                cmds.push(cmd);
                select = Some(new_id);
            }
        }
        if let Some(id) = select {
            self.selected_channel = Some(id);
        }
        for cmd in cmds {
            self.apply(cmd);
        }
        ui.add_space(6.0);
        ui.label(
            egui::RichText::new("Keys play the channel marked IN. Steps toggle notes of the selected pattern; the piano roll (F7) edits the same notes.")
                .color(theme::TEXT_SECONDARY),
        );
    }

    /// The song's starting tempo, editable in place: drag (one undo step per drag) or click and
    /// type. Later tempo changes are the markers above the playlist.
    fn tempo_control(&mut self, ui: &mut egui::Ui) {
        let mut bpm = self.project.tempo.first().map(|t| t.us_per_quarter.bpm().0).unwrap_or(120.0);
        let r = ui
            .add(egui::DragValue::new(&mut bpm).range(20.0..=400.0).speed(0.1).fixed_decimals(2).suffix(" BPM").update_while_editing(false))
            .on_hover_text("Song tempo: drag, or click and type (tempo changes later in the song: right-click the marker row above the playlist)");
        let set = |p: &rawdawg_project::Project, bpm: f64| -> Option<Command> {
            let v = rawdawg_types::units::UsPerQuarter::from_bpm(bpm).ok()?;
            let mut tempo = p.tempo.clone();
            match tempo.first_mut() {
                Some(t) if t.tick.0 == 0 => t.us_per_quarter = v,
                _ => tempo.insert(0, rawdawg_project::TempoPoint { tick: rawdawg_types::units::Tick(0), us_per_quarter: v }),
            }
            Some(Command::SetTempoMap { tempo })
        };
        // (its own gesture, from its own drag only: refused while another is open)
        let owner = gesture_owner::of_control(&r);
        if r.drag_started()
            && let Some(owner) = owner
        {
            let _ = self.history.begin_gesture(owner);
        }
        let previewing = owner.filter(|o| self.history.owns_gesture(*o));
        // A typed tempo is applied by egui itself as its field loses the keyboard (the text is
        // egui's: `update_while_editing(false)`). Only a loss the user caused applies it
        // (`field_left_by_the_user`); one a file window caused (Escape, a click on the waiting
        // main window) gives it up, as egui's own Escape does: there is no draft to keep.
        let left = self.field_left_by_the_user(ui.ctx(), &r);
        if r.changed()
            && (left || !r.lost_focus())
            && let Some(cmd) = set(&self.project, bpm)
        {
            match previewing {
                Some(owner) => {
                    let _ = self.history.preview(owner, &mut self.project, cmd);
                    self.recompile();
                }
                None => self.apply(cmd),
            }
        }
        if r.drag_stopped()
            && let Some(owner) = previewing
        {
            let _ = self.history.commit_gesture(owner);
            self.recompile();
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        // right group first: the unsaved marker always shows, the project name and the version
        // get a bounded width and are cut (full text on hover); the left group fills the rest
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let full = ui.available_width();
                bounded_label(ui, egui::RichText::new(format!("{PRODUCT_NAME} {VERSION} — {TAGLINE}")).color(theme::TEXT_SECONDARY), full * 0.2);
                if let Some(p) = &self.project_path {
                    // the folder name says which project; the whole path is on hover
                    let name = p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned());
                    bounded_label(ui, egui::RichText::new(name).color(theme::TEXT_SECONDARY), full * 0.15).on_hover_text(p.display().to_string());
                }
                if self.history.is_dirty() {
                    ui.label(egui::RichText::new("unsaved").color(theme::WARNING));
                }
                ui.separator();
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| self.status_left(ui));
            });
        });
    }

    /// The status bar's message and the audio state, in the space the right group leaves.
    fn status_left(&mut self, ui: &mut egui::Ui) {
        // the message gets at most part of the row and is cut with an ellipsis (full text on
        // hover), so a long path never runs under the audio status and the version label
        let max = (ui.available_width() * 0.45).max(160.0);
        ui.allocate_ui_with_layout(egui::vec2(max, ui.available_height()), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(&self.status_line).truncate());
        });
        ui.separator();
        let mut retry = false;
        match &self.audio {
            AudioState::Running(sys) => {
                let st = &sys.handle.status;
                let l = st.master_peak_l.load();
                let r = st.master_peak_r.load();
                st.master_peak_l.store(0.0);
                st.master_peak_r.store(0.0);
                meter(ui, l);
                meter(ui, r);
                // one line cut to the room left (voices first), so counters that appear later
                // never push it under the unsaved marker; the details are on hover
                let parts = running_status(
                    st.active_voices.load(std::sync::atomic::Ordering::Relaxed),
                    st.master_reduction_db.load(),
                    st.command_overflows.get() + st.dropped_events.get(),
                    st.late_events.get(),
                    self.plan_error.as_deref(),
                );
                let font = egui::TextStyle::Body.resolve(ui.style());
                let mut job = egui::text::LayoutJob::default();
                for (i, (text, color)) in parts.iter().enumerate() {
                    if i > 0 {
                        job.append("  ·  ", 0.0, egui::TextFormat::simple(font.clone(), theme::TEXT_SECONDARY));
                    }
                    job.append(text, 0.0, egui::TextFormat::simple(font.clone(), *color));
                }
                bounded_label(ui, job, ui.available_width()).on_hover_text(
                    "voices: notes sounding · limiter: master protection at work · dropped: control queue overflow or events for unknown channels · late MIDI: notes that arrived after the moment they should have played (a larger audio buffer gives them more room)",
                );
            }
            AudioState::Failed(e) => {
                // the error can be longer than the window: cut it (full text on hover) so
                // the Retry button always stays in reach
                let room = ui.available_width() - button_width(ui, "Retry audio");
                bounded_label(ui, egui::RichText::new(format!("Audio unavailable: {e}")).color(theme::ERROR), room);
                if ui.button("Retry audio").clicked() {
                    retry = true;
                }
            }
            AudioState::Disabled => {
                let room = ui.available_width() - button_width(ui, "Start audio");
                bounded_label(ui, egui::RichText::new("Audio off — editing and offline render available").color(theme::WARNING), room);
                if ui.button("Start audio").clicked() {
                    retry = true;
                }
            }
        }
        if retry {
            let req = self.settings.request();
            self.restart_audio(&req);
        }
    }

    fn menu(&mut self, ui: &mut egui::Ui) {
        // (taken as the bar is drawn: also in the frame whose logic opened the file window)
        let held = self.file_window_blocks_main_window(ui.ctx());
        let mut choice = None;
        ui.horizontal(|ui| {
            let titles = MENU_BAR_TITLES.map(|title| ui.button(title));
            let Some((menu, popup)) = menu_bar(ui.ctx(), held, &titles) else { return };
            popup.show(|ui| {
                if held {
                    // a file window holds the main window: the menu's items do nothing (Escape
                    // still closes it), also in that window's first frame, before its wait box
                    // covers the menu
                    ui.disable();
                }
                choice = match menu {
                    0 => self.file_menu(ui),
                    1 => self.edit_menu(ui),
                    2 => self.view_menu(ui),
                    _ => self.help_menu(ui),
                };
                if choice.is_some() {
                    ui.close();
                }
            });
        });
        // one choice a frame, taken once the menu is drawn: an accessibility tool can click
        // several items in one frame, and the first may open a window that holds the main window
        if let Some(choice) = choice {
            self.apply_menu_choice(choice);
        }
    }

    /// File's items; the first one clicked, in their order.
    fn file_menu(&self, ui: &mut egui::Ui) -> Option<MenuChoice> {
        let mut choice = None;
        let mut pick = |response: egui::Response, item| {
            if response.clicked() {
                choice.get_or_insert(item);
            }
        };
        pick(ui.button("New…"), MenuChoice::New);
        pick(ui.button("Open…"), MenuChoice::Open);
        pick(ui.add_enabled(self.files.read_only.is_none(), egui::Button::new("Save (Ctrl+S)")), MenuChoice::Save);
        pick(ui.button("Save As…"), MenuChoice::SaveAs);
        pick(ui.button(format!("Rename project ({})…", self.project.name)).on_hover_text("The name proposes export file names"), MenuChoice::Rename);
        // one short line (a wrapped label in a menu is justified letter by letter)
        if let Some((line, detail, failed)) = self.autosave_summary() {
            let color = if failed { theme::WARNING } else { theme::TEXT_SECONDARY };
            ui.add(egui::Label::new(egui::RichText::new(line).color(color).small()).truncate()).on_hover_text(detail);
        }
        pick(ui.button("Export…").on_hover_text("Render to WAV/FLAC (and stems) or a MIDI file with the playback engine"), MenuChoice::Export);
        ui.add(egui::Label::new(egui::RichText::new("Projects are .rawdawg folders · autosave every 2 min").color(theme::TEXT_SECONDARY).small()).truncate())
            .on_hover_text("A project is a folder ending in .rawdawg; while it has unsaved changes rawDAWg autosaves it every two minutes");
        choice
    }

    /// Edit's items; the first one clicked, in their order.
    fn edit_menu(&self, ui: &mut egui::Ui) -> Option<MenuChoice> {
        // "Undo <what>", or plain "Undo" with nothing to undo
        let undo_text = self.history.undo_label().map_or_else(|| "Undo (Ctrl+Z)".to_owned(), |what| format!("Undo {what} (Ctrl+Z)"));
        let redo_text = self.history.redo_label().map_or_else(|| "Redo (Ctrl+Shift+Z)".to_owned(), |what| format!("Redo {what} (Ctrl+Shift+Z)"));
        let undo = ui.add_enabled(self.history.can_undo(), egui::Button::new(undo_text)).clicked();
        let redo = ui.add_enabled(self.history.can_redo(), egui::Button::new(redo_text)).clicked();
        [(undo, MenuChoice::Undo), (redo, MenuChoice::Redo)].into_iter().find_map(|(clicked, item)| clicked.then_some(item))
    }

    /// View's items; the first one clicked, in their order.
    fn view_menu(&self, ui: &mut egui::Ui) -> Option<MenuChoice> {
        let rack = ui.button("Channel rack (F6)").clicked();
        let synth = ui.button("Synth (F8)").clicked();
        let settings = ui.button("Settings").clicked();
        [(rack, MenuChoice::Rack), (synth, MenuChoice::Synth), (settings, MenuChoice::Settings)].into_iter().find_map(|(clicked, item)| clicked.then_some(item))
    }

    /// Help's items; the user guide if it was clicked.
    fn help_menu(&self, ui: &mut egui::Ui) -> Option<MenuChoice> {
        let guide = ui.button("User guide (offline)").clicked();
        ui.label(format!("{PRODUCT_NAME} {VERSION}"));
        ui.label(TAGLINE);
        ui.separator();
        ui.label("Typing keys: Z S X D C V G B H N J M , L . ; /");
        ui.label("Space play/stop · Esc panic · Ctrl+Z undo · Ctrl+Shift+Z redo · Ctrl+S save");
        ui.label("F6 rack · F7 piano roll · F8 synth · F9 mixer");
        guide.then_some(MenuChoice::UserGuide)
    }

    /// What a menu item chosen in the menu bar does.
    fn apply_menu_choice(&mut self, choice: MenuChoice) {
        match choice {
            MenuChoice::New => {
                self.leave_open_window();
                self.files.error = None;
                self.files.dialog = Some(project_files::FileDialog::New);
            }
            MenuChoice::Open => self.show_open_window(),
            MenuChoice::Save => {
                self.save_project_checked();
            }
            MenuChoice::SaveAs => self.open_save_as(),
            MenuChoice::Rename => {
                self.files.rename = Some(self.project.name.clone());
                self.files.focus_rename = true;
            }
            MenuChoice::Export => self.export.open = true,
            MenuChoice::Undo => self.undo(),
            MenuChoice::Redo => self.redo(),
            MenuChoice::Rack => self.editor_view = EditorView::Rack,
            MenuChoice::Synth => self.editor_view = EditorView::Synth,
            MenuChoice::Settings => self.show_settings = true,
            MenuChoice::UserGuide => self.show_help = true,
        }
    }
}

/// An item of the menu bar's menus (`App::menu` takes one a frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuChoice {
    New,
    Open,
    Save,
    SaveAs,
    Rename,
    Export,
    Undo,
    Redo,
    Rack,
    Synth,
    Settings,
    UserGuide,
}

/// The titles of the main window's menu bar, in order (`App::menu` draws each one's menu).
const MENU_BAR_TITLES: [&str; 4] = ["File", "Edit", "View", "Help"];

/// What the menu bar remembers between frames (in egui's memory).
#[derive(Clone, Copy, Default)]
struct MenuBarMemory {
    /// The bar's menu the pointer opened by moving onto its title, while it stays on that title.
    opened_by_hover: Option<egui::Id>,
}

/// The main window's menu bar, which behaves like a desktop menu bar. From this frame's input on
/// all its `titles`, before any menu is drawn, it settles which menu is open and returns that one
/// (its index in `titles` and its popup) for the caller to draw: a menu the pointer leaves draws
/// nothing in the frame of the switch.
/// - A title activated (a click, Enter/Space on it, an accessibility tool's click) opens or
///   closes its menu.
/// - While another menu of the bar is open, the pointer moving onto a title opens that title's
///   menu in its place. A pointer click that follows on that title keeps it open (the habit
///   "click File, then click Edit" shows Edit) and a second one closes it; Enter/Space or an
///   accessibility tool's click on it closes it, and Escape in the frame of the pointer's click
///   still closes the menu.
/// - A pointer resting on a title takes nothing over: a menu opened from the keyboard or by an
///   accessibility tool stays open.
/// - While `held` (a file window holds the main window) no menu opens or switches, also in the
///   frame whose logic opened that window, before the wait box covers the bar.
///
/// (egui's `MenuBar` switches menus on hover alone, while drawing them, and leaves the click to
/// toggle: it closes the menu the pointer opened on its way, lets a resting pointer take over a
/// menu opened from the keyboard, and draws the menu it leaves in the frame of the switch.)
fn menu_bar(ctx: &egui::Context, held: bool, titles: &[egui::Response]) -> Option<(usize, egui::Popup<'static>)> {
    let memory_id = egui::Id::unique("rawdawg-menu-bar");
    let mut bar: MenuBarMemory = ctx.data(|d| d.get_temp(memory_id)).unwrap_or_default();
    let ids: Vec<egui::Id> = titles.iter().map(egui::Popup::default_response_id).collect();
    let was_open = ids.iter().position(|&id| egui::Popup::is_id_open(ctx, id));
    let mut open = was_open;
    // (the pointer's menu stays so while it is open and the pointer stays on its title)
    let opened_by_hover = bar.opened_by_hover.and_then(|id| ids.iter().position(|&i| i == id)).filter(|&i| open == Some(i) && titles[i].hovered());
    bar.opened_by_hover = opened_by_hover.map(|i| ids[i]);
    let mut confirmed = false;
    if !held {
        let pointer_moved = ctx.input(|i| i.pointer.delta() != egui::Vec2::ZERO);
        if let Some(i) = titles.iter().position(egui::Response::clicked) {
            // the pointer opened it on its way here: its click confirms it
            confirmed = opened_by_hover == Some(i) && titles[i].clicked_by(egui::PointerButton::Primary);
            if !confirmed {
                open = if open == Some(i) { None } else { Some(i) };
            }
            bar.opened_by_hover = None;
        } else if let Some(i) = titles.iter().position(egui::Response::hovered)
            && pointer_moved
            && open.is_some_and(|o| o != i)
        {
            open = Some(i);
            bar.opened_by_hover = Some(ids[i]);
        }
    }
    if open != was_open {
        match (open, was_open) {
            (Some(i), _) => egui::Popup::open_id(ctx, ids[i]),
            (None, Some(i)) => egui::Popup::close_id(ctx, ids[i]),
            (None, None) => {}
        }
    }
    ctx.data_mut(|d| d.insert_temp(memory_id, bar));
    let i = open?;
    let config = egui::menu::MenuConfig::default();
    // (egui closes a menu on a click whose press began while it was open: not on the click that
    // confirms it; Escape and the items' own close still do)
    let close_behavior = if confirmed { egui::PopupCloseBehavior::IgnoreClicks } else { config.close_behavior };
    let popup = egui::Popup::menu(&titles[i])
        .open_memory(None)
        .close_behavior(close_behavior)
        .style(config.style.clone())
        .info(egui::UiStackInfo::new(egui::UiKind::Menu).with_tag_value(egui::menu::MenuConfig::MENU_CONFIG_TAG, config));
    Some((i, popup))
}

/// The offline user guide (docs/USER_GUIDE.md), shown from Help.
const USER_GUIDE: &str = include_str!("../../../../docs/USER_GUIDE.md");

impl App {
    /// `--screenshot`: ask the viewport for a capture once, save it as PNG, then close.
    fn handle_screenshot(&mut self, ctx: &egui::Context) {
        let Some((path, delay)) = self.screenshot.clone() else { return };
        let elapsed = self.started.elapsed();
        if !self.screenshot_requested && elapsed >= delay {
            self.screenshot_requested = true;
            let ctx2 = ctx.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                let [w, h] = img.size;
                let saved = image::RgbaImage::from_raw(w as u32, h as u32, img.as_raw().to_vec()).ok_or_else(|| "pixel buffer size mismatch".to_owned()).and_then(|rgba| {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    rgba.save(&path).map_err(|e| e.to_string())
                });
                match saved {
                    Ok(()) => log::info!("screenshot saved to {} ({w}x{h})", path.display()),
                    Err(e) => log::error!("screenshot failed: {e}"),
                }
                ctx2.send_viewport_cmd(egui::ViewportCommand::Close);
            })));
        } else if self.screenshot_requested && elapsed >= delay + std::time::Duration::from_secs(5) {
            // capture never arrived (backend without screenshot support): exit anyway
            log::error!("screenshot was not delivered by the rendering backend");
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// Room for the held keys in the toolbar ("C4 Eb4 G4 Bb4 · Cm7" fits).
const HELD_LABEL_W: f32 = 210.0;

/// What is read from a stream that ended, and its engine, before both are dropped.
pub(crate) struct EndedStream {
    /// The backend's error.
    pub msg: String,
    /// The configuration the stream ran with.
    pub applied: rawdawg_audio_io::stream::ActualConfig,
    /// The backend ended it because its device changed or went away.
    pub device_changed: bool,
    pub playhead_tick: i64,
    /// The engine's last transport clock (where a take ends).
    pub clock: i64,
    /// What the engine recorded that the recorder had not taken yet, in its order.
    pub recorded: Vec<rawdawg_audio_engine::Recorded>,
}

/// How often rawDAWg tries the system's default output again while it waits for one.
const FOLLOW_DEFAULT_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// The running audio's status, most important first: voices, then the limiter, dropped and
/// late events, and a plan error, with their colours.
fn running_status(voices: u64, limiter_db: f32, dropped: u64, late: u64, plan_error: Option<&str>) -> Vec<(String, egui::Color32)> {
    let mut parts = vec![(format!("voices {voices}"), theme::TEXT)];
    if limiter_db > 0.1 {
        parts.push((format!("limiter −{limiter_db:.1} dB"), theme::WARNING));
    }
    if dropped > 0 {
        parts.push((format!("dropped {dropped}"), theme::ERROR));
    }
    if late > 0 {
        parts.push((format!("late MIDI {late}"), theme::WARNING));
    }
    if let Some(e) = plan_error {
        parts.push((e.to_owned(), theme::ERROR));
    }
    parts
}

/// A label cut to at most `max_w` points (egui shows the whole text on hover when it is cut),
/// so it can never push what follows it out of the row.
fn bounded_label(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>, max_w: f32) -> egui::Response {
    let max_w = max_w.max(40.0);
    ui.allocate_ui(egui::vec2(max_w, ui.available_height()), |ui| ui.add(egui::Label::new(text).truncate())).inner
}

/// Width a button with `text` takes in `ui`, spacing included.
fn button_width(ui: &egui::Ui, text: &str) -> f32 {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let w = ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font, egui::Color32::WHITE).size().x);
    w + 2.0 * ui.spacing().button_padding.x + ui.spacing().item_spacing.x
}

pub(crate) fn meter(ui: &mut egui::Ui, peak: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(80.0, 10.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, theme::BACKGROUND);
    let db = rawdawg_dsp::math::lin_to_db(peak).clamp(-60.0, 0.0);
    let frac = (db + 60.0) / 60.0;
    let fill = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * frac, rect.height()));
    let color = if db > -1.0 {
        theme::ERROR
    } else if db > -6.0 {
        theme::WARNING
    } else {
        theme::ACCENT
    };
    painter.rect_filled(fill, 2.0, color);
}

/// A project opened at startup, and the lock it was read under (or why it could not be locked:
/// it then opens read-only).
struct StartupOpen {
    project: Project,
    /// The project's folder, if it opened.
    dir: Option<PathBuf>,
    status: String,
    lock: Option<Result<rawdawg_project::lock::ProjectLock, rawdawg_project::lock::LockError>>,
}

/// Open the project at `p` (its folder, `project.json` or marker) at startup: its lock is taken
/// first and the project read under it, so a writable session edits the project in the folder
/// it holds (no other rawDAWg can replace it once locked). `before_load` runs in between (tests).
fn open_at_start(p: &std::path::Path, unsaved_root: Option<&std::path::Path>, before_load: &dyn Fn()) -> StartupOpen {
    let failed = |e: &dyn std::fmt::Display| StartupOpen { project: default_project(), dir: None, status: format!("Could not open {}: {e}", p.display()), lock: None };
    // the folder, also when started on its project.json or project.rawdawg marker
    let dir = match App::project_dir(unsaved_root, p) {
        Ok(d) => d,
        Err(e) => return failed(&e),
    };
    let lock = App::lock_project(unsaved_root, &dir, false);
    before_load();
    match rawdawg_project::load_project_dir(&dir) {
        Ok(project) => StartupOpen { project, status: format!("Opened {}", dir.display()), dir: Some(dir), lock: Some(lock) },
        Err(e) => failed(&e),
    }
}

fn default_project() -> Project {
    let synth = rawdawg_synthesizer::Patch::default();
    Project::new_default("Untitled", serde_json::to_value(&synth).unwrap_or(serde_json::Value::Null))
}

impl eframe::App for App {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::BACKGROUND.to_normalized_gamma_f32()
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.logic_pass(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }

    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        if self.persist_prefs {
            let _ = self.prefs.save();
        }
    }

    fn on_exit(&mut self) {
        if self.velocity_unsaved {
            self.save_prefs();
        }
        // clean shutdown: the next start must not offer safe mode because of us
        self.plugin_host.clear_marker();
        // nor recovery of work that closed without unsaved changes (a never-saved project's
        // folder goes with it)
        if !self.history.is_dirty() {
            self.give_up_session_work();
        }
    }
}

impl App {
    /// What eframe's `logic` runs every frame, also when the window is hidden and no UI runs.
    pub(crate) fn logic_pass(&mut self, ctx: &egui::Context) {
        self.step(ctx);
        // the UI takes a save's answer at the end of its frame, after its input; only in a frame
        // in which no UI runs (the window hidden: no click or key can take the close back) is it
        // taken here. Decided by this frame, not the last one: the first frame shown again after
        // a hidden one carries input of its own
        if self.ui_input_time == Some(ctx.input(|i| i.time)) {
            presets::take_save_answer(self, ctx);
            self.decide_close(ctx);
        }
    }

    /// Per-frame logic (shortcuts, input polling, engine housekeeping). Also used by headless tests.
    pub(crate) fn step(&mut self, ctx: &egui::Context) {
        self.close_taken_back = false;
        theme::apply(ctx);
        // while Save As or Open is open in its own window, the main window waits for it: this
        // frame's input is taken as it was when the frame began (Escape closing the window in
        // this frame does not let a file dropped in the same frame through). Taken first, before
        // any reader of this frame's input
        let waiting = self.file_window_blocks_main_window(ctx);
        self.held_this_frame = waiting;
        self.pointer_held = ctx.input(|i| i.pointer.any_down());
        // and no accessibility tool acts on the widgets behind the wait box (egui would let it),
        // nor does any key reach them (one may still have the keyboard: from before the window
        // opened, or from an AccessKit Focus egui applied as this frame began)
        if waiting {
            file_window::drop_background_accesskit_actions(ctx);
            file_window::wait_box_takes_the_keyboard(ctx);
            file_window::keep_keys_for_the_wait_box(ctx);
        }
        // a save around a mixer rename's Enter is a save like Ctrl+S: under the same rule
        self.deferred_save = self.main_window_takes_keys(ctx) && mixer::split_save_around_rename_enter(self, ctx);
        let waiting_for = if self.files.dialog == Some(project_files::FileDialog::Open) { "the Open window" } else { "Save As" };
        // which editor takes this frame's keys, before any of them is read: the piano roll, when
        // it takes them, runs Ctrl+S, Undo and Redo in order with its own edits
        self.decide_editor_keys(ctx);
        if self.main_window_takes_keys(ctx) && !self.deferred_save && self.piano_roll.takes_keys {
            // a Ctrl+S before any of the roll's edits, with the Copy and Select all before it, in
            // their order; a later one stays in order with the roll's edits
            let popup_open = egui::Popup::is_any_open(ctx);
            let (saves, before) = ctx.input_mut(|i| piano_roll::take_leading_saves(i, popup_open));
            if saves > 0 {
                self.save_project_checked();
                // the Save opened Save As (read, not predicted): its fence keeps the rest of the
                // frame from the roll, so the Copy and Select all that came before it run now
                if !self.main_window_takes_keys(ctx) {
                    for action in before {
                        piano_roll::run_leading_action(self, ctx, action);
                    }
                }
            }
        } else if self.main_window_takes_keys(ctx)
            && !self.deferred_save
            && ctx.input_mut(|i| i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::CTRL, egui::Key::S)))
        {
            self.save_project_checked();
        }
        if waiting && ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::WindowFocused(true)))) {
            // the main window came to the front: the file window goes in front of it again
            if let Some(id) = self.file_window_id(ctx) {
                ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Focus);
            }
        }
        presets::poll_library(self, ctx);
        self.poll_project_files(ctx);
        self.poll_plugins();
        self.poll_plugin_editors(ctx);
        self.handle_shortcuts(ctx);
        self.handle_typing(ctx);
        self.poll_midi();
        self.poll_record();
        self.poll_audio_take();
        self.place_finished_takes();
        self.sample_input_meter();
        self.commit_quiet_midi_changes();
        automation::poll_capture(self);
        // a waiting plan first: changes sent after it reach the processors it plays
        self.retry_recompile();
        self.settle_params();
        // (each import waits while a Save As writes the project)
        let mut dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        let drop_target = self.playlist.drop_target.take();
        // a file window holds the main window: what is dropped on it is not imported (the
        // main window takes no edit meanwhile; drop it again once that window is closed). While
        // a Save As writes, each import below refuses and says why itself.
        if !dropped.is_empty() && waiting && self.files.save_job.is_none() {
            self.status_line = format!("Nothing was imported while {waiting_for} is open: close it, then drop the file again");
            dropped.clear();
        }
        for p in dropped {
            let ext = p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).unwrap_or_default();
            let is_audio = matches!(ext.as_str(), "wav" | "flac" | "mp3");
            if matches!(ext.as_str(), "mid" | "midi" | "smf") {
                self.import_midi_file(&p);
            } else if let (Some((track, tick)), true) = (drop_target, is_audio) {
                // dropped on a playlist lane: an audio clip, not a new channel
                match self.import_asset_only(&p) {
                    Ok(id) => {
                        if let Some(asset_id) = rawdawg_types::AssetId::from_hex(&id)
                            && playlist::place_audio_clip(self, &asset_id, track, tick).is_some()
                        {
                            self.status_line = format!("Placed {} on the playlist", p.display());
                        } else {
                            self.status_line = format!("Imported {} but could not place it", p.display());
                        }
                    }
                    Err(e) => self.status_line = e,
                }
            } else {
                self.import_file_as_channel(&p);
            }
        }
        for sender in self.table_senders.values_mut() {
            sender.collect_retired();
        }
        waveform::flush_pending(self);
        if let AudioState::Running(sys) = &mut self.audio {
            sys.handle.collect_retired();
        }
        if matches!(&self.audio, AudioState::Running(sys) if sys.stream.is_failed())
            && let AudioState::Running(sys) = std::mem::replace(&mut self.audio, AudioState::Disabled)
        {
            self.forget_engine_bindings();
            // stopped before anything is read: a failed stream may still call back (WASAPI
            // reports a default-device change and goes on), and the recorder needs one cutoff
            let (applied, st, end) = sys.retire();
            // the device changed or went away under it (a moved or lost default output)
            let device_changed = st.invalidated.load(std::sync::atomic::Ordering::SeqCst) || st.device_gone.load(std::sync::atomic::Ordering::SeqCst);
            let ended = EndedStream {
                msg: st.error_message().unwrap_or_else(|| "stream lost".into()),
                applied,
                device_changed,
                playhead_tick: end.playhead_tick,
                clock: end.clock,
                recorded: end.recorded,
            };
            self.stream_ended(ended);
        }
        self.poll_default_follow(std::time::Instant::now());
        self.handle_screenshot(ctx);
        ctx.request_repaint_after(std::time::Duration::from_millis(33));
    }

    /// The whole window layout. Also used by headless tests.
    pub(crate) fn draw(&mut self, ui: &mut egui::Ui) {
        self.draw_parts(ui, u8::MAX);
    }

    /// Window layout with selectable parts (bitmask; tests isolate interactions).
    pub(crate) fn draw_parts(&mut self, ui: &mut egui::Ui, parts: u8) {
        // a file window the frame's logic opened (Ctrl+S on a project never saved): nothing of
        // the main window, the first menu included, takes this frame's accessibility actions
        self.fence_input_after_a_file_window_opened(ui.ctx());
        if parts & 1 != 0 {
            egui::Panel::top("menu").show(ui, |ui| self.menu(ui));
            self.fence_input_after_a_file_window_opened(ui.ctx());
        }
        if parts & 2 != 0 {
            egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));
            self.fence_input_after_a_file_window_opened(ui.ctx());
        }
        if parts & 4 != 0 {
            egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
            self.fence_input_after_a_file_window_opened(ui.ctx());
        }
        if parts & 8 != 0 {
            egui::Panel::left("browser").resizable(true).default_size(220.0).show(ui, |ui| self.browser(ui));
            self.fence_input_after_a_file_window_opened(ui.ctx());
        }
        if parts & 16 != 0 {
            egui::Panel::bottom("editor")
                .resizable(true)
                .default_size(self.editor_height_hint.unwrap_or(if self.synth_panel.graph.focus_frames > 0 { 560.0 } else { 380.0 }))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        self.editor_clip = ui.clip_rect();
                        self.editor_contents(ui)
                    });
                });
            self.fence_input_after_a_file_window_opened(ui.ctx());
        }
        if parts & 32 != 0 {
            egui::CentralPanel::default().show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt("playlist-scroll").auto_shrink([false, false]).show(ui, |ui| playlist::show(self, ui));
            });
            self.fence_input_after_a_file_window_opened(ui.ctx());
        }
        if self.show_settings {
            settings::show(self, ui.ctx());
        }
        // (here and not in the row that changed it, which may be gone before the pointer is up)
        if self.velocity_unsaved && !ui.ctx().input(|i| i.pointer.any_down()) {
            self.velocity_unsaved = false;
            self.save_prefs();
        }
        export::poll(self);
        if self.export.open {
            export::show(self, ui.ctx());
        }
        project_files::show(self, ui.ctx());
        self.fence_input_after_a_file_window_opened(ui.ctx());
        mixer::rename_window(self, ui.ctx());
        if std::mem::take(&mut self.deferred_save)
            && self.main_window_takes_keys(ui.ctx())
            && ui.ctx().input_mut(|i| i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::CTRL, egui::Key::S)))
        {
            self.save_project_checked();
        }
        recording::latency_window(self, ui.ctx());
        recording::refused_takes_window(self, ui.ctx());
        if self.show_help {
            let mut open = self.show_help;
            egui::Window::new("User guide").open(&mut open).default_size([640.0, 520.0]).resizable(true).show(ui.ctx(), |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for line in USER_GUIDE.lines() {
                        if let Some(h) = line.strip_prefix("# ") {
                            ui.heading(h);
                        } else if let Some(h) = line.strip_prefix("## ") {
                            ui.add_space(8.0);
                            ui.label(egui::RichText::new(h).strong().size(16.0));
                        } else if let Some(h) = line.strip_prefix("### ") {
                            ui.label(egui::RichText::new(h).strong());
                        } else if line.trim().is_empty() {
                            ui.add_space(4.0);
                        } else {
                            ui.label(line.replace("**", "").replace('`', ""));
                        }
                    }
                });
            });
            self.show_help = open;
        }
        // a drag whose release no control saw (its panel was hidden mid-drag) is committed now
        if !ui.ctx().input(|i| i.pointer.any_down()) {
            self.finish_abandoned_gestures();
        }
        // a piano-roll drag hidden mid-drag still ends on its own button's release or Escape
        piano_roll::follow_unseen_gesture(self, ui.ctx());
        // a piano-roll stretch or move shows its pointer until its release, also with the roll
        // hidden mid-drag
        if let Some(icon) = piano_roll::drag_cursor(self) {
            ui.ctx().set_cursor_icon(icon);
        }
        self.end_control_gestures_left_open(ui.ctx());
        // Record which window layer owns keyboard focus at the end of the pass (before Escape
        // clears focus in the next frame's begin_pass).
        let focused_id = ui.ctx().memory(|m| m.focused());
        self.focused_layer = focused_id.and_then(|id| {
            let prev = ui.ctx().options(|o| o.input_options.surrender_focus_on);
            ui.ctx().options_mut(|o| o.input_options.surrender_focus_on = egui::SurrenderFocusOn::Never);
            let layer = ui.ctx().read_response(id).map(|r| r.layer_id);
            ui.ctx().options_mut(|o| o.input_options.surrender_focus_on = prev);
            layer
        });
        // Undo or Redo left to a piano roll that did not take them this frame
        piano_roll::run_left_history_keys(self, ui.ctx());
        // after this frame's input: a Save pressed in this frame started its write after `step`
        // answered the close request, so hold the close for it too; then a finished preset save
        // closes the window only if the close still stands
        self.hold_close_for_new_preset_save(ui.ctx());
        presets::take_save_answer(self, ui.ctx());
        self.decide_close(ui.ctx());
        self.ui_input_time = Some(ui.ctx().input(|i| i.time));
    }

    fn editor_contents(&mut self, ui: &mut egui::Ui) {
        match self.editor_view {
            EditorView::Rack => self.rack(ui),
            EditorView::PianoRoll => piano_roll::show(self, ui),
            EditorView::Automation => automation::show(self, ui),
            EditorView::Mixer => mixer::show(self, ui),
            EditorView::Effect => match self.effect_editor {
                Some(id) => effect_panel::show(self, ui, id),
                None => {
                    ui.label("Pick an effect in the mixer (F9).");
                }
            },
            EditorView::Synth => {
                let is_synth =
                    self.selected_channel.and_then(|id| self.project.channel(id)).is_some_and(|c| c.instrument.type_id.as_str() == rawdawg_types::ids::native_types::SYNTH);
                match (is_synth, self.selected_channel.and_then(|id| self.project.channel(id)).map(|c| c.instrument.id)) {
                    (true, _) => synth_panel::show(self, ui),
                    (false, Some(inst)) => instrument_panel::show(self, ui, inst),
                    _ => {
                        ui.label("Select a channel in the rack.");
                    }
                }
            }
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.send(EngineCommand::Panic { source: None });
        if self.persist_prefs {
            let _ = self.prefs.save();
        }
    }
}

/// Case-insensitive search over the given fields (empty needle matches everything).
pub(crate) fn browser_matches(needle: &str, fields: &[&str]) -> bool {
    needle.is_empty() || fields.iter().any(|f| f.to_lowercase().contains(needle))
}

impl App {
    pub(crate) fn toggle_favorite(&mut self, key: &str) {
        if let Some(i) = self.prefs.favorites.iter().position(|x| x == key) {
            self.prefs.favorites.remove(i);
        } else {
            self.prefs.favorites.push(key.to_owned());
        }
        self.save_prefs();
    }
}

/// Third-party instances the project references (no host yet): shown as preserved stand-ins.
pub(crate) fn missing_plugin_notes(project: &Project, host: &crate::plugins::PluginHost) -> Vec<String> {
    let label = |i: &rawdawg_project::Instance, owner: &str, reason: &str| {
        format!(
            "{owner}: {} ({:?}) is not available — {reason}; its state is preserved",
            if i.display_name.is_empty() { i.type_id.as_str() } else { i.display_name.as_str() },
            i.format
        )
    };
    let mut out = Vec::new();
    for c in &project.channels {
        if let Some(reason) = host.unavailable_reason(&c.instrument) {
            out.push(label(&c.instrument, &c.name, &reason));
        }
    }
    for m in &project.mixer.channels {
        for i in &m.inserts {
            if let Some(reason) = host.unavailable_reason(i) {
                out.push(label(i, &m.name, &reason));
            }
        }
    }
    out
}

impl App {
    /// Scan progress, hosted-mirror value refresh and crash-marker housekeeping (UI rate).
    pub(crate) fn poll_plugins(&mut self) {
        if self.plugin_host.poll() {
            let r = self.plugin_host.last_report.clone().unwrap_or_default();
            self.status_line =
                format!("Plugin scan: {} found, {} scanned, {} quarantined, {} unchanged", self.plugin_host.catalog.plugins().count(), r.scanned, r.quarantined, r.unchanged);
            // instances that were stand-ins may be hostable now
            self.recompile();
        }
        self.plugin_refresh_counter = self.plugin_refresh_counter.wrapping_add(1);
        if self.plugin_refresh_counter.is_multiple_of(6) {
            for m in self.other_mirrors.values_mut() {
                if let Some(live) = rawdawg_plugin_host::hosted_mut(m.as_mut()) {
                    live.collect_returns();
                    live.refresh_values();
                }
            }
        }
    }

    /// Add a catalog plugin to the project: effects become inserts on `mixer_target`,
    /// instruments replace the selected channel's instrument.
    pub(crate) fn add_catalog_plugin(&mut self, desc: &rawdawg_plugin_host::PluginDescription, module_path: &std::path::Path, mixer_target: rawdawg_types::MixerChannelId) {
        let format = match desc.format {
            rawdawg_plugin_host::Format::Clap => rawdawg_project::PluginFormat::Clap,
            rawdawg_plugin_host::Format::Vst3 => rawdawg_project::PluginFormat::Vst3,
        };
        let inst = rawdawg_project::Instance::external(format, &desc.plugin_id, &desc.name, &desc.vendor, &desc.version, Some(module_path.display().to_string()));
        let iid = inst.id;
        if desc.is_instrument && !desc.is_effect {
            let Some(channel_id) = self.selected_channel else {
                self.status_line = "Select a channel to give it this instrument".to_owned();
                return;
            };
            self.apply(Command::SetInstrument { channel_id, instance: inst });
            self.editor_view = EditorView::Synth;
        } else {
            if self.try_apply(Command::AddInsert { mixer_id: mixer_target, instance: inst, index: None }) {
                self.effect_editor = Some(iid);
                self.editor_view = EditorView::Effect;
            }
        }
    }
}

/// Id of a rack row's drag grip (stable, for input tests).
pub(crate) fn rack_rename_id(id: ChannelId) -> egui::Id {
    egui::Id::unique(("rack-rename", id))
}

pub(crate) fn rack_grip_id(id: ChannelId) -> egui::Id {
    egui::Id::unique(("rack-grip", id))
}

/// The input the preferences ask for (`None`: no input); its rate and buffer follow the output.
fn input_request(prefs: &crate::prefs::Preferences) -> Option<rawdawg_audio_io::capture::InputConfigRequest> {
    prefs.input_enabled.then(|| rawdawg_audio_io::capture::InputConfigRequest {
        device_id: prefs.input_device_id.clone(),
        sample_rate_hz: None,
        buffer_frames: None,
        channels: prefs.input_channels,
    })
}

/// The voice count of a synth's saved state (one saved without it, or empty: the default sound's).
fn voice_count(state: &serde_json::Value) -> u64 {
    state.get("max_voices").and_then(|v| v.as_u64()).unwrap_or_else(|| u64::from(rawdawg_synthesizer::Patch::default().max_voices))
}
