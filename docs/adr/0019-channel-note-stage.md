# ADR 0019 — Every rack channel's notes go through one stage that owns their releases

Status: accepted · Date: 2026-12-15 · Owner decisions of 2026-12-14 (one authority over note
admission and releases for every channel, instead of more overflow tables) and 2026-12-15 (these
fixes are a change of their own) · Requirements: **CORE-09** (new); touches CORE-01, CORE-02, IO-01,
SYN-10, PLUG-02, PLUG-03, QUAL-01 · Amends ARCHITECTURE.md §4 · Issues #48, #57

## Context

A note that never ends is the worst thing an instrument can do on stage, and several paths led to
one:

- **The scheduler** kept its sounding notes by channel index and by their place in the schedule.
  Reordering racks while a note sounded sent its note-off to another rack (#48). An edit could give
  its id to another note, whose release then ended the first. Past 2048 notes an attack was sent
  with nothing left to release it. A panic dropped the notes it was keeping.
- **A hosted plugin** cannot be told one source's all-notes-off: the adapters drop it, so a device
  unplugged mid-chord left its notes sounding. A panic reached a CLAP plugin on MIDI channel 1 alone
  (#57) and a VST3 plugin not at all.
- **The exported plugins** took 4096 events a call, first come first served: a note-off behind a
  burst of parameter changes was lost. Their sort allocated on the audio thread for large blocks.

Handling each case with another table of exceptions kept producing new cases.

## Decision

**One ledger per channel** (`audio-engine/src/note_stage.rs`). Every channel's events reach its
instrument, native or hosted, through its note stage, which keeps the keys the instrument got the
attack of (512 a channel, every source and MIDI channel together).

- **N1, admission.** An attack is sent only with a place in the ledger. Otherwise it is refused and
  counted, never sent.
- **N2, one release each.** Every attack sent gets exactly one release: at its key-up, or when the
  stage gives the key up (its sender's CC 120 or 123 on its MIDI channel, its source's
  cancellation, a panic). Keys given up together go oldest press first, where a mono instrument
  ends as one release of them all leaves it. The stage lifts the pedals it passed down at their
  source's cancellation and at a panic.
- **N3, no foreign release.** A key-up with no key in the ledger reaches nothing.
- **N4, otherwise as they come.** Every other event passes unchanged and in order. CC 123 is its
  sender's release: an instrument that takes it so (`Processor::takes_sender_all_notes_off`, the
  native ones) is passed it instead of the note-offs; another gets only the note-offs, since a
  plugin would end every source's notes on the channel.
- **N5, bounded and partition-free.** `I` input events give at most `2I + 512 + 16`: each event
  once, one more for each attack or pedal press (each an input event itself), and what was carried
  in. Nothing is refused for room, so the output does not depend on how blocks are cut.
- **N6, carried.** A plan swap moves the stage by channel id, whatever happened to the instrument.

**The scheduler owns its releases too.** It attacks a note only when it can keep or stage its
release, gives each attack an id of its own for as long as it sounds, moves its sounding notes
with their channel at a plan swap, and at a panic lets them go to the stage, which releases them.
A panic of one rack frees those notes' places at once, counted from the events that really stay in
the block.

**Panic resets a hosted instrument.** Note-offs end the notes rawDAWg sent, not what a plugin plays
by itself (a latch, a sequencer). At a panic the adapters also reset the plugin, at the panic's
frame: they split the block there, so what follows the panic plays.

- CLAP: `clap_plugin.reset()`, specified for the audio thread: it kills all voices and resets the
  processing state, and parameters keep their values.
- VST3: `setProcessing(false)`, then `setProcessing(true)`. The SDK allows the call on the
  processing thread, forbids allocating in it and names it as the place to reset buffers. Our
  exported VST3 no longer waits for a lock there: if a state operation holds it, the next block
  resets first.

**The adapters and our plugins take what the stage sends** (`rawdawg_types::limits::MAX_BLOCK_EVENTS`,
8720). The exported plugins give releases an allowance of their own, sort without allocating, keep
the host's order within a frame and kind, and look at a bounded number of host events; past it,
the block ends every note.

## Scope, failure model, limits

Changes: the engine's scheduler and channel render step, the hosting adapters, the exported
plugins' event intake. Unchanged: the project format, the recorder (its echo is taken before the
stage), live routing, the instruments' own voice handling.

Withstands: more keys than the ledger or the scheduler holds, repeated pitches and ids across
sources, edits, rack moves and removals while notes sound, an instrument rebuilt or replaced
(it ignores releases of notes it never started), a source cancelled with its pedal down, CC
120/121/123, panics at any frame and several in a block, and a full event block beside any of them.

Accepted:

- A plugin that takes only MIDI cannot tell two sources' notes on one key and channel apart.
- A panic cuts a hosted instrument's release tail; the native instruments let theirs ring.
- A plugin that ignores its format's reset can play on after a panic.
- More than 512 keys at once on a channel: the extra ones do not sound (counted).

## Alternatives

- **Fix each path on its own.** Tried for several rounds: each table of exceptions broke at its own
  limit.
- **Let each instrument own it.** The native ones do, for their voices. Hosted plugins cannot be
  made to.
- **All Notes Off on 16 channels at a panic** instead of a reset. It ends notes twice, misses what
  the plugin plays by itself, and VST3 has no such message.

## Compatibility

No stored format changes. Projects render bit-identically unless a channel held more than 512 keys.

## Verification

`crates/audio-engine/src/note_stage/tests.rs` (random performances against an instrument model,
under any block partition and plan swap; the bound), `crates/audio-engine/tests/note_release.rs`
(through the engine), `crates/plugin-host/tests/note_release.rs` (our exported synth hosted as CLAP
with CLAP notes and with MIDI only, and as VST3), `crates/plugin-clap/tests/host_roundtrip.rs`,
`crates/plugin-vst3/tests/factory_roundtrip.rs`. Each mutation-checked. Cost:
`docs/verification/benchmarks.md`. Open: an independent third-party instrument (PL-05).
