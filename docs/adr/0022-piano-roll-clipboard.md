# ADR 0022 — The piano roll takes the window's clipboard events, and keeps its notes itself

Status: accepted · Date: 2026-12-21 · Plan: `docs/plans/piano-roll-clipboard.md` (slice 1) ·
Requirements: CORE-03 (piano roll clipboard); `docs/UI_UX.md` §4 ("copy/cut/paste relative to
playhead") unchanged

## Context

The piano roll has had copy, cut and paste since M3: `consume_shortcut(CTRL, Key::C / X / V)`
in its key block, a clipboard of its own (`PianoRollState::clipboard`), and headless tests that
send `Event::Key { key: C, modifiers: CTRL }`. In the running application none of the three ever
fired.

`egui-winit` 0.37.0 (`State::on_keyboard_input`, `src/lib.rs` near line 1129) turns a pressed
Ctrl+X, Ctrl+C or Ctrl+V into `egui::Event::Cut`, `Event::Copy` or `Event::Paste(text)` and
returns without pushing the `Event::Key`, as long as `clipboard_shortcuts` is on, which is the
default of `eframe::NativeOptions` and the app's (`native_options()` in `crates/app/src/ui/mod.rs`).
The same applies to the dedicated Copy/Cut/Paste keys and, on Windows, to Ctrl+Insert,
Shift+Delete and Shift+Insert. Two further facts from the same code:

- `Event::Paste` is sent only when the system clipboard holds non-empty text. With an image and
  no text it sends `Event::PasteImage`; with neither, nothing at all.
- Without a system clipboard (`arboard` failed to start) `egui-winit` keeps copied text in a
  string of its own (`src/clipboard.rs`), so copy then paste inside the app still produce events.

The tests passed because the `Harness` built the key events the window never sends.

## Decision

1. **The roll reads the clipboard events.** Where it already decides that it takes editing keys
   (the pointer over it or it is the key target, no text field focused, `main_window_takes_keys`),
   it takes `Event::Copy`, `Event::Cut`, `Event::Paste(_)` and `Event::PasteImage(_)` out of the
   frame's events, with its other editing keys (Delete, Ctrl+D, Ctrl+A, arrows, Escape), as a list
   in the order they came (`take_key_actions`), and runs each against the lane and the selection
   the ones before it left: a Paste then a Cut in one frame cuts what was pasted, two Pastes paste
   twice (review 6446201736). Whether the roll takes a frame's keys is decided once, at the
   start of the frame's logic, after its F-keys chose the editor and before any reader takes a
   key (`App::decide_editor_keys`, `piano_roll::takes_keys`: the roll is the editor shown, and
   the pointer is over its visible part with no window in front of it, as egui judges a hover,
   or it is the key target). The roll's key block follows that decision. The main window then
   leaves Ctrl+Z, Ctrl+Shift+Z, Ctrl+Y, and any Ctrl+S that comes after one of the roll's edits,
   to it, so they run in that same order. A Ctrl+S before the roll's edits (Copy and Select all
   may come before it: they change nothing a save writes) runs in the frame's logic
   (`take_leading_saves`). The Copy and Select all before it stay with the roll, after the
   frame's pointer edits, as without the Save; only when that Save did open Save As (read after
   it, never predicted: Save As also refuses, for one, while a button is held), whose input fence
   keeps the rest of the frame from the roll, does the main window run them at once (an F7, a Paste and a Ctrl+Z undo the paste;
   a Paste then a Ctrl+S saves it); a Ctrl+S before them is still read in the frame's logic, so
   a Ctrl+S in the frame File › Open… is clicked saves, then Open opens (ADR 0013). Any left to
   the roll that it did not take run at the frame's end (reviews 6446538227, 6446893811,
   6447185166, 6447610521, 6448002854). Each command acts on the pattern, lane and snap grid as
   the ones before it left them (an Undo may select another pattern or restore another meter);
   Undo, Redo and Save need no lane, and a lane command with none to act on is skipped, not the
   end of the frame's commands. While a menu or list is open, Escape and
   the arrows are left to it. The
   key shortcuts for C, X and V are gone, so no path exists that only a test reaches.
2. **The notes stay in the roll's own clipboard.** The text of a paste event is not read: Ctrl+V
   pastes the notes the roll copied last.
3. **Copy and cut also put one line of text on the system clipboard** (`3 notes from rawDAWg`,
   through `Context::copy_text`). It is a description, not the notes; its purpose is that the next
   Ctrl+V arrives as a paste event even if the system clipboard was empty before.
4. **One implementation per action** (`copy_selection`, `cut_selection`, `paste_at`,
   `delete_selection` in `piano_roll.rs`), for the keys now and the right-click menu of slice 4.
   Cut is one `RemoveNotes`; when the history refuses it nothing changes, the clipboard included.
   A paste that would put more notes in the lane than saving allows (`Limits::max_notes_per_lane`)
   is refused before anything changes, since `AddNotes` does not count them. `AddNotes`,
   `RemoveNotes` and `UpdateNotes` check note ids against one index of the lane, so pasting,
   cutting or moving many notes in a long lane stays linear; each refuses an id twice in one
   batch, and checks everything before it changes anything, so a refused command changes nothing
   (no lane made either) and every accepted one has an exact inverse: notes added into a lane
   the pattern did not have take the lane away again when undone (`RemoveLane`, whose inverse
   `InsertLane` puts it back at its place) (reviews 6446538227, 6446893811, 6447185166).
5. **Ctrl+V pastes at the playhead where the roll draws it** (one conversion for both: the
   position in the looping pattern in Pattern mode, the song position in Song mode), and a paste
   ends with a pasted note on screen, judged by the rectangle the note is drawn and pressed in
   against the part of the grid on screen (the editor's scroll area clips a roll taller than it;
   review 6448874705).

## Alternatives

- **`clipboard_shortcuts = false`**, so the keys arrive as keys. Rejected: every `TextEdit` in
  every window then stops answering Ctrl+C/X/V unless the app re-sends them as viewport commands,
  which changes all text entry for the sake of one editor.
- **The notes as text on the system clipboard**, parsed back from the paste event. It would carry
  notes between two running rawDAWg windows, but adds a parser of untrusted text, makes a menu
  Paste wait a frame for the clipboard, and cannot tell when the menu is drawn whether there is
  anything to paste. Not now; nothing in this decision prevents it later.

## Compatibility

No project, file-format, engine or command change. Text fields keep their own clipboard
handling: the roll takes no event while one has the focus. A label whose text is selected does
not copy it while the roll takes the Ctrl+C (the pointer over the roll, or the roll the key
target).

## Accepted limitations

- Ctrl+V does nothing in the roll if the system clipboard was emptied (no text, no image) after
  the copy: the window sends no event. The menu's Paste (slice 4) does not depend on it.
- Copying text in another program after copying notes does not stop Ctrl+V in the roll from
  pasting those notes.
- Notes do not travel between two running rawDAWg windows and do not survive a restart.

## Verification

Headless UI tests in `crates/app/src/ui/tests.rs` inject the events the window sends:
`piano_roll_copies_and_pastes_through_the_clipboard_events_the_window_sends`,
`piano_roll_cuts_through_the_clipboard_event_in_one_undo_step`,
`a_focused_text_field_keeps_its_clipboard_events_from_the_piano_roll`; the earlier
`with_audio_off_the_toolbar_shows_the_playhead_and_paste_goes_into_view` and
`the_editors_take_no_keys_while_a_file_window_holds_the_main_window` now send `Event::Paste` and
`Event::Cut`. Mutation-checked: reading the keys instead of the events, no text on the system
clipboard, a cut that does not fill the clipboard, no text-focus check, an image paste ignored.

That the real windowing layer sends these events for a real keypress is read from its source,
not observed: injected key input reaches no window on the development machine. A manual check
with a real keyboard on Windows and on Ubuntu is an open gate.
