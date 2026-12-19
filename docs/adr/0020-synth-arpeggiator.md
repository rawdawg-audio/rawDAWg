# ADR 0020 — The arpeggiator is part of the native synth

Status: accepted · Date: 2026-12-15 · Owner decision of 2026-12-15 on PR #81 · Supersedes ADR 0018
· Plan: `docs/plans/synth-arpeggiator.md` · Requirements: **SYN-11** (new); touches SYN-03, SYN-04,
SYN-05, SYN-08, SYN-10, CORE-08, DATA-02, IO-06, PLUG-01, QUAL-01 · Amends ARCHITECTURE.md §4,
DSP.md, PROJECT_FORMAT.md §4, PLUGIN_API.md

## Context

ADR 0018 gave every rack channel an arpeggiator, between its events and whatever instrument it
held. That put a musical feature in the engine's note path, so synth presets and the exported synth
had none, and the engine's note bookkeeping and the arpeggiator's grew into each other through many
review rounds. The owner decided that the arpeggiator is a feature of the native synth.

## Decision

- **In the patch.** `Patch::arp` holds `{on, mode, rate, octaves, gate, latch}`. It is stored only
  when it differs from the default, which is off: a patch without it loads with the arpeggiator off,
  and existing patches save byte for byte as before. An out-of-range value refuses the patch.
- **The synth's own parameters,** IDs 60 to 65 (`arp.on` … `arp.latch`). Automation, MIDI learn,
  undo, presets and the exported plugins' parameter lists carry them with no code of their own.
- **Between the events and the voices.** `synthesizer::arp::Arp` belongs to the `Synth` and hands it
  each event in time order. The synth owns its voices, so the arpeggiator owes releases for its own
  notes only, which have a note key no input can have. There is one implementation: the app, the
  export and the CLAP and VST3 synth all run this one.
- **A clock all of them can fill.** `TransportView::segments` lists the stretches of a block over
  which the song position moves, or stands still, at one tempo or one tempo ramp: frame, whether it
  moves, position, tempo, and the tempo's change a frame. The engine starts one at each loop wrap
  and tempo change; the CLAP export at the block's start and at each transport event, a stop, a
  start and a ramp (`tempo_inc`) included (review 6365021479); the VST3 export at the block's start,
  the only one VST3 tells. A block split into several `process` calls gives each part its own. No
  segment, or one that stands still, means the steps run on a free clock: a time of its own in
  quarter notes that goes on along the tempo (and ramp) the song stands still at, so a ramp gives
  the same steps however blocks are cut (review 6365867980). A tempo change while stopped applies
  to the rest of the step under way. It describes transport only.
- **A line is stepped once.** In a run of blocks the arpeggiator counts grid lines, and converts each
  to a frame once, rounded as the tempo map rounds it. A position up to half a tick off the expected
  one goes on with the run (hosts report it a little off); anything more is a jump, and the next
  line is the first from there.
- **Keys are the player's, not the sound's.** Another preset or a structural edit rebuilds the synth
  from silence. `Processor::keep_playing_from` hands the new one the keys held or latched, and they
  play on with the new patch's arpeggiator. The plugins do the same for a state loaded while active:
  the CLAP plugin through its mailbox (ADR 0021); the VST3 plugin prepares the new processor off
  its audio lock and holds the lock only to swap it in, and a block that finds the lock taken
  keeps its events (a key-up among them) for the next block it plays, before that block's own
  and in their own order (reviews 6405504064, 6405732212); when it takes settings changed outside
  `process` at that block's start, only the parameter values that lead the block join them. An
  effect's state still loads into the running effect, and the limiter's lookahead, which sets its
  latency, takes effect at the next prepare, as a write's does: its latency and bypass delay stay
  what the host was told at activation. (An effect whose latency follows a parameter as it moves,
  the distortion's oversampling and mode, the delay's mode, changes it without a VST3 host being
  told, through a write as through a state load: as before, an accepted limitation.)
  A synth that took them goes on with its rack's note stage and scheduled notes (ADR 0019 gives a
  rebuilt instrument an empty one otherwise), and with the command boundary of its releases: a
  key-up or pedal lift sent before the rebuild, still queued, reaches it (review 6404702383),
  while an attack or a parameter write sent before it stays the old patch's (review 6404863106).
- **A take keeps what the arpeggiator hears** (review 6417011446). Notes pressed within one tick
  keep the order they were pressed in (`Note::order`), and the transport attacks them in that
  order, so As Played steps as it did live. A sender's All Notes Off with the pedal up takes that
  sender's presses on its channel from the latch; the take cannot replay the message (it plays
  back as one source, and would end other devices' notes), so each note of those presses keeps
  it (`Note::unlatch`), at its key-up for a held one and at the message for one Latch kept (of
  the chord Latch held then), and the schedule sends `EventKind::NoteUnlatch` there: the press
  leaves the latch, its steps end with their gates, nothing is cut. Hosted plugins ignore it (live,
  they get each key's note-off for All Notes Off, so their latch behaves the same). A Song take's
  pattern and clip reach its last unlatch; while a hold pedal is down no new chord starts (the
  pedal keeps the arpeggiator's released keys over it). A panic, or a source's cancellation,
  takes the addressed presses from the latch whatever the pedal, and the take records an unlatch
  for them too (review 6418077480): in the native arpeggiator only (a hosted plugin, reset by a
  live panic, ignores the unlatch in replay). An All Notes Off under the pedal ends the steps of
  its sender's presses sounding and leaves the presses (the pedal keeps them): the take records
  that as an unlatch that keeps the press (`Note::unlatch_keeps`), which ends the press's steps
  sounding, with their release, and nothing more (review 6418551113). The take decides with the
  arpeggiator as it played at the message or panic, not the saved patch (review 6418551113):
  the engine passes each All Notes Off and panic it records with its instrument's
  `Processor::arpeggiator()` (on, Latch on, settings and automation applied; a morph rack's
  corners together), sends right before it the presses that own the arpeggiator's steps
  sounding at its frame and that it addresses, by sender, MIDI channel, note id and key, each
  once per synth
  (`Processor::arpeggiator_owners`, `Recorded::StepOwner`: an exact list, at most one per step
  slot, never a guess, review 6420111000; it reads both, for a panic or a source's
  cancellation, which reach every rack, from the rack live notes last went to), and the take
  keeps an unlatch only where the arpeggiator was on, for the notes the message just ended, for
  those of the chord it still kept, by Latch or by a pedal down on their channel, whoever pressed
  it (another device's pedal keeps a cancelled device's keys), and for those whose press owns a
  step still sounding, whatever keeps the press now (a step sounds to its gate after its key is
  let go, or after the pedal that started it lifts, and the message ends it; reviews 6418551113,
  6419341296): the arpeggiator names them, and the take finds them by the same sender, MIDI
  channel, note id and key (the note stage passes live note ids through; a MIDI device and the
  typing keyboard give each press its own): with the arpeggiator off nothing is kept, and a panic does not extend a Song take. A note keeps one unlatch: the first, or a later one that
  takes its press from the latch after one that kept it. On replay the arpeggiator takes an
  unlatch as it comes,
  without looking at the pedal again: the take decided with the pedal it heard, and a pedal event
  on the same frame may reach it on either side, by the block size. Notes without a recorded
  press order reach the instrument by MIDI channel, then pitch, as before (their attack ids are
  given in that order; the one exception is a chord whose attack ids straddle their wrap, once in
  16 777 216 attacks). Recorded notes keep their press order
  whatever their MIDI channel, and the transport attacks a frame's notes by attack id, before
  their MIDI channel. Accepted limitations: a take does not see the transport's own keys or hold
  pedal, so in an overdub a key the song held while a new chord began can leave a chord the
  recording does not unlatch, and an All Notes Off under a pedal the song held is recorded as an
  unlatch the live arpeggiator did not make; the take reads the arpeggiator as the blocks before
  the message's left it (a change of its settings in the message's own block, before or after
  it, is not seen; of its steps, those whose gate ends before the message are left out, so no
  release is stored for a step already over, and one the message's own block starts is not
  seen: the take keeps no release for it, and it sounds to its gate in replay), and for a
  pedal-kept press it looks at the pedal down then, not at the key-up (a pedal lifted and pressed
  again in between records an unlatch of a press the arpeggiator had let go, which ends nothing);
  a panic or a cancellation is read with the arpeggiator of the rack live notes last went to, so
  a take whose notes went to another rack before (the selected channel changed while recording)
  reads it with the last one's; the owners go with their message only when the record queue has
  room for them all and the message, never without it: when it has not, they are left out
  (counted with the record overflows), get no unlatch, and their steps sound to their gates in
  replay; of two All Notes Off under the pedal, a
  note keeps the first, and of one under the pedal and a later one that takes the press from the
  latch, the later only (the step the first ended sounds to its gate in replay); a note that owes both an unlatch and a later choke gets the earlier only (no
  source in the app sends a choke today); attack ids wrap after 16 777 216 attacks, and a chord
  whose ids straddle the wrap reaches the arpeggiator in another order once.
- **A take keeps a choke.** A note choked while held, or after its key-up (its release, or Latch
  keeping it), keeps the choke (`Note::choke`), and the schedule plays it as a choke: at the note's
  end in place of its key-up (a note lengthened later is choked at its new end), or at its time
  after the key-up. The arpeggio a take replays stops where it stopped live (review 6405732212).
  A choke past its pattern's end (a note moved or pasted there) is kept and never sent, in
  Pattern mode and in every pass of a Song clip; one past a Song clip's end comes at the clip's
  end, so a latched arpeggio stops with the clip. A clip's end there is the end of its source as
  the song plays it on: Split's right half extends it (the right half records its left half,
  `Clip::split_from`) while it still starts where the left half stops, on its track and in its
  source, and both play. Nothing is inferred from where clips lie: two clips placed or trimmed
  to meet stay separate, and a note ends at its own clip's end as before (review 6416545368);
  copies of both halves keep their link, a copy of a right half alone does not; splitting a
  left half again moves its right half's link to the new piece that now ends where it starts,
  so two splits sound the same in either order. One pass over the clips. Make unique on a half
  gives it a pattern of its own: it no longer carries on the other half's source, and a note of
  the left half ends at the seam (accepted limitation). So a split changes neither a note's key-up nor its choke (review 6415184228). A note the
  schedule ends early (a stop, a seek, the loop's end) before its key-up gets its key-up and
  the choke it owes after it together, so a hosted plugin's arpeggio, told no stop, ends too. A Song take's pattern and clip reach its last
  choke (review 6406164792). A take that wraps keeps no choke from a later pass. A take does not know the instrument: a choke of
  every note on a key cuts released notes as the native instruments do, also when a hosted CLAP
  plugin, which took it only for its held keys, played the take live (accepted limitation).
- **A Rate change keeps the clock's time.** Inside a block (a host's event) or between blocks (an
  editor's write, a host's flush), the next step is one new step after the last: on the song's
  grid while it moves, and on the free clock's time while it stands still, which counted each
  stretch at its own tempo (review 6404863106).
- **A note is ended as the host addresses it** (reviews 6365021479, 6365867980, 6366749168). A
  release or a choke from a sender ends its notes on its MIDI channel, in the arpeggiator and the
  synth alike (`release_addresses`): the notes started under its note id (a pitch id is an id too),
  on its key unless it gives `ANY_KEY`. So MIDI's note-off, a plain pitch id, ends one MIDI press
  of the key, the earliest, and never a note with an id of its own on that key. A CLAP host's
  note-off or choke on a key without an id is the one wildcard: `any_note_id(key)`, a pitch id with
  the reserved attack serial `ANY_ATTACK_SERIAL` (no attack gets it; the VST3 export's attack
  serials stop one short of it), ends every press of the key. The CLAP export keeps the host's
  wildcards: one on every channel is one on each, a key of -1 beside an id is `ANY_KEY`, and one
  with neither key nor id ends every note of the channel (All Notes Off for a release, All Sound
  Off for a choke). A choke (`EventKind::NoteChoke`) drops its key whatever holds it and cuts the
  arpeggiator's notes played for that press with no release: those within their gate (the
  arpeggiator's own record), and those past it, sounding their release or held by the pedal (each
  voice the arpeggiator starts keeps the address of the press it plays for, `Voice::origin`, also
  in a mono patch's held keys, until the voice is gone). A choke also cuts a mono patch's note in
  its release, which is no longer the held key (review 6404702383). A choke of a key already up
  goes through the rack's note stage by its note id (ADR 0019), so it stops a latched key's
  arpeggio too.
- **The senders' controllers.** All Notes Off (CC 123) lets go of its sender's keys on its MIDI
  channel; the pedal keeps them, as it keeps a note played directly. All Sound Off (CC 120)
  silences the channel: every sender's keys there go, latched or kept by the pedal, and none of
  their notes starts again; the pedal stays as it is (review 6404702383).
- **It asks to go on.** While on, the synth's tail is infinite, so a host does not put the plugin to
  sleep between two steps.
- **The morph rack.** Each renderer plays its own patch's arpeggiator, every block, also without
  weight, so moving the pad never shifts a step. Corners with different arpeggiators count as
  different structures (unless all are off): the single-synth morph does not blend them, and the
  rack is offered.
- **Randomize, Evolve and Breed** leave it as the (first) parent has it. Seeds give the sounds they
  gave before. Evolve's renders, which compare sounds, leave it out.
- **Panic** ends it everywhere: the synth forgets its keys, and a hosted plugin is reset (ADR 0019).

## Invariants

1. Off, the synth sounds bit for bit as it did without an arpeggiator.
2. Every note it starts ends exactly once: at its gate, at Off, at its key's source's cancellation, at
   a panic, or with the voices when the sound is replaced.
3. The same events, transport and settings give the same notes at the same frames, in the app, the
   export and both plugins, however blocks are cut.
4. A patch keeps its settings exactly through a project, a preset file and a plugin's state.
5. Nothing allocates or locks on the audio thread; at most one step is taken a frame.
6. A release or a choke reaches only the notes it addresses (`release_addresses`): MIDI's note-off
   ends one MIDI press of its key, never a note with an id of its own there; a choke silences every
   note the arpeggiator played for the press it addresses, its release included.

## Alternatives

- **Every channel** (ADR 0018). Superseded.
- **A chain of MIDI effects per channel.** A possible later feature with its own ADR.
- **Giving processors the tempo map.** The plugins have none to give.
- **Splitting the instrument's `process` at loop wraps and tempo changes.** It would change every
  existing render slightly, since the synth's control rate restarts at each call.

## Accepted limitations

- Samplers, SoundFonts and third-party instruments have no arpeggiator.
- Loading a preset or Reset to Init replaces the arpeggiator with the new sound's.
- A gate is measured at the tempo where its step starts. A tempo change inside a step can leave a
  short gap or overlap at a full gate.
- At most 128 presses and 32 different pitches are held; more are counted (`SynthStats`) and not
  arpeggiated. Off, they sound as usual.
- VST3 tells no loop wrap inside a block: the steps follow from the next block on. rawDAWg's own hosts
  tell a plugin the transport at the block's start only, as before.
- The morph rack exposes its pad only, so its corners' arpeggiators cannot be automated there.
- A take holds the keys played, on ticks: replayed, a step within a tick of a key press or release
  can differ.
- Per-note expression of a held key does not shape the arpeggio's notes.
- Older builds ignore `arp` and drop it when they save.

## Compatibility

Nothing of ADR 0018 was released. Existing projects and presets load, sound and save as before:
a note and a clip gain optional fields (`Note::choke`, `Note::order`, `Note::unlatch`,
`Note::unlatch_keeps`,
`Clip::split_from`), absent and not written when unused, and clips that meet without a recorded
split keep their boundaries.
The exported synth has six more parameters; existing IDs are unchanged.

## Verification

`crates/synthesizer/src/arp/tests.rs`, `crates/synthesizer/tests/arpeggiator.rs` and `morph_rack.rs`,
`crates/audio-engine/tests/arpeggiator.rs`, `crates/plugin-host/tests/arpeggiator.rs`,
`crates/plugin-clap/tests/transport.rs` and `note_addresses.rs` (review 6366749168: a choke after
the gate cuts the step's release, `a_choke_after_the_gate_cuts_the_steps_release`, also in the
synth's tests in every voice mode; a MIDI note-off and a CLAP note with an id on one key,
`a_midi_note_off_ends_the_midi_attack_alone_not_a_note_with_an_id_on_its_key`; keys held through a
preset load, `keys_held_through_a_preset_load_end_the_arpeggio_when_they_come_up`), the synth view's tests in `crates/app/src/ui/tests.rs`, and
HL-ARP. Open: a MIDI keyboard with a pedal (MIDI-01, HW-02), real desktops (GUI-01), third-party hosts
(PL-03, PL-04, PL-05).
