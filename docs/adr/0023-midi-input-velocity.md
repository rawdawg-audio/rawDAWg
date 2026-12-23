# ADR 0023 — A MIDI device's velocity is adjusted once, on its own thread, and kept by its name

Status: accepted · Date: 2026-12-22 · Issue #94 · Plan: `docs/plans/midi-input-velocity.md` ·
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
4. **What a device is.** The setting belongs to the device's **name** (`MidiDeviceInfo::key`). On
   Linux midir ends a port's name with its ALSA address (`"Keys:Keys MIDI 1 24:0"`); that part is
   left out. `MidiInputManager` keeps one cell per key and gives it to every thread it opens for
   such a device.
5. **Keeping.** `Preferences::midi_velocity`, a map from the key to the multiplier and the fixed
   velocity. The default has no entry. `VelocityAdjust::new` makes any stored numbers valid.

## Alternatives

- **In the route's tap, or in the UI.** The other of the two would get the raw note.
- **In the engine, by source.** Work on the audio thread, for something decided before it.
- **When a take is played back.** A take would then depend on a preference of the moment.
- **Keyed by midir's id**, as `midi_enabled` is. On Linux the id is the ALSA address, given in
  the order devices are plugged in: a keyboard would lose its setting, or another device arriving
  at that address would take it over.

## Invariants

- Every note-on of a hardware device is adjusted exactly once; engine, take and display get the
  same note.
- Only a note-on's velocity changes: never the kind, id, pitch, channel, order or number of
  events. What ADR 0011 must hold is untouched.
- The result is 1–127. At 1.00× with no fixed velocity, events are bit-identical to the parser's.
- A change applies from the device's next note-on; held notes end as they would have.

## Accepted limitations

- Two devices of one name (two units of a model on Linux) share one setting and one monitor. A
  device the system renames starts at the default.
- A take keeps velocities of at least 0.01 (as before), slightly above MIDI velocity 1.
- The multiplier is linear and saturates; velocity curves are out of scope. Release velocity
  (which rawDAWg does not keep) and pressure are not adjusted.
- Which devices are enabled is still kept by midir's id: on Linux a device back at another
  address has to be ticked again, and then has its velocity setting.

## Compatibility

Preferences written before load with no settings; an older version ignores the new field and
drops it when it saves. Projects, presets and exported plugins are unchanged. `rawdawg_midi`
gains `VelocityAdjust`, `MidiInputManager::{set_velocity, velocity, last_velocity}` and
`MidiDeviceInfo::key`; its `test-util` feature (devices without a MIDI backend) is enabled by
dev-dependencies only.

## Verification

Tests in `crates/midi` (`velocity.rs`, `input.rs`), `crates/app` (`prefs.rs`, `ui/tests.rs`) and
`crates/plugin-host/tests/note_release.rs`, listed with their mutations in the plan. Not verified
with a real keyboard: gate MIDI-01.
