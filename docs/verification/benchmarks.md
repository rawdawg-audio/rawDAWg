# Reference benchmarks (TESTING.md "Performance", QUAL-04)

Offline engine measurements from `cargo run --release -p xtask -- bench-audio --seconds 300`
(source: `xtask/src/bench.rs`; raw report: `target/verification/bench-audio.json`). These are
block-render times of the engine on a normal-priority thread, **not** device callback timings.
Real callback distributions, xruns and note-on latency on real audio hardware remain **HW-01
(BLOCKED)**.

## Machine and conditions

| Item | Value |
|---|---|
| CPU | 12th Gen Intel Core i7-12650H (8 cores, 16 threads), laptop |
| OS | Ubuntu 22.04.4 LTS under WSL2, kernel 5.15.167.4-microsoft-standard-WSL2 |
| Build | release (`opt-level 3`, thin LTO, line-table debug info), commit `06dc6f2` + benchmark changes |
| Thread | one ordinary thread, no real-time priority, power settings not controlled |
| Date | 2026-11-25 |

This is **not** the TESTING.md reference target: that calls for Ubuntu 24.04 or Windows 11 on
bare metal with recorded power settings. Treat these numbers as engineering data, not acceptance.

## Workload

TESTING.md default fixture, built in code (`bench::reference_project`), played in song mode at
48 kHz:

- four native synths (default patch), each holding an 8-note chord retriggered every bar (32 held
  notes, plus release overlap);
- four sampler tracks playing the generated fixtures (sine, noise, sweep, impulse) on every beat;
- every track on its own mixer channel with parametric EQ and compressor, two post-fader sends to a
  hall and a plate reverb bus, master limiter insert plus master protection;
- automation of synth 1's filter cutoff and of an EQ band gain across the whole song.

Output is audible (RMS 0.085) and finite in every run. Peak sounding voices 68 (32 held synth notes,
releases and sampler hits). One second of warm-up is excluded.

## Results: reference workload

Deadline at 48 kHz is 5.333 ms for 256 frames and 2.667 ms for 128 frames.

| Run | Block | Realtime factor | p50 ms | p99 ms | max ms | p99 / deadline | max / deadline | Plan compile ms |
|---|---|---|---|---|---|---|---|---|
| 1 | 256 | 7.3x | 0.695 | 1.229 | 3.525 | 23% | 66% | 20.6 |
| 2 | 256 | 7.3x | 0.687 | 1.203 | 4.005 | 23% | 75% | 16.0 |
| 3 | 256 | 7.1x | 0.703 | 1.374 | 9.108 | 26% | 171% | 21.3 |
| 4 | 256 | 7.1x | 0.700 | 1.259 | 6.328 | 24% | 119% | 18.7 |
| 1 | 128 | 7.2x | 0.349 | 0.638 | 2.397 | 24% | 90% | 15.6 |
| 2 | 128 | 6.7x | 0.366 | 0.830 | 4.487 | 31% | 168% | 12.8 |
| 3 | 128 | 6.7x | 0.367 | 0.820 | 3.392 | 31% | 127% | 17.3 |
| 4 | 128 | 7.2x | 0.347 | 0.667 | 2.697 | 25% | 101% | 15.7 |

256-frame runs cover 300 s of audio; 128-frame runs cover 60 s. Run 3's figures come from console
output only; its JSON was overwritten by run 4.

Against the TESTING.md targets at 256 frames:

- **p99 ≤ 50% of the deadline: met** in all four runs (23–26%).
- **max ≤ 90% of the deadline: not met** in runs 3 and 4 (171%, 119%). Run 4 had one block over
  the deadline in 56 250.

### What the slow blocks are

Run 4 also recorded each block's on-CPU time (`CLOCK_THREAD_CPUTIME_ID`). For every block above
50% of the deadline, on-CPU time equals wall time within 0.01 ms, so the guest kernel did not
deschedule the thread. That does not rule out hypervisor preemption under WSL2, which can be
counted as on-CPU time in the guest.

The workload repeats every 8 s. The slow blocks fall at different positions in that loop: 3.98 s
(three consecutive blocks, one event), 3.49, 6.97, 2.47, 0.72, 3.76 and 1.00 s. They occur in only a
few of the 37 repetitions, so they are not a fixed cost of a code path in this workload. Several sit
next to note-on beats, which are the heavier blocks. **The cause is open.** CPU frequency changes
and the virtualised environment are suspected but not shown. The next step is the same benchmark on
bare-metal Ubuntu 24.04 with a real-time-priority thread, then HW-01 on a real device.

The first version of the on-CPU measurement read `/proc/thread-self/schedstat`. On this kernel that
file advances in 10 ms ticks, so those readings were discarded.

## Results: single units (256 frames, run 4)

Each listed effect alone on a stereo sine-plus-noise signal, 5 s per unit:

| Effect | mean µs | p99 µs | p99 / deadline |
|---|---|---|---|
| Parametric EQ | 3.1 | 4.6 | 0.1% |
| Compressor | 5.0 | 5.6 | 0.1% |
| Limiter | 17.9 | 24.8 | 0.5% |
| Gate | 2.2 | 2.4 | 0.0% |
| Distortion | 26.5 | 61.8 | 1.2% |
| Per-band distortion | 10.3 | 11.7 | 0.2% |
| Delay | 6.3 | 10.3 | 0.2% |
| Chorus | 20.6 | 37.6 | 0.7% |
| Flanger | 9.3 | 26.5 | 0.5% |
| Phaser | 15.5 | 23.8 | 0.4% |
| Pitch / formant | 27.0 | 62.0 | 1.2% |
| Granular | 14.8 | 25.5 | 0.5% |
| Spectral | 35.4 | 103.8 | 1.9% |
| Reverb | 58.7 | 110.6 | 2.1% |
| Convolution | 1.5 | 2.4 | 0.0% |
| Stereo | 0.8 | 0.8 | 0.0% |

The convolution figure in this table has **no impulse response loaded**, so it measures
pass-through only. Convolution with real impulse responses is measured below.

### Convolution with an impulse response

Stereo, 100% wet, exponentially decaying noise as the impulse response, 256-frame blocks, 5 s per
length, release build. The first version used 256-sample partitions for the whole response, so
its cost grew linearly with length. At the specified 30-second maximum it could not keep up: its
mean block time was above the deadline. The convolver now keeps 256-sample partitions for the
first 8,192 samples and uses 4,096-sample partitions for the rest, with each tail chunk's work
spread evenly over 16 blocks. The output is unchanged: a 20,000-tap test still matches direct
convolution.

| Impulse response | Before: mean µs | Before: p99 µs | After: mean µs | After: p99 µs | After: p99 / deadline |
|---|---|---|---|---|---|
| 1 s | 101 | 190 | 32.6 | 86.6 | 1.6% |
| 5 s | 554 | 898 | 58.8 | 127.5 | 2.4% |
| 10 s | 1,220 | 1,969 | 101.0 | 171.2 | 3.2% |
| 30 s (maximum) | 5,467 | 7,550 | 310.5 | 530.9 | 10.0% |

### Four-corner morph

Four corners of the default synth patch with different values for 136 automatable parameters:

| Measure | mean µs | p99 µs | p99 / 256-frame deadline |
|---|---|---|---|
| Computing one blend (main thread, per pointer move) | 38.7 | 70.5 | 1.3% |
| Synth, 8 notes, morph still | 74.5 | 143.5 | 2.7% |
| Synth, 8 notes, morph moving (136 parameter events every block) | 89.3 | 157.1 | 2.9% |

Moving the morph adds about 15 µs per block on average for the parameter changes.

Default synth patch, one instance:

| Notes requested | Sounding | mean µs | p99 µs | p99 / deadline |
|---|---|---|---|---|
| 1 | 1 | 12.1 | 18.9 | 0.4% |
| 8 | 8 | 86.0 | 135.2 | 2.5% |
| 32 | 32 | 309.0 | 545.8 | 10.2% |
| 64 | 32 | 309.8 | 522.6 | 9.8% |

The default patch's polyphony is 32 voices per instance, so 64 requested notes sound as 32.

## Channel note stage (CORE-09, ADR 0019, 2026-12-15)

Every rack channel runs its note stage. `cargo run --release -p xtask -- bench-audio --seconds 60`
on the machine above (WSL2, ordinary thread). The reference workload with it: 256 frames p50
0.735 ms, p99 1.222 ms, max 2.717 ms; 128 frames p50 0.370 ms, p99 0.656 ms, max 1.802 ms; no block
over its deadline.

| The stage alone, 48 kHz | Block | mean µs | p99 µs | p99 / deadline |
|---|---|---|---|---|
| Idle | 256 | 0.0 | 0.0 | 0.0% |
| 128 keys held, 32 key events a block | 256 | 1.5 | 1.5 | 0.0% |
| Ledger full (512 keys), 4096 key events a block | 8192 | 577 | 801 | 0.5% |

Memory: 20 616 B a channel, and one pair of output and sort buffers an engine (418 560 B). The
shared event capacity `MAX_BLOCK_EVENTS` grew from 4096 to 8720 events, and the hosting adapters'
and exported plugins' event lists with it.

Review 6365105478 (2026-12-16): the stage no longer sorts its output and keeps three hold pedals.
Memory, from the same command: 20 744 B a channel, one output buffer an engine (210 048 B);
`MAX_BLOCK_EVENTS` was 8754 (review 6365889652: a rack's stage keeps one more place, for a panic of
the whole graph; one output buffer an engine of 8754 events, 210 096 B); since PR #81's review
6421030421 it is 8882, the stage keeping 64 places for owed releases too (213 168 B an engine; not
re-measured), and since review 6426295402 8884, one more place for the transport's cancellation
(213 216 B an engine; not re-measured). Timings not re-measured: the run on 2026-12-16 shared the machine
with another build (load average 20–29 on 16 cores; 108 reference blocks over their deadline),
so its figures are not evidence. The stage figures above stand until a run on an idle machine.

### Release saturation (review 6382076486, 2026-12-16)

The schedule's release bookkeeping at its worst in one callback: 69 racks, 2048 long notes filling
every place of the scheduler on four of them; in one 2048-frame block, recorded All Sound Off (CC
120) on 64 racks with no notes at its first tick and on one of them at each of the next 63 ticks,
and an attack on a fifth rack after each of those 64 release frames, refused (the pool stays
full). `cargo run --release -p xtask -- bench-audio --units-only`, "release saturation": that block
timed alone, 40 runs, a new engine each, against the same block with no release. The whole block
is timed: the synth voices of 2048 notes are most of it.

| One 2048-frame block (deadline 42.7 ms) | before the fix (`b0d60bb`) mean / p99 | after mean / p99 |
|---|---|---|
| No release | 12.9 ms / 15.3 ms | 12.9 ms / 16.5 ms |
| 127 CC 120 at 64 frames on 64 racks | 19.4 ms / 26.2 ms | 13.1 ms / 14.5 ms |

The releases cost 6.5 ms of that block before (each refused attack walked the pool once per rack:
64 × 64 × 2048 notes) and 0.2 ms after (the block's releases indexed once, the pool walked once per
release frame). Same machine; not an idle one (load average 6–10 on 16 cores during the runs), so
the figures show the difference, not reference times.

Review 6382386841 (2026-12-16): a stage also remembers the transport's attacks it refuses (2048
ids): 28 960 B a channel (`bench-audio --units-only`, memory line). The release saturation block
on the same run: 12.7 ms mean without the releases, 13.0 ms with them (load average about 5 on 16
cores). The stage timings were not re-measured.

Review 6384937060 (2026-12-17): a hosting adapter's input event list is sized at activation for
the plan's event budget (`PrepareSpec::max_events`) instead of the default's: 8754 events for
the default budget as before (a CLAP list now also keeps room for its queued parameter writes),
and proportionally more per hosted plugin for a larger one, allocated off the audio thread. Not
re-measured.

Review 6385370290 (2026-12-17): a hosted VST3 plugin's parameter points share one pool sized for
the plan's budget and 4096 queued writes, 24 B a point (308 400 B for the default budget) in place
of 64 points of 16 B for each parameter (1 KiB a parameter). A hosted CLAP plugin keeps no output
event list (its 8754-event reservation is gone). Not re-measured.

Review 6385555528 (2026-12-17): parameter writes queued between blocks keep one slot a parameter
(12 B: the latest value and its place in the order) in place of a queue of 512 writes (CLAP) or
4096 (VST3). The CLAP list and the VST3 pool keep room for one queued write a parameter: the VST3
pool is 210 096 B plus 24 B a parameter for the default budget. Not re-measured.

## The synth's arpeggiator (SYN-11, ADR 0020, 2026-12-15)

Same machine and command. Worst case: 32 keys in Chord mode, every one restarted at each 1/32T of
400 BPM, through a synth of one voice (the voices' own cost is above): mean 16.9 µs a 256-frame
block, p99 27.8 µs (0.5% of the deadline), against 12.2 µs and 19.8 µs for one held voice. The
reference workload, whose synths have it off: 256 frames p50 0.723 ms, p99 1.248 ms; 128 frames p50
0.363 ms, p99 0.664 ms; no block over its deadline.

## Not measured yet

- UI frame times, dense-playlist frame rate, waveform mouse-to-audible latency (need a display
  session: GUI-01).
- 64- and 1024-frame buffers, rates above 48 kHz.
- Windows numbers.
