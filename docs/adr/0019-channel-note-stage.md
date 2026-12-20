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
- **N2, one release each.** Every attack sent gets exactly one release: at its key-up (or a choke
  of it), or when the stage gives the key up (CC 120 on its MIDI channel from any sender, its sender's CC 123 there,
  its source's cancellation, a panic). All Sound Off ends every source's notes on its channel in
  the instruments that take it, so the ledger lets them all go there: a key-up of one of them
  later would end another note on that key in a plugin that addresses notes by key (review
  6365889652). A choke (`EventKind::NoteChoke`, sent live) ends its
  key as its release: it leaves the ledger, so a key-up after it reaches nothing, and it goes on
  as a choke under the key's own id. So every receiver ends the note at it (review 6366749168):
  the native synth cuts the voice; the samplers release it whatever holds it (the pedal, a
  one-shot sample); a hosted CLAP plugin gets a CLAP choke, or a MIDI note-off if it takes MIDI
  only; a hosted VST3 plugin, which has no choke, a note-off (its release plays). The engine
  treats a choke as a release where it owes or keeps one, and a take records it as the note's end.
  A release or a choke addresses keys in the ledger as the instrument addresses notes
  (`release_addresses`, review 6404863106): one with a note id of its own ends the key of that
  id on its key (a choke of D4 under C4's id names no note, and is not made one of C4); one of
  every note on a key (`any_note_id`, a CLAP host's) ends every press there, each by its own id,
  and so does one of a note id on any key (`ANY_KEY`) every press with that id (one rule,
  `releases_every_match`, for the stage, the take and the arpeggiator, review 6426295402: the
  stage ended one press of it and the arpeggiator played the other on);
  a key-up known only by its pitch ends the earliest press of that pitch. A choke of a key that
  is up already (its note in its release, or kept playing by an arpeggiator's Latch) goes as it
  came when it names its note by an id of its own and the instrument tells notes apart by sender
  and id (`Processor::addresses_notes_by_id`: the native instruments, a hosted CLAP plugin taking
  CLAP notes). One known only by its pitch could name another attack on that key, and an
  instrument that takes notes by key (MIDI) would cut whatever sounds there, another sender's
  note included: neither gets it (reviews 6404702383, 6404863106). The note it names has had its
  one release; the choke only cuts what still sounds of it. A release or choke of every note on a
  key (or of an id on any key) goes whole to an instrument that takes it for its sender's notes there, held or not
  (`Processor::takes_note_wildcards`: the native instruments), so it also ends a latched
  arpeggio's key or a sounding release; the stage retires its keys there. Any other instrument
  gets one for each key the stage holds (review 6405504064). A take ends its notes by the same
  rule (`note_stage::release_reaches`): the notes it records last as long as the rack plays them,
  and a choke is saved with its note (`Note::choke`): the scheduler sends it as a choke, at the
  note's end or after its key-up (`schedule::Owes`), keeping the note in its pool until then; a
  note the schedule ends early (a stop, a seek, the loop's end) gets every end it still owes
  there, its key-up and a choke that was to come after it together (reviews 6405732212,
  6415184228). A note is admitted only with a place for every end it owes, its later
  choke included, and one kept in the pool to a later choke counts twice there (its key-up and
  its choke) for every admission after it; and a release of all of some keys that ends a note's
  key (All Notes Off, All Sound Off, a cancellation) leaves the note its choke, which comes at
  its time: an arpeggiator may keep the key (under the pedal, review 6406164792), or the
  instrument never got that release (a hosted plugin is told no source's cancellation, and one
  that takes CLAP notes no All Sound Off, review 6415184228), or its release tail still sounds
  (a panic or a cancellation releases the voices; the choke cuts the tail). All Sound Off or a
  reset reaching a native instrument, which silences every note it reaches itself, release tails
  and latched keys too (`Processor::silences_at_hard_releases`), lets go of the note, choke and
  all: its place is free for other racks' notes (review 6415820971). A panic of the whole
  graph, which resets hosted plugins, lets go of the schedule's notes, chokes and all.
  A hosted CLAP plugin gets a release of a note by its id on any key (`ANY_KEY`) as CLAP's key
  wildcard (-1).
  Keys given up together go oldest press first, where a mono instrument
  ends as one release of them all leaves it. The stage lifts the hold pedals it passed down
  (sustain CC 64, sostenuto CC 66, hold 2 CC 69: each holds a released note in an instrument that
  takes it, a plugin taking MIDI included) at their presser's cancellation and at a panic. Reset
  All Controllers lifts sustain and sostenuto in the instrument (RP-015), not hold 2. The engine
  treats a lift of any hold pedal as a release (`note_stage::lifts_hold_pedal`): one that meets a
  full stage is owed to the next block, and a cancellation keeps it, never dropped. It treats CC
  120 as a release of every source on its rack (review 6366759220): one that meets a full stage or
  a full hold is owed to its rack, first in the next block, and every source's input to that rack
  waits behind it. Owed, not dropped, it does not cancel its sender, which would end the sender's
  notes on every rack (review 6381624428); a release of a rack held for a later frame and owed
  for a full hold also drops the attacks of its scope held before it and due by its frame, which
  would start after it, and keeps those due later. A cancellation of one source, its sender's
  included, keeps it (it ends more notes than the cancellation), and that source's input sent
  after the cancellation waits for it, as for a kept all-notes-off of every source (ADR 0011). A
  panic of the whole graph drops it. A source's cancellation, and a panic of the whole graph,
  is staged on every rack in one block or owed whole to the next, where it takes places every
  rack's stage keeps for the releases owed from a block (`OWED_RELEASE_RESERVE`, as many as can
  be owed: whatever else is staged or owed first, the schedule's owed note-offs included;
  review 6421030421), never on some racks a block before the others: every rack takes it in
  the block it is echoed in, so a take keeps its key-ups and pedal lifts where every rack played
  them (amended by the adversarial pass on PR #81's review 6420913777, ADR 0020).
  Recorded in a take, it is no controller a restore brings back (an action), so it is never left
  to one (review 6378680775): it takes any room in its rack's stage, past the recorded
  controllers' quarter and past the block's controller budget, and with none it is owed to the
  rack. So is a recorded All Notes Off (CC 123), the transport's release of its own notes on its
  MIDI channel (review 6381624428: refused for the quarter or skipped past the budget, it was
  lost, its notes sounding to their ends). A release the schedule owes goes with the instrument it
  was for: a plan that replaces that instrument drops it, as it drops the scheduled notes (review
  6381624428: stamped with the command count, it reached a replacement built at that count). A
  live CC 120 or a rack's all-notes-off that a full queue of commands waiting for a plan
  refuses is owed to its rack for that plan (it waits for it), and the keys queued for the plan
  before it that it ends never start: those due by the block it plays in, decided when it plays
  (review 6381624428: a key timed for after that was dropped by its place in the queue alone).
  Only those attacks go: the controllers, releases and parameter changes
  queued with them stay, in order; review 6379441534: a queued Reset All Controllers was dropped
  with them, leaving a pedal down. Owed, not dropped, it does not cancel its sender: what the
  sender queued before it waits for the plan as it was (review 6381333743: the cancellation
  dropped the sender's own queued reset, and lifted only its own pedals). When the stage passes
  it, the scheduler lets go of its notes on that rack and MIDI channel attacked before it (their
  places free at once, for a later attack in the same block too, on every rack it reaches in a
  block); its notes on the rack's other MIDI channels keep their releases. The note stage and the
  scheduler read which keys a release ends from one definition (`note_stage::Released`): the
  transport's own All Notes Off (CC 123, recorded in a take) has the scheduler let go of the
  transport's notes on its rack and MIDI channel, as the stage releases them there (review
  6381624428: they kept their places to their ends).
- **N3, no foreign release.** A key-up with no key in the ledger reaches nothing. One that matches
  a key reaches the instrument as that key's release, by the key's own id (review 6378680775: a
  key-up known only by its pitch went on as it came, which CLAP takes as a wildcard for every
  note on that key and channel, another sender's included, and which the VST3 adapter, releasing
  the ids it attacked, found nothing under). An attack known only by its pitch gets an id of its
  own in a hosted plugin (review 6379441534: its pitch id is a wildcard there, so its release, or
  its source's cancellation, ended another sender's note on that key): the adapters give it one
  under a source tag no sender has (`PITCH_HOST_TAG`), keep it with the attack's source, MIDI
  channel and key (`hosted::PitchIds`, 512 at most, carried with the plugin), and send its
  release under it; the oldest attack of that address goes first, as in the ledger. A panic
  ends them all, and their ids with them, whether or not note-offs come before it (review
  6381333743: the ids outlived a panic, so a retrigger's key-up went out under the ended
  note's id, and panics alone could fill the table). The same holds for every reset that kills
  a hosted plugin's voices: CLAP's reset clears the table whether a panic or a direct
  `Processor::reset` (the engine's, after a non-finite block) calls it (review 6382623717: the
  direct one kept the ids). A VST3 processor's direct reset ends no voice, and keeps them.
- **N4, otherwise as they come.** Every other event passes unchanged and in order. The stage never
  reorders: what it sends itself goes where the event that caused it stands among the events of
  its frame (an all-notes-off first, then its releases and lifts; a CC 123's note-offs in the CC's
  place), so a pedal pressed before a CC 123 holds its notes and one pressed after does not, for a
  hosted plugin as for a native instrument (review 6365105478). CC 123 is its sender's release: an instrument that takes it so (`Processor::takes_sender_all_notes_off`, the
  native ones) is passed it instead of the note-offs; another gets only the note-offs, since a
  plugin would end every source's notes on the channel.
- **N5, bounded and partition-free.** `I` input events give at most `2I + 512 + 48` (a rack's
  stage gives at most its capacity and the place a panic keeps, `I` = 4097 by default): each event
  once, one more for each attack or pedal press (each an input event itself), and what was carried
  in (512 keys, 3 hold pedals on 16 MIDI channels). Nothing is refused for room, so the output
  does not depend on how blocks are cut.
- **N6, carried with the instrument.** The ledger is the instrument's that got the attacks. A plan
  swap carries it only with that instrument: same channel, same instance, carried over (native
  state swapped in, a hosted plugin's instance going on). A rebuilt or replaced instrument starts
  with an empty ledger, and the scheduler retires that channel's sounding notes and deferred
  releases with the old one: a release of a note the new instrument never got would otherwise
  reach it, and a plugin that takes only MIDI would end its own note on that key and channel
  (review 6365105478). One exception: a native synth rebuilt from silence that takes its
  predecessor's held keys (`Processor::keep_playing_from`, its arpeggiator's keys, ADR 0020) goes
  on with them, so it keeps the ledger, the scheduled notes and the command boundary of its
  releases (`ChannelNode::releases_from`): note-offs, chokes, all-notes-offs, CC 120/121/123 and
  hold pedal lifts queued before the rebuild reach it (review 6404702383). Everything else sent
  before it, attacks and parameter writes included, stays the old instrument's (`built_at`,
  review 6404863106).

**The scheduler owns its releases too.** It attacks a note only when it can keep or stage its
release, gives each attack an id of its own for as long as it sounds, moves its sounding notes
with their channel and instrument at a plan swap (and retires them with an instrument that does
not go on), and at a panic lets them go to the stage, which releases them.

**The scheduler's admission counts the releases before each attack.** A panic of one rack or a
CC 120 staged in a block frees the places of the notes it ends for an attack at or after its
frame in that block, not one before it (review 6379441534: freed only once the block's events were
final, they let an attack later in the same block find the pool full). Each release frame of a
block is looked at once (`retire_panicked_through`); past 64 of them a release frees its places
from the next block on. The racks with such a release are remembered for every rack the stage
holds (`EventStage::note_release`, preallocated): at the end of the block each one's notes are
let go (review 6381333743: a list of 64 racks left the 65th rack's notes holding their places to
their ends). Bounded work (review 6381624428: each look walked the whole pool once per rack, up to
64 racks × 2048 notes × 64 frames in one callback): the admission indexes the block's releases of
the transport's notes once, when an attack first finds the pool full (nothing purges the stage
while the schedule plays), at most 1024 of them (`BLOCK_RELEASE_CUTS`; one staged after joins the
index); each look fills a table per rack and MIDI channel from the index and walks the pool once.
The end of the block reads the stage itself, every release, and walks the pool once. A release of
the transport's notes on every rack (a panic of the transport's notes, or one owed and staged
later, as a recorded All Notes Off falls back to when the owed channel releases are full) lets
the schedule go of them as a rack's own release does (review 6382386841: it was not registered,
and the notes kept their places to their ends).

**The scheduler's places follow the ledger's admission.** A rack's ledger refuses an attack
past its 512 keys; it remembers the note ids of the transport's attacks it refuses
(`NoteStage::refused_transport_attack`, at most 2048 a block, preallocated), and before its next
admission the scheduler lets go of those notes, one walk of the pool after a block with such a
refusal (review 6382386841: a refused note kept its place to its end, so 2048 notes on one rack
left the whole pool full and other racks' notes were refused). It does so first in the next
block, after the plan migration and before the releases put off are retried or any input is
staged: a refused note whose release was put off (the stage full) leaves with its release
(review 6382623717: the release, retried first, took a stage place a later attack needed).

**A panic of the whole graph has a place of its own** in every rack's stage
(`GLOBAL_PANIC_RESERVE`), which nothing else takes: whatever fills a stage (the schedule's
releases, the parameter changes and releases a cancellation keeps), the panic reaches every rack
in its own block, and the scheduler lets go of its notes once it is staged (review 6365889652).
It stands through the block: a rack's own all-notes-off later in the block drops that rack's
earlier events but keeps the panic (review 6366759220: dropped, the rack played on to the later
one, a hosted latch included, while the scheduler had let go of its notes). A panic of the whole
graph later in the block replaces it.
The releases of sources owed from the last block have places of their own too
(`OWED_RELEASE_RESERVE`, 64, one per release that can be owed): an owed cancellation reaches
every rack in the next block (PR #81's review 6421030421). They are staged apart from the rack's
own events until it plays, and take none of the room its budget gives every other source: a
note-off that fits still fits beside them (review 6421210740). Neither does the panic's place:
an event after a panic in its block counts only the rack's own events. A cancellation of a
source whose owed release is staged so takes that release's places, never put off again. A
cancellation staged on every rack (owed or not) is kept apart from each rack's own events until
the rack plays: a rack's own all-notes-off later in the block leaves it at its frame there, as on
every other rack and in the take (review 6421349038).
A panic of one rack frees those notes' places at once, counted from the events that really stay in
the block.

**Panic resets a hosted instrument where its format can.** Note-offs end the notes rawDAWg sent, not
what a plugin plays by itself (a latch, a sequencer). At a panic the adapters also reset the
plugin, at the panic's frame: they split the block at each panic of the block, so what sounds
between two panics plays and stops at the second (review 6365105478). They reset every
instrument a panic reaches, whatever its note ports: one with no note input can still play by
itself (review 6365889652). Panics reach rack instruments only, never effects, so an effect's
tail is never cut.

**A hosted plugin gets notes only through a note input it declared.** CLAP: as CLAP note events
when its first note port takes the CLAP dialect, as MIDI when it takes MIDI only, otherwise none
(review 6366759220: an instrument with no note port, or one taking neither dialect, got CLAP notes
on port 0, which it never declared). VST3: only with an event input bus.

- CLAP: `clap_plugin.reset()`, specified for the audio thread: it kills all voices and resets the
  processing state, and parameters keep their values. A CLAP plugin that follows its format stops
  everything at a panic.
- VST3, best effort: `setProcessing(false)`, then `setProcessing(true)`. VST3 defines no reset a
  host can call while processing. The SDK allows `setProcessing` on the processing thread,
  forbids allocating in it and lets a plugin clear its buffers there, but does not require it
  (review 6365105478): a conforming plugin may keep its latch or sequencer across both calls.
  Every note rawDAWg sent still ends. Our exported VST3 resets its synth there, and no longer
  waits for a lock to: if a state operation holds it, the next block resets first. Deactivating
  the plugin (`setActive`, main thread) would reset it, at the cost of a gap and a round trip to
  the main thread; not done.

**The adapters and our plugins take what the stage sends.** A plan prepares its processors for
the stage's delivery bound under the engine's configured event budget
(`PrepareSpec::max_events`, `engine::delivery_bound`: 8884 for the default 4096 a block,
`rawdawg_types::limits::MAX_BLOCK_EVENTS`), and the hosting adapters size their event lists to it
at activation, the CLAP list with room for the parameter writes queued between blocks as well
(review 6384937060: the lists held the default's events whatever the budget, so with a larger
one a release behind automation was cut off and the plugin played on). VST3 parameter changes
travel apart from the events, in one pool of points for every parameter, sized the same way
with the writes queued between blocks, each queue reading its run in time order: every point of a
block reaches the plugin, a dense curve's last one included (review 6385370290: a queue kept 64
points, and the host took the later ones as the plugin's values). A hosted CLAP plugin's output
events go to a sink that discards them and allocates nothing (the adapter reads none; review
6385370290: a reserved `EventBuffer` grew on the audio thread past its reservation). Parameter
writes made to a running plugin between blocks (`Processor::set_param`: a bypassed insert's
automation, the UI) all reach it at the next block's first frame, so each adapter keeps one slot
a parameter, its latest value (`hosted::QueuedParams`): every write is admitted, and the plugin
gets the value the host reads back (review 6385555528: a queue of 512 writes for CLAP, 4096 for
VST3, refused the later ones while the host took them as the plugin's value). Our exported CLAP
plugin reads each host event once, and admits it to the releases' allowance or the other events'
by that reading: a native note-on of velocity 0 is an attack, as CLAP defines it, and a raw
MIDI note-on of velocity 0 a release (review 6385876717: the native one was admitted as a
release and delivered as a note-off, so it never sounded, and a batch of them past the
releases' allowance ended every note); a hold 2 (CC 69) lift is a release with the sustain and
sostenuto lifts. Our exported VST3 plugin does the same (`admit_event`): a note-on of velocity 0
is an attack, as VST3 defines it (a host sends a MIDI note-on of velocity 0 as a note-off), and
only a note-off takes the releases' allowance (review 6386162187: the same misreading).
**Decision (owner, 2026-12-17): a note-on of velocity 0 keeps each protocol's meaning**
(reviews 6386547410, 6386807115). A CLAP note-on of velocity 0 is a valid attack (CLAP: not a
note-off) whose level is the synth's velocity curve, like any other: as loud as velocity 1 at 0 %
Velocity, 0.3 of it at the default 70 %, silent at 100 %; no CLAP-specific minimum velocity. A
VST3 note-on of velocity 0 is Steinberg's silent note-on: the voice starts in silence and a volume
note expression raises it; our VST3 plugin plays it as an attack at full velocity (its loudness
then the volume's, whatever the velocity sensitivity) with a volume of 0 right after it, which is
the attack's own: it takes no place of the host's allowance (review 6386807115: an added volume
counted there took the place of the host's last parameter point) and is bounded by the attacks
admitted. Through the synth's arpeggiator that volume stays the press's: each step it plays
starts at it, so a silent note-on arpeggiates silently (ADR 0020). That volume reaches the attack alone: a silent note-on without a host id (`noteId`
-1) gets an id of its own, a pitch id with an attack serial (`pitch_attack_id`), which the synth
addresses as that one attack where a plain pitch id addresses every note at the pitch; a
note-off without an id ends the oldest open attack at its key under the id it was given
(`UnnamedAttacks`, 512 open at most, cleared at every reset; past that a silent attack keeps the
plain pitch id: accepted limitation). The plugin admits the host's events, sorts them in time
(the host's order within a frame), and only then resolves these ids and expands the silent
attacks, in the order the notes play (`resolve_notes`; review 6403857368: resolved in the order
the host listed them, a release listed before an attack it followed took the wrong attack's id,
and a note sounded on). An audible note-on without an id keeps the plain pitch id
(review 6403223557: the silent attack's volume, under the plain pitch id, muted a held note at
its pitch with an id of its own). A MIDI 1.0 note-on of velocity 0 is a note-off. The synth has no rule of its own for
velocity 0, and a note's loudness is its velocity curve's and its volume's for every generator
(review 6388767501: the Pluck string's excitation was scaled by the velocity as well, so velocity
set its level twice and a Pluck note of velocity 0 stayed silent whatever its Velocity setting
or volume). A note's volume, expression or pan set before its first sample applies at once,
whether its envelope retriggered or it took the voice over legato (`Voice::note_unrendered`;
reviews 6386807115, 6388767501: a legato note's volume glided from the old note's gain); later
changes glide. A mono
key held while another has the voice keeps its own expression (`HeldNotes<NoteExpr>`, updated by
every expression addressed to it) and takes it back with the voice (review 6386807115: it came
back at the neutral volume). The queued writes
and the values the host reads back go on with the running plugin when a compatible plan takes it
over, swapped without allocating (review 6385706150: they stayed in the retired plan, and a write
made while the insert was bypassed never reached the plugin). The exported plugins take
the default's events, give releases an allowance of their own, sort without allocating, keep the
host's order within a frame (parameter values first: VST3 hands them over apart from the events),
and look at a bounded number of host events; past it, the block ends every note (so with a
larger budget, our own plugin hosted in rawDAWg drops the non-release events past the default's,
and never leaves a note sounding).

## Scope, failure model, limits

Changes: the engine's scheduler and channel render step, the hosting adapters, the exported
plugins' event intake. Unchanged: the project format, the recorder (its echo is taken before the
stage), live routing, the instruments' own voice handling.

Withstands: more keys than the ledger or the scheduler holds, repeated pitches and ids across
sources, edits, rack moves and removals while notes sound, an instrument rebuilt or replaced
while notes sound (it gets no release of a note it never started, N6), a source cancelled with
any hold pedal down or its lift meeting a full stage, a pedal and CC 120/121/123 at one frame in
either order, CC 120 from another sender than a key's, panics at any frame and several in a block
(each resets a hosted plugin at its own frame, whatever its note ports), and a full event block
beside any of them, a panic's included, a rack's own panic later in the block than a panic of the
whole graph, in either order, CC 120 meeting a full stage or hold or its sender's cancellation,
a recorded CC 120 meeting the recorded controllers' quarter, a full stage or the block's
controller budget, a CC 120 meeting a full queue of commands waiting for a plan (a controller reset queued with
it), a key-up or an attack known only by its pitch while another sender holds that key, and a
release earlier in a block than an attack that needs the places it frees.

Accepted:

- A plugin that takes only MIDI cannot tell two sources' notes on one key and channel apart.
- A panic cuts a hosted instrument's release tail; the native instruments let theirs ring.
- A plugin that ignores its format's reset can play on after a panic. A VST3 plugin whose latch or
  sequencer outlives `setProcessing` off and on, as its format allows, plays on after a panic too.
- A note sounding in an instrument that is rebuilt or replaced ends with that instrument (it is
  dropped), not with a release.
- More than 512 keys at once on a channel: the extra ones do not sound (counted). The schedule's
  ones free their places from the next block on; past 2048 refused in one block on one rack, the
  rest keep theirs to their ends.
- CC 120 owed to its rack holds every source's input there, every MIDI channel's, until it plays
  (the next block). One owed beyond the engine's 64 owed pedal lifts and channel releases in a
  block becomes a panic of the whole graph, as a rack's own all-notes-off does there.
- CC 120 (or a rack's all-notes-off) that meets a full hold of timed input plays at the start
  of the next block, not at its own frame; the attacks of its scope held before it and due by its
  frame never start. So does a recorded CC 120 that meets a full stage, and it then also ends what started
  after its frame in its block. A CC 120 refused by a full queue of commands waiting for a plan
  plays at the start of the block that installs that plan.
- More than 64 recorded CC 120 or CC 123 events skipped past one block's controller budget: a
  panic of the whole graph is owed instead of the rest (bounded work).
- More than 1024 releases of the transport's notes in one block: those past them free their
  notes' places at the end of the block, not for an attack later in it.
- More than 512 attacks known only by their pitch sounding at once in one hosted plugin: the
  extra ones are refused (counted). MIDI devices beyond 121 share a host id tag.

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
`crates/plugin-vst3/tests/factory_roundtrip.rs`. Each mutation-checked. Review 6365105478: an
instrument replaced or rebuilt while a sequenced note sounds, a live key held on its pitch
(`a_replaced_instrument_gets_no_release_of_a_note_it_never_started`); two panics in one block with
a key between them, CLAP and VST3 (`check`); a pedal and a CC 123 at one frame in both orders, as
in the native synth (`check`, CLAP with MIDI; the note stage alone in
`the_releases_a_controller_gives_take_its_place_among_its_frames_events`); every hold pedal lifted
at a cancellation and a panic (`a_cancellation_or_a_panic_lifts_every_hold_pedal_its_presser_left_down`). Review 6365889652: a Panic through the engine with a rack's stage full
(`a_panic_reaches_a_full_rack_in_its_own_block`); a hold pedal's lift meeting a full stage
(`a_hold_pedals_lift_that_meets_a_full_stage_is_owed_not_dropped`); CC 120 from another sender
(`all_sound_off_from_one_sender_retires_every_key_of_its_channel`, and the random performances'
model, which now counts a release after CC 120 as stray); a panic resetting a hosted instrument
given no notes (`clap_`/`vst3_a_panic_resets_an_instrument_that_takes_no_notes`). Review
6366759220: a panic of the whole graph and a rack's own panic 64 frames into the same block, both
orders (`a_panic_of_the_whole_graph_stands_through_a_racks_own_panic_later_in_its_block`); CC 120
meeting a full stage (`all_sound_off_that_meets_a_full_stage_is_owed_to_its_rack`) or a full hold
(`all_sound_off_that_meets_a_full_hold_is_owed_to_its_rack`), and its sender cancelled before it
plays, in the block and later (`all_sound_off_stays_when_its_sender_goes_away_before_it_plays`);
the instrument given no notes gets no note event (the same `…_takes_no_notes` tests). Review
6378680775: a key-up known only by its pitch while another sender holds that key, through CLAP
and VST3 (`clap_`/`vst3_a_key_up_known_by_its_pitch_releases_the_key_it_matched`); a recorded CC
120 meeting the recorded controllers' quarter and a full stage
(`a_recorded_all_sound_off_is_never_lost_for_room`) and the block's controller budget
(`dense_recorded_controllers_leave_room_for_notes_and_bounded_work_per_block`); a CC 120 refused
by a full plan fence (`all_sound_off_refused_by_a_full_plan_fence_ends_its_channels_notes_with_that_plan`);
the scheduler's places freed by a CC 120 on one MIDI channel of a full pool
(`all_sound_off_frees_its_midi_channels_places_for_the_schedule`). Review 6379441534: an attack
known only by its pitch beside one with an id, ended by its key-up or its source's cancellation,
CLAP and VST3 (the same `…_key_up_known_by_its_pitch_…` tests); a sustain pedal and a Reset All
Controllers queued with the fenced CC 120 (the fence test); a CC 120 earlier in a block than an
attack it frees a place for, in one block and split, and one after it
(`all_sound_off_frees_places_for_a_later_attack_in_its_own_block`). Review 6381333743: a panic
with no note-offs before it, and through a note stage, then a retrigger known by its pitch and
its key-up, and 520 attacks each ended by a panic, CLAP and VST3
(`clap_`/`vst3_a_panic_takes_the_ids_of_the_notes_known_by_their_pitch`); the fenced CC 120's
sender's own Reset All Controllers (the fence test, both senders); CC 120 on 65 racks in one
block, recorded at one frame and live
(`all_sound_off_on_more_racks_than_a_block_remembered_frees_every_racks_places`). Review
6381624428: a full hold with the CC 120's sender holding a key on another rack, and keys held
before it due before and after its frame (`all_sound_off_that_meets_a_full_hold_is_owed_to_its_rack`);
a key timed for after the plan is in, queued with the fenced CC 120 (the fence test); a recorded
CC 123 on a full pool, and a device's CC 123 freeing nothing
(`a_recorded_all_notes_off_frees_the_transports_places_for_the_schedule`). Review 6382076486: a
recorded CC 123 past the recorded controllers' quarter, on a full
stage and past the block's controller budget (`a_recorded_all_notes_off_is_never_lost_for_room_or_budget`);
an owed recorded CC 120 and a replaced or carried instrument
(`an_owed_recorded_release_goes_only_to_the_instrument_it_was_for`); a release staged after the
admission's index, past a loop wrap (`a_release_after_a_loop_wrap_frees_places_for_a_later_attack_in_its_block`);
the callback cost of 64 release frames on 64 racks with a full pool
(`bench-audio`, "release saturation", `docs/verification/benchmarks.md`). Review 6382386841: a
panic of the transport's notes on a full pool (`a_release_of_the_transports_notes_frees_their_places_for_the_schedule`)
and one owed to the next block (`an_owed_release_of_the_transports_notes_lets_the_schedule_go_of_them`,
in the engine's unit tests); 2048 notes on one rack and another rack's later note
(`a_rack_past_its_ledger_leaves_the_pool_to_the_other_racks`). Review 6382623717: a refused
attack whose release was put off, then an attack that needs the stage's last place in the next
block (`a_refused_attacks_put_off_release_never_takes_a_later_attacks_place`); a CLAP plugin's
direct reset and a retrigger known by its pitch
(`clap_a_direct_reset_takes_the_ids_of_the_notes_known_by_their_pitch`). Review 6384937060: an
engine with a 16 384-event budget, a hosted CLAP synth and 12 000 automation writes before its
note's release in one block (`a_hosted_instrument_gets_its_release_behind_a_larger_budgets_automation`,
`tests/clap_host.rs`); both adapters' lists at the default and the larger budget, and a VST3
note-off behind 9 000 events (`a_hosted_plugin_takes_everything_a_note_stage_can_deliver_in_a_block`).
Review 6385370290: 100 000 output events into a hosted CLAP plugin's sink, under the allocation
guard (`clap_the_output_sink_takes_any_number_of_events_without_allocating`); 100 queued sets and
65 automation points to a VST3 synth's master gain in one block, its last point audible
(`vst3_a_dense_parameter_curve_reaches_the_plugin_to_its_last_point`). Review 6385555528: 5 000
queued writes of a hosted synth's master gain, then one more, in both formats, the last audible
(`clap_`/`vst3_queued_parameter_writes_reach_the_plugin_at_their_latest_value`). Review
6385706150: a write queued, then the running plugin taken over by a compatible plan, in both
formats: the replacement reads it back and the plugin plays it
(`clap_`/`vst3_queued_parameter_writes_go_on_with_the_running_plugin`). Review 6385876717: a
native CLAP note-on of velocity 0 and a MIDI one, read and played by our exported CLAP synth
(`a_native_note_on_of_velocity_zero_is_an_attack_and_a_midi_one_a_release` in its unit tests,
`tests/host_roundtrip.rs`); more such attacks than the releases' allowance, ending no note
(`a_batch_of_attacks_past_the_release_allowance_ends_no_note`). Review 6386162187: the same for
our exported VST3 plugin (`a_note_on_of_velocity_zero_is_an_attack` and
`a_batch_of_attacks_past_the_release_allowance_ends_no_note` in its unit tests,
`tests/factory_roundtrip.rs`). Review 6386547410: that A4 silent until its volume expression,
then sounding until its note-off; the synth's expression ramps still glide once a note sounds
(`expression_changes_are_ramped_without_clicks`). Review 6386807115: a silent start taking a legato voice
over (`a_silent_start_taking_a_legato_voice_over_is_silent_at_once`), a held mono key taking the
voice back with its own volume, raised or not, before or while another held it
(`a_held_mono_note_takes_the_voice_back_with_its_own_volume`), an attack of velocity 0 following
the velocity curve at 0, 70 and 100 % and ending at its note-off
(`an_attack_of_velocity_zero_follows_the_velocity_curve`, in
`crates/synthesizer/tests/expression.rs`); a silent VST3 attack and `MAX_BLOCK_EVENTS - 1` gain
points, the last one heard (`tests/factory_roundtrip.rs`); the CLAP round trip's velocity-0 A4
sounding until its note-off. Review 6388767501: a Pluck-only patch's note of velocity 0
following the velocity curve, with a volume at its attack, and a silent start raised at its
attack (`a_pluck_note_of_velocity_zero_follows_the_velocity_curve`); a legato note's volume sent
with it applying from its first sample, and a later one gliding
(`a_legato_notes_volume_sent_with_it_applies_from_its_first_sample`). Review 6403223557: A4 held
with id 17, then a silent A4 without an id: A4 plays on at its level, and the note-offs end both
(`tests/factory_roundtrip.rs`); the ids given and the order of releases
(`a_silent_attack_without_a_host_id_is_addressed_alone_and_released_in_order`, the VST3
plugin's unit tests). Review 6403857368: a silent A4 without an id held, then A4 events without an
id listed `off@64, on@32, off@0`: the new A4 ends at 64 (`tests/factory_roundtrip.rs`), each
release under the id of the attack it follows
(`notes_without_a_host_id_are_resolved_in_the_order_they_play`). Review 6366749168: a choke sent
live through the stage ends a hosted note, CLAP and VST3, with the attack's own id and with a pitch
id (`clap_a_choke_through_a_note_stage_ends_the_hosted_note`, `vst3_…`), and the samplers' notes
under the pedal (`a_choke_ends_a_note_the_pedal_holds`).
Cost: `docs/verification/benchmarks.md`. Open: an independent third-party instrument (PL-05),
including a VST3 plugin whose latch outlives `setProcessing` (not available here: our exported
VST3 resets in it; what such a plugin gets is the note-off of every note, checked by
`vst3_a_panic_gives_each_attack_one_release`).
