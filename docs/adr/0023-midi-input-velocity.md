# ADR 0023 — A MIDI device's velocity is adjusted once, on its own thread, and kept for each unit

Status: accepted · Date: 2026-12-22, points 4 to 7 revised 2026-12-23 (reviews 6471695056, 6475065674,
6475447260, 6476304316, 6476643712 and 6477385209) · Issue #94 · Plan: `docs/plans/midi-input-velocity.md` ·
Requirements: IO-01, IO-03; `docs/UI_UX.md` "Settings > MIDI" gains one clause

## Context

Controllers answer to the same touch with different velocities, and some send low ones all the
time. Channel gain cannot make up for that: velocity also moves the filter and picks sample
layers. The toolbar's velocity is for the typing keys and the on-screen piano. Issue #94 asks for
a multiplier or a fixed velocity per hardware device, applied exactly once, heard alike in native
instruments and hosted plugins, recorded as adjusted, changed without reopening the device, and
kept across restarts and reconnections.

## Decision

1. **Where.** `DeviceThread::receive` (`crates/midi/src/input.rs`) adjusts the velocity of each
   note-on after the parser made it and before the event is offered to the tap (ADR 0011) and
   queued for the UI. Both get the same event, and nothing else in rawDAWg knows of the setting,
   so nothing can apply it again.
2. **Arithmetic.** On MIDI's 1–127, in integers: the fixed velocity if there is one, else
   `clamp((raw × hundredths + 50) / 100, 1, 127)`, the multiplier being 0.25–4.00 in steps of
   0.01. A velocity the setting leaves alone keeps the parser's own bits. The parser has already
   made a note-on of velocity 0 a note-off, and the result is never 0.
3. **Sharing.** The setting is one atomic word (`VelocityCell`): the UI stores it, the device
   thread loads it once per note. No lock, no reconnection, and no note mixes two settings. A
   second word holds the last note's raw and adjusted velocity for the monitor.
4. **What a device is.** The live setting and the monitor belong to the **port** (midir's id), so
   two connected devices never share one, whatever their names. What is kept belongs to a **unit**,
   one physical device (`VelocityBook`, `crates/midi/src/velocity_book.rs`). When a port appears it
   is matched with the kept units of its name that are not here:
   - Windows: midir's id is the device interface path and names the unit. The same id has its
     setting. Another id may be a new unit or a known one in another socket, so it is asked about.
     The answer makes an entry for the new port and leaves every other entry with its own port.
   - Linux: midir's id is the ALSA address, given in plug order, and midir ends the port's name
     with it (`"Keys:Keys MIDI 1 24:0"`). It is left out of the name and never kept. The name
     alone tells the unit only when one unit is kept for it (two with equal settings are two) and
     no second port has had that name in this session. When a second one appears later, the first
     keeps playing as it does, and the second is asked about: it may be the unit the setting was
     kept for.
   - Such a match by name is provisional: it plays the kept setting and never changes it. When the
     device's setting is changed, Reset included, the change is an entry of its own, the kept one
     stays, and the row asks whether this is the same device: **Yes, replace it** drops the kept
     one, **No, keep both** ends the question. Unanswered, both are kept.
   - Units at the default whose name has no other setting are alike and need no question.
   - Everywhere else nothing is guessed, least of all from how many units are missing: the port
     plays unadjusted (1.00×), the status line says so, and its row in Settings asks which setting
     is its own. An answer is about that port only.
   The match is made after a port that went is closed and before one that came is opened.
5. **Keeping.** `Preferences::midi_velocity`, a list of name, port (Windows only), multiplier and
   fixed velocity. A device at the default has an entry only when its name has another setting
   too: without it, it would be taken for that one next time. Settings lists the kept settings
   not in use, each with **Forget**, for a device that is gone (and, on Windows, the port it was
   last at). Numbers out of range are made valid (`any_velocity`, `VelocityAdjust::new`), and an
   entry that cannot be read costs only itself (each is taken from the file as raw text first:
   `serde_json`'s `raw_value`).
6. **The take.** A take keeps every velocity above 0 as it was played (it used to raise those
   under 0.01, so MIDI velocity 1, 1/127, was not kept).
7. **A reused address.** ALSA gives the address of a device that went to the next one, and the
   connection to the old port is dead. A scan therefore compares a port's id and name: when the
   name differs, the old device ends as if unplugged (its connection closed, its held notes and
   its source cancelled) and only then is the new one connected, in the same frame, with its own
   setting and monitor. Both have the same event source, so the cancellation has to come first.
8. **A click belongs to what it was pressed on.** Scans change the list in Settings under the
   pointer, and egui gives a click to the widget that has the pressed one's id, which comes from
   its place unless told otherwise. Every control of a device is under an id of that device's
   arrival at its port, and **Forget** under the id of its entry (`KeptId`, never used twice),
   wherever the list moves them: when what was pressed is gone, the click goes nowhere. An answer
   is under the whole setting it gives, and shows it: `Fixed 100 (2.00×)`, since the multiplier
   counts again once **Fixed** is off. A changed setting is saved once the pointer is up, even if
   its row went meanwhile.
   The same holds up to the port: ticking a device opens the port only if the device there still
   has the name that was ticked (`MidiInputManager::enable_named`). A port is addressed by its id
   alone, and the list may be a second old. Opening by address alone is for the devices ticked
   before (point 7 and the start of the app).
9. **Nothing is heard from a port before it is known whose it is.** midir's ALSA backend looks the
   address up once more when it subscribes, so the device subscribed to can be another than the one
   whose name was read, even when the expected one is back at the address right after. Every open (a
   tick, the start of the app, a scan) therefore:

   1. subscribes, with the device thread dropping what it gets;
   2. reads the name at the address again;
   3. asks the sequencer whether our own port is still among the subscribers of that address;
   4. only then lets the device in. Otherwise the connection is closed, with whatever waits in its
      queue, and the open fails.

   The order is the proof. ALSA ends a subscription with its port and never gives it to the next one
   at the address, so one that is still there in step 3 was made to the port that had the address
   all through step 2, whose name was read. The other way round, the name could be a later port's.
   Step 3 uses the `alsa` crate (Linux only, the one midir and cpal use already), because midir does
   not expose its connection; our port gets a name no other has (`rawDAWg input <process>-<count>`)
   to be found by. What a device sends in that moment is lost, as if the port had been opened a
   moment later.

## Alternatives

- **In the route's tap, or in the UI.** The other of the two would get the raw note.
- **In the engine, by source.** Work on the audio thread, for something decided before it.
- **When a take is played back.** A take would then depend on a preference of the moment.
- **Kept by midir's id alone**, as `midi_enabled` is. On Linux the id is the ALSA address, given
  in the order devices are plugged in: a keyboard would lose its setting, or another device
  arriving at that address would take it over.
- **Kept by name alone** (the first version of this ADR). Two units of a model shared one live
  setting and one monitor; issue #94 asks for each device its own.
- **Guessing by order, or by which units are left over,** when several fit. A 4× multiplier on
  the wrong keyboard, unsaid: the unit left over may be away and the port a new one.
- **Moving the entry of a unit to its new port on Windows.** Two entries with equal settings
  cannot be told apart in the question, and the wrong one would lose its port. A new entry costs
  one line in Settings, with **Forget**.
- **Finding the unit's USB path or serial number on Linux** (sysfs), past midir. Few keyboards
  have a serial number, and a path names the socket. It could later answer the question for the
  user without changing what is kept.

## Invariants

- Every note-on of a hardware device is adjusted exactly once; engine, take and display get the
  same note.
- Only a note-on's velocity changes: never the kind, id, pitch, channel, order or number of
  events. What ADR 0011 must hold is untouched.
- The result is 1–127. At 1.00× with no fixed velocity, events are bit-identical to the parser's.
- A change applies from the device's next note-on; held notes end as they would have.
- A device's setting and monitor are its own: no other connected device changes or shows them.
- A kept setting is applied only when no other could be meant, or as the user said.
- A kept setting is changed or dropped only by the device known to be its own, or by the user
  saying so for that very entry.
- A take holds each note's velocity exactly as played, 1/127 included.

## Accepted limitations

- On Linux several units of one name are asked about in every session, unless all are at the
  default, and so is one that is plugged in again beside its twin: ALSA tells nothing apart about
  them.
- On Linux a single unit plays the only setting kept for its name, though it may be another unit of
  that model, never seen before. Changing that setting therefore asks, once in each session, whether
  it is the same device.
- A device unplugged and another of the same name plugged in at its address between two scans (a
  second apart) is not noticed: the connection stays dead until it is unplugged for longer, or
  unticked and ticked (as before this ADR).
- On Windows midir looks up the system's current number of a device by its id and opens that number.
  If the numbers move between those two calls, another device is opened, and nothing tells: midir
  exposes neither the number nor the handle.
- An enabled device that is replaced during the start of the app, while its port is opened, is not
  connected in that session until it is ticked, as one that is not plugged in then.
- On Windows a keyboard moved to another socket is asked about once for each socket, and its
  setting is kept for each: a change at one is not made at the others.
- A device the system renames starts at the default.
- The multiplier is linear and saturates; velocity curves are out of scope. Release velocity
  (which rawDAWg does not keep) and pressure are not adjusted.
- Which devices are enabled is still kept by midir's id: on Linux a device back at another
  address has to be ticked again, and then has its velocity setting; another device at the address
  of a ticked one is connected in its place (with its own velocity setting).

## Compatibility

Preferences written before load with no settings; an older version ignores the new field and
drops it when it saves. Projects, presets and exported plugins are unchanged. `rawdawg_midi`
gains `VelocityAdjust`, `SavedVelocity` and the velocity methods of `MidiInputManager`; its
`test-util` feature (devices without a MIDI backend) is enabled by dev-dependencies only.

## Verification

Tests in `crates/midi` (`velocity.rs`, `velocity_book.rs`, `input.rs`), `crates/audio-engine` (`record.rs`), `crates/app` (`prefs.rs`, `ui/tests.rs`) and
`crates/plugin-host/tests/note_release.rs`, listed with their mutations in the plan. Not verified
with a real keyboard: gate MIDI-01.
