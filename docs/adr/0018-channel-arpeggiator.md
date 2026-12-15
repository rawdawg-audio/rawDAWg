# ADR 0018 — An arpeggiator for each rack channel, between the event stage and the instrument

Status: **superseded by ADR 0020 on 2026-12-15** (the arpeggiator is part of the native synth; the
channel note stage of its amendment became ADR 0019). Never released · Date: 2026-12-12 · The owner accepted the plan's seven default decisions
and the CORE-09 / T-ARP amendments on 2026-12-12 (`docs/plans/arpeggiator.md`) ·
Requirements: **CORE-09** (new); touches
CORE-02, CORE-07, CORE-08, IO-01, IO-03, IO-06, SYN-10, DATA-01, QUAL-01 · Amends
ARCHITECTURE.md §4 (one sentence on where the arpeggiator sits) and PROJECT_FORMAT.md §3 (an
optional field of `channel`)

## Context

rawDAWg has no arpeggiator, and the specification has no requirement for one. The piano roll's
chord insertion (CORE-03) and per-oscillator Transpose (ADR 0015) stack notes but play them
together. The owner asked for an arpeggiator: hold a chord, hear its notes one after another,
in time.

Where the arpeggiator sits decides most of what it can do:

- **The event path today.** Every source of notes is staged per rack channel in the engine:
  the typing keyboard, the mouse and UI-routed MIDI through the command queue, MIDI devices
  through the live input queue (ADR 0011), and the transport's schedule. `render_block` then
  sends the live events to the recorder (`send_echo`), sorts each channel's stage
  (`sort_events_with`) and calls the channel's `Processor::process` with it. The processor may
  be the native synth, the sampler, the SF2 player, the morph rack or a hosted CLAP/VST3
  instrument. Offline export runs the same `Engine`.
- **The sustain pedal is one per MIDI channel** (ADR 0012), and **a take holds the events
  played, not inferred state** (ADR 0012, owner decision 2026-12-03).
- **Sources stay separate.** The engine's cancellation of a source (a device unplugged, the
  transport's Stop) reaches the instrument as `AllNotesOff { source: Some(_) }` in the same
  stage, and a panic of every source as `AllNotesOff { source: None }`.
- **FL Studio**, the workflow the specification names as inspiration, keeps its arpeggiator in
  each channel's settings, whatever instrument the channel holds.

## Decision

1. **A note stage per rack channel, in the engine.** Every `ChannelNode` has an arpeggiator
   stage (preallocated, off unless the channel has an arpeggiator and it is switched on). In
   `render_block`, after the recorder echo and the sort, the stage reads the channel's sorted
   events and writes the events the instrument then processes. It works for every instrument
   type, hosted plugins included, because it changes events, not audio.
2. **Takes and patterns hold what was played.** The recorder's echo is taken before the stage,
   so a take holds the chord as played, and replay arpeggiates it again through the same stage.
   The piano roll shows chords, as FL Studio's does.
3. **One deterministic clock.** The stage gets the block's transport spans (`BlockMap`) and the
   mode's tempo map. While the transport plays, steps fall on grid lines of the rate: multiples
   of the rate's ticks from tick 0, converted to frames once through the tempo map, never
   accumulated. While it is stopped, steps run on a free clock at the tempo at the playhead,
   anchored at the chord's first key. The output depends only on the input events, their
   frames, the spans, the tempo map and the settings. It does not depend on the block size, so
   export equals playback.
4. **No added latency.** A chord's first step sounds at the frame of the key that starts it.
   Later steps fall on the grid, counted from the grid line nearest that key, so a chord struck
   a little early or late does not flam.
5. **An instance of its own, type `native.arp`.** `Channel.arpeggiator: Option<Instance>`
   (absent by default) holds versioned JSON settings with stable enum strings. Its parameters
   have descriptors (`arp.on`, `arp.mode`, `arp.rate`, `arp.octaves`, `arp.gate`, `arp.latch`),
   so automation, MIDI learn, the parameter right-click menu, the mirrors and undo work as for
   any instance. `Project::instance` / `instance_mut` find it. Processor slots become
   channels, then inserts, then arpeggiators (`Slot::Arp`), in `slot_layout`, which the compiler
   and the scheduler share. The arpeggiator implements `Processor` for descriptors, parameters
   and state. Its real-time work is a separate method on the concrete type that the engine
   calls, with no dynamic dispatch and no downcast on the audio thread.
6. **Held keys are the stage's.** While on, the stage takes note-ons, note-offs and the
   sustain pedal (CC 64, one per MIDI channel, last presser decides, as in ADR 0012) of its
   channel. All Notes Off (CC 123) and All Sound Off (CC 120) release the sender's keys there;
   All Sound Off passes on. All Notes Off passes to an instrument that takes it as its
   sender's release, all together (the native instruments); another (a hosted plugin) gets
   those releases instead, one note-off each, oldest press first (amendments, reviews
   6355865288, 6359260330). It sends the instrument notes of its own
   (each with the source and MIDI channel of the key it plays, and an id from the stage's own
   counter). Everything else passes through unchanged and in order: pitch bend, other CCs,
   channel pressure, CC 121, parameter events, `Reset`, `AllNotesOff`. A cancellation or panic also
   clears the keys it covers, latched keys included. One source's cancellation, and CC 120/123,
   end the stage's own notes of that source with note-offs: a hosted plugin cannot be told one
   source's all-notes-off (the CLAP and VST3 adapters drop it) and one without a MIDI input sees
   no controller. While the arpeggiator is on, a source's all-notes-off is not passed on, since
   nothing of that source sounds directly then. The stage never passes or sends a note-off
   for a note-on the instrument did not get through it (keys pressed while the arpeggiator is
   on are never forwarded, so neither are their note-offs, also after it is switched off).
7. **Switching is a parameter, not a rebuild.** Turning the arpeggiator on ends the notes that
   are sounding directly at that frame (lifting the instrument's pedal where it is down), and
   the held keys arpeggiate from that frame. Turning it off ends its notes at that frame (and
   presses the instrument's pedal where the player's is down), and keys still held stay silent
   until pressed again (no retroactive attack, ARCHITECTURE.md §4). Removing the arpeggiator (undoing its creation)
   compiles to "off", and the channel's stage stays.
8. **Edits while playing carry the stage.** A plan swap moves each channel's stage live state
   to the new plan by channel id: held and latched keys, pedal state, the cycle position, the
   clock anchor and pending note-offs. Changed settings apply from the next step.
9. **Bounded.** At most 128 tracked key presses and 32 distinct pitches per stage, and 4
   octaves. The output buffer is sized at prepare time for the stage's capacity plus the most
   steps a block can hold (shortest rate 1/32T, 400 BPM, the plan's sample rate and maximum
   block) times 32 notes, plus every pending note-off. It cannot overflow. Presses beyond the
   bound are ignored, never stuck, and counted in `EngineStatus` and on the status line.

The modes, rates, gate, latch and pedal rules are specified in the plan's "Behaviour" section,
which is the acceptance reference.

## Amendment (owner decision 2026-12-14): the channel note stage

After seven review rounds on note pairing under overflow (reviews 6324340546 to 6325509934),
each patch adding a table the next round broke, the owner chose a redesign. The channel's note
stage is the permanent authority over note admission and release ownership for every rack
channel, with or without an arpeggiator; arpeggiation is an optional transformation inside
it, never another delivery path. This replaces the stage's watching mode (`Arp::observe`), the
raw-input path for channels without an arpeggiator or with a removed one, and the tables of
taken, lost and uncounted keys.

- **One release ledger.** The stage keeps one ledger of keys (512 per channel, every source
  and MIDI channel together). A forwarded key's attack reached the instrument and the stage
  owes it exactly one release; a taken key is the arpeggiator's. An attack whose release the
  stage cannot own is refused and counted, never sent; a key-up with no key is dropped; a key
  the stage gives up (CC 120/123 of its sender, its source's cancellation, a panic, a switch
  to On) gets its own note-off there. A step Arpeggiate wrote out is a forwarded key too, which
  the arpeggiator never takes (review 6355865288: kept outside the ledger, a panic of its
  channel alone left it sounding in a plugin). A group of keys given up at once gets its
  releases oldest press first, where a mono instrument ends as their release together leaves
  it. CC 123 is that release together: an instrument that takes it so
  (`Processor::takes_sender_all_notes_off`: the native synth, morph rack, sampler and
  SoundFont player) is passed it, and owed none of those note-offs; another gets only the
  note-offs (a plugin takes the controller for every source on the channel). Review
  6359260330: one note-off after another, newest first, made a mono native patch under the
  pedal hold a key on its way up instead of the one sounding.
- **The schedule lets go at a panic of one channel.** An all-notes-off of every source (or of
  the transport) staged on one channel takes the channel's scheduled notes off the scheduler's
  list then, not at their ends, so their places in its pool of 2048 serve other notes at once
  (review 6359260330); the note stage sends their releases.
- **Arpeggiate counts every note of the channel.** Before it writes, it checks that each key it
  arpeggiates finds a place in the channel's ledger among every note the channel plays there
  (steps written before and notes not chosen included), as it checks the steps it writes:
  otherwise playback could leave a key out of the arpeggio it plays (review 6359260330).
- **Every channel has its stage**, prepared with the plan. Creating an arpeggiator changes the
  settings, removing it switches it off, and a plan swap carries the stage by channel id.
- **A formal output budget.** `delivery_bound = 3I + K + P + 16 + 64·S + W·80` (input stage `I`,
  ledger `K`, pending notes `P`, carried pedals, grid steps a block `S`, frames of a block at
  which the timing (On, Off, Rate) changes `W` = 16), derived in the plan. Within the envelope
  nothing is refused for room and no step dropped, so the output does not depend on the block
  partition; a change of timing at a 17th frame waits for the next block, never a release. The output buffers are shared by an engine's channels; the hosting adapters and the
  exported plugins take the bound (`MAX_BLOCK_EVENTS`).
- **Limits stay distinct:** the sequencer's (2048 notes sounding, 4096 events a channel and
  block), the channel's (512 keys), the arpeggiator's (32 pitches, 128 notes of its own, 16
  switches a block).

Invariants N1–N6, the budget's derivation, the failure model and the verification are in the
plan's section "The channel note stage". Decision 9's bound becomes the ledger and the
delivery bound above; decision 1 holds as written (every channel has a stage), now for every
channel's events.

## Alternatives

- **The arpeggiator inside the synth patch** (a section of `native.synth`). Presets and the
  exported CLAP/VST3 synth would carry it. Rejected: the sampler, the SF2 player and hosted
  instruments would have none, and each native instrument would need its own copy, against
  "one DSP implementation".
- **A chain of MIDI effects per channel** (arpeggiator, chord, scale, note repeat as reorderable
  instances). The general form of this decision. Not now: one stage, one field. The field and
  the slot kind are named for the arpeggiator. A chain would be a later schema amendment with
  its own ADR.
- **Arpeggiate at recording time** (the take holds the steps). Rejected: it breaks ADR 0012's
  "events, not state" (a take would hold notes nobody played) and makes the chord uneditable.
  Writing the steps as notes is offered as an explicit piano-roll command instead (plan slice
  5, separable).
- **Arpeggiate in the UI thread or the scheduler** (compile the steps into the schedule).
  Rejected: live keys would wait a UI frame (ADR 0011), and a schedule cannot see live input.
- **A plain settings struct on `Channel` instead of an `Instance`.** Smaller, but automation
  targets, MIDI mappings and the parameter menus address `{instance_id, param_id}`. A struct
  would need a second addressing scheme for each.
- **The first step on the next grid line** (quantized start). Rhythmically exact but adds up to
  one step of latency (500 ms at 1/4 and 120 BPM) to a live key. Kept as the owner's
  alternative to decision 4.

## Accepted limitations

- The exported CLAP/VST3 synth has no arpeggiator, and synth presets do not carry arpeggiator
  settings: it belongs to the channel, as in FL Studio (hosts have their own).
- Patterns, takes and MIDI export hold the chords played, not the steps (until the
  piano-roll command of slice 5 writes them as notes).
- Per-note expression and polyphonic pressure of held keys are not applied to arpeggiated notes
  while the arpeggiator is on. Channel-wide controllers (bend, mod wheel, channel pressure) are.
- Replay of a take matches what was heard to within the take's tick resolution (0.52 ms at
  120 BPM): a chord's first step, and a step that falls within a tick of a key press or
  release. Live, one source's events of one frame reach the stage a frame apart (ADR 0011);
  the take stores them on one tick. Keys held before recording started are not in the take
  (ADR 0012).
- Play, a seek and a loop wrap re-align the grid: the step after one may be shorter than the
  rate. A rate change applies from the next step.
- Random mode repeats the same sequence for a chord started at the same project tick (so loops
  and exports repeat). While stopped it varies from chord to chord.
- rawDAWg versions without this change ignore the field. They play the chords unarpeggiated,
  and saving there drops the arpeggiator (the project schema version stays 1, as in ADR 0015).
- Beyond 512 keys at once on a channel (with or without an arpeggiator) or, while on, 32
  distinct pitches, keys are refused (counted).
- The live engine stages events for the first 128 processor slots only (issue #60, open before
  this feature). Arpeggiator slots come after the channels and inserts, so in a project with
  more slots an arpeggiator's parameter changes are dropped live (counted) while export plays
  them.

## Compatibility

- A project without the field loads with no arpeggiator, renders bit-identically and saves
  without the field.
- Processor slot indices are runtime only. Appending arpeggiator slots after the inserts moves
  no stored id.
- New parameter IDs (0–5 of `native.arp`) are permanent once released.
- The exported plugins, the patch format and the preset format are unchanged.

## Implementation notes (2026-12-12)

- The settings, modes, rates and descriptors live in `rawdawg_types::arp`, so the project can
  validate a stored arpeggiator without depending on the engine; the stage
  (`rawdawg_audio_engine::arp`) re-exports them.
- A channel without an arpeggiator has an unprepared stage that only watches the keys
  (`Arp::observe`): the instrument gets the stage's events as they are (invariant 1 by
  construction), and an arpeggiator created while keys are held takes them over and ends their
  direct notes. A removed arpeggiator's stage moves to the new plan with its buffers until its
  notes have ended.
- A plan swap carries the stage by channel. When the arpeggiator's stored state is unchanged
  (its fingerprint matches what plays), the stage keeps the settings it plays, live parameter
  changes included; otherwise the new settings apply at the next block as parameter changes.
- `rawdawg_audio_engine::arp::arpeggiate_pattern` writes the arpeggio out (the piano roll's
  Arpeggiate): it runs the stage over what Pattern mode schedules on the channel (the chosen
  notes, the lane's controllers, the pattern's automation of the arpeggiator), from the stored
  settings, so the notes are the ones it plays. They are marked (`Note::arpeggiated`, scheduled
  with `WRITTEN_NOTE_ID`) and the stage passes them as they are: the pattern sounds as it did
  (rendered before and after the edit, bit for bit where gates end on ticks; a gate between ticks
  ends on the nearest tick, within half a tick), the arpeggiator stays as it is for the
  channel's other notes and patterns, and automation of On does not arpeggiate them again.
- Review 6316106932 (owner, 2026-12-12): written and generated notes can sound together, so
  they keep apart in a hosted plugin (the stage's ids stay below 2^23, a written note's host id
  carries bit 23); the stage keeps a release for each written note sounding and sends it at a
  panic; the conversion has playback's event budget and refuses to write an arpeggio it could
  not write whole; Arpeggiate takes the lane's selected notes (a selection of written notes
  alone arpeggiates nothing); a pedal handed back at Off is an owed release, never put off.
- Review 6316874561 (owner, 2026-12-13): the scheduler owns the releases of the notes it plays,
  written ones included. At a global panic the engine now sends a note-off for every scheduled
  note sounding (owed to the next block when its channel's stage is full) instead of dropping
  them, on every channel, with an arpeggiator or not; the stage keeps no list of its own.
  Arpeggiate writes at most what the lane has room for (200 000 notes with the others), refuses
  where the pattern is denser within a block's span than playback takes (256 recorded
  controllers across the pattern, 4096 events on the channel or in the arpeggiator's
  automation), and tells an arpeggiator that played nothing from the notes it generated.
- Review 6317198777 (owner, 2026-12-13): the scheduler attacks a note only with its release
  owned (staged beside it, or room kept in `active`/`releasing`, which together never hold more
  than `releasing` takes); an attack it could not release is refused and counted. Arpeggiate
  counts the instrument's automation with the channel's events, as playback stages them (in its
  check and in the stage's room), runs in playback's largest block (8192 frames), and skips
  whole quiet blocks, so a short note in the longest pattern takes moments. (Running in the
  largest block did not make it as strict as playback: other alignments, other channels and
  the loop could leave less room; see review 6317460712.)
- Review 6346498604 (owner, 2026-12-15): the stage's output is sorted in delivery order (by frame
  and kind, then as the stage sent the events), so a cancellation's pedal lift reaches the
  instrument before another source's press at the same frame; at a panic the stage lifts every
  pedal it passed down itself, and the CLAP adapter no longer expands a panic (its all-notes-offs
  and pedal lifts duplicated the stage's own releases).
- Review 6337249090 (owner, 2026-12-15): a cancellation lifts, with its own CC 64, each pedal its
  source pressed on the instrument (a hosted plugin drops the source's all-notes-off, and a
  note released under the pedal sounded on); Rate changes count with switches in the 16 frames
  of timing a block takes, and the block's step bound has a step for each (a Rate change
  re-aligns the grid; legal automation dropped steps in large blocks only); and the VST3
  adapter passes a note-off only for a note it still has sounding, consuming it, so a panic's
  note-offs and the stage's own release never both reach one attack.
- Review 6325509934 and the owner's decision (2026-12-14): implemented as "The channel note
  stage" above. `Arp` keeps one dense ledger (`LEDGER_KEYS` = 512, preallocated); the
  watching mode, the raw path, the taken/lost/uncounted tables and the room checks are gone;
  every channel's `ArpNode` is prepared with the plan (`ArpNode::without_arpeggiator`) and
  carried by `take_live_state`; the engine runs every channel's stage with `Arp::run_into`
  into one shared pair of buffers; switches count by frame (16 frames a block). Arpeggiate no
  longer bounds room (the stage refuses none). Benchmarks: `docs/verification/benchmarks.md`
  ("Channel note stage").
- Review 6325258161 (owner, 2026-12-14): a CC 120/123 ends the direct notes it addresses with
  their own note-offs (a hosted VST3 plugin takes no controller) and takes their key-ups; while
  off, a key is passed on only with room in its block for that release. The stage, while it
  only watches, keeps the keys it cannot record as presses by id (64) and counts the rest per
  MIDI channel, retiring them at their key-ups and their pedal's lift: an arpeggiator created
  later ends only those still sounding (by id; past the 64, every note once). A refused key's
  key-up is taken, so a removed arpeggiator stays in charge until it comes up.
- Review 6324898078 (owner, 2026-12-14): the stage sends only an attack it can release and only
  the release of an attack it sent. While off, a press beyond the 128 it records is refused
  (counted) instead of passed untracked; a key-up of no attack it sent is never passed (on or
  off). So a switch to On ends every direct note by its id, no direct note and arpeggio note
  share a key and an id, and no release reaches the instrument for an attack it never got.
  Where the stage only watched (no arpeggiator) and lost track of keys, the arpeggiator's first
  block ends every note of the instrument once. (This replaces review 6324340546's passing of
  untracked keys' key-ups.)
- Review 6324340546 (owner, 2026-12-14): the exported plugins take releases and other events
  in allowances of their own (4608 others, 5120 releases), so the note-offs a host adds at a
  panic never take the room of an attack after them; and a switch to On no longer ends untracked
  direct notes (beyond 128 presses) with one source's all-notes-off, which hosted plugins do not
  take: they sound on until their key-ups, which the stage now passes while on.
- Review 6323958831 (owner, 2026-12-14): the adapters count what a block's panics add apart
  from their 4608-event allowance, so a panic early in a block never takes the room of a release
  later in it (the CLAP adapter sends all-notes-off only on channels played since the last
  panic, which bounds a block's expansions by the events passed on); and the exported plugins
  sort their events through preallocated scratch (`sort_events_with`) instead of the standard
  sort, which allocates for large blocks.
- Review 6323692355 (owner, 2026-12-14): the VST3 adapter refuses (and counts) a note-on it
  could not keep a panic release for, rather than send it; the exported plugins also end every
  note in a block with a release their reserve had no room for, and put that ending after every
  event of the block's last frame, so an attack there cannot outlive it.
- Review 6322210675 (owner, 2026-12-14):
  - A global panic reached a hosted CLAP plugin as All Notes Off on channel 0 only, and a VST3
    plugin not at all: a live key held on another channel, which has no note-off of its own at
    a panic, sounded on. The CLAP adapter now sends All Notes Off on all 16 channels (after
    lifting the pedals it passed down), and the VST3 adapter ends every note it passed on and
    not ended (512 at most) with its own note-off.
  - The panic's expansion could push the CLAP adapter's event list past its preallocated size
    on the audio thread. Both adapters keep the expansion's whole room past `MAX_EVENTS`, and
    a later panic with nothing new to end adds nothing; tests run the full block under the
    allocation guard.
  - The exported plugins' release reserve now takes everything that ends a voice (a sustain
    or sostenuto pedal lifted, All Notes Off, All Sound Off, Reset All Controllers, besides
    note-offs and chokes), and they look at no more than `MAX_INSPECTED_EVENTS` host events a
    call: a longer list ends every note and lifts every pedal in that block instead.
- Review 6318754212 (owner, 2026-12-13):
  - A scheduled note's id was its place in the schedule, so an edit while it sounded could give
    it to another note, whose release then ended the first. The scheduler now gives each attack
    its own id (2^22 onward, with the written mark for a written note), kept with its release
    whatever the schedule becomes; an id comes back after 4 194 304 later attacks. The stage's
    own ids stay below 2^22, so they never meet a scheduled note's in a hosted plugin either.
  - The exported plugins took 4096 events a process call while the host sends up to 4608: a
    release behind 4096 parameter writes was lost. Host and plugins now share
    `rawdawg_types::limits::MAX_BLOCK_EVENTS` (4608), and the plugins keep 512 more for note-offs
    alone.
  - At a panic the CLAP adapter sent all-notes-off on channel 0 only and no pedal lift, so a
    note-off held under a pedal on another channel sounded on. It now lifts every sustain pedal
    it passed down first, as a native instrument does; the stage's forgetting its pedals at a
    panic is then true downstream too. (VST3 plugins get no pedal from the adapters.)
- Review 6317460712 (owner, 2026-12-13):
  - A plan swap moves the sounding scheduled notes (`active`, `releasing`) to their channel's
    index in the new plan, as every other per-channel list of the engine already keeps channel
    ids: a reorder sent their note-offs, a panic's included, to whatever channel took the row.
    A note of a removed channel is retired; a channel whose instrument was rebuilt keeps its
    notes (its note stage still holds their keys).
  - Arpeggiate's checks no longer depend on the blocks it happens to run. They hold for any
    block of up to 8192 frames, cut anywhere and across the loop (counts over every window of
    the looping pattern). The stage records where it tests for room (conversion only: `None`, no
    allocation, in playback), and each test must pass with the output of a block before it and
    the input of a block after it. The channel's stage and that room keep what a restore writes
    (recorded controllers, automated values) after an edit while playing or a seek. The
    scheduler's pool of sounding notes (2048, every channel's) must have room for every key and,
    with the arpeggio written in, for every written note, counting the notes that start before
    a block after it and end after two blocks before it. The pattern as it will be passes the
    channel's stage check too.
- Review 6315721402 (owner, 2026-12-12):
  - A panic or `Reset` ends the stage's own notes with note-offs on their MIDI channels before it
    passes (a hosted VST3 plugin takes no all-notes-off, a CLAP plugin only on the event's
    channel).
  - The stage gives an instrument at most the channel's event stage plus the releases it can owe
    (`Arp::delivery_bound`): new notes and pedal presses are refused while the block's output and
    remaining input fill the stage, and a switch to On that would not fit waits for the next
    block with every change after it (counted). The hosting adapters take that many events a
    block (`MAX_EVENTS`).
  - The instrument's sustain pedal is settled once per frame after that frame's switches and
    inputs (`settle_pedals`): up while on, the player's while off, so the sort's order of a switch
    and a pedal event of one frame no longer decides it.
  - A stage whose arpeggiator was removed keeps filtering until every taken key has come up.

## Verification

Tests A1–A21 and U1–U6 of `docs/plans/arpeggiator.md` (each mutation-checked), the render
comparison of every existing fixture with the arpeggiator absent (invariant 1), the allocation
guard on the worst-case block, and the workspace checks of `AGENTS.md`. Open until run on real
setups: listening with a MIDI keyboard and the sustain pedal (MIDI-01/HW-02), the strip on real
desktops on both systems (GUI-01), a third-party hosted instrument fed by the arpeggiator on
Windows and Ubuntu (PL-05).
