# rawDAWg — Testing and release acceptance

## Branding acceptance

Verify rawDAWg capitalization and tagline in application identity surfaces (window title/About, first-party plugin names, installer/desktop entry), `rawdawg`/`rawdawg.exe` binary, `rawdawg` DEB package, `.rawdawg` project and `.rawdawgpreset` preset round trips, and project opening through supported platform associations. No obsolete neutral product identifiers in user-visible metadata.

## 1. Verification rules

Use deterministic generated fixtures (sine, impulse, sweep, noise, chord/MIDI, stereo/mono samples, minimal SF2, impulse responses, plugin test binaries, representative saved projects). No copyrighted sample assets without distribution rights. Run pure engine tests without devices; fake clock/device tests are labeled simulated. Hardware, GUI and external host tests require real execution and evidence. A command that only compiles is not behavioral verification. Every requirement ID has an automated test where feasible and/or manual test, plus evidence linked in `docs/verification/requirements.md`. Status values PASS, FAIL, BLOCKED, NOT RUN; include OS, build hash, command, versions, log path, reason and reproducible steps. Do not present planned tests as results.

## 2. Required developer commands

Implement cargo alias `xtask` in `.cargo/config.toml` and document exact platform prerequisites at M0. Commands below are deliverables (not preexisting executables):

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --release --locked
cargo xtask fixtures
cargo xtask verify --suite headless
cargo xtask render --project fixtures/demo.rawdawg --output target/verification/demo.wav
cargo xtask bench-audio
cargo xtask verify --suite plugins
cargo xtask package --format deb       # Ubuntu only
cargo xtask package --format msi       # Windows only
cargo xtask package --format portable  # Windows only
cargo xtask icon --source <png>        # regenerate assets/icons/favicon.ico from a square master of at least 256 px (ADR 0014)
```

`verify` must fail nonzero for failed required tests, report blocked/skipped separately and fail the full release verification if gates remain missing. Add supported CLI `rawdawg --headless-render <project> --output <file>` and `--safe-mode` and `--open <path>`; parse errors explicit, no GUI/audio device for headless. CI on Windows and Ubuntu runs fmt/clippy/tests/build/headless render and native packaging when implemented, features in explicit matrix (do not force all-features if incompatible or SDK gated); ASIO builds and optional host backends separately when dependencies available. Upload CI evidence/test artifacts and unsigned package artifacts only through authorized CI workflow; no automatic public releases. Pin actions; run dependency audit and license report (cargo-deny/audit or equivalent, document exceptions). Use sanitizers/Miri where feasible on unsafe primitives, fuzz file parsers/graph/ABI validation with bounded fixtures. Never install random downloaded binaries solely for tests.

## 3. Numerical and real-time tests

Use independently computed expected results, not the algorithm under test as oracle. Default deterministic fixture at 48 kHz; exercise all six rates with blocks 32/64/127/128/256/511/1024/2048 and irregular final blocks. Compare block partition invariance for native deterministic paths (max absolute 1e-5 or justified algorithm-specific tolerance), repeat same render identical where supported; cross-platform normalized RMS error ≤1e-4 for simple fixtures, document larger thresholds for FFT/chaotic nonlinear paths; never promise external plugin determinism. Establish numerical thresholds before interpreting failures; changes require evidence and rationale.

| ID | Acceptance check |
|---|---|
| T-RT | Instrument test allocator with thread-local RT flag; zero alloc/realloc/free in owned warmed render/capture path including note on/off, modulation, buffer sizes, prepared plan/table swaps, queue overflow and retirement. Stress GUI/MIDI traffic and graph edits. Audit locks/I/O/panic and unsafe. Third-party path separate. |
| T-TIME | 120 BPM beat=24,000 frames at 48k, bar=96,000; tempo changes, triplets, meter changes, 1-hour scheduling, boundary events/loops/seek, variable blocks; scheduled offsets exact to defined rounding (≤1 frame vs rational oracle); no drift or duplicate/drop at boundaries. Note overlap/sustain/source tests. |
| T-OSC | A4 frequency 440 ±0.5 Hz on 2 s steady render, oscillator amplitude/phase continuity, pitch bend, DC handling, bandlimited saw/square/table high-pitch alias test (nonharmonic spectral energy at least 35 dB below fundamental for controlled fixture), interpolation/table wrap and swap, FFT/IFFT error and mip changes. Measure appropriate fixtures at every rate. |
| T-VOICE | Polyphony, voice stealing, unison, legato, sustain, repeated pitch, source isolation, note release, 64 voice admission, finite output, deterministic note/noise seeds. After all notes off and finite release no sustained accidental sound. |
| T-SCULPT | Each brush changes intended samples, seam wraps, undo restores exact stored state; held note changes audio without reattack (nontrivial spectral/RMS delta), no nonfinite samples. Spectrum edit a selected harmonic by +6 dB verifies magnitude change ±0.5 dB below Nyquist; motion frames endpoints and interpolation. |
| T-MUTATE | Same seed/patch/locks/amount yields same patch; chaos 0 identical; locked fields/graph survive, invalid graph rejected, 1000 bounded seeds no NaN or runaway, ≥90% of default-chaos valid mutations on representative patches differ perceptibly in features; no accidental silent candidates under default filter. Undo exact. Nine real descendants and breed locks. |
| T-MORPH | At each XY corner equals corner render after reset, weights sum 1, midpoints smooth, incompatible topology crossfade and latency alignment, CPU admission error, record/replay gesture, freeze/reload equivalent. |
| T-GRAPH | Reject type mismatch/instant cycles, permit explicit delayed feedback only, deterministic topology, summed impulse with latency compensation aligned within 1 frame, correct pre/post/sidechain, bypass alignment, sample-vs-global modulation, invalid expression rejection and bounded stack/instruction counts. |
| T-FX | Each family/mode exercised with impulse/sweep/step/chord. EQ target gain ±0.5 dB in steady test, delay taps within 1 frame, feedback decays at stable setting, reverb RT60 ±20% on calibrated mode, distinct reverb responses, convolution equals direct convolution within tolerance for small IR, compressor steady gain ±1 dB vs transfer curve and sidechain action, limiter ceiling +0.3 dB tolerance vs independent ≥8x reconstruction for test set (true peak mode), gate hold/threshold, distortion harmonic response, modulation FX rate, pitch shift within ±10 cents on steady tone and preserved duration, formant shift measured on synthetic vowel, spectral unity reconstruction/bypass compensated, stereo mono/width behavior. Test each preset and random rack for finite output. |
| T-SAMPLER | One-shot/loop bounds and interpolation, pitch/octave duration, envelope, sample rate conversion, SF2 key/velocity zones, bank/program, loop, unsupported feature warning, malformed RIFF rejection. |
| T-IO | Fake devices negotiate formats/channels/rates, no-device/offline, disconnect, queue saturation, xrun status; loopback capture correct duration/alignment with known simulated latency; test FIFO drift and lost frames. Real device separately. |
| T-DATA | Round-trip saved project and presets, UUIDs/automation/plugin opaque bytes, render equivalence after move to different directory/OS, missing asset relink, malformed/unsupported schemas, migrations, traversal/zip bombs, atomic save fault injection, autosave recovery, recording journal/disk full and save-as without modifying source. |
| T-MIDI | SMF 0/1 import, format 1 export round-trip note timing/tempo/meter/CC/program; PPQ conversion and overlapping notes; SMPTE division either explicitly supported or rejected with actionable error; physical MIDI mock timestamp, computer key repeat/focus loss and note identity. |
| T-NOTE | (CORE-09, ADR 0019.) Random performances (overflow past the ledger, repeated pitches across sources, pedals, CC 120/121/123, cancellations, panics, plan swaps, any block partition) against an instrument model that refuses stuck, stray and repeated notes; the scheduler's releases through edits, rack moves and a full pool; the same through our exported synth hosted as CLAP (CLAP notes, MIDI only) and VST3; a panic silences a hosted plugin at its frame and later notes play, two panics in a block each at their own frame; a replaced or rebuilt instrument gets no release of a note it never started; a pedal and a CC 123 at one frame in either order, as in the native synth; every hold pedal lifted at a cancellation, and its lift owed when the stage is full; a Panic reaching a full rack in its own block; CC 120 from another sender retiring every key of its channel; a hosted instrument given no notes reset at a panic and given no note event; a panic of the whole graph standing through a rack's own panic later in its block, in either order; CC 120 owed on a full stage or hold and kept through its sender's cancellation; a recorded CC 120 past the controllers' quarter, a full stage and the block's budget; a CC 120 refused at a full plan fence; the scheduler's places freed by CC 120 on one MIDI channel; a key-up known only by its pitch released by the matched key's id through CLAP and VST3, and an attack known only by its pitch given an id of its own; a controller reset kept through a fenced CC 120; a CC 120 freeing places for a later attack in its own block; a panic ending the ids of hosted notes known only by their pitch, with and without note-offs before it; the fenced CC 120's sender's own controller reset kept; CC 120 on 65 racks in one block freeing every rack's places; a full hold owing CC 120 without cancelling its sender, keeping the keys held for after it; a key timed after a fenced CC 120 playing; a recorded CC 123 freeing the transport's places, and never lost for room or budget; an owed recorded release dropped with a replaced instrument; a release staged after a loop wrap freeing places in its block; `bench-audio`'s release saturation block (64 release frames on 64 racks, a full pool); a panic of the transport's notes, at once and owed, freeing their places; a rack past its ledger leaving the pool to other racks; a refused attack's put-off release leaving the stage's place to a later attack; a hosted CLAP plugin's direct reset ending the ids known by pitch; a hosted instrument's release behind automation under a larger event budget; a hosted CLAP plugin's output sink under the allocation guard; a dense VST3 parameter curve's last point; 5 000 queued parameter writes reaching a hosted plugin at their latest value; a queued write going on with the running plugin into a compatible plan; a native CLAP or VST3 note-on of velocity 0 as an attack and a MIDI one as a release, a CLAP velocity-0 attack following the velocity curve, a VST3 one silent until its volume expression (in mono handoffs too), a silent VST3 attack leaving room for the host's last parameter point, a Pluck note of velocity 0 following the velocity curve, a legato note's volume applying from its first sample, a silent VST3 note-on without an id leaving a held note at its pitch alone, VST3 notes without an id matched in the order they play, not as listed, and a batch of such attacks ending no note; a full block with a panic without allocation; the delivery bound; a choke sent live through the stage ending a hosted CLAP and VST3 note, and a sampler note under the pedal; a release and a choke addressed at the rack as at the instrument (a wrong key under the right id, a wildcard over two presses); a late choke reaching only an instrument that keeps note ids, never another sender's note on its key in a MIDI-only plugin; a late choke by id on any key cutting a hosted CLAP note's release; a wildcard choke passed whole to the native synth, reaching a latched or releasing note; a take ending its notes where the rack does (a wrong-key choke, a wildcard choke, a repeated MIDI key). |
| T-ARP | (SYN-11, ADR 0020.) Mode orders over octaves; grid placement against a rational tick→frame oracle across tempo changes and sample rates; first step at the key press; latch, pedal and cancellations; random performances in which every note of its own ends once, the same for any block partition; a host position that is a little off in every block; the arpeggio sample for sample as its notes played by hand, in the synth, in playback round a loop, in a song across tempo changes and in export; Off as without it; patch and preset round trip; presets loaded while keys are held, and those keys' releases after the load; a choke after the gate cutting the step's release in every voice mode; a MIDI note-off and a CLAP note with an id on one key, each ending its own; a key-up queued before a preset load through the engine's handle; a choke after the key-up through the rack, latched and direct; a CLAP choke of a mono note in its release; All Sound Off ending every sender's keys on its channel; a stop after 63 transport updates in a CLAP block; an attack and a pedal lift queued before a preset load; a Rate change while stopped written between blocks and sent in a block, after a tempo change; a VST3 key-up in a block that a state operation locked out, then a state load, and a key held through a load; a skipped VST3 note-on before Off at the next block's start; an effect's state loaded while active keeping its latency and bypass delay; a recorded choke, while held and after the key-up, replayed through the arpeggiator to where it stopped live; a choke's place in song clips with their offset and repeats; a choke past its pattern after an edit; a choke within the block its note starts and ends in; a Song take committed and rendered to its choke; a choke past its pattern in every Song pass; a recorded choke after All Notes Off under the pedal, in one block and across blocks; a full pool refusing a note whose choke it could not keep; a choke kept through All Sound Off, All Notes Off and a cancellation, and reaching a hosted CLAP plugin's latched arpeggio; a Song render unchanged by a split between a key-up and its choke, and across a held note, beside a clip of another or the same track stopping at the split, and against an earlier clip stopping there; a native All Sound Off freeing the places of the notes it silenced for another rack, where hosted instruments keep their chokes; automation and edits while playing; the exported CLAP and VST3 synth against the native one; Panic in all of them; morph rack corners in time at any weight; the worst block without allocation. |
| T-EXPORT | WAV/FLAC decode back exact sample count, correct depth/rate, dither only requested/appropriate for PCM, range/tail cancel, stems naming and timing, no implicit normalization; compare against engine playback fixture. MIDI output valid parser and round trip. |
| T-PLUGIN | CLAP/VST3 validators, ABI lifecycle, variable blocks and event offsets, state/preset round trip, editor resize/close, latency/sidechain, independent host/plugin checks, scanner crash/timeout quarantine and safe mode. |

## 4. Performance budget and reference workload

Reference target selected for acceptance: 64-bit desktop/laptop with ≥4 modern physical CPU cores, 16 GB RAM, GPU supporting chosen wgpu backend; record exact CPU, OS, backend, driver and power settings rather than claim all such systems pass. Performance numbers are targets to measure, not existing benchmarks. Warm caches and use release build. At 48 kHz/256 frames deadline = 5.333 ms. Measure ≥5 min for default fixture: 8 tracks, four native synths playing 8 voices each (default wavetable/subtractive), four sample/audio tracks, EQ/comp on each, two send reverbs, master limiter; total 32 concurrent synth notes and normal automation. Target p99 owned callback ≤50% deadline (2.67 ms), max ≤90% during steady workload, zero observed underruns on reference hardware under normal conditions. Device/OS interference separately noted. 128-frame target additionally measure p99 and xruns; higher rates and 64/1024 buffers tested, not same full workload guarantee. Engine should fail admission or flag overload, not stall indefinitely. Stress test 30 min mixed edits, record/play/seek, graph swaps, sample import and UI interaction; track RSS growth after warmup (<10% or justified cache bound), no panic/hang/stuck notes. UI target p95 frame ≤16.7 ms at normal view, ≥30 FPS dense playlist (100 tracks/10k clips/notes using visible culling); waveform mouse-to-audible p95 ≤50 ms default patch at 256 buffer (instrumented queue/render plus hardware latency reported separately). Note-on latency measured, display hardware contribution; do not claim sub-ms hardware latency. Benchmark spectral/granular/4-corner morph separately with bounded cost. Use offline elapsed time/real-time factor and callback distributions; no fake CPU values.

## 5. End-to-end workflows (automated semantic flows + actual GUI)

| ID | Steps and expected result |
|---|---|
| E2E-01 | Clean launch, dark default, default synth; typing keyboard and physical MIDI note/chord, audible play; sculpt while held, randomize, lock pitch, evolve 2 generations, breed, morph and record gesture; latch an arpeggiated chord, sculpt the waveform while it plays, Panic stops it. Undo/redo and compare audible changes. |
| E2E-02 | Create drum steps and melodic pattern, piano roll note/chord/velocity edits, record MIDI with count-in/overdub, arrange repeats/make unique/trim, tempo change, loop/seek; export and inspect timing/audio. |
| E2E-03 | Record mono instrument or line input, stereo loopback, monitor off/on, stop creates clip; edit trims/fades, layer with MIDI, verify alignment using loopback and offset calibration; disconnect/restore. |
| E2E-04 | Import WAV, FLAC, MP3, SF2 and type 0/1 MIDI; route instruments and playback; sample preview, missing assets warning; export WAV/FLAC/MIDI and stems. |
| E2E-05 | Build insert chain, EQ drag, sidechain compressor, hall and convolution, latency-bearing effect, parallel paths, automate parameters/MIDI learn, randomize rack, morph, bypass, undo; no clipping or misrouting. |
| E2E-06 | Save/reopen full project; autosave/forced termination recovery, move project to other OS, missing plugin/asset preservation, relink; compare native audio renders. |
| E2E-07 | Scan/host independent CLAP and VST3 instruments/effects; automate, open editor, save/reopen, latency and missing-plugin handling. Crash scanner fixture quarantined, safe mode skips. Export own synth and effect into independent hosts, play and sculpt, save/reopen, validator all exports. |
| E2E-08 | Install from Windows MSI/portable and Ubuntu deb in clean environment; launch offline, open association, device/midi selection, DPI and window resize, no white owned UI, uninstall preserves user projects. No forbidden distribution formats. |

## 6. Hardware/platform release matrix

For each platform store device names, OS exact version, CPU, sample rate requested/actual, buffer requested/actual, observed xruns, test duration, driver/API and logs. Use a real audio interface (Focusrite Scarlett Solo or comparable; owner hardware not assumed available to agent), physical MIDI keyboard if available, headphones/safe monitoring and loopback for measured latency. Test 44.1/48/96/192 kHz on hardware where supported; other supported rates headless and device only where offered. Verify Windows WASAPI (shared, exclusive if supported), ASIO-capable build with actual ASIO device/SDK terms; Ubuntu ALSA and PipeWire, JACK compatibility with actual server/backend. Record unsupported configurations explicitly. On Ubuntu test X11 and Wayland/XWayland as supported by plugin editor; on Windows DX12/Vulkan as supported. At least one independent host per plugin format per OS and independent instrument/effect per format/OS; validators all exported types. Third-party GUI/host limitations documented. Screenshots of native UI at scales in UI_UX.md, manual workflow results and audio artifacts. If environment is headless, no Windows, lacks device/hosts, mark those gates BLOCKED/NOT RUN and provide exact manual commands/steps for owner; do not claim release pass.

### 6.1 Low-latency audio on Windows (gate HW-02)

Automated tests cover the negotiation logic, the fallback messages, the diagnostics text, the
callback meter, error classification and the MIDI route with synthetic devices and timings. They
cannot open an ASIO driver, and CI runners have no audio hardware. The following is therefore a
manual gate, run on the owner's machine (Focusrite Scarlett Solo, Focusrite ASIO driver, Korg
microKEY2) with a Windows package produced by CI. Record each result in
`docs/verification/hardware.md` with the driver version and the Windows build.

1. `rawdawg.exe --audio-backends` prints `WASAPI` and `ASIO`.
2. `rawdawg.exe --list-audio-devices` lists `asio:Focusrite USB ASIO` (its exact name may
   differ) with its sample rates, buffer range and sample format, next to the WASAPI devices.
3. Settings › Audio: **Audio system** offers WASAPI and ASIO (on a first start on WASAPI no
   ASIO driver has been loaded yet; choosing ASIO lists them, which may take a moment). Under
   ASIO the device list holds ASIO drivers only. Choose the Focusrite driver, Apply. The
   summary line names ASIO. With the interface unplugged, choosing ASIO says "No ASIO driver
   found" and changes nothing.
4. Audio diagnostics: note *Buffer requested*, *Buffer negotiated*, *Callback size* and *Output
   latency* for the driver's control panel set to 64 and to 128 frames at 48 kHz. Target (not a
   pass/fail constant; it depends on the driver's safety buffers): reported output latency under
   5–10 ms.
5. Choose a buffer in Settings that the driver refuses (or differs from its control panel):
   the line under Apply names the refused size and quotes the driver's reason; audio runs.
6. Play for ten minutes with the microKEY2 at 64 and at 128 frames: *Xruns* and *late
   callbacks* stay at 0 (or note the counts), *Load* peak, "late MIDI" in the status bar.
7. Close and reopen rawDAWg: it opens the ASIO driver again. Unplug the interface and start:
   "Audio unavailable" names the missing ASIO device; it does not start on WASAPI.
8. Tick *Open an input device* and choose the same ASIO driver: nothing reopens until Apply.
   Apply: audio starts with the input open and does not hang (the input starts capturing
   after the output runs), and a take records. Then choose another ASIO driver for the input
   and Apply: the input reports "one driver at a time", the output runs.
9. Press Rescan while ASIO runs: the ASIO drivers stay in the list. With the output on
   WASAPI and an ASIO input saved but switched off, restart rawDAWg (ASIO is not listed at
   start), tick the input and Apply (it opens by its saved name), then choose Audio system
   ASIO: the status line says its drivers cannot be listed while an ASIO device is open, and
   nothing changes.
10. Back on WASAPI with **System default**: the sample rates, the buffer list (one size) and
    the hint (shared mode) are the Windows device's, not the ASIO driver's; audio runs.
11. `rawdawg.exe --audio-smoke --device "asio:Focusrite USB ASIO"`: exit code 0; copy its two
    lines (buffers, callback size, latency, glitch counts).

Not available in the pinned CPAL (0.18.2) and therefore not testable: WASAPI exclusive mode and
`IAudioClient3` low-latency shared streams. Record them as unsupported, not as failed.

## 7. Release gate

All specification IDs mapped to evidence, all automated tests pass on both targets, required hardware and independent-host manual gates pass, actual packages install/uninstall, native project portability verified, dependency/SDK licensing and assets audited, no critical unresolved bugs or fake features, docs and help match implementation. The rawDAWg brand is fixed; name clearance, legal publisher identity, license, ASIO distribution terms, signing and publication require owner review; unsigned local builds permitted, not represented as public-ready. `PROGRESS.md` must list every remaining gate explicitly. Release candidate can be generated with open manual gates only if labeled unverified; full v1 completion cannot be claimed.
