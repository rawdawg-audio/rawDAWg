# Implementation plan — Velocity adjustment for each MIDI input device

Status: slices 1–4 implemented on branch `feat/midi-input-velocity` (ADR 0023), owner decisions
at their defaults, then 1 and 4 changed by review 6471695056, and the matching by reviews 6475065674, 6475447260, 6476304316, 6476643712 and 6477385209 (2026-12-23) · Date: 2026-12-22 · Issue:
[rawdawg-audio/rawDAWg#94](https://github.com/rawdawg-audio/rawDAWg/issues/94) · Requirements:
IO-01 (physical MIDI controllers: velocity), IO-03 (live note recording); one clause added to
`docs/UI_UX.md` §"Settings > MIDI" (owner decision 3) · ADR:
`docs/adr/0023-midi-input-velocity.md` (where the adjustment happens, its arithmetic, and what
identifies a device in the preferences) · Branch: `feat/midi-input-velocity`, from `main`

## Goal

A keyboard that sends low velocities plays as loud, as bright and on the same sample layers as
one that does not. In **Settings › MIDI input** each enabled device has a **velocity multiplier**
(0.25×–4.00×, default 1.00×), an optional **fixed velocity** (1–127), a **monitor** of the last
note's raw and adjusted velocity, and **Reset**. The adjustment is part of what the device
"sent": everything after the input (the instrument, a hosted plugin, a take, the key display)
gets the adjusted note, once.

## What exists today

| Piece | Where | State |
|---|---|---|
| A device's own thread parses its bytes, offers each event to the tap (the direct route to the engine, ADR 0011) and queues the same event for the UI | `DeviceThread::receive`, `crates/midi/src/input.rs:43` | **the ingress point**: one place every hardware event passes, before any routing |
| A note-on's velocity is `d2 / 127` as `f32`; a note-on of velocity 0 is already a note-off | `MidiParser::feed`, `crates/midi/src/parser.rs:109` | unchanged; the adjustment only ever sees real note-ons |
| A note-off carries no velocity (`EventKind::NoteOff { note_id, pitch }`) | `crates/types` | unchanged: there is nothing to adjust on a release |
| The recorder gets the engine's echo of what played | ADR 0011, `crates/audio-engine/src/record.rs` | unchanged: a take holds what the device "sent" after adjustment |
| Hosted plugins get the event's velocity as it is (CLAP note `f64`, CLAP MIDI `round(v × 127)` clamped to 1–127, VST3 `f32`) | `crates/plugin-host/src/clap.rs:934–958`, `vst3.rs:1691` | unchanged: `k / 127` arrives as `k` in all three |
| Typing keys and the on-screen piano use the toolbar's **Vel** | `crates/app/src/ui/mod.rs:1630`, `keyboard.rs:81` | untouched; they never pass a device thread |
| Settings lists devices with a tick, a state and a message count | `crates/app/src/ui/settings.rs:283–329` | gains one row of controls per enabled device |
| Preferences keep the enabled devices by midir id (`midi_enabled`) | `crates/app/src/prefs.rs` | gains `midi_velocity`; old files still load |
| midir's id on Linux is the ALSA address (`"24:0"`), and its port name ends in it (`"microKEY2:microKEY2 MIDI 1 24:0"`, `midir-0.11.2/src/backend/alsa/mod.rs:51`, `:148`); on Windows the id is the device interface path and the name the product name | midir 0.11.2 | **neither is a stable key as it is**: ALSA gives the address by plug order. See "What identifies a device" |
| `MidiInputManager` has no devices without a MIDI backend, so no headless test can list one | `crates/midi/src/input.rs` | gains a test-only device that runs the real `DeviceThread` |

## Design

### Where: on the device's thread, between the parser and the tap (ADR 0023)

`DeviceThread` gets an `Arc<VelocityCell>`. In `receive`, each parsed `EventKind::NoteOn` has its
velocity replaced before the event is built; the tap and the UI's queue then get that one event,
as today. No other code reads the setting: the route, the engine, the recorder, the adapters and
the UI's fallback path (`live_timed`) cannot apply it again because they never see it.

Rejected: in the tap (`live_route.rs`: the UI's queue and the no-tap path would carry the raw
note); in the engine per source (audio-thread work, and the engine does not know devices by
name); at playback of a take (the issue asks that takes hold the adjusted value); in the parser
(the issue asks for "after parsing", and the parser decides note-on versus note-off first).

### The arithmetic (new `crates/midi/src/velocity.rs`)

- `VelocityAdjust { multiplier_pct: u16, fixed: Option<NonZeroU8> }`: the multiplier in
  hundredths (25–400), the fixed velocity 1–127. `VelocityAdjust::new(multiplier: f32, fixed:
  Option<u8>)` is the only way in and makes any input valid: a non-finite multiplier is 1.00,
  others are rounded to 0.01 and clamped to 0.25–4.00; a fixed velocity of 0 is "off", above 127
  is 127.
- `apply(raw: u8) -> u8`, on MIDI's 1–127: the fixed velocity if set, else
  `clamp((raw × pct + 50) / 100, 1, 127)` in integers (nearest, halves up). 40 at 2.00× is 80;
  100 at 2.00× is 127; 1 at 0.25× is 1, never 0.
- In `receive`: `raw = round(velocity × 127)` (exact: the parser made it from an integer),
  `adjusted = apply(raw)`; when `adjusted == raw` the event is left as the parser made it, else
  its velocity is `adjusted / 127` (the parser's own expression).
- `VelocityCell { setting: AtomicU32, last: AtomicU32 }`: the setting packed in one word, so a
  note reads the multiplier and the fixed velocity together; `last` holds the last note's raw and
  adjusted velocity for the monitor (0 until a note arrives). The UI stores, the device thread
  loads: no lock, no reconnect, effective from the next note-on.

### What identifies a device (ADR 0023; owner decision 1)

A **device key**: the port name without the ALSA address at its end (Linux only;
`"microKEY2:microKEY2 MIDI 1 24:0"` → `"microKEY2:microKEY2 MIDI 1"`), the port name itself on
Windows. `MidiInputManager` keeps one cell per key (`HashMap<String, Arc<VelocityCell>>`, made on
demand) and hands it to every `DeviceThread` it opens for a device of that key, so the setting
outlives disable/enable, unplug/replug and an audio restart, and exists before the device is
first seen. `MidiDeviceInfo` gains `key`. New methods: `set_velocity(key, VelocityAdjust)`,
`velocity(key)`, `last_velocity(key) -> Option<(u8, u8)>`.

Why not midir's id, which `midi_enabled` uses: on Linux it is the ALSA address, so a keyboard
plugged in after another device would lose its setting, and a different device arriving at that
address would inherit it (a 4× multiplier on the wrong keyboard). The velocity response belongs
to the controller model, which is what the name says. Cost: two devices with the same name share
one setting (accepted limitation 1).

### Preferences

`Preferences::midi_velocity: BTreeMap<String, MidiVelocityPref>` (`#[serde(default)]`), keyed by
device key, `MidiVelocityPref { multiplier: f32, fixed: Option<i64> }` with defaults for both
fields (the wide integer, so a fixed velocity of 300 does not make the whole file unreadable). Only non-default settings are stored; Reset removes the entry. At startup
(`crates/app/src/ui/mod.rs:535`) every entry goes through `VelocityAdjust::new` into
`midi.set_velocity` before the devices are enabled. Nothing is stored in the project.

### Settings › MIDI input

Under each **enabled** device, one indented row:

`Velocity [slider 0.25×–4.00×]   ☐ Fixed [100]   Last note 40 → 80   [Reset]`

- The slider is logarithmic (1.00× in the middle), two decimals, with egui's numeric entry
  (`rawdawg_ui::params::slider`). While **Fixed** is ticked it is disabled and its hover text
  says the fixed velocity replaces it. Ticking Fixed starts at 100.
- **Last note** shows `—` until the device plays, then `raw → adjusted` in secondary text.
- **Reset** is enabled only when the setting is not the default; it restores 1.00× and no fixed
  velocity.
- A change applies at once (the next note). Preferences are saved when the gesture ends (pointer
  released, value typed, box ticked, Reset), not on every frame of a drag.
- Each control's accessible name carries the device's name ("Velocity multiplier, microKEY2"),
  for screen readers and for the headless tests.
- A device that is not ticked shows no row; its saved setting is kept.
- Settings scrolls and stays within the main window: each device's row makes it taller, and on a
  1024×720 window two devices pushed the plugin folders off the screen (found in a screenshot
  during implementation).
- The toolbar **Vel** hover text says it is for the typing keys and the on-screen piano, and
  points to Settings for a MIDI keyboard.

### A device for headless tests

`crates/midi` gets a `test-util` feature (enabled only from `crates/app`'s dev-dependencies and
the crate's own tests): `MidiInputManager::add_test_device(id, name) -> TestDevice`, listed as
enabled and connected, and `TestDevice::send(timestamp_us, bytes)`, which runs the real
`DeviceThread::receive` (real parser, cell, tap and queue). Only midir's callback is replaced.
`open_port` and the test device build their thread with one shared function, so the test cannot
wire the cell differently from the real path.

## Scope

Changes: `crates/midi` (`velocity.rs`, `input.rs`, the feature), `crates/app` (`prefs.rs`,
`ui/mod.rs` startup and toolbar hover text, `ui/settings.rs`, tests), `docs/USER_GUIDE.md`,
`docs/UI_UX.md` (one clause), ADR 0023, `docs/verification/requirements.md`, `PROGRESS.md`.

Untouched: the parser, `live_route.rs`, the engine and everything on the audio thread, the
recorder, the plugin adapters, the exported CLAP/VST3 plugins (their notes come from the host),
the project format, existing piano-roll notes, MIDI file import and export, the typing keyboard
and on-screen piano, MIDI learn and controller mappings, pressure, bend and controllers.

## Invariants

1. **Once.** Every note-on of a hardware device is adjusted exactly once, on its device thread,
   before the tap and before the UI's queue. The engine, the recorder, the display and the UI's
   fallback path get the same event.
2. **Only the velocity of a note-on changes.** The kind, note id, pitch, MIDI channel, source,
   time, order and number of events are as the parser made them. A note-on of velocity 0 stays a
   note-off; note-offs, controllers, bend and pressure are bit-identical. (So nothing ADR 0011
   must hold is touched: order, releases, no stuck note.)
3. **Always a valid note-on.** The adjusted velocity is 1–127 (`1/127`–`1.0`): never 0, never
   above full.
4. **The default changes nothing.** At 1.00× with no fixed velocity every event is bit-identical
   to today's.
5. **The arithmetic is exact.** `clamp(round(raw × m), 1, 127)` with `m` in hundredths, halves
   up; a fixed velocity replaces the result whatever the multiplier.
6. **One setting per note, live.** A note reads the multiplier and the fixed velocity together; a
   change applies from the device's next note-on, without reopening the device, while playing or
   recording. Notes already held are not affected (their release carries no velocity).
7. **Per device.** A device's setting changes only that device's notes.
8. **Kept.** A setting is in the preferences by device key: it survives a restart, disable and
   enable, unplug and replug. Preferences written before this change load with defaults.
9. **A take holds the adjusted velocity and plays it back as it is.** Playback never passes the
   device thread.

## Failure model

| Failure | Behaviour |
|---|---|
| Preferences hold a multiplier or fixed velocity out of range (hand-edited, a later version) | made valid by `VelocityAdjust::new`; never a panic, never velocity 0 |
| Preferences from before this change; this version's file read by an older one | defaults; the older version ignores the field (and drops it when it saves) |
| The setting changes while keys are held, during playback or a take | held notes end normally; the next note-on uses the new setting |
| The device is unplugged and comes back, is disabled and enabled, or audio restarts | the same cell: the setting and the monitor continue |
| The device is not connected at startup | its setting waits in the manager and applies when it is enabled |
| No MIDI backend (headless, WSL) | the section is as today; nothing to adjust |
| The UI is stalled or its queue overflows | notes are adjusted on the device thread regardless; the monitor is an atomic, not the queue |
| Preferences cannot be saved | logged as today; the setting holds for the session |
| A flood of notes | the adjustment is a few integer operations and two atomic accesses: no allocation, no lock |

## Accepted limitations

1. Two devices with the same name (two units of one model on Linux) share one setting and one
   monitor.
2. A device the system renames (Windows numbering a second unit, a firmware update) starts at the
   default; its old entry stays in the preferences, unused.
3. A take stores velocities of at least 0.01 (`record.rs:277`, as before this change), slightly
   above MIDI velocity 1 (0.0079). A multiplier below 1 makes velocity 1 more common; such a note
   replays 0.002 louder than it was played.
4. The multiplier is linear: it lifts or lowers every velocity and saturates at 127. Curve shapes
   are out of scope (issue #94).
5. Release velocity, polyphonic and channel pressure are not adjusted (rawDAWg keeps no release
   velocity today).
6. Enabling a device is still by midir id (`midi_enabled`): on Linux a device that returns at
   another ALSA address must be ticked again (as before); its velocity setting is there when it
   is. MIDI-learn mappings still match the full port name. Neither is changed here.
7. Not verified with hardware on the development machine (no MIDI under WSL): gate MIDI-01.

## Amended by reviews 6471695056, 6475065674, 6475447260, 6476304316, 6476643712 and 6477385209 (2026-12-23)

Where this section differs from the rest of the plan, this section holds.

- **Identity** (was: one setting for each name; owner decision 1, limitation 1). Each port has its
  own live setting and monitor; what is kept belongs to one unit, matched as ADR 0023 point 4
  says, and the user is asked when several could be meant. `MidiDeviceInfo::key` is gone; the
  manager's methods take the port id. Preferences: a list of `{ name, port, multiplier, fixed }`.
  Settings gains the question, in place of the controls, and **Forget** for settings not in use.
- **Takes** (was: a 0.01 floor; owner decision 4, limitation 3). A take keeps every velocity above
  0 as played.
- **Unreadable preferences** (was: `Option<i64>`, which 2⁶³ does not fit, and all preferences were
  lost). Any number is made valid; an entry that cannot be read is left out alone.

| Test | Mutations that fail it |
|---|---|
| `two_connected_devices_of_one_name_play_and_show_their_own_velocity`, `two_ports_of_one_name_have_their_own_settings` | one live setting for each name |
| `a_single_device_finds_its_setting_at_any_alsa_address` | the ALSA address kept |
| `an_alsa_port_that_could_be_either_of_two_units_waits_for_the_users_choice` | guessing; the twin at the default not kept; an answer that makes up a new unit |
| `one_kept_setting_is_not_given_to_a_stable_port_that_is_another` | a possible new unit not considered |
| `a_stable_port_id_names_the_unit_and_another_one_is_asked_about` | the stable id ignored, or not kept |
| `another_device_at_the_address_of_one_unplugged_between_two_scans_does_not_get_its_setting` | the name not compared |
| `forgetting_a_device_that_is_gone_ends_the_question` | no new match after it |
| `each_device_keeps_its_own_setting_and_a_returning_device_finds_it`, `a_choice_reaches_the_running_device` | no match at a scan; none when a port is opened |
| `two_midi_devices_of_one_name_have_their_own_velocity_and_are_told_apart_by_the_user` (Settings) | no question; its answer not applied; controls for an unplugged device; the status line silent, or repeated at every scan; Forget not saved |
| `a_take_keeps_every_midi_velocity_as_it_was_played` (`record.rs`), `a_take_holds_the_adjusted_velocity_and_replays_it_unscaled` (now also **Fixed** 1) | the 0.01 floor (both); no floor at all (the first) |
| `velocity_settings_out_of_range_are_made_valid_and_cost_no_other_preference`, `a_velocity_setting_that_cannot_be_read_costs_only_itself` (whole files) | the `i64`; entries read directly |

24 mutations run on 2026-12-23, all caught (three only after tests were added for them).

Review 6475065674, three more findings, each reproduced by a failing test first:

- **A reused ALSA address** kept the dead connection of the device before: a scan compared ids
  only, while the velocity book compared names (ADR 0023 point 7).
- **An answer on Windows** moved the first entry with that setting to the new port, perhaps
  another unit's: it makes an entry of its own.
- **An answer on Linux** let the count of what was left decide the next port: it is about one port.
  Found with it: a unit matched by its name alone closed the question for a second one plugged in
  later, and units with equal settings were matched without asking.

| Test | Mutations that fail it |
|---|---|
| `another_device_at_a_reused_address_replaces_the_connection_its_source_and_its_setting` (`MidiInputManager::rescan`) | ids compared alone; the new one opened before the end is reported; the old name, counts or monitor kept |
| `another_midi_device_at_a_reused_address_is_connected_once_the_one_before_it_is_ended` (the app, with the engine) | ids compared alone; the new one left to the next scan |
| `a_choice_for_one_stable_port_leaves_what_is_kept_for_the_others` | the entry moved; Forget taking its equal |
| `a_choice_for_one_alsa_port_does_not_decide_which_unit_another_is` | a name several ports had still trusted; an answer that makes up a new unit |
| `a_unit_known_by_its_name_alone_leaves_the_question_open_for_a_second_one` | that match taken for certain |
| `once_two_ports_had_a_name_it_tells_neither_of_them` | a name several ports had still trusted |
| `devices_at_the_default_need_no_choice_and_nothing_kept` | defaults kept |

22 mutations, all caught (three only after tests were extended for them).

Review 6475447260, three more findings, each reproduced by a failing test first:

- **A provisional match** (one port, one kept unit of its name, on Linux) let a change overwrite
  the kept setting, and Reset delete it: the change is an entry of its own, and Settings asks
  whether it is the same device.
- **Equal settings** of two kept units passed for one unit: units are counted, not settings.
- **Forget** was tied to its place in the list, so a scan between press and release could hand the
  click to another entry. Found with it: the same for the tick, the controls and the answers of a
  device replaced at its address, and for the buttons below the list when it grows.

| Test | Mutations that fail it |
|---|---|
| `a_device_known_by_its_name_alone_does_not_overwrite_the_setting_it_was_given` | the kept one overwritten; the doubt not ended by its return, by **No** or by the kept setting given back; that taken for certain |
| `changing_the_velocity_of_a_device_known_by_its_name_alone_asks_whether_it_is_the_same` (Settings) | **No** does nothing; **Yes** not saved; the entry listed twice |
| `two_kept_units_are_two_however_equal_their_settings` | settings compared, not counted |
| `a_kept_setting_is_forgotten_only_while_it_is_not_in_use` | one in use forgotten; one number for two devices at a port |
| `forget_pressed_on_a_kept_velocity_that_comes_into_use_forgets_no_other` (press and release across a scan) | the id from the place in the list |
| `a_click_on_a_midi_device_that_is_replaced_reaches_no_other_device` (tick, Reset, Fixed, an answer) | the id from the port |
| `what_follows_the_midi_devices_in_settings_keeps_its_click_when_the_list_grows` | the list not in a scope of its own |
| `a_velocity_drag_goes_on_when_the_list_moves_and_is_saved_when_its_device_goes` | ids that move with the list; the change not saved; saved in every frame of the drag |

The last one is for a gap found on the way: a device that came or went during a drag cut it off,
and the change was not saved. The preferences are now saved when the pointer is up, whatever has
become of the row. 17 mutations, all caught.

Review 6476304316, two more findings, each reproduced by a failing test first:

- **Two answers with one fixed velocity** and different multipliers read alike and shared an id, so
  one could get the other's click: an answer is tied to its whole setting, and shows it.
- **Ticking a device** opened its port by address: another device that took the address since the
  last scan was opened and kept as enabled. The name is checked before anything is opened; if it
  differs, the status line says so and the list is read again.

| Test | Mutations that fail it |
|---|---|
| `an_answer_pressed_on_a_velocity_setting_that_comes_into_use_gives_no_other` | the id from the fixed velocity alone |
| `a_click_on_a_midi_device_that_is_replaced_reaches_no_other_device` | the id without the device's arrival |
| `ticking_a_midi_device_that_was_replaced_since_the_last_scan_enables_no_other` (no scan in between) | opened by address; the list not read again |
| `a_device_is_enabled_only_as_the_one_it_was_listed_as` (the manager) | the name not compared; compared only after the other device's state was touched |

6 mutations, all caught.

Review 6476643712, two more findings, each reproduced by a failing test first:

- **The name check and the subscription** were two looks at a reusable address: midir's ALSA backend
  looks it up again in `connect`. Starting the app and a scan that finds a device back had the same
  gap. A port is now subscribed to with its device thread dropping everything, its name is read
  again, and only then is it let in (ADR 0023, point 9). The test device goes through the same
  `open_port`, and can be swapped between the lookup and the subscription.
- **`enable_named` for an enabled port** succeeded whichever device was connected there: the name is
  compared first.

| Test | Mutations that fail it |
|---|---|
| `a_device_that_takes_the_address_while_it_is_subscribed_to_is_not_let_in` (ticked, by address, by a scan) | no gate; the gate opened before the second look; no second look; a second look only for a ticked device |
| `a_device_is_heard_from_when_it_is_known_to_be_the_one` | no gate; opened too early; never opened |
| `a_device_enabled_already_is_not_taken_for_another_one` | success for any connection |
| `ticking_a_midi_device_that_is_replaced_while_its_port_is_opened_enables_and_plays_no_other` (the app) | no second look |

6 mutations, all caught; the check before the subscription was removed once more too, and is still
caught by the two tests of the review before.

Review 6477385209, one finding, reproduced by a failing test first:

- **The second look** still asked who has the address, not whom the subscription was made to. With
  the first device back by then, the connection made to the other one was let in, with a note it had
  left in the queue. After the name, the sequencer is now asked whether our subscription is still at
  that address (ADR 0023, point 9). The test device can leave again after 0, 1 or 2 looks at the
  port, and leaves a note that is read only after the open.

| Test | Mutations that fail it |
|---|---|
| `a_device_that_had_the_address_only_while_it_was_subscribed_to_is_not_let_in` (ticked, by address, by a scan; gone after 0, 1, 2 looks) | the subscription not asked for; asked for before the name; the name not read; the gate opened in any case |

7 mutations of the whole open, all caught (with three of the review before: no gate, the gate opened
too early, checked only for a ticked device).

Against the ALSA sequencer itself, `cargo xtask verify --suite headless` runs MIDI-02 where there is
one, or in a small VM that has one (`xtask/alsa-vm.sh`, `docs/TESTING.md`; BLOCKED with neither): `alsa_sequencer_a_device_is_enabled_heard_and_replaced`
and `alsa_sequencer_a_subscription_ends_with_its_port_and_does_not_come_back`, with ports of another
client. CI runs them in the VM on Ubuntu. Both fail there with the subscription check answering
always yes, and answering always no.

## Slices

Each ends with the six checks of `AGENTS.md` passing and its tests mutation-checked.

1. **The adjustment at the ingress** (`crates/midi`). `velocity.rs`; the cell in `DeviceThread`
   and `receive`; cells by device key in the manager, with `set_velocity`, `velocity`,
   `last_velocity` and `MidiDeviceInfo::key`; the device-key function; the `test-util` device.
   ADR 0023. Usable checkpoint: the crate's tests show adjusted notes reaching a tap.
2. **Preferences and startup** (`crates/app`). `midi_velocity`, applied before devices are
   enabled. Usable checkpoint: a setting written in `preferences.json` adjusts a real keyboard.
3. **Settings** (`ui/settings.rs`). The row, the monitor, Reset, saving at the end of a gesture,
   the toolbar hover text; `docs/USER_GUIDE.md` (Settings › MIDI input, and "My MIDI keyboard is
   too quiet" under troubleshooting); the `docs/UI_UX.md` sentence.
4. **End to end and records.** The take and hosted-plugin tests below;
   `docs/verification/requirements.md` (IO-01, IO-03), `PROGRESS.md` with commands and exit
   statuses, MIDI-01 listed as open with the manual steps.

## Verification

Automated (issue #94's acceptance criteria in brackets):

| Test | Proves | Mutation that must fail it |
|---|---|---|
| `the_multiplier_scales_rounds_and_saturates` (`velocity.rs`): 40 at 2.00× → 80, 100 at 2.00× → 127, 3 at 0.50× → 2, 1 at 0.25× → 1, 127 at 0.25× → 32; all of 1–127 at every 0.01 step stay in 1–127 | invariants 3, 5 [2.0× of 40 is 80; saturates at 127] | no upper clamp; no lower clamp; truncating instead of rounding |
| `a_fixed_velocity_replaces_every_note_on_velocity` | invariant 5 [fixed mode] | the multiplier applied to the fixed value |
| `any_stored_setting_becomes_a_valid_one` (NaN, 0, 99, fixed 0 and 200) | failure model, row 1 | a clamp removed |
| `at_the_default_every_event_is_bit_identical` (all 127 velocities, through `DeviceThread`) | invariant 4 [1.0× preserves exactly] | always rewriting the velocity through another expression |
| `a_note_on_is_adjusted_once_before_the_tap_and_the_queue` (the tap's log and the queue hold the same event, 80/127) | invariant 1 | adjusting after the tap; adjusting twice |
| `releases_and_other_messages_pass_a_fixed_velocity_and_a_multiplier_unchanged` (`90 3C 00`, `80 3C 40`, CC, bend, both pressures, against a default device) | invariant 2 [note-offs and other events unaffected] | adjusting by status byte before the parser's note-off decision |
| `a_setting_changed_while_the_device_runs_applies_to_its_next_note` | invariant 6 [no reconnect] | the thread copying the setting when it is opened |
| `each_device_keeps_its_own_setting_and_a_returning_device_finds_it` (two keys; a second thread for the first key) | invariants 7, 8 [independent; survives reconnection] | one cell for all; a new cell per opened port |
| `the_device_key_drops_the_alsa_address_and_nothing_else` | the key | stripping any trailing number |
| `velocity_settings_out_of_range_are_made_valid_and_cost_no_other_preference` (`prefs.rs`) | failure model, row 1 | n/a (the conversion is mutated in `any_stored_setting_becomes_a_valid_one`) |
| `velocity_settings_round_trip_and_older_preferences_load` (`prefs.rs`) | invariant 8 [survives restarts] | the field not serialized |
| `a_saved_velocity_setting_is_applied_when_the_app_starts` (an `App` from those preferences, a test device's note) | invariant 8 | the startup loop removed |
| `settings_adjusts_the_velocity_of_each_midi_device_and_saves_it_once_a_drag_ends` (through the `Harness` and test devices): the row appears for an enabled device only; dragging the multiplier changes the next note and saves once the pointer is released; **Fixed** disables the slider and overrides; the monitor shows `40 → 80`; **Reset** restores the default, removes the saved entry and is disabled at the default; two devices are set independently | the Settings workflow [controls; monitor; reset; independent] | each control's handler removed in turn; the slider on while Fixed is; saving on every change; a row for every device; the setting not kept, or not applied live; the monitor reversed |
| `everything_in_settings_stays_in_reach_on_a_small_window_with_several_midi_devices` (1024×720, four devices) | the rows push nothing out of reach | failed before Settings scrolled (a window 957 points high) |
| `a_take_holds_the_adjusted_velocity_and_replays_it_unscaled` (test device `90 3C 28` at 2.00× → route → engine recording → the committed note is 80/127; with 2.00× still set, its replay peaks within 2 % of what was heard live) | invariant 9 [recorded once, not scaled again] | adjusting in the recorder as well |
| `clap_a_hosted_instrument_plays_every_velocity_as_the_native_one`, `vst3_…` (`crates/plugin-host/tests/note_release.rs`): a device's note at 1, 40, 80 and 127 sounds in the hosted synth as in the native one, each louder than the last | the same velocity in native instruments, CLAP and VST3 [consistent across formats] | n/a (pins existing adapter behaviour) |

Mutations run on 2026-12-22: 14 in `crates/midi`, 15 in the app and the recorder, all caught.

Commands: `cargo fmt --all -- --check`, both `cargo clippy` runs (Linux and the Windows target),
`cargo test --workspace --locked`, `cargo xtask verify --suite headless`, `cargo xtask verify
--suite plugins`.

Manual, open after this work (**MIDI-01**, BLOCKED on the development machine): with a real
keyboard on Windows and Ubuntu, set 2.00× and watch the monitor and hear the difference while
holding a chord and while the transport plays; tick Fixed; record a take and compare its
velocity lane with the monitor; restart rawDAWg; unplug and replug the keyboard (on Ubuntu, also
after plugging another MIDI device first).

## Owner decisions (defaults chosen above; say so to change one)

1. **A device is identified by its name** (without the ALSA address), so the setting follows the
   controller model across ports and plug order, and two identical units share it. Alternative:
   midir's id, as `midi_enabled`: separate settings for identical units on Windows, but lost (or
   inherited by another device) whenever Linux renumbers.
2. **Controls only for enabled devices.** Alternative: for every listed device.
3. **`docs/UI_UX.md` §"Settings > MIDI" gains:** "per-device velocity multiplier or fixed
   velocity with a monitor of the last note's raw and adjusted velocity (ADR 0023)". Alternative: no
   specification text change, the feature recorded under IO-01 only.
4. **The take's 0.01 velocity floor stays** (accepted limitation 3). Alternative: lower it to
   1/127 in this work, which changes `record.rs` and needs its own test.
