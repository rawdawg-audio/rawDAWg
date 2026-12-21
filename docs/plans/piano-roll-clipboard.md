# Implementation plan — Copy, cut and paste in the piano roll, and dragging what was pasted

Status: slices 1 and 2 implemented on branch `feat/piano-roll-clipboard` (ADR 0022); slices 3 and 4 to do; owner decision 1 taken 2026-12-21 (right-click on a note
keeps deleting it), decisions 2 and 3 at their defaults · Date: 2026-12-21 · Issue: none filed ·
Requirements: CORE-03 (piano roll: clipboard, select, move), `docs/UI_UX.md` §4 ("copy/cut/paste
relative to playhead", "right click deletes note under cursor; right-drag erase"), §1 (common
actions visible); no specification text changes with the defaults below · ADR to write with
slice 1: `docs/adr/0022-piano-roll-clipboard.md` (how the clipboard keys are received and where
the notes are kept)

## Goal

In the piano roll, a producer selects notes and copies or cuts them with **Ctrl+C** / **Ctrl+X**
or from a right-click menu, pastes them with **Ctrl+V** or **Paste here** in the same menu, and
then drags the whole pasted group to where it belongs, in either tool, as one rigid block, also
past the pattern's end. Every one of these is one undo step, and none of them ever drops or
shortens a note without saying so.

## What exists today

| Piece | Where | State |
|---|---|---|
| A clipboard of the roll's own (`PianoRollState::clipboard: Vec<Note>`, starts relative to the earliest note), filled by Ctrl+C and Ctrl+X, pasted by Ctrl+V at the playhead when it is in view, else at the view start | `crates/app/src/ui/piano_roll.rs` (the key block near line 1080) | kept; the three actions move into functions the keys and the menu share |
| The keys are read as key presses: `consume_shortcut(CTRL, Key::C / X / V)` | same block | **never fires in the real application** (see below); replaced |
| Paste keeps only the notes that start before the pattern's end and shortens those that cross it | same block | **silently loses notes**; replaced by "the whole group, or nothing" |
| Pasted notes are selected; a press on a selected note moves the selection (`Gesture::Move`) | the press block near line 830 | only with the **Draw** tool: with **Select**, a press on a note starts a selection box, so the pasted group cannot be dragged |
| A move clamps each note by itself to the pattern (`tick.clamp(0, length − duration)`, `pitch.clamp(0, 127)`) | the drag block near line 963, the arrow keys near line 1170 | a group pushed against an edge is squashed, and nothing moves past the pattern's end; replaced by one clamp for the group |
| Drawing or stretching a note past the end grows the pattern to the bar it ends in, in the same undo step, up to 128 bars (`grown_length`, `preview_update`) | `piano_roll.rs` | reused for paste and for moves; a drag that comes back gives the length back (new) |
| Right-press on a note deletes it at once; right-drag erases (`Gesture::Erase`) | the press block near line 929 | kept (owner decision 1, taken) |
| Right-click menus elsewhere decide their target on the click and draw `context_menu` only for it | `playlist.rs` (`clip_menu`, near line 1058) | the pattern the roll's menu follows |
| Clipboard tests inject `Event::Key` with Ctrl, which the real windowing layer never delivers for C, X, V | `crates/app/src/ui/tests.rs` (near lines 5269 and 8092) | rewritten to inject what really arrives |

### Why Ctrl+C, Ctrl+X and Ctrl+V do nothing today

`egui-winit` 0.37.0 (`src/lib.rs`, `on_keyboard_input`, near line 1129) turns a pressed Ctrl+C,
Ctrl+X or Ctrl+V into `egui::Event::Copy`, `Event::Cut` or `Event::Paste(text)` and returns
**without** pushing the `Event::Key`, as long as `NativeOptions::clipboard_shortcuts` is true.
The app starts with the default (`native_options()` in `crates/app/src/ui/mod.rs`), so the
roll's `consume_shortcut` calls see no key. The headless tests pass because the `Harness` builds
`Event::Key` itself. Two more facts from the same source shape the design:

- `Event::Paste` is pushed only when the clipboard holds non-empty text; with an image and no
  text it is `Event::PasteImage`; with neither, **no event at all**.
- With no system clipboard (`arboard` failed to start), `egui-winit` keeps the copied text in a
  string of its own and returns it on paste (`src/clipboard.rs`), so copy then paste inside the
  app still produces the events.

This was read in the source, not observed: injected keyboard input reaches no window on the
development machine (`AGENTS.md`, known pitfalls), so the real key path is a manual gate below.

## Design

### Receiving the keys (the decision ADR 0022 records)

The roll reads the **clipboard events**, not the keys. In the block that already decides whether
the roll takes editing keys (pointer over it or it is the key target, no text field focused,
`main_window_takes_keys`), it takes `Event::Copy`, `Event::Cut`, `Event::Paste(_)` and
`Event::PasteImage(_)` out of the frame's events, so nothing after it acts on them, and runs the
matching action. The three `consume_shortcut` calls for C, X and V are removed, so no path
exists that only a test can reach.

The notes stay in the roll's own clipboard. Copy and cut also put one readable line on the
system clipboard (`ctx.copy_text`, for example `3 rawDAWg notes`): that text is what makes the
windowing layer deliver a paste event on the next Ctrl+V. The text of a paste event is not
parsed: Ctrl+V in the roll pastes the notes the roll last copied, whatever the system clipboard
holds since.

Alternatives, for the ADR:

- **`clipboard_shortcuts = false`** (the keys arrive as keys). Rejected: every text field in
  every window then loses Ctrl+C/X/V unless the app re-sends them as viewport commands, a
  change to all text entry for the sake of one editor.
- **The notes as text on the system clipboard** (paste parses the event's text). It would carry
  notes between two rawDAWg windows, but it adds a parser of untrusted text, makes the menu's
  **Paste** wait a frame for a clipboard read, and cannot tell whether there is anything to
  paste when the menu is drawn. Left out; see accepted limitations.

### One implementation, three triggers

Four functions in `piano_roll.rs`, each taking the lane the roll shows (`pid`, `cid`), called by
the clipboard events and by the menu:

- `copy_selection`: the selected notes, starts relative to the earliest, into the clipboard; the
  readable line to the system clipboard; status `3 notes copied`. Nothing selected: nothing
  changes (the clipboard keeps what it had).
- `cut_selection`: the same, then one `RemoveNotes` for them (one undo step). If that edit is
  refused, the notes stay, the selection stays, and the status line carries the refusal.
- `paste_at(tick)`: below.
- `delete_selection`: what Delete does today.

### Paste

Where: **Ctrl+V** pastes at the playhead when it is in view, otherwise at the first grid line in
view (today's rule, and `UI_UX.md`'s "relative to playhead"). **Paste here** pastes at the grid
line at or before the pointer position the menu was opened at. In both, the earliest copied
note starts there, the others keep their distance from it, and pitches are the copied ones.

What: each pasted note is the copied note with a new id and its new start; length, velocity and
every other field are kept. The group is pasted whole or not at all:

- It fits in the pattern: one `AddNotes`.
- It ends past the pattern's end: the pattern grows to the bar it ends in and the notes are
  added, as one `Batch` (one undo step), exactly as drawing past the end does; the status line
  says the pattern grew.
- It would need more than `MAX_GROWN_BARS` bars: nothing is pasted, and the status line says so.

Afterwards the pasted notes are the selection, the roll is the key target, and if none of them
is in view vertically the roll scrolls to them (no pitch is changed to make them visible). The
status line reads `Pasted 3 notes at 2.1 — drag them where you want`.

A paste often lands exactly on the notes it was copied from (the playhead at the start of the
copied phrase). A lane orders notes of the same start and pitch by their random ids, so which of
the two is found first under the pointer is chance today. Two rules settle it: selected notes
are drawn after the others, and a press finds a selected note under the pointer before an
unselected one. The press on a freshly pasted group therefore always takes the pasted notes.

With an empty clipboard, paste does nothing and the menu item is disabled. While another edit
holds the history (a note drag in progress, the quantize preview), the edit is refused as any
other is, with the existing `Edit rejected: …` line; nothing is half-done.

### Dragging the group

1. **A press on a note acts on notes in both tools.** Without Ctrl, a press on a note selects it
   (Shift toggles it; a note already selected keeps the selection) and starts a move, or a
   resize on its right edge, with **Draw** and with **Select** alike. The tools differ only on
   empty grid: Draw inserts, Select starts a box. Ctrl+drag starts a box from anywhere, as now.
   The Select tool's tooltip says so.
2. **The group moves as one block.** The time and pitch offsets are clamped once for the whole
   group (earliest start not before 0, lowest pitch not below 0, highest not above 127), so
   distances between its notes never change. Scale snap keeps snapping each note, as today. The
   arrow keys use the same clamp.
3. **A move may pass the pattern's end.** The move gesture remembers the pattern's length,
   steps and step size at its start. Each preview step sets the length to the larger of that
   starting length and the bars the notes now need (`grown_length`'s rule and limit), then the
   notes. Growing is previewed before the notes and shrinking after them, because
   `SetPatternLength` refuses a length that notes cross. A group dragged past the end and back
   leaves the pattern as long as it was; released past the end, the growth and the move are one
   undo step; Escape restores both. The same function serves the resize gesture, which today
   keeps a growth the drag took back.

### The right-click menu

A right-click on **empty grid** (pressed and released without a drag, and the press erased
nothing) opens a menu at the pointer:

| Item | Enabled when | Does |
|---|---|---|
| Cut (Ctrl+X) | notes are selected | `cut_selection` |
| Copy (Ctrl+C) | notes are selected | `copy_selection` |
| Paste here (Ctrl+V) | the clipboard holds notes | `paste_at` the clicked position |
| Delete (Del) | notes are selected | `delete_selection` |
| Select all (Ctrl+A) | the lane has notes | selects them |

A right-click on a note deletes it and a right-drag erases, as today (owner decision 1), and
neither opens the menu: `Gesture::Erase` records whether it removed a note, and the roll keeps
the menu's position (`PianoRollState::menu_at`) only for a right-click that removed none, the
way the playlist keeps `clip_menu`. A right-click leaves the selection as it is and makes the
roll the key target. The press that closes the menu does nothing else: the roll reads
`egui::Popup::is_any_open` before it handles presses (before any `input_mut` closure, see the
egui pitfall in `AGENTS.md`) and starts no gesture in that frame.

### Code shape

All of it is in `crates/app/src/ui/piano_roll.rs` and its tests in `crates/app/src/ui/tests.rs`.
No project-model, command, engine or file-format change: paste, cut and move use `AddNotes`,
`RemoveNotes`, `UpdateNotes`, `SetPatternLength` and `Batch` as they are.

## Scope, invariants, failure model, accepted limitations

**Scope.** The piano roll's copy, cut, paste, delete and select-all triggers (keys and menu),
where a paste lands, and how selected notes are moved. Untouched: the playlist and the step
rack, the Edit menu of the menu bar, Ctrl+D, quantize, the velocity lane, recording, the note
model and `project.json`, every text field's own clipboard handling, and `UI_UX.md`.

**Invariants.**

1. Copy never changes the project. Cut removes exactly the selected notes, in one undo step.
2. A paste adds every note of the clipboard or none; it never changes a note's length, pitch,
   velocity or distance from the others, and never touches a note that was already there.
3. A paste (with the growth it needed) is one undo step; undoing it restores the lane and the
   pattern's length exactly.
4. After a paste the pasted notes, and only they, are selected, and at least one is in view; a
   press on a point covered by a selected and an unselected note takes the selected one.
5. A move keeps the distances between the moved notes in time and, with scale snap off, in pitch.
6. A gesture that ends with every note inside the pattern's starting length leaves that length,
   its steps and its step size as they were.
7. While a text field has the focus or a file window holds the main window, the roll takes no
   clipboard event: the text field's copy and paste are unchanged.
8. A right-click either deletes one note, or opens the menu, never both; the click that closes
   the menu edits nothing.
9. The clipboard holds note values only (no id of the project), so it pastes into another
   pattern, another channel, or a project opened later in the same run.

**Failure model.**

- No system clipboard, or writing to it fails: copy and cut still fill the roll's clipboard; the
  menu's Paste works; Ctrl+V works wherever `egui-winit`'s own fallback string returns text.
- An edit refused (history held by a save, another gesture open, a group that would pass 128
  bars): nothing changes, the status line says why, the clipboard and the selection are kept.
- The channel or pattern the roll showed goes away between copy and paste: the notes go into
  the lane shown now; with no lane to show, the roll draws no grid and takes no event.
- The editor is hidden mid-drag (F6, F8, F9): `finish_abandoned` ends the move as a release
  would, growth included, as it does today.

**Accepted limitations.**

- Ctrl+V does nothing if the system clipboard has been emptied (no text, no image) since the
  copy: the windowing layer sends no event then. The menu's Paste still works.
- Notes do not travel between two running rawDAWg windows or survive a restart, and the line on
  the system clipboard is a description, not the notes.
- Copying text in another program after copying notes does not stop Ctrl+V in the roll from
  pasting those notes.
- Pasting twice at the same place stacks two copies there; the second is selected and on top.
- Recorded controller events (pitch bend, CC, pressure) are not copied.
- The Edit menu gets no Cut/Copy/Paste items: it would have to choose between editors, and the
  playlist has no clipboard.
- Undo names the steps as today (`Add notes`, `Delete notes`, `Edit notes`).

## Slices

Each ends with the checks in `AGENTS.md` passing, the user guide's piano roll paragraph and
`docs/verification/requirements.md` (CORE-03) updated for what it changed, and `PROGRESS.md`
current.

1. **The keys reach the roll.** The shared `copy_selection`, `cut_selection`, `paste_at`,
   `delete_selection`; clipboard events in place of the three shortcuts; the readable line on
   the system clipboard; the two existing tests rewritten to inject `Event::Copy`, `Event::Cut`
   and `Event::Paste`; the `Harness` exposes the frame's `OutputCommand::CopyText`; ADR 0022.
   Usable: Ctrl+C/X/V work in the running application with today's paste rule.
2. **Paste the whole group.** All-or-nothing with pattern growth, the scroll into view, the
   status line, selected notes drawn and found first.
3. **Drag the group.** Notes act as notes in both tools; the group clamp for drags and arrows;
   moves past the end with the starting length restored.
4. **The right-click menu.** `Gesture::Erase` records what it removed; `menu_at`; the five
   items; the closing click.

## Verification criteria

Headless UI tests in `crates/app/src/ui/tests.rs`, driving the real `App` through the `Harness`
(pointer events on `grid_point` positions, clipboard events, menu items found in the
accessibility tree). Each is mutation-checked as listed, then the mutation is reverted.

| Test | Shows | Mutation that must fail it |
|---|---|---|
| Box-select three notes, `Event::Copy`, `Event::Paste("…")` | three new notes at the paste position, originals untouched, new ids, the pasted ones selected, one undo step restores the lane | read `Key::V` instead of the event; reuse the copied ids |
| `Event::Copy` emits `CopyText` | the frame's output carries a non-empty text | drop the `copy_text` call |
| `Event::Cut` | the notes are gone in one undo step and paste brings all of them back | cut without filling the clipboard; cut as two edits |
| `Event::Paste` with a foreign text and with `Event::PasteImage` | the roll's notes are pasted | parse or compare the text |
| A text field focused, then `Event::Copy` / `Event::Paste` | the lane is unchanged and the field received the text | drop the focus check |
| Paste a group that ends past the pattern's end | every note present at full length, pattern grown to the bar, one undo restores notes and length | restore today's filter and shortening |
| Paste a group that would need more than 128 bars | nothing added, length unchanged, status says why | paste the part that fits |
| Paste with the roll scrolled to another octave | at least one pasted note inside the grid afterwards, pitches as copied | remove the scroll |
| Paste exactly onto the copied notes (many runs of fresh ids), press there, drag | the pasted group moves and the originals stay, every time | hit-test in lane order |
| Select tool: paste, press on a pasted note, drag | the whole group moved by the same offset; no box selection | keep `box_mode` for presses on notes |
| Drag a three-note group against tick 0 and against pitch 127 | distances in time and pitch unchanged | clamp each note |
| Drag a group past the end and release | pattern grown, one undo restores positions and length | clamp to the length |
| Drag a group past the end, back inside, release | length, steps and step size as before the drag | never shrink in the gesture |
| Right-click empty grid, click **Paste here** | menu drawn with the five items, notes pasted at the clicked grid line | open the menu on any right-click release |
| Right-click a note | the note is deleted and no menu is drawn | drop the "erased nothing" condition |
| Right-click empty grid, then left-click the grid with the Draw tool | the menu closes and no note is drawn | drop the open-popup check |
| Menu with nothing selected and an empty clipboard | Cut, Copy, Delete, Paste here disabled | enable them always |

Unit tests beside the code for the group clamp and for the paste placement (snap, playhead in
or out of view).

Checks: `cargo fmt --all -- --check`, both `clippy` runs (Linux and the Windows target),
`cargo test --workspace --locked`, `cargo xtask verify --suite headless`.

Manual gates, `NOT RUN` in `PROGRESS.md` until someone does them with a real keyboard, on
Windows and on Ubuntu (the development machine cannot inject keys into a window):

- Select notes, Ctrl+C, Ctrl+V, drag the group; Ctrl+X, Ctrl+V. This is the only evidence that
  the windowing layer delivers the events the tests inject.
- Copy notes, copy text in another program, Ctrl+V in the roll; and Ctrl+C / Ctrl+V inside the
  project-name field and the Save As window, to confirm text fields are unaffected.
- The right-click menu at 100 % and 150 % scaling: dark, not clipped at the roll's edges.

## Owner decisions (defaults chosen above; say so to change one)

1. **What a right-click on a note does.** Decided by the owner on 2026-12-21: it deletes the
   note, as now and as `UI_UX.md` §4 says; the menu opens on empty grid only. The known cost: a
   right-click on a selected note, where one might expect the menu, deletes that note (undo
   brings it back). The alternative that was turned down is the menu on a right-click of a
   *selected* note too: a note just drawn is selected, so the quick "draw, right-click it away"
   would become two clicks, and `UI_UX.md` §4 would need an amendment.
2. **Where Ctrl+V lands.** Default: at the playhead when it is in view, else at the first grid
   line in view (today's rule and the specification's). The alternative is at the pointer when
   it is over the grid, which is what **Paste here** already gives.
3. **Tools on notes.** Default: with the Select tool a press on any note selects and moves it,
   and boxes start on empty grid or with Ctrl. The narrower alternative moves only notes that
   are already selected and still starts a box from an unselected one.
