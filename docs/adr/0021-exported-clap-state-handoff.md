# ADR 0021 — State and parameter changes in an active exported CLAP plugin

Status: accepted · Date: 2026-12-16 · Issue #84 · Amended after reviews 6365106387,
6365868331, 6366749667, 6382669581, 6384993661, 6385591635, 6385876837, 6386166498, 6386542344
and 6386813004 on PR #86 · Requirement PLUG-01 · Refines PLUGIN_API.md §2 (CLAP)

## Context

The exported CLAP plugin keeps two copies of its state. The main thread's copy is what the host
saves and reads (`state.save`, `params.get_value`) and what the editor shows. The audio thread's
processor and effect wrapper (bypass, mix) are what plays. CLAP gives the host's parameter
changes to the audio thread alone, and gives a state the host loads to the main thread alone,
possibly while the audio thread is in the middle of a block.

The first fix for issue #84 passed the host's changes to the main copy and loaded states to the
audio thread, but nothing ordered the two directions against a load. Review 6365106387 found
four defects:

1. A loaded state with another latency (the limiter's lookahead) was installed at the next
   block, while the reported latency and the wrapper's bypass delay stayed at the activation's.
   CLAP fixes the latency from activation to deactivation, and a host may honour
   `request_restart` late.
2. A host change played in a block that began before a load reached the main copy after the
   load. An editor edit made before a load was played on top of the loaded state.
3. The bounded publish/retire `Handoff` could accept a load that the audio thread then refused
   to install, for want of a free retirement slot, until another load or a restart.
4. The host was not told to read the parameter values again after a load.

Review 6365868331 found three more where those paths meet in one block:

5. A load waiting for the restart left an earlier load in the mailbox, and the next block
   installed it: a preset the host had already replaced started playing.
6. An editor edit plays at the start of a block, so a host change later in the same block wins
   on the audio thread. The main copy could still take the editor's edit if the edit came after
   it had drained the host change. Both had the same generation, so nothing reconciled them.
7. Installing a loaded state swapped the processor but kept the wrapper's dry delay (audio from
   before the load, heard through bypass) and only retargeted the mix smoother.

Review 6366749667 found three races that stepping through whole edits and whole block starts
hid:

8. A pending edit's mark (`VALUE`) and its value were two atomics. If the editor wrote edit 2
   between the audio thread clearing edit 1's mark and reading the value, the block played edit
   2 and left its mark raised. A host change later in the block was passed on as including edit
   2, and the next block played edit 2 again: the audio went back to the edit while the host
   read and saved its own change.
9. A block read the generation, then the mailbox. A restart-bound load B between the two
   withdrew a state A the block had read the generation of, so the block found an empty mailbox
   and played A's editor edits on the activation's state, where nothing undid them.
10. The limiter's `reset` recomputed its lookahead from its parameters. After a host moved the
    lookahead (legal while a load waits for the restart), a host `reset` changed the delay of
    the wet path while the reported latency and the bypass delay stayed at the activation's.
    The behaviour predates this change; it breaks the fixed-latency invariant. The distortion's
    `reset` did the same with its oversampling factor.

Review 6382669581 found three more:

11. The two copies did not accept the same parameter writes. The synth's limits follow its
    preparation: `prepare` reserves room for every modulation route and sizes the voice pool
    from the patch, and a write past either is refused. The main copy was prepared once, at
    creation, then had states loaded into it, which replaced the reserved routes; the audio
    copy was prepared at each activation. After loading a patch without routes, a host's write
    to route 0 played but was neither read back nor saved; after an activation with 8 voices, a
    host's 16 was capped at 8 in what played and taken whole in what was saved.
12. A restart that brought a new latency did not call `clap_host_latency.changed`, so a host
    that refreshes its compensation only when told kept the old one.
13. An editor slot's gesture marks and its value were taken in two reads. A whole gesture
    written between them reached the host as its value in one block and its begin and end in
    the next: a value outside its gesture.

Review 6384993661 (and an inline blocker on `0515d6a`) found three more:

14. A host write to a layer's Unison (or its enabling, or Max voices) could take a patch past the
    oscillator budget (voices × the enabled layers' unison ≤ 1 024), which the patch format
    requires. The main copy saved it, and the saved bytes then failed to open and the plugin to
    reactivate. Clamping each write would not do: whether a write fits depends on the others,
    and the main copy applies the host's changes in parameter order where the audio thread
    applied them in time order.
15. The editor's edit went to the audio thread and the host as the value asked for, not the
    value the plugin took: 32 voices chosen with a pool of 8 reached the host as 32 while the
    plugin read back and saved 8.
16. Holding back a taken value for a later load gave it back with a compare-and-swap loop on
    the audio thread, which an editor writing the same slot could make retry without bound.

Review 6385591635 found two more and a test fault:

17. The budget lowered the count saved and read back, but voices already sounding kept
    rendering with the new unison: 64 held notes at 17 oscillators each went on rendering
    1 088 oscillators.
18. An editor edit was settled against the main copy when it was made. A host change the audio
    thread played after taking the editor's slots, but before the edit reached it, could make
    the audio thread take another value: the host was sent the main copy's 63 voices while the
    plugin played, read back and saved 60.
19. The threaded `PendingEdits` test asserted one schedule: a begin taken before its value
    legitimately comes alone.

Review 6385876837 found three more:

20. The audio thread read an editor edit back after the whole block, so a host change later in
    the block went to the host as the editor's value, inside its gesture, and the extra write
    could turn the host's voice count back into the capped value.
21. That extra write called the effect's setter, which reconfigures where events do not: the
    distortion's oversampling, and with it its delay, changed in an ordinary block.
22. A note that retriggered a voice fading out (stolen), or a burst of notes after the count went
    down, could take the playing or fading voices past their limits.

Review 6386166498 found two more and a test fault:

23. With 4 096 host events in a block the event buffer was full, and an effect's editor edit fell
    back to the setter: the distortion's oversampling, and its delay, changed at once.
24. The audio thread wrote and capped each editor edit as its slot came, in parameter order:
    a unison voice fewer then 63 voices, made before one block, capped the 63 under the old
    unison and kept 60, where the same two edits in two blocks gave 63.
25. The retrigger regression released one note and played another (another note id), so it
    never retriggered the fading voice.

Review 6386542344 found one more:

26. The voices were checked at each write, which ends notes for good: with the block's edits
    written in parameter order, a fifth unison voice on layer 0 then a third on layer 1 (the
    editor made them the other way round) stole four held notes, which two blocks kept.

Review 6386813004 found one more:

27. A load the audio thread plays from its next block waited for that block, and a host that
    had stopped processing a quiet instance had no reason to run one: a patch that sounds
    without a note stayed silent until something else woke the instance.

## Decision

**Load generations.** The plugin counts the states loaded (`Core::generation`, the generation of
the main copy). Every parameter change that crosses between the threads carries a generation:

- The audio thread starts each block (and each active `params.flush`) at the generation of the
  last load it took from the mailbox (`AudioLink::begin`). Every load made while active sends
  something (below), so a block always knows of the loads made before the edits it takes. The
  host's changes it plays go to the main copy tagged with that generation. The main copy takes on only those of its own generation: a change played in a block
  that began before a load is replaced by the load, as the load replaced it on the audio thread.
- An editor edit is in the main copy at once and goes to the audio thread tagged with the
  generation it was made in. The audio thread plays it in a block of that generation. An edit of
  an earlier generation was replaced by a load: its value is neither played nor reported to the
  host, though its gesture begin/end still are. An edit of a later generation was made after a
  load the block has not installed yet: it waits for the next block.
- The value, its tag and its "not taken yet" mark are one atomic word (`PendingEdits`). The
  reader takes a value and clears its mark in one operation (`fetch_and`), so a value is taken
  at most once and a value written after the take waits, marked, for the next one. A value held
  back for a later load is given back only if no newer one was written meanwhile
  (`compare_exchange`).
- A value of a later generation that the taker took is held back in a word per slot that only
  the taker reads and writes (`PendingEdits::held`), merged with what it takes next (the later
  value, the gesture marks of both in order). The taker's work per slot is fixed: one
  `fetch_and`, then a load and a store of its own word; the editor alone retries (main thread),
  and the audio thread writes what it played with one store (`push_played`).
- The gesture marks (begin, end) are in the same word, and the take clears all the marks at
  once, so a value comes with the marks written before it: never before the begin of its
  gesture, never after its end. A gesture that begins before the end of the one before was
  taken continues it (the pending end and the new begin both go), so the host never gets an end
  before the begin it closes. A value held back is given back with its marks, before the marks
  written meanwhile.

**One order for competing writes.** The audio thread's order of application decides, and the
main copy follows it. In each block and active `params.flush` the audio thread applies the
editor's edits first (at the block's start), then the host's changes by time. The main copy
counts the editor's edits per parameter (`MainState::edit_seq`), and an edit carries its count.
The audio thread remembers the count of the last edit of each parameter it applied, a replaced
one included (`AudioLink::applied`). It tags each host change it passes to the main copy with
that count. The main copy takes a host change only if it includes the main copy's latest edit
of that parameter. A change played before the latest edit reached the audio thread is dropped,
because the audio thread applies that edit after it. A change played after the edit is taken,
because it overrides the edit on the audio thread too. The word is the generation (16 bits),
the mark (1 bit) and the count (15 bits) beside the value's 32.

**One mailbox, latest wins.** A state loaded while active goes to the audio thread whole: a
prepared processor with the wrapper's bypass and mix and the generation, in a
`rawdawg_rt::Mailbox`. Sending replaces a state the audio thread has not taken yet, and the
sender frees it. The audio thread installs the latest state at its next block, from silence, as
an activation with it would: the processor is new, the wrapper's dry delay is emptied and its
mix set at once (`EffectWrapper::reset`). The audio thread neither allocates nor frees: the sender frees what
it retired. The sender collects every retirement slot before every send. The audio thread takes
and retires one object at a time, and only one object is published between two collections. So
a retirement not yet collected comes from one of three objects: the one the audio thread had
taken but not yet retired when the collection began, the one pending then, and the one sent
after it. Three slots hold them. A load that returns success is therefore always installed, with
no later load, restart or callback. (A first version had two slots and missed the object taken
before a collection and retired after it. An independent review of this change found the gap.)

**Both copies are made the same way.** The main copy's processor is never loaded into: at every
activation and every load it is made anew from the same state bytes, and prepared with the same
spec, as the audio thread's (`Shared::prepared`, `MainState::spec`: the active preparation, or
the last one). A processor's limits can follow its preparation (the synth's voice pool), so
equal construction gives equal limits, and the same writes in the order the audio thread
applies them leave both copies equal, including writes either one refuses. (The main copy is
always prepared now, so it keeps the synth's reserved modulation routes too. Making
`Synth::set_patch` reserve them as well was tried and dropped: the patch mutator and breeder use
unprepared synths through `set_patch`, and would then give other sounds for the same seeds.)

**What a write takes is the same in any order.** The synth keeps the voice count asked for
(`Synth::asked_voices`: the patch's, or the last Max voices write within the voice pool), and
plays that many or as many as the oscillator budget leaves its enabled layers' unison
(`Patch::voice_limit`), whichever is fewer, after every write to Max voices, a layer's Unison
or its enabling. The patch is valid after any writes, and the voice count is a function of the
last write of each parameter, so the main copy, which takes the host's changes in parameter
order, ends where the audio thread does. What renders follows before the next sample: when the
count went down (or the unison per note up), the voices playing beyond it fade out as stolen
voices do (oldest released first, then oldest), and the voices fading beyond the spare slots
(`SPARE_VOICES`, 8) end now, oldest first (`Synth::keep_voices_within_the_count`). A write only
marks the voices to check (`Synth::voices_to_check`); the check runs before the next sample
renders, so writes at the same sample count as one change, in whatever order they come: a
unison voice more on one layer and one fewer on another end no note. So no more voices play
than the count, and no more fade than when notes steal voices, from the next sample. Every
note a voice is taken for checks the same, after it: a note that retriggers a voice fading out
(stolen) adds one playing voice, and a steal adds a fade, so the oldest beyond either limit go.

**An editor edit is taken where it plays.** The main copy takes the edits in the order they
are made, each as it accepts it (`Core::edit` reads it back and keeps that value, which is what
the editor shows), and that value goes to the audio thread. What the main copy had may change
before the audio thread plays the edit (a host change the main copy has not taken yet), so the
value the host and the main copy get is the one taken where the block applies the edits, its
start, before the host's changes the block plays later (`AudioLink::take_edits`). The block
writes all the editor's edits it took first, then says what the processor took for each: the
slots come in parameter order, not the order the edits were made, and writes that depend on each
other (a unison voice fewer, then more voices) end the same in one block as in two, as the
processor's limits follow the last write of each parameter (`Play::Write`, then `Play::Taken`):
- the synth's setter and its parameter events are one function (`apply_param`), so its edits are
  written with the setter, then read back; a capped write is written again as the value taken,
  so the synth keeps it as the one asked for, as the main copy does (`synth_play`). The host's
  later changes in the block then play over it, and stay the ones asked for;
- an effect's setter can reconfigure what its events do not (the distortion's oversampling,
  whose delay is fixed per activation), so its edits are always events at the block's start:
  the event buffer has room for one per editor slot beyond the host's `MAX_EVENTS`, so a block
  full of host events changes nothing. The value taken is known without writing anything: its
  parameters take any value in range (`Params::set` clamps) and the wrapper's bypass is on or
  off (`effect_takes`). Nothing is written twice, and nothing is read back after the host's
  changes.

While inactive, the main copy is the only one and the host is sent its value.

**The order of a load** (main thread, the main copy locked): make the main copy's and, while
active, the audio thread's processor (a state either cannot take changes nothing); replace the
main copy's; send to the mailbox; then count the new generation. The audio thread learns generations from the mailbox only: an edit
made after the load carries its generation, and a block that has not taken the load yet holds
the edit back.

**A state with another latency waits for the restart.** When the prepared copy's latency differs
from the activation's, the load sends only its generation (`Handoff::Restart`), in place of a
state still in the mailbox: that state was replaced, so it never plays. A state the audio thread
took before this load stays, as it played before the load. The block that takes the marker plays
on with the activation's state, wrapper values included, at the marker's generation: the edits
made for a replaced state are replaced, and the changes made from then on are shared. The plugin
asks the host to restart, and the activation keeps the latency it reports. The main copy has the
loaded state, so the host saves and reads what it loaded, and the restart plays it. The host's
changes and editor edits made meanwhile are played on the activation's state and kept in the
main copy.

**The latency is set by preparation only.** `reset` clears a processor's buffers and keeps what
sets its delay: the limiter keeps its lookahead, the distortion its oversampling factor. A
lookahead or oversampling change takes effect at the next `prepare`, which a plugin's next
activation does. When an activation's latency differs from the one reported before, `activate`
calls `clap_host_latency.changed` (CLAP allows a latency to change only there), so a host that
keeps its compensation until told updates it at the restart that brings the new delay, and is
told nothing before.

**The host reads the values again.** After every successful load, active or not, the plugin calls
`clap_host_params.rescan(CLAP_PARAM_RESCAN_VALUES)` on the main thread, with the locks released.

**The host processes the load.** The audio thread takes a load at its next block or active
flush, and CLAP lets a host stop processing an instance that returned `ContinueIfNotQuiet` and
was quiet. A loaded state can sound without a note (a synth patch whose global graph has an
oscillator), so after a load that plays from the next block the plugin calls
`clap_host.request_process` (`LoadOutcome::Playing`).

## Scope

Changes the exported CLAP plugin (`crates/plugin-clap`), adds `rawdawg_rt::Mailbox`, and makes
the limiter's and the distortion's `reset` keep their latency (this applies wherever they run:
the CLAP and VST3 exports, and the app's engine, which resets a processor after a block of
non-finite samples), and makes the synth keep within its oscillator budget on every parameter
write (the app's synth too: more unison lowers the voices played instead of leaving a patch
that does not save; the mutator's output for a seed is unchanged). The VST3 export's state
handling, the app's engine otherwise and plugin hosting are unchanged. The audio thread no longer reads the
main copy's bypass and mix (a `reset` keeps the wrapper's own mix).

## Invariants

1. A load that returns success is played from the audio thread's next block (`Playing`, which the
   plugin asks the host to run), or from the restart it asks for (`AtRestart`), with no other
   call needed.
2. The latency the plugin reports and the delay it applies (processor and bypass path) do not
   change between activation and deactivation, whatever parameter changes, loads and resets
   come between.
3. After the audio thread has started a block following a load, the state it plays, the values
   `get_value` returns and the state `state.save` writes agree, for every change made before or
   after the load, from the host or the editor. When both write a parameter, both sides settle
   on the value the audio thread applied last, once it has taken the edits made before. While a load waits for the restart, the main copy
   holds the loaded state with the changes made since; the audio thread plays the activation's
   state with the same changes.
4. The audio thread neither allocates, frees, locks nor blocks for any of this.
5. Each editor edit is applied by the audio thread at most once, and only to the state of the
   generation it was made in.
6. The main copy and the audio thread's processor accept and refuse the same parameter writes,
   across loads and activations.
7. The host is told of a latency change (`clap_host_latency.changed`) in the activation that
   brings it, and at no other time.
8. The host gets an editor value inside its gesture: never before the gesture's begin, never
   after its end, and never an end before the begin it closes.
9. Every state the plugin saves opens again, and reactivates.
10. The value the host is sent for an editor edit is the value the audio thread's processor
    took when it played the edit, which the plugin then reads back and saves.
11. The audio thread's work on the editor's queue is a fixed number of steps per parameter.
    Only the editor's (main) thread may retry.
12. The synth renders at most its voice count of playing voices and `SPARE_VOICES` fading ones,
    from the sample after any write that lowers the count.

## Failure model

- A load concurrent with a block, at any point of it; any number of loads between two blocks, or
  with no block between them (the host stopped processing but stayed active).
- A host that delays `request_restart` indefinitely.
- A host change or editor edit on either side of a load, including in a block that straddles it.
- A host change and an editor edit of the same parameter in one block, with the edit made at
  any point of that block, including between two instructions of the audio thread's take.
- A load made at any point of a block, including between two instructions of its start.
- A host `reset` at any time while active, after any host change (the lookahead included).
- Loads of the same and of another latency in any order, with or without blocks between them.
- States of another shape than the one before (a patch with fewer modulation routes, another
  voice count), loaded active or inactive, then reactivations at another voice count.
- A host that refreshes its latency compensation only when the plugin says it changed.
- Writes that together pass the oscillator budget, from the host and the editor, in any order.
- An editor writing the same slot at every instant the audio thread takes it.
- Notes held in every voice when a write lowers the count; a host change between the audio
  thread taking the editor's slots and playing an edit taken later.
- An editor edit and a host change of the same parameter in one block, the host's later; the
  same for the distortion's oversampling; a stolen pitch played again before its fade ends; a
  burst of notes after the count goes down.
- A block with the most host events (`MAX_EVENTS`) and editor edits; editor edits that depend on
  each other, made before one block or across several, in any order.
- A whole editor gesture written at any instant of the audio thread's take, or a new gesture
  begun before the end of the last was taken.
- A state the audio thread's copy rejects (malformed, another plugin's, failing `prepare`):
  refused, nothing changed.

## Accepted limitations

- An editor value that the audio thread reported to the host in a block that straddled a load can
  reach the host after the load's values rescan. Which arrives last is the host's ordering of its
  own audio-thread output against its main thread. The plugin's state, what it plays and what
  it saves still agree (invariant 3).
- While a load waits for the restart, the host hears the activation's state, as the latency it
  reports says.
- While an editor edit is on its way to the audio thread, the main copy shows it and the audio
  thread plays the host's value until its next block.
- `MAX_STATE_BYTES` and the parameter set are unchanged. Generations are 16 bits and edit
  counts 13, and both wrap. Generations are compared by wrapping difference and counts by
  equality, so they could only be confused across 32768 loads, or 8192 edits of one parameter,
  between two readings (every editor edit reads them).
- The synth plays at most the voices its activation's pool was sized for. A host or editor
  asking for more while active gets the pool's count, in what plays, what it reads back and
  what is saved; the next activation sizes the pool from the saved count.
- Two gestures on one parameter within one block reach the host as one (the end of the first
  and the begin of the second go).
- Notes beyond a lowered voice count stop: up to eight fade, the oldest beyond them end at once.
- When unison lowers the voices played, the host is not sent the new Max voices value: it reads
  it (`get_value`, a rescan) and the state saves it. The count asked for lasts until the next
  activation, which takes the saved count as asked.
- A parameter that sets a processor's latency (the limiter's lookahead, the distortion's
  oversampling) changes what plays only from the next activation. The distortion's Bitcrush mode
  and the delay's reverse mode still change the latency a processor reports while it plays:
  issue #88 (pre-existing, outside this change).

## Alternatives

- **Keep the queue, reserve retirement capacity at admission** (refuse a load when published but
  uncollected objects fill the retirement queue). A host that loads faster than the audio thread
  runs would get refusals or restarts for loads it expects to succeed. The mailbox has no such
  case and is smaller.
- **Ask the main thread to collect from the audio thread** (`request_callback`). It relies on the
  host's main-thread callback while the audio thread waits for it. The mailbox needs no help.
- **Drop the editor's queued edits at a load.** Correct for edits made before the load, but an
  edit made after a load in a block that straddles it would still play on the old state, then be
  lost when the new one is installed. Generations order both.
- **Main-thread timestamps for host changes, or the editor's edit applied after the host's in a
  block.** The audio thread is where the order is decided, and CLAP gives host changes sample
  positions. Ordering the editor after the host's later events would move a gesture off the
  block's start and still leave the main copy to guess.
- **Withdraw the pending state for a load that waits** (the version before review 6366749667).
  The block then had to learn the generation apart from the mailbox, and a load between the two
  readings left it at a generation whose state it never took. A marker through the mailbox
  keeps one source of truth for the audio thread.
- **Suppress a second application of the same edit** (compare its count with the last one
  applied) instead of taking value and mark together. An edit pending at an activation already
  has the count the audio thread starts with: it would no longer be reported to the host.
- **Pass the main copy the value the audio thread's processor ended on** (read back after
  applying) instead of making both copies the same way. Host changes are applied inside
  `process`, sample-accurately, so the value a processor accepted is known only after the
  block, and the editor's edits reach the main copy before the audio thread. Equal construction
  makes the copies refuse the same writes in the first place.
- **Keep a latency-changing state out of the main copy until the restart.** The host would save
  the old state if it saved before restarting, and lose the preset it loaded.

## Compatibility

No format change: the state envelope is the same. Hosts see a values rescan after loads, a
restart request only for a load with another latency (no longer for loads the audio thread had
not caught up with), and a latency change notification in the activation that brings a new
latency.

## Verification

- `crates/rt/src/mailbox.rs` tests: the latest object sent is installed; the interleaving that
  stranded a `Handoff` plan (collection finds nothing, the receiver installs, then the publish)
  still installs at the next block; an exhaustive check of every schedule of 18 single steps
  (the receiver's take and retire, the sender's collect and publish, each its own step) finds a
  free retirement slot and the last object installed every time; without the collection the
  slots run out (the invariant needs it). Mutation: with two slots, the exhaustive check fails
  (schedule `0b110111`: a block takes a state, the next load collects before that block retires
  it).
- `crates/plugin-clap/src/lib.rs` tests drive both sides step by step: a host change in a block
  that began before a load is replaced by it; an editor edit made before a load is not played
  after it; an editor edit made after a load waits for the block that installs it; while a load
  waits for the restart, the activation plays on and changes count for both sides. Each asserts
  that the played, read and saved values agree. Mutations of each ordering rule (tagging host
  changes with the main copy's generation, keeping replaced values, not holding later ones back,
  starting a block at the installed generation only, sending a latency-changing state) each fail
  a test. Review 6365868331's cases: an editor edit and a later host change in one block end on
  the host change on both sides; a host change played before an edit reached the audio thread
  does not override it, also when the main thread reads only after the next block took the
  edit; a host change after a load that replaced an edit still reaches the main copy; a same-
  latency load then a restart-bound one, before any block, leaves the activation's wrapper as
  it was. Mutations: no edit-count check, replaced edits not counted, no withdraw: each fails a
  test. Review 6366749667's cases: the editor writes edit 2 right after the block took edit 1
  (a test hook runs it at that instant), then the block plays a host change: edit 2 plays from
  the next block, once, and the played, read and saved values agree, also after a later host
  change; a same-latency load A, a bypass edit for A, then a restart-bound load B, before any
  block: the edit never plays, is not held back, and the host has B's bypass. Mutations: taking
  the mark and the value in two steps; not giving back a held value; a restart-bound load
  sending nothing; the marker not changing the block's generation: each fails a test.
- `crates/plugin-clap/src/gui.rs` tests: a value written during a take comes at the next take,
  once; a held-back value replaced while held comes once, as the newer one; counts wrap in
  their 15 bits.
- `crates/effects/tests/dynamics.rs` and `distortion.rs`: a lookahead (oversampling) change sent
  as an event, then `reset`: the latency reported and heard is unchanged and nothing is
  allocated; the next `prepare` takes the change. Mutation: `reset` reconfiguring fails both.
- `crates/plugin-clap/tests/state_while_active.rs`, through a CLAP host: a limiter impulse with
  a load of 10 ms lookahead and bypass while the host delays its restart is still heard 48 frames
  late, limited, with 48 reported. After the restart it is heard 480 frames late, bypassed, with
  480 reported. A host that caches values and refreshes them only on a rescan shows the loaded
  values, active and inactive (mutation: no rescan fails it). A burst of loads with and without
  blocks between them plays the last one at the next block, with no restart and no allocation
  on the audio thread. A bypassed same-latency state queued before a 10 ms one, with the
  restart delayed, never plays (the impulse stays limited at 48 frames), and the restart plays
  the 10 ms one. An impulse at the end of a block, then a bypassed load of the same latency,
  then silence: nothing from before the load is heard, and the next impulse comes back 48
  frames late, unchanged. Mutations: no withdraw, and keeping the dry delay, each fail one. While
  the 10 ms load waits for the restart, a host Lookahead change to 10 ms and a host `reset`
  leave the impulse 48 frames late (mutation: the limiter's `reset` reconfiguring: 480).
- Review 6382669581's cases. Through a CLAP host (`state_while_active.rs`): an Init patch (no
  routes) loaded while active, then a host write to route 0's depth, is read back and saved
  with the route, also loaded while inactive and written through the inactive `params.flush`,
  then active again; 8 voices, a restart, then 16 asked: 8 is read back and saved, and fewer is
  taken; the limiter's host, which refreshes its compensation only when told, is told nothing
  while the restart waits and once at the restart (then compensates 480 frames, what is heard),
  and nothing at a restart that keeps the latency. In `lib.rs`: the audio thread's synth, the
  value read back and the saved state agree across a sparse load, a voice write, a reactivation
  and an editor edit; a whole gesture written right after the block took its slot (test hook),
  with another edit pending, reaches the host as begin, value, end in the next block. In
  `gui.rs`: a value with the marks before it, a begin taken alone, a gesture continued, a value
  held back with its begin and followed by an end written meanwhile. Mutations: taking the gesture marks and the value
  in two reads (four tests fail); no gesture continuation; giving back a held value without the
  later marks; no latency notification; the main copy not remade at activation (two fail); the
  main copy loaded into at a load instead of made anew (two fail).
- Review 6384993661's cases. `crates/synthesizer/tests/synth.rs`: one unison step past the
  budget plays and saves 60 voices, without allocating, the state opens and prepares again, and
  one step back plays 64; Max voices, a Unison and a layer's enabling written in four orders end
  on the same, valid patch. Through a CLAP host (`state_while_active.rs`): the review's patch (64
  voices, four layers of four), a restart, then one Unison step: 60 read back and saved, the
  bytes open in a fresh instance, and the instance reactivates. In `lib.rs`: 32 voices chosen
  with a pool of 8 and a waveform for a wavetable layer reach the host as 8 and the layer's
  waveform unchanged, equal to what is read back and played; 64 chosen where the budget leaves
  60 reaches the host as 60, and both copies keep 60 when the unison comes down. In `gui.rs`: a
  value held back while the editor writes the slot after each of 50 takes comes once, the
  latest, with its gestures in order; a writer thread publishing 20 000 gestures while the
  taker drains ends with the last value and whole gestures. Mutations: no budget cap (two
  fail); a cap that forgets the count asked for (the order test); the edit sent as asked; the
  main copy keeping the count asked; held values dropped (five fail); held gestures not merged
  (three fail). The retry bound is structural (the taker has no loop): a test cannot fail a
  scheduler's interleaving deterministically.
- Review 6385591635's cases. `crates/synthesizer/tests/synth.rs`: 64 notes held at the budget,
  then a fifth unison voice on a layer, as an event in `process`: from that block 60 voices play
  and 4 fade (16-frame blocks, so the fades are seen), never more than 60 × 17 oscillators
  playing, no allocation; then 60 play; Max voices lowered to 20: 20 play, 8 fade, the rest end.
  In `lib.rs`: the review's two-block interleaving (block A takes the editor's slots, the editor
  chooses 63 voices, block A plays the host's fifth unison voice; block B plays the edit): the
  host is sent 60 (plain 59), the value read back, played and saved, and both copies keep 60
  when the unison comes down. In `gui.rs`: a begin taken before its value comes alone and the
  value and end follow at the load (a test hook between them); the threaded test checks, over
  every drain, that no value comes before its load, every value is inside its gesture, and
  begins and ends alternate (30 runs, all pass). Mutations: no voice limit after a layer write;
  none after a Max voices write; fades not limited to the spare slots (each fails the held-notes
  test); the edit reported as asked (two fail); the settled value not passed to the main copy;
  the settled value not written again on the audio thread (two fail).
- Review 6385876837's cases, through `process` as a host drives it (`lib.rs` `host_tests`; the
  editor's side is the instance's shared state, which a test-only hook gives the test): an
  editor gesture on resonance (0.25) and the host's 0.9 at frame 100 in one block send the host
  begin, 0.25, end, and the next block reads and saves 0.9; with a pool of 64 the unison limits
  to 60, the editor's 50 and the host's 64 later in the block send 50, and one unison voice
  fewer brings back the host's 64; at 2× oversampling, the editor's 1× and the host's 4× in one
  block send 1× and leave the impulse where it was heard before, with the activation's latency.
  On `f909736`'s code each of the three fails with the review's numbers (0.9 sent, 60 sent, 4×
  sent). `crates/synthesizer/tests/synth.rs`: a stolen pitch released and played again before
  its fade ends keeps 60 playing; a burst of 30 notes after the count goes to 20 keeps 20
  playing and at most 8 fading. Mutations: effect edits through the setter (the distortion test
  fails); the capped synth edit not written again (two fail); no limit check after a note-on
  (the held-notes test fails). A note retriggering its own fading voice is left as it was: the
  check after the note keeps the limits (a guard against the retrigger passed alone, so it was
  dropped).
- Review 6386166498's cases (`lib.rs` `host_tests`, through `process`): a unison voice fewer and
  63 voices, in both orders, made before one block or with a block between them: one block and
  two send, read back and save the same (63 when the unison came first, 60 when the voices did,
  as the editor showed them); at 2× oversampling, the editor's 1× in a block with 4 096 host
  Drive events plays as an event, and the impulse is heard where it was, with the activation's
  latency. `crates/synthesizer/tests/synth.rs`: the stolen note itself (same id) played again
  before its fade ends retriggers its voice, and 60 still play. Mutations: no limit check after
  a note-on (61 play); each edit capped as its slot comes (one block 60, two blocks 63); the
  edit sent as asked instead of as the main copy took it (one block 63, two 60); no room for the
  editor's events, with the setter fallback restored (the impulse comes at frame 0 instead of
  15): each fails a test.
- Review 6386542344's case: 64 notes held at the budget, then layer 1 to three unison voices and
  layer 0 to five, in one block (written layer 0 first) or two. `crates/synthesizer/tests/synth.rs`
  (as host events at one frame) and `lib.rs` (as editor edits through `take_edits`, the synth
  rendering after): every held note plays on, none stolen, both ways. Mutations: checking the
  voices at each write (one block: 60 play, 4 fade; both tests fail); no check before rendering
  (the held-notes test fails).
- Review 6386813004's case (`state_while_active.rs`): the synth's Init patch, silent, returns
  `ContinueIfNotQuiet`; a patch whose global graph runs an oscillator to the output is loaded;
  the host, which processes again only when asked, is asked once, and the next block is heard
  without a note or a restart, allocating nothing. Mutation: no `request_process` fails it.

