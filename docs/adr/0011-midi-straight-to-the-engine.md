# ADR 0011 — MIDI notes go from the device thread straight to the engine

Status: accepted · Date: 2026-11-29 · Implements IO-01 and ARCHITECTURE.md §3 ("MIDI callback →
bounded timestamped input queue → RT render callback"); no specification text changes

## Context

An audit of the path from a key press to the converter, done with ADR 0010, found that the
audio buffer was not the largest delay. A MIDI message was queued by the device's thread, picked
up by the UI thread **once per UI frame** (16.7 ms at 60 Hz, up to 33 ms when the window is
idle, longer during a slow frame or a blocking file dialog), and only then sent to the engine.
The jitter buffer (`rawdawg_audio_engine::timing`) correctly kept notes evenly spaced, which
means it held *every* note by the worst delivery it had seen: a UI frame, plus two audio blocks,
plus a 2 ms margin. At a 64-frame ASIO buffer that is roughly 22–38 ms of MIDI latency in front
of a 1.3 ms buffer. The architecture diagram already drew the MIDI callback feeding the render
callback directly; the implementation went through the UI.

The rest of the audit (no change needed):

| Stage | Finding |
|---|---|
| Device → rawDAWg | midir callback thread per device; USB MIDI delivery is about 1 ms. Unchanged. |
| Callback scheduling | The engine renders in the CPAL callback itself, one block per callback, no intermediate ring between engine and device. Callbacks larger than 8192 frames are split, never buffered. |
| Internal blocks | The engine processes the callback's block as a whole; live events land sample-accurately inside it. No fixed internal block adds delay. |
| Plugin-induced latency | Compensated per path (`plan.rs`); the sum on the master path is `Plan::output_latency`. Native instruments report 0. A hosted plugin's reported latency is honoured, and is real latency for live playing. |
| Master bus | The protection limiter has a 1 ms lookahead (48 frames at 48 kHz) and is on by default. It is the price of never clipping the output and can be switched off (master protection). |
| Typing keyboard, on-screen piano | Arrive as window events on the UI thread; their latency is the UI frame by nature. Unchanged. |

## Decision

- **The device thread delivers.** `MidiInputManager` parses on each device's own thread and
  offers every event to a `LiveTap` before queueing it for the UI. The app's tap
  (`crates/app/src/live_route.rs`) maps the device timestamp onto the process clock, places the
  event on the audio stream with the per-device jitter buffer and pushes it into the engine's
  **live input queue** (a bounded lock-free SPSC queue the engine drains at the start of each
  block, before the UI's commands). The UI receives the same event marked `routed`: it lights the
  key and does nothing else.
- **What stays with the UI.** Controllers mapped to a parameter (and every controller while MIDI
  learn waits) are left unrouted and handled as before. The route tells them by the rule the
  UI maps them with (`UiControls::takes`: the CC number, the device by name or any, the MIDI
  channel or any; the device's tap carries its port name). All other controllers, including
  the sustain pedal, travel with the notes so their order is kept. (Review 6137408530: the
  route used to match the CC number alone, so a CC 64 mapped on another channel or device
  sent this device's pedal the slow way, behind its note-offs.) The UI's queue may be full when it
  does not draw for a while; a controller left to it would then be lost, so the route sends it
  instead (a mapped one is dropped: it plays nothing). Events rawDAWg makes itself (the
  releases after a disconnect) carry no time and go through the UI path.
- **One block, not two.** An event queued now is drained at the start of the next block, so
  `timing::earliest_frame` is the next block's start (it was the one after). The stamp can be
  one block old if a new block began in the microseconds between reading it and queueing; such
  an event plays at once and is counted in `late_events`. A whole block of extra latency on
  every note was a high price for excluding that.
- **A consistent stamp, or none.** The engine publishes the block's start frame, its clock time
  and its length under an odd/even sequence number. `EngineStatus::block_stamp` returns a stamp
  only when the number was even before and unchanged after the read, and `None` otherwise (and
  before the first block): a reader never pairs one block's frame with another's time. The audio
  thread never waits for readers. Without a stamp an event is placed "as soon as possible".
- **One ordered stream per source (revised after review 6106773922).** While the route has an
  engine and a channel, a device's events go through the live queue and nowhere else; the
  first version handed an event to the UI path when the queue was full, and a release that
  found room a moment later could overtake its note, which then sounded for good.
  - The queue keeps `LIVE_CANCEL_RESERVE` (32) slots that only cancellations may use. An event
    that finds only the reserve is dropped and counted (`live_input_overflows`), and the route
    cancels that source once per overflow (further drops of it add no cancellation, so a noisy
    device cannot use up the reserve): everything it sent before is released, and it resumes
    with its next event that fits.
  - A cancellation is an exact position in its source's stream (revised after reviews
    6107470861 and 6107949953). It is queued after everything the source sent. When not even
    the reserve has room, the route keeps it as owed and drops the source's events until it
    is queued (counted), so it covers everything before and nothing after. The UI thread
    queues owed cancellations every frame, so a stopped device needs to send nothing more.
    `EngineHandle` does the same for the command queue: a live event or `Panic` that does not
    fit makes a `Panic` of its source owed (`flush_panics`, each UI frame), with the source's
    live commands dropped until it is queued. An intermediate design used per-source atomic
    flags the engine cleared when the queue was empty; it had no position in the stream and
    could miss an earlier note or erase a later one.
  - **Ending a device releases each of its notes (review 6136780768).** The cancellation is an
    all-notes-off for one device, which only rawDAWg's instruments understand. A device that is
    disabled or unplugged therefore first gets a note-off queued for each note it holds
    (`MidiInputManager` tracks them, with the MIDI channel each was played on;
    `LiveRoute::end_source`), placed at the next block's start, then its cancellation: a hosted
    plugin ends the notes as it did before this route existed. A cancellation never removes a
    note-off (`survives_cancel`: not from the stage, the hold or the recorder echo), or it would
    erase those releases and a note-off held for a later block whose note already started. The
    CLAP adapter no longer turns a per-device all-notes-off into CC 123 or a wildcard note-off
    on channel 0, which cut the other devices' notes on that channel and left the ended
    device's notes on other channels sounding. A plugin is told no source, and every device
    numbers its notes from 1, so the adapters give a plugin note ids that carry the source
    (`host_note_id`: the source in the top 7 of 31 bits), the same for a note's note-on,
    expressions, pressure and release: two keyboards on one key and MIDI channel are two
    notes in a plugin that takes note ids, and ending one leaves the other (review 6138336766). Without an engine on the route the releases go
    through the UI's commands with a panic of the source.
  - Ending a device closes its midir connection first (`close` returns only
    once no callback can run: ALSA joins the thread, WinMM holds the callback's lock through
    `midiInStop`/`midiInReset`), then queues the cancellation on the same queue, after every
    event it sent. Without an engine on the route the app sends `Panic` for the source instead.
    Disabling and unplugging are the same transition: an unplugged device is stopped by
    `rescan` and ends at the next `poll` with its all-notes-off whether or not keys are down (a
    note held by the sustain pedal has none); it is connected again when it comes back.
  - A cancellation, a `Panic` and a device's all-notes-off also drop the source's events
    already staged in the current block. Before, a note drained into the block at frame 100
    started after the release that sorts to frame 0. A parameter write staged in that block
    stays (`survives_cancel`): a knob moved in the block of a panic was dropped uncounted, and
    the processor kept the old value under the new one shown (independent review of
    6180048666).
  - **A panic of every source is ordered against both queues (review 6108327766).** Escape
    and the other global panics travel on the command queue, live input on its own queue,
    and the engine drains a bounded batch of each, so a queue marker cannot place the panic
    in the other queue. `EngineHandle::send` numbers each global panic
    (`EngineCommand::GlobalPanic { epoch }`, the counter in `EngineStatus::panic_epoch`) before
    queueing it, and the live sender stamps every input with the number current when it is
    queued (read by the one thread holding the sender, so the numbers on the queue never go
    down). The engine drops live input numbered below the last panic it applied (sent before
    it; it would have ended anyway) and stops draining the live queue at input numbered above
    it until the command queue delivers that panic. A note behind a full batch can no longer
    survive Escape, and a note pressed just after Escape is no longer erased by it. A global
    panic that did not fit in the command queue is owed like the others; live input sent after
    it waits until it is queued (the UI flushes owed panics every frame).
  - **A panic is queued once, and its number applies once (review 6121081952).** `send` used
    to keep a panic that did not fit *and* return it, numbered, for the caller to retry; the
    retried copy applied the same number again and erased the note sent after the first. A
    panic that does not fit is now kept and never returned (`send` returns `Ok`); the number is
    a `PanicEpoch` that only the handle can make, so a caller cannot queue a number unrelated
    to the one live input was sent under; and the engine ignores a global panic whose number
    it already applied.
  - **A release is never dropped for lack of room in its block (review 6108327766).** The
    block's event stage is bounded per channel (`max_scheduled_events_per_block`, at least
    16). A cancellation whose release does not fit, or a live note-off or all-notes-off that
    does not fit, makes the release of its source owed: it is staged first in the next block,
    whose stage is empty then, and the source's events in between wait in the hold behind it,
    so none of them is cut by it. The cost is up to one block of delay for that source's
    release under that load, and a dropped note-off ends all of its source's notes. Up to
    `OWED_RELEASES` (64) sources are owed at once, each under its own source. While the list is
    full the engine takes no more input in that block (the queues keep it for the next): one
    input owes at most one release, so the list cannot overflow, and a source-specific
    cancellation is never widened. The first version turned the ninth owed release into a
    release of every source, which cut an unrelated held note (review 6121081952).
  - **MIDI pressure never holds up the transport (review 6121823619).** Live input stops
    `COMMAND_OWED_RESERVE` (16) entries short of a full list of owed releases; only the UI's
    commands use the rest, so Stop, Play or a panic is taken within a block however many
    cancellations arrive (before, the live queue refilled the list each block ahead of the
    commands, and Stop waited as long as the traffic lasted). A sequenced note's release
    that does not fit in its block (Stop, a seek, the loop's end or its own end) is no longer
    dropped with the note's entry: the note is kept and its release staged first in the next
    block, before the owed MIDI releases, so a stage filled by those cannot keep a transport
    note sounding.
  - **The recorder gets what played (review 6108327766).** Live events used to be echoed to
    the recorder when they were staged, so a cancellation later in the drain could drop a
    note that was already recorded (a take held a note that never sounded), and the
    cancellation's release was never echoed (a cancelled note ran to the end of the take). The
    engine now keeps the block's echo beside the stage, drops from it whatever a
    cancellation, panic or all-notes-off drops from the stage, adds the releases they stage,
    and sends it once the block's input is settled.
  - A source's stream frames only move forward (`SourceTiming`): an event never lands on or
    before its predecessor's frame. Events of one frame sort releases first, so a note-on and
    its note-off with one timestamp (two messages of one USB packet) would have left the note
    stuck; the second moves one frame (21 µs at 48 kHz) later. That timing belongs to one
    engine's stream clock: the route counts engines, and a device's timing starts over when
    audio restarts (a new engine starts at frame 0).
  - **The engine keeps that order too.** Within a block each source's live events take
    strictly increasing offsets (`ordered_offset`, up to 32 sources tracked apart, the rest as
    one): two late events no longer share frame 0, and an event placed on time after a late one
    of its source comes after it. One past the block's end is held for the next block. Every
    live event gets an arrival number when it enters the engine; the hold is kept in that
    order, and an event that spills over again goes back to its place, before its source's
    later events (review 6107949953). Held events drain in that order (a preallocated list).
    A full hold no longer plays an event at once (its release could pass the note the hold
    still has): the event is dropped, counted, and its source cancelled at that point. One source gets at most one event per
    frame, which no MIDI device approaches (64 events in 1.3 ms at a 64-frame block).
- **Bounded work per block.** The engine takes at most what each queue held when the block
  began, and never more than `MAX_INPUTS_PER_BLOCK` (1024), from the live queue and from the
  UI's command queue: a producer refilling the slots it frees cannot keep the callback busy.
  What is left waits a block (and counts as late if its frame passed). Staged events are sorted
  with `sort_events_with`, a stable merge sort through scratch space prepared with the stage:
  no allocation, and events equal in schedule order keep their arrival order (of two writes of
  one parameter at one frame the later wins). The first fix sorted unstably over value bits,
  which reversed such writes (review 6107470861).
- **Failure is visible.** Dropped live events are counted (`live_input_overflows`). With no
  engine on the route (audio off or restarting) or no channel selected, nothing can play a
  device's event: the tap says it dealt with it (`LiveRoute::deliver` returns `true`), and the
  UI shows the key and plays nothing. The first version left such an event to the UI ("where
  nothing would play it either"), but the UI played it a frame later: a key pressed while
  audio restarts was played once the new engine was connected, after the key's release had
  gone to that engine directly, and the note-on behind its note-off sounded for good
  (independent review of 6180048666). Whether the UI plays an event is decided once, on the
  device's thread, with the route as it is then. A controller the UI keeps (a mapping, MIDI
  learn) and the events rawDAWg makes itself are the UI's, as before.

Resulting steady MIDI latency: **one audio block + 2 ms margin + the device's delivery jitter**
(about 4–5 ms at 64 frames and 48 kHz, 12–13 ms at WASAPI's 480 frames), followed by the
backend's output latency.

## Scope: what the direct route is built and reviewed against

Review rounds 2–7 of PR #43 went deeper and deeper into the engine's behaviour under overload,
mostly at the smallest stage the limits allow (16 events per channel and block) with floods no
player produces. Each fix added state (owed cancellations, panic numbers, owed releases, a
reserve for commands, transport releases kept for the next block), and the next round found an
edge of that state. This section says what the route promises and what it accepts, so that a
finding can be judged against it.

**Must hold** (a counter-example is a defect):

- *MIDI reaches the engine without the UI.* A note from a device is placed by its device
  thread and played one block later (plus the 2 ms margin and the device's jitter), whatever the
  UI thread is doing.
- *A device's events keep their order*, through the live queue, the engine's hold and its
  block: a release never sounds before its note.
- *A device's note-off goes where its note went.* The route remembers the channel each of a
  device's notes went to (bounded) and sends its note-off there, and the device's releases
  when it ends, also after another channel was selected as **IN** (review 6137408530).
- *Every other live input does the same* (issue #49, 2026-12-23). A key of the typing keyboard or
  the on-screen piano is remembered with the channel it was pressed on (`App::press_key`,
  `release_key`). A hold pedal (CC 64, 66, 69) is lifted on every channel it went down on, whichever thread saw
  the press and the lift: a controller the UI kept (MIDI learn, a mapping) and did not use goes
  back to the route (`LiveRoute::deliver_kept`) instead of the command queue. Until the UI has
  dealt with it, the device's next messages of that controller go through the UI too, and both
  ways share one order of stream frames, so a pedal-up never overtakes its pedal-down (review of
  2026-12-26). Reset All Controllers acts on many controllers and the pitch bend, so it never waits:
  the route sends it at once, unless a mapping uses it (review of 2026-12-28). Devices on one MIDI
  channel of an instrument share its pedal and controllers (ADR 0012), so this order holds between
  them as well: what one sends there is not undone by what another played before it and the UI had
  (review 6526475273). Each rack channel's pedal has its own newest message: a press on one takes no
  pedal-up away from another (review 6569786971). Every message gets a number under the route's lock and
  keeps it through the UI, so messages of two devices that come back in another order still count in the
  order they were played; and controllers that reach the engine late keep the order they came in there
  (review 6571584108), as do those asked for after one that was moved or put off to the next block
  (reviews 6572903117 and 6574112973). A press of a pedal does not take the place of a pedal-up played
  before it that the UI still has: the route lifts the pedal first, so the notes it held end (review
  6574531672). A pedal-up that a mapping uses does not play, but it still lifts what its device holds
  down, at once, so a mapping made or removed meanwhile leaves no note behind (review 6577347832).
  That lift is not played a second time when the message comes back (review 6578706743). Where the
  queue took only a part of it, what was refused counts for nothing: it replaces no other device's
  message, and a pedal it was to lift is still to be lifted (review 6580571299).
- *Ending a device releases its notes*, in rawDAWg's instruments and in hosted plugins.
  Disabling and unplugging queue a note-off for each note the device holds, on the MIDI
  channel it was played on, before the device's cancellation, so a plugin gets the same
  per-note releases it got before this route existed. The cancellation (all notes off for
  that device) then ends anything else of that device in rawDAWg's instruments: sustained
  notes, and notes whose note-off was lost to an overflow.
- *A panic ends everything sent before it and nothing sent after it*, on both queues.
- *The audio thread stays real-time*: no allocation, no lock, no blocking, and bounded work
  per block, under any input.
- *No note is left sounding in rawDAWg's own instruments*, also under overload: a release that
  does not fit is kept and staged later, never dropped.

**Accepted** (known limits; a finding that needs one of these is recorded, not fixed here):

- *Plugins that take only MIDI* (no note ids) cannot tell two devices' notes on the same key
  and MIDI channel apart; MIDI has no way to say which is which. Plugins that take CLAP notes
  or VST3 events can (`host_note_id`).
- *Hosted plugins under overload.* When a device's queue overflows or a block's stage is full,
  the engine ends the device's notes with an all-notes-off for that device. rawDAWg's
  instruments understand it; a CLAP or VST3 plugin cannot be told which device a note came
  from, so the CLAP adapter passes on only an all-notes-off of every source (a panic, as one CC 123
  or one wildcard note-off, on MIDI channel 1: other channels' notes are not addressed, and a
  plugin's hold pedal keeps even those; issue #57) and the VST3 adapter passes on none (both as
  before this change). A plugin note whose note-off was lost to an overflow can then keep
  sounding until the user stops it. Tracking which notes each hosted plugin received, per
  device and channel, is a change to the plugin host, not to this route.
- *Controllers other than the sustain pedal follow the selection*: pitch bend, mod wheel, pressure
  and the rest go to the channel selected when they arrive. A wheel held off centre while **IN**
  changes leaves the first channel bent until the wheel moves there again.
- *MIDI learn takes the next controller, whatever it is* (but no Reset All Controllers): a pedal lifted while learn waits is
  learned, not played, and stays down where it was. A pedal pressed while it waits reaches the
  engine a UI frame late: notes let go within that frame are not held.
- *Transport notes across a plan swap* follow the plan's channel index, not the instrument
  (as before this change; issue #48). This also covers the transport releases kept for the
  next block.
- *More than 27 MIDI devices*: the synthesizer folds device numbers into 27 voice-source
  slots, so devices that share one share a cancellation (as before this change).
- *Floods beyond playing rates at the smallest limits* (the 16-event stage, thousands of
  events per block) are reviewed only for the real-time rules above and for no stuck note in
  rawDAWg's instruments. Delays, late events and counted drops are allowed there.
- *After an audio dropout*, an event placed during the stall plays late by about the stall's
  length, and its device's next events queue behind it (issue #61).
- *More rack channels than the live engine's stage holds* (128): nothing is staged for the
  channels past it (as before this change; issue #60).
- *Latency on real hardware* is from the timing model until HW-02 is run.

## Real-time safety

The audio thread gained one `peek`/`pop` loop over a preallocated queue (at most 1024 per
block), two atomic increments per block, a 64-entry list of owed releases, a preallocated list of sequenced notes whose release
waits a block and a preallocated
recorder echo of the block (`2 × 1024 + 256 + 8` entries, overflow counted in
`record_overflows`). Event sorting and the purge of a cancelled source work in
place: `a_burst_of_direct_input_is_rendered_without_allocating_and_in_bounded_batches` renders a
full queue of mixed events under the allocation guard with zero heap operations. It takes no lock: device threads and the UI thread
share the route behind a mutex that the audio thread never touches. Device threads are not
real-time threads; they parse, lock briefly and push.

## Alternatives considered

- **Wake the UI on every MIDI message.** The frame would still wait for vsync and its own work.
- **A dedicated MIDI pump thread.** One more hop and one more scheduling delay than the device
  thread, which is already there.
- **Parse on both threads** (device thread for the route, UI thread for display). Rejected: note
  ids are assigned by the parser, and two parsers drift apart the first time the UI queue
  overflows.

## Compatibility

- `rawdawg_midi`: `poll()` returns `Vec<MidiEvent>` (event, time, `routed`); `MidiMessage` is
  gone; `MidiInputManager::with_tap`.
- `rawdawg_audio_engine`: `LiveInput` (`Event`, `Cancel`), `LiveInputSender` (`send_event`,
  `send_cancel`), `EngineCommand::GlobalPanic(PanicEpoch)` (made by `EngineHandle::send` from
  `Panic { source: None }`; callers keep sending the latter and cannot build a `PanicEpoch`),
  `EngineHandle::send` no longer returns a panic that did not fit (it keeps it), a cancellation
  or panic keeps the cancelled source's note-offs,
  `engine::OWED_RELEASES`, `engine::COMMAND_OWED_RESERVE`, `EngineStatus::panic_epoch`,
  `EngineHandle::flush_panics`, `EngineHandle::take_live_input`, `EngineStatus::block_stamp` (an `Option`),
  `live_input_overflows`. `EngineCommand::LiveAt` is unchanged; `Panic` now also drops the
  source's events staged in its block.
- `rawdawg_plugin_host`: the CLAP adapter passes on only an all-notes-off of every source;
  both adapters give plugins note ids that carry the source
  (`rawdawg_types::events::host_note_id`), which also changes the ids a plugin sees for
  live notes (sequenced notes keep theirs).
- `rawdawg_audio_engine`: `RecordedEvent` gains `clock` and `EngineStatus` gains
  `transport_clock`, frames the transport has played, never set back by a loop wrap or a
  seek; `Take` measures note durations on it and `Take::finish` takes that clock (it took
  the playhead's frame, which made a note held across a loop wrap one tick long).
- `rawdawg_types::events::sort_events_with` (stable, allocation-free); `sort_events` and
  `schedule_cmp` unchanged.
- `rawdawg_midi::MidiInputManager::disable` returns the device's source with its releases.
- Projects, presets and preferences: unchanged.

## Not verified here

No MIDI hardware: the latency above is from the timing model and its tests
(`placed_by_the_device_thread_the_latency_is_a_block_and_the_margin_not_a_ui_frame`,
`a_note_reaches_the_engine_from_the_device_thread_without_the_ui`), not from a measurement with
the Korg microKEY2. Gate **HW-02** in
`docs/verification/open-gates.md` covers it.
