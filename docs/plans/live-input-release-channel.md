# Implementation plan: a release goes to the channel its key was pressed on

Status: implemented on branch `fix/live-input-release-channel` (2026-12-23) · Date: 2026-12-23 · Issue #49 ·
Requirements: IO-01, IO-02; no specification text changes · ADR: 0011, Scope amended (no new decision:
the rule the direct MIDI route already follows now holds for every live input)

## Goal

Hold a key, select another channel, let the key go: the note ends. Before, the release went to the
channel selected by then, and the note on the first channel sounded until **Panic**.

## What existed before

| Input | Where a release went |
|---|---|
| Notes and sustain pedal of a MIDI device, sent by its own thread (`LiveRoute::deliver`) | where the note or pedal went down (PR #43) |
| Piano roll keys and note previews (`audition_on`, `audition_off`) | where the note went |
| Typing keyboard (`App::handle_typing`) | **the channel selected at the release** |
| On-screen piano (`keyboard::show`) | **the channel selected at the release**; none at all while its view was hidden (F6, F7), until it was shown again |
| A MIDI controller the UI kept for MIDI learn or a mapping and did not use (`App::live_timed`) | **the channel selected at that moment**, on the command queue, unknown to the route's pedal memory |

## Scope

Changes: the last three rows. Untouched: the engine, the note stage, the project format, takes, how
`IN` is chosen, and what a key press does (it plays the selected channel).

## Design

1. A key held on the typing keyboard or the on-screen piano is remembered with the channel it was
   pressed on (`HeldKey`), and its release is sent there. This is what the piano roll does already.
2. The on-screen piano's key ends when no mouse button is down, also when the piano is not drawn
   (`keyboard::finish_abandoned`, with the other editors' abandoned gestures).
3. A controller the UI kept and did not use goes to the engine through the live route
   (`LiveRoute::deliver_kept`), not through the command queue: one memory of where a pedal went
   down, whichever thread saw it.

## Invariants

- A note-off is sent to the channel its note-on was sent to, for every live input.
- A sustain pedal pressed on a channel is lifted there, whichever thread saw the press and the lift.
- A key pressed after the switch plays the newly selected channel; a key still held does not move.
- Each key press gets one release.

## Failure model

The channel selected with a key or pedal down (by the rack, a new channel, a duplicate); the channel
deleted with a key down (its release finds no channel and is ignored); focus lost, typing keys
switched off or audio restarted with a key down; the piano hidden with the button down.

## Accepted limitations

- Pitch bend, mod wheel, pressure and other controllers go to the channel selected when they arrive.
  A wheel held off centre while **IN** changes leaves the first channel bent until the wheel moves
  there again. Whether a wheel should follow its notes or the selection is a product decision.
- MIDI learn takes the next controller, whatever it is: a pedal lifted while learn waits is learned,
  not played, so the pedal stays down where it was (as before).

## Verification

UI tests that play the real engine through the app's own input handling and listen
(`crates/app/src/ui/tests.rs`), each failing before the change (2026-12-23: the note still sounded, at an RMS
of 0.08 to 0.09, more than 8 s after its key or pedal was up).

| Test | What it plays |
|---|---|
| `a_typed_note_ends_when_its_key_is_let_go_after_another_channel_is_selected` | a key let go after the rack's **IN** was clicked on another channel; a key pressed after it, which plays the new channel; focus lost; the channel deleted with the key down, then Undo |
| `a_typed_note_a_midi_pedal_holds_ends_with_the_pedal_after_another_channel_is_selected` | a typed note held by a MIDI pedal |
| `a_pedal_the_ui_played_and_one_the_device_played_lift_where_they_went_down` | the pedal pressed and lifted through the UI and the device's thread, all four ways |
| `an_on_screen_piano_note_ends_when_the_button_is_let_go_whatever_is_selected_or_shown` | the piano hidden or not, another channel selected or not |

Mutations, each alone, all caught: a typed key's release to the selected channel; the piano's
release to the selected channel; a press always playing the first channel; focus loss forgetting the
keys without a release; no sweep for a hidden piano; a kept controller sent by command; the route
not lifting a pedal on other channels.

Not run: a real keyboard and pedal (MIDI-01), a desktop (GUI-01).
