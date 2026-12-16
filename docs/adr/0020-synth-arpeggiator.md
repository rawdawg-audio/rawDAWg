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
  play on with the new patch's arpeggiator. The plugins do the same for a state loaded while active.
- **A note is ended as the host addresses it** (reviews 6365021479, 6365867980). A release or a
  choke from a sender ends its notes on its MIDI channel, in the arpeggiator and the synth alike
  (`release_addresses`): by note id, and by key too when it gives one; without an id, by key. MIDI's
  note-off ends one press of the key, the earliest; a CLAP host's note-off without an id
  (`ANY_NOTE_ID`) ends every press of it. The CLAP export keeps the host's wildcards: one on every
  channel is one on each, a key of -1 beside an id is `ANY_KEY`, and one with neither key nor id ends
  every note of the channel (All Notes Off for a release, All Sound Off for a choke). A choke
  (`EventKind::NoteChoke`) drops its key whatever holds it and cuts the arpeggiator's sounding steps
  of that key's press, also once the key is up, with no release.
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

Nothing of ADR 0018 was released. Existing projects and presets load, sound and save as before.
The exported synth has six more parameters; existing IDs are unchanged.

## Verification

`crates/synthesizer/src/arp/tests.rs`, `crates/synthesizer/tests/arpeggiator.rs` and `morph_rack.rs`,
`crates/audio-engine/tests/arpeggiator.rs`, `crates/plugin-host/tests/arpeggiator.rs`,
`crates/plugin-clap/tests/transport.rs`, the synth view's tests in `crates/app/src/ui/tests.rs`, and
HL-ARP. Open: a MIDI keyboard with a pedal (MIDI-01, HW-02), real desktops (GUI-01), third-party hosts
(PL-03, PL-04, PL-05).
