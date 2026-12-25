//! Piano roll (CORE-03): keyboard ruler, bar/beat grid, draw/move/resize/delete,
//! box selection, clipboard, duplicate, nudge, snap with triplets, velocity lane,
//! scale highlight/snap, chord insertion and quantize with strength + preview.
//! Same note model as the step grid; every persistent edit is a command.

use super::{App, EngineCommand, PointerState};
use crate::theme;
use egui::{Color32, Pos2, Rect, Sense, Stroke, pos2, vec2};
use rawdawg_project::{Command, Note};
use rawdawg_types::events::{EventSource, TimedEvent};
use rawdawg_types::units::{PPQ, Tick};
use rawdawg_types::{ChannelId, NoteId, PatternId};
use std::collections::HashSet;

const KEYS_W: f32 = 52.0;
const RULER_H: f32 = 20.0;
const VEL_H: f32 = 72.0;
/// Width kept in the header for the count of notes and of selected ones, and the least of it that
/// is worth staying on a row for (the text is cut short there, whole on hover).
const COUNT_W: f32 = 150.0;
const COUNT_MIN_W: f32 = 60.0;
const EXPR_H: f32 = 56.0;
const MIN_ROW_H: f32 = 6.0;
const MAX_ROW_H: f32 = 28.0;
/// Points at a note's right end that grab its length, and the narrowest note that has them.
const EDGE_GRAB: f32 = 7.0;
const MIN_EDGE_NOTE_W: f32 = 10.0;

/// Whether a press at `p` on the note drawn at `note` stretches it (else it moves it): one test
/// for the press and for the pointer that announces it.
fn on_resize_edge(note: Rect, p: Pos2) -> bool {
    p.x > note.max.x - EDGE_GRAB && note.width() > MIN_EDGE_NOTE_W
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Snap {
    Off,
    Bar,
    Beat,
    Half,
    Quarter,
    Eighth,
    Sixteenth,
    ThirtySecond,
    EighthT,
    SixteenthT,
}

impl Snap {
    pub const ALL: [Snap; 10] = [Snap::Off, Snap::Bar, Snap::Beat, Snap::Half, Snap::Quarter, Snap::Eighth, Snap::Sixteenth, Snap::ThirtySecond, Snap::EighthT, Snap::SixteenthT];
    pub fn label(self) -> &'static str {
        match self {
            Snap::Off => "Off",
            Snap::Bar => "Bar",
            Snap::Beat => "Beat",
            Snap::Half => "1/2",
            Snap::Quarter => "1/4",
            Snap::Eighth => "1/8",
            Snap::Sixteenth => "1/16",
            Snap::ThirtySecond => "1/32",
            Snap::EighthT => "1/8T",
            Snap::SixteenthT => "1/16T",
        }
    }
    /// Grid size in ticks (`bar_ticks`/`beat_ticks` come from the meter at the pattern start).
    pub fn ticks(self, bar_ticks: i64, beat_ticks: i64) -> Option<i64> {
        Some(match self {
            Snap::Off => return None,
            Snap::Bar => bar_ticks,
            Snap::Beat => beat_ticks,
            Snap::Half => PPQ * 2,
            Snap::Quarter => PPQ,
            Snap::Eighth => PPQ / 2,
            Snap::Sixteenth => PPQ / 4,
            Snap::ThirtySecond => PPQ / 8,
            Snap::EighthT => PPQ / 3,
            Snap::SixteenthT => PPQ / 6,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Tool {
    Draw,
    Select,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Chord {
    None,
    Major,
    Minor,
    Seventh,
    MinorSeventh,
    MajorSeventh,
    Sus2,
    Sus4,
    Dim,
    Aug,
    Power,
    Octave,
}

impl Chord {
    pub const ALL: [Chord; 12] = [
        Chord::None,
        Chord::Major,
        Chord::Minor,
        Chord::Seventh,
        Chord::MinorSeventh,
        Chord::MajorSeventh,
        Chord::Sus2,
        Chord::Sus4,
        Chord::Dim,
        Chord::Aug,
        Chord::Power,
        Chord::Octave,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Chord::None => "Single note",
            Chord::Major => "Major",
            Chord::Minor => "Minor",
            Chord::Seventh => "7",
            Chord::MinorSeventh => "m7",
            Chord::MajorSeventh => "maj7",
            Chord::Sus2 => "sus2",
            Chord::Sus4 => "sus4",
            Chord::Dim => "dim",
            Chord::Aug => "aug",
            Chord::Power => "Power (5)",
            Chord::Octave => "Octave",
        }
    }
    pub fn intervals(self) -> &'static [i32] {
        match self {
            Chord::None => &[0],
            Chord::Major => &[0, 4, 7],
            Chord::Minor => &[0, 3, 7],
            Chord::Seventh => &[0, 4, 7, 10],
            Chord::MinorSeventh => &[0, 3, 7, 10],
            Chord::MajorSeventh => &[0, 4, 7, 11],
            Chord::Sus2 => &[0, 2, 7],
            Chord::Sus4 => &[0, 5, 7],
            Chord::Dim => &[0, 3, 6],
            Chord::Aug => &[0, 4, 8],
            Chord::Power => &[0, 7],
            Chord::Octave => &[0, 12],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ScaleMode {
    Major,
    NaturalMinor,
    HarmonicMinor,
    Dorian,
    Mixolydian,
    PentatonicMajor,
    PentatonicMinor,
    Blues,
}

impl ScaleMode {
    pub const ALL: [ScaleMode; 8] = [
        ScaleMode::Major,
        ScaleMode::NaturalMinor,
        ScaleMode::HarmonicMinor,
        ScaleMode::Dorian,
        ScaleMode::Mixolydian,
        ScaleMode::PentatonicMajor,
        ScaleMode::PentatonicMinor,
        ScaleMode::Blues,
    ];
    pub fn label(self) -> &'static str {
        match self {
            ScaleMode::Major => "Major",
            ScaleMode::NaturalMinor => "Minor",
            ScaleMode::HarmonicMinor => "Harmonic minor",
            ScaleMode::Dorian => "Dorian",
            ScaleMode::Mixolydian => "Mixolydian",
            ScaleMode::PentatonicMajor => "Pentatonic major",
            ScaleMode::PentatonicMinor => "Pentatonic minor",
            ScaleMode::Blues => "Blues",
        }
    }
    pub fn degrees(self) -> &'static [u8] {
        match self {
            ScaleMode::Major => &[0, 2, 4, 5, 7, 9, 11],
            ScaleMode::NaturalMinor => &[0, 2, 3, 5, 7, 8, 10],
            ScaleMode::HarmonicMinor => &[0, 2, 3, 5, 7, 8, 11],
            ScaleMode::Dorian => &[0, 2, 3, 5, 7, 9, 10],
            ScaleMode::Mixolydian => &[0, 2, 4, 5, 7, 9, 10],
            ScaleMode::PentatonicMajor => &[0, 2, 4, 7, 9],
            ScaleMode::PentatonicMinor => &[0, 3, 5, 7, 10],
            ScaleMode::Blues => &[0, 3, 5, 6, 7, 10],
        }
    }
}

pub const NOTE_NAMES: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];

pub fn pitch_name(p: u8) -> String {
    format!("{}{}", NOTE_NAMES[(p % 12) as usize], (p / 12) as i32 - 1)
}

fn in_scale(pitch: u8, root: u8, mode: ScaleMode) -> bool {
    mode.degrees().contains(&((pitch + 12 - root % 12) % 12))
}

fn snap_to_scale(pitch: i32, root: u8, mode: ScaleMode) -> i32 {
    for d in 0..7 {
        for cand in [pitch - d, pitch + d] {
            if (0..=127).contains(&cand) && in_scale(cand as u8, root, mode) {
                return cand;
            }
        }
    }
    pitch.clamp(0, 127)
}

enum Gesture {
    /// Move selected notes; `orig` are the notes before the gesture, `anchor` the pointer start.
    Move {
        orig: Vec<Note>,
        anchor_tick: i64,
        anchor_pitch: i32,
        moved: bool,
        /// The pattern's size when the gesture began (it grows while notes pass its end, and
        /// shrinks back to this when they come back).
        start: Option<PatternSize>,
    },
    /// Resize selected notes from their right edge; `stretched` once the pointer moved far enough
    /// to change a length (a click, however long it is held, changes none). `drawn`: the note (a
    /// chord's root) the press drew, there only once the gesture is committed.
    Resize {
        orig: Vec<Note>,
        drawn: Option<NoteId>,
        anchor_tick: i64,
        stretched: bool,
        start: Option<PatternSize>,
    },
    Box {
        start: Pos2,
        additive: bool,
    },
    /// Right-button press: deletes the notes it passes over; `removed` once it deleted one (its
    /// release then opens no menu).
    Erase {
        removed: bool,
    },
    /// Velocity lane draw/ramp: (tick, velocity) of the press.
    Velocity {
        orig: Vec<Note>,
        start_tick: i64,
        start_vel: f32,
    },
}

impl Gesture {
    /// The button that started the gesture: it alone drags and ends it (a second button pressed
    /// or let go meanwhile does neither).
    fn button(&self) -> egui::PointerButton {
        match self {
            Gesture::Erase { .. } => egui::PointerButton::Secondary,
            _ => egui::PointerButton::Primary,
        }
    }
}

/// What the next note drawn copies: the note last touched in the roll (pressed, or drawn), with
/// what the roll's own drags changed of it since.
#[derive(Clone, Copy, Debug)]
struct NoteTemplate {
    /// That note; its values below stay when it is deleted.
    source: Option<NoteId>,
    length: i64,
    velocity: f32,
}

impl Default for NoteTemplate {
    fn default() -> Self {
        Self { source: None, length: PPQ / 4, velocity: 0.8 }
    }
}

impl NoteTemplate {
    fn of(n: &Note) -> Self {
        Self { source: Some(n.id), length: n.duration_ticks.0.max(1), velocity: n.velocity }
    }
}

pub(crate) struct QuantizeDialog {
    pub strength: f32,
    pub preview: bool,
    /// Notes before preview (restored on cancel/apply through the gesture).
    previewing: bool,
    /// The strength and grid last previewed: a frame that changes neither previews nothing
    /// again (no preview step, no recompile), however long the preview stays open.
    previewed: Option<(f32, i64)>,
    /// What the notes captured for the preview are (`clipboard_preview`).
    preview_target: Option<QuantizeTarget>,
    /// What the dialog last drawn said it acts on: a click on Apply confirms that, and nothing
    /// else.
    shown: Option<QuantizeTarget>,
}

/// What a quantize acts on, always taken together: the lane the roll shows and the very notes of
/// it (the selected ones, or all with none selected), whichever way they were chosen: a note an
/// Undo brings into the lane is not one of "all" the dialog showed before (review 6470233535).
struct QuantizeTarget {
    pattern: PatternId,
    channel: ChannelId,
    notes: HashSet<NoteId>,
}

impl QuantizeTarget {
    /// The lane shown and its notes a quantize acts on now, in the lane's order.
    fn scope(app: &App) -> Option<(PatternId, ChannelId, impl Iterator<Item = &Note>)> {
        let (pattern, channel) = target_ids(app)?;
        let selection = &app.piano_roll.selection;
        Some((pattern, channel, shown_lane(app).iter().filter(|n| selection.is_empty() || selection.contains(&n.id))))
    }

    fn now(app: &App) -> Option<Self> {
        #[cfg(test)]
        TARGETS_TAKEN.set(TARGETS_TAKEN.get() + 1);
        let (pattern, channel, notes) = Self::scope(app)?;
        Some(Self { pattern, channel, notes: notes.map(|n| n.id).collect() })
    }

    /// Whether a quantize would act on these notes now. In any order (a preview may reorder the
    /// lane), and with nothing copied: the open dialog asks in every frame.
    fn is_now(&self, app: &App) -> bool {
        let Some((pattern, channel, notes)) = Self::scope(app) else { return false };
        let mut found = 0;
        (pattern, channel) == (self.pattern, self.channel) && notes.inspect(|_| found += 1).all(|n| self.notes.contains(&n.id)) && found == self.notes.len()
    }
}

#[cfg(test)]
thread_local! {
    /// How often a quantize target was taken (its notes' ids copied) in this test.
    pub(crate) static TARGETS_TAKEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The piano roll's note drags and its quantize preview each own the history's gesture under a
/// name of their own (`super::gesture_owner`): neither resolves the other's, nor a control's.
const OWNER: rawdawg_project::GestureOwner = super::gesture_owner::PIANO_ROLL;
const QUANTIZE: rawdawg_project::GestureOwner = super::gesture_owner::QUANTIZE;

/// Where the grid's notes are on screen: one mapping for drawing them, finding the note under the
/// pointer and telling whether a pasted note can be reached (review 6446538227).
#[derive(Clone, Copy, Debug)]
struct Geometry {
    /// The grid as laid out (where its coordinates start).
    grid: Rect,
    /// The part of it on screen: the editor's scroll area may clip a roll taller than it
    /// (review 6448874705).
    visible: Rect,
    scroll_tick: f32,
    ppt: f32,
    view_top: f32,
    row_h: f32,
}

impl Geometry {
    fn x_of(&self, tick: i64) -> f32 {
        self.grid.min.x + (tick as f32 - self.scroll_tick) * self.ppt
    }
    fn y_of(&self, pitch_edge: f32) -> f32 {
        self.grid.min.y + (self.view_top - pitch_edge) * self.row_h
    }
    /// A note's rectangle (at least 3 points wide), as drawn and hit.
    fn note_rect(&self, n: &Note) -> Rect {
        Rect::from_min_max(
            pos2(self.x_of(n.tick.0), self.y_of(f32::from(n.pitch) + 1.0)),
            pos2(self.x_of(n.end_tick().0).max(self.x_of(n.tick.0) + 3.0), self.y_of(f32::from(n.pitch))),
        )
    }
    /// Whether some of `n` is on screen (where it is drawn and can be pressed).
    fn shows(&self, n: &Note) -> bool {
        self.note_rect(n).intersects(self.visible)
    }
}

/// The topmost note under `p`, as drawn: a selected one before any other.
fn topmost_at<'a>(notes: &'a [Note], selection: &HashSet<NoteId>, geo: &Geometry, p: Pos2) -> Option<&'a Note> {
    let under = |sel: bool| notes.iter().rev().find(|n| selection.contains(&n.id) == sel && geo.note_rect(n).contains(p));
    under(true).or_else(|| under(false))
}

/// What a left press on a note starts, which the pointer shows before the press and keeps
/// until the release.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NoteGrab {
    Resize,
    Move,
}

impl NoteGrab {
    fn cursor(self) -> egui::CursorIcon {
        match self {
            NoteGrab::Resize => egui::CursorIcon::ResizeHorizontal,
            NoteGrab::Move => egui::CursorIcon::Move,
        }
    }
}

/// Whether the history lets the roll's note drags edit: not held (a save), and no other edit's
/// gesture open (the quantize preview's, a control's), which would refuse every step of the drag.
fn history_admits_drag(app: &App) -> bool {
    !app.history.is_held() && app.history.gesture_owner().is_none_or(|o| o == OWNER)
}

/// The selection a left press on note `n` leaves: Shift toggles `n`, a press on an unselected
/// note selects it alone, a press on a selected one keeps the selection.
fn select_on_press(selection: &mut HashSet<NoteId>, n: &Note, shift: bool) {
    if shift {
        if !selection.remove(&n.id) {
            selection.insert(n.id);
        }
    } else if !selection.contains(&n.id) {
        selection.clear();
        selection.insert(n.id);
    }
}

/// Keeps selected only the notes of the lane the roll shows (none when there is no such lane):
/// the roll's edits act on the selected notes, or on all with none selected. Run by every edit,
/// Undo and Redo as it is made, whether or not the roll is drawn (`App::try_apply`, `App::undo`,
/// `App::redo`), so a note that went is not selected when a later step brings it back (review
/// 6469814251); and by the roll's frame, for what changes without one (a cancelled drawing,
/// another channel). One lookup a note while something is selected, and nothing more while the
/// selection is in the lane.
pub(crate) fn reconcile_selection(app: &mut App) {
    if app.piano_roll.selection.is_empty() {
        return;
    }
    let (notes, selection) = (shown_lane(app), &app.piano_roll.selection);
    if notes.iter().filter(|n| selection.contains(&n.id)).count() != selection.len() {
        let kept = notes.iter().map(|n| n.id).filter(|id| selection.contains(id)).collect();
        app.piano_roll.selection = kept;
    }
}

/// Whether a left press at `p` on note `n` of `notes` starts a drag, and which: none when the
/// history refuses the roll's edits, or when the press leaves no note selected to drag (by
/// `select_on_press`, only Shift on the last selected note does). One decision for the press and
/// for the pointer that announces it; it copies nothing, as the hover asks it every frame (the
/// lane is walked only for Shift on a selected note).
fn press_drags(app: &App, notes: &[Note], n: &Note, p: Pos2, geo: &Geometry, shift: bool) -> Option<NoteGrab> {
    if !history_admits_drag(app) {
        return None;
    }
    let selection = &app.piano_roll.selection;
    let leaves_notes = !(shift && selection.contains(&n.id)) || notes.iter().any(|x| x.id != n.id && selection.contains(&x.id));
    leaves_notes.then(|| if on_resize_edge(geo.note_rect(n), p) { NoteGrab::Resize } else { NoteGrab::Move })
}

/// The pointer over the grid with no button held: what a left press at `pointer` would start,
/// read from the roll as this frame left it (the next press acts on that). `over` is the press's
/// own condition (the roll's surface holds the pointer: no menu or window in front). While a
/// button is held there is no hover: a drag shows its own pointer (`drag_cursor`), and a press
/// that started none (a Shift press that only deselected) shows the normal arrow until its release.
fn hover_grab(app: &App, over: bool, pointer: Option<Pos2>, mods: egui::Modifiers, button_down: bool) -> Option<NoteGrab> {
    if button_down || app.piano_roll.gesture.is_some() {
        return None;
    }
    // Ctrl+press on a note box-selects
    let p = pointer.filter(|p| over && !mods.command && app.piano_roll.grid_rect.contains(*p))?;
    let (pid, cid) = target_ids(app)?;
    let lane = app.project.pattern(pid)?.lanes.iter().find(|l| l.channel_id == cid)?;
    let geo = app.piano_roll.geometry();
    let n = topmost_at(&lane.notes, &app.piano_roll.selection, &geo, p)?;
    press_drags(app, &lane.notes, n, p, &geo, mods.shift)
}

/// A gesture of the roll's that the roll did not see this frame (it is hidden: F6, F8, F9 or a
/// tab switched the editor view mid-drag) ends here alone, as it would in the roll and in the
/// roll's order: the release of the button that started it ends it as a release does
/// (`end_unseen_gesture`), whatever other button is held; only a drag that goes on is cancelled
/// by Escape (keeping the selection). Run at the frame's end.
pub(crate) fn follow_unseen_gesture(app: &mut App, ctx: &egui::Context) {
    let Some(button) = app.piano_roll.gesture.as_ref().map(Gesture::button) else { return };
    if app.piano_roll.drawn_pass == ctx.cumulative_pass_nr() {
        return;
    }
    // the release first, as the roll handles the pointer before its keys (review 6452635929);
    // its release event counts also when the button is pressed again in the same frame, and the
    // new press starts nothing of it (review 6452532137)
    if ctx.input(|i| i.pointer.button_released(button) || !i.pointer.button_down(button)) {
        end_unseen_gesture(app);
        return;
    }
    // (read before the input lock: egui's memory and input share the context lock) Escape as the
    // roll takes it: not from an open menu or a focused text field
    let keys = !egui::Popup::is_any_open(ctx) && ctx.memory(|m| m.focused().is_none()) && app.main_window_takes_keys(ctx);
    if keys && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        cancel_gesture(app);
    }
}

/// The pointer of the roll's stretch or move under way. The frame shows it whether or not the
/// roll is drawn: a drag goes on until the release also when the roll was hidden mid-drag (F6),
/// and `follow_unseen_gesture` ends it then.
pub(crate) fn drag_cursor(app: &App) -> Option<egui::CursorIcon> {
    match app.piano_roll.gesture {
        Some(Gesture::Resize { .. }) => Some(NoteGrab::Resize.cursor()),
        Some(Gesture::Move { .. }) => Some(NoteGrab::Move.cursor()),
        _ => None,
    }
}

/// Screen position of (tick, pitch) inside the grid for the current view (tests).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn grid_point(st: &PianoRollState, full: Rect, tick: i64, pitch: f32) -> Pos2 {
    let grid_min = pos2(full.min.x + KEYS_W, full.min.y + RULER_H);
    pos2(grid_min.x + (tick as f32 - st.scroll_tick) * st.px_per_tick, grid_min.y + (st.view_top - pitch) * st.row_h)
}

pub(crate) struct PianoRollState {
    pub snap: Snap,
    pub tool: Tool,
    pub chord: Chord,
    pub scale_highlight: bool,
    pub scale_snap: bool,
    pub scale_root: u8,
    pub scale_mode: ScaleMode,
    /// Pitch (fractional) at the top edge of the grid.
    view_top: f32,
    /// First visible tick.
    pub(crate) scroll_tick: f32,
    px_per_tick: f32,
    pub(crate) row_h: f32,
    /// The note grid as last laid out, and the part of it on screen (what a paste scrolls its
    /// notes into).
    grid_rect: Rect,
    grid_visible: Rect,
    /// The visible part of the roll as last drawn, and the layer it was drawn on: whether the
    /// pointer is over it (and not over a window in front of it) before it is drawn again.
    surface: Rect,
    surface_layer: Option<egui::LayerId>,
    /// The roll takes this frame's editing keys (`takes_keys`, decided by the main window's
    /// shortcuts before they read any): Undo and Redo are then left to it, run in order with its
    /// own commands, or at the frame's end if it did not take them.
    pub(crate) takes_keys: bool,
    /// The egui pass the roll's interaction last ran in: a gesture the roll did not see in this
    /// pass is followed by the frame (`follow_unseen_gesture`).
    drawn_pass: u64,
    pub selection: HashSet<NoteId>,
    gesture: Option<Gesture>,
    /// Pattern/channel the gesture belongs to.
    gesture_target: Option<(PatternId, ChannelId)>,
    /// What the next note drawn copies.
    template: NoteTemplate,
    /// Notes sounding from the mouse: the channel each was sent to, its live note id, its pitch.
    audition: Vec<(ChannelId, u32, u8)>,
    next_live_id: u32,
    pub clipboard: Vec<Note>,
    /// Notes captured when a quantize preview starts (restored through the gesture).
    clipboard_preview: Vec<Note>,
    pub quantize: Option<QuantizeDialog>,
    /// The right-click menu is open: the lane it was opened on, and the grid line at or before
    /// the point.
    menu_at: Option<(PatternId, ChannelId, i64)>,
    /// Hovered-note tooltip text.
    hover_text: String,
    /// Channel shown when the selected channel is not a pattern lane target.
    pub channel: Option<ChannelId>,
}

impl Default for PianoRollState {
    fn default() -> Self {
        Self {
            snap: Snap::Sixteenth,
            tool: Tool::Draw,
            chord: Chord::None,
            scale_highlight: false,
            scale_snap: false,
            scale_root: 0,
            scale_mode: ScaleMode::Major,
            view_top: 76.0,
            scroll_tick: 0.0,
            px_per_tick: 80.0 / PPQ as f32,
            row_h: 14.0,
            grid_rect: Rect::NOTHING,
            grid_visible: Rect::NOTHING,
            drawn_pass: u64::MAX,
            surface: Rect::NOTHING,
            surface_layer: None,
            takes_keys: false,
            selection: HashSet::new(),
            gesture: None,
            gesture_target: None,
            template: NoteTemplate::default(),
            audition: Vec::new(),
            next_live_id: 0x4D00_0000,
            clipboard: Vec::new(),
            clipboard_preview: Vec::new(),
            quantize: None,
            menu_at: None,
            hover_text: String::new(),
            channel: None,
        }
    }
}

impl PianoRollState {
    pub fn gesture_active(&self) -> bool {
        self.gesture.is_some()
    }

    /// The grid's mapping for the view as it is now (in the grid as last drawn).
    fn geometry(&self) -> Geometry {
        Geometry { grid: self.grid_rect, visible: self.grid_visible, scroll_tick: self.scroll_tick, ppt: self.px_per_tick, view_top: self.view_top, row_h: self.row_h }
    }

    /// Whether some of `n` shows in the grid as last drawn (where it can be pressed).
    #[cfg(test)]
    pub(crate) fn note_in_view(&self, n: &Note) -> bool {
        self.geometry().shows(n)
    }

    /// Whether some of row `pitch` is on screen in the grid as last drawn.
    #[cfg(test)]
    pub(crate) fn pitch_in_view(&self, pitch: u8) -> bool {
        let geo = self.geometry();
        let (top, bottom) = (geo.y_of(f32::from(pitch) + 1.0), geo.y_of(f32::from(pitch)));
        bottom > self.grid_visible.min.y && top < self.grid_visible.max.y
    }

    /// The grid as laid out and the part of it on screen, as last drawn (tests).
    #[cfg(test)]
    pub(crate) fn grid_rects(&self) -> (Rect, Rect) {
        (self.grid_rect, self.grid_visible)
    }

    /// The range of `view_top` that keeps the grid's on-screen part within pitches 0–128: no
    /// empty rows above the top one, nor below pitch 0 while there is room above.
    fn view_top_range(&self) -> (f32, f32) {
        let above = (self.grid_visible.min.y - self.grid_rect.min.y) / self.row_h;
        let below = (self.grid_visible.max.y - self.grid_rect.min.y) / self.row_h;
        let hi = 128.0 + above.max(0.0);
        (below.min(hi), hi)
    }

    fn clamp_view_top(&mut self) {
        let (lo, hi) = self.view_top_range();
        if lo.is_finite() && hi.is_finite() {
            self.view_top = self.view_top.clamp(lo, hi);
        }
    }

    /// Scrolls, unless one of `notes` is on screen, so the one nearest to the middle of the
    /// grid's on-screen part is: its row in that middle, and in time too if it is out of view
    /// there.
    fn reveal_notes(&mut self, notes: &[Note]) {
        let geo = self.geometry();
        let vis = self.grid_visible;
        if !(vis.is_positive() && self.row_h > 0.0 && self.px_per_tick > 0.0) || notes.iter().any(|n| geo.shows(n)) {
            return;
        }
        let middle = vis.center();
        let Some(n) = notes.iter().min_by(|a, b| geo.note_rect(a).center().distance(middle).total_cmp(&geo.note_rect(b).center().distance(middle))) else {
            return;
        };
        let r = geo.note_rect(n);
        if r.max.y <= vis.min.y || r.min.y >= vis.max.y {
            self.view_top = f32::from(n.pitch) + 0.5 + (middle.y - self.grid_rect.min.y) / self.row_h;
            self.clamp_view_top();
        }
        if r.max.x <= vis.min.x || r.min.x >= vis.max.x {
            self.scroll_tick = ((n.tick.0 + n.duration_ticks.0 / 2) as f32 - (middle.x - self.grid_rect.min.x) / self.px_per_tick).max(0.0);
        }
    }

    /// Notes sounding while the pointer draws or moves them.
    #[cfg(test)]
    pub(crate) fn auditioning(&self) -> bool {
        !self.audition.is_empty()
    }
}

/// Snap a tick down to the grid (`None` = no snap).
fn snap_tick(tick: i64, grid: Option<i64>) -> i64 {
    match grid {
        Some(g) if g > 0 => tick.div_euclid(g) * g,
        _ => tick,
    }
}
fn snap_round(tick: i64, grid: Option<i64>) -> i64 {
    match grid {
        Some(g) if g > 0 => ((tick as f64 / g as f64).round() as i64) * g,
        _ => tick,
    }
}

/// `n` with its end moved by `dt` ticks, onto `grid` and at most to `limit`. It keeps its length,
/// on the grid or not, until the pointer has moved half a grid step; its shortest length is one
/// step, or its own when that is shorter.
fn stretched_note(n: &Note, dt: i64, grid: Option<i64>, limit: i64) -> Note {
    if snap_round(dt, grid) == 0 {
        return *n;
    }
    let shortest = grid.unwrap_or(PPQ / 32).max(1).min(n.duration_ticks.0);
    let end = snap_round(n.end_tick().0 + dt, grid).max(n.tick.0 + shortest);
    // stretching past the end grows the pattern (see preview_update)
    let end = end.min(limit).max(n.tick.0 + 1);
    Note { duration_ticks: Tick(end - n.tick.0), ..*n }
}

fn velocity_color(v: f32) -> Color32 {
    let t = v.clamp(0.0, 1.0);
    let base = theme::ACCENT;
    Color32::from_rgb((base.r() as f32 * (0.45 + 0.55 * t)) as u8, (base.g() as f32 * (0.45 + 0.55 * t)) as u8, (base.b() as f32 * (0.45 + 0.55 * t)) as u8)
}

/// Pattern + channel the roll edits.
fn target_ids(app: &App) -> Option<(PatternId, ChannelId)> {
    let pid = app.project.selected_pattern.or_else(|| app.project.patterns.first().map(|p| p.id))?;
    let cid = app.piano_roll.channel.filter(|c| app.project.channel(*c).is_some()).or(app.selected_channel).or_else(|| app.project.channels.first().map(|c| c.id))?;
    Some((pid, cid))
}

/// The notes of the lane the roll shows (none when there is no such lane).
fn shown_lane(app: &App) -> &[Note] {
    let lane = target_ids(app).and_then(|(pid, cid)| app.project.pattern(pid)?.lanes.iter().find(|l| l.channel_id == cid));
    lane.map_or(&[], |l| &l.notes)
}

/// Pattern + channel the roll edits, with the lane's notes (empty when no lane yet).
fn target(app: &App) -> Option<(PatternId, ChannelId, Vec<Note>, Tick)> {
    let (pid, cid) = target_ids(app)?;
    let pat = app.project.pattern(pid)?;
    let notes = pat.lanes.iter().find(|l| l.channel_id == cid).map(|l| l.notes.clone()).unwrap_or_default();
    Some((pid, cid, notes, pat.length_ticks))
}

/// Sounds `pitch` on `channel`, the one the roll edits (`target_ids`: the channel chosen in the
/// roll may be gone with its project), until `audition_off`, at `velocity` as given: a note's own,
/// as its playback has it, however quiet (a note's velocity is always above 0, which would be a
/// note-off).
fn audition_on(app: &mut App, channel: ChannelId, pitch: u8, velocity: f32) {
    let id = app.piano_roll.next_live_id;
    app.piano_roll.next_live_id = app.piano_roll.next_live_id.wrapping_add(1);
    app.send(EngineCommand::Live { channel, event: TimedEvent::note_on(0, EventSource::Mouse, 0, id, pitch, velocity) });
    app.piano_roll.audition.push((channel, id, pitch));
}

/// Lets go of the notes `audition_on` sounds, each on the channel it was sent to, whichever the
/// roll shows by now.
pub(crate) fn audition_off(app: &mut App) {
    for (channel, id, pitch) in std::mem::take(&mut app.piano_roll.audition) {
        // (`send` also lets the key go in `held_notes`, even when its channel went away meanwhile)
        app.send(EngineCommand::Live { channel, event: TimedEvent::note_off(0, EventSource::Mouse, 0, id, pitch) });
    }
}

/// The roll's part of the frame's sweep once no button is down: notes still sounding from the
/// mouse stop. Its gesture is not ended here: a gesture the roll did not see ends in
/// `follow_unseen_gesture` alone, by its own button, whatever other button is held (review
/// 6452635929).
pub(crate) fn finish_abandoned(app: &mut App) {
    if app.piano_roll.gesture.is_none() && !app.piano_roll.audition.is_empty() {
        audition_off(app);
    }
}

/// A gesture whose release the roll did not see (it was hidden mid-drag: F6, F8, F9 or a tab
/// switched the editor view with the button still down) ends as its release would have: a
/// drawn, moved or resized note is one undo step, a click on a note changes nothing, a box
/// selection is dropped (there is no pointer over the roll to judge it), and the auditioned notes
/// stop. The quantize preview is not a gesture: its dialog ends it.
fn end_unseen_gesture(app: &mut App) {
    match app.piano_roll.gesture.take() {
        Some(Gesture::Box { .. }) => {}
        Some(Gesture::Move { moved: false, .. }) => {
            if app.history.owns_gesture(OWNER) {
                let _ = app.history.cancel_gesture(OWNER, &mut app.project);
            }
        }
        Some(g) => commit_gesture(app, &g),
        None => {}
    }
    if !app.piano_roll.audition.is_empty() {
        audition_off(app);
    }
}

/// The quantize dialog previews its result through the history gesture (no pointer involved).
pub(crate) fn quantize_previewing(app: &App) -> bool {
    app.piano_roll.quantize.as_ref().is_some_and(|q| q.previewing)
}

/// Take the quantize preview back for an edit that must not wait for it (a finished recording):
/// the dialog, still open with Preview on, previews the notes as they are then on its next frame.
pub(crate) fn suspend_quantize_preview(app: &mut App) {
    if app.history.owns_gesture(QUANTIZE) {
        let _ = app.history.cancel_gesture(QUANTIZE, &mut app.project);
    }
}

/// The quantize dialog belongs to the project it was opened in: a project switch (Open, New,
/// Recover) closes it with the notes it captured, so nothing of it acts on the next project.
/// (Its preview, if one were on, went with the history it was held in.)
pub(crate) fn close_quantize(app: &mut App) {
    app.piano_roll.quantize = None;
    app.piano_roll.clipboard_preview.clear();
}

/// Cancel the active gesture (Escape): restores the pre-gesture notes.
pub(crate) fn cancel_gesture(app: &mut App) {
    if app.piano_roll.gesture.take().is_some() {
        if app.history.owns_gesture(OWNER) {
            let _ = app.history.cancel_gesture(OWNER, &mut app.project);
            app.recompile();
        }
        audition_off(app);
    }
    if let Some(q) = app.piano_roll.quantize.as_mut()
        && q.previewing
    {
        q.previewing = false;
        q.preview = false;
        if app.history.owns_gesture(QUANTIZE) {
            let _ = app.history.cancel_gesture(QUANTIZE, &mut app.project);
            app.recompile();
        }
    }
}

/// A pattern's length, step count and step size (`Command::SetPatternLength`'s fields).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PatternSize {
    length: Tick,
    steps: u16,
    step_ticks: Tick,
}

fn pattern_size(project: &rawdawg_project::Project, pid: PatternId) -> Option<PatternSize> {
    project.pattern(pid).map(|p| PatternSize { length: p.length_ticks, steps: p.steps, step_ticks: p.step_ticks })
}

/// The size a pattern that was `start` at a gesture's beginning has while its notes end at
/// `end`: `start` itself while they end inside it, else grown to the bar they end in (steps kept
/// at their size, as `grown_length`); `None` past `MAX_GROWN_BARS`.
fn size_for(project: &rawdawg_project::Project, start: PatternSize, end: i64) -> Option<PatternSize> {
    if end <= start.length.0 {
        return Some(start);
    }
    let bar = bar_ticks(project);
    let bars = (end + bar - 1) / bar;
    if bars > MAX_GROWN_BARS {
        return None;
    }
    let length = Tick(bars * bar);
    Some(PatternSize { length, steps: (length.0 / start.step_ticks.0.max(1)).clamp(1, 1024) as u16, step_ticks: start.step_ticks })
}

/// One step of a note gesture: `notes` replace theirs, and with `start` (a move or a resize)
/// the pattern takes the size `size_for` gives, growing before the notes move past its end and
/// shrinking after they came back (a length that notes cross is refused), all in the gesture.
fn preview_update(app: &mut App, pid: PatternId, cid: ChannelId, notes: Vec<Note>, start: Option<PatternSize>) {
    // (refused while another edit's gesture is open: the previews below are then refused too)
    if !app.history.owns_gesture(OWNER) {
        let _ = app.history.begin_gesture(OWNER);
    }
    let end = notes.iter().map(|n| n.end_tick().0).max().unwrap_or(0);
    let current = pattern_size(&app.project, pid);
    let resize = start.and_then(|s| size_for(&app.project, s, end)).filter(|t| Some(*t) != current);
    let grows = resize.zip(current).is_some_and(|(t, c)| t.length > c.length);
    let set = resize.map(|t| Command::SetPatternLength { id: pid, length_ticks: t.length, steps: t.steps, step_ticks: t.step_ticks });
    let mut steps = vec![Command::UpdateNotes { pattern_id: pid, channel_id: cid, notes }];
    if let Some(set) = set {
        if grows { steps.insert(0, set) } else { steps.push(set) }
    }
    for cmd in steps {
        if let Err(e) = app.history.preview(OWNER, &mut app.project, cmd) {
            app.status_line = format!("Edit rejected: {e}");
        }
    }
}

/// `orig` moved by `dt` ticks and `dp` semitones as one block: the offsets are limited for the
/// whole group (its earliest start not before 0 nor its latest end past `max_end`, its pitches
/// inside 0–127), so the distances between its notes never change. With `scale`, each moved
/// pitch then lands on the scale.
fn move_group(orig: &[Note], dt: i64, dp: i32, max_end: i64, scale: Option<(u8, ScaleMode)>) -> Vec<Note> {
    let first = orig.iter().map(|n| n.tick.0).min().unwrap_or(0);
    let last = orig.iter().map(|n| n.end_tick().0).max().unwrap_or(0);
    let lo = orig.iter().map(|n| i32::from(n.pitch)).min().unwrap_or(0);
    let hi = orig.iter().map(|n| i32::from(n.pitch)).max().unwrap_or(127);
    let dt = dt.min(max_end - last).max(-first);
    let dp = dp.clamp(-lo, 127 - hi);
    orig.iter()
        .map(|n| {
            let mut pitch = i32::from(n.pitch) + dp;
            if let Some((root, mode)) = scale
                && dp != 0
            {
                pitch = snap_to_scale(pitch, root, mode);
            }
            Note { tick: Tick(n.tick.0 + dt), pitch: pitch.clamp(0, 127) as u8, ..*n }
        })
        .collect()
}

/// Patterns grow by themselves up to this many bars.
pub(crate) const MAX_GROWN_BARS: i64 = 128;

/// The command that makes pattern `pid` long enough for a note ending at `end` (whole bars,
/// steps kept at their size), or `None` when it already is (or would pass the limit).
pub(crate) fn grown_length(project: &rawdawg_project::Project, pid: PatternId, end: i64) -> Option<Command> {
    let pat = project.pattern(pid)?;
    if end <= pat.length_ticks.0 {
        return None;
    }
    let bar = project.meter_map().ok().map(|m| m.bar_start_tick(1).0).filter(|t| *t > 0).unwrap_or(PPQ * 4);
    let bars = (end + bar - 1) / bar;
    if bars > MAX_GROWN_BARS {
        return None;
    }
    let length = Tick(bars * bar);
    let steps = (length.0 / pat.step_ticks.0.max(1)).clamp(1, 1024) as u16;
    Some(Command::SetPatternLength { id: pid, length_ticks: length, steps, step_ticks: pat.step_ticks })
}

/// Ends the roll's drag `gesture` (already taken from the roll) as one undo step. What it changed
/// of the note last touched, its length or its velocity, the next note drawn copies; a drag of
/// other notes, one that changed nothing or one the history refused leaves that as it was, also
/// where the note itself is no longer so (after an Undo; review 6466122136). A note it drew is the
/// one last touched from here on, not before: a cancelled drawing touches none (review 6466416294).
fn commit_gesture(app: &mut App, gesture: &Gesture) {
    if !app.history.owns_gesture(OWNER) {
        return;
    }
    let committed = app.history.commit_gesture(OWNER).is_ok();
    app.recompile();
    let (Gesture::Move { orig, .. } | Gesture::Resize { orig, .. } | Gesture::Velocity { orig, .. }) = gesture else { return };
    let st = &mut app.piano_roll;
    if committed && let Gesture::Resize { drawn: Some(root), .. } = gesture {
        // (drawn with the template's length and velocity: only a drag of its length is left to copy)
        st.template.source = Some(*root);
    }
    if committed
        && let Some(before) = orig.iter().find(|n| Some(n.id) == st.template.source)
        && let Some((pid, cid)) = st.gesture_target
        && let Some(lane) = app.project.pattern(pid).and_then(|p| p.lanes.iter().find(|l| l.channel_id == cid))
        && let Some(after) = lane.notes.iter().find(|n| n.id == before.id)
    {
        if after.duration_ticks != before.duration_ticks {
            st.template.length = after.duration_ticks.0;
        }
        if after.velocity != before.velocity {
            st.template.velocity = after.velocity;
        }
    }
}

fn quantize_notes(notes: &[Note], grid: i64, strength: f32) -> Vec<Note> {
    notes
        .iter()
        .map(|n| {
            let target = snap_round(n.tick.0, Some(grid));
            let moved = n.tick.0 + ((target - n.tick.0) as f32 * strength).round() as i64;
            Note { tick: Tick(moved.max(0)), ..*n }
        })
        .collect()
}

/// One editing command the roll takes from the keyboard. Ctrl+C, Ctrl+X and Ctrl+V reach the
/// app as `Event::Copy`, `Event::Cut` and `Event::Paste`, never as keys: `egui-winit` turns them
/// into those (also the Copy/Cut/Paste keys and, on Windows, Ctrl+Insert, Shift+Delete and
/// Shift+Insert). ADR 0022.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyAction {
    Copy,
    Cut,
    Paste,
    Delete,
    Duplicate,
    SelectAll,
    /// By `steps` grid steps and `semitones`.
    Nudge {
        steps: i64,
        semitones: i32,
    },
    Escape,
    Undo,
    Redo,
    Save,
}

/// The main window's shortcuts the roll takes in order with its edits, as the main window
/// matches them: Save (Ctrl+S), Undo (Ctrl+Z), Redo (Ctrl+Shift+Z, Ctrl+Y). For Undo and Redo a
/// Ctrl+Alt chord is AltGr typing on Windows, not a shortcut.
fn history_key(e: &egui::Event) -> Option<KeyAction> {
    let egui::Event::Key { key, pressed: true, modifiers, .. } = e else { return None };
    if !modifiers.matches_logically(egui::Modifiers::CTRL) {
        return None;
    }
    if *key == egui::Key::S {
        return Some(KeyAction::Save);
    }
    if modifiers.alt {
        return None;
    }
    match key {
        egui::Key::Z if modifiers.shift => Some(KeyAction::Redo),
        egui::Key::Z => Some(KeyAction::Undo),
        egui::Key::Y => Some(KeyAction::Redo),
        _ => None,
    }
}

/// Whether the roll takes this frame's editing keys, Undo and Redo included (so a Paste then a
/// Ctrl+Z in one frame undoes the paste, reviews 6446538227 and 6446893811): it is the editor the
/// frame shows (after its F-keys), and the pointer is over it (where it was last drawn) or it is
/// the key target. One decision, made before either reader takes a key.
pub(crate) fn takes_keys(app: &App, ctx: &egui::Context) -> bool {
    // as egui judges a hover: inside the roll's visible part, and its layer the top one there
    // (a window in front of the roll, such as the user guide, keeps the keys from it; review
    // 6447185166)
    let over = app.piano_roll.surface_layer.is_some_and(|layer| ctx.rect_contains_pointer(layer, app.piano_roll.surface));
    app.editor_view == super::EditorView::PianoRoll && (over || app.key_target == super::KeyTarget::PianoRoll)
}

/// The end of a frame whose Save, Undo and Redo keys were left to the roll: the ones it did not
/// take (it was not drawn) run here, so none is lost.
pub(crate) fn run_left_history_keys(app: &mut App, ctx: &egui::Context) {
    if !std::mem::take(&mut app.piano_roll.takes_keys) || !app.main_window_takes_keys(ctx) || ctx.memory(|m| m.focused().is_some()) {
        return;
    }
    let mut left = Vec::new();
    ctx.input_mut(|i| {
        i.events.retain(|e| match history_key(e) {
            Some(a) => {
                left.push(a);
                false
            }
            None => true,
        })
    });
    for a in left {
        // (a Save that opens Save As holds the main window: the rest wait for it)
        if !app.main_window_takes_keys(ctx) {
            break;
        }
        match a {
            KeyAction::Undo => app.undo(),
            KeyAction::Redo => app.redo(),
            _ => {
                app.save_project_checked();
            }
        }
    }
}

/// Takes the roll's commands out of the frame's input, in the order they came: each acts on
/// the lane and the selection the ones before it left (a Paste then a Cut cuts what was pasted).
/// A paste's text (or image) is not read: the roll pastes the notes it copied last. Keys match
/// as `consume_key` matches them (extra Shift and Alt ignored), repeats included.
/// While a menu or list is open (`popup_open`), its dismissal and navigation keys (Escape, the
/// arrows) are left to it.
fn take_key_actions(i: &mut egui::InputState, popup_open: bool) -> Vec<KeyAction> {
    let mut actions = Vec::new();
    i.events.retain(|e| {
        let action = key_action(e, popup_open);
        actions.extend(action);
        action.is_none()
    });
    actions
}

/// The roll's command an input event is, if it is one.
fn key_action(e: &egui::Event, popup_open: bool) -> Option<KeyAction> {
    use egui::{Key, Modifiers};
    match e {
        egui::Event::Copy => Some(KeyAction::Copy),
        egui::Event::Cut => Some(KeyAction::Cut),
        egui::Event::Paste(_) | egui::Event::PasteImage(_) => Some(KeyAction::Paste),
        egui::Event::Key { .. } if history_key(e).is_some() => history_key(e),
        egui::Event::Key { key, pressed: true, modifiers, .. } => {
            let plain = modifiers.matches_logically(Modifiers::NONE);
            let navigation = matches!(key, Key::Escape | Key::ArrowLeft | Key::ArrowRight | Key::ArrowUp | Key::ArrowDown);
            let ctrl = modifiers.matches_logically(Modifiers::CTRL);
            let octave = if modifiers.shift { 12 } else { 1 };
            match key {
                _ if navigation && popup_open => None,
                Key::Delete | Key::Backspace if plain => Some(KeyAction::Delete),
                Key::D if ctrl => Some(KeyAction::Duplicate),
                Key::A if ctrl => Some(KeyAction::SelectAll),
                Key::ArrowLeft if plain => Some(KeyAction::Nudge { steps: -1, semitones: 0 }),
                Key::ArrowRight if plain => Some(KeyAction::Nudge { steps: 1, semitones: 0 }),
                Key::ArrowUp if plain => Some(KeyAction::Nudge { steps: 0, semitones: octave }),
                Key::ArrowDown if plain => Some(KeyAction::Nudge { steps: 0, semitones: -octave }),
                Key::Escape if plain => Some(KeyAction::Escape),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The Ctrl+S presses of this frame that come before any of the roll's edits (Copy and Select
/// all may come before them: they change nothing a save writes), taken out of the input to run
/// where the main window reads Ctrl+S, before the frame draws anything: a Ctrl+S in the frame
/// File › Open… is clicked still saves, then Open opens (ADR 0013). A Ctrl+S after one of the
/// roll's edits stays in order with them. Returns how many were taken, and the Copy and Select
/// all before the first of them, which stay in the input: they run with the roll, after the
/// frame's pointer edits, as without the Save (review 6448277943); only if that Save does open
/// Save As, whose input fence then keeps the rest of the frame from the roll, does the main
/// window run them at once (`run_leading_action`; review 6448002854). Whether it opens is read
/// after the Save, never predicted (review 6448706220).
pub(crate) fn take_leading_saves(i: &mut egui::InputState, popup_open: bool) -> (usize, Vec<KeyAction>) {
    let mut saves = Vec::new();
    let mut before = Vec::new();
    for (at, e) in i.events.iter().enumerate() {
        match key_action(e, popup_open) {
            None => {}
            Some(KeyAction::Save) => saves.push(at),
            Some(a @ (KeyAction::Copy | KeyAction::SelectAll)) => {
                if saves.is_empty() {
                    before.push(a);
                }
            }
            Some(_) => break,
        }
    }
    if saves.is_empty() {
        before.clear();
    }
    for at in saves.iter().rev() {
        i.events.remove(*at);
    }
    (saves.len(), before)
}

/// Runs a Copy or Select all `take_leading_saves` found before a Save that opened Save As, on
/// the lane the roll shows (and takes it out of the input, which the window's fence would drop).
pub(crate) fn run_leading_action(app: &mut App, ctx: &egui::Context, action: KeyAction) {
    let popup_open = egui::Popup::is_any_open(ctx);
    ctx.input_mut(|i| {
        if let Some(at) = i.events.iter().position(|e| key_action(e, popup_open) == Some(action)) {
            i.events.remove(at);
        }
    });
    match action {
        KeyAction::Copy | KeyAction::SelectAll => {
            let Some((pid, cid, _, _)) = target(app) else { return };
            let lane = lane_notes(app, pid, cid);
            if action == KeyAction::Copy {
                let selected: Vec<Note> = lane.iter().filter(|n| app.piano_roll.selection.contains(&n.id)).copied().collect();
                copy_selection(app, ctx, &selected);
            } else {
                app.piano_roll.selection = lane.iter().map(|n| n.id).collect();
            }
        }
        _ => {}
    }
}

/// Where the roll draws the playhead in a pattern `length` ticks long, and where Ctrl+V pastes
/// when that is in view: in Pattern mode the position inside the looping pattern, in Song mode
/// the song position itself (review 6446538227: one conversion for both).
fn roll_playhead(app: &App, length: i64) -> Option<i64> {
    let tick = app.playhead_tick()?;
    Some(if length > 0 && app.transport_mode == rawdawg_audio_engine::TransportMode::Pattern { tick.rem_euclid(length) } else { tick })
}

/// The snap grid (`None`: off), the bar and the beat in ticks, from the project's meter as it is
/// now (an Undo may have changed it; review 6448002854).
fn snap_grid(app: &App) -> (Option<i64>, i64, i64) {
    let bar = bar_ticks(&app.project);
    (app.piano_roll.snap.ticks(bar, PPQ), bar, PPQ)
}

/// The lane's notes as they are now.
fn lane_notes(app: &App, pid: PatternId, cid: ChannelId) -> Vec<Note> {
    app.project.pattern(pid).and_then(|p| p.lanes.iter().find(|l| l.channel_id == cid)).map(|l| l.notes.clone()).unwrap_or_default()
}

/// How far a move may take notes in a pattern `length` ticks long: up to the longest pattern
/// drawing grows to, or the pattern's own end when it is longer (an imported MIDI file's).
fn move_limit(length: i64, bar: i64) -> i64 {
    length.max(MAX_GROWN_BARS * bar)
}

fn count_notes(n: usize) -> String {
    if n == 1 { "1 note".to_owned() } else { format!("{n} notes") }
}

/// What copy and cut put on the system clipboard: a description, not the notes. Some text must
/// be there for the next Ctrl+V to arrive as a paste at all (`egui-winit` sends no event for an
/// empty clipboard).
pub(crate) fn clipboard_text(n: usize) -> String {
    format!("{} from rawDAWg", count_notes(n))
}

/// The roll's clipboard: `selected`, their starts relative to the earliest of them.
fn fill_clipboard(app: &mut App, ctx: &egui::Context, selected: &[Note]) {
    let first = selected.iter().map(|n| n.tick.0).min().unwrap_or(0);
    app.piano_roll.clipboard = selected.iter().map(|n| Note { tick: Tick(n.tick.0 - first), ..*n }).collect();
    ctx.copy_text(clipboard_text(selected.len()));
}

/// Copy (Ctrl+C): the selected notes into the clipboard; the project is not touched. With
/// nothing selected the clipboard keeps what it had.
fn copy_selection(app: &mut App, ctx: &egui::Context, selected: &[Note]) {
    if selected.is_empty() {
        app.status_line = "Nothing to copy: select notes first".into();
        return;
    }
    fill_clipboard(app, ctx, selected);
    app.status_line = format!("{} copied", count_notes(selected.len()));
}

/// Cut (Ctrl+X): removes the selected notes in one undo step and puts them in the clipboard. A
/// refused removal (another edit holds the history) changes nothing, the clipboard included.
fn cut_selection(app: &mut App, ctx: &egui::Context, pid: PatternId, cid: ChannelId, selected: &[Note]) {
    if selected.is_empty() {
        app.status_line = "Nothing to cut: select notes first".into();
        return;
    }
    if app.try_apply(Command::RemoveNotes { pattern_id: pid, channel_id: cid, note_ids: selected.iter().map(|n| n.id).collect() }) {
        fill_clipboard(app, ctx, selected);
        app.piano_roll.selection.clear();
        app.status_line = format!("{} cut", count_notes(selected.len()));
    }
}

/// Delete: removes the selected notes in one undo step.
fn delete_selection(app: &mut App, pid: PatternId, cid: ChannelId, selected: &[Note]) {
    if !selected.is_empty() && app.try_apply(Command::RemoveNotes { pattern_id: pid, channel_id: cid, note_ids: selected.iter().map(|n| n.id).collect() }) {
        app.piano_roll.selection.clear();
    }
}

/// Paste (Ctrl+V): the clipboard's notes under new ids, the earliest at `at`, the others at
/// their distances from it, every one at its own length, pitch and velocity. The group goes in
/// whole or not at all: past the pattern's end the pattern grows to the bar it ends in, in the
/// same undo step, as drawing there does; past `MAX_GROWN_BARS` nothing is pasted. The pasted
/// notes become the selection (and the roll the key target), scrolled into view if none shows.
fn paste_at(app: &mut App, pid: PatternId, cid: ChannelId, at: i64, length: i64) {
    if app.piano_roll.clipboard.is_empty() {
        app.status_line = "Nothing to paste: copy notes in the piano roll first".into();
        return;
    }
    let pasted: Vec<Note> = app.piano_roll.clipboard.iter().map(|n| Note { id: NoteId::new(), tick: Tick(at + n.tick.0), ..*n }).collect();
    // a lane the project could not save is refused before anything changes (`AddNotes` does not
    // count the notes; saving does)
    let limit = rawdawg_project::validate::Limits::default().max_notes_per_lane;
    let count = lane_notes(app, pid, cid).len();
    if count + pasted.len() > limit {
        app.status_line = format!("Not pasted: a lane holds at most {limit} notes ({count} here)");
        return;
    }
    let end = pasted.iter().map(|n| n.end_tick().0).max().unwrap_or(at);
    let grow = if end > length {
        match grown_length(&app.project, pid, end) {
            Some(g) => Some(g),
            None => {
                app.status_line = format!("Not pasted: the notes would reach past {MAX_GROWN_BARS} bars; paste them earlier or shorten them");
                return;
            }
        }
    } else {
        None
    };
    let grew_to = match &grow {
        Some(Command::SetPatternLength { length_ticks, .. }) => Some(length_ticks.0),
        _ => None,
    };
    let ids: HashSet<NoteId> = pasted.iter().map(|n| n.id).collect();
    let n = pasted.len();
    let shown = pasted.clone();
    let add = Command::AddNotes { pattern_id: pid, channel_id: cid, notes: pasted };
    let cmd = match grow {
        Some(g) => Command::Batch { commands: vec![g, add] },
        None => add,
    };
    if app.try_apply(cmd) {
        let bar = bar_ticks(&app.project);
        let st = &mut app.piano_roll;
        st.selection = ids;
        st.reveal_notes(&shown);
        app.key_target = super::KeyTarget::PianoRoll;
        let grew = grew_to.map(|t| format!("; the pattern grew to {} bars", t / bar)).unwrap_or_default();
        app.status_line = format!("Pasted {} at {}{grew}. Drag them where you want", count_notes(n), fmt_pos(at, bar, PPQ));
    }
}

/// The length of a bar at the song's start (as `grown_length` measures patterns).
fn bar_ticks(project: &rawdawg_project::Project) -> i64 {
    project.meter_map().ok().map(|m| m.bar_start_tick(1).0).filter(|t| *t > 0).unwrap_or(PPQ * 4)
}

pub(crate) fn show(app: &mut App, ui: &mut egui::Ui) {
    reconcile_selection(app);
    let Some((pid, cid, notes, _)) = target(app) else {
        ui.label("Add a channel and a pattern first.");
        return;
    };
    let (grid, bar_ticks, beat_ticks) = snap_grid(app);

    // header
    let mut cmds: Vec<Command> = Vec::new();
    ui.horizontal_wrapped(|ui| {
        ui.heading("Piano roll");
        super::sequencer::pattern_selector(app, ui, &mut cmds);
        ui.separator();
        let chan_name = app.project.channel(cid).map(|c| c.name.clone()).unwrap_or_default();
        egui::ComboBox::from_id_salt("pr-channel").selected_text(chan_name).show_ui(ui, |ui| {
            for c in app.project.channels.clone() {
                if ui.selectable_label(c.id == cid, &c.name).clicked() {
                    app.piano_roll.channel = Some(c.id);
                    app.selected_channel = Some(c.id);
                    app.piano_roll.selection.clear();
                }
            }
        });
        ui.separator();
        ui.label("Snap");
        egui::ComboBox::from_id_salt("pr-snap").selected_text(app.piano_roll.snap.label()).show_ui(ui, |ui| {
            for s in Snap::ALL {
                ui.selectable_value(&mut app.piano_roll.snap, s, s.label());
            }
        });
        ui.selectable_value(&mut app.piano_roll.tool, Tool::Draw, "Draw")
            .on_hover_text("Click: add note · drag: move · right edge: resize · right-click: delete · right-drag: erase");
        ui.selectable_value(&mut app.piano_roll.tool, Tool::Select, "Select")
            .on_hover_text("Drag a box on empty grid to select (Shift adds); drag a note to move the selection. Ctrl+drag boxes in Draw mode too");
        ui.separator();
        ui.label("Chord");
        egui::ComboBox::from_id_salt("pr-chord").selected_text(app.piano_roll.chord.label()).show_ui(ui, |ui| {
            for c in Chord::ALL {
                ui.selectable_value(&mut app.piano_roll.chord, c, c.label());
            }
        });
        ui.separator();
        ui.checkbox(&mut app.piano_roll.scale_highlight, "Scale").on_hover_text("Highlight the rows of a scale");
        ui.checkbox(&mut app.piano_roll.scale_snap, "Scale snap").on_hover_text("New and moved notes land on scale degrees");
        if app.piano_roll.scale_highlight || app.piano_roll.scale_snap {
            egui::ComboBox::from_id_salt("pr-root").selected_text(NOTE_NAMES[app.piano_roll.scale_root as usize % 12]).width(48.0).show_ui(ui, |ui| {
                for (i, n) in NOTE_NAMES.iter().enumerate() {
                    ui.selectable_value(&mut app.piano_roll.scale_root, i as u8, *n);
                }
            });
            egui::ComboBox::from_id_salt("pr-mode").selected_text(app.piano_roll.scale_mode.label()).show_ui(ui, |ui| {
                for m in ScaleMode::ALL {
                    ui.selectable_value(&mut app.piano_roll.scale_mode, m, m.label());
                }
            });
        }
        ui.separator();
        if ui.button("Quantize…").on_hover_text("Move the selected notes (or all) toward the snap grid with a strength").clicked() && app.piano_roll.quantize.is_none() {
            app.piano_roll.quantize = Some(QuantizeDialog { strength: 1.0, preview: false, previewing: false, previewed: None, preview_target: None, shown: None });
        }
        let sel = app.piano_roll.selection.len();
        // (as wide as its row has room for, whatever it says: a header that wrapped for a longer
        // text would move the grid under a press that selects or draws a note, and drag the note)
        let count = if sel == 0 { format!("{} notes", notes.len()) } else { format!("{sel} of {} selected", notes.len()) };
        let room = ui.available_size_before_wrap().x;
        let width = if room < COUNT_MIN_W { COUNT_W } else { room.min(COUNT_W) };
        ui.allocate_ui_with_layout(vec2(width, ui.spacing().interact_size.y), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.set_min_width(width);
            ui.add(egui::Label::new(egui::RichText::new(count).color(theme::TEXT_SECONDARY)).truncate());
        });
        let ctrl_count = app.project.pattern(pid).and_then(|p| p.lanes.iter().find(|l| l.channel_id == cid)).map(|l| l.controllers.len()).unwrap_or(0);
        if ctrl_count > 0
            && ui.small_button(format!("Clear {ctrl_count} controller events")).on_hover_text("Remove recorded pitch bend / CC / pressure from this lane (undoable)").clicked()
        {
            let ids: Vec<_> =
                app.project.pattern(pid).and_then(|p| p.lanes.iter().find(|l| l.channel_id == cid)).map(|l| l.controllers.iter().map(|c| c.id).collect()).unwrap_or_default();
            cmds.push(Command::RemoveControllerEvents { pattern_id: pid, channel_id: cid, ids });
        }
    });
    for c in cmds {
        app.apply(c);
    }
    // the pattern may have changed through the selector
    let Some((pid2, cid2, notes, length)) = target(app).filter(|t| t.0 == pid && t.1 == cid).or_else(|| target(app)) else { return };
    let (pid, cid) = (pid2, cid2);
    // the pattern's size before any gesture this frame starts
    let size = pattern_size(&app.project, pid);
    if app.piano_roll.gesture_target.is_some_and(|t| t != (pid, cid)) {
        cancel_gesture(app);
    }

    // layout
    let avail = ui.available_size();
    let total_h = avail.y.max(220.0);
    let (full, _) = ui.allocate_exact_size(vec2(avail.x.max(300.0), total_h), Sense::hover());
    app.piano_roll.surface = full.intersect(ui.clip_rect());
    app.piano_roll.surface_layer = Some(ui.layer_id());
    let resp = ui.interact(full, egui::Id::unique("piano-roll-surface"), Sense::click_and_drag());
    let painter = ui.painter_at(full);
    painter.rect_filled(full, 3.0, theme::BACKGROUND);
    let controllers: Vec<rawdawg_project::ControllerEvent> =
        app.project.pattern(pid).and_then(|p| p.lanes.iter().find(|l| l.channel_id == cid)).map(|l| l.controllers.clone()).unwrap_or_default();
    let expr_h = if controllers.is_empty() { 0.0 } else { EXPR_H };
    let grid_rect = Rect::from_min_max(pos2(full.min.x + KEYS_W, full.min.y + RULER_H), pos2(full.max.x, full.max.y - VEL_H - expr_h));
    app.piano_roll.grid_rect = grid_rect;
    app.piano_roll.grid_visible = grid_rect.intersect(ui.clip_rect());
    let keys_rect = Rect::from_min_max(pos2(full.min.x, grid_rect.min.y), pos2(grid_rect.min.x, grid_rect.max.y));
    let ruler_rect = Rect::from_min_max(pos2(grid_rect.min.x, full.min.y), pos2(full.max.x, grid_rect.min.y));
    let vel_rect = Rect::from_min_max(pos2(grid_rect.min.x, grid_rect.max.y), pos2(full.max.x, full.max.y - expr_h));
    let expr_rect = Rect::from_min_max(pos2(grid_rect.min.x, vel_rect.max.y), pos2(full.max.x, full.max.y));

    // wheel: vertical scroll, Shift horizontal, Ctrl zoom (around pointer)
    let hovered = ui.rect_contains_pointer(full);
    if hovered {
        let (scroll, zoom, mods, ptr) = ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta(), i.modifiers, i.pointer.hover_pos()));
        let st = &mut app.piano_roll;
        if zoom != 1.0 {
            if let Some(p) = ptr {
                let tick_at = st.scroll_tick + (p.x - grid_rect.min.x) / st.px_per_tick;
                st.px_per_tick = (st.px_per_tick * zoom).clamp(8.0 / PPQ as f32, 2000.0 / PPQ as f32);
                st.scroll_tick = (tick_at - (p.x - grid_rect.min.x) / st.px_per_tick).max(0.0);
                if mods.shift {
                    let pitch_at = st.view_top - (p.y - grid_rect.min.y) / st.row_h;
                    st.row_h = (st.row_h * zoom).clamp(MIN_ROW_H, MAX_ROW_H);
                    st.view_top = pitch_at + (p.y - grid_rect.min.y) / st.row_h;
                }
            }
        } else if scroll != egui::Vec2::ZERO && !mods.command {
            if mods.shift || scroll.x != 0.0 {
                let dx = if mods.shift { scroll.y + scroll.x } else { scroll.x };
                st.scroll_tick = (st.scroll_tick - dx / st.px_per_tick).max(0.0);
            } else {
                st.view_top += scroll.y / st.row_h;
            }
        }
        st.clamp_view_top();
    }
    let (view_top, scroll_tick, ppt, row_h) = {
        let st = &app.piano_roll;
        (st.view_top, st.scroll_tick, st.px_per_tick, st.row_h)
    };
    let geo = Geometry { grid: grid_rect, visible: app.piano_roll.grid_visible, scroll_tick, ppt, view_top, row_h };
    let x_of = |tick: i64| geo.x_of(tick);
    let y_of = |pitch_edge: f32| geo.y_of(pitch_edge);
    let tick_at = |x: f32| (scroll_tick + (x - grid_rect.min.x) / ppt).floor() as i64;
    let pitch_at = |y: f32| (view_top - (y - grid_rect.min.y) / row_h).floor() as i32;
    let note_rect = |n: &Note| geo.note_rect(n);

    // rows + scale highlight
    let bottom_pitch = (view_top - grid_rect.height() / row_h).floor().max(0.0) as i32;
    let top_pitch = view_top.ceil().min(127.0) as i32;
    for p in bottom_pitch..=top_pitch {
        let r = Rect::from_min_max(pos2(grid_rect.min.x, y_of(p as f32 + 1.0)), pos2(grid_rect.max.x, y_of(p as f32))).intersect(grid_rect);
        let black = matches!(p % 12, 1 | 3 | 6 | 8 | 10);
        let mut fill = if black { theme::BACKGROUND } else { theme::PANEL.linear_multiply(0.8) };
        if app.piano_roll.scale_highlight && in_scale(p as u8, app.piano_roll.scale_root, app.piano_roll.scale_mode) {
            fill = theme::ACCENT.linear_multiply(if p % 12 == app.piano_roll.scale_root as i32 % 12 { 0.22 } else { 0.1 });
        }
        painter.rect_filled(r, 0.0, fill);
        // a key being played lights its row and its key
        let held = app.held_notes.contains(p as u8);
        if held {
            painter.rect_filled(r, 0.0, theme::KEY_HELD.linear_multiply(0.2));
        }
        if p % 12 == 0 {
            painter.line_segment([pos2(grid_rect.min.x, r.max.y), pos2(grid_rect.max.x, r.max.y)], Stroke::new(1.0, theme::BORDER));
        }
        // keyboard: white keys with black keys drawn shorter on top
        let kr = Rect::from_min_max(pos2(keys_rect.min.x, r.min.y), pos2(keys_rect.max.x - 2.0, r.max.y));
        painter.rect_filled(kr, 0.0, if held && !black { theme::KEY_HELD } else { Color32::from_gray(0xD8) });
        if black {
            painter.rect_filled(Rect::from_min_max(kr.min, pos2(kr.min.x + kr.width() * 0.6, kr.max.y)), 0.0, if held { theme::KEY_HELD } else { Color32::from_gray(0x18) });
        } else if matches!(p % 12, 0 | 5) {
            painter.line_segment([pos2(kr.min.x, kr.max.y), pos2(kr.max.x, kr.max.y)], Stroke::new(1.0, Color32::from_gray(0x80)));
        }
        if p % 12 == 0 && row_h >= 9.0 {
            painter.text(kr.right_center() - vec2(4.0, 0.0), egui::Align2::RIGHT_CENTER, pitch_name(p as u8), egui::FontId::proportional(10.0), Color32::from_gray(0x30));
        }
    }
    // grid lines
    let first_tick = scroll_tick as i64;
    let last_tick = tick_at(grid_rect.max.x) + 1;
    let fine = grid.unwrap_or(PPQ / 4).max(1);
    let fine_px = fine as f32 * ppt;
    let mut t = snap_tick(first_tick, Some(fine));
    while t <= last_tick {
        let x = x_of(t);
        let (w, col) = if t % bar_ticks == 0 {
            (1.5, theme::BORDER.linear_multiply(1.6))
        } else if t % beat_ticks == 0 {
            (1.0, theme::BORDER)
        } else if fine_px >= 6.0 {
            (1.0, theme::BORDER.linear_multiply(0.45))
        } else {
            t += fine;
            continue;
        };
        painter.line_segment([pos2(x, grid_rect.min.y), pos2(x, grid_rect.max.y)], Stroke::new(w, col));
        t += fine;
    }
    // pattern end
    let end_x = x_of(length.0);
    if end_x < grid_rect.max.x {
        painter.rect_filled(Rect::from_min_max(pos2(end_x.max(grid_rect.min.x), grid_rect.min.y), grid_rect.max), 0.0, Color32::from_black_alpha(110));
        painter.line_segment([pos2(end_x, grid_rect.min.y), pos2(end_x, grid_rect.max.y)], Stroke::new(1.5, theme::WARNING));
    }
    // ruler
    painter.rect_filled(ruler_rect, 0.0, theme::PANEL);
    let mut bar = first_tick / bar_ticks;
    while bar * bar_ticks <= last_tick {
        let x = x_of(bar * bar_ticks);
        painter.text(pos2(x + 3.0, ruler_rect.center().y), egui::Align2::LEFT_CENTER, format!("{}", bar + 1), egui::FontId::proportional(11.0), theme::TEXT);
        let beats = (bar_ticks / beat_ticks).max(1);
        for b in 1..beats {
            let bx = x_of(bar * bar_ticks + b * beat_ticks);
            if bx > x + 24.0 {
                painter.text(
                    pos2(bx + 2.0, ruler_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    format!("{}.{}", bar + 1, b + 1),
                    egui::FontId::proportional(9.0),
                    theme::TEXT_SECONDARY,
                );
            }
        }
        bar += 1;
    }
    // notes: the selected ones last, on top (a paste onto the notes it was copied from shows the
    // pasted ones, and a press takes them: `hit`)
    let selection = app.piano_roll.selection.clone();
    for n in notes.iter().filter(|n| !selection.contains(&n.id)).chain(notes.iter().filter(|n| selection.contains(&n.id))) {
        let r = note_rect(n);
        if !r.intersects(grid_rect) {
            continue;
        }
        let r = r.intersect(grid_rect);
        painter.rect_filled(r.shrink(0.5), 2.0, velocity_color(n.velocity));
        if selection.contains(&n.id) {
            painter.rect_stroke(r, 2.0, Stroke::new(1.5, theme::TEXT), egui::StrokeKind::Inside);
        } else {
            painter.rect_stroke(r, 2.0, Stroke::new(1.0, theme::BACKGROUND), egui::StrokeKind::Inside);
        }
        if row_h >= 11.0 && r.width() > 28.0 {
            painter.text(r.left_center() + vec2(3.0, 0.0), egui::Align2::LEFT_CENTER, pitch_name(n.pitch), egui::FontId::proportional(9.0), theme::BACKGROUND);
        }
    }
    // velocity lane
    painter.rect_filled(vel_rect, 0.0, theme::PANEL.linear_multiply(0.7));
    painter.line_segment([vel_rect.left_top(), vel_rect.right_top()], Stroke::new(1.0, theme::BORDER));
    painter.text(vel_rect.left_top() + vec2(4.0, 2.0), egui::Align2::LEFT_TOP, "velocity", egui::FontId::proportional(9.0), theme::TEXT_SECONDARY);
    for n in &notes {
        let x = x_of(n.tick.0);
        if x < vel_rect.min.x || x > vel_rect.max.x {
            continue;
        }
        let h = (vel_rect.height() - 12.0) * n.velocity;
        let col = if selection.contains(&n.id) { theme::TEXT } else { velocity_color(n.velocity) };
        painter.line_segment([pos2(x, vel_rect.max.y), pos2(x, vel_rect.max.y - h)], Stroke::new(2.0, col));
        painter.circle_filled(pos2(x, vel_rect.max.y - h), 2.5, col);
    }
    // expression lane (captured controllers): pitch bend line, CC/pressure points
    if expr_h > 0.0 {
        painter.rect_filled(expr_rect, 0.0, theme::PANEL.linear_multiply(0.55));
        painter.line_segment([expr_rect.left_top(), expr_rect.right_top()], Stroke::new(1.0, theme::BORDER));
        painter.text(
            expr_rect.left_top() + vec2(4.0, 2.0),
            egui::Align2::LEFT_TOP,
            format!("expression · {} events (bend line, CC dots, sustain = CC64)", controllers.len()),
            egui::FontId::proportional(9.0),
            theme::TEXT_SECONDARY,
        );
        let mid = expr_rect.center().y + 4.0;
        let half = (expr_rect.height() - 16.0) * 0.5;
        let mut last_bend: Option<Pos2> = None;
        for c in &controllers {
            let x = x_of(c.tick.0);
            if x < expr_rect.min.x - 2.0 || x > expr_rect.max.x + 2.0 {
                continue;
            }
            match c.kind {
                rawdawg_project::ControllerKind::PitchBend { value } => {
                    let p = pos2(x, mid - value * half);
                    if let Some(l) = last_bend {
                        painter.line_segment([l, p], Stroke::new(1.5, Color32::from_rgb(0xD9, 0x8A, 0xE0)));
                    }
                    last_bend = Some(p);
                }
                rawdawg_project::ControllerKind::Cc { cc, value } => {
                    let col = if cc == 64 { theme::WARNING } else { theme::ACCENT };
                    painter.circle_filled(pos2(x, mid + half - value * 2.0 * half), 2.0, col);
                }
                rawdawg_project::ControllerKind::ChannelPressure { value } => {
                    painter.circle_filled(pos2(x, mid + half - value * 2.0 * half), 2.0, Color32::from_rgb(0x7F, 0xA8, 0xE6));
                }
            }
        }
    }
    // notes of a recording in progress (not yet committed)
    if let Some(take) = app.record.take.as_ref()
        && take.pattern == pid
        && take.channel == cid
    {
        for n in &take.notes {
            let r = note_rect(n).intersect(grid_rect);
            if r.is_positive() {
                painter.rect_stroke(r, 2.0, Stroke::new(1.5, theme::ERROR), egui::StrokeKind::Inside);
            }
        }
        for (tick, pitch) in take.open_notes() {
            let r = Rect::from_min_max(pos2(x_of(tick), y_of(pitch as f32 + 1.0)), pos2(x_of(tick) + 6.0, y_of(pitch as f32))).intersect(grid_rect);
            if r.is_positive() {
                painter.rect_filled(r, 2.0, theme::ERROR);
            }
        }
    }
    // playhead
    if let Some(local) = roll_playhead(app, length.0) {
        let x = x_of(local);
        if x >= grid_rect.min.x && x <= grid_rect.max.x {
            painter.line_segment([pos2(x, ruler_rect.min.y), pos2(x, full.max.y)], Stroke::new(1.5, theme::WARNING));
        }
    }

    // --- interaction ---
    app.piano_roll.drawn_pass = ui.ctx().cumulative_pass_nr();
    let mods = ui.input(|i| i.modifiers);
    // (a press while a menu or list is open only closes it: egui reports no widget under the
    // pointer outside the open popup, so `over` is false and no gesture starts)
    let ptr = PointerState::read(ui);
    let over = resp.contains_pointer();
    let pointer = ptr.pos;
    let effective_grid = if mods.alt { None } else { grid };
    // the topmost note under `p`, as drawn: a selected one before any other
    let hit = |p: Pos2| topmost_at(&notes, &selection, &geo, p).copied();
    app.piano_roll.hover_text.clear();
    if let Some(p) = resp.hover_pos()
        && grid_rect.contains(p)
        && let Some(n) = hit(p)
    {
        app.piano_roll.hover_text = format!("{} · {} · len {} · vel {:.2}", pitch_name(n.pitch), fmt_pos(n.tick.0, bar_ticks, beat_ticks), fmt_len(n.duration_ticks.0), n.velocity);
    }
    let mut cmds: Vec<Command> = Vec::new();

    // keyboard ruler audition
    if ptr.primary_pressed
        && over
        && let Some(p) = pointer
        && keys_rect.contains(p)
    {
        let pitch = pitch_at(p.y).clamp(0, 127) as u8;
        audition_on(app, cid, pitch, 0.8);
    }

    // primary press in the grid (a press starts nothing while a gesture runs: a second button
    // neither replaces nor ends it)
    if ptr.primary_pressed
        && app.piano_roll.gesture.is_none()
        && over
        && let Some(p) = pointer
        && grid_rect.contains(p)
    {
        app.key_target = super::KeyTarget::PianoRoll;
        let st = &mut app.piano_roll;
        // a press on a note selects and moves (or resizes) it in both tools; the tools differ
        // only on empty grid (Draw inserts, Select boxes), and Ctrl boxes from anywhere
        let box_mode = st.tool == Tool::Select || mods.command;
        match hit(p) {
            Some(n) if !mods.command => {
                // (no drag when the press only deselects, or the history refuses the edit)
                let grab = press_drags(app, &notes, &n, p, &geo, mods.shift);
                let st = &mut app.piano_roll;
                select_on_press(&mut st.selection, &n, mods.shift);
                st.template = NoteTemplate::of(&n);
                if let Some(grab) = grab {
                    let orig: Vec<Note> = notes.iter().filter(|x| st.selection.contains(&x.id)).copied().collect();
                    st.gesture_target = Some((pid, cid));
                    st.gesture = Some(match grab {
                        NoteGrab::Resize => Gesture::Resize { orig, drawn: None, anchor_tick: tick_at(p.x), stretched: false, start: size },
                        NoteGrab::Move => Gesture::Move { orig, anchor_tick: tick_at(p.x), anchor_pitch: pitch_at(p.y), moved: false, start: size },
                    });
                }
                let (pitch, vel) = (n.pitch, n.velocity);
                audition_on(app, cid, pitch, vel);
            }
            Some(_) | None if box_mode => {
                app.piano_roll.gesture = Some(Gesture::Box { start: p, additive: mods.shift });
                app.piano_roll.gesture_target = Some((pid, cid));
            }
            _ => {
                // insert note(s)
                let tick = snap_tick(tick_at(p.x), effective_grid).max(0);
                let mut root = pitch_at(p.y).clamp(0, 127);
                if st.scale_snap {
                    root = snap_to_scale(root, st.scale_root, st.scale_mode);
                }
                // past the end (or across it): the pattern grows to the bar the note ends in
                let NoteTemplate { length: len, velocity, .. } = st.template;
                let grow = grown_length(&app.project, pid, tick + len);
                let fits = tick + len <= length.0 || grow.is_some();
                if !fits {
                    app.status_line = format!("Patterns grow to at most {MAX_GROWN_BARS} bars by drawing; set a length in the pattern's … menu");
                }
                if fits {
                    let mut new_notes = Vec::new();
                    for iv in st.chord.intervals() {
                        let pitch = root + iv;
                        if (0..=127).contains(&pitch) {
                            new_notes.push(Note {
                                unlatch_keeps: false,
                                unlatch_spares_steps: false,
                                unlatch: None,
                                order: None,
                                choke: None,
                                id: NoteId::new(),
                                tick: Tick(tick),
                                duration_ticks: Tick(len),
                                pitch: pitch as u8,
                                velocity,
                                channel: 0,
                            });
                        }
                    }
                    let ids: HashSet<NoteId> = new_notes.iter().map(|n| n.id).collect();
                    let pitches: Vec<u8> = new_notes.iter().map(|n| n.pitch).collect();
                    let add = Command::AddNotes { pattern_id: pid, channel_id: cid, notes: new_notes.clone() };
                    let insert = match grow {
                        Some(g) => {
                            if let Command::SetPatternLength { length_ticks, .. } = &g {
                                let bar = app.project.meter_map().ok().map(|m| m.bar_start_tick(1).0).filter(|t| *t > 0).unwrap_or(PPQ * 4);
                                app.status_line = format!("The pattern grew to {} bars", length_ticks.0 / bar);
                            }
                            Command::Batch { commands: vec![g, add] }
                        }
                        None => add,
                    };
                    // the insertion opens the gesture its length drag continues: one drawn note
                    // is one undo step (committed on release)
                    if !app.history.owns_gesture(OWNER) {
                        let _ = app.history.begin_gesture(OWNER);
                    }
                    // (refused while another edit's gesture is open or the history is held: then
                    // nothing is drawn, and no length drag starts on notes that are not there)
                    match app.history.preview(OWNER, &mut app.project, insert) {
                        Err(e) => {
                            app.status_line = format!("Edit rejected: {e}");
                            if app.history.owns_gesture(OWNER) {
                                let _ = app.history.cancel_gesture(OWNER, &mut app.project);
                            }
                        }
                        Ok(()) => {
                            app.piano_roll.selection = ids;
                            // dragging right after insertion resizes the new notes, by how far
                            // the pointer moves from the press
                            app.piano_roll.gesture_target = Some((pid, cid));
                            // (from the size before the insertion: a note drawn past the end and
                            // dragged back inside gives the growth back)
                            app.piano_roll.gesture =
                                Some(Gesture::Resize { drawn: new_notes.first().map(|n| n.id), orig: new_notes, anchor_tick: tick_at(p.x), stretched: false, start: size });
                            for pitch in pitches {
                                audition_on(app, cid, pitch, velocity);
                            }
                        }
                    }
                }
            }
        }
    }
    // secondary press: delete / erase
    if ptr.secondary_pressed
        && app.piano_roll.gesture.is_none()
        && over
        && let Some(p) = pointer
        && grid_rect.contains(p)
    {
        app.key_target = super::KeyTarget::PianoRoll;
        let under = hit(p);
        app.piano_roll.gesture = Some(Gesture::Erase { removed: under.is_some() });
        app.piano_roll.gesture_target = Some((pid, cid));
        if let Some(n) = under {
            app.piano_roll.selection.remove(&n.id);
            cmds.push(Command::RemoveNotes { pattern_id: pid, channel_id: cid, note_ids: vec![n.id] });
        }
    }
    // velocity lane press
    if ptr.primary_pressed
        && app.piano_roll.gesture.is_none()
        && over
        && let Some(p) = pointer
        && vel_rect.contains(p)
    {
        let v = ((vel_rect.max.y - p.y) / (vel_rect.height() - 12.0)).clamp(0.01, 1.0);
        let orig: Vec<Note> =
            if app.piano_roll.selection.is_empty() { notes.clone() } else { notes.iter().filter(|n| app.piano_roll.selection.contains(&n.id)).cloned().collect() };
        app.piano_roll.gesture = Some(Gesture::Velocity { orig, start_tick: tick_at(p.x), start_vel: v });
        app.piano_roll.gesture_target = Some((pid, cid));
    }

    // drag updates (while the gesture's own button is held)
    if let Some(button) = app.piano_roll.gesture.as_ref().map(Gesture::button)
        && ptr.down(button)
        && !ptr.pressed(button)
        && let Some(p) = pointer
    {
        let st = &mut app.piano_roll;
        match st.gesture.as_mut() {
            Some(Gesture::Move { orig, anchor_tick, anchor_pitch, moved, start }) => {
                let dt_raw = tick_at(p.x) - *anchor_tick;
                let dp = pitch_at(p.y) - *anchor_pitch;
                if dt_raw != 0 || dp != 0 {
                    *moved = true;
                }
                if *moved {
                    let first = orig.iter().map(|n| n.tick.0).min().unwrap_or(0);
                    let dt = snap_tick(first + dt_raw, effective_grid) - first;
                    let scale = st.scale_snap.then_some((st.scale_root, st.scale_mode));
                    // past the end the pattern grows (preview_update), up to the longest one
                    let limit = move_limit(start.map_or(length.0, |s| s.length.0), bar_ticks);
                    let updated = move_group(orig, dt, dp, limit, scale);
                    let start = *start;
                    let changed_pitch = updated.first().map(|n| n.pitch) != st.audition.first().map(|a| a.2);
                    if changed_pitch && let Some(n) = updated.first() {
                        let (pitch, vel) = (n.pitch, n.velocity);
                        audition_off(app);
                        audition_on(app, cid, pitch, vel);
                    }
                    preview_update(app, pid, cid, updated, start);
                }
            }
            Some(Gesture::Resize { orig, anchor_tick, stretched, start, .. }) => {
                let dt = tick_at(p.x) - *anchor_tick;
                *stretched |= snap_round(dt, effective_grid) != 0;
                if *stretched {
                    let start = *start;
                    let limit = move_limit(start.map_or(length.0, |s| s.length.0), bar_ticks);
                    let updated: Vec<Note> = orig.iter().map(|n| stretched_note(n, dt, effective_grid, limit)).collect();
                    preview_update(app, pid, cid, updated, start);
                }
            }
            Some(Gesture::Box { start, .. }) => {
                let r = Rect::from_two_pos(*start, p);
                painter.rect(r, 0.0, theme::ACCENT.linear_multiply(0.15), Stroke::new(1.0, theme::ACCENT), egui::StrokeKind::Inside);
            }
            Some(Gesture::Erase { removed }) => {
                if grid_rect.contains(p)
                    && let Some(n) = hit(p)
                {
                    *removed = true;
                    st.selection.remove(&n.id);
                    cmds.push(Command::RemoveNotes { pattern_id: pid, channel_id: cid, note_ids: vec![n.id] });
                }
            }
            Some(Gesture::Velocity { orig, start_tick, start_vel }) => {
                let v = ((vel_rect.max.y - p.y) / (vel_rect.height() - 12.0)).clamp(0.01, 1.0);
                let t1 = tick_at(p.x);
                let (t0, v0) = (*start_tick, *start_vel);
                let updated: Vec<Note> = orig
                    .iter()
                    .map(|n| {
                        let (lo, hi) = (t0.min(t1), t0.max(t1));
                        if lo == hi {
                            // single column: set the notes under the pointer (or all selected)
                            if orig.len() == 1 || (n.tick.0 - t0).abs() < (PPQ / 8).max((6.0 / ppt) as i64) { Note { velocity: v, ..*n } } else { *n }
                        } else if n.tick.0 >= lo && n.tick.0 <= hi {
                            let f = (n.tick.0 - t0) as f32 / (t1 - t0) as f32;
                            Note { velocity: (v0 + (v - v0) * f).clamp(0.01, 1.0), ..*n }
                        } else {
                            *n
                        }
                    })
                    .collect();
                preview_update(app, pid, cid, updated, None);
            }
            None => {}
        }
    }
    // release (of the gesture's own button: another one let go ends nothing)
    // a right press the roll took (its erase gesture) ended this frame: whether it deleted a note
    let mut right_press_ended: Option<bool> = None;
    if let Some(button) = app.piano_roll.gesture.as_ref().map(Gesture::button)
        && (ptr.released(button) || !ptr.down(button))
    {
        match app.piano_roll.gesture.take() {
            Some(Gesture::Erase { removed }) => right_press_ended = Some(removed),
            Some(Gesture::Box { start, additive }) => {
                if let Some(p) = pointer {
                    let r = Rect::from_two_pos(start, p);
                    let st = &mut app.piano_roll;
                    if !additive {
                        st.selection.clear();
                    }
                    for n in &notes {
                        if note_rect(n).intersects(r) {
                            st.selection.insert(n.id);
                        }
                    }
                }
            }
            Some(Gesture::Move { moved: false, .. }) => {
                // plain click on a note: selection only
                if app.history.owns_gesture(OWNER) {
                    let _ = app.history.cancel_gesture(OWNER, &mut app.project);
                }
            }
            Some(g) => commit_gesture(app, &g),
            None => {}
        }
        audition_off(app);
    }
    if !ui.input(|i| i.pointer.any_down()) && !app.piano_roll.audition.is_empty() {
        audition_off(app);
    }

    // keys (when the roll is hovered or focused)
    let text_focused = ui.memory(|m| m.focused().is_some());
    // (none while a file window holds the main window: `main_window_takes_keys`)
    // (the pointer's edits of this frame come first: the keys act on what they left)
    for c in std::mem::take(&mut cmds) {
        app.apply(c);
    }
    // (whether it takes them was decided with the frame's shortcuts: `takes_keys`)
    let popup_open = egui::Popup::is_any_open(ui.ctx());
    if app.piano_roll.takes_keys && !text_focused && app.main_window_takes_keys(ui.ctx()) {
        let actions = ui.input_mut(|i| take_key_actions(i, popup_open));
        for action in actions {
            // a Save that opened Save As holds the main window: the commands after it are not
            // taken, as the window's input fence would not have let them through
            if !app.main_window_takes_keys(ui.ctx()) {
                break;
            }
            // the project's own commands need no lane: an Undo may leave the roll without one,
            // and a Redo or Save after it still runs (review 6448277943)
            match action {
                KeyAction::Undo => {
                    app.undo();
                    continue;
                }
                KeyAction::Redo => {
                    app.redo();
                    continue;
                }
                KeyAction::Save => {
                    app.save_project_checked();
                    continue;
                }
                _ => {}
            }
            // each command acts on the pattern, lane and selection as the ones before it left
            // them: an Undo may have selected another pattern (review 6447610521)
            let Some((pid, cid, _, _)) = target(app) else { continue };
            let (grid, bar_ticks, _) = snap_grid(app);
            let lane = lane_notes(app, pid, cid);
            let selected: Vec<Note> = lane.iter().filter(|n| app.piano_roll.selection.contains(&n.id)).copied().collect();
            let length = app.project.pattern(pid).map_or(length.0, |p| p.length_ticks.0);
            match action {
                KeyAction::Escape => {
                    cancel_gesture(app);
                    app.piano_roll.selection.clear();
                }
                KeyAction::SelectAll => app.piano_roll.selection = lane.iter().map(|n| n.id).collect(),
                KeyAction::Delete => delete_selection(app, pid, cid, &selected),
                KeyAction::Copy => copy_selection(app, ui.ctx(), &selected),
                KeyAction::Cut => cut_selection(app, ui.ctx(), pid, cid, &selected),
                KeyAction::Paste => {
                    // at the playhead (snapped) when it is in view, else at the view start
                    let visible = (scroll_tick as i64)..=((scroll_tick + grid_rect.width() / ppt.max(1e-6)) as i64);
                    let at = roll_playhead(app, length).filter(|t| visible.contains(t)).unwrap_or(scroll_tick as i64);
                    paste_at(app, pid, cid, snap_tick(at, grid).max(0), length);
                }
                KeyAction::Duplicate if !selected.is_empty() => {
                    // duplicate after the selection, by its length rounded up to the grid
                    let first = selected.iter().map(|n| n.tick.0).min().unwrap_or(0);
                    let last = selected.iter().map(|n| n.end_tick().0).max().unwrap_or(0);
                    let span = match grid {
                        Some(g) => ((last - first + g - 1) / g).max(1) * g,
                        None => last - first,
                    };
                    let dupes: Vec<Note> = selected
                        .iter()
                        .filter(|n| n.tick.0 + span < length)
                        .map(|n| Note { id: NoteId::new(), tick: Tick(n.tick.0 + span), duration_ticks: Tick(n.duration_ticks.0.min(length - n.tick.0 - span)), ..*n })
                        .collect();
                    let ids: HashSet<NoteId> = dupes.iter().map(|n| n.id).collect();
                    if dupes.is_empty() {
                        app.status_line = "Nothing fits after the selection; lengthen the pattern".into();
                    } else if app.try_apply(Command::AddNotes { pattern_id: pid, channel_id: cid, notes: dupes }) {
                        app.piano_roll.selection = ids;
                    }
                }
                KeyAction::Duplicate => {}
                KeyAction::Undo | KeyAction::Redo | KeyAction::Save => {}
                KeyAction::Nudge { steps, semitones } => {
                    // the selection as one block, as a drag moves it; past the end the pattern
                    // grows (up to the longest pattern drawing makes, or its own end if longer)
                    let moved = move_group(&selected, steps * grid.unwrap_or(PPQ / 4), semitones, move_limit(length, bar_ticks), None);
                    if moved != selected {
                        let end = moved.iter().map(|n| n.end_tick().0).max().unwrap_or(0);
                        let update = Command::UpdateNotes { pattern_id: pid, channel_id: cid, notes: moved };
                        app.apply(match grown_length(&app.project, pid, end) {
                            Some(grow) => Command::Batch { commands: vec![grow, update] },
                            None => update,
                        });
                    }
                }
            }
        }
    }
    // the right-click menu: a right-click on empty grid that deleted nothing opens it (on a note
    // a right-click deletes it, and opens nothing; owner decision 2026-12-21)
    // (only from a right press the roll took: egui may report a right-click during a left drag it
    // has not recognised yet, a press the roll refused while its drag runs; review 6452532137)
    if resp.secondary_clicked() && right_press_ended == Some(false) {
        app.piano_roll.menu_at = resp.interact_pointer_pos().filter(|p| grid_rect.contains(*p) && hit(*p).is_none()).map(|p| (pid, cid, snap_tick(tick_at(p.x), grid).max(0)));
    }
    if let Some((menu_pid, menu_cid, at)) = app.piano_roll.menu_at {
        if target_ids(app) == Some((menu_pid, menu_cid)) {
            grid_menu(app, &resp, menu_pid, menu_cid, at);
        } else {
            // an Undo or a Redo with the menu open left its pattern: it closes (egui forgets a
            // popup that is not drawn), and a click on it in the same frame chooses nothing
            app.piano_roll.menu_at = None;
        }
    }
    if !app.piano_roll.hover_text.is_empty() {
        resp.clone().on_hover_text_at_pointer(app.piano_roll.hover_text.clone());
    }
    // ↔ where a press would stretch a note, ✥ where it would move notes (after the keys: an
    // Escape that cancelled a drag, or a Delete that removed the note, leaves no stale pointer;
    // a drag's own pointer is the frame's, `drag_cursor`)
    if let Some(grab) = hover_grab(app, over, pointer, mods, ptr.any_down()) {
        ui.ctx().set_cursor_icon(grab.cursor());
    }
    quantize_dialog(app, ui);
}

#[derive(Clone, Copy)]
enum MenuChoice {
    Cut,
    Copy,
    Paste,
    Delete,
    SelectAll,
}

/// The grid's right-click menu, open for the grid line `at`; what is chosen in it acts as its key.
fn grid_menu(app: &mut App, resp: &egui::Response, pid: PatternId, cid: ChannelId, at: i64) {
    let lane: Vec<Note> = app.project.pattern(pid).and_then(|p| p.lanes.iter().find(|l| l.channel_id == cid)).map(|l| l.notes.clone()).unwrap_or_default();
    let selected: Vec<Note> = lane.iter().filter(|n| app.piano_roll.selection.contains(&n.id)).copied().collect();
    let can_paste = !app.piano_roll.clipboard.is_empty();
    let mut choice = None;
    let shown = resp.context_menu(|ui| {
        let items = [
            (MenuChoice::Cut, "Cut", "Ctrl+X", !selected.is_empty()),
            (MenuChoice::Copy, "Copy", "Ctrl+C", !selected.is_empty()),
            (MenuChoice::Paste, "Paste here", "Ctrl+V", can_paste),
            (MenuChoice::Delete, "Delete", "Del", !selected.is_empty()),
            (MenuChoice::SelectAll, "Select all", "Ctrl+A", !lane.is_empty()),
        ];
        for (item, text, keys, enabled) in items {
            if ui.add_enabled(enabled, egui::Button::new(text).shortcut_text(keys)).clicked() {
                choice = Some(item);
                ui.close();
            }
        }
    });
    if shown.is_none() {
        app.piano_roll.menu_at = None;
    }
    let length = app.project.pattern(pid).map(|p| p.length_ticks.0).unwrap_or(0);
    match choice {
        Some(MenuChoice::Cut) => cut_selection(app, &resp.ctx, pid, cid, &selected),
        Some(MenuChoice::Copy) => copy_selection(app, &resp.ctx, &selected),
        Some(MenuChoice::Paste) => paste_at(app, pid, cid, at, length),
        Some(MenuChoice::Delete) => delete_selection(app, pid, cid, &selected),
        Some(MenuChoice::SelectAll) => app.piano_roll.selection = lane.iter().map(|n| n.id).collect(),
        None => {}
    }
    if choice.is_some() {
        app.piano_roll.menu_at = None;
    }
}

fn fmt_pos(tick: i64, bar_ticks: i64, beat_ticks: i64) -> String {
    let bar = tick.div_euclid(bar_ticks);
    let rem = tick.rem_euclid(bar_ticks);
    let beat = rem / beat_ticks;
    format!("{}.{}.{:03}", bar + 1, beat + 1, rem % beat_ticks)
}

fn fmt_len(ticks: i64) -> String {
    if ticks % (PPQ / 4) == 0 { format!("{}/16", ticks / (PPQ / 4)) } else { format!("{ticks}t") }
}

/// The notes a quantize acts on now, as they are.
fn quantize_base(app: &App) -> Vec<Note> {
    QuantizeTarget::scope(app).map(|(_, _, notes)| notes.copied().collect()).unwrap_or_default()
}

/// The quantize dialog. It acts on what the roll shows and has selected once the frame's keys and
/// edits are done (`QuantizeTarget`), the preview and Apply alike, and says so; an Apply clicked in
/// the frame that changed this from what the dialog said (an Undo's) is not carried out.
fn quantize_dialog(app: &mut App, ui: &mut egui::Ui) {
    // (closed, as nearly always, it costs nothing; without a lane to act on it waits, open)
    if app.piano_roll.quantize.is_none() {
        return;
    }
    let Some((pid, cid)) = target_ids(app) else { return };
    let Some(mut q) = app.piano_roll.quantize.take() else { return };
    let grid = snap_grid(app).0.unwrap_or(PPQ / 4);
    let mut open = true;
    let mut apply = false;
    let mut cancel = false;
    egui::Window::new("Quantize").collapsible(false).resizable(false).open(&mut open).show(ui.ctx(), |ui| {
        ui.label(format!("Grid: {} · {}", app.piano_roll.snap.label(), if app.piano_roll.selection.is_empty() { "all notes in the lane" } else { "selected notes" }));
        let changed = ui.add(rawdawg_ui::params::slider(ui, &mut q.strength, 0.0..=1.0).text("Strength").custom_formatter(|v, _| format!("{:.0} %", v * 100.0))).changed();
        let toggled = ui.checkbox(&mut q.preview, "Preview (hear it before applying)").changed();
        ui.horizontal(|ui| {
            if ui.button("Apply").clicked() {
                apply = true;
            }
            if ui.button("Cancel").clicked() {
                cancel = true;
            }
        });
        if (changed && q.preview) || (toggled && q.preview) {
            q.previewing = true;
        }
        if toggled && !q.preview {
            q.previewing = false;
        }
    });
    if q.previewing {
        // preview through the history gesture so the raw notes come back on cancel
        // (of the notes Apply would change: when others are selected, those of the last one go
        // back first)
        if app.history.owns_gesture(QUANTIZE) && !q.preview_target.as_ref().is_some_and(|t| t.is_now(app)) {
            let _ = app.history.cancel_gesture(QUANTIZE, &mut app.project);
        }
        // its own gesture: refused while another edit's is open (it then previews nothing, and
        // takes the next frame's chance)
        if !app.history.owns_gesture(QUANTIZE) && app.history.begin_gesture(QUANTIZE).is_ok() {
            app.piano_roll.clipboard_preview = quantize_base(app);
            q.preview_target = QuantizeTarget::now(app);
            q.previewed = None;
        }
        if app.history.owns_gesture(QUANTIZE) && q.previewed != Some((q.strength, grid)) {
            let base = app.piano_roll.clipboard_preview.clone();
            let quantized = quantize_notes(&base, grid, q.strength);
            let _ = app.history.preview(QUANTIZE, &mut app.project, Command::UpdateNotes { pattern_id: pid, channel_id: cid, notes: quantized });
            app.recompile();
            q.previewed = Some((q.strength, grid));
        }
    } else if app.history.owns_gesture(QUANTIZE) {
        let _ = app.history.cancel_gesture(QUANTIZE, &mut app.project);
        app.recompile();
    }
    if apply && !q.shown.as_ref().is_some_and(|t| t.is_now(app)) {
        app.status_line = "Not quantized: the notes it would change are others now. Check the Quantize dialog, then click Apply again".into();
        apply = false;
    }
    if apply {
        if app.history.owns_gesture(QUANTIZE) {
            let _ = app.history.cancel_gesture(QUANTIZE, &mut app.project);
        }
        let base = quantize_base(app);
        let quantized = quantize_notes(&base, grid, q.strength);
        app.apply(Command::UpdateNotes { pattern_id: pid, channel_id: cid, notes: quantized });
        app.status_line = format!("Quantized {} note(s) at {:.0} %", base.len(), q.strength * 100.0);
    } else if cancel || !open {
        if app.history.owns_gesture(QUANTIZE) {
            let _ = app.history.cancel_gesture(QUANTIZE, &mut app.project);
            app.recompile();
        }
    } else {
        if !q.shown.as_ref().is_some_and(|t| t.is_now(app)) {
            q.shown = QuantizeTarget::now(app);
        }
        app.piano_roll.quantize = Some(q);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapping_rounds_as_documented() {
        assert_eq!(snap_tick(250, Some(240)), 240);
        assert_eq!(snap_tick(-10, Some(240)), -240);
        assert_eq!(snap_round(250, Some(240)), 240);
        assert_eq!(snap_round(370, Some(240)), 480);
        assert_eq!(snap_round(370, None), 370);
        assert_eq!(Snap::Sixteenth.ticks(3840, 960), Some(240));
        assert_eq!(Snap::EighthT.ticks(3840, 960), Some(320));
        assert_eq!(Snap::Bar.ticks(2880, 960), Some(2880));
        assert_eq!(Snap::Off.ticks(3840, 960), None);
    }

    #[test]
    fn quantize_strength_moves_proportionally_and_keeps_order() {
        let n = |tick: i64| Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(tick),
            duration_ticks: Tick(100),
            pitch: 60,
            velocity: 0.8,
            channel: 0,
        };
        let notes = vec![n(250), n(470), n(1000)];
        let full = quantize_notes(&notes, 240, 1.0);
        assert_eq!(full.iter().map(|x| x.tick.0).collect::<Vec<_>>(), vec![240, 480, 960]);
        let half = quantize_notes(&notes, 240, 0.5);
        assert_eq!(half.iter().map(|x| x.tick.0).collect::<Vec<_>>(), vec![245, 475, 980]);
        let none = quantize_notes(&notes, 240, 0.0);
        assert_eq!(none.iter().map(|x| x.tick.0).collect::<Vec<_>>(), vec![250, 470, 1000]);
        assert_eq!(full[0].id, notes[0].id, "ids survive quantization (undo exact)");
    }

    #[test]
    fn a_group_moves_as_one_block() {
        let n = |tick: i64, pitch: u8| Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(tick),
            duration_ticks: Tick(240),
            pitch,
            velocity: 0.8,
            channel: 0,
        };
        let group = vec![n(480, 60), n(960, 67)];
        let shape = |v: &[Note]| v.iter().map(|x| (x.tick.0, x.pitch)).collect::<Vec<_>>();
        assert_eq!(shape(&move_group(&group, 240, 2, 10_000, None)), vec![(720, 62), (1200, 69)], "inside the limits: as asked");
        assert_eq!(shape(&move_group(&group, -5000, -100, 10_000, None)), vec![(0, 0), (480, 7)], "stopped at 0 and pitch 0 together");
        assert_eq!(shape(&move_group(&group, 5000, 100, 1920, None)), vec![(1200, 120), (1680, 127)], "stopped at the end limit and pitch 127");
        // the scale snaps each moved pitch
        assert_eq!(shape(&move_group(&group, 0, 1, 10_000, Some((0, ScaleMode::Major)))), vec![(480, 60), (960, 67)]);
    }

    #[test]
    fn scale_helpers_and_chords() {
        assert!(in_scale(64, 0, ScaleMode::Major)); // E in C major
        assert!(!in_scale(63, 0, ScaleMode::Major)); // D#
        assert!(in_scale(63, 0, ScaleMode::NaturalMinor));
        assert_eq!(snap_to_scale(63, 0, ScaleMode::Major), 62, "nearest degree below wins ties");
        assert_eq!(snap_to_scale(61, 0, ScaleMode::PentatonicMajor), 60);
        assert_eq!(Chord::Major.intervals(), &[0, 4, 7]);
        assert_eq!(Chord::MinorSeventh.intervals().len(), 4);
        assert_eq!(pitch_name(60), "C4");
        assert_eq!(pitch_name(69), "A4");
        assert_eq!(pitch_name(61), "C#4");
    }
}
