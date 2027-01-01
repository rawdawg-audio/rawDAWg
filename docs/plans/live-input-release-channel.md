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

Changes: the last three rows. Untouched: the engine (but for late
controllers, design 9), the note stage, the project format, takes, how
`IN` is chosen, and what a key press does (it plays the selected channel).

## Design

1. A key held on the typing keyboard or the on-screen piano is remembered with the channel it was
   pressed on (`HeldKey`), and its release is sent there. This is what the piano roll does already.
2. The on-screen piano's key ends when no mouse button is down, also when the piano is not drawn
   (`keyboard::finish_abandoned`, with the other editors' abandoned gestures).
3. A controller the UI kept and did not use goes to the engine through the live route
   (`LiveRoute::deliver_kept`), not through the command queue: one memory of where a pedal went
   down, whichever thread saw it.
4. A controller has one way at a time (review of 2026-12-26). While the UI still has a message of
   it, the device's next messages of that controller follow it through the UI, also once the route
   could send them itself (`RouteState::with_ui`). The UI says when it
   has used a message or sent it back, under the lock the device's thread decides with. A message
   that does not arrive there after all is given up at the device's next event.
   When the queue to the UI has no room, nothing is left to it (review of 2026-12-27): the route sends
   the message itself, at once, and the messages of that controller the UI still has are older, so
   they are not played when they come back (`WithUi::outdated`). Only a message a mapping uses is
   dropped then: it moves a control on the screen and plays nothing. Data increment and decrement
   (CC 96, 97) are steps: a later one does not replace the ones before it.
   Reset All Controllers (CC 121) never goes through the UI, unless a mapping uses it (review of
   2026-12-28): it acts on many controllers and the pitch bend, so no message of one controller
   stands for it, and played late it would undo what came after it. The route sends it at once, and
   what the UI still has of the controllers it resets (MIDI RP-015: 1, 11, 64 to 67, 98 to 101) is
   older and not played. MIDI learn does not take it: it is no control to turn.
5. Both ways share one order of stream frames per device (`RouteState::last_frames`): what the UI
   places late is not overtaken by what the device's thread places after it.
6. Devices that play one MIDI channel of an instrument share its pedal, wheels and the rest (ADR 0012), so
   the order holds between them too (review 6526475273). What the route sends straight to an
   instrument outdates what the UI still has of that controller, or of those a reset puts back, for the
   same rack channel and MIDI channel, whichever device it is from; other rack and MIDI channels keep
   theirs. It is also rendered after the last message of that controller there, whichever device sent
   that (each device is placed with a delay of its own), and after what came back from the UI before it
   (`RouteState::sent_frames`).
   A message goes to the rack channel that was selected when it was played, also when it comes back
   later (`WithUi::rack`). A pedal-up lifts the presses before it (`Pedal::order`), and an outdated one
   still lifts its device's pedal wherever nothing newer moved it.
   The last message says where the pedal is, but a pedal-up also ends the notes the pedal held, which a
   press after it does not (review 6574531672). So before a press of a hold pedal (CC 64, 66, 69) goes to
   an instrument, the route lifts the pedal there when the UI still has an older pedal-up that is to lift
   it (`LiveRoute::waiting_lifts`), whichever device each is from. That one then lifts nothing there any
   more. One that something newer replaced is over.
   A pedal-up that a mapping uses turns its knob and does not play, but the pedal is up all the same. So
   the route lifts, the moment it comes in, what that device holds down (`Way::HeldOnly`): a pedal that
   went down before there was a mapping. Whether the mapping is still there when the UI comes to the
   message, or when another device's press takes its place, then makes no difference (review 6577347832:
   it was asked when the message came in, used when a press came, and could be untrue by the time the UI
   looked). The message remembers whether that lifted the pedal of its own rack channel
   (`Waiting::lifted`). When it comes back because no mapping has it any more, it does not play there a
   second time: the song may have put the pedal down in between (review 6578706743). It still lifts a
   press of its device from before it that went down since, and it plays when nothing of it had gone out
   (nothing was held there, or the queue was full). A pedal that a press lifted for a waiting pedal-up is
   lifted for good too, also when that press then finds no room.
   With the engine's queue nearly full, a part of this can go out and the rest not. Only what the engine
   took counts (review 6580571299). A pedal-up that reached its own rack channel and not the next one has
   lifted the pedal there, and the other ones stay to be lifted (`RouteState::pedals`), when the message
   comes back or with the device's next pedal-up. The lift before a press counts as the newest pedal-up it
   stands for (`LiveRoute::lifted_for`), not as the press: another device's press from between the two is
   played when the press itself was refused. A press that was refused is not remembered as down, or letting
   go of it would lift a pedal that another device put down there.
7. A pedal (CC 64, 66 or 69) can be down on several rack channels, and each has its own newest message (review
   6569786971). A pedal-up or a reset lifts it on all of them, so it outdates the presses the UI still
   has for any; a press goes down on one, and outdates what the UI has for that one only. Each held
   pedal remembers when another device moved it there (`Pedal::moved`): a pedal-up from before that
   leaves it to that device.
8. What is older and newer is told by one number (review 6571584108). Each device has a queue to the UI
   of its own, so what two devices left to the UI can come back in either order. The route numbers
   every message under its lock, and a message keeps its number on its way through the UI
   (`WithUi::messages`). When one comes back and plays, it outdates what the UI still has from before it,
   of other devices too; the ones from after it stay. The UI also gets the events of all devices in the
   order they arrived (`MidiInputManager::poll`), so MIDI learn takes the first control moved and a
   mapped parameter ends on the last one. A device can send while the queues are drained, so only the
   number is relied on for what is played.
9. When messages come to the engine after their frames have passed (its thread was held up), they all go
   to the start of the block. There the engine keeps the late controllers of an instrument's MIDI
   channel in the order they came in, where the sort of a frame's events would go by device. That moves
   some of them, and what is moved can end up on or after the frame of the next one, which is in time.
   So a controller asked for after a moved one follows it, however it was moved: late, or behind other
   events of its device (`Engine::after_moved_controls`, review 6572903117). One that found no room in
   its block is put off to the next one, and so are those asked for after it for the same place, from any
   device (`follows_put_off`). One asked for before it plays at its frame, though it came in after it:
   what follows that one, such as the end of a note that a pedal is to hold, does not wait either (review
   6574112973). Events that nothing moved go by their frames, as before.

## Invariants

- A note-off is sent to the channel its note-on was sent to, for every live input.
- A hold pedal pressed on a channel is lifted there, whichever thread saw the press and the lift,
  whatever was sent to another rack channel in between, and also when a mapping made meanwhile uses the
  lift.
- One pedal-up lifts the pedal of an instrument once, however many ways it comes. (Again only for an older
  press of its device that reached the instrument after the first time.)
- A message that the engine's queue refused replaces no message of another device, and holds or lifts no
  pedal.
- A key pressed after the switch plays the newly selected channel; a key still held does not move.
- Each key press gets one release.
- Two messages of one controller of a device reach the engine in the order the device sent them,
  whichever way each went, or the older one is left out.
- Nothing that came through the UI undoes what any device sent the same instrument, on the same MIDI
  channel, after it.
- However the messages of several devices for one instrument's pedal or controller reach the engine, the
  last one played is the one that stands.
- A press of a hold pedal does not take the place of a pedal-up played before it: what that one ends is
  ended first.
- A Reset All Controllers that plays reaches the engine in its place among everything its device
  sends straight there, and nothing it resets is played after it from before it.
- The last message of a controller that plays always reaches the engine, or its device is cancelled
  there (ADR 0011): no queue drops a pedal-up without a word.

## Failure model

The channel selected with a key or pedal down (by the rack, a new channel, a duplicate); the channel
deleted with a key down (its release finds no channel and is ignored); focus lost, typing keys
switched off or audio restarted with a key down; the piano hidden with the button down; MIDI learn
ending, or a mapping made or removed, while a pedal is down or its message is on its way through the UI; that message lost; the queue to the UI full, before, between or after
the messages of a pedal.

## Accepted limitations

- Pitch bend, mod wheel, pressure and other controllers go to the channel selected when they arrive.
  A wheel held off centre while **IN** changes leaves the first channel bent until the wheel moves
  there again. Whether a wheel should follow its notes or the selection is a product decision.
- Notes do not wait for a controller that is on its way through the UI (a frame): a pedal pressed
  while MIDI learn waits holds the notes let go after the UI has sent it on.
- A parameter message sent as several controllers (CC 98 to 101, then 6, 38, 96 or 97) keeps the
  order of each controller, not of the group, while MIDI learn has a part of it with the UI.
- A parameter mapped to the same controller of two devices ends on the older value when both move it
  within one drain of their queues (microseconds) and the older one is read later.
- Pitch bend and pressure of two devices on one MIDI channel go by their frames alone.
- More than 64 controllers moved in one block are no longer told apart by instrument and MIDI channel: one
  that nothing holds back may then play a little later in the block, or in the next one.
- Only controllers wait for a controller. One that is moved, or put off because an earlier one was, can
  come after the key release of another device that was asked for after it: by some frames, or by up to a
  block when a device sent more than a block holds. And one that is put off after a later one of another
  device was placed comes after it.
- What a device sends after its own cancellation waits for an older All Notes Off of every device
  (ADR 0011). Another device's controller does not wait for that.
- MIDI learn takes the next controller, whatever it is (but no reset): a pedal lifted while learn waits is learned,
  not played, so the pedal stays down where it was (as before), until the next pedal-up, or the next press
  there if learn has not taken it yet by then.

## Verification

UI tests that play the real engine through the app's own input handling and listen
(`crates/app/src/ui/tests.rs`), each failing before the change (2026-12-23: the note still sounded, at an RMS
of 0.08 to 0.09, more than 8 s after its key or pedal was up).

| Test | What it plays |
|---|---|
| `a_typed_note_ends_when_its_key_is_let_go_after_another_channel_is_selected` | a key let go after the rack's **IN** was clicked on another channel; a key pressed after it, which plays the new channel; focus lost; the channel deleted with the key down, then Undo |
| `a_typed_note_a_midi_pedal_holds_ends_with_the_pedal_after_another_channel_is_selected` | a typed note held by a MIDI pedal |
| `a_pedal_the_ui_played_and_one_the_device_played_lift_where_they_went_down` | the pedal pressed and lifted through the UI and the device's thread, all four ways |
| `a_pedal_pressed_as_midi_learn_ends_is_lifted_when_it_comes_up` | a pedal down left to the UI, learn ended, the pedal up before the UI came to the down; a mapping removed; a message lost |
| `live_route.rs`: `a_pedal_up_never_overtakes_the_pedal_down_that_the_ui_still_has` | the same on the route; what does not wait |
| `live_route.rs`: `a_reset_of_all_controllers_never_waits_and_only_what_it_resets_is_outdated` | the reviewer's order (bend, reset, pedal without room), with and without room for the reset; what the UI has when a reset comes; steps; a mapped reset |
| `live_route.rs`: `what_one_device_sends_an_instrument_outdates_what_the_ui_has_for_it_of_another` | the reviewer's order with two devices, for a reset and a pedal-up; another MIDI channel, another rack channel and a later press keep their pedal; a pedal-up on a channel selected before |
| `live_route.rs`: `what_another_device_sends_is_rendered_after_what_came_back_from_the_ui_before_it` | the press comes back first, and is placed later than the reset; a press sent straight there by a device with a longer delay, then another's pedal-up or reset |
| `live_route.rs`: `a_pedal_message_the_ui_kept_goes_where_it_was_played` | another channel selected between press and lift, with the UI, without room, and with another device's press |
| `live_route.rs`: `a_pedal_on_one_rack_channel_says_nothing_about_another` | the reviewer's order: a pedal-up for one rack channel with the UI, the next press on another without room; a press with the UI instead; another device's pedal on the first one, before the pedal-up and after it |
| `live_route.rs`: `a_pedal_that_goes_down_ends_what_an_older_pedal_up_the_ui_still_has_is_to_end` | the reviewer's order: the old note ends while a fresh one is held, by the key and then by the new pedal; the press straight there, back from the UI first, of the same device without room, with another rack channel selected for the pedal-up, behind a late key-up; the three hold pedals; twelve orders in which the pedal comes up once or not at all |
| `live_route.rs`: `a_pedal_up_that_a_mapping_had_lifts_the_pedal_once`, `a_pedal_up_the_ui_has_is_over_once_a_press_lifted_the_pedal_for_it` | the reviewer's order: a mapped pedal-up of A that lifts, the song's own press and note, the mapping gone, the pedal-up back; the same with nothing held, with no room in the queue, and with an older press that goes down after the lift; a press of B that lifts for A's and is dropped itself |
| `live_route.rs`: `a_pedal_up_comes_back_for_the_rack_channels_it_did_not_reach` | the pedal held on two rack channels, in either order, and a mapped pedal-up with room for none, one and both lifts; the mapping gone and the message back: each rack channel once; the same straight from the device, lifted with its next pedal-up |
| `live_route.rs`: `a_press_that_finds_no_room_replaces_nothing` | the reviewer's order: A's pedal-up, then C's press with the UI, and B's press with room for nothing, for the lift only, and for both; A's played on the same rack channel or another; then B lets go elsewhere, and C's pedal stays down |
| `live_route.rs`: `a_pedal_comes_up_when_it_is_let_go_whatever_becomes_of_the_mapping_that_has_the_message` | the reviewer's order: a mapped pedal-up of A, B's press, with the mapping gone before the press, after it or not at all, no room on the way to the UI, another rack channel selected; the old note ends, the new one is held; the three hold pedals; a mapped reset and a mapped press lift nothing |
| `live_route.rs`: `every_hold_pedal_comes_up_where_it_went_down` | CC 64, 66 and 69 held on one rack channel, lifted with another selected: straight there, through the UI, by a reset; a press that the UI has, lifted before it comes back; each pedal on its own |
| `live_route.rs`: `what_two_devices_left_to_the_ui_counts_in_the_order_it_was_played` | the reviewer's order: three pedal messages of two devices, all with the UI, back in every order the queues allow, with times that say nothing or the opposite; the pedal held before or not, on another rack channel too |
| `the_pedals_of_two_keyboards_count_in_the_order_they_were_played_whichever_the_window_hears_first` | the same through the app's own drain, between MIDI learn's knob and the next frame, with either device first |
| `midi/input.rs`: `the_events_of_several_devices_come_in_the_order_they_were_played` | three devices with clocks of their own; the end of an unplugged one after its last event |
| `engine.rs`: `late_controllers_of_several_devices_keep_the_order_they_came_in` | design 9; messages in time after late ones, two and three in a row, each moved by the one before; moved by other events of the device; messages in time go by their frames; another MIDI channel; more than a block of them |
| `engine.rs`: `a_controller_waits_for_those_put_off_on_however_many_channels` | five instruments on 16 MIDI channels, a full block |
| `engine.rs`: `controllers_move_no_further_than_their_order_needs` | the offsets the recorder reports: another MIDI channel stays at its frame; one asked for between two moved ones, in either order of arrival, follows only the earlier; a full block moves nothing in the next |
| `engine.rs`: `what_a_device_sends_after_a_controller_that_was_put_off_does_not_overtake_it` | a pedal put off (no room, and behind another device's), then a key up of the same device |
| `engine.rs`: `a_controller_asked_for_before_one_that_was_put_off_plays_at_its_frame` | one put off: those asked for before it play at their offset, at the same or after it wait; several put off; 70 places at once; a pedal of a second device and the key release of a third |
| `midi_learn_waits_for_a_control_and_a_reset_of_all_controllers_is_played` | a connected device, MIDI learn on |
| `a_pedal_that_comes_up_with_the_way_to_the_ui_full_is_lifted` | a connected device, the real queue filled to its last place by a mapped fader |
| `live_route.rs`: `a_controller_the_ui_has_no_room_for_is_sent_at_once_and_outdates_what_the_ui_has` | the same on the route, with MIDI learn on or over; a mapped controller |
| `midi/input.rs`: `the_tap_is_told_when_the_coordinator_cannot_get_the_event` | what the device's thread says about room is what happens |
| `live_route.rs`: `what_the_ui_placed_late_is_not_overtaken_by_the_devices_next_event` | one order of frames |
| `live_route.rs`: `a_controller_message_lost_on_its_way_to_the_ui_is_not_waited_for` | a message that does not arrive; the device ended |
| `an_on_screen_piano_note_ends_when_the_button_is_let_go_whatever_is_selected_or_shown` | the piano hidden or not, another channel selected or not |

Mutations, each alone, all caught: a typed key's release to the selected channel; the piano's
release to the selected channel; a press always playing the first channel; focus loss forgetting the
keys without a release; no sweep for a hidden piano; a kept controller sent by command; the route
not lifting a pedal on other channels.

For the review of 2026-12-26, 14 more, all caught: no waiting; CC 121 not counted as the pedal's;
other mode messages, controllers or MIDI channels waiting too; two messages counted as one; a message
sent back, used, lost, or left by an ended device waited for on; frames of its own for each way, or
kept over to the next engine.

For the review of 2026-12-27, 6 mutations, all caught.

For the review of 2026-12-28, 11 mutations, all caught.

For review 6526475273 (devices that share an instrument), 15 mutations, all caught, one of them only after
a case was added (a press after a pedal-up that comes back late).

For review 6569786971 (a pedal on another rack channel), 6 mutations, all caught, two of them only after
cases were added.

For review 6571584108 (messages of two devices that come back in another order), 18 mutations, all caught,
three of them only after cases were added (what a newer message outdated stays so, late controllers on
another MIDI channel and in the block before).

For review 6572903117 (a message in time that a late one moved), 17 mutations, all caught, six of them only
after the last two tests above were added (what a device sends after a message that was put off; messages
moved further than their order needs).

For review 6574112973 (a message asked for before one that was put off), 10 mutations, all caught, one of
them only after a case was added (another MIDI channel or instrument).

For review 6574531672 (a pedal-up before a press), 16 mutations, all caught, two of them only after cases
were added (a key-up placed after the press, a sostenuto of the same device without room).

For review 6577347832 (a mapping that goes while it has a pedal-up), 13 mutations, all caught, two of them only
after cases were added (another pedal of the same device; a press the UI has, lifted before it comes back).

For review 6578706743 (that pedal-up played a second time), 6 mutations, all caught.

For review 6580571299 (only a part of it found room), 9 mutations, all caught.

Not run: a real keyboard and pedal (MIDI-01), a desktop (GUI-01).
