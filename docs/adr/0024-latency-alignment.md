# ADR 0024 — Effect latency delays everything alike, and an export starts with the song

Status: accepted · Date: 2026-12-25 · Issues #138, #141, #143, #144, #146 ·
Requirements: CORE-05, CORE-08, IO-03, IO-04, IO-06; `docs/ARCHITECTURE.md` "Graph model"

## Context

An effect that needs to look ahead (Pitch, Spectral, a lookahead limiter, a hosted plugin) gives
its output late and says by how much. The graph compiler already delayed the shorter paths into
each mixer channel by the longest one, but only for instruments, strips and sends. What did not
pass through there kept the transport's time: audio clips, the metronome and the count-in,
automation, and a sidechain on its way past the inserts of its channel. An export began with the
latency as silence and lost as much of its end, and each stem was late by its own strip's latency.

## Decision

The transport's position is what the engine renders next; what is heard is `latency` frames behind
it. Everything that belongs to a position is delayed to the audio of that position.

1. **Audio clips** are summed in a bus of their mixer channel (`ClipBus`) and delayed by the
   channel's input latency. A channel without latency has no bus, and clips go straight into it.
2. **Clicks.** The metronome and the count-in are delayed by the latency of the whole mix.
3. **Sidechain.** A channel's sidechain signal is delayed by each insert it passes, bypassed or
   not, so the next one gets it with the audio.
4. **Automation** of an insert waits in a queue of that insert (`LateParams`) for the latency
   before it, counted in rendered frames: it goes on over a loop wrap, a seek and a stop, as the
   audio does. The queue is allocated with the plan, from the densest stretch of automation that
   can wait at once.
5. **Exports** render the latency on top and drop it from the front: the mix by the master's
   latency and the protection limiter's lookahead, each stem by its own strip's.
6. **MIDI takes** are moved earlier by the latency of the mix when the recording started, as
   audio takes already were: the player follows what is heard. A note played after a loop wrap to
   the end of the pattern still heard goes to that end.
7. **Plan swaps** hand over each delay whose length did not change, and the waiting automation.

## Scope

Unchanged: how latency is reported and summed, the compensation between strips and sends, the
project format, and the recording offset.

## Invariants

- A project played with an effect's latency sounds as it does without it, shifted by the latency
  of the mix, also while it is edited.
- An export and each of its stems start at the chosen start and are as long as the chosen range
  and tail.
- A project without latency has no added delay.
- The audio thread allocates nothing for it, and the waiting automation is bounded (65,536 values
  for each insert). What does not fit is counted as a dropped event, and the latest value of
  each parameter is written again.

## Failure model

Plan swaps while clips, clicks, keys and automation are on their way; loops shorter than the
latency; an effect's latency changing during playback (a new plan with new delays, which start
empty: a gap as long as the latency, as for the other paths before this change).

## Accepted limitations

- **Monitored input is not delayed.** It would make singers and players hear themselves late. A
  channel that monitors and also plays late material does not line up at its inserts.
- A knob turned by hand, or by a MIDI controller, acts at once.
- The playhead, the meters and what tempo-synced effects and hosted plugins are told of the
  transport follow the position being rendered, not the one heard.
- What a linear-phase effect gives before the start of the song (its pre-ringing) is dropped from
  an export.
- In Song mode a note played just after the loop wrapped, to the end still heard, is placed just
  before the loop's start.
- The protection limiter's lookahead (1 ms) is not part of the published latency, so takes keep
  it, as audio takes did.

## Alternatives

- **Send the transport ahead of each path instead of delaying.** Each channel would need its own
  position over loops, tempo changes and seeks. Delays need one number each.
- **Delay automation in the schedule** (shift its ticks at compile time). A value near the loop's
  end would be lost or land in the next pass.
- **Delay the monitored input too.** Correct at the inserts and unusable for the performer.
- **Leave the export's silence and let the user trim it.** Stems of different strips would each
  need another trim.

## Verification

`crates/audio-engine/tests/latency.rs` plays each project with and without the latency and compares
the two sample by sample, with plan swaps in between, no allocation on the audio path and no
dropped event. The recorder's unit test and an app test cover MIDI takes. Every rule above was
broken on purpose and caught. Listening on real hardware: not run.
