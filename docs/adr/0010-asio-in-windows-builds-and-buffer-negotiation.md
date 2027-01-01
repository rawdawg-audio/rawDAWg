# ADR 0010 — Native ASIO in every Windows build, and buffer sizes that are never dropped silently

Status: accepted, **licence terms to be confirmed by the owner** (see "Owner review") · Date: 2026-11-29 ·
Implements PLAT-02 ("WASAPI and supported ASIO drivers on Windows … explicit sample-rate/buffer/device
controls, sensible default, clear fallback and recovery"). Proposes amendments to ARCHITECTURE.md §6
and §8 and docs/README.md (listed at the end); no requirement is weakened.

## Context

The owner plays rawDAWg on Windows through a Focusrite Scarlett Solo and reported: backend WASAPI,
48 kHz, requested buffer 32 frames, "actual buffer: device default", reported output latency
42.6 ms, 0 xruns. That is not playable.

What the code and CPAL 0.18.2 (the pinned version, read from `~/.cargo/registry`) actually do:

- **WASAPI is shared mode only.** `cpal::host::wasapi` initializes every stream with
  `AUDCLNT_SHAREMODE_SHARED`; there is no exclusive-mode option and no `IAudioClient3`
  low-latency shared stream. In shared mode the callback period is the Windows device period
  (10 ms: 480 frames at 48 kHz) whatever is requested, and CPAL reports exactly that as the
  device's buffer range (`min == max`). The reported latency is the endpoint buffer the callback
  keeps full plus the stream latency: the 42.6 ms of the report.
- **rawDAWg dropped the request.** `OutputStream::open` asked for a fixed size only when it was
  inside the device's range and otherwise said nothing; the Settings line labelled "Actual"
  printed that (absent) request as "device default". The callback size actually delivered was
  tracked but not shown there.
- **ASIO was wired and never built.** `cpal/asio` was an optional Cargo feature that neither
  `cargo xtask package` nor CI nor the release workflow enabled, so no official binary had it.
- **A reported xrun ended the stream.** CPAL 0.18 reports glitches (`ErrorKind::Xrun`: ASIO
  `kAsioOverload`, ALSA and PipeWire xruns, WASAPI capture) and notices (`RealtimeDenied`,
  `DeviceChanged`) through the stream's error callback. rawDAWg treated every call of that
  callback as a lost stream, tore audio down and, with a fixed buffer, reopened with the device
  default.
- **The xrun heuristic misread varying callback sizes.** It compared the gap before a callback
  with *that* callback's own size, so a small callback after a large one counted as an xrun.

## Decision

### 1. ASIO is part of every Windows build

`crates/audio-io/Cargo.toml` depends on `cpal` with the `asio` feature for
`cfg(all(windows, not(rawdawg_no_asio)))`. There is no feature to remember: clippy, the tests, the
verification suites, the MSI and the portable zip on Windows are all the configuration that
ships. WASAPI stays compiled in and stays the system default; Linux builds are unchanged (the
dependency is target-specific; `asio-sys` was already in `Cargo.lock`).

- **Build needs.** LLVM/libclang (bindgen) and the Steinberg ASIO SDK. CI and the release
  workflow fetch the SDK with `packaging/windows/fetch-asio-sdk.sh`, which pins
  `ASIO-SDK_2.3.4_2025-10-15.zip` by SHA-256
  (`d5ebf0c20dd2c5f43771fd0c1418f4b361bf52434ee670097cfa6b3a335e2eca`) and sets `CPAL_ASIO_DIR`.
  Without that variable the `asio-sys` build script downloads whatever Steinberg serves that
  day; the script exists so official builds use the reviewed version.
- **Escape hatch.** `RUSTFLAGS="--cfg rawdawg_no_asio"` builds a WASAPI-only binary for a
  contributor without LLVM. It is not an official build: `cargo xtask package --format msi|portable`
  runs the built binary with `--audio-backends` and refuses to package one that does not list ASIO.
  CI and the release smoke test check the same line.
- **Type-checking from Linux.** `asio-sys` cannot build the SDK on a non-Windows host. With
  `DOCS_RS=1` its build script writes stub bindings (the path docs.rs uses for
  `x86_64-pc-windows-msvc` with the `asio` feature), so the cross clippy in AGENTS.md becomes
  `DOCS_RS=1 cargo clippy … --target x86_64-pc-windows-msvc`. That type-checks; it does not link.

### 2. Licence and trademark

The SDK (2.3.4) is dual-licensed: the proprietary Steinberg ASIO licence (a signed agreement is
required before publishing) **or GPLv3** (`LICENSE.txt` and `README.md` inside the SDK, read on
2026-11-29). rawDAWg's `LICENSE` is AGPL-3.0; GPLv3 §13 and AGPLv3 §13 permit combining the two,
so the Windows binary, which statically links the SDK's host interface, is distributed under the
GPLv3 option with no agreement to sign. The Rust binding crates (`cpal`, `asio-sys`) are
Apache-2.0.

Consequences recorded in the packages' `THIRD-PARTY-LICENSES.txt` (`xtask::package::asio_notice`):
SDK version, the licence option used, where its source is published, and the notice Steinberg's
usage guidelines ask for: *ASIO is a trademark and software of Steinberg Media Technologies GmbH.*
The UI uses the word "ASIO" only as the name of the audio system (a permitted product-related
use); the ASIO logo is not used.

### 3. Three buffer numbers, never one

| Number | Meaning | Where |
|---|---|---|
| requested | what the user chose (`None`: device default) | `BufferReport::requested_frames` |
| negotiated | what the backend says the opened stream runs at (`cpal::StreamTrait::buffer_size`, asked before the stream plays) | `BufferReport::negotiated_frames` |
| observed | frames per callback as delivered: last, smallest, largest | `StreamStatus` |

`plan_buffer` (pure, tested) decides what to ask for: a size inside the device's range as it is;
a size outside it moved to the **nearest size the device offers**, with the reason in
`BufferReport::note`; "device default" stays "device default". If the device then refuses the
size as the stream opens or just after it starts (an ASIO driver's step between sizes, a fixed
period an ALSA bridge rejects), the same choice is opened once more with its own buffer, and
the note says which size the backend was asked for and quotes the driver's reason
(`audio::open_with_fallback`). A chosen device is pinned: the device the first attempt resolved
(by its id, which names its audio system), at the rate it resolved; if it is gone, both errors
are reported and nothing else is opened (review 6137408530). "System default" stays the system
default: the second attempt asks for the system's default output again, which on WASAPI is
Windows' default device at that moment and may be another device than the first attempt's; the
note says it reopened the system default and names the device it has now (owner decision
2026-12-01, after review 6138336766 showed that CPAL's WASAPI default is a logical device:
negotiation and the stream use whatever Windows' default is, and its id names the default at
the moment it is read, so a "System default" stream cannot be pinned without no longer
following Windows' default). The note is shown in the
status line and in Settings, outside the collapsed diagnostics. Preferences are never rewritten
by a fallback.

A stream with a fixed buffer that fails **while running** is reopened once, by rawDAWg itself,
with the device's own buffer (`App::after_stream_failure`). It reopens the configuration that
stream ran with (`audio::automatic_recovery`: its device id, and so its audio system, and its
rate; for a stream applied as "System default", the system default again, at its rate), never
the Settings draft, which only Apply turns into a stream; a chosen device without an id is not
replaced by anything. A failure while running does not show that the driver refused
the size, so the note says the default size was *tried*, and keeps the backend's error; when the
reopening fails too, the status keeps both errors (review 6136780768: the reopening used to read
the draft, which could open another audio system with the first one's buffer request).

Settings offers only the sizes the chosen device offers (`buffer_choices`), names a single-size
device as such (WASAPI shared mode: "Windows runs this device at 480 frames (10.0 ms) in shared
mode … choose the interface's ASIO driver"), and says that an ASIO driver's size is set in the
driver's own control panel.

With no size chosen, rawDAWg asks for 256 frames where the device lets a size be chosen (moved
into its range), and for nothing where the device has one size or the driver owns the setting
(ASIO, JACK). It no longer asks for a size it knows the device will not give.

**Granularity.** CPAL exposes a minimum and a maximum only. An ASIO driver's step (or
power-of-two rule) is checked inside CPAL when the stream is built and comes back as an error
whose text names the step; rawDAWg cannot list those sizes in advance (`asio-sys` cannot be
queried next to CPAL: ASIO allows one driver instance per process, and CPAL's is private). The
refusal path above reports it.

### 4. The audio system is part of the device, and is never switched

A device id is `"<host>:<device>"` (`asio:Focusrite USB ASIO`, `wasapi:{…}`). A stored id is
looked up in its own host only (`device_by_id_string`). If the driver is missing the stream
fails with the name; if the host is not in the build it says so (`BackendUnavailable`). Nothing
falls back to the same hardware under another audio system. Settings shows the audio system as
its own control when a machine has more than one, and lists that system's devices only, so the
Scarlett's ASIO driver and its Windows device are never two look-alike rows of one list.

**Startup never loads an ASIO driver unless ASIO is in use.** CPAL lists ASIO devices by
loading each installed driver in turn: third-party code, in rawDAWg's process, some of it slow
or fragile. The start-up scan (`enumerate_for`) therefore skips ASIO unless the stored output or
input device is an ASIO one. ASIO is still offered as an audio system (`DeviceSnapshot::unscanned`);
choosing it, or pressing Rescan, lists its drivers then. If none is found, nothing changes and
the status line says to install the interface's driver and connect it. This keeps
ARCHITECTURE §6's "no dependency on ASIO for baseline startup" true of a build that contains ASIO.

ASIO runs one driver per process. Consequences handled explicitly: the output device is resolved
before any stream is opened (`OutputStream::prepare`), an input on a different ASIO driver is
refused with the reason before it can take the output's driver away, and a rescan while an ASIO
stream is open keeps the ASIO entries it had instead of losing them (`DeviceSnapshot::refreshed`).

**An input stream wide enough for the chosen inputs (revised after review 6106773922).** CPAL's
ASIO host offers an input config for every width from one channel to all of the driver's inputs,
and the input was negotiated like the output (stereo first). Choosing "Mono: input 7" of an
eight-input driver opened a stereo stream, and the capture clamped channel 7 to the stream's
last channel: it recorded input 2. Now `choose_input_config` opens the narrowest stream that
contains the selected channels, and a device without them is refused with what it has
("input 7 is not available: this input device has 2 channel(s) at 48000 Hz");
`CaptureProducer::new` refuses a channel outside its stream instead of clamping.

### 5. Glitches are counted, not fatal; diagnostics say what they measure

- `classify_error`: `Xrun` is counted in `StreamStatus::xruns` (atomics only); `RealtimeDenied`
  and `DeviceChanged` are noted; every other kind ends the stream as before.
- **xruns** are what the backend reports. **Late callbacks** are rawDAWg's own timing heuristic,
  shown separately: a callback that starts more than 2.5 buffer durations (+2 ms) after the
  previous one, the buffer duration being the largest of the last eight callbacks (the audio the
  device held to bridge the gap).
- **Load** is each callback's time over its own deadline (its frames at the sample rate).
- **Output latency** is the backend's figure (ASIO: the driver's output latency; WASAPI: queued
  frames plus stream latency; ALSA: the PCM delay). A backend that reports none yields
  "not reported", never 0 ms. It is the path from the callback to the converter; it does not
  include the wait for the next callback or the MIDI path (ADR 0011).

## Scope: what this change is built and reviewed against

**Review triage** (owner decision 2026-12-02, after review 6160233863; the PR had run long):

- *Fixed in this PR:* violations of an architectural invariant (the real-time rules, the
  documented must-holds below), of data integrity (the project, undo, recovery), and of
  playback correctness (what an instrument receives differs from what the project and the
  rules here say).
- *Deferred to issues:* maintainability problems unrelated to those, inefficient but bounded
  abstractions, and cosmetic inconsistencies.
- *Hardware validation:* the real Windows/ASIO run (HW-02, `docs/TESTING.md` §6.1) is required,
  and cannot be done before merging (development is on WSL, without Windows hardware): it is
  run by the owner on the first release built with this change, and ASIO is not called
  validated until it passes. Automated tests, however many, do not replace it.

**Must hold** (a counter-example is a defect):

- *ASIO is in every Windows build* that rawDAWg ships (MSI, portable, release); a build
  without it is refused by packaging.
- *The audio system is chosen explicitly.* The ASIO driver and the Windows (WASAPI) device of
  one interface are separate entries; a saved device opens in its own audio system or fails by
  name. rawDAWg never switches audio system by itself.
- *Only Apply changes the running stream.* What Settings shows before Apply is a draft.
  Anything rawDAWg does by itself (a stream that fails and is reopened) uses the applied
  configuration: the device, audio system and rate the stream was opened with, never the draft.
  The input controls (open an input, its device, its channels) are remembered when changed
  and opened by Apply like the rest: they used to reopen the stream at once, with the output's
  unapplied draft, and save that draft as the preference (independent review of 6180048666).
  A reopen rawDAWg does by itself keeps the input the user's last own open asked for
  (`App::applied_input`: startup, Apply, Retry audio, Start audio), not one ticked since.
- *A fallback keeps the user's choice* and says what happened: a refused or failed buffer size
  is retried with the device's default size, described as an attempt, with the backend's own
  error kept in the message. A chosen device (every ASIO driver, a WASAPI or ALSA device chosen
  by name) is retried as itself, in its own audio system, or not at all.
- *"System default" means the system's default output*, whichever device that is when rawDAWg
  opens it (owner decision 2026-12-01), and it follows that default while rawDAWg runs. CPAL's
  WASAPI never moves a running stream: when Windows' default output changes it ends a
  default-device stream (`StreamInvalidated`, recorded as `StreamStatus::invalidated`), and
  rawDAWg reopens the system default with the same buffer request, every time, whatever the
  buffer setting (`App::after_stream_failure`; review 6139792767: it used to wait for Retry
  audio unless a fixed buffer was set). When the system has no default output left (WASAPI
  ends the stream with `DeviceNotAvailable`, `StreamStatus::device_gone`), rawDAWg tries the
  system default again every 2 s until an output appears (`App::poll_default_follow`; CPAL's
  notification ended with the stream, so there is none to wait for); the user's own Apply,
  Retry audio or Start audio ends that wait (review 6140546936). A buffer retry of a "System default" stream opens the
  system default again and says so. It is never pinned to the endpoint it had at one moment,
  and it never leaves the system's own audio system (the default host). A chosen device is
  never replaced by the default.
- *A reopened stream keeps the session* (Apply, a buffer retry, following the default): the
  takes end with the engine and stream that recorded them, before either is dropped, also
  when a stream fails (`App::stream_ended`): the MIDI take with the events that engine still
  had for the recorder, at its last frame (review 6141387610: a note held across a failed
  reopen was saved one tick long), the audio take before the new stream's input exists, so
  the next take records from the new input. What the engine left is read only after its
  streams stopped (`audio::stop_and_read`, `AudioSystem::retire`): the engine echoes a block's
  events before it publishes the block's end, so read while it still renders, the last frame
  could come before an echoed event, or an event could follow the drain (review 6142010769).
  Dropping a CPAL stream waits for a callback in progress (ALSA and WASAPI join their thread,
  ASIO's driver takes the callback lock), which gives one cutoff on every backend (see
  *Recording*, below). The new engine gets the transport mode the
  toolbar shows, the Loop toggle when the user set it, the metronome (kept by the app,
  `App::metronome`, not read back from an engine that may be gone), the record arm and input
  monitoring (`App::engine_controls`). Playback does not resume on its own (review
  6140546936).
- *Requested, negotiated and observed buffer sizes stay apart*, and an unknown value is shown
  as unknown, never as zero or as the request: the toolbar says "starting" before the first
  callback, and a driver that reports 0 Hz while idle (CPAL keeps the 0) is shown at the rate
  "Device default" opens it with (`DeviceInfo::default_output_rate`, the stream's own choice),
  not at "0.0 ms" (independent review of 6180048666).
- *"System default" in Settings is described by the device it opens*: the default output of
  the system's own audio system (`DeviceSnapshot::default_output`). Every host flags a default
  of its own, CPAL lists ASIO before WASAPI and ASIO flags its first driver, so by the flag
  alone the rates, buffer sizes and hint shown for "System default" were the ASIO driver's
  while the stream opened was Windows' (independent review of 6180048666; the test fixture
  now lists devices as Windows does). Only that system's default-flagged device describes it:
  a stream without a device id opens it or nothing, so when it is not listed (unplugged, no
  default audio system known) "System default" shows its rates and buffer sizes as unknown,
  never another device's, and choosing it clears no draft rate or buffer (review 6181404888).
- *ASIO's one-driver rule holds*: devices are resolved before any stream opens, drivers are
  listed only on request, and nothing is listed while an ASIO stream runs, output or input
  (Rescan, and choosing ASIO in Settings for the first time: `App::single_driver_backends_in_use`,
  from the audio system each running stream was opened in). An input on the output's driver is
  opened paused and started once the output runs: CPAL's playing input callback takes the
  driver's stream lock, which CPAL holds while it stops the driver to make the output's
  buffers (`InputStream::open`, `InputStream::start`).

**Accepted** (known limits; a finding that needs one of these is recorded, not fixed here):

- *WASAPI exclusive mode* is not available (CPAL 0.18.2 opens WASAPI in shared mode only).
- *Behaviour of real ASIO drivers* (sizes, latency reports, resets) is unverified until HW-02;
  the figures here come from CPAL's code and the timing model.
- *The ASIO SDK licence* is an owner decision (Owner review, below).

### Recording

Live MIDI recording (IO-03) crosses the engine, the record queue and the UI; reviews 6141387610
to 6143872357 of this PR each found an edge of where a take starts and ends. Its scope (owner
decision 2026-12-01):

**Must hold** (a counter-example is a defect):

- *A take holds what the engine played while it recorded, and only that*: the live events of
  every block the engine recorded, in the engine's order, none of a block it did not. **The
  recorder captures events, not inferred state** (owner decision 2026-12-03, ADR 0012):
  nothing is made up for state from before the take or carried across a loop wrap. Whether
  a block is recorded is decided once, by the state its commands leave (Rec, Play, Stop,
  Pause), for live input staged before those commands too (`Engine::send_echo`; review
  6143872357).
- *The engine opens and closes takes*: it puts `Recorded::Start { frame, clock }` on the record
  queue before the first block it records, and `Recorded::End { clock }` after the last (Rec
  off, Stop, Pause), in order with the events. The UI opens a take at a start and finishes it
  at an end (`App::record_poll`), whatever its own Rec button says by the time it reads them:
  a recording read only after Rec went off is kept (reviews 6143723061, 6144078607). The start
  carries the transport mode the engine recorded in and its plan's revision: the take is of
  that mode, and is read with the tempo map of that revision, not with the toolbar's mode and
  the project's tempo when it is read (reviews 6144251366, 6144336559). The app keeps the map
  of a plan the engine *accepted* (a plan the handoff refused never plays) until the engine
  plays a later plan and every start queued before it has been read: the engine publishes the
  revision it plays after what it recorded with earlier ones (`RecordState::publish_plan`,
  `EngineHandle::plan_in_use`, `PlanTempos::forget_before`; review 6145160539). That is the
  handoff's few plans and the one playing, with no count to outgrow.
- *Project persistence and recording sessions are mutually exclusive* (owner decision
  2026-12-02). A recording session lasts from Play with Rec on (its count-in included), or Rec
  on while playing, until the engine ended the recording and the take is committed
  (`App::recording_session`, which first takes up what the engine already recorded). A command
  that can start or end a recording (a Rec switch; Play, Stop or Pause while Rec is on or a
  recording is starting or open) is not settled when it is queued: the session also lasts until
  the engine reports it applied it (`EngineHandle::applied`, published at the end of the block,
  after what the block recorded is queued) and what it recorded by then is read
  (`RecordState::fence`; review 6145160539: an engine whose callback already took Play records
  its block whatever Rec off is queued meanwhile). Once nothing sent waits and the transport
  neither plays nor counts in, nothing is starting. Enforced
  by the handlers, whatever calls them (`recording_blocks`, `saving_now`), not by disabled
  widgets:

  | Operation | During a recording or its count-in | While saving |
  |---|---|---|
  | Save, Save As, Open, New, Close | refused | refused |
  | Start recording (Rec on while playing, Play with Rec on) | (already recording) | refused |
  | Stop recording (Rec off, Stop) | taken | (not recording) |

  An open that follows a save ("Save and open", "Save and close") meets the same check, so no
  recording can be carried into another project (review 6144336559). A prompt's answer (Save
  and close, Discard and close, Save and open) is checked before it changes anything: a
  recording may have started while the prompt was open, and Discard would otherwise give up
  the session's autosaves and mark the edits saved before the close is refused (review
  6145421552). *Stop and Pause end a count-in* as they end playback: the engine drops the
  count-in, and the toolbar's Stop and Space stop a transport that counts in (review
  6145421552); a count-in stopped starts no recording. Autosave is not part of
  it (it writes recovery copies, not the project). A stream that ends
  hands over what its engine left, read after the stream stopped, that end included
  (`audio::stop_and_read`, `EngineHandle::poll_record_after_stop`; reviews 6141387610,
  6142010769, 6143872357); a take still open then ends at the engine's last clock.
- *The boundary survives full queues*: a Rec switch or transport command (Play, Stop, Pause,
  the mode, a seek) refused by the command queue stays pending and is sent again at every poll,
  in the order given, and the recording session holds while one waits: a pending off is never
  replaced by a later on, and a Play or a seek clicked after a refused Stop follows it, so the
  Stop does not set back a playhead clicked after it (`RecordState::pending`; reviews
  6143872357, 6144078607, 6145569530, 6145736034). Seeks in a row wait as one, the last. The
  list is bounded (64): past that, while the engine takes nothing, a click is refused with a
  message and changes nothing, never dropped: the mode toggle and the playhead change only
  once their command is accepted (review 6145736034). The engine applies what reaches it in
  one block in the same order: a seek moves the playhead when it is taken, like Stop, so a
  Stop after it returns to the start and a count-in after it is timed at the new position;
  only the release of the notes the transport was playing waits for the end of the block's
  commands (`Engine::handle_command`; review 6145920113). *Each mode converts ticks and frames
  with the tempo map its schedule plays*: Song the project's, Pattern the tempo at tick 0
  throughout (as the pattern schedule and a Pattern take do), for the seek, the reported
  playhead, the count-in, the metronome and the offline renderer (`Plan::tempo_for`); a mode
  switch keeps the playhead's tick (review 6146045732). Processors (hosted plugins) are told
  the same: each block, the playhead frame at its start (also when the loop wraps inside it),
  the musical position there on that map (fractional quarter notes) and the tempo there, not
  seconds times a tempo cached for the UI (review 6146212520). The metronome clicks on the
  beats of the transport spans the block played (the first, then each pass of the loop after
  a wrap inside it), at their block offsets, as the recorder places events (review
  6146376622), and on the ruler's beats: each meter's beats from where that meter starts,
  stepped beat by beat across a meter change (`MeterMap::beat_at_or_after`; review
  6146515641). Every beat of a block clicks, whatever its size: a click is rendered as its
  beat is found, with no list to fill (review 6146623830). A block the transport did not play
  (stopped, or counting in, also the one where the count-in ends and turns playback on) plays
  no span, so its beats do not click: the first downbeat sounds once, where playback starts
  (review 6146779041). The count-in preference travels in bars
  (`EngineCommand::PlayWithCountInBars`) and the engine counts them in the meter at the
  playhead when it applies Play, after any seek before it (review 6154311609). The playhead's
  tick is read on the schedule's sample-rounded timeline (`TempoMap::tick_at_frame`: the last
  tick whose frame is at or before it), so a seek to a tick whose frame rounds down reads back
  as that tick, for the count-in's meter, the reported playhead and a mode switch (review
  6154618656). A take saves performed frames on the same timeline (`Take::tick_of`, both ends
  of a duration; the Song take's start bar and an audio take's start too), so a note played
  on a scheduled tick replays on the frame it was played on (review 6154783297). An end refused by the record
  queue waits, is retried every block, is never overtaken by a later event, and is published
  for the reader after the stop (`EngineStatus::pending_record_end`; reviews 6143723061,
  6143872357).
- *Each event is placed where it sounded*: on the project frame the playhead was on at its
  offset in the block, through every loop wrap of the block (`BlockMap`; reviews 6143176671,
  6143530339). *Durations are measured on the transport clock*, which never jumps back
  (`EngineStatus::transport_clock`, `RecordedEvent::clock`; review 6142445604).
- *A Song take moves no event*: it keeps absolute ticks while it records, and its clip starts
  at the bar where recording started or the earlier bar of its earliest event
  (`Take::song_origin`; review 6143530339). *A Pattern take* wraps into the pattern, and a note
  held past the pattern's end is cut there (as on `main`).
- *Recorded expression plays back* (review 6155028980; it was stored and never scheduled, from
  before this PR). Scope: the controllers of a pattern's lanes (CC, pitch bend, channel
  pressure) are compiled into both schedules (`Schedule::controllers`, `ScheduledController`):
  in Pattern mode inside the pattern, looping with it; in Song mode placed, offset and repeated
  with each clip as its notes are, and a clip entering its pattern past the start (a source
  offset) starts with the latest value of each controller recorded before that point, at its
  first frame, before one recorded at the entry itself (review 6155753843). Invariants: each plays on its instrument at the frame of its
  tick, before a note-on of the same frame (event rank); when playback starts, seeks, loops back
  or switches mode, the latest value of each controller (per channel, MIDI channel and CC /
  bend / pressure) before the playhead is sent first, so a bend held there is in place.
  Failure model: no allocation on the audio thread (prepared with the plan); the catch-up does
  bounded work however long the recording: the plan carries an index of each controller's
  events (`Schedule::controller_chase`), and the catch-up does one binary search per
  controller, at most `MAX_CHASED_CONTROLLERS` (256) of them (`Engine::last_chase_reads`;
  review 6155753843); an event the block's stage cannot hold is counted (`dropped_events`).
  Dense recordings stay bounded (reviews 6156087506, 6156607936): of several values of one
  controller at one frame only the last is scheduled when each only replaces the one before
  (`ScheduledController::overwrites`: pitch bend, pressure, continuous CCs; never the
  switches 64–69, whose lift releases held notes even when pressed again at that sample, nor
  data entry and (N)RPN selects or channel-mode messages); a block plays at most
  `MAX_CONTROLLERS_PER_BLOCK` (256) controllers and restores at most once, its own bound of
  `MAX_CHASED_CONTROLLERS`, so a restore never takes the room of the block's own controllers
  and the stage keeps its room for notes; past the budget the rest of the span is skipped in
  one binary search, counted, and the next block restores each controller's latest value.
  Only states are restored (`restorable`: values, switches and the reset of all controllers,
  CC 121), never an action on voices such as all notes off or all sound off, at a seek and at
  a late clip's entry alike (review 6156885115). A restore sends the state the recorded events
  leave, not the events: a reset of all controllers writes the defaults of everything it covers
  (`reset_writes`: what MIDI's RP-015 resets among the controllers rawDAWg keeps: bend centre,
  pressure and mod wheel off, expression full, pedals up; not RP-015's RPN/NRPN null and
  polyphonic pressure, issue #59), whether those were set before it or not (review 6158602133), and a later value
  replaces a default; the reset itself is not sent, so its pedal-up cannot release notes a later
  pedal-down holds (reviews 6157135988, 6157979554). A restore writes each controller once,
  at most `MAX_CHASED_CONTROLLERS` writes a block, found by binary search over the sorted keys
  (review 6159062388). Restored and played controllers each have a quarter of a channel's event
  stage, so a restore never takes the room of the controllers due in the block, and both leave
  half to notes; a restore that does not fit goes on at the next block from where it stopped
  (worked out afresh there), and a played controller refused for room is restored at the next
  block (review 6159616101). A clip that carries on where another playing clip of the same
  pattern stops, in the song and in the source (what Split makes), gets no entry state: the
  song's merged timeline, other clips' controllers on the same instrument included, holds across
  the seam; only a clip that truly starts late does. Two clips setting one controller at one
  frame: the lower track in the playlist wins, and on one track the clip later in the project's
  clip list; Split inserts the right half just after the left (`Command::InsertClip`), and
  undoing a clip's or a track's removal (or rolling back a failed batch) puts each clip back
  where it was, so none of them changes the value heard
  (`SongClips`, built once per schedule: whether each clip plays, continues another, and its
  precedence; reviews 6159616101, 6160233863). A controller whose value due in a block found
  no room is marked and restored at the next block, also when a restore is already under way
  (`chase_pending`, one bit per indexed controller); a controller whose rack has no room left
  stays pending while the other racks' go on, and each restore starts where the last one ran
  out of writes, round the controllers, so one busy rack never holds back another's restore
  (reviews 6160701540, 6161024506). Undoing a channel's deletion brings back its lanes'
  recorded controllers with its notes, as stored: controllers a shortened pattern kept past its
  end are restored (and duplicated) under the saved project's rules, not refused as a new
  recording would be: the undo sets the lane's controller list back exactly as it was
  (`SetLaneControllers`), a lane stored with an id twice included (the loader accepts it; only
  a new recording refuses repeated ids, before it changes anything), and a refused undo or redo
  keeps its entry (reviews 6161024506, 6163174319, 6163316731). All Notes Off (CC 123) and All
  Sound Off (CC 120) act on the MIDI channel they address, in the native instruments as in MIDI
  (All Notes Off on the notes of the input that sent it: notes stay per source, ADR 0012; MIDI
  itself has one sender per cable).
  All Notes Off is a note off for each of those notes everywhere rawDAWg reads it (MIDI 1.0
  Detailed Specification, All Notes Off under the Hold pedal): the sustain pedal holds them
  until it lifts; a mono patch gives the voice back
  to a key still held on another channel, as a note off does, and ends the voices a poly patch
  left it; a take ends the sending device's notes there and does not keep the message (a take
  replays with one source, so a kept CC 123 would also end the notes another device played on
  that channel; review 6163609630); an SMF import ends the channel's notes there and keeps the
  message (a file has one sender per channel; an imported note starting on the CC 123's tick
  is not ended, as playback sends a tick's controllers before its note-ons); a device's CC 123
  also sends note-offs to the rack channels its notes on that MIDI channel went to before
  another was selected, and its notes on the selected channel stay known there for their own
  note-offs; the live route remembers the rack channels a device's sustain pedal went down on
  per MIDI channel and sends a pedal-up to each when the pedal lifts or a CC 121 comes (a
  pedal-up only: a forwarded CC 121 would also reset what that channel plays on the MIDI
  channel), so notes a pedal holds on a channel selected before do not sound on; the take keeps
  a pedal level repeated at one tick once, against the latest CC 64 or CC 121 of that tick (a
  press after a reset is kept; review 6163823108) (review 6163609630 and its independent
  review; the rest of issue #49, the UI inputs, is fixed since: ADR 0011, Scope); a live
  pedal lift (CC 64 up, CC 121) that finds its channel's block full is owed to that channel and
  staged first in the next block, the source's later events waiting behind it (bounded,
  `OWED_PEDAL_LIFTS`; beyond it the source's release is owed; review 6163823108). A
  cancellation never takes a pedal-up away, as it never takes a note-off away (a hosted plugin
  learns of no per-device cancellation; an owed CC 121 of the cancelled device goes as its
  pedal-up), and in rawDAWg's instruments the engine's cancellation of a source also lifts the
  pedal it pressed (a panic of everything: those of the live inputs, not the pedal a playing
  pattern pressed), so a pedal-up lost with it cannot hold the next notes (review 6164028285);
  a take keeps that lift as a pedal-up where that device pressed the pedal, so replay does
  not hold the notes played after it (review 6164276117). The sustain pedal is one per MIDI
  channel in rawDAWg's instruments, whoever presses it (ADR 0012, the owner's decision after
  reviews 6164028285 to 6164523843): a take keeps the pedal as played and replays as it was
  heard, with two devices on one channel, an overdub onto a pattern's pedal or another
  clip's; Stop and Pause lift the pedal a pattern pressed, Play restores it. A live CC 123
  that finds the block full owes the source's release, as a dropped note-off does (reviews
  6161024506, 6163174319, 6163316731, 6163609630). Accepted until issue #54: hosted VST3 plugins, hosted
  CLAP plugins without MIDI input and the exported VST3 receive no MIDI channel controllers,
  CC 123 included (recorded and imported notes still end on their note-offs); a scheduled
  CC 123 the block's controller budget skips is lost, the notes ending on their own note-offs
  (which takes and imports place at the CC 123); a pedal pressed within the same tick as a
  CC 123 (a tick is 0.52 ms at 120 BPM and 3.1 ms at 20 BPM; in an imported file both on one
  grid position is the usual case) does not hold the notes the take or import ends there, since
  a tick's note ends are sent before its controllers (issue #55); a hosted plugin with MIDI input ends every
  note of the channel at a live CC 123, other devices' too, while their take replays them to
  their own note-offs (two devices on one MIDI channel into such a plugin); a pedal-up the
  route owes a deleted rack channel is counted as a dropped event, as a note-off owed there is. For the reconstruction to match playback the native instruments keep MIDI's
  split: all sound off (CC 120) silences the voices of the MIDI channel it addresses and leaves
  the controllers; reset all controllers (CC 121) centres the bend and releases mod wheel,
  pressure and the pedal; only the engine's own Reset does it all. Controls of one
  frame reach the processor in their recorded order (the block's final sort no longer breaks
  their ties by CC number), so an (N)RPN select precedes its data entry. The Song schedule
  counts the notes and controllers its clips would place before placing any, over the clips,
  lanes and passes it places (`playing_clips`: what mute and solo leave; `clip_passes`: the
  repetitions meeting the clip's source window, so a split's halves together cost what the
  clip did; the first and last pass count exactly what the clip keeps of them, the others the
  lane's playable events (a controller at the pattern's end belongs to no pass), and the
  placement walks the passes over those alone, picked once per lane (review 6158602133); a late entry
  counts the values `entry_state` carries in, the function the placement uses), and is
  refused past `MAX_SCHEDULED_EVENTS` (2^21), a recoverable compile error; a lane with nothing
  to place walks no repetitions, and a trimmed clip's entry state is found in the pattern, not
  by walking the passes before it. The sound does not depend on the block size: a synth voice takes
  up a controller at its own 16-sample control boundary, counted from its start, however the
  block is split (`Voice::render_add`).
- *Real-time rules*: none of this allocates, locks or blocks on the audio thread; what does
  not fit is counted, never silently lost.

**Accepted** (known limits; a finding that needs one of these is recorded, not fixed here):

- *Block granularity.* Rec, Stop and Pause take effect at the start of the first block after
  the engine takes the command (one block plus queueing, more while the command queue is full):
  what plays until then is recorded. The take is not trimmed to the moment of the click.
- *Overload.* When the record queue (4 096 slots) or a block's echo list is full, events are
  dropped and counted (`record_overflows`); a take does not reconstruct them (a lost note-off
  leaves its note held to the end of the take). A late event is recorded where it played.
  The take does not yet tell the user how many it lost or played late (issue #51).
- *An engine that stops taking commands without its stream failing* (a hung driver) leaves a
  pending Rec switch, and the take, open until the stream is retired; while it hangs, a Rec
  switch or transport command it has not applied keeps project persistence refused.
- *Tempo and mode are those of the take's start*: a Pattern take maps frames with the tempo at
  tick 0, a Song take with the tempo map when it started; tempo edits and a Pattern/Song switch
  during a take are not followed (issue #52). Outside a take a tempo edit keeps the playhead on
  its tick (issue #148); while one records, the playhead keeps its frame instead, which the take
  is read by.
- *Past 256 controllers in one schedule* (channel × MIDI channel × CC, bend or pressure), the
  rest play but are not restored at a seek or loop (counted in `Schedule::unchased_controllers`
  and logged when the plan is built).
- *Controllers skipped past a block's budget* (more than 256 in one block), *or refused for
  room in a channel's stage*, are restored as state in the next block, a block late; a pedal
  lift among them releases nothing, and a
  restore asked for twice in one block (a short loop wrapping again) waits for the next block.
  When that block is the last before a loop wrap, the restore runs after the wrap and reads
  what lies before the loop start: a controller with no value there is not restored, and the
  skipped value is never applied (issue #63).
  Data entry, (N)RPN selects and channel-mode messages play where recorded and are not restored
  at a seek or loop.
- *A controller with no value before the playhead keeps the value it has* when playback starts
  or loops back there (at a pattern's loop start, a bend left up at its end stays up until the
  next recorded bend); nothing is reset to a default.
- *Only live input is recorded*: mouse and preview auditions, transport notes and what hosted
  plugins generate are not.
- *State from before a take, and state a loop wrap carried, are not in the take* (a pedal held
  through the count-in; a pedal held across the wrap of a looped take, in a replay from the
  start): ADR 0012, accepted limitations.
- *Events of one tick replay in the engine's order* (note ends, controllers, note starts), not
  the order played or stored, in takes and imported files; SMF export writes a tick in another
  order again (issue #55).
- *More rack channels than the live engine's stage holds* (128): the channels past it are
  staged nothing by the live engine (as before this change; issue #60). Stop, a panic and a
  cancellation release the channels the stage holds and are not owed for the others
  (independent review of 6180048666: owed for good, they cut every channel's notes each block).

## Alternatives considered

- **Keep `asio` an optional feature and pass it when packaging.** Rejected: CI would test one
  configuration and ship another, and an official build without ASIO would be one forgotten flag away.
- **WASAPI exclusive mode or `IAudioClient3`.** Not available in CPAL 0.18.2. Writing a WASAPI
  backend of our own would duplicate CPAL for one platform; revisit when CPAL offers it.
- **Depend on `asio-sys` directly to read the granularity.** Rejected: a second `sys::Asio`
  beside CPAL's would break ASIO's one-driver rule.
- **Use the device default when a request is out of range.** Rejected: the nearest supported
  size is closer to what was asked, and a single-size device ends at the same size either way.
- **Count late callbacks with a running estimate of the device's queue.** Rejected: without the
  device's real buffer depth it drifts with the difference between the audio clock and the
  system clock and reports glitches that did not happen.

## Compatibility

- Preferences: unchanged keys. A stored buffer the device does not offer is shown as "not offered
  by device" and negotiated with a note; it is not rewritten.
- `ActualConfig::requested_buffer_frames` became `ActualConfig::buffer` (`BufferReport`);
  `StreamStatus::xruns` now means reported xruns (the heuristic moved to `late_callbacks`);
  `StreamStatus::last_load(sample_rate)` became the stored `last_load`/`max_load`.
- The Cargo feature `asio` of `rawdawg` and `rawdawg-audio-io` is gone (always on for Windows).
- CLI: new `--audio-backends`. `--audio-smoke` prints requested, asked and negotiated buffers,
  the observed callback size, the reported latency or "not reported", and both glitch counts.

## Owner review

AGENTS.md reserves copyleft and distribution-term decisions for the owner. This ADR ties the
Windows binary to a GPLv3-compatible licence: fine under today's AGPL-3.0 `LICENSE`. If the
project licence ever changes to something GPL-incompatible, Windows builds need either
`--cfg rawdawg_no_asio` or Steinberg's signed proprietary agreement.

## Not verified here (hardware and Windows)

- The Windows build with ASIO was type-checked from Linux only. The real compile, link and
  package run in GitHub Actions on `windows-2022`; that run is pending a push.
- No ASIO driver, no Scarlett and no Windows machine were available: enumeration and selection
  of the Focusrite driver, the negotiated buffer, the reported latency and stability at 64 and
  128 frames are gate **HW-02** in `docs/verification/open-gates.md`, with the exact steps.
- An input and an output on one ASIO driver: the order they are built and started in (input
  paused, output, input started) follows from CPAL's source, not from a run on a driver; nor
  was the refusal to list ASIO drivers while an ASIO input is open (no test can hold an open
  ASIO stream here). Both are part of HW-02.

## Proposed amendments (specification files are not edited by this ADR)

- ARCHITECTURE.md §6: "ASIO feature-build separate if SDK/license requires; no dependency on
  ASIO for baseline startup" → ASIO is built into every Windows build next to WASAPI; WASAPI
  remains the default and startup never needs an ASIO driver.
- ARCHITECTURE.md §8: "do not bundle or auto-fetch proprietary SDK without approval; provide a
  documented user-supplied SDK feature build" → the SDK is used under its GPLv3 option, fetched
  by checksum in CI, never committed to the repository.
- docs/README.md: "ASIO requires separately verified SDK/redistribution terms" → verified
  (this ADR); the hardware check remains open.
- TESTING.md §2: "ASIO builds and optional host backends separately when dependencies
  available" → the ASIO build *is* the Windows build; its dependencies are always available in
  CI (the SDK by checksum from Steinberg, libclang from the runner's LLVM, installed with
  Chocolatey only if the runner image lacks it). "Never install random downloaded binaries
  solely for tests" is kept: the SDK is vendor source pinned by hash and needed to build the
  product, not a test-only download.
- TESTING.md §6: "Verify Windows WASAPI (shared, exclusive if supported)" → exclusive mode is
  not supported by the pinned CPAL; recorded as unsupported.
