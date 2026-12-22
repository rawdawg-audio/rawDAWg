# Implementation plan — Resize and move pointers over piano roll notes

Status: implemented on branch `feat/piano-roll-note-pointers` (2026-12-21), pull request opened · Date: 2026-12-21 · Requirement: CORE-03 (piano roll move/resize), UI_UX
"drag note body moves; edge handles resize"; no specification text changes · ADR: none (no
architectural decision; the owner chose the four-way move pointer for a note's body on 2026-12-21)

## Goal

In the piano roll, when the pointer rests where a press would **stretch a note** (its right
edge), the pointer turns into a horizontal double arrow (↔), as in FL Studio. Where a press would
**move a note** (the rest of it), the pointer turns into a four-way arrow (✥). On empty grid it
stays the normal arrow. While a note is being stretched or moved its pointer stays, even when the
pointer leaves the note, until the button is released.

## What exists today

| Piece | Where | State |
|---|---|---|
| Resize zone: the last 7 points of the topmost note under the pointer (selected notes first), only for notes wider than 10 points; a press there starts `Gesture::Resize`, elsewhere on the note `Gesture::Move`, with the Draw and the Select tool alike | `crates/app/src/ui/piano_roll.rs`, grid press (`on_edge`, ~line 1374) | inline expression; to be shared |
| Ctrl+press on a note box-selects instead (`Some(n) if !mods.command`); Shift+press toggles the note's selection and still starts the gesture | same match | unchanged |
| A press on empty grid in Draw mode inserts a note and continues as `Gesture::Resize` (drag sets its length) | same function, ~line 1447 | unchanged |
| Hover tooltip on a note (pitch · position · length · velocity) | `hover_text`, ~line 1333 | unchanged |
| Pointer cursors: none in the piano roll; `set_cursor_icon` / `on_hover_cursor` are used by the mixer fader and the envelope editor | `mixer.rs:80`, `crates/ui/src/envelope.rs:164` | the pattern to follow |
| Headless UI tests: `Harness::run` returns egui's `FullOutput`, whose `platform_output.cursor_icon` is the frame's cursor | `crates/app/src/ui/tests.rs` | one helper to add |

## Design

1. **One predicate for press and hover.** Pull the edge test into a function used by both the
   press handler and the hover code, so a pointer can never promise what the press would not do
   (or the other way round):

   ```rust
   /// Points at a note's right end that grab its length, and the narrowest note that has them.
   const EDGE_GRAB: f32 = 7.0;
   const MIN_EDGE_NOTE_W: f32 = 10.0;

   fn on_resize_edge(note: Rect, p: Pos2) -> bool {
       p.x > note.max.x - EDGE_GRAB && note.width() > MIN_EDGE_NOTE_W
   }
   ```

   The press keeps its current behaviour exactly (`on_edge = on_resize_edge(note_rect(&n), p)`).

2. **Hover.** In `show`, after the `hit` closure, work out what a primary press at the pointer
   would start, with the same conditions the press checks: `over` (the roll's response holds the
   pointer, so not under an open menu or popup), pointer inside `grid_rect`, Ctrl not held, no
   gesture running, and `hit(p)` is a note. Then `on_resize_edge(note_rect(&n), p)` means a
   resize, and anywhere else on the note means a move.

3. **During a drag.** While `app.piano_roll.gesture` is `Gesture::Resize` (an edge drag, or the
   length drag after drawing a note), the pointer is the double arrow wherever it is. While it
   is `Gesture::Move` (also a press held without moving yet), it is the four-way arrow.

4. **Set it once, at the end of the interaction code** (after the release handling, so the frame
   of a release already shows the hover state of where the pointer is):
   `ui.ctx().set_cursor_icon(…)` with `egui::CursorIcon::ResizeHorizontal` for a resize and
   `egui::CursorIcon::Move` for a move; otherwise nothing is set and egui's default arrow stays.
   winit maps `ResizeHorizontal` to `IDC_SIZEWE` on Windows and `ew-resize` on X11/Wayland, and
   `Move` to `IDC_SIZEALL` and `move`.

## Scope

- Changes: the piano roll grid's pointer over notes (↔ on the right edge, ✥ on the rest); the
  edge test moves into a shared function.
- Unchanged: what any press, drag or key does; the zone's size; the tooltip; the velocity lane,
  keyboard ruler and expression lanes (no cursor change there); the playlist.

## Invariants

1. The double arrow shows over a point **if and only if** a left press there (with the current
   modifiers) would start `Gesture::Resize` on an existing note; the four-way arrow **if and only
   if** it would start `Gesture::Move`.
2. While a `Gesture::Resize` runs, the double arrow shows on every frame until the release; while
   a `Gesture::Move` runs, the four-way arrow.
3. While any other gesture runs (box select, erase, velocity draw), hovering a note shows neither.
4. The roll sets the cursor only when one of the above holds: it never overrides another
   widget's cursor (no stale arrow after the pointer leaves the roll).

## Failure model

- Notes overlapping or touching: the pointer follows the same topmost-note rule as the press
  (selected notes first), so the note it refers to is the note that will be stretched or moved.
- A move dragged over another note's edge keeps the four-way arrow; a stretch dragged over
  another note's body keeps the double arrow (invariant 2).
- An open menu or popup over the grid: `over` is false, so no special pointer (and no press), as
  today.
- Ctrl held or released while hovering: the pointer follows the modifiers of the current frame.
- The roll scrolled or partly clipped by its scroll area: `over` and `grid_rect` are the press's
  own checks, so a pointer appears only where the press would act.
- A note whose right end is out of view: its edge zone is out of view too; its visible part shows
  the four-way arrow.

## Accepted limitations

- Notes 10 points wide or narrower have no edge zone (unchanged): the whole note shows the
  four-way arrow, as a press there moves it. Zooming in makes them resizable. Changing that is a
  separate behaviour change.
- On WSLg the cursor shape is drawn by the WSL compositor; screenshots there are not evidence of
  the Windows or Ubuntu cursor.

## Slices

1. **Shared predicate + hover/drag pointers** in `piano_roll.rs` (design 1–4).
2. **Tests** in `crates/app/src/ui/tests.rs`, with a `Harness::cursor_at(pos, modifiers)` helper
   that moves the pointer, runs one frame and returns `platform_output.cursor_icon`:
   - `the_pointer_shows_resize_on_a_notes_edge_and_move_on_its_body`: ↔ at the edge, ✥ over the
     body, normal arrow over empty grid; the same with the Select tool.
   - `a_press_where_the_resize_arrow_shows_stretches_the_note`: drag from the hovered point; the
     note's duration grows (invariant 1); from just left of the zone, where ✥ shows, the same drag
     moves it.
   - `the_resize_arrow_stays_for_the_whole_stretch`: ↔ on every frame of an edge drag, also over
     another note's body and outside the roll; normal arrow after release on empty grid.
   - `the_move_arrow_stays_while_notes_are_dragged`: ✥ on every frame of a body drag, also over
     another note's edge and outside the roll, and while the button is held without moving.
   - `the_length_drag_after_drawing_a_note_shows_the_resize_arrow`.
   - `ctrl_over_a_note_shows_the_normal_arrow` (Ctrl+press box-selects there), edge and body.
   - `a_box_selection_over_notes_shows_the_normal_arrow` (invariant 3).
   - `a_note_too_narrow_for_an_edge_shows_only_the_move_arrow`.

   Mutation checks: remove the `set_cursor_icon` call (first test fails); swap the two icons
   (first test fails); drop the Ctrl condition (Ctrl test fails); drop the running-resize or
   running-move branch (the matching stays-test fails); drop the "no other gesture" condition (box
   test fails); widen the hover zone only (press test fails).
3. **Records**: `docs/USER_GUIDE.md` piano roll paragraph ("drag its right edge to resize — the
   pointer shows ↔ there, and ✥ where a drag moves the note"); `docs/verification/requirements.md`
   CORE-03 evidence (test names); `PROGRESS.md` (commands with exit statuses; the manual gate
   below).

## Verification

- All checks of `AGENTS.md` (fmt, clippy Linux + Windows target, workspace tests, `xtask verify
  --suite headless`, `--suite plugins` or BLOCKED).
- Manual gate, **NOT RUN** until done on real machines: on Windows and on Ubuntu, hover a note's
  right edge and see the ↔ pointer, stretch it, release; hover its body and see the four-way
  arrow, move it, release; hover empty grid and see the normal arrow.

## Out of scope

- **Playlist:** clip edges there trim/resize and clip bodies move the same way; the same pointers
  could follow as a separate change.
