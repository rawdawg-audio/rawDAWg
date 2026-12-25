# Implementation plan: a finished recording is never dropped

Status: implemented on branch `fix/lost-recordings` (2026-12-24) · Issues #203, #204, #268 ·
Requirements: IO-03, IO-04; no specification text changes · No ADR: no new decision (recording and
project persistence stay exclusive; the project stays the owner of what goes into it)

## Goal

Stop puts what was recorded into the project. Before, the take was taken out of the app's state,
applied as one edit, and reported as recorded whether or not the project had accepted that edit. For
audio, the take's files were deleted as well.

## Scope

Changes: what happens between the end of a take and its place in the project, for audio and MIDI;
which kept takes the next open offers. Untouched: the engine, the recorder, the capture writer's file
format, the alignment of takes, the project format.

## Design

1. A take that ended goes into a queue (`RecordState::finished`) and leaves it when it is placed
   (`App::place_finished_takes`: when a take ends, every UI frame, and before anything asks whether a
   recording session is on).
2. While another edit's drag is open the takes wait. The quantize preview can stay open for as long
   as the user likes, so it steps aside instead: its notes go back, the take goes in, and the dialog
   previews again on its next frame.
3. The edit is made from the project as it is then: a new track, channel or pattern where the take's
   own was deleted; the pattern as long again as it was recorded at when notes lie past its end.
4. An audio take's files are deleted only after the project accepted the clip. A take whose files are
   still there was not placed: the next open offers it on the "Recovered" track, finished or not.
5. A never-saved project's working folder is not deleted while such a take is in it, and recovering
   that project after a crash recovers its take too.
6. A track that is gone is no longer armed.

## Invariants

- The status line says "Recorded" only for a take that is in the project.
- An audio take's WAV is deleted only once the project has its clip.
- Save, Save As, Open, New and Close wait while a finished take is not in the project yet.
- A take goes in as one undo step, and never among the notes of a pattern or channel it was not
  recorded on.

## Failure model

The track, channel or pattern deleted, or the pattern shortened, while recording; another project
opened with a track armed; a drag or the quantize preview open when the take ends; the take's file
cannot be imported into the project's folder; a crash after the take ended and before it was placed;
a never-saved project saved, closed or replaced while its working folder holds a take that could not
be placed; a crash while recording into a never-saved project.

## Accepted limitations

- A MIDI take waiting for a drag to end is in memory only: a crash in that time loses it, as a crash
  during the recording does.
- An audio take that cannot be imported is tried again on the next open, not in the same session.
- Takes that fail while they are written (#162) and takes over 4 GiB (#165) are separate issues.

## Verification

UI tests that drive the real app (`crates/app/src/ui/tests.rs`); audio takes go through the real
capture writer, fed by a mock input.

| Test | What it covers |
|---|---|
| `an_audio_take_whose_track_was_deleted_goes_on_a_new_track` | design 3 and 6 |
| `takes_that_end_during_a_drag_go_in_when_it_ends` | the wait, New refused meanwhile, a refused take kept |
| `an_audio_take_that_cannot_be_imported_is_kept_and_offered_on_the_next_open` | design 4 |
| `save_as_leaves_a_never_saved_projects_folder_that_still_holds_a_recording` | the only copy is not deleted |
| `a_never_saved_projects_recording_outlives_new_and_comes_back_with_its_recovery` | the same for New; a recovered never-saved project brings its recording back |
| `an_unfinished_recording_without_audio_adds_no_track_on_open` | #268 |
| `a_midi_take_goes_in_while_the_quantize_preview_is_on` | the preview steps aside, comes back, and Cancel restores the notes |
| `a_midi_take_past_the_end_of_a_shortened_pattern_makes_it_long_enough_again` | length, and one Undo |
| `a_midi_take_whose_channel_or_pattern_was_deleted_gets_a_new_one` | both modes |

Mutations, each alone, all 16 caught: the arm kept for a deleted track; no new track; a refused audio
take reported and deleted; no wait for a drag; no retry each frame; the session over while a take
waits; the preview left open; the pattern not made longer; the channel not checked; the notes sent to
another pattern; finished takes not offered on open; the working folder deleted with a take in it;
every recovery counted as placed; an empty "Recovered" track; the folder deleted by New; no take
recovered with a never-saved project.

Not run: a recording from a real input device or MIDI keyboard (HW-01, MIDI-01, E2E-03).
