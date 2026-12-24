# Implementation plan — The next drawn note copies the last note you touched

Status: implemented on branch `feat/piano-roll-next-note` (2026-12-22) · Date: 2026-12-22 · Requirement: CORE-03 (piano roll draw), UI_UX §4;
no specification text changes · ADR: none (editor state only: no format, engine or API change)

## Goal

Click a note in the piano roll, then click on empty grid: the new note has the clicked note's
**length** and **velocity**. Click a C4 that lasts a quarter of a bar, and the next note you draw
lasts a quarter of a bar, wherever you put it and whatever the snap is. To go back to short notes,
click a short note.

## What FL Studio does

- Length: the manual says "The default length for notes will be equal to the last touched note" and
  "You can also set the default length by clicking any existing note"
  (<https://www.image-line.com/fl-studio-learning/fl-studio-online-manual/html/pianoroll.htm>).
- Other properties: the manual does not say. A user on KVR reports that "the next entered note will
  copy the settings from the last clicked one"
  (<https://www.kvraudio.com/forum/viewtopic.php?t=541330>). The owner asked for velocity too.

## What existed before

All in `crates/app/src/ui/piano_roll.rs`.

| Piece | State |
|---|---|
| `PianoRollState::last_len`, the length of the next drawn note (1/16 at start) | set only while a length is dragged; **clicking a note does not set it** |
| Velocity of a drawn note, and of its preview sound | always 0.8 |
| `Gesture::Resize` drag update | runs on every frame the button is held, moved or not |

Throwaway tests on 2026-12-22 (removed again) showed four faults that would break the feature:

1. **A held click lengthens the note it draws.** The length drag is measured from the grid line, not
   from the pointer. A click in the right part of a cell, held for a few frames as a real click is,
   counts as a drag. Four clicks drew 1/16, 2/16, 3/16 and 4/16: each note passes its extra length
   to the next. The UI tests miss it because `Harness::click_at` has no held frame.
2. **Clicking a note's right edge changes an off-grid length.** 487 ticks became 480 and 730 became
   720 with the pointer still. Recorded notes are usually off-grid.
3. **A cancelled stretch still counts.** After Escape restored a 240-tick note, the next note drawn
   was 1440 ticks long.
4. **In some window widths a click on a note transposed it** (found while implementing). At 1400
   points, the header's "0 notes" fitted its row and "1 of 1 selected" did not: selecting the note
   wrapped the header, the grid slid down a row under the held pointer, and E4 became F4.

## Design

1. **A stretch starts only when the pointer moves.** In the `Gesture::Resize` update, a note keeps
   its original end while the pointer has moved less than half a grid step from the press
   (`snap_round(dt, grid) == 0`; with no snap, `dt == 0`). Beyond that the end snaps as today. The
   shortest result is one grid step, or the note's own length if that is shorter, so shortening
   never lengthens it.
   The drag after drawing is measured from the pointer (`anchor_tick: tick_at(p.x)`), so it
   lengthens or shortens the note from the length it was drawn with.

2. **One template replaces `last_len`:**

   ```rust
   /// What the next drawn note copies: the note last touched in the roll.
   struct NoteTemplate {
       /// That note: what the roll's own drags change of it is copied too.
       source: Option<NoteId>,
       length: i64,   // PPQ / 4 at start
       velocity: f32, // 0.8 at start
   }
   ```

3. **It is set in three places only:**

   | When | What it takes |
   |---|---|
   | Left press on a note (body or edge, Draw or Select tool, with or without Shift) | the pressed note, also when it is one of several selected |
   | `commit_gesture` of a drawing (its note or chord is there to stay) | the new root note becomes `source`, with the length it was dragged to; until then the gesture alone knows it (`drawn`), so a cancelled drawing changes nothing (review 6466416294) |
   | `commit_gesture` (a stretch or velocity drag ends, also with the roll hidden) | the length or the velocity of `source`, only where this drag changed it: its value before the drag compared with the committed one (review 6466122136) |

   Reading the note at the commit, not during the drag, fixes fault 3. It also makes a group
   stretch give the length of the note you grabbed; today it is the first one in the lane.

4. **Drawing uses it.** Every note of a drawn chord gets the template's length and velocity, and the
   preview sound uses that velocity exactly, however quiet (no floor; review 6466122136), as does
   the preview of a note clicked or moved. A preview goes to the channel the roll edits
   (`target_ids`), and ends on the channel it was sent to (review 6466416294). Position, snap, scale snap and pattern growth are unchanged.

5. **The header keeps its height.** The note count takes the room left on its row (60 to 150
   points, else a new row), whatever it says; a text too long for it is cut short, whole on hover.

## Scope

- **Changes:** the length and velocity of notes drawn with the mouse in the piano roll, the
  stretch rule in design 1, and the width of the header's note count.
- **Unchanged:** paste, Ctrl+D, recording, the rack's step buttons (0.8, one step), the keyboard
  ruler's preview (0.8), the project format and the engine.
- **Not copied:** pitch and position (the click gives them), and the choke, press-order and
  arpeggiator marks a recording leaves on a note. The MIDI channel is not copied either: the roll
  does not show it, and a drawn note would silently follow another channel's bend and pedal.

## Invariants

1. A note drawn by a click has exactly the length and velocity of the last note touched, however
   long the button is held, wherever in the cell the click lands, and whatever the snap.
2. A press on a note without a drag changes no note and adds no undo step, at any window width.
3. A cancelled drag leaves the template as the press set it; a cancelled drawing leaves it as it
   was before the press.
4. Drawing a note, with or without a length drag, stays one undo step.
5. A drag that did not change the touched note leaves the template as it was, also when that note
   no longer has the template's values (after an Undo) and when the history refused the drag.
6. A note's preview has the velocity its playback has, on the channel the note is in, and is let
   go on that channel.

## Failure model

- The touched note is deleted, or its undo removes it: the template keeps its last values.
- Another pattern, channel or project is opened: the template stays, as `last_len` did. A channel
  chosen in the roll that the new project does not have is skipped, for the edit and its preview.
- The copied length passes the pattern's end: the pattern grows; past 128 bars nothing is drawn and
  the status line says so (both as today).
- The history refuses the edit (a save, the quantize preview): nothing is drawn or stretched. A
  press on a note still sets the template, as it still selects.
- A release and Escape in one frame: the release comes first, so the edit and its values count.

## Accepted limitations

- Undoing a stretch or a velocity change does not turn the template back; click the note again.
- Right-clicking, box-selecting, Ctrl+A, pasting and nudging do not set the template.
- A velocity drag counts only if it changes the note last touched.
- The template is not saved: rawDAWg starts at 1/16 and 0.80.

## Slices

1. **Stretch fix** (design 1), which stands on its own. Tests, with a new `Harness` helper that
   holds a click for several frames:
   - `a_held_click_draws_a_note_of_the_same_length_anywhere_in_the_cell`
   - `a_click_on_a_notes_edge_keeps_its_off_grid_length`
   - `dragging_after_drawing_lengthens_and_shortens_the_note`
   - `a_click_on_a_note_moves_nothing_at_any_window_width` (design 5)
2. **Template** (design 2–4). Tests:
   - `a_drawn_note_copies_the_length_and_velocity_of_the_clicked_note`: body and edge, both tools,
     an off-grid length, snap changed in between
   - `a_drawn_chord_copies_the_clicked_note`
   - `a_note_is_previewed_at_its_own_velocity_however_quiet`: the preview sound, through the engine,
     down to MIDI velocity 1
   - `only_a_drag_that_changes_the_touched_note_changes_the_next_one`: after an Undo, a velocity
     drag of another note, a drag of the other value, and one the history refuses
   - `a_note_drawn_and_dragged_sets_the_next_one`
   - `a_cancelled_drawing_leaves_the_touched_note_the_one_to_copy`
   - `a_note_drawn_after_a_project_switch_is_previewed_on_the_channel_it_goes_to`, and
     `a_preview_ends_on_the_channel_it_started_on`
   - `a_stretch_or_velocity_drag_sets_the_next_note`: also a group stretch grabbed by a note that is
     not first, and a release with the roll hidden (F6)
   - `a_cancelled_stretch_does_not_set_the_next_note`
   - `the_next_note_keeps_its_values_after_the_touched_note_is_deleted`
   - `a_copied_length_past_the_end_grows_the_pattern_in_one_undo_step`

   Mutation checks: measure the drag from the grid line again; drop the half-step rule; do not set
   the template on a press; fix the velocity at 0.8; update during the drag instead of at the
   commit; take the first note of a group; let the header wrap with the count; preview at 0.8;
   lengthen a note shorter than the grid; skip the refresh at the commit; keep the old source after
   drawing. Each fails a test (run 2026-12-22).
3. **Records:** the piano roll paragraph of `docs/USER_GUIDE.md`, the CORE-03 row of
   `docs/verification/requirements.md`, and `PROGRESS.md`.

## Verification

- All checks of `AGENTS.md`.
- Manual gate, **NOT RUN** until done on Windows and Ubuntu: click a long, quiet note and draw
  another; click a short one and draw again; draw several notes by clicking near the right side of
  a cell and see them all keep one length.
