# Implementation plan — Channel arpeggiator

> Superseded on 2026-12-15 by `docs/plans/synth-arpeggiator.md` (ADR 0020). Its "Behaviour" section
> stays the reference for the modes, timing, pedal and latch of the synth's arpeggiator, with five
> changes: a tempo change while stopped applies to the rest of the step under way (the free clock
> follows the tempo curve), CC 120 and 123 drop their sender's latched keys too, the parameters are the synth's (60 to 65), a gate is measured at the tempo where its step
> starts, and On ends the directly played notes in the synth itself. The rest is history.

Status: accepted 2026-12-12 with the seven defaults and the amendments below (applied to
SPECIFICATION.md and TESTING.md); slices 1–5 implemented on branch `feat/arpeggiator` (manual
gates open, see "Not provable here") · Date:
2026-12-12 · ADR: `docs/adr/0018-channel-arpeggiator.md` · Requirements: **CORE-09** (new);
touches CORE-02 (rack), CORE-07 (undo), CORE-08 (automation, MIDI learn),
IO-01/IO-03 (MIDI input, recording), IO-06 (export uses the playback engine), SYN-10 (sustain,
voice modes), DATA-01 (project format), QUAL-01 (real-time path)

## Goal

Hold a chord, and the channel plays its notes one after another, in time with the song:
up, down, up and down, in the order you pressed them, at random, or as repeated chords, over one
to four octaves, at a rate from whole notes to 1/32 triplets. With **Latch**, take your hands off
the keys and keep shaping the sound (draw the waveform, randomize, morph) while the arpeggio
plays on. This is the specification's primary journey ("draw/drag a waveform while notes
sound") without a hand on the keyboard.

It belongs to the rack channel, as in FL Studio's channel settings, so it works with any
instrument there: the rawDAWg Synth, the sampler, a SoundFont, the morph rack or a hosted
CLAP/VST3 instrument. It sounds the same in playback, in export and after reopening. Its
controls can be automated, MIDI-learned and undone like any other parameter.

## Specification amendment (accepted 2026-12-12)

New row in SPECIFICATION.md §3 (Core workflow):

| ID | Requirement |
|---|---|
| CORE-09 | Channel arpeggiator: per rack channel, off by default, for every instrument (native and hosted). Modes up, down, up-down, down-up, as played, random and chord; tempo-synced rate including dotted and triplet values; 1–4 octaves; gate; latch. Sample-accurate and identical in playback and export; held keys follow the channel's sustain pedal; recording keeps the notes played; parameters automatable and MIDI-learnable; undoable; no stuck notes. |

New row in TESTING.md §2 (test families):

| Family | Content |
|---|---|
| T-ARP | Mode orders over octaves; grid placement against a rational tick→frame oracle across tempo changes and sample rates; block-size independence; first step at the key press; latch, pedal and source cancellation; property test of note pairing (no stuck, no stray note-off) under random input, switching, plan swaps and panics; worst-case block without allocation; take replay and export equal to playback. |

E2E-01 gains one step: "latch an arpeggiated chord, sculpt the waveform while it plays, Panic
stops it". `docs/verification/requirements.md` has a CORE-09 row.

## What exists today

| Piece | Where | What this plan does with it |
|---|---|---|
| A channel's staged events go to its instrument: sort, then `ch.processor.process(ctx)` | `crates/audio-engine/src/engine.rs`, `render_block` (step 4) | one call inserted between the sort and `process` |
| The recorder's echo is sent before any channel is processed | `engine.rs`, `send_echo` (called right after `schedule_block`) | untouched; it is why takes hold what was played |
| The project frame at every offset of a block, including a loop wrap inside it | `engine.rs`, `BlockMap::frame_at` | read by the stage for its grid |
| Tempo maps per mode, exact tick→frame | `Plan::tempo_for`, `TempoMap::tick_to_frame` / `tick_to_frame_rational` (`crates/transport`) | read by the stage; never accumulated |
| Processor slots: channels, then inserts; automation and parameter events address slots | `plan.rs` (`slot_layout`, `Slot`, `processor_of`, `built_at`), `schedule.rs` (`ScheduledParam.slot`) | `Slot::Arp(channel)` appended after the inserts |
| Instance lookup for automation targets, MIDI mappings, `SetInstanceState` | `crates/project/src/model.rs`, `Project::instance` / `instance_mut` | also finds `channel.arpeggiator` |
| Live state carried across a recompile | `Plan::migrate_from` | each channel's stage state moves by channel id |
| Per-channel event stage, bounded (`max_scheduled_events_per_block`, ≥ 16, default 4096) | `engine.rs`, `EventStage`; `crates/types/src/limits.rs` | sizes the stage's output buffer |
| Cancellation, Stop and panic reach instruments as `AllNotesOff { source }` / `Reset` in the stage | `engine.rs` (`cancel`, `release_all_scheduled`, `GlobalPanic`) | the stage clears the keys they cover, then passes them on |
| One sustain pedal per MIDI channel, last presser decides | ADR 0012; `SustainTable` in the instruments | the same rule for keys the stage holds |
| Voice modes Poly, Mono retrigger, Mono legato | `crates/synthesizer/src/patch.rs`, `VoiceMode` | unchanged (gate 100 % into Mono legato glides) |
| Instrument views: synth panel, generic instrument panel (sampler, SF2, morph, hosted) | `crates/app/src/ui/synth_panel.rs`, `instrument_panel.rs` | an **Arp** strip at the top of both |
| Channel rack rows; duplicate a channel with its settings | `crates/app/src/ui/channels.rs`, rack in `ui/mod.rs`; `Command` in `crates/project/src/commands.rs` | an **ARP** badge; duplicates copy the arpeggiator with a new instance id |

So every note a channel plays already meets in one sorted list per block, after the recorder
has taken its copy and before any instrument sees it. That is where the arpeggiator goes:

```text
typing keys, mouse ─┐  command queue
MIDI device thread ─┼─ live queue ──> per-channel event stage (sorted) ──┬──> recorder echo (what you played)
transport schedule ─┘                                                    │
                                                                         └──> arpeggiator stage ──> instrument
                                                                              (BlockMap, tempo map)  (synth, sampler, SF2,
                                                                                                      morph, hosted plugin)
```

## Behaviour (the acceptance reference)

### Controls

The parameters of instance type `native.arp`, IDs permanent once released:

| ID | Key | Name | Values | Default |
|---|---|---|---|---|
| 0 | `arp.on` | On | off, on | off |
| 1 | `arp.mode` | Mode | Up, Down, Up-down, Down-up, As played, Random, Chord | Up |
| 2 | `arp.rate` | Rate | 1/1, 1/2, 1/4D, 1/2T, 1/4, 1/8D, 1/4T, 1/8, 1/16D, 1/8T, 1/16, 1/16T, 1/32, 1/32T (3840, 1920, 1440, 1280, 960, 720, 640, 480, 360, 320, 240, 160, 120, 80 ticks: all whole ticks at PPQ 960) | 1/16 |
| 3 | `arp.octaves` | Octaves | 1–4 | 1 |
| 4 | `arp.gate` | Gate | 5–100 % of the step | 50 % |
| 5 | `arp.latch` | Latch | off, on | off |

Stored state (`state_version` 1), with enums as stable strings (PROJECT_FORMAT.md §1):
`{"on": false, "mode": "up", "rate": "1/16", "octaves": 1, "gate": 0.5, "latch": false}`.

### Which keys it plays

- **A key** is a pitch held by at least one press. A press records its source, note id, MIDI
  channel and velocity. A second press of a held pitch (another device, the typing keyboard)
  adds a press to the same key, and the key takes the latest press's velocity and MIDI channel.
- **A key leaves** when its last press is released, unless the sustain pedal of a press's MIDI
  channel is down (then when that pedal lifts) or Latch holds it.
- **Sustain pedal** (decision 2): CC 64 at or above half is down. There is one per MIDI channel,
  and the last input to press or lift it decides (ADR 0012). The stage keeps the pedal for the
  keys it holds and does not pass CC 64 to the instrument, so the steps stay detached. CC 121
  (Reset All Controllers) lifts it and passes on.
- **Latch:** keys stay after release. Once every key has been released, the next key pressed
  starts a new chord and the latched keys go. A key pressed while others are still held joins
  them, also one pressed on the frame another is let go (the frame's events are simultaneous). Turning Latch off drops the keys nobody holds.
- **Note ends from a sender:** CC 123 (All Notes Off) and CC 120 (All Sound Off) release the
  sender's presses on that MIDI channel, as note-offs do (the pedal and Latch still hold them),
  and end the sender's sounding notes there with note-offs. CC 120 then passes on (it silences
  the channel, every source's voices, in a native instrument as in a plugin). CC 123 is the
  release of those notes together: an instrument that takes it so (the native instruments,
  `Processor::takes_sender_all_notes_off`) is passed it instead of the note-offs (a mono patch
  then keeps the pitch it would, review 6359260330); another gets only the note-offs, oldest
  press first, never the controller, which a hosted plugin would take for every source's notes
  on the channel (review 6355865288).
- **Cancellation:** `AllNotesOff { source: Some(_) }` (a device ended, the transport's Stop)
  drops that source's presses and lifts the pedals it pressed. `AllNotesOff { source: None }`
  (the engine's panic of every source, Escape) and `Reset` drop every key, latched ones
  included, and stop the arpeggio. All of these are then passed to the instrument unchanged, so
  it ends the source's sounding notes.

### In what order

The values are every key transposed by 0 … octaves−1 octaves, at most 127.

| Mode | Next step |
|---|---|
| Up | the lowest value above the last played; after the highest, the lowest |
| Down | the mirror of Up |
| Up-down | up to the highest, then down to the lowest, turning points once (C E G E C E G …) |
| Down-up | the mirror of Up-down |
| As played | keys in the order first pressed, octave by octave; a key removed before its turn is skipped, and the key due next stays due |
| Random | any value, uniformly, from a xorshift seeded when the chord starts: from the chord's start tick while the transport plays, from a running count while it is stopped |
| Chord | every key at once, one octave higher each step, back to the first after the last |

A chord starts when the set goes from empty to not empty: the position resets. Keys added
during a chord join the cycle where their pitch (or press order) puts them, and nothing
restarts. With one value, every mode repeats it. The events of one frame are simultaneous: the
arpeggiator takes them all, settles what they did to the presses (key-ups, the pedal, a take's
unlatches), and only then decides: a chord starts at a frame when keys are held after it and
none of them was there before it. A key let go and another pressed on the same frame starts a
chord, whichever comes first; a press the pedal keeps on that frame goes on with the new one.

### When

- **The first step of a chord sounds at the frame of the key press that started it.** No added
  latency. Whatever is held at that frame plays; keys of the same chord struck a little later
  join from the next step.
- **While the transport plays,** every later step falls on a grid line of the rate (a multiple
  of its ticks from tick 0), converted to a frame once through the mode's tempo map (Pattern
  mode: the pattern tempo). The first step takes the grid line nearest to its key press (on a
  tie, the earlier one), and the next step falls on the grid line after it, so a chord struck
  5 ms before the beat does not flam. Tempo changes in Song mode move the grid lines exactly.
- **While it is stopped** (and during a count-in), step n of a chord sounds at the anchor plus
  round(n × the step's length in frames at the tempo at the playhead). The anchor is the first
  step's frame, and n is counted from it, never accumulated.
- **Play, a seek and a loop wrap** move the next step to the first grid line at or after the new
  position. Stop continues on the free clock from the last step.
- **A rate change** applies from the next step. The sounding step keeps its gate. While
  playing, the next step is the new rate's first grid line after the change. While stopped, it
  is the sounding step's start plus the new length, or the change's own frame if that has
  passed. A tempo change while stopped re-anchors the same way.
- **Gate:** a note ends max(1, round(gate × the step's length in frames)) after it starts. The
  length is measured to the next grid line as known when the step starts. At 100 % the note-off
  falls on the next step's frame and is ordered before that step's note-on (ARCHITECTURE.md
  §4 tie-break).
- **Velocity:** each note has its key's velocity.

Worked example: 120 BPM, 48 kHz, 1/16 (240 ticks = 6000 frames), gate 50 %, Up, C4 E4 G4
pressed at frame 0 with the transport playing from tick 0. Note-ons C4 at 0, E4 at 6000, G4 at
12000, C4 at 18000 and so on; each note-off 3000 frames after its note-on.

### Switching on and off

- **On** (a click, automation, a MIDI controller) while keys are held: the notes sounding
  directly end at that frame, and the keys arpeggiate from that frame as a chord start. Where
  the instrument's pedal is down, it gets a pedal lift at that frame, so those notes really
  end. From then on the stage keeps the pedal.
- **Off:** the arpeggio's notes end at that frame, and keys held only by Latch go. Keys still
  held stay silent until pressed again (no retroactive attack, ARCHITECTURE.md §4). Where the
  player's pedal is down, the instrument gets it pressed at that frame, so the next keys are
  sustained as the foot says.
- While off, the stage passes every event on unchanged. It still keeps the held keys, so that
  On can take them over.
- The instrument's pedal is settled once a frame's switches and inputs are in: up while on, the
  player's while off. A switch and a pedal event of the same frame end as the player has the
  pedal, whichever source sent it.

### What passes through

| Event | While on |
|---|---|
| Note-on, note-off | taken; the instrument gets the arpeggio's notes |
| CC 64 | taken (the pedal rule above) |
| CC 120, CC 123 | release the sender's keys on that MIDI channel, end the arpeggio's notes of that sender there with note-offs; CC 120 then passes, CC 123 stays in the stage |
| CC 121 | lifts the stage's pedal on that MIDI channel, and passes |
| Pitch bend, other CCs, channel pressure | pass, in order |
| Parameter and modulation events for the instrument | pass, in order |
| Polyphonic pressure, per-note expression of a held key | not applied (accepted limitation), but volume: each step a press plays starts at the press's per-note volume (a VST3 silent note-on's 0, so its steps are silent) |
| `AllNotesOff { source: Some(s) }` (a source's cancellation) | clear that source's keys and end the arpeggio's notes of it with note-offs; not passed (nothing of that source sounds directly while on, and a hosted plugin cannot be told one source's all-notes-off) |
| `AllNotesOff { source: None }` (a panic), `Reset` | end the arpeggio's notes with note-offs on their MIDI channels, clear every key, then pass |
| A note Arpeggiate wrote out (`Note::arpeggiated`) | passes as it is, on or off; a panic ends it with a note-off (the engine drops the schedule's releases then) |

The arpeggio's notes carry the source and MIDI channel of the key they play, and ids from the
stage's own counter. Direct notes and arpeggio notes never sound at the same time on one stage
(the switch ends one before the other starts, and the stage sends no direct note it could not
end), so their ids cannot be confused, also through `host_note_id` in a hosted plugin.

### What you see

- **Arp strip** at the top of every instrument view (synth panel F8, the instrument panel of
  the sampler, SoundFont, morph rack and hosted plugins), on one row:
  `Arp [On] · Mode [Up ▾] · Rate [1/16 ▾] · Octaves [− 1 +] · Gate [━━━ 50 %] · [Latch]`.
  Each control is a parameter widget like the synth's: live while dragging, one undo step per
  gesture, right-click for reset, value entry, automation clip and MIDI learn, accessible names
  `Arp On`, `Arp Mode`, and so on. Tooltips in plain words, for example Rate: *How long each step
  lasts: 1/16 is four steps a beat. T = triplet, D = dotted.* The strip is visible from the start,
  off. The first change creates the channel's arpeggiator, in the same undo step.
- **Rack row:** an **ARP** badge on a channel whose arpeggiator is on. A click opens the
  channel's instrument view.
- **Status line:** *Arpeggiator: keys beyond 32 are not played* when the bound is hit (counted
  per channel).
- The piano roll and step rack show the notes played (chords), unchanged.

## Design

### The stage (`crates/audio-engine/src/arp.rs`, new module)

- `Arp`: settings, a press table `[Press; 128]`, the key set (bitset of 128 pitches plus press
  order), the pedals (`[Option<SourceSlot>; 16]`), the cycle position, the clock (`Grid` while
  playing or `Free { anchor, step_frames }`), the pending note-offs `[PendingOff; 128]`, the
  next own note id, the RNG and the dropped-key counter. All fixed-size; built and sized off the
  audio thread.
- `Arp::run(&mut self, input: &[TimedEvent], params: &[TimedEvent], clock: &StepClock) ->
  &[TimedEvent]`. It merges three things in frame order: the input events, its own parameter
  events (from its slot, applied sample-accurately), and the steps and pending note-offs due in
  the block. It returns the instrument's events in schedule order (`schedule_cmp`), from an
  output buffer it owns (sized by `Arp::prepare_for` off the audio thread). `StepClock` carries
  the block's transport spans as the `BlockMap` has them, the mode's tempo map, the sample rate
  and whether the transport plays. The stage has no engine reference, so unit tests drive it
  with hand-made spans.
- Internal time is the stage's own clock (frames since it was built, carried across plan
  swaps). Gates and the free clock are measured on it; grid lines come from project ticks.
  Contiguous project spans form a "run": Play, a seek or a loop wrap starts a new run, which is
  how the first step's skipped grid line is scoped.
- `Arp::take_live_state` (and `Processor::migrate_from`) moves the live state into a new
  stage; the new stage's settings are queued and applied at the next block's start, as
  parameter changes (`Arp::queue_settings`). `Arp::is_idle` tells the engine when a stage that
  is off has nothing left to do.
- `impl Processor for Arp` covers descriptors, `param` / `set_param`, `save_state` /
  `load_state` and `param_text` for the UI mirrors and the generic parameter machinery. Its
  `process` is never called by the engine (it leaves audio untouched if it were).
- The same pure step generator serves slice 5's piano-roll command.

### Engine

- `ChannelNode.arp: ArpNode`, present on every channel: `Arp` plus its output buffer. It is off
  when the channel has no arpeggiator. The node is sized at compile time for stage capacity +
  (most steps a block can hold + 1) × 32 notes × 2 + 128. Most steps a block can hold: the
  plan's maximum block divided by the shortest step (80 ticks at 400 BPM at the plan's rate),
  rounded up.
- `render_block`, step 4, per channel: sort the stage (as today). If the arpeggiator is on, or
  has notes or presses to settle, run it and give `process` its output buffer. Otherwise give
  `process` the stage as today: the identity path, so invariant 1 holds by construction and is
  tested.
- `Slot::Arp(ci)`, after the inserts in `slot_layout` (compiler and scheduler). Its staged
  events are the arpeggiator's parameter events, read by `run`. `processor_of`, `built_at` and
  parameter reports handle the new slot kind.
- `Plan::migrate_from`: each channel's `Arp` live state moves to the new plan's node of the same
  channel id, whatever changed. Settings come from the new plan and apply from the next step.
- `EngineStatus.arp_dropped_keys` (atomic counter), shown by the status line.
- `cancel`, `release`, Stop and the global panic are unchanged: their events reach the stage in
  the channel's stage, in order, and the stage reacts as above.

### Project

- `Channel.arpeggiator: Option<Instance>`, `#[serde(default, skip_serializing_if =
  "Option::is_none")]`; `native_types::ARP = "native.arp"`.
- `validate`: the instance must be native `native.arp` with valid state (known mode and rate
  strings, octaves 1–4, gate in 0.05–1, finite). Otherwise the project is refused with the
  channel's name, like any other invalid instance state. Its id is unique among instances.
- `Project::instance` / `instance_mut` include it, so automation curves, MIDI mappings and
  `SetInstanceState` (one undo step per gesture, as for the synth) work unchanged.
- `Command::SetChannelArpeggiator { channel, arpeggiator: Option<Instance> }` creates it (the
  strip's first change, in the same undo step as that change; its inverse removes it).
- Duplicate channel and Duplicate with notes copy it with a new instance id. Deleting a channel
  deletes it, and its automation curves become orphans as today.
- PROJECT_FORMAT.md §3, `channel`: an amendment sentence for the optional field.

## Scope

**Changes:** the new `arp.rs` module and its `Processor` implementation; `ChannelNode`, `Slot`,
`slot_layout`, `processor_of`, `built_at`, `migrate_from` and `render_block`; one
`EngineStatus` counter; `Channel.arpeggiator`, its validation, the instance lookup,
`SetChannelArpeggiator`, channel duplication; the Arp strip, the rack badge and the status line;
fixtures (`fixtures/demo-arp.rawdawg`); tests; the user guide; ADR 0018; the amendments
(SPECIFICATION CORE-09, TESTING T-ARP, ARCHITECTURE §4, PROJECT_FORMAT §3); `requirements.md`;
`PROGRESS.md`.

**Untouched:** the instruments (synth, sampler, SF2, morph rack), their patches and presets; the
exported CLAP/VST3 plugins; the plugin host adapters; the recorder, the take and the
`Recorded` queue; the live route and the command queue (ADR 0011); the schedule's note and
controller compilation; SMF import/export; the project schema version; the typing keyboard; the
browser's and Evolve's previews that do not play through a channel.

## The channel note stage (amendment, owner decision 2026-12-14)

Seven review rounds on PR #81 (reviews 6324340546 to 6325509934) found note-pairing gaps where
keys overflowed the stage's tables, each patch adding a table or a flag the next round broke.
The owner chose to stop patching and redesign: the channel's note stage is the permanent
authority over note admission and release ownership for **every** rack channel, with or
without an arpeggiator. Arpeggiation is an optional transformation inside it, never another
delivery path.

**Scope.** Changes: the stage (`crates/audio-engine/src/arp.rs`), how the plan and the engine
build and run it (`plan.rs`, `engine.rs`), the event capacities the hosting adapters and the
exported plugins share (`rawdawg_types::limits`), and Arpeggiate's checks (the stage no longer
refuses for room, so the conversion's room bound goes). Unchanged: the scheduler (its pool,
admission and attack ids), the engine's per-channel event stage, live routing, the recorder's
echo (taken before the stage), the instruments, and the project format.

**The model: one release ledger.** Each channel's stage keeps one ledger of keys (every source
and MIDI channel together). A key enters it at its note-on and leaves at the release that ends
it. A key is either *forwarded* (the instrument got its attack, and the stage owes it exactly
one release) or *taken* (the arpeggiator holds it; the instrument never got it). Besides keys,
the stage owes a note-off to each note of its own still sounding (`pending`). That is all the
state there is: no watching mode, no raw-input path, no table of forgotten or lost keys.

**Invariants** (they replace invariants 1, 2 and 9 below where they differ):

- **N1, admission.** The stage sends an attack only if it owns its release: a key in the ledger
  (forwarded) or a pending note of its own. A step Arpeggiate wrote out is a forwarded key like
  any other, on or off, which the arpeggiator never steps, never gives up at a switch and never
  counts among its keys (review 6355865288: outside the ledger, a panic of its channel alone
  had no release to send for it). An attack it cannot own is refused and counted, never sent.
- **N2, one release each.** Every forwarded attack gets exactly one release from the stage: at
  its key-up, or when the stage gives the key up (its sender's CC 120/123 on its MIDI channel,
  its source's cancellation, a panic, a switch to On). A group given up at once gets its
  releases oldest press first; at its sender's CC 123, an instrument that takes it as their
  release together gets that controller as their one release (review 6359260330). Every note of its own gets exactly one
  note-off (its gate, a switch to Off, a cancellation, a panic). Every pedal it passed down it
  lifts itself at a cancellation of its source and at a panic, and the hosting adapters add no
  release of their own (the VST3 adapter's end of what is still sounding at a panic consumes
  each note once). The stage delivers the events of one frame and kind in the order it sent
  them, so a lift and a press that follows it arrive in that order.
- **N3, no foreign release.** The stage passes a key-up only for a forwarded key in its ledger.
  A key-up of a refused, taken or already ended key never reaches the instrument (in a plugin
  that addresses notes by key, it could end another).
- **N4, no arpeggiator or off.** The instrument gets the channel's events as they come, except
  that a key beyond the ledger is refused with its key-up, a key-up with no key is dropped, a
  key the stage gives up (CC 120/123, cancellation, panic) gets its own note-off there, and
  CC 123 reaches only an instrument that takes it as its sender's release (the native ones,
  which then get it as before and none of those note-offs). Every
  existing project and fixture renders bit-identically (none overflows the ledger).
- **N5, bounded and partition-free.** In one block the stage sends at most
  `Arp::delivery_bound` events (below). Within the supported envelope (the arpeggiator's timing,
  On, Off or the Rate, changes at most at 16 frames of one block of the largest size), nothing
  is refused for room and no step is dropped, so what the stage sends depends only on the
  events, their frames, the spans, the tempo map and the settings, never on how the engine cuts
  blocks. A change of timing at a 17th frame of a block waits for the next block (counted): the
  only partition-dependent case, and it never delays a release.
- **N6, one stage per channel, carried.** Every channel has its stage from the moment the plan
  holds the channel. Creating an arpeggiator changes the stage's settings; removing one
  switches it off (N2's releases apply). A plan swap carries the whole stage by channel id. A
  removed channel takes its stage with its instrument.

**The output budget.** With `I` the channel's event stage (4096), `K` the ledger (512), `P` the
pending notes (128), `S` the most grid steps in one block (shortest rate, fastest tempo,
largest block, the plan's sample rate: 17 at 44.1 kHz and 8192 frames) and `W` the frames of
a block at which the timing may change (16): each input event passes at most once (`I`); each
note-on causes at most two events beyond itself (the release the stage owes when it gives the
key up, or, while on, the chord-start note it starts and that note's note-off), so `2I`; the
keys and pending notes carried in from earlier blocks owe at most `K + P` releases, and the
pedals carried in down at most 16 lifts (a cancellation lifts its source's); grid steps send at
most `S × 32` notes and as many note-offs; and each change of timing adds at most 16 pedal
events and either a 32-note chord start or one more grid step (a Rate change re-aligns the
grid), with their note-offs. So `delivery_bound = 3I + K + P + 16 + 64·S + W·(16 + 64)`, and a
block takes `S + W` grid steps. The buffers that hold it are shared by every
channel of an engine (channels render one after another), so a channel costs its ledger, not
an output buffer. The hosting adapters and the exported plugins take that many events in a
block (`rawdawg_types::limits::MAX_BLOCK_EVENTS`).

**Limits, kept distinct.** Sequencer (engine): 2048 scheduled notes sounding across channels,
4096 events per channel and block, 256 recorded controllers a block. Channel admission (the
stage, every channel): 512 keys at once per channel and the delivery bound. Arpeggiator: 32
distinct pitches arpeggiated (a 33rd is refused while on), 128 notes of its own sounding (the
earliest ends first), 4 octaves, 16 switches a block.

**Failure model.** More than 512 keys at once on a channel (any sources, pattern notes too):
the extra attacks are refused and counted, and their key-ups dropped; nothing sticks. A 33rd
pitch while on: refused the same way. The 129th note of its own: the earliest ends first. A
17th switch in a block: waits for the next block. A key-up with no key: dropped. A plan swap,
creation or removal of an arpeggiator, an instrument rebuilt or replaced (it ignores the
releases of notes it never started), a channel deleted, a panic, Stop, a cancellation, CC
120/121/123, the sustain pedal: each keeps N1–N3.

**Accepted limitations.** A plugin that addresses notes only by MIDI channel and key cannot tell
two sources' notes on one key apart (as before). Keys held across an audio restart are not
arpeggiated until pressed again (as before).

**Verification.** Property-based tests (seeded generators, many cases) drive the stage with any
mix of sources, MIDI channels, repeated pitches, overflow sizes past 512, the sustain pedal,
CC 120/121/123, cancellations, panics, switches, latch, mode changes and plan migrations
(creation and removal included), cut into random block partitions, and check N1–N5 with an
instrument model that refuses stray releases and reused ids, plus the same output for every
partition. The engine runs them with the native synth; the hosted tests run them through the
real exported synth as CLAP (with CLAP notes, and with the adapter forced to MIDI only) and as
VST3. Memory and real-time cost are benchmarked (`docs/verification/benchmarks`).

## Invariants

1. **Absent or off changes nothing.** A channel without an arpeggiator gives its instrument
   exactly the events it gets today, in the same order. So does a channel whose arpeggiator is
   off, once nothing is left from the time it was on: no notes of its own to end, and no key
   pressed then still held. Every existing project and fixture renders bit-identically.
2. **Note pairing.** The stage never passes or sends a note-off for a note-on the instrument
   did not get through it. Every note-on the stage sends gets exactly one note-off: its gate, a
   switch to off, a cancellation of its source, Stop (for the transport's keys) or a panic.
   This holds under any well-formed input (each note-off after its note-on) and any order of
   switches, latch and pedal changes, plan swaps, cancellations and panics. While the stage is
   off, it passes the input on as it comes (invariant 1). Keys it took while on stay taken after
   it is switched off: their key-ups are not passed (also for a key beyond the bound, or one a
   panic, a cancellation or CC 120/123 released while it was still down; at most 64 such keys
   are remembered at once, counted beyond). As for the engine's own scheduled notes, an
   instrument rebuilt or replaced while the stage has notes sounding starts silent and ignores
   their note-offs (`Engine::on_plan_changed`).
3. **Determinism.** The stage's output depends only on its input events and their frames, the
   transport's spans, the tempo map, the sample rate and the settings. It does not depend on the
   block size, thread timing or the UI. Offline export of a project equals its playback, bit for
   bit.
4. **The grid.** While the transport plays, every step after a chord's first starts on a grid
   line of the rate, at the frame the tempo map gives for that tick (one rounding, no
   accumulation), also across tempo changes and after an hour.
5. **No added latency.** A chord's first step sounds at the frame of the key press that started
   it.
6. **Takes hold what was played.** The recorder gets the input events, never the arpeggio's.
   A committed take replays through the same stage to the steps heard live (within the take's
   tick resolution for a chord's first step).
7. **Sources stay apart.** Cancelling a source removes its keys and nothing else: keys another
   input holds keep arpeggiating. Stop removes the transport's keys. Panic (Escape) stops every
   arpeggio, latched ones included.
8. **One pedal per MIDI channel** for the keys the stage holds (ADR 0012): the last input to
   press or lift it decides.
9. **Real-time.** No allocation, deallocation, lock, I/O, formatting or panic on the audio
   thread. Work per block is bounded by the stage capacity plus steps × 32 notes. The output
   never exceeds its preallocated buffer.
10. **Edits while playing carry the stage.** A plan swap keeps held and latched keys, pedals,
    the cycle position, the clock and every pending note-off. Changed settings apply from the
    next step, without restarting the cycle.
11. **Persistence.** A project without an arpeggiator loads and saves byte-identically to
    before. With one, save and reopen give the same settings and the same render.
12. **Undo.** One gesture on the strip is one undo step. Undo of the first change removes the
    arpeggiator, and with it its automation and MIDI mappings, as for any removed instance.

## Failure model

- **Invalid state in a file** (unknown mode or rate, octaves 0 or 5, gate outside 0.05–1, a
  non-finite number, another type id in the field): the project is refused by validation with
  the channel's name, never clamped silently.
- **Parameter values from automation, MIDI or the UI outside 0…1** are clamped by the
  descriptor mapping, and stepped values snap to a valid step.
- **Floods** (superseded by "The channel note stage"): more than 512 keys at once on a channel
  (the ledger), or a 33rd distinct pitch while on: the extra attacks are refused and counted,
  their key-ups dropped. No stuck note.
- **Extremes:** 400 BPM at 1/32T at 192 kHz with an 8192-frame block, Chord mode, 32 keys, 4
  octaves, beside a full block of input. The output fits the delivery bound by construction and
  nothing is refused for room. A loop shorter than a step can put more grid lines in one block
  than the bound counts (each wrap starts at a grid line): grid steps beyond it in one block are
  skipped and counted (`Arp::dropped_steps`).
- **Any event order** the engine can stage. A note-on and its note-off sent at one frame reach
  the stage one frame apart (ADR 0011's source ordering), and the press is taken and released
  there. A note-off for a press the stage does not have, a pedal lift with no press, CC 123
  with no notes, and a cancellation of a source with no keys are each a no-op for the stage
  while on, and pass as they come while off.
- **Engine events at any frame:** Stop, Play, seek, loop wrap inside a block, a plan swap, a
  switch to off, a latch change, a rate change, the instrument rebuilt (preset load) or
  replaced, the channel deleted (the stage goes with it, and so do the instrument's voices).
- **Audio restart** (device change, recovery): a new engine starts with an empty stage. Keys
  held across it are not arpeggiated until pressed again (as notes today).

## Accepted limitations

- The exported CLAP/VST3 synth has no arpeggiator, and synth presets do not carry its settings
  (decision 1).
- Patterns, takes and MIDI export hold chords, not steps; Arpeggiate (slice 5) writes the steps
  as notes on request. It writes one pass from the pattern's start (a latched arpeggio carried
  over a loop wrap is not part of it), a note it writes ends at the pattern's end at the latest,
  and with only some notes selected the others are arpeggiated without them afterwards. A
  written note plays as it is; nothing turns it back into a key for the arpeggiator.
- In a block whose input fills the channel's event stage (thousands of events at once), new
  arpeggio notes wait for room and a switch to On waits for the next block (counted); releases
  and the pedal's hand-back always go out.
- Arpeggiate refuses a pattern denser than playback takes in a block of any size up to 8192
  frames, cut anywhere and across the loop: more than 256 recorded controllers, or 4096 events
  on the channel (less what a restore of its recorded controllers and automated values writes
  after an edit while playing or a seek) or in the arpeggiator's automation, before or after the
  edit; more notes sounding across the pattern's channels than the scheduler keeps (2048);
  steps whose block, wherever playback cuts it, would leave them no room (playback then puts
  some off or drops them, so what it plays depends on the audio buffer); keys to arpeggiate, or
  steps it would write, that could find the channel's ledger (512) full among every note the
  channel plays, steps written before included (review 6359260330). It also refuses a lane
  that would hold more than 200 000 notes. Its bounds keep a margin (a block either side of a
  step, two blocks before a note for the release a full stage puts off), so in a pattern dense
  enough to come near them it may refuse what playback with some buffers would play.
- Polyphonic pressure and per-note expression of a held key are not applied to the arpeggio's
  notes.
- Replay matches live within the take's tick resolution: a chord's first step, and a step that
  falls within a tick of a key press or release (live, one source's events of one frame reach
  the stage a frame apart, ADR 0011; the take stores them on one tick). Keys held before
  recording started are not in the take (ADR 0012).
- After Play, a seek or a loop wrap, the next step can be shorter than the rate. A rate change
  applies from the next step.
- Random repeats its sequence for a chord started at the same tick while playing (loops and
  exports repeat). While stopped it varies.
- More than 512 keys at once on one channel (every source together, with or without an
  arpeggiator), or more than 32 distinct pitches while the arpeggiator is on: the extra keys are
  not played (counted, shown). Chord mode plays at most the 32 lowest keys a step.
- A loop shorter than a step, at the highest rates: grid steps beyond the per-block bound are
  skipped (counted).
- The live engine stages events for the first 128 processor slots only (issue #60, open before
  this feature: channels, then inserts, then arpeggiators). In a project with more, an
  arpeggiator's parameter changes and automation are dropped live (counted) while export plays
  them; channels past the 128th get no events at all.
- Older rawDAWg ignores the field: chords play unarpeggiated there, and saving there drops it.
- A latched arpeggio played live keeps going after Stop (it is live input, like a held key).
  Panic, Latch off or On off stops it.
- Auditions that do not play through the channel (browser previews, Evolve's own previews) are
  not arpeggiated. Slice 2 checks which previews go through the channel (the preview overlay of
  ADR 0016) and the user guide says which are.

## Slices

Each slice ends with the checks of `AGENTS.md` green, its tests mutation-checked, and a usable
checkpoint.

1. **The stage, alone.** `arp.rs`, `StepClock`, descriptors and state. Tests A1–A3, A5–A8,
   A10–A13 at unit level, against hand-made spans and a rational oracle, and a unit version of
   A4 (the stage alone, fed one input in blocks of different sizes).
2. **Engine and project, headless.** The model field, validation, instance lookup, the
   command, duplication; `ArpNode`, slots, migration, the `render_block` hook, the status
   counter. Tests A4, A9, A14, A16, A17, A19, A20 and the allocation guard. Checkpoint: `cargo
   xtask render --project fixtures/demo-arp.rawdawg --output arp.wav` renders an arpeggio, and
   the headless verify suite gains a check of its onsets against the oracle.
3. **The strip and the badge.** UI, gestures, undo, menus (automation, MIDI learn), status
   line. Tests U1–U6, A15 (take replay through the real app). User guide: a new
   **Arpeggiator** paragraph after the channel rack's and a line in "Help". `requirements.md`
   CORE-09 row, `PROGRESS.md`.
4. **Hosted instruments.** A18 with rawDAWg's exported synth hosted as CLAP and VST3. Docs:
   what a hosted plugin receives (notes with ids per `host_note_id`, no CC 64 while on).
5. **Write the arpeggio as notes** (separable; decision 6). Piano roll **Arpeggiate** on the
   selected notes (or all): one undo step replaces them with the steps the stage plays in
   Pattern mode (the lane's controllers and the pattern's automation of the arpeggiator
   included), through the stage itself. The written notes are marked (`Note::arpeggiated`) and
   the arpeggiator passes them as they are, so the pattern sounds as before and the arpeggiator
   stays as it is. Each written note starts where the step did; it ends on the nearest tick (a
   note's length is whole ticks), within half a tick of where the step ended. The conversion has
   playback's event budget and writes nothing when it could not write the arpeggio whole. Test
   A21 renders the pattern before and after the edit (bit-identical where gates end on ticks)
   and bounds the ends of a gate between ticks.

## Verification criteria

### Automated (each run first against a deliberately broken implementation)

| # | Test | Where | Mutation that must fail it |
|---|---|---|---|
| A1 | Each mode over C4 E4 G4 at 1/16, 120 BPM, 48 kHz, 1 and 3 octaves: Up C E G…, Down, Up-down C E G E C E (turning points once), Down-up, As played (pressed G C E → G C E), Random (only held values, same sequence twice for one start tick), Chord (three notes a step, octave up each step) | `arp.rs` tests | repeat the turning point; wrap Up to the last value; Chord without the octave step |
| A2 | Gate: a note lasts max(1, round(gate × step)) frames; at 5 % and 100 %; at 100 % the note-off shares the next note-on's frame and comes first in schedule order | same | gate in ticks instead of frames; note-on before note-off at a shared frame |
| A3 | Grid: while playing, step frames equal `tick_to_frame_rational` of the grid lines (rounded once) at 44.1, 48 and 96 kHz, across Song-mode tempo changes (120 → 97 → 400 BPM), and after one hour of 1/32T steps with no drift | same, plus `crates/audio-engine/tests/engine.rs` | accumulate f32 step lengths; take the step length at the chord start only |
| A4 | Block-size independence: one input rendered with blocks of 64, 256, 1000, 4096 and random sizes gives the same instrument events and a bit-identical native synth render | `engine.rs` tests | place steps relative to each block's start |
| A5 | First step: at the key press frame, stopped and playing; a press 5 ms before a beat → next step one step after the beat; 5 ms after → also; a key of the chord 10 ms later joins from step 2 | `arp.rs` | first step at the next grid line; slot by floor instead of nearest |
| A6 | Chord changes: a key added mid-cycle joins in pitch order without a restart; a key removed before its turn is skipped; the position resets only when the set empties | same | reset the position on every key change |
| A7 | Latch: release all → keeps playing; next press after a full release replaces; a press while one is held adds; Latch off drops unheld keys; Panic clears latched keys | same | Latch keeps keys after Panic; a new press adds instead of replacing |
| A8 | Pedal: keys released under the pedal stay until it lifts; one pedal per MIDI channel, last presser decides (two sources); CC 64 never reaches the instrument while on; CC 121 lifts it; with the stage off CC 64 passes as today | same | pedal per source; forward CC 64 |
| A9 | Sources: a device's cancellation drops its keys and keeps the typing keyboard's arpeggiating; Stop drops the pattern's keys and keeps live ones; a global panic drops all; afterwards the synth, sampler and SF2 output decays to silence | `engine.rs` tests | ignore `AllNotesOff { source }`; clear all keys on any cancellation |
| A10 | **Note pairing (property test):** random streams of note-ons/offs from 3 sources on 2 MIDI channels, pedals, CC 120/121/123, switches on/off, latch, rate changes, cancellations, panics and plan swaps (well-formed per source): every note-off the instrument gets matches a note-on it got, every note-on gets exactly one note-off by the end, no id is reused while sounding | `arp.rs` + `engine.rs` (proptest) | forward the note-off of a key pressed while on; drop pending offs on a rate change |
| A11 | Switching while held: On ends direct notes at the switch frame and starts the arpeggio there; Off ends the arpeggio's notes there; held keys stay silent until pressed again | `arp.rs` | retroactive note-on at Off; no note-off for direct notes at On |
| A12 | Pass-through: bend, CC 1, channel pressure and instrument parameter events arrive unchanged and in order; poly pressure / note expression of a held key do not arrive (as documented) | same | drop pass-through events when on |
| A13 | Bounds: 129 presses and 33 pitches → the extras are counted and never stuck; the worst-case block (400 BPM, 1/32T, 192 kHz, 8192 frames, Chord, 32 keys, 4 octaves) renders under the allocation guard with zero heap operations and fits the buffer | `arp.rs`, `engine.rs` | size the buffer from steps alone; grow a `Vec` |
| A14 | Edits while playing: a fader move, an instrument preset load, a rate change and an unrelated insert's edit each swap the plan mid-arpeggio: position, latched keys and pending note-offs carry over (event log equal to the run without the swap, apart from the changed rate's steps); undo of the arpeggiator's creation while playing ends its notes | `engine.rs` tests | rebuild the stage on swap; migrate only when settings are unchanged |
| A15 | Take replay: record a held chord (typing keyboard, and a MIDI device through the live queue) with the arpeggiator on; the take holds the chord's notes, not the steps; the committed pattern replays to the same note-ons the instrument got live (frames within one tick for each chord's first step, exact after it) | `crates/app/src/ui/tests.rs`, like `a_take_replays_the_sustain_pedal_as_it_was_heard_live` | echo the stage's output to the recorder |
| A16 | Export equals playback: the offline renderer's WAV of `demo-arp.rawdawg` equals the engine's live render of the same pattern and song, bit for bit | `engine.rs` / `xtask verify` | use the free clock while exporting |
| A17 | Persistence: with an arpeggiator, save → reopen → identical state and render; without one, `project.json` is byte-identical before and after the change; each invalid state is refused with the channel's name; duplicate copies with a new id | `crates/project` tests, app save/reopen test | `#[serde(skip)]`; duplicate keeps the id |
| A18 | Hosted: rawDAWg hosting its own exported synth (CLAP and VST3) behind an arpeggiator renders as the native synth behind it does, within the tolerance of `note_expression.rs` | `crates/plugin-host/tests` | strip the source from the arpeggio's notes |
| A19 | Random determinism: two exports identical; each loop pass identical; two chords at different ticks differ; stopped, consecutive chords differ | `arp.rs`, `engine.rs` | seed from a running count while playing |
| A20 | Automation and MIDI learn: Rate automated from 1/16 to 1/8 at bar 2 changes the step length from the step after the point; On mapped to a CC switches at the CC's frame | `engine.rs`, app MIDI-learn test | apply the rate at the block start |
| A21 | (Slice 5) Arpeggiate in the piano roll writes exactly the note-ons/offs the stage plays for the selection (compared with A16's render of the same pattern), as one undo step | app tests | — (guards the shared generator) |

### UI (Harness, driving the real `App` with input events)

| # | Test |
|---|---|
| U1 | The strip appears in the synth panel and the instrument panel for the sampler, SF2, morph rack and a hosted plugin, off, with the six controls named `Arp On` … `Arp Latch` in the accessibility tree |
| U2 | Clicking **On** with the typing keyboard holding three keys: the engine's channel receives arpeggiated notes; one undo step; Undo removes the arpeggiator (`channel.arpeggiator` is `None`) |
| U3 | Dragging Gate is live during the drag (mirror and engine) and one undo step; the Rate and Mode lists change one value each, one undo step each |
| U4 | Right-click on Rate offers reset, value entry, automation clip and MIDI learn, and creating an automation clip targets the arpeggiator's instance and parameter |
| U5 | The rack row shows **ARP** while on and not while off; clicking it opens the channel's instrument view |
| U6 | Escape (panic) with a latched arpeggio playing: the channel falls silent and stays silent |

### Not provable here (stays open, recorded in `PROGRESS.md`)

- Listening with a real MIDI keyboard and sustain pedal: feel of the first step, pedal
  behaviour, latch (MIDI-01, HW-02).
- The strip on real desktops at 1024×720 to 1920×1080, 100–200 % (GUI-01). A WSLg screenshot
  is not evidence.
- A third-party hosted instrument fed by the arpeggiator on Windows and Ubuntu (PL-05).

### Acceptance criteria (the feature is done when all hold)

1. Every Behaviour rule above is covered by a passing, mutation-checked test from A1–A21 or
   U1–U6, and invariants 1–12 each have at least one test that a counter-example would fail.
2. The arpeggiator is reachable from the real workflow: the strip in every instrument view,
   the badge in the rack, automation and MIDI learn from the right-click menu.
3. `cargo xtask verify --suite headless` renders `fixtures/demo-arp.rawdawg` and checks its
   onsets against the oracle, and the existing fixtures render bit-identically (invariant 1).
4. The user guide explains it in musicians' words, including the limitations users meet (the
   piano roll shows chords, Stop does not end a latched live arpeggio, Panic does).
5. The amendments (CORE-09, T-ARP, ARCHITECTURE §4, PROJECT_FORMAT §3) are accepted by the
   owner and committed. `requirements.md` has a CORE-09 row linking the tests, with the manual
   gates listed as open.
6. The checks of `AGENTS.md` pass on Ubuntu and Windows CI.

## Owner decisions (all seven defaults accepted 2026-12-12)

1. **Where it lives:** in the channel, for every instrument (default), or inside the synth
   patch, so presets and the exported synth carry it but the sampler, SoundFonts and hosted
   instruments get none.
2. **Sustain pedal while on:** it holds keys in the arpeggiator and is not passed on, so steps
   stay detached (default). The alternative is to pass it to the instrument, which then sustains
   every step into a wash, as a pedal on a hardware synth fed by an arpeggiator would.
3. **The first step:** at the key press, with no latency (default), or on the next grid line,
   rhythmically exact but up to a whole step late (500 ms at 1/4 and 120 BPM).
4. **Controls in v1:** On, Mode (7), Rate (14), Octaves 1–4, Gate, Latch (default). Not in v1,
   each a later small addition: swing, a velocity pattern or fixed velocity, note repeats,
   free-running rates in Hz, a step pattern editor.
5. **Requirement ID:** CORE-09 in §3 Core workflow (default), or IO-07 in §4 Musical input.
6. **Slice 5 (Arpeggiate in the piano roll):** do it (default; FL Studio has the same tool), or
   leave it out. Without it, patterns and MIDI export never hold the steps.
7. **Older rawDAWg:** ignores the field (default, as ADR 0015), or raise the project schema
   version, so that older rawDAWg refuses every project this build saves, arpeggiated or not.
