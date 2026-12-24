# Migration plan — the arpeggiator moves into the native synthesizer (PR #81)

Status: **approved by the owner on 2026-12-15, with the decisions and requirements below**; implemented the same day (ADR 0019 in PR #85, issue #84 in PR #86, ADR 0020 in PR #81) ·
Audited at: `57fc3f9` plus the uncommitted fix for review 6360404367 ·
Supersedes ADR 0018 and `docs/plans/arpeggiator.md`

## Goal

The arpeggiator becomes part of `native.synth`: its settings are in the patch, its runtime is in
the `Synth` instance, and it runs between the synth's event intake and its voice allocation. The
app, the offline renderer and the exported CLAP/VST3 synth run the same code. Rack channels have
no arpeggiator. The note-release fixes made on this branch stay, without any arpeggiator in them.

## What the audit found

`crates/audio-engine/src/arp.rs` holds three separate things:

| Part | What it is | Outcome |
|---|---|---|
| Arpeggiation: modes, octaves, gate, latch, pedal, grid and free clock, switching | the feature | **relocate** |
| The release ledger (512 keys a channel), one release per attack, pedal lifts, oldest-first group release | general note lifecycle, useful with no arpeggiator | **retain**, extracted |
| `arpeggiate_pattern`, `write_out`, the `Looped` density checks | the piano roll's Arpeggiate command | **remove** (decision 2) |

Moving the first part exposes seven things the channel design did not have to handle:

1. **The synth does not get enough transport.** `TransportView` has one position and one tempo
   per block. Loop wraps and tempo changes inside a block are missing, so steps would depend on
   the block size and export would differ from playback.
2. **The exported plugins reuse the block-start position for every internal chunk.** Blocks over
   8192 frames (VST3: over the prepared size) are split, and each chunk gets the same position.
   An arpeggiator would replay the same grid lines.
3. **The exported synth says it is idle when no voice sounds.** With keys held and a short gate,
   that is true between steps. A CLAP host may then put it to sleep. VST3 reports a zero tail.
4. **The morph rack skips a corner that has no weight and no voices**, which would stall that
   corner's arpeggio between steps.
5. **Evolve, Breed and Randomize iterate every synth parameter.** New parameters would be
   mutated, and would shift the random sequence, so stored seeds would give other sounds.
6. **Evolve's silence check renders one held note.** With a long step and a short gate it would
   reject every candidate as silent.
7. **Exported CLAP state has two gaps that exist on `main`** (found by reading, not by a test):
   a parameter the host changes while the plugin is active is not in the saved state, and state
   loaded while active does not reach the sound until the host reactivates the plugin. They
   affect every synth parameter, the arpeggiator's included (decision 4).

## Target design

```
project notes, live input
        |
 channel event stage          (recorder echo taken here: takes hold what was played)
        |
 NoteStage, every channel     release ledger only, no arpeggiator        [retained]
        |
 Synth::process   <---------  exported CLAP / VST3 enter here
        |
 synth::arp::Arp              held keys -> steps                         [relocated]
        |
 voice allocation
```

### Settings and parameters

- `Patch` gets `arp: ArpSettings { on, mode, rate, octaves, gate, latch }`, the existing struct
  and the same stable strings. It is written only when it differs from the default, so existing
  patches, presets and projects save byte-identically. `PATCH_VERSION` stays 1, as for ADR 0015.
- Out-of-range values refuse the patch in `Patch::validate`, never clamped.
- Six parameters in `native.synth`, in a block of their own (`ParamBlock::Arp`):

  | ID | 60 | 61 | 62 | 63 | 64 | 65 |
  |---|---|---|---|---|---|---|
  | Key | `arp.on` | `arp.mode` | `arp.rate` | `arp.octaves` | `arp.gate` | `arp.latch` |

  Names carry the prefix ("Arp Rate"), because a host's automation list shows only the name.
- Automation, MIDI learn, undo, reset, duplicate and Save preset work through the synth instance
  as for any synth parameter. No code specific to the arpeggiator is needed for them.
- A patch without `arp` loads with the arpeggiator off.
- Randomize, Evolve and Breed leave the arpeggiator as the (first) parent has it, and the
  existing seeds keep their results. Evolve's comparison renders bypass it.
- **User-visible consequence:** loading a preset, or Reset to Init, replaces the arpeggiator's
  settings too. A preset without an arpeggio switches it off.

### Runtime

- `crates/synthesizer/src/arp.rs` holds the relocated `Arp`, owned by `Synth`, allocated in
  `prepare`.
- It hands each event straight to the synth in time order instead of filling an output list.
  That removes the output buffers (about 15 000 events each), the sort and the delivery bound
  from the arpeggiator. The step, mode, gate, latch, pedal and clock code moves unchanged.
- While off and with nothing left to end, the synth loops over the host's events exactly as now
  and the arpeggiator only notes which keys are held, so that switching On can take them over.
- Switching On releases the directly played notes in the synth itself, which knows its voices.
  The arpeggiator therefore needs no ledger of forwarded notes.
- Its notes use a reserved `NoteKey` source, so they never match a host's or a device's note id.
- Bounds: 128 presses, 32 pitches, 128 own notes, and one step a frame. With no output buffer to
  fill, the caps on steps and on timing changes a block are gone. Refused presses are counted in
  `SynthStats`.
- *(As built: the engine rebuilds a synth whose patch changed from silence, so this is
  `Processor::keep_playing_from`.)* `Synth::migrate_from` carries keys, latch, position and pending notes, also when the voice
  count changes. The new patch's settings apply at the next block, as a parameter change does.
- `Synth::tail` is `Infinite` while the arpeggiator holds keys. The CLAP status, the VST3 tail and
  the morph rack's skip test use it (findings 3 and 4).

### One clock for the engine and the plugins

`ProcessContext` gets `segments: &[TransportSegment]`, where a segment is
`{ offset, position_quarters, tempo_bpm }` with constant tempo. Empty means there is no song
position (stopped, or a host that reports none), and the free clock runs.

- The engine fills it from its block map and tempo map: one segment for each loop pass and tempo
  change, preallocated.
- VST3 gives one segment a block, its position advanced for each internal chunk (finding 2).
  CLAP does the same and adds one for each transport event the host sends inside a block.
- A grid line's frame is computed from the segment with the scheduler's rounding. A small
  tolerance makes exact half frames round the same way in any block partition.
- In uninterrupted playback each grid line steps exactly once, even if a host's reported
  position jitters by less than a frame.

This replaces `StepClock`. It is the only new shared type, and it describes transport only: no
rates, steps or grid in it.

### Panic

Panic ends latched arpeggios everywhere. The native synth clears them itself. A hosted plugin gets
its format's reset, at the panic's frame, besides the note-offs it gets today:

- CLAP: `clap_plugin.reset()`, which the specification gives to the audio thread and defines as
  killing all voices and resetting the processing state. Parameters keep their values.
- VST3: `setProcessing(false)` then `setProcessing(true)`, which the SDK allows on the processing
  thread and describes as the place to reset buffers. Hosts and JUCE-based plugins use it so.

The adapter splits the block at the last panic in it, so notes after the panic still play. Only
plugins that take notes are reset. Our exported synth clears keys, latch and voices in both calls.
This is not specific to arpeggiators (any plugin's own sequencer or latch is stopped), so it is in
PR A. A host other than rawDAWg ends a latched arpeggio in our plugin by its own reset, or by
All Notes Off or All Sound Off.

## Retained, relocated, removed

### Retained: general fixes, separated from the arpeggiator

| Change | Where |
|---|---|
| Unique id per scheduled attack; attack only with its release owned; a panic releases every scheduled note; sounding notes follow their channel across a reorder (#48) | `engine.rs`, `schedule.rs` |
| A rack panic frees its notes' places, with the **uncommitted** fix for review 6360404367 and its test | `engine.rs`, `schedule.rs` |
| Release ledger: 512 keys a channel, one release per attack, none unmatched, pedal lifts, oldest-first | new `note_stage.rs`, from `arp.rs` |
| `takes_sender_all_notes_off`; delivery-order sort | `dsp`, `types`, the native instruments |
| Hosting adapters: no double release at a panic, VST3 sounding list, event allowances (#57) | `plugin-host` |
| Exported plugins: separate release allowance, allocation-free sort, bounded inspection (part of #56) | `plugin-clap`, `plugin-vst3` |

Without the arpeggiator's steps the stage's output bound should fall from about 15 300 events to
`2 x 4096 + 512 + 16 = 8720`. `MAX_BLOCK_EVENTS` follows it. The bound is re-derived and tested.

### Relocated

| From | To |
|---|---|
| `types/src/arp.rs` | `synthesizer/src/arp.rs` (settings, descriptors with new IDs) |
| Arpeggiation in `audio-engine/src/arp.rs` | `synthesizer/src/arp.rs` |
| `app/src/ui/arp_strip.rs` | an Arp row in `synth_panel.rs`, held during an audition like the other sound controls |
| Arpeggiation tests (modes, grid, gate, latch, pedal, partitions) | `synthesizer` |
| Engine, take, export and hosted-plugin arpeggio tests | same files, driving the synth's parameters |
| `fixtures/demo-arp.rawdawg`, HL-ARP | the same music and oracle, settings in the patch |

The exported plugins' editor lists the six parameters directly after the synth's global ones.
The rack's ARP badge stays, for synth channels, read from the patch.

### Removed

- `Channel.arpeggiator`, `SetChannelArpeggiator`, `arpeggiator_ok`, `arpeggiator_channel`, the
  `native.arp` type, `Slot::Arp`, `ArpNode` and the arpeggiator slots in `slot_layout`.
- `StepClock`, `queue_settings` at plan level, `arp_dropped_keys` and its status-line message.
- The Arp row on sampler, SoundFont, morph rack and plugin views.
- The Arpeggiate button, `Note.arpeggiated`, `WRITTEN_NOTE_ID`, bit 23 in
  `host_note_id`, `ScheduledNote.written`, the conversion code and its tests.

Nothing removed here was released or is on `main`. A project saved by a build of this branch
opens, but its channel arpeggiator settings are ignored.

## Invariants

1. With the arpeggiator off, the synth's output is bit-identical to `main`'s for the same events.
2. Every note the arpeggiator starts gets exactly one release: at its gate, at Off, at a
   cancellation of its source, at a panic, or at a patch replacement.
3. The same events, segments and settings give the same notes at the same frames in the app,
   in an export, and in the CLAP and VST3 synth, for any block partition within the bounds.
4. A patch round trip through project, preset file and plugin state keeps the settings exactly.
5. Nothing on the audio path allocates, locks or does unbounded work.
6. The channel stage keeps its release invariants for every instrument and knows no arpeggiator.

**Failure model:** dropped or repeated host blocks, position jumps and jitter, missing transport,
position without tempo, plan swaps and patch loads mid-note, full event blocks, a source cancelled
with its pedal down, panic at any frame.

## Accepted limitations

- Samplers, SoundFonts and third-party plugins have no arpeggiator.
- The morph rack exposes only its pad position, so its corners' arpeggiators cannot be automated
  there.
- Panic cuts a hosted plugin's release tails (its reset kills the voices); the native instruments
  let theirs ring.
- VST3 cannot describe a loop wrap inside a block. Steps realign at the next block. rawDAWg's own
  CLAP host sends only the block-start transport, as today.
- Older builds ignore `arp` in a patch, and drop it if they save.

## Steps

Each step builds and passes its tests. The pushed branch is never rewritten: PR #81 gets new
commits, and its diff shrinks.

**PR A, `fix/note-release-ownership`, from `main`** (decision 1)

1. Scheduler fixes, including the uncommitted one.
2. `NoteStage` extracted from `arp.rs`, with its ledger tests and the re-derived bound.
3. Hosting adapters and exported plugins; Panic resets hosted plugins.
4. ADR 0019 (the channel note stage), CORE-09, ARCHITECTURE, PLUGIN_API, the stage benchmark.

**PR #81, after merging PR A into `feat/arpeggiator`**

5. Remove the channel arpeggiator and Arpeggiate.
6. Transport segments in the engine and the adapters, with per-chunk positions.
7. `synthesizer::arp`: settings in the patch, parameters, runtime, tail, morph rack, Evolve.
8. The Arp row in the synth view; order in the plugin editor.
9. Parity tests across native, CLAP and VST3; fixture, HL-ARP, benchmark, soak.
10. Documents below; the full check list of `AGENTS.md`; new PR title and description.

## Verification

Every new test is mutation-checked.

| Asked for | Evidence |
|---|---|
| Preset round trip | project, `.rawdawgpreset`, CLAP and VST3 state, each with every setting off its default; an older patch saves byte-identically; invalid values refused |
| Native and exported identical | one script of events and segments through `Synth`, the CLAP and the VST3 module: equal audio, and equal note frames against an independent tick-to-frame oracle |
| Disabled changes nothing | every existing fixture and a random performance rendered on `main` and on the branch, bit for bit |
| Transport | play, stop, seek, loop wrap inside a block, tempo change inside a block, no transport, jitter, a host block split into chunks |
| Preset loading | On to Off, Off to On with keys held, a different voice count, latched chord; VST3 while playing, CLAP before activation |
| Panic, sustain | random performances with switching, pedals, cancellations and panics leave nothing sounding; pedal and Off in one frame |
| Automation | Rate, On and Gate curves at their own frames; MIDI learn on each control through the UI harness |
| Block sizes | one performance at 1, 37, 64, 256, 1000, 4096 and 8192 frames gives the same notes |
| Real-time safety | allocation guard on the worst block; the benchmark's cost and memory reported |
| Short gates | CLAP status and VST3 tail stay active between steps |
| Morph rack | each renderer's steps fall at the same frames wherever the pad is and however it moves, also after a stretch at zero weight; corners with different arpeggiators keep their own |
| Panic | a latched arpeggio stops in the native synth, the morph rack and the exported synth hosted as CLAP and as VST3; a note after the panic in the same block plays |

Stays open, as now: a MIDI keyboard with a pedal (MIDI-01, HW-02), real desktops (GUI-01), third-party
hosts (PL-03, PL-04, PL-05).

## Documents

- **ADR 0019** records the channel note stage. **ADR 0020** records this decision and supersedes
  ADR 0018, which stays with its status changed. `docs/plans/arpeggiator.md` gets the same note;
  its "Behaviour" section stays the reference for modes and timing.
- **SPECIFICATION**, proposed amendment (neither text is on `main` yet):
  - `CORE-09` becomes *Note release ownership*, the second half of today's text.
  - `SYN-11` is new: *Arpeggiator of the native synth: part of the patch and its presets, off by
    default, the same in the app, in export and in the exported CLAP/VST3 synth. Modes up, down,
    up-down, down-up, as played, random and chord; tempo-synced rates with dotted and triplet
    values; 1–4 octaves; gate; latch. Sample-accurate against the host's tempo and position; held
    keys follow the sustain pedal; recording keeps the notes played; automatable and
    MIDI-learnable; no stuck notes.*
- ARCHITECTURE, DSP, PROJECT_FORMAT (the patch's `arp`; the channel field and note flag go),
  PLUGIN_API, TESTING (T-ARP rewritten, T-NOTE for CORE-09), USER_GUIDE, requirements.md,
  PROGRESS.md.

## Owner decisions (2026-12-15)

1. **Two PRs.** The general note lifecycle and engine fixes go first, entirely independent of
   arpeggiation.
2. **The piano roll's Arpeggiate is removed.** Offline MIDI note transformations have an issue of
   their own.
3. **Each morph rack renderer owns its arpeggiator** and keeps its patch's behaviour, also at zero
   weight. Moving the pad causes no timing discontinuity. A renderer whose arpeggiator is on is
   therefore never skipped.
4. **The CLAP state defects are tracked separately**, and fixed before the arpeggiator merges if
   they prevent reliable parameter persistence or preset loading.

Also required: Panic ends latched arpeggios, also in our own hosted synth ("Panic" above); Evolve and
Randomize leave the arpeggiator alone; the clock contract stays minimal but covers transport
discontinuities, tempo changes and block subdivision; presets without arpeggiator settings load
with it off; there is one arpeggiator implementation.
