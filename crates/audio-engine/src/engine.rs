//! Real-time engine core. Owns the live plan; renders blocks; applies commands
//! at block boundaries; publishes status through atomics.

use crate::commands::{EngineCommand, LiveInput, PanicEpoch, ParamReport, Recorded, RecordedEvent, TransportMode};
use crate::note_stage::NoteStage;
use crate::plan::{Plan, is_shut};
use crate::schedule::{Owes, Schedule, ScheduledNote};
use rawdawg_dsp::AudioBlock;
use rawdawg_dsp::AudioBuffer;
use rawdawg_dsp::math::sanitize;
use rawdawg_dsp::processor::{ProcessContext, TransportSegment, TransportView};
use rawdawg_rt::handoff::{Handoff, HandoffConsumer, HandoffProducer};
use rawdawg_rt::queue::{ControlQueue, QueueConsumer, QueueProducer};
use rawdawg_rt::shared::{AtomicF32, AtomicF64, Counter};
use rawdawg_types::ChannelId;
use rawdawg_types::events::{EventKind, EventSource, TimedEvent, sort_events_with};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::SampleRate;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};

/// Where the playhead is, and how it got there: how often the transport has come round its loop and
/// how often it was moved (a Stop, a seek, a change of mode). Both counts wrap around; what tells
/// two readings apart is that a count changed. A position alone cannot tell a loop from a seek.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Playhead {
    pub tick: i64,
    pub loops: u16,
    pub jumps: u16,
}

impl Playhead {
    const COUNT_BITS: u32 = 12;
    const COUNT_MASK: u16 = (1 << Self::COUNT_BITS) - 1;
    /// The largest tick published (2^40 − 1: years of music).
    const MAX_TICK: i64 = (1 << (64 - 2 * Self::COUNT_BITS)) - 1;

    fn pack(self) -> u64 {
        let tick = self.tick.clamp(0, Self::MAX_TICK) as u64;
        tick << (2 * Self::COUNT_BITS) | u64::from(self.loops & Self::COUNT_MASK) << Self::COUNT_BITS | u64::from(self.jumps & Self::COUNT_MASK)
    }

    fn unpack(word: u64) -> Self {
        Self { tick: (word >> (2 * Self::COUNT_BITS)) as i64, loops: (word >> Self::COUNT_BITS) as u16 & Self::COUNT_MASK, jumps: word as u16 & Self::COUNT_MASK }
    }

    /// How often the transport came round its loop between `earlier` and this reading.
    pub fn loops_since(&self, earlier: &Self) -> u16 {
        self.loops.wrapping_sub(earlier.loops) & Self::COUNT_MASK
    }
}

/// Status visible to the UI (atomics only; no locks).
#[derive(Debug)]
pub struct EngineStatus {
    pub playing: AtomicBool,
    pub mode: AtomicU8,
    /// Playhead position in project frames.
    pub position_frame: AtomicI64,
    pub position_tick: AtomicI64,
    /// The [`Playhead`] in one word, so that no reader pairs the position of one block with the
    /// counts of another ([`Self::playhead`]).
    playhead: AtomicU64,
    /// Frames the transport has played since the engine began, never set back by a loop wrap
    /// or a seek (published with the position): the clock recorded durations are measured on.
    pub transport_clock: AtomicI64,
    pub plan_revision: AtomicU64,
    pub blocks: Counter,
    pub frames: AtomicU64,
    pub master_peak_l: AtomicF32,
    pub master_peak_r: AtomicF32,
    pub master_reduction_db: AtomicF32,
    pub nonfinite_blocks: Counter,
    pub dropped_events: Counter,
    pub command_overflows: Counter,
    pub refused_swaps: Counter,
    pub active_voices: AtomicU64,
    pub last_block_ns: AtomicU64,
    pub max_block_ns: AtomicU64,
    pub tempo_bpm: AtomicF64,
    pub metronome: AtomicBool,
    pub recording: AtomicBool,
    pub record_overflows: Counter,
    /// The clock of an end of recording ([`Recorded::End`]) that waits for room in the record
    /// queue, [`NO_RECORD_END`] when none does: read after the engine stopped, so a reader that
    /// drains the queue then still gets the end ([`EngineHandle::poll_record_after_stop`]).
    pub pending_record_end: AtomicI64,
    /// Commands the engine has taken from its command queue, published (Release) at the end of
    /// the block that took them, after what that block recorded is in the record queue: a
    /// reader that loads it (Acquire) and then drains the queue has read everything the engine
    /// recorded before and while it applied them ([`EngineHandle::applied`]).
    pub commands_applied: AtomicU64,
    /// Latency from sources to the master output, frames.
    pub output_latency: std::sync::atomic::AtomicU32,
    /// Per processor slot meter (effects: gain reduction / correlation), −1000 = none.
    pub slot_meters: Vec<AtomicF32>,
    /// Per mixer channel peak (fetch_max; the UI resets).
    pub mixer_peak_l: Vec<AtomicF32>,
    pub mixer_peak_r: Vec<AtomicF32>,
    /// Count-in frames still to go (0 = none).
    pub count_in_frames: AtomicI64,
    /// A browser preview is sounding.
    pub preview_active: AtomicBool,
    /// Frames of streamed audio clips that were not ready (output as silence).
    pub stream_dropouts: Counter,
    /// Stream frame (frames rendered so far) and process-clock time (µs, `rawdawg_rt::clock`)
    /// at the start of the last block: timed live input (MIDI) is placed on this clock.
    pub block_start_frame: AtomicU64,
    pub block_wall_us: AtomicU64,
    /// Length of the last block (frames), for [`crate::timing`].
    pub block_frames: std::sync::atomic::AtomicU32,
    /// Odd while the three stamp fields above are being written (see [`Self::block_stamp`]).
    pub stamp_seq: std::sync::atomic::AtomicU32,
    /// Timed live events whose frame had already passed (played at the next block start).
    pub late_events: Counter,
    /// Live input events (the direct MIDI route) refused because their queue was full.
    pub live_input_overflows: Counter,
    /// Number of the last panic of every source sent ([`EngineCommand::GlobalPanic`]): live
    /// input carries the number current when it was queued.
    pub panic_epoch: AtomicU64,
    /// Master output (mono sum) for the live scope.
    pub scope: rawdawg_rt::ScopeBuffer,
}

impl Default for EngineStatus {
    fn default() -> Self {
        Self {
            playing: AtomicBool::new(false),
            mode: AtomicU8::new(0),
            position_frame: AtomicI64::new(0),
            position_tick: AtomicI64::new(0),
            playhead: AtomicU64::new(0),
            transport_clock: AtomicI64::new(0),
            plan_revision: AtomicU64::new(0),
            commands_applied: AtomicU64::new(0),
            blocks: Counter::new(),
            frames: AtomicU64::new(0),
            master_peak_l: AtomicF32::new(0.0),
            master_peak_r: AtomicF32::new(0.0),
            master_reduction_db: AtomicF32::new(0.0),
            nonfinite_blocks: Counter::new(),
            dropped_events: Counter::new(),
            command_overflows: Counter::new(),
            refused_swaps: Counter::new(),
            active_voices: AtomicU64::new(0),
            last_block_ns: AtomicU64::new(0),
            max_block_ns: AtomicU64::new(0),
            tempo_bpm: AtomicF64::new(120.0),
            recording: AtomicBool::new(false),
            record_overflows: Counter::new(),
            pending_record_end: AtomicI64::new(NO_RECORD_END),
            output_latency: std::sync::atomic::AtomicU32::new(0),
            slot_meters: (0..512).map(|_| AtomicF32::new(-1000.0)).collect(),
            mixer_peak_l: (0..128).map(|_| AtomicF32::new(0.0)).collect(),
            mixer_peak_r: (0..128).map(|_| AtomicF32::new(0.0)).collect(),
            count_in_frames: AtomicI64::new(0),
            preview_active: AtomicBool::new(false),
            stream_dropouts: Counter::new(),
            block_start_frame: AtomicU64::new(0),
            block_wall_us: AtomicU64::new(0),
            block_frames: std::sync::atomic::AtomicU32::new(0),
            stamp_seq: std::sync::atomic::AtomicU32::new(0),
            late_events: Counter::new(),
            live_input_overflows: Counter::new(),
            panic_epoch: AtomicU64::new(0),
            metronome: AtomicBool::new(false),
            scope: rawdawg_rt::ScopeBuffer::new(4096),
        }
    }
}

/// The start of the block the engine is rendering: its stream frame, the process-clock time it
/// began at, and its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct BlockStamp {
    pub start_frame: u64,
    pub wall_us: u64,
    pub frames: u32,
}

impl EngineStatus {
    /// The playhead at the end of the last block, with the counts that tell a loop from a jump.
    pub fn playhead(&self) -> Playhead {
        Playhead::unpack(self.playhead.load(Ordering::Relaxed))
    }

    /// The last block's stamp, read as one consistent value from any thread but the audio
    /// thread, or `None` when no consistent value could be read.
    ///
    /// The audio thread never waits: it marks the three fields as "being written" with an odd
    /// sequence number. A read counts only when the number was even before and unchanged after
    /// it; a reader that keeps colliding gives up and says so rather than mixing two blocks.
    /// `None` is also the answer before the engine rendered its first block.
    pub fn block_stamp(&self) -> Option<BlockStamp> {
        for _ in 0..STAMP_READ_TRIES {
            let before = self.stamp_seq.load(Ordering::Acquire);
            if before.is_multiple_of(2) {
                let stamp = BlockStamp {
                    start_frame: self.block_start_frame.load(Ordering::Acquire),
                    wall_us: self.block_wall_us.load(Ordering::Acquire),
                    frames: self.block_frames.load(Ordering::Acquire),
                };
                if self.stamp_seq.load(Ordering::Acquire) == before {
                    return (before > 0 && stamp.frames > 0).then_some(stamp);
                }
            }
            std::hint::spin_loop();
        }
        None
    }
}

/// Tries a reader makes at a consistent block stamp (the writer holds it odd for a few stores).
const STAMP_READ_TRIES: u32 = 64;

/// Slots of the live input queue kept free for cancellations: an event is refused while only
/// these are left, a cancellation is not, so a source can always be cancelled after its queue
/// overflowed.
pub const LIVE_CANCEL_RESERVE: usize = 32;

/// Live inputs and commands the engine takes per block at most; the rest wait for the next
/// block (timed events then play as soon as possible and count as late). Bounds the work of a
/// callback even while producers keep refilling the queues.
pub const MAX_INPUTS_PER_BLOCK: usize = 1024;

/// [`EngineStatus::pending_record_end`] when no end of recording waits.
pub const NO_RECORD_END: i64 = i64::MIN;

/// A command in the queue, with whether its sender wants a [`ParamReport`] for it.
struct Queued {
    cmd: EngineCommand,
    receipt: bool,
}

/// Non-RT handle: sends commands and plans, reads status.
pub struct EngineHandle {
    commands: QueueProducer<Queued>,
    plans: HandoffProducer<Plan>,
    record: QueueConsumer<Recorded>,
    reports: QueueConsumer<ParamReport>,
    /// Reports numbered sends are owed and not polled yet: a numbered parameter command is only
    /// admitted while a slot is free, so the engine never waits for the report queue.
    reports_owed: usize,
    report_capacity: usize,
    live_input: Option<LiveInputSender>,
    /// Panics owed because a live event or panic did not fit in the command queue
    /// (`Panic { source: Some(_) }` or `GlobalPanic`), at the queue position after everything
    /// their sources sent; until one is queued its sources' live events are dropped, so nothing
    /// of theirs can come before it. Off the audio thread.
    owed_panics: Vec<EngineCommand>,
    /// Commands queued so far (the count [`EngineStatus::commands_applied`] reaches once the
    /// engine applied them all).
    sent: u64,
    pub status: Arc<EngineStatus>,
}

/// The sending end of an engine's live input queue: timed events placed on the stream by the
/// thread that received them (a MIDI device thread), without passing through the UI thread.
/// One sender per engine; several device threads share it behind their own lock (they are not
/// real-time threads, the engine's end is lock-free).
pub struct LiveInputSender {
    queue: QueueProducer<QueuedLive>,
    status: Arc<EngineStatus>,
}

impl LiveInputSender {
    /// Queue a timed event. `false` when only the cancellation reserve is left (counted as an
    /// overflow): the event is dropped, and the caller must cancel its source before sending it
    /// more, or a release could be lost while its note plays on.
    pub fn send_event(&mut self, channel: ChannelId, event: TimedEvent, stream_frame: u64) -> bool {
        if self.queue.free_slots() <= LIVE_CANCEL_RESERVE {
            self.status.live_input_overflows.incr();
            return false;
        }
        let epoch = self.epoch();
        self.queue.push(QueuedLive { epoch, input: LiveInput::Event { channel, event, stream_frame } }).is_ok()
    }

    /// Queue the cancellation of everything from `source` sent before it: an exact position
    /// in the stream (it may use the reserve). `false` only when the queue is completely full;
    /// the caller then keeps the cancellation, sends none of the source's events until it is
    /// queued, and tries again (`crate::engine` docs on ordering).
    pub fn send_cancel(&mut self, source: EventSource) -> bool {
        let epoch = self.epoch();
        self.queue.push(QueuedLive { epoch, input: LiveInput::Cancel { source } }).is_ok()
    }
    /// The panic number this input is sent under. Read just before queueing (by the one
    /// thread holding the sender), so the numbers on the queue never go down.
    fn epoch(&self) -> u64 {
        self.status.panic_epoch.load(Ordering::Acquire)
    }
    pub fn status(&self) -> &Arc<EngineStatus> {
        &self.status
    }
    /// Free slots of the queue (including the cancellation reserve).
    pub fn free_slots(&self) -> usize {
        self.queue.free_slots()
    }
    pub fn capacity(&self) -> usize {
        self.queue.capacity()
    }
}

impl EngineHandle {
    /// Take the live input sender (once): hand it to whatever receives timed input.
    pub fn take_live_input(&mut self) -> Option<LiveInputSender> {
        self.live_input.take()
    }

    /// What the engine recorded next (UI thread), if anything: an event, or the end of a
    /// recording ([`Recorded::End`]), in the engine's order. What ends a take reads this.
    pub fn poll_record(&mut self) -> Option<Recorded> {
        self.record.pop()
    }

    /// Everything the engine recorded, once it stopped for good (its stream dropped): the
    /// record queue, then the end of a recording that was still waiting for room in it (no
    /// event after that end was queued, so it goes last).
    pub fn poll_record_after_stop(&mut self) -> Vec<Recorded> {
        let mut recorded: Vec<Recorded> = std::iter::from_fn(|| self.record.pop()).collect();
        let pending = self.status.pending_record_end.swap(NO_RECORD_END, Ordering::AcqRel);
        if pending != NO_RECORD_END {
            recorded.push(Recorded::End { clock: pending });
        }
        recorded
    }

    /// Next recorded live event, skipping the starts and ends of recordings: for readers that
    /// keep no take.
    pub fn poll_recorded(&mut self) -> Option<RecordedEvent> {
        loop {
            match self.record.pop()? {
                Recorded::Event(ev) => return Some(ev),
                Recorded::Start { .. } | Recorded::End { .. } | Recorded::ArpRelease { .. } => {}
            }
        }
    }

    /// Queue a command. On a full queue it is returned (counted), except a panic: a panic is
    /// never returned, it is kept and queued (by a later call or [`Self::flush_panics`]) as
    /// soon as there is room, so a caller has nothing to retry and no panic is queued twice. A
    /// lost live event makes a panic of its source owed the same way, after everything the
    /// source sent before; its live events in between are dropped (counted), so no note of it
    /// is left sounding because its release was the one that did not fit, and none sent after
    /// the panic is cut by it.
    ///
    /// A panic of every source is numbered here ([`EngineCommand::GlobalPanic`]), before it is
    /// queued: live input queued from then on carries its number, and the engine applies the
    /// panic to exactly the live input queued before it, whichever queue it drains first.
    pub fn send(&mut self, cmd: EngineCommand) -> Result<(), EngineCommand> {
        self.queue(cmd, false).map(|_| ())
    }

    /// Send a command as [`Self::send`] does and return its number in the command stream. A
    /// parameter change sent this way gets exactly one [`ParamReport`] with that number; it is
    /// refused while every report slot is owed, so poll them ([`Self::poll_param_report`]).
    pub fn send_numbered(&mut self, cmd: EngineCommand) -> Result<u64, EngineCommand> {
        let receipt = cmd.changes_param();
        if receipt && self.reports_owed >= self.report_capacity {
            self.status.command_overflows.incr();
            return Err(cmd);
        }
        let seq = self.queue(cmd, receipt)?;
        if receipt {
            self.reports_owed += 1;
        }
        Ok(seq)
    }

    /// The next report on a parameter change sent with [`Self::send_numbered`].
    pub fn poll_param_report(&mut self) -> Option<ParamReport> {
        let r = self.reports.pop();
        if r.is_some() {
            self.reports_owed -= 1;
        }
        r
    }

    /// [`Self::send`], with whether a report is wanted; returns the command's number. A panic
    /// kept for later (the queue was full) has no number yet: the one returned is the number the
    /// next command gets, at most its own (only parameter changes are numbered for reports).
    fn queue(&mut self, cmd: EngineCommand, receipt: bool) -> Result<u64, EngineCommand> {
        let cmd = match cmd {
            EngineCommand::Panic { source: None } => EngineCommand::GlobalPanic(PanicEpoch(self.status.panic_epoch.fetch_add(1, Ordering::AcqRel) + 1)),
            other => other,
        };
        self.flush_panics();
        let source = match &cmd {
            EngineCommand::Live { event, .. } | EngineCommand::LiveAt { event, .. } => Some(event.source),
            _ => None,
        };
        if let Some(src) = source
            && self.owes_panic(src)
        {
            self.status.command_overflows.incr();
            return Err(cmd);
        }
        let lost = match self.commands.push(Queued { cmd, receipt }) {
            Ok(()) => {
                self.sent += 1;
                return Ok(self.sent - 1);
            }
            Err(lost) => lost.cmd,
        };
        self.status.command_overflows.incr();
        match lost {
            EngineCommand::Live { event, .. } | EngineCommand::LiveAt { event, .. } => {
                self.owe_panic(EngineCommand::Panic { source: Some(event.source) });
                Err(lost)
            }
            // kept, not returned: a returned panic retried by the caller would be queued twice
            EngineCommand::Panic { .. } | EngineCommand::GlobalPanic(_) => {
                self.owe_panic(lost);
                Ok(self.sent)
            }
            other => Err(other),
        }
    }

    fn owes_panic(&self, source: EventSource) -> bool {
        self.owed_panics.iter().any(|o| match o {
            EngineCommand::Panic { source: Some(s) } => *s == source,
            _ => true,
        })
    }

    fn owe_panic(&mut self, panic: EngineCommand) {
        if !self.owed_panics.contains(&panic) {
            self.owed_panics.push(panic);
        }
    }

    /// Queue the panics owed for lost live events, in order, as far as there is room. Call it
    /// regularly (the UI does each frame): a source that sends nothing more still gets its own.
    pub fn flush_panics(&mut self) {
        while let Some(panic) = self.owed_panics.first() {
            if self.commands.push(Queued { cmd: panic.clone(), receipt: false }).is_err() {
                return;
            }
            self.sent += 1;
            self.owed_panics.remove(0);
        }
    }
    /// The number of commands queued so far: once [`Self::applied`] reaches it, the engine has
    /// applied every command sent before, and what it recorded until then is in the record queue.
    pub fn commands_sent(&self) -> u64 {
        self.sent
    }
    /// The number of queued commands the engine has applied, published after the record queue
    /// holds what it recorded meanwhile (drain the queue after reading this).
    pub fn applied(&self) -> u64 {
        self.status.commands_applied.load(Ordering::Acquire)
    }
    /// The revision of the plan the engine plays, published after the record queue holds what
    /// it recorded with earlier plans: once the queue is drained after reading this, no
    /// recording start still to come refers to an older revision.
    pub fn plan_in_use(&self) -> u64 {
        self.status.plan_revision.load(Ordering::Acquire)
    }
    /// Whether a plan published now would be accepted (the audio thread took the earlier ones).
    pub fn can_publish_plan(&self) -> bool {
        self.plans.has_room()
    }
    /// Publish a new plan; returns it back (boxed) if the handoff is full (retry later). The plan
    /// records how many commands were sent before it, so the engine applies those to processors
    /// it carries over and drops their parameter events for processors it built fresh from the
    /// project (whose state already supersedes them).
    pub fn publish_plan(&mut self, mut plan: Plan) -> Result<u64, Box<Plan>> {
        plan.stamp_commands_before(self.sent);
        self.plans.publish(plan).map_err(|rawdawg_rt::handoff::PublishError::Full(p)| Box::new(p))
    }
    /// Collect and drop retired plans (deallocation happens here, off RT).
    pub fn collect_retired(&mut self) -> usize {
        self.plans.collect_retired().len()
    }
    pub fn is_engine_alive(&self) -> bool {
        self.commands.is_consumer_alive()
    }
}

/// Sort the echo (channel, event) stably into the order the processors apply events (frame,
/// then kind, then arrival), without allocating: runs of 16 by insertion, then merged through
/// `scratch` (preallocated at the echo's capacity; by insertion alone if it is smaller).
fn sort_echo(echo: &mut [(usize, TimedEvent)], scratch: &mut Vec<(usize, TimedEvent)>) {
    let before = |a: &(usize, TimedEvent), b: &(usize, TimedEvent)| a.1.schedule_cmp(&b.1) == std::cmp::Ordering::Greater;
    let insertion = |run: &mut [(usize, TimedEvent)]| {
        for i in 1..run.len() {
            let mut j = i;
            while j > 0 && before(&run[j - 1], &run[j]) {
                run.swap(j - 1, j);
                j -= 1;
            }
        }
    };
    const RUN: usize = 16;
    let n = echo.len();
    for run in echo.chunks_mut(RUN) {
        insertion(run);
    }
    if n <= RUN {
        return;
    }
    if scratch.capacity() < n {
        insertion(echo);
        return;
    }
    let mut width = RUN;
    while width < n {
        let mut start = 0;
        while start < n {
            let mid = (start + width).min(n);
            let end = (start + 2 * width).min(n);
            if mid < end {
                scratch.clear();
                let (mut i, mut j) = (start, mid);
                while i < mid && j < end {
                    // the left one first unless the right one sorts strictly before it
                    if before(&echo[i], &echo[j]) {
                        scratch.push(echo[j]);
                        j += 1;
                    } else {
                        scratch.push(echo[i]);
                        i += 1;
                    }
                }
                scratch.extend_from_slice(&echo[i..mid]);
                scratch.extend_from_slice(&echo[j..end]);
                echo[start..end].copy_from_slice(scratch);
            }
            start = end;
        }
        width *= 2;
    }
}

/// Whether `ev` stays when everything from `source` (all when `None`) is cancelled: events of
/// other sources, note-offs and sustain pedal-ups. A cancellation stops notes from starting and
/// ends them; it never takes a release away. A hosted plugin cannot be told which source a note
/// came from (the adapters pass on no per-source all-notes-off), so a device's note-offs and
/// pedal-up queued before its cancellation are what ends its notes there and lifts its pedal
/// (review 6163823108: a dropped pedal-up left the pedal down); a release held for a later
/// block may end a note that already started. A parameter write is no note: it stays (a knob
/// moved in the block of a panic was dropped uncounted, and the processor kept the old value
/// under the new one shown).
///
/// An all-notes-off stays, whoever sent it, unless the cancellation already releases every note
/// it ends: a cancellation of its own source releases only that source's notes, and it may end
/// more (every source's on its channel: review 6187303019). One the cancellation covers goes,
/// or it would end notes played after it (review 6194723090: kept through a panic of every
/// source, a held all-notes-off cut a note started after the panic).
///
/// All Sound Off (CC 120) ends every source's notes on its MIDI channel, so it is kept as an
/// all-notes-off of every source is: a cancellation of one source (its own sender's included)
/// ends fewer notes, and it stays (review 6366759220: a sender's CC 120 purged when the sender
/// went away left the other senders' notes there sounding); a cancellation of every source
/// covers it.
fn survives_cancel(ev: &TimedEvent, source: Option<EventSource>) -> bool {
    if let EventKind::AllNotesOff { source: ends } = ev.kind {
        return source.is_some() && ends != source;
    }
    if ends_every_sources_notes(&ev.kind) {
        return source.is_some();
    }
    source.is_some_and(|s| ev.source != s)
        || matches!(ev.kind, EventKind::NoteOff { .. } | EventKind::NoteChoke { .. } | EventKind::Param { .. })
        || crate::note_stage::lifts_hold_pedal(&ev.kind)
}

/// Whether an event ends notes or lets go of them: a note-off, a choke, an all-notes-off, All
/// Sound Off or All Notes Off, Reset All Controllers or a hold pedal's lift.
fn ends_notes(kind: &EventKind) -> bool {
    matches!(kind, EventKind::NoteOff { .. } | EventKind::NoteChoke { .. } | EventKind::AllNotesOff { .. } | EventKind::Control { cc: 120 | 121 | 123, .. })
        || crate::note_stage::lifts_hold_pedal(kind)
}

/// Whether an event ends the notes of every source on its rack: an all-notes-off of every
/// source, or All Sound Off (CC 120, on its MIDI channel there). The input a cancellation of a
/// source keeps one of waits for it ([`Engine::fence_held_releases`]), and one owed to a rack
/// holds every source's input there ([`Engine::owes_release`]).
fn ends_every_sources_notes(kind: &EventKind) -> bool {
    matches!(kind, EventKind::AllNotesOff { source: None } | EventKind::Control { cc: 120, .. })
}

/// Entries of a rack's release table: 17 for every release, 17 for the hard ones
/// ([`EventStage::cut`]).
const CUTS: usize = 34;

/// Whether a release silences what it reaches in a native instrument, voices and an
/// arpeggiator's keys, release tails included: All Sound Off and a reset. A panic or a
/// cancellation releases the voices (their tails ring, a recorded choke still cuts them), and
/// All Notes Off leaves an arpeggiator's key to the pedal (adversarial pass on review
/// 6415820971).
fn silencing(ev: &TimedEvent) -> bool {
    matches!(ev.kind, EventKind::Control { cc: 120, .. } | EventKind::Reset)
}

/// A release table's code for `released` staged as `ev` ([`transport_cut`]'s column, with 0x80
/// when it silences, [`silencing`]).
fn cut_code(released: crate::note_stage::Released, ev: &TimedEvent) -> Option<u8> {
    transport_cut(released).map(|c| if silencing(ev) { c | 0x80 } else { c })
}

/// Note a release of code `code` ([`cut_code`]) at `frame` in a rack's release table.
fn mark_cut(table: &mut [Option<u32>; CUTS], code: u8, frame: u32) {
    let c = usize::from(code & 0x7F);
    table[c] = table[c].max(Some(frame));
    if code & 0x80 != 0 {
        table[17 + c] = table[17 + c].max(Some(frame));
    }
}

/// Where a release of all of some keys ends the transport's notes on its rack: every MIDI channel
/// (16), or one; `None` when it ends none of them. The release table's column
/// ([`Engine::retire_panicked`]).
fn transport_cut(released: crate::note_stage::Released) -> Option<u8> {
    match released.midi_channel() {
        None => released.contains(EventSource::Transport, 0).then_some(16),
        Some(m) => released.contains(EventSource::Transport, m).then_some(m),
    }
}

/// The event a panic of the whole graph stages on every rack ([`Engine::release`] of `None`).
fn graph_panic() -> TimedEvent {
    TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None })
}

/// Whether `ev` is the event of a panic of the whole graph ([`graph_panic`]). A rack's own
/// all-notes-off at the block's first frame from the transport would look the same and act the
/// same.
fn is_graph_panic(ev: &TimedEvent) -> bool {
    *ev == graph_panic()
}

/// Places a rack channel's stage keeps beyond its capacity, for a panic of the whole graph
/// alone ([`EventStage::push_panic`]): whatever filled the stage (the schedule's releases, the
/// parameter changes and releases a cancellation keeps), the panic reaches every rack in its own
/// block (review 6365889652). With [`OWED_RELEASE_RESERVE`], an input of a channel's note stage
/// is therefore at most `max_scheduled_events_per_block + STAGE_RESERVE` events.
pub const GLOBAL_PANIC_RESERVE: usize = 1;

/// Places a rack channel's stage keeps beyond its capacity for the releases of sources owed from
/// the last block ([`Engine::release`]), one per release that can be owed: whatever fills the
/// stage first (the schedule's releases owed too, parameter changes), an owed cancellation
/// reaches every rack in the next block, all of them at once (review 6421030421). Kept apart
/// from the channel's own events until it plays, they take none of the room its budget gives
/// every other source (review 6421210740). One more is the transport's cancellation's
/// ([`TRANSPORT_RELEASE_RESERVE`]).
pub const OWED_RELEASE_RESERVE: usize = OWED_RELEASES + TRANSPORT_RELEASE_RESERVE;

/// The place every rack's stage keeps for the transport's cancellation after a block's commands
/// (Stop, Pause, a seek, a mode change: [`Engine::release`]), beside those of the releases owed:
/// it is staged in its own block, never owed, whatever filled the stage or the owed releases
/// (review 6426295402: owed while playing, it reached the racks a block later and cut the notes
/// and the pedal of the new position).
pub const TRANSPORT_RELEASE_RESERVE: usize = 1;

/// Every place a rack channel's stage keeps beyond its capacity.
pub const STAGE_RESERVE: usize = GLOBAL_PANIC_RESERVE + OWED_RELEASE_RESERVE;

/// The most events one processor gets in a block from an engine with `limits`: a channel's note
/// stage's delivery bound for its stage and the panic's place (an insert gets its stage's events,
/// fewer). What a plan prepares its processors for (`PrepareSpec::max_events`), so a hosted
/// plugin's adapter takes every event a configured budget lets through (review 6384937060).
pub fn delivery_bound(limits: &EngineLimits) -> usize {
    NoteStage::delivery_bound(limits.max_scheduled_events_per_block as usize + STAGE_RESERVE)
}

/// Bounded per-channel event staging.
struct EventStage {
    events: Vec<Vec<TimedEvent>>, // one preallocated Vec per channel (its capacity, the panic's place, and room for its sources' releases when it plays)
    /// The events a channel takes in a block, a panic of the whole graph aside.
    capacity: usize,
    /// Recorded controllers staged this block per channel, restored and played: each kind has a
    /// quarter of the channel's room, so a restore never takes the room of the controllers due
    /// in the block, and neither takes the half kept for notes.
    restored: Vec<usize>,
    played: Vec<usize>,
    /// Merge space for sorting one channel's events without allocating (capacity fixed).
    scratch: Vec<TimedEvent>,
    /// Per channel, whether a panic of the whole graph is staged there this block
    /// ([`Self::push_panic`]): a rack's own all-notes-off later in the block keeps it
    /// ([`Self::purge_channel`]; review 6366759220).
    panicked: Vec<bool>,
    /// Per channel, whether a release of the transport's notes on the whole rack, or All Sound
    /// Off, was staged there this block; such channels are listed in `released` once each. Kept for
    /// every channel the stage holds (review 6381333743: a list of 64 left the 65th rack's notes
    /// holding their places in the schedule until their ends).
    noted: Vec<bool>,
    /// The channels `noted`, in the order noted (capacity: every channel).
    released: Vec<u16>,
    /// Per channel, the latest frame a release of the transport's notes there was staged at, for
    /// each MIDI channel and (16) the whole rack: the schedule's release table
    /// ([`Engine::retire_panicked`]), filled for the channels noted. Entries 17 to 33 the same for
    /// the releases that silence what they reach ([`silencing`]): a native instrument has nothing
    /// left of a note they reach.
    cut: Vec<[Option<u32>; CUTS]>,
    /// Per channel, the releases of sources staged on every channel ([`Engine::release`]: a
    /// cancellation), apart from the channel's events, with whether each counts in the channel's
    /// own room: one owed from the last block (or taking the place of one, [`Engine::cancel`])
    /// does not, at most [`OWED_RELEASE_RESERVE`] of them, so other sources' events keep that
    /// room (review 6421210740); one staged at once does, so what follows it waits when the
    /// room is full (at most [`OWED_RELEASE_RESERVE`] of those too: past that it is owed). A channel's own all-notes-off later in the block leaves them at their frame
    /// on that channel, as on every other and in the take (review 6421349038). They join the
    /// channel's events when it plays ([`Self::merge_cancels`]). Preallocated; empty at a
    /// block's start, so the releases owed from the last block, staged first, always fit.
    cancels: Vec<Vec<(TimedEvent, bool)>>,
}

impl EventStage {
    fn new(channels: usize, capacity: usize) -> Self {
        Self {
            events: (0..channels).map(|_| Vec::with_capacity(capacity + STAGE_RESERVE)).collect(),
            capacity,
            restored: vec![0; channels],
            played: vec![0; channels],
            scratch: Vec::with_capacity(capacity + STAGE_RESERVE),
            panicked: vec![false; channels],
            noted: vec![false; channels],
            released: Vec::with_capacity(channels),
            cut: vec![[None; CUTS]; channels],
            cancels: (0..channels).map(|_| Vec::with_capacity(2 * OWED_RELEASE_RESERVE)).collect(),
        }
    }
    fn ensure_channels(&mut self, channels: usize) {
        // Called off-RT (on plan compile); RT path only uses existing Vecs.
        while self.events.len() < channels {
            self.events.push(Vec::with_capacity(self.capacity + STAGE_RESERVE));
        }
        self.restored.resize(self.events.len(), 0);
        self.played.resize(self.events.len(), 0);
        self.panicked.resize(self.events.len(), false);
        self.noted.resize(self.events.len(), false);
        self.cut.resize(self.events.len(), [None; CUTS]);
        self.released.reserve(self.events.len().saturating_sub(self.released.len()));
        while self.cancels.len() < self.events.len() {
            self.cancels.push(Vec::with_capacity(2 * OWED_RELEASE_RESERVE));
        }
    }
    fn clear(&mut self) {
        for e in &mut self.events {
            e.clear();
        }
        for e in &mut self.cancels {
            e.clear();
        }
        self.restored.fill(0);
        self.played.fill(0);
        self.panicked.fill(false);
        self.noted.fill(false);
        self.released.clear();
    }
    /// Note that a release of the transport's notes on the whole rack, or All Sound Off, was
    /// staged on channel `ci` (each channel once). No allocation: `released` holds every channel.
    fn note_release(&mut self, ci: usize) {
        if let Some(noted) = self.noted.get_mut(ci)
            && !*noted
            && self.released.len() < self.released.capacity()
        {
            *noted = true;
            self.released.push(ci as u16);
        }
    }
    /// Drop the staged events of `source` (all when `None`) on every channel, its note-offs
    /// excepted ([`survives_cancel`]). In place.
    fn purge(&mut self, source: Option<EventSource>) {
        for e in &mut self.events {
            e.retain(|ev| survives_cancel(ev, source));
        }
        for e in &mut self.cancels {
            e.retain(|(ev, _)| survives_cancel(ev, source));
        }
        // (a cancellation of every source takes the panic of the whole graph staged before
        // with the rest: the one it stages next replaces it)
        if source.is_none() {
            self.panicked.fill(false);
        }
    }
    /// [`Self::purge`] on one channel, for a channel's own all-notes-off later in the block: a
    /// panic of the whole graph staged there stays (review 6366759220: taken away, the rack
    /// played on to the channel's later release, the latch of a hosted plugin included, while
    /// the schedule had let go of its notes on the strength of the panic), and so do the
    /// cancellations staged on every channel (`cancels`, review 6421349038).
    fn purge_channel(&mut self, channel: usize, source: Option<EventSource>) {
        let panicked = self.panicked.get(channel).copied().unwrap_or(false);
        if let Some(e) = self.events.get_mut(channel) {
            e.retain(|ev| survives_cancel(ev, source) || (panicked && is_graph_panic(ev)));
        }
    }
    /// The cancellations staged on `channel` that count in its own room.
    fn counted_cancels(&self, channel: usize) -> usize {
        self.cancels.get(channel).map_or(0, |v| v.iter().filter(|(_, counts)| *counts).count())
    }
    /// The events of `channel`'s own room: those staged, the panic of the whole graph in its own
    /// place aside (it takes none of the room either, the adversarial pass on review
    /// 6421210740).
    fn own_len(&self, channel: usize) -> usize {
        let panic = self.panicked.get(channel).copied().unwrap_or(false);
        self.events.get(channel).map_or(0, |v| v.len().saturating_sub(usize::from(panic))) + self.counted_cancels(channel)
    }
    /// Whether `channel`'s stage has room for one more event.
    fn has_room(&self, channel: usize) -> bool {
        channel < self.events.len() && self.own_len(channel) < self.capacity
    }
    /// How many more events `channel`'s stage takes this block.
    fn free(&self, channel: usize) -> usize {
        if channel < self.events.len() { self.capacity.saturating_sub(self.own_len(channel)) } else { 0 }
    }
    /// Whether `channel`'s stage has room for one more event once [`Self::purge_channel`] of
    /// `source` dropped what it drops (bounded by the stage's capacity).
    fn has_room_after_purge(&self, channel: usize, source: Option<EventSource>) -> bool {
        self.events.get(channel).is_some_and(|v| v.iter().filter(|ev| survives_cancel(ev, source) && !is_graph_panic(ev)).count() + self.counted_cancels(channel) < self.capacity)
    }
    /// Whether `channel`'s stage takes a release of a source ([`Self::push_cancel`]; `owed`, one
    /// owed from the last block) or, `panic`, of the whole graph ([`Self::push_panic`]).
    fn takes_release(&self, channel: usize, panic: bool, owed: bool) -> bool {
        if panic {
            return self.events.get(channel).is_some_and(|v| v.len() < self.capacity + GLOBAL_PANIC_RESERVE);
        }
        if owed {
            return self.cancels.get(channel).is_some_and(|v| v.len() - self.counted_cancels(channel) < OWED_RELEASE_RESERVE);
        }
        // (at most as many staged at once as can be owed: past that, owed too; a few sources'
        // cancellations a block in practice, and the list stays small, the adversarial pass on
        // review 6421392492)
        self.has_room(channel) && self.counted_cancels(channel) < OWED_RELEASE_RESERVE
    }
    /// Push a release of a source staged on every channel (`cancels`): one `owed` from the last
    /// block in the places kept for those ([`OWED_RELEASE_RESERVE`]), taking none of the
    /// channel's own room; another in that room.
    fn push_cancel(&mut self, channel: usize, ev: TimedEvent, owed: bool) -> bool {
        if !self.takes_release(channel, false, owed) {
            return false;
        }
        self.cancels[channel].push((ev, !owed));
        true
    }
    /// Whether a release of `source` (every source's when `None`) owed from the last block is
    /// staged in the places kept for those, on any channel.
    fn holds_cancel_of(&self, source: Option<EventSource>) -> bool {
        self.cancels.iter().flatten().any(|(ev, counts)| !counts && matches!(ev.kind, EventKind::AllNotesOff { source: s } if s == source))
    }
    /// The events staged on `channel`, its sources' cancellations (`cancels`) after its own: how
    /// many, and the `i`th.
    fn staged_len(&self, channel: usize) -> usize {
        self.events.get(channel).map_or(0, Vec::len) + self.cancels.get(channel).map_or(0, Vec::len)
    }
    fn staged_at(&self, channel: usize, i: usize) -> TimedEvent {
        let own = self.events[channel].len();
        if i < own { self.events[channel][i] } else { self.cancels[channel][i - own].0 }
    }
    /// The channel plays: its sources' releases join its events (room for them is kept: no
    /// allocation).
    fn merge_cancels(&mut self, channel: usize) {
        if let (Some(v), Some(cancels)) = (self.events.get_mut(channel), self.cancels.get_mut(channel)) {
            debug_assert!(v.len() + cancels.len() <= v.capacity());
            v.extend(cancels.drain(..).map(|(ev, _)| ev));
        }
    }
    /// Push without growing; returns false when full.
    #[inline]
    fn push(&mut self, channel: usize, ev: TimedEvent) -> bool {
        if !self.has_room(channel) {
            return false;
        }
        self.events[channel].push(ev);
        true
    }
    /// Push a panic of the whole graph: it may take the place kept for it
    /// ([`GLOBAL_PANIC_RESERVE`]), which nothing else takes, and takes none of the channel's own
    /// room ([`Self::own_len`]). A cancellation of every source purges an earlier one first, so
    /// the place is free for it.
    fn push_panic(&mut self, channel: usize, ev: TimedEvent) -> bool {
        debug_assert!(is_graph_panic(&ev));
        let room = self.capacity + GLOBAL_PANIC_RESERVE;
        match (self.events.get_mut(channel), self.panicked.get_mut(channel)) {
            (Some(v), Some(panicked)) if v.len() < room => {
                v.push(ev);
                *panicked = true;
                true
            }
            _ => false,
        }
    }

    /// Stage a recorded controller, `restored` (a catch-up) or played (due in the block), within
    /// its quarter of the channel's room: the two kinds never take each other's room, and
    /// together leave half of it to notes.
    fn push_controller(&mut self, channel: usize, ev: TimedEvent, restored: bool) -> bool {
        let quarter = (self.capacity / 4).max(1);
        let room = self.has_room(channel);
        let count = if restored { self.restored.get_mut(channel) } else { self.played.get_mut(channel) };
        match (self.events.get_mut(channel), count) {
            (Some(v), Some(n)) if *n < quarter && room => {
                v.push(ev);
                *n += 1;
                true
            }
            _ => false,
        }
    }
}

/// The scheduler's pool of sounding notes, every channel's: an attack that would need a place
/// there with none left is refused (counted).
const MAX_ACTIVE_SCHEDULED: usize = 2048;
/// Block frames of the releases a block remembers for the schedule's admission of a later attack
/// in it ([`Engine::retire_panicked_through`]); the releases beyond them free their notes' places
/// at the end of the block ([`Engine::retire_panicked`] looks at every channel noted).
const BLOCK_RELEASE_FRAMES: usize = 64;
/// Releases of the transport's notes a block indexes for the schedule's admission
/// ([`Engine::retire_panicked_through`]); those beyond free their notes' places at the end of the
/// block.
const BLOCK_RELEASE_CUTS: usize = 1024;

/// The real-time engine. Lives on the audio thread (or the offline render loop).
/// Timed live events an engine holds for later blocks (MIDI arrives a little ahead of when it
/// plays); beyond this they play at once and count as late.
pub const MAX_PENDING_LIVE: usize = 256;

/// A held live event: channel, event, stream frame it is due at, arrival number, and its place
/// in the command stream.
type HeldLive = (rawdawg_types::ChannelId, TimedEvent, u64, u64, Sent);

/// A command's place in the command stream, and whether its sender wants a [`ParamReport`].
#[derive(Clone, Copy, Debug)]
struct Sent {
    seq: u64,
    receipt: bool,
}

impl Sent {
    /// Live input from the live input queue: no place in the command stream (it is ordered by
    /// its own queue and the panic numbers) and no report.
    const DIRECT: Sent = Sent { seq: u64::MAX, receipt: false };

    /// The number to report `event` under, when it changes a parameter and a report was asked for.
    fn report_for(self, event: &TimedEvent) -> Option<u64> {
        (self.receipt && matches!(event.kind, EventKind::Param { .. })).then_some(self.seq)
    }
}

/// The source every parameter change taken live is staged under ([`Engine::stage_param`]): a
/// parameter belongs to no source, and one source keeps the changes of a frame in arrival order.
/// Scheduled automation (`Transport`) sorts before it at one frame, as the mouse always did.
const LIVE_PARAM_SOURCE: EventSource = EventSource::Mouse;

/// Sources whose live events are ordered separately within a block.
const LIVE_ORDER_SOURCES: usize = 32;

/// Controllers of a block that are not where they were asked for, which later ones are ordered after
/// ([`Engine::after_moved_controls`]), and the places whose controllers were put off
/// ([`Engine::put_off_controls`]).
const MOVED_CONTROLS: usize = 64;

/// An instrument's MIDI channel: what sends a controller there shares it (ADR 0012).
type ControlPlace = (rawdawg_types::ChannelId, u8);

/// A controller staged in this block at another offset than its frame says.
#[derive(Clone, Copy, Debug)]
struct MovedControl {
    place: ControlPlace,
    /// The offset it was asked for at: 0 for one whose frame had passed.
    asked: u32,
    /// Where it is, as the sort sees it: its offset, then its source.
    at: (u32, EventSource),
}

/// Sources an engine keeps a release owed for at once (their release did not fit in a full
/// block). While that many are owed the engine takes no more input in the block: each input
/// owes at most one release, so the list never overflows and every owed release keeps its
/// source; the rest of the input waits in its queue for the next block.
pub const OWED_RELEASES: usize = 64;

/// Pedal lifts (a sustain pedal-up, a Reset All Controllers) an engine keeps owed at once,
/// each to the channel whose full stage refused it: staged first in the next block, with the
/// source's later events waiting behind it. Beyond it the source's release is owed instead.
pub const OWED_PEDAL_LIFTS: usize = 64;

/// Room in the owed releases kept for the UI's commands: live input stops this much short of a
/// full list, so the command queue (Stop, Play, a panic) is never starved by MIDI traffic, and
/// takes at least this many commands that could owe a release per block (any number that
/// cannot).
pub const COMMAND_OWED_RESERVE: usize = 16;

/// Live events (and releases) one block can place: the bound of its recorder echo.
const ECHO_CAPACITY: usize = 2 * MAX_INPUTS_PER_BLOCK + MAX_PENDING_LIVE + OWED_RELEASES + OWED_PEDAL_LIFTS;

/// The channel of an echoed release staged on every channel.
const ECHO_ALL_CHANNELS: usize = usize::MAX;

/// A source whose notes a take records: a live performer's.
fn live_performer(source: EventSource) -> bool {
    matches!(source, EventSource::MidiDevice(_) | EventSource::TypingKeyboard)
}

/// Send the recorder what the arpeggiators of `channels` did to live performers' presses at the
/// frames `frames` of the block that began at transport clock `block_clock` (each rack's in
/// order; a press is one rack's), counting in `lost` what does not fit. No allocation.
/// The live performers' entries of every arpeggiator's release log of the block, in `into`
/// (cleared first) in frame order, each frame's in log order, rack by rack: one pass over the
/// racks and one in-place sort, whatever the block's input (review 6426295402: no rescan per
/// echo frame). What `into` has no room for is counted in `lost` (it could not be pushed to the
/// record queue either: `into` holds as many as the queue).
fn collect_releases(channels: &[crate::plan::ChannelNode], block_clock: i64, into: &mut Vec<(u32, u32, Recorded)>, lost: &Counter) {
    into.clear();
    for c in channels {
        c.processor.arpeggiator_releases(&mut |r| {
            let rawdawg_dsp::processor::ArpRelease { frame, press, key_up, steps, took, kept, .. } = r;
            if !live_performer(press.source) {
                return;
            }
            if into.len() < into.capacity() {
                let seq = into.len() as u32;
                into.push((frame, seq, Recorded::ArpRelease { clock: block_clock + i64::from(frame), press, key_up, steps, took, kept }));
            } else {
                lost.incr();
            }
        });
    }
    // (in place: no allocation)
    into.sort_unstable_by_key(|&(frame, seq, _)| (frame, seq));
}

/// Panic boundaries an engine keeps at once ([`Engine::release_fences`]). When full, they merge
/// per channel and, if that frees nothing (as many distinct channels as entries: held releases
/// may name channels the plan does not have), into one for every channel: never more.
const MAX_RELEASE_FENCES: usize = MAX_PENDING_LIVE;

/// A cancellation's boundary on one channel ([`Engine::release_fences`]): while a release of
/// every source sent to the channel before it is outstanding (held for later, waiting for its
/// plan, or played in this block), the cancelled source's input for the channel sent after it
/// waits.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ReleaseFence {
    /// `None`: every channel (fences merged when merging per channel freed no room).
    channel: Option<rawdawg_types::ChannelId>,
    /// The cancelled source; `None` for every source (fences merged when the table was full:
    /// every source's input after the earliest boundary waits, which delays and never exposes).
    source: Option<EventSource>,
    /// The input that waits: sent after the (earliest) cancellation, commands numbered from
    /// `after_cmd`, direct input that arrived after `after_arrival`.
    after_cmd: u64,
    after_arrival: u64,
    /// The releases it waits for: sent before the (latest) cancellation, commands numbered below
    /// `older_cmd`, direct input that arrived at or before `older_arrival`. Equal to the above
    /// for one cancellation; a later one of the same source or a merge widens both, so no
    /// release an earlier boundary waited for is forgotten (review 6197222462).
    older_cmd: u64,
    older_arrival: u64,
}

impl ReleaseFence {
    /// Whether the fence is for `channel`.
    fn on(&self, channel: rawdawg_types::ChannelId) -> bool {
        self.channel.is_none_or(|c| c == channel)
    }
    /// Whether an event sent as `sent` (arrival number `arrival`) was sent before the earliest
    /// cancellation (it does not wait).
    fn before(&self, sent: Sent, arrival: u64) -> bool {
        if sent.seq != Sent::DIRECT.seq { sent.seq < self.after_cmd } else { arrival <= self.after_arrival }
    }
    /// Whether a release sent as `sent` (arrival number `arrival`) is one the fence waits for
    /// (sent before the latest cancellation).
    fn older(&self, sent: Sent, arrival: u64) -> bool {
        if sent.seq != Sent::DIRECT.seq { sent.seq < self.older_cmd } else { arrival <= self.older_arrival }
    }
}

/// What travels on the live input queue: the input and the panic number it was sent under.
#[derive(Clone, Copy, Debug)]
struct QueuedLive {
    epoch: u64,
    input: LiveInput,
}

pub struct Engine {
    plan: Plan,
    commands: QueueConsumer<Queued>,
    /// Commands addressed to processors (live events, parameter changes) taken from the queue
    /// that wait for a plan published before them, in order (bounded: capacity reserved in
    /// `new`; beyond it they are dropped, counted and reported).
    fenced: VecDeque<(EngineCommand, Sent)>,
    /// The block `streams_ready` prepared (its frame count): `render_block` renders that one
    /// instead of preparing another, so both see the same plan, transport and events.
    prepared: Option<usize>,
    /// A plan [`Self::install_plan`] was given while a block was prepared: installed at the start
    /// of the next block. Offline and tests only.
    deferred_plan: Option<Plan>,
    /// The plan a deferred install replaced, kept so it is not dropped while rendering; dropped
    /// by the next [`Self::install_plan`].
    replaced_plan: Option<Plan>,
    /// What became of each numbered parameter command (one report each; see [`ParamReport`]).
    reports: QueueProducer<ParamReport>,
    /// Timed live events sent straight from the threads that received them.
    live_in: QueueConsumer<QueuedLive>,
    /// Number of the last panic of every source applied: live input sent before it is dropped
    /// (the panic ended it), live input sent after a later one waits until that one is applied.
    epoch_seen: u64,
    /// Sources whose release did not fit in its block (`None`: every source): staged first in
    /// the next block, and their events wait in the hold until it is. Preallocated, bounded.
    owed_releases: Vec<Option<EventSource>>,
    /// Pedal lifts a full stage refused, with the channel they were for (by id: a plan swap
    /// may move it): staged first in the next block, and their source's events wait in the
    /// hold until they are. Preallocated, bounded ([`OWED_PEDAL_LIFTS`]).
    /// Also a channel's all-notes-off with no room in its block (it ends that channel's notes
    /// only). Each keeps its place in the command stream: delivered only to the processor it was
    /// sent to ([`Self::deliver_owed_pedal_lifts`]).
    owed_pedal_lifts: Vec<(rawdawg_types::ChannelId, TimedEvent, u64)>,
    /// Live events and releases staged in this block for the recorder, with their channel
    /// index: purged with the stage, sent once the block's input is settled. Preallocated.
    echo: Vec<(usize, TimedEvent)>,
    /// Live events of this block the echo list had no room for.
    echo_lost: usize,
    /// Scratch for sorting the echo into the order the processors apply it (frame, then kind)
    /// without allocating. Preallocated ([`ECHO_CAPACITY`]).
    echo_scratch: Vec<(usize, TimedEvent)>,
    /// The block's arpeggiator release entries to record, merged with the echo by frame
    /// ([`collect_releases`]). Preallocated: as many as the record queue holds.
    releases_scratch: Vec<(u32, u32, Recorded)>,
    /// Per source, the last offset a live event got in this block: a source's events take
    /// strictly increasing offsets, so a release never sorts before its note (events of one
    /// frame are ordered by kind, releases first). Reset each block; bounded.
    live_order: [(EventSource, u32); LIVE_ORDER_SOURCES],
    live_order_len: usize,
    /// Last offset of the sources that did not fit in `live_order` (treated as one source).
    live_order_rest: Option<u32>,
    /// This block's controllers that are not at the frame they were asked for
    /// ([`Self::after_moved_controls`]), and the places of those put off to the next block. Reset each
    /// block; preallocated ([`MOVED_CONTROLS`]).
    moved_controls: Vec<MovedControl>,
    /// Those that found no room there, together: the earliest `asked` and the last `at` of them. Every
    /// place takes it for its own, so a controller may play a little later than it has to, never early.
    moved_rest: Option<MovedControl>,
    /// Each with the earliest offset such a controller was asked for at.
    put_off_controls: Vec<(ControlPlace, u32)>,
    /// The same for the places that found no room in `put_off_controls`, together: any may be one.
    put_off_rest: Option<u32>,
    /// Held events due in this block, in arrival order (preallocated, for the FIFO drain).
    due_live: Vec<HeldLive>,
    plans: HandoffConsumer<Plan>,
    status: Arc<EngineStatus>,
    stage: EventStage,
    /// Scheduled notes currently sounding: (note, channel) for note-off generation.
    active: Vec<ScheduledNote>,
    /// Scheduled notes whose release did not fit in its block's stage: staged first in the
    /// next block, before anything else can take the room. Preallocated, bounded.
    releasing: Vec<ScheduledNote>,
    /// Notes in `active` that owe a choke after their key-up (`Owes::ReleaseThenChoke`): each
    /// can need two places at its end, its key-up and its choke, so admission counts it twice
    /// (the adversarial pass on review 6406164792). Kept as `active` changes; recounted after
    /// every walk of it.
    later_chokes: usize,
    /// Attacks made so far, modulo 2^24: the next attack's id ([`Self::attack_id`]).
    attack_serial: u32,
    /// What a channel's note stage gives its instrument: one for every channel (they render one
    /// after another), with room for the stage's delivery bound
    /// ([`crate::note_stage::NoteStage::delivery_bound`]). Preallocated.
    note_out: Vec<TimedEvent>,
    cursor: usize,
    param_cursor: usize,
    /// Next recorded controller of the schedule to play.
    ctrl_cursor: usize,
    /// Index entries the last controller catch-up read ([`Engine::last_chase_reads`]).
    chase_reads: usize,
    /// Restore each recorded controller's latest value before the playhead (at a start, seek or
    /// loop, or after controllers were skipped past the block's budget).
    ctrl_chase: bool,
    /// Recorded controllers this block may still play ([`MAX_CONTROLLERS_PER_BLOCK`]).
    ctrl_budget: usize,
    /// The controllers (by their index in the schedule's chase keys, at most
    /// `MAX_CHASED_CONTROLLERS`) still to restore: all after a seek, a loop or a skip, one whose
    /// value due in a block found no room. Each is cleared when its state is written.
    chase_pending: [u64; crate::schedule::MAX_CHASED_CONTROLLERS / 64],
    /// For each pending reset of all controllers whose defaults did not all fit: the default it
    /// goes on from (0 for any other controller).
    chase_from: [u8; crate::schedule::MAX_CHASED_CONTROLLERS],
    /// Where the next restore's walk starts: the controller the last one stopped at when the
    /// block's writes ran out (fair progress round the controllers).
    chase_start: usize,
    /// This block has restored the recorded controllers once (a restore asked for again in the
    /// same block, at another loop wrap, waits for the next): its own bound, apart from the
    /// controllers played, so a restore never takes their room.
    ctrl_chased: bool,
    /// Automated parameters are left whose value at the playhead is to be written
    /// ([`Plan::param_pending`]): all after a start, seek, loop or plan swap, or one whose value
    /// due in a block found no room.
    chase_params: bool,
    /// Where the next walk over them starts: where the last one stopped at the block's bound (so
    /// that none waits for ever behind others asked for again and again).
    param_chase_start: usize,
    /// How many of them this block may still restore ([`MAX_RESTORED_PARAMS_PER_BLOCK`]).
    param_chase_budget: usize,
    playing: bool,
    mode: TransportMode,
    position: i64,
    loop_enabled_override: Option<bool>,
    pending_stop_release: bool,
    /// Controllers whose pending restore comes from a plan swap (an edit while playing), one
    /// bit each as `chase_pending`: such a restore leaves the sustain pedal as it is. A pedal is
    /// one per MIDI channel (ADR 0012), and an edit is no musical event: restoring the
    /// pattern's pedal would cut the sustain a live player holds. Play, seeks and loop wraps
    /// restore it, and so does the restore of a refused pedal event.
    chase_keep_pedal: [u64; crate::schedule::MAX_CHASED_CONTROLLERS / 64],
    /// Frames rendered so far (the stream clock timed live events are placed on).
    rendered: u64,
    /// Frames the transport has played (see [`EngineStatus::transport_clock`]).
    transport_clock: i64,
    /// How often the transport came round its loop, and how often it was moved ([`Playhead`]).
    loops: u16,
    jumps: u16,
    /// Length of the block being rendered.
    block_frames: usize,
    /// Timed live events due in a later block (bounded; capacity reserved in `new`).
    /// Live events held for later blocks: (channel, event, stream frame, arrival number), in
    /// arrival order, so a source's events leave the hold in the order they came.
    pending_live: Vec<HeldLive>,
    /// Boundaries left by a cancellation of a source that kept an older all-notes-off of every
    /// source (it still ends the other sources' notes), held for later or waiting for its plan:
    /// that source's input for the channel sent after the cancellation waits until the release
    /// has played, so the release does not end it (reviews 6195053853, 6195474097, 6196340347).
    /// One per channel and source; bounded ([`MAX_PENDING_LIVE`], more than the channels an
    /// engine stages: when full, a channel's fences merge into one, so there is always room).
    release_fences: Vec<ReleaseFence>,
    /// Releases of every source staged in this block: channel, place in the command stream and
    /// arrival number (cleared with the stage). Bounded ([`ECHO_CAPACITY`], the live events a
    /// block can place).
    staged_releases: Vec<(rawdawg_types::ChannelId, Sent, u64)>,
    /// The block frames the panics of one channel (an all-notes-off of every source or of the
    /// transport, All Sound Off) were staged at in this block, each once, at most
    /// [`BLOCK_RELEASE_FRAMES`]: the schedule's admission frees the places of the notes they end
    /// before an attack at or after them in the same block ([`Self::retire_panicked_through`]).
    /// A panic at a frame beyond them frees its places at the end of the block. (The channels
    /// they were staged on are noted in the stage, every one of them:
    /// [`EventStage::note_release`].)
    release_frames: Vec<u32>,
    /// The block frame the schedule's admission has retired the panicked notes through.
    retired_through: Option<u32>,
    /// The block's releases of the transport's notes (rack, MIDI channel or 16 for the whole rack,
    /// frame), indexed once the schedule's admission needs them ([`Self::retire_panicked_through`]);
    /// at most [`BLOCK_RELEASE_CUTS`].
    cuts: Vec<(u16, u8, u32)>,
    /// Whether `cuts` holds the block's releases staged so far (those staged after are added as
    /// they are).
    cuts_indexed: bool,
    /// Arrival number of the next live event.
    live_seq: u64,
    sample_rate: SampleRate,
    max_frames: usize,
    metronome_enabled: bool,
    metronome: rawdawg_dsp::oscillator::SineOscillator,
    metronome_env: f32,
    recording: bool,
    record: QueueProducer<Recorded>,
    /// The end of a recording the record queue had no room for (its clock): sent before any
    /// later event, retried every block.
    record_end: Option<i64>,
    /// A recording's `Start` is on the record queue and its `End` is not: what ends recording
    /// then ends it on the queue.
    recording_open: bool,
    /// Commands taken from the command queue so far: the number of the next one (the app's
    /// handle counts the same sequence; see [`Plan::commands_before`]). Those still waiting in
    /// `fenced` are not applied yet ([`EngineStatus::commands_applied`] stops before them).
    commands_applied: u64,
    /// Count-in: frames left and the beat length; playback starts when it reaches zero.
    count_in_left: i64,
    count_in_total: i64,
    count_in_beat_frames: i64,
    /// Transport spans rendered this block: (project start frame, block offset, length).
    /// At most one loop wrap per block is expected; more spans are dropped (counted).
    spans: [(i64, usize, usize); MAX_SPANS],
    span_count: usize,
    /// Where this block's transport went, for any block offset (unlike `spans`, which keeps
    /// at most `MAX_SPANS`): the first span (project start frame, length), then, when the block
    /// wrapped the loop, passes of the loop (start frame, length; 0: no wrap) one after another.
    block_map: BlockMap,
    /// `block_map` on the tempo map, for the processors ([`TransportView::segments`]).
    /// Preallocated: a segment is at least a frame long.
    segments: Vec<TransportSegment>,
    /// Post-fader copies of every mixer channel's block (offline stem export only; `None` live).
    stems: Option<Vec<AudioBuffer>>,
    /// Live input monitoring: the capture stream's monitor queue, and what waits to be played.
    monitor: Option<rawdawg_rt::QueueConsumer<rawdawg_audio_io::capture::CaptureBlock>>,
    monitor_target: Option<usize>,
    monitor_ring: crate::monitor::MonitorRing,
    /// Browser preview: the asset, its read position (source frames) and gain.
    preview: Option<(std::sync::Arc<rawdawg_sampler::SampleAsset>, f64, f32)>,
}

/// An audio clip's gain with its linear fades, read once per block (plain values, so the
/// clip's source can be borrowed mutably while it plays).
#[derive(Clone, Copy)]
struct ClipFades {
    gain: f32,
    fade_in: f64,
    fade_out: f64,
    in_offset: f64,
    out_offset: f64,
    len: f64,
}

impl ClipFades {
    fn of(c: &crate::plan::AudioClipNode) -> Self {
        Self { gain: c.gain, fade_in: c.fade_in, fade_out: c.fade_out, in_offset: c.fade_in_offset, out_offset: c.fade_out_offset, len: c.len_frames as f64 }
    }

    /// The gain `local` output frames into the clip. A clip that starts `in_offset` frames into
    /// its fade-in, or ends `out_offset` frames before its fade-out does, plays that part of the
    /// ramp (the halves of a clip split inside a fade).
    #[inline]
    fn gain_at(&self, local: f64) -> f32 {
        let mut g = self.gain;
        let into = local + self.in_offset;
        if self.fade_in > 0.0 && into < self.fade_in {
            g *= (into / self.fade_in).max(0.0) as f32;
        }
        let remaining = self.len - local + self.out_offset;
        if self.fade_out > 0.0 && remaining < self.fade_out {
            g *= (remaining / self.fade_out).max(0.0) as f32;
        }
        g
    }
}

const MAX_SPANS: usize = 8;

/// `slice.partition_point(pred)`, counting the elements it reads into `reads` (a binary
/// search: about log2 of the length).
fn partition_point_counted(slice: &[u32], pred: impl Fn(u32) -> bool, reads: &mut usize) -> usize {
    let (mut lo, mut hi) = (0usize, slice.len());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        *reads += 1;
        if pred(slice[mid]) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// The first bit set in `marks` from `from` and before `to`.
fn next_marked(marks: &[u64], from: usize, to: usize) -> Option<usize> {
    let mut at = from;
    while at < to {
        let rest = marks[at / 64] >> (at % 64);
        if rest != 0 {
            return Some(at + rest.trailing_zeros() as usize).filter(|k| *k < to);
        }
        at = (at / 64 + 1) * 64;
    }
    None
}

/// What became of one restored controller value ([`Engine::stage_restored`]).
enum Restored {
    Written,
    /// Its channel's room for restored values is used up this block: the others go on.
    NoRoom,
    /// The block's restore writes are used up: the rest waits for the next block.
    BlockFull,
}

/// Recorded controllers one block plays at most. A restore (at most
/// [`crate::schedule::MAX_CHASED_CONTROLLERS`], once a block) has its own bound, so a block
/// stages at most both: the event stage keeps the rest of its room (4 096 per channel by
/// default) for notes, and the callback reads no more of them.
pub const MAX_CONTROLLERS_PER_BLOCK: usize = 256;

/// Automated parameters one block restores at most after a start, a seek, a loop wrap or a plan
/// swap ([`Engine::restore_params`]); the rest follow in the next blocks.
pub const MAX_RESTORED_PARAMS_PER_BLOCK: usize = 256;

/// See `Engine::block_map`.
#[derive(Clone, Copy, Debug, Default)]
struct BlockMap {
    first_start: i64,
    first_len: usize,
    loop_start: i64,
    loop_len: usize,
}

impl BlockMap {
    /// The project frame the playhead was on at block offset `at`.
    fn frame_at(&self, at: usize) -> i64 {
        if at < self.first_len || self.loop_len == 0 { self.first_start + at as i64 } else { self.loop_start + ((at - self.first_len) % self.loop_len) as i64 }
    }
}

impl Engine {
    /// Create an engine with an empty plan. Non-RT.
    pub fn new(rate: SampleRate, max_frames: usize, limits: &EngineLimits) -> (Engine, EngineHandle) {
        // the clock timed live input is placed on, fixed before the audio thread reads it
        rawdawg_rt::clock::init();
        let (cmd_p, cmd_c) = ControlQueue::create::<Queued>(limits.max_control_messages_per_queue as usize);
        let report_capacity = limits.max_control_messages_per_queue as usize + MAX_PENDING_LIVE;
        let (rep_p, rep_c) = ControlQueue::create::<ParamReport>(report_capacity);
        let (plan_p, plan_c) = Handoff::create::<Plan>(4);
        let (rec_p, rec_c) = ControlQueue::create::<Recorded>(limits.max_control_messages_per_queue as usize);
        let (live_p, live_c) = ControlQueue::create::<QueuedLive>(limits.max_control_messages_per_queue as usize);
        let status = Arc::new(EngineStatus::default());
        let engine = Engine {
            plan: Plan::empty(rate, max_frames),
            commands: cmd_c,
            fenced: VecDeque::with_capacity(limits.max_control_messages_per_queue as usize),
            prepared: None,
            deferred_plan: None,
            replaced_plan: None,
            reports: rep_p,
            live_in: live_c,
            epoch_seen: 0,
            owed_releases: Vec::with_capacity(OWED_RELEASES),
            owed_pedal_lifts: Vec::with_capacity(OWED_PEDAL_LIFTS),
            echo: Vec::with_capacity(ECHO_CAPACITY),
            echo_lost: 0,
            echo_scratch: Vec::with_capacity(ECHO_CAPACITY),
            releases_scratch: Vec::with_capacity(limits.max_control_messages_per_queue as usize),
            plans: plan_c,
            status: status.clone(),
            stage: EventStage::new(limits.max_mixer_channels as usize, limits.max_scheduled_events_per_block as usize),
            active: Vec::with_capacity(MAX_ACTIVE_SCHEDULED),
            releasing: Vec::with_capacity(2 * MAX_ACTIVE_SCHEDULED),
            later_chokes: 0,
            attack_serial: 0,
            note_out: Vec::with_capacity(delivery_bound(limits)),
            cursor: 0,
            param_cursor: 0,
            ctrl_cursor: 0,
            chase_reads: 0,
            ctrl_chase: false,
            ctrl_budget: MAX_CONTROLLERS_PER_BLOCK,
            ctrl_chased: false,
            chase_pending: [0; crate::schedule::MAX_CHASED_CONTROLLERS / 64],
            chase_from: [0; crate::schedule::MAX_CHASED_CONTROLLERS],
            chase_start: 0,
            chase_params: false,
            param_chase_start: 0,
            param_chase_budget: 0,
            playing: false,
            mode: TransportMode::Pattern,
            position: 0,
            loop_enabled_override: None,
            pending_stop_release: false,
            chase_keep_pedal: [0; crate::schedule::MAX_CHASED_CONTROLLERS / 64],
            rendered: 0,
            transport_clock: 0,
            loops: 0,
            jumps: 0,
            block_frames: 0,
            pending_live: Vec::with_capacity(MAX_PENDING_LIVE),
            release_fences: Vec::with_capacity(MAX_RELEASE_FENCES),
            staged_releases: Vec::with_capacity(ECHO_CAPACITY),
            release_frames: Vec::with_capacity(BLOCK_RELEASE_FRAMES),
            retired_through: None,
            cuts: Vec::with_capacity(BLOCK_RELEASE_CUTS),
            cuts_indexed: false,
            live_seq: 0,
            live_order: [(EventSource::Transport, 0); LIVE_ORDER_SOURCES],
            live_order_len: 0,
            live_order_rest: None,
            moved_controls: Vec::with_capacity(MOVED_CONTROLS),
            moved_rest: None,
            put_off_controls: Vec::with_capacity(MOVED_CONTROLS),
            put_off_rest: None,
            due_live: Vec::with_capacity(MAX_PENDING_LIVE),
            sample_rate: rate,
            max_frames,
            metronome_enabled: false,
            metronome: rawdawg_dsp::oscillator::SineOscillator::new(rate.as_f64()),
            metronome_env: 0.0,
            recording: false,
            record: rec_p,
            record_end: None,
            recording_open: false,
            commands_applied: 0,
            count_in_left: 0,
            count_in_total: 0,
            count_in_beat_frames: 1,
            spans: [(0, 0, 0); MAX_SPANS],
            span_count: 0,
            block_map: BlockMap::default(),
            segments: Vec::with_capacity(max_frames),
            stems: None,
            monitor: None,
            monitor_target: None,
            monitor_ring: crate::monitor::MonitorRing::new(rate.as_f64()),
            preview: None,
        };
        let live_input = Some(LiveInputSender { queue: live_p, status: status.clone() });
        (
            engine,
            EngineHandle { commands: cmd_p, plans: plan_p, record: rec_c, reports: rep_c, reports_owed: 0, report_capacity, live_input, owed_panics: Vec::new(), sent: 0, status },
        )
    }

    pub fn status(&self) -> &Arc<EngineStatus> {
        &self.status
    }
    pub fn plan(&self) -> &Plan {
        &self.plan
    }
    pub fn plan_mut(&mut self) -> &mut Plan {
        &mut self.plan
    }
    /// Install a plan directly (offline renderer / tests; not used by the RT path). Like the
    /// RT swap, carried-over nodes migrate their live state from the previous plan.
    ///
    /// With a block prepared by [`Self::streams_ready`] and not rendered yet, the plan is
    /// installed at the start of the next block instead: the prepared block renders with the
    /// plan that resolved its events to its processors (review 6198768576: a gain change for the
    /// first synth went to the synth a reordered plan put in its slot). The plan it replaces is
    /// then still in use, so an empty plan is returned; the replaced one is kept and dropped by
    /// the next call (off the audio path). The latest call wins: one made with no block prepared
    /// drops a plan an earlier call deferred.
    pub fn install_plan(&mut self, mut plan: Plan) -> Plan {
        self.replaced_plan = None;
        self.stage.ensure_channels(plan.slots.len().max(1));
        if self.prepared.is_some() {
            // a plan deferred by an earlier call is superseded (dropped here, off the audio path)
            self.deferred_plan = Some(plan);
            return Plan::empty(self.plan.sample_rate, self.plan.max_frames);
        }
        // the latest install wins: an older one still deferred is dropped here, off the audio path
        // (review 6199423390: it replaced this one at the next block)
        self.deferred_plan = None;
        plan.migrate_from(&mut self.plan);
        move_scheduled(&self.plan, &mut self.active, &mut self.releasing, &mut self.owed_pedal_lifts);
        if !self.recording_open {
            keep_musical_place(&self.plan, &plan, self.mode, self.sample_rate, &mut self.position, &mut self.active);
        }
        self.recount_later_chokes();
        let old = std::mem::replace(&mut self.plan, plan);
        self.on_plan_changed();
        old
    }

    fn on_plan_changed(&mut self) {
        // Release: a recording start of an earlier plan was queued before this (see plan_in_use)
        self.status.plan_revision.store(self.plan.revision, Ordering::Release);
        self.status.output_latency.store(self.plan.output_latency, Ordering::Relaxed);
        self.publish_tempo();
        // Keep playing and keep the list of sounding scheduled notes (moved to their channel's
        // new index by `move_scheduled`): carried-over processors still hold those voices and
        // need their note-offs. A rebuilt or replaced instrument starts silent, with an empty
        // note stage: its channel's notes were retired with the instrument that played them.
        // a restore a Play, seek or loop wrap left pending goes on writing the pedal; otherwise
        // this swap's restore leaves it
        let musical_pending = self.ctrl_chase && self.chase_keep_pedal.iter().all(|w| *w == 0);
        self.reseek_cursor();
        if !musical_pending {
            self.chase_keep_pedal = self.chase_pending;
        }
    }

    /// The tempo at the playhead, in the current mode, for the UI.
    fn publish_tempo(&self) {
        self.status.tempo_bpm.store(self.plan.tempo_for(self.mode).tempo_at(rawdawg_types::units::Tick(self.current_tick())).bpm().0);
    }

    fn schedule(&self) -> &Schedule {
        match self.mode {
            TransportMode::Pattern => &self.plan.pattern_schedule,
            TransportMode::Song => &self.plan.song_schedule,
        }
    }

    fn loop_enabled(&self) -> bool {
        self.loop_enabled_override.unwrap_or(self.schedule().loop_enabled)
    }

    fn reseek_cursor(&mut self) {
        self.param_cursor = self.schedule().params.partition_point(|p| p.frame < self.position);
        self.ctrl_cursor = self.schedule().controllers.partition_point(|c| c.frame < self.position);
        self.restore_all_controllers();
        self.restore_all_params();
        let pos = self.position;
        let sched = self.schedule();
        self.cursor = sched.notes.partition_point(|n| n.on_frame < pos);
    }

    /// With the loop on, playback that would go on at or past the loop's end goes on at its start,
    /// and nothing is heard of where the playhead was (issue #156). It is a seek, not a pass of
    /// the loop: the playhead did not play up to its end.
    fn enter_loop(&mut self) {
        let (start, end) = (self.schedule().loop_start_frame, self.schedule().loop_end_frame);
        if self.loop_enabled() && self.position >= end && start < end {
            self.position = start;
            self.jumps = self.jumps.wrapping_add(1);
            self.pending_stop_release = true;
            self.reseek_cursor();
        }
    }

    /// Restore every recorded controller (a seek, a loop, a skip of the block's controllers).
    fn restore_all_controllers(&mut self) {
        // one bit per controller there is: a bit past them would never be cleared, and the
        // restore would run again every block (and a loop wrap's restore wait for the next)
        let n = self.schedule().controller_chase.len().min(crate::schedule::MAX_CHASED_CONTROLLERS);
        for (w, word) in self.chase_pending.iter_mut().enumerate() {
            let bits = n.saturating_sub(w * 64).min(64);
            *word = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
        }
        self.chase_from = [0; crate::schedule::MAX_CHASED_CONTROLLERS];
        self.ctrl_chase = true;
        self.chase_keep_pedal = [0; crate::schedule::MAX_CHASED_CONTROLLERS / 64];
    }

    /// Restore one recorded controller at the next block (its value due in a block found no
    /// room). A controller past the index (`MAX_CHASED_CONTROLLERS`) cannot be: it was counted.
    fn restore_controller(&mut self, key: (u16, u8, u8)) {
        if let Ok(k) = self.schedule().controller_chase_keys.binary_search(&key) {
            self.chase_pending[k / 64] |= 1 << (k % 64);
            // a refused pedal event is restored, whatever restore was under way
            self.chase_keep_pedal[k / 64] &= !(1 << (k % 64));
            self.chase_from[k] = 0;
            self.ctrl_chase = true;
        }
    }

    /// Write every automated parameter's value at the playhead, from the next span on.
    fn restore_all_params(&mut self) {
        let n = self.schedule().param_index.len();
        for (w, word) in self.plan.param_pending.iter_mut().enumerate() {
            let bits = n.saturating_sub(w * 64).min(64);
            *word = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
        }
        self.chase_params = n > 0;
    }

    /// Write the values still to be restored at `block_offset`, where the playhead is: each
    /// parameter's latest before it (one with none keeps what it has). At most
    /// [`MAX_RESTORED_PARAMS_PER_BLOCK`] a block, and only into half of a processor's room, which
    /// leaves the other half to notes: the rest follow in the next block, with the values they
    /// have by then. A processor with no room never holds back another's.
    fn restore_params(&mut self, block_offset: usize) {
        self.chase_params = false;
        let n = self.schedule().param_index.len();
        let first = if self.param_chase_start < n { self.param_chase_start } else { 0 };
        for (from, to) in [(first, n), (0, first)] {
            let mut from = from;
            while let Some(k) = next_marked(&self.plan.param_pending, from, to) {
                from = k + 1;
                if self.param_chase_budget == 0 {
                    self.param_chase_start = k;
                    self.chase_params = true;
                    return;
                }
                let schedule = self.schedule();
                if let Some(i) = schedule.param_index.latest_before(k, self.param_cursor) {
                    let p = schedule.params[i];
                    if !self.stage_automation(p, block_offset, true) {
                        // no room for its processor's others either
                        from = self.schedule().param_index.after_slot(p.slot);
                        self.chase_params = true;
                        continue;
                    }
                }
                self.param_chase_budget -= 1;
                self.plan.param_pending[k / 64] &= !(1 << (k % 64));
            }
        }
    }

    /// Stage one restored controller value at `block_offset`: at most
    /// [`crate::schedule::MAX_CHASED_CONTROLLERS`] in one block (`writes`), and only into the
    /// restore's quarter of its channel's stage. What does not fit is restored at a later block.
    fn stage_restored(&mut self, c: crate::schedule::ScheduledController, block_offset: usize, writes: &mut usize) -> Restored {
        if *writes >= crate::schedule::MAX_CHASED_CONTROLLERS {
            return Restored::BlockFull;
        }
        if !self.stage.push_controller(c.channel_index as usize, c.event(block_offset as u32), true) {
            return Restored::NoRoom;
        }
        *writes += 1;
        Restored::Written
    }

    /// The playhead's tick on the schedule's sample-rounded timeline (a seek to a tick reads
    /// back as that tick, also when its frame was rounded down): what the count-in's meter, the
    /// reported playhead and a mode switch go by.
    fn current_tick(&self) -> i64 {
        self.plan.tempo_for(self.mode).tick_at_frame(self.position, self.sample_rate).0
    }

    /// Deliver a live event to a channel's instrument at `offset` frames into this block (and
    /// echo it to the recorder with the project frame it lands on).
    /// Drop held timed events from `source` (all when `None`); bounded, no allocation.
    fn purge_pending(&mut self, source: Option<EventSource>) {
        // (parameter changes survive a cancellation, so no report is owed here)
        self.pending_live.retain(|(_, e, _, _, _)| survives_cancel(e, source));
    }

    /// After a cancellation of `source`: an all-notes-off of every source held for later, or
    /// waiting for its plan, stays (it ends the other sources' notes), but the cancellation
    /// already ended `source`'s, and what `source` sends after it must not be ended by the older
    /// release (ADR 0011). Its input for that channel sent after the cancellation waits for the
    /// release instead ([`Self::release_fence_due`]); what was sent before (other releases
    /// included) keeps its time. One fence per channel and source: a later cancellation of the
    /// same source moves its boundary (what came between was cancelled too). Never refused: a
    /// full table merges a channel's fences ([`Self::merge_fences`]).
    fn fence_held_releases(&mut self, source: EventSource) {
        let (after_cmd, after_arrival) = (self.commands_applied, self.live_seq);
        // each channel with a release kept (bounded by the queues; `add_fence` keeps one per
        // channel and source)
        for i in 0..self.pending_live.len() {
            let (channel, ev, ..) = self.pending_live[i];
            if ends_every_sources_notes(&ev.kind) {
                self.add_fence(channel, source, after_cmd, after_arrival);
            }
        }
        for i in 0..self.fenced.len() {
            let channel = match &self.fenced[i].0 {
                EngineCommand::Live { channel, event } | EngineCommand::LiveAt { channel, event, .. } if ends_every_sources_notes(&event.kind) => *channel,
                _ => continue,
            };
            self.add_fence(channel, source, after_cmd, after_arrival);
        }
        // and one already staged in this block (it plays at its offset in it, which may follow
        // the source's next input there: review 6197222462)
        for i in 0..self.staged_releases.len() {
            let (channel, ..) = self.staged_releases[i];
            self.add_fence(channel, source, after_cmd, after_arrival);
        }
    }

    /// Record the boundary of a cancellation of `source` on `channel` (see
    /// [`Self::fence_held_releases`]); returns its fence's index. Never more than
    /// [`MAX_RELEASE_FENCES`], never refused, no allocation: a full table merges first.
    fn add_fence(&mut self, channel: rawdawg_types::ChannelId, source: EventSource, after_cmd: u64, after_arrival: u64) -> usize {
        // a later cancellation of the same source (or one a merged fence covers): its input after
        // the earlier one was cancelled (or is a release or a parameter change, which do not need
        // the wait), and the releases sent before either still wait
        let covering = |f: &ReleaseFence| f.on(channel) && f.source.is_none_or(|s| s == source);
        if !self.release_fences.iter().any(covering) && self.release_fences.len() >= MAX_RELEASE_FENCES {
            self.merge_fences();
            if !self.release_fences.iter().any(covering) && self.release_fences.len() >= MAX_RELEASE_FENCES {
                self.merge_all_fences();
            }
        }
        if let Some(i) = self.release_fences.iter().position(covering) {
            let f = &mut self.release_fences[i];
            if f.source.is_some() {
                f.after_cmd = after_cmd;
                f.after_arrival = after_arrival;
            }
            f.older_cmd = f.older_cmd.max(after_cmd);
            f.older_arrival = f.older_arrival.max(after_arrival);
            return i;
        }
        // below the bound (merged above when full: into one fence at most, which covers every
        // channel and source); the capacity is reserved in `new`, so this does not allocate
        self.release_fences.push(ReleaseFence { channel: Some(channel), source: Some(source), after_cmd, after_arrival, older_cmd: after_cmd, older_arrival: after_arrival });
        self.release_fences.len() - 1
    }

    /// Merge every fence into one for every channel and source (see [`Self::merge_fences`]).
    fn merge_all_fences(&mut self) {
        let Some(mut all) = self.release_fences.first().copied() else { return };
        for f in &self.release_fences[1..] {
            all.after_cmd = all.after_cmd.min(f.after_cmd);
            all.after_arrival = all.after_arrival.min(f.after_arrival);
            all.older_cmd = all.older_cmd.max(f.older_cmd);
            all.older_arrival = all.older_arrival.max(f.older_arrival);
        }
        all.channel = None;
        all.source = None;
        self.release_fences.clear();
        self.release_fences.push(all);
    }

    /// Merge every channel's fences into one for every source: the input after the earliest
    /// boundary waits (its sources' input after their own boundaries among it; others' too, which
    /// only delays it), for every release sent before the latest (each one any of them waited
    /// for). Leaves at most one fence per channel.
    fn merge_fences(&mut self) {
        let mut i = 0;
        while i < self.release_fences.len() {
            let mut merged = self.release_fences[i];
            let mut j = i + 1;
            while j < self.release_fences.len() {
                let f = self.release_fences[j];
                if f.channel == merged.channel {
                    merged.after_cmd = merged.after_cmd.min(f.after_cmd);
                    merged.after_arrival = merged.after_arrival.min(f.after_arrival);
                    merged.older_cmd = merged.older_cmd.max(f.older_cmd);
                    merged.older_arrival = merged.older_arrival.max(f.older_arrival);
                    self.release_fences.swap_remove(j);
                } else {
                    j += 1;
                }
            }
            merged.source = None;
            self.release_fences[i] = merged;
            i += 1;
        }
    }

    /// The frame input waiting at fence `f` waits for: the latest outstanding release of every
    /// source sent to its channel before its boundary (held: its frame; waiting for its plan:
    /// its frame or 0), or the next block when one was staged in this block. `None` when none is
    /// outstanding.
    ///
    /// With `channel`, only the releases for that channel count: input for one channel is ended
    /// by no other channel's release, so a fence merged over every channel holds it back only for
    /// its own (review 6197991504: input for B waited for releases held for other channels, absent
    /// ones too, and a full hold dropped it). Without, any channel the fence covers (is it still
    /// waiting for anything).
    fn fence_due(&self, f: &ReleaseFence, channel: Option<rawdawg_types::ChannelId>) -> Option<u64> {
        let next_block = self.rendered + self.block_frames as u64;
        let counts = |c: rawdawg_types::ChannelId| channel.map_or(f.on(c), |ch| ch == c && f.on(c));
        // a release it waits for staged in this block: its offset there may follow the input's,
        // so the input waits for the next block (review 6196340347); only that release's own
        // channel and place in the command stream count (review 6198226783: a release sent after
        // the boundary, staged for the input's channel, held the input back)
        let mut due = None;
        for &(c, sent, arrival) in &self.staged_releases {
            if counts(c) && f.older(sent, arrival) {
                due = Some(next_block);
            }
        }
        for h in &self.pending_live {
            if counts(h.0) && ends_every_sources_notes(&h.1.kind) && f.older(h.4, h.3) {
                due = due.max(Some(h.2));
            }
        }
        for (cmd, sent) in &self.fenced {
            let (channel, event, frame) = match cmd {
                EngineCommand::Live { channel, event } => (*channel, *event, 0),
                EngineCommand::LiveAt { channel, event, stream_frame } => (*channel, *event, *stream_frame),
                _ => continue,
            };
            if counts(channel) && ends_every_sources_notes(&event.kind) && sent.seq < f.older_cmd {
                due = due.max(Some(frame));
            }
        }
        due
    }

    /// The stream frame input `event` for `channel` (numbered `seq` on arrival, sent as `sent`)
    /// waits for, when it was sent after a cancellation of its source that kept an older release.
    /// An all-notes-off never waits (reviews 6197817574, 6197991504: one held back was dropped by a
    /// full hold, leaving its notes sounding): it is a release, and once admitted it also cancels
    /// the waiting input of its scope sent to its channel before it (`purge_pending_before`), so
    /// nothing it should end starts after it.
    fn release_fence_due(&self, channel: rawdawg_types::ChannelId, event: &TimedEvent, seq: u64, sent: Sent) -> Option<u64> {
        if matches!(event.kind, EventKind::AllNotesOff { .. }) {
            return None;
        }
        self.release_fences
            .iter()
            .filter(|f| f.on(channel) && f.source.is_none_or(|s| s == event.source) && !f.before(sent, seq))
            .filter_map(|f| self.fence_due(f, Some(channel)))
            .max()
    }

    /// Drop the held events for `channel` from `source` (all when `None`) that arrived before
    /// `seq` and do not survive a cancellation; bounded, no allocation.
    fn purge_pending_before(&mut self, channel: rawdawg_types::ChannelId, source: Option<EventSource>, seq: u64) {
        self.pending_live.retain(|(c, e, _, s, _)| *c != channel || *s > seq || survives_cancel(e, source));
    }

    /// RT: report what became of a numbered parameter command (its slot was reserved when it
    /// was sent, so the queue has room).
    fn report(&mut self, seq: Option<u64>, applied: bool) {
        if let Some(seq) = seq
            && self.reports.push(ParamReport { seq, applied }).is_err()
        {
            self.status.dropped_events.incr();
        }
    }

    /// Drop the events from `source` (all when `None`) that wait for their plan and do not
    /// survive a cancellation ([`survives_cancel`]): a panic sent after them cancels their keys
    /// and expression. Their note-offs, pedal lifts and parameter changes keep waiting, as they
    /// stay held and staged (review 6185093348: a hosted plugin's notes end only by them).
    fn purge_fenced(&mut self, source: Option<EventSource>) {
        let mut i = 0;
        while i < self.fenced.len() {
            let cancelled = match &self.fenced[i].0 {
                EngineCommand::Live { event, .. } | EngineCommand::LiveAt { event, .. } => !survives_cancel(event, source),
                _ => false,
            };
            if cancelled {
                self.fenced.remove(i);
            } else {
                i += 1;
            }
        }
    }

    /// Drop the attacks waiting for their plan that `release` (an all-notes-off or All Sound Off
    /// for `channel`, command `seq`, owed for that plan and playing at the start of this block)
    /// ends: the note-ons of its scope on that rack (and MIDI channel, for All Sound Off) sent
    /// before it and due by now, which would otherwise start after it. One timed for later in
    /// this block or after is not ended by it: it stays (review 6381624428: dropped by its place
    /// in the queue alone, a note due after the release never played). Everything else stays, in
    /// order: the controllers (a Reset All Controllers queued for the plan lifts a pedal the
    /// release leaves down, review 6379441534), the releases, the parameter changes. Call when the
    /// plan is installed, before the commands that waited for it are taken.
    fn purge_fenced_ended_by(&mut self, channel: rawdawg_types::ChannelId, release: &TimedEvent, seq: u64) {
        let Some(released) = crate::note_stage::Released::by(release) else { return };
        let now = self.rendered;
        let mut i = 0;
        while i < self.fenced.len() {
            let (cmd, sent) = &self.fenced[i];
            let ended = sent.seq < seq
                && match cmd {
                    EngineCommand::Live { channel: c, event } => *c == channel && matches!(event.kind, EventKind::NoteOn { .. }) && released.contains(event.source, event.channel),
                    EngineCommand::LiveAt { channel: c, event, stream_frame } => {
                        *c == channel && *stream_frame <= now && matches!(event.kind, EventKind::NoteOn { .. }) && released.contains(event.source, event.channel)
                    }
                    _ => false,
                };
            if ended {
                self.fenced.remove(i);
            } else {
                i += 1;
            }
        }
    }

    /// Drop the timed attacks held for later that `release` (an all-notes-off or All Sound Off
    /// for `channel`, arrival `seq`, due at stream frame `due`) would have ended, when it is owed
    /// to the start of the next block instead of played at `due` (a full hold): those of its
    /// scope on that rack (and MIDI channel) that came before it and are due by `due`, which would
    /// otherwise start after it and sound on. Those due after `due` stay, as they would have.
    fn purge_pending_ended_by(&mut self, channel: rawdawg_types::ChannelId, release: &TimedEvent, seq: u64, due: u64) {
        let Some(released) = crate::note_stage::Released::by(release) else { return };
        self.pending_live
            .retain(|(c, e, at, s, _)| !(*c == channel && *s < seq && *at <= due && matches!(e.kind, EventKind::NoteOn { .. }) && released.contains(e.source, e.channel)));
    }

    /// Whether the command numbered `seq` was sent after a plan that is not installed yet.
    fn waits_for_plan(&self, seq: u64) -> bool {
        self.plans.peek_pending().is_some_and(|p| seq >= p.commands_before)
    }

    /// A command taken from the queue: one addressed to processors (a key, a parameter change)
    /// sent after a plan that is not installed yet waits for it in `fenced` (with every such
    /// command after it), so it reaches the graph that was current when it was sent; a key for a
    /// channel that plan adds plays on that channel. Transport, panic and settings commands are
    /// handled at once: a plan that cannot be installed yet never holds them back.
    fn take_command(&mut self, cmd: EngineCommand, sent: Sent) {
        if cmd.needs_graph() && (!self.fenced.is_empty() || self.waits_for_plan(sent.seq)) {
            if self.fenced.len() < self.fenced.capacity() {
                self.fenced.push_back((cmd, sent));
                return;
            }
            match cmd {
                // no room for a release of more than its sender's notes on its rack (an
                // all-notes-off, All Sound Off): owed to that rack instead, for the plan it was
                // sent for (it waits for it), and the keys waiting for that plan that it ends
                // never start (review 6378680775: a cancellation of its sender ended that
                // sender's notes only; which ones is decided when it plays,
                // `deliver_owed_pedal_lifts`). Not dropped, so its sender is not cancelled: what it sent
                // before waits for the plan as it was, its controllers (a Reset All Controllers
                // lifting a pedal the release leaves down) and releases included (review
                // 6381333743: the cancellation dropped its sender's reset)
                EngineCommand::Live { channel, event } | EngineCommand::LiveAt { channel, event, .. }
                    if matches!(event.kind, EventKind::AllNotesOff { .. } | EventKind::Control { cc: 120, .. }) =>
                {
                    let mut owed = event;
                    owed.frame = 0;
                    self.owe_pedal_lift(channel, owed, sent.seq);
                }
                // no room: dropped (counted), and a live event's source cancelled here, as a full
                // hold does: a release dropped here must not leave its note sounding (review
                // 6185093348), and its keys still waiting must not start after it. The release
                // reaches the processors playing now, which a carried-over plan takes along
                EngineCommand::Live { event, .. } | EngineCommand::LiveAt { event, .. } if !matches!(event.kind, EventKind::Param { .. }) => {
                    self.status.dropped_events.incr();
                    self.purge_fenced(Some(event.source));
                    self.cancel(Some(event.source));
                }
                _ => {
                    self.status.dropped_events.incr();
                    self.report(sent.receipt.then_some(sent.seq), false);
                }
            }
            return;
        }
        self.handle_command(cmd, sent);
    }

    /// Handle the waiting commands whose plan is installed now, oldest first (they came before
    /// everything still in the queue), at most `budget` of them.
    fn release_fenced(&mut self, mut budget: usize) {
        while budget > 0 && self.takes_command() {
            match self.fenced.front() {
                Some(&(_, sent)) if !self.waits_for_plan(sent.seq) => {}
                _ => break,
            }
            let Some((cmd, sent)) = self.fenced.pop_front() else { break };
            budget -= 1;
            self.handle_command(cmd, sent);
        }
    }

    /// End everything from `source` (all when `None`) on every channel: its events held for
    /// later blocks and those already staged in this one are dropped, so none of its notes can
    /// start after this, and its sounding notes are released. Bounded, no allocation.
    fn cancel(&mut self, source: Option<EventSource>) {
        self.purge_pending(source);
        // the staged releases the stage purge below drops leave the list with them (review
        // 6198378108: a release a panic of every source dropped still held input back)
        self.staged_releases.retain(|_| survives_cancel(&TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None }), source));
        if let Some(s) = source {
            self.fence_held_releases(s);
        }
        // a release of this source owed from the last block and staged here already (the
        // adversarial pass on review 6421210740): the purge drops it, and this one takes its
        // places, not the racks' own room, so it is never put off again
        let reowed = source.is_some() && self.stage.holds_cancel_of(source);
        self.stage.purge(source);
        // a pedal lift owed from an earlier block stays, as a release does (a Reset All
        // Controllers of the cancelled source as the pedal-up it owes, not a reset of the other
        // controllers after the cancellation)
        for (_, e, _) in self.owed_pedal_lifts.iter_mut() {
            if source.is_none_or(|s| s == e.source) && matches!(e.kind, EventKind::Control { cc: 121, .. }) {
                e.kind = EventKind::Control { cc: 64, value: 0.0 };
            }
        }
        self.owed_pedal_lifts.retain(|(_, e, _)| survives_cancel(e, source));
        self.echo.retain(|(_, e)| survives_cancel(e, source));
        // a panic of the whole graph first, in its own place on every rack (review 6365889652:
        // the schedule's releases could fill a stage before it, putting it off a block)
        if self.release(source, reowed) && source.is_none() {
            // the schedule lets go of every note it plays: each rack's note stage gives each
            // attack it passed its own release at the panic (N2, review 6355865288), and a
            // note-off of the schedule's after it would find no key there (N3)
            self.active.clear();
            self.releasing.clear();
            self.later_chokes = 0;
        } else if source.is_none() {
            // (not staged on every rack: the notes keep their own releases)
            self.release_all_scheduled();
        }
    }

    /// Stage the release of `source`'s notes (all when `None`) at the start of this block on
    /// every channel, and echo it to the recorder. When a channel's stage is full the release
    /// is owed instead, on every channel: staged in the next block (`owed`) in the places every
    /// stage keeps for it ([`OWED_RELEASE_RESERVE`]: whatever else fills the stage first, review
    /// 6421030421), with the source's later events waiting in the hold behind it
    /// (`place_live`). Never dropped, and never split across blocks: every rack takes it in the
    /// block it is echoed in, so a take keeps it where every rack played it (the adversarial
    /// pass on review 6420913777: one rack taking it a block before another let go of keys and
    /// lifted pedals there while the take heard it a block later). A panic of every source takes
    /// its own place ([`EventStage::push_panic`]). Returns whether it was staged.
    fn release(&mut self, source: Option<EventSource>, owed: bool) -> bool {
        let ev = match source {
            None => graph_panic(),
            Some(s) => TimedEvent::new(0, s, 0, EventKind::AllNotesOff { source }),
        };
        // the channels the stage has room for: one beyond it is staged nothing at all (counted
        // where its events are refused; issue #60), this release included, and counting it as
        // "full" owed the release again every block, for good, cutting every other channel's
        // notes each block (independent review of 6180048666; more racks than the stage)
        let racks = self.plan.channels.len().min(self.stage.events.len());
        // (the transport's, once a block, takes a place kept for it: [`TRANSPORT_RELEASE_RESERVE`])
        let reserved = owed || source == Some(EventSource::Transport);
        if !(0..racks).all(|ci| self.stage.takes_release(ci, source.is_none(), reserved)) {
            debug_assert!(!reserved, "an owed release, and the transport's, has its places on every rack");
            self.owe_release(source);
            return false;
        }
        for ci in 0..racks {
            let on_rack = if source.is_none() { self.stage.push_panic(ci, ev) } else { self.stage.push_cancel(ci, ev, reserved) };
            debug_assert!(on_rack, "the stage had room for the release");
            // (the transport's release, a command's or one owed, ends the schedule's notes on
            // that rack: they leave the pool with it, review 6382386841)
            if on_rack {
                self.note_staged_release(ci, &ev);
            }
        }
        match source {
            None => self.owed_releases.clear(),
            Some(_) => self.owed_releases.retain(|o| *o != source),
        }
        // (the transport's own is no live input: not recorded, as its owed pedal lifts are not;
        // a seek while recording sends it, review 6426295402)
        if source != Some(EventSource::Transport) {
            self.echo_event(ECHO_ALL_CHANNELS, ev);
        }
        true
    }

    /// Owe the release of `source` (every source when `None`). Never more than
    /// [`OWED_RELEASES`]: the callers take no input while the list is full
    /// ([`Self::takes_live_input`], [`Self::takes_command`]), and one input owes at most one release.
    fn owe_release(&mut self, source: Option<EventSource>) {
        if self.owed_releases.iter().any(|o| o.is_none() || *o == source) {
            return;
        }
        if source.is_none() {
            self.owed_releases.clear();
        }
        debug_assert!(self.owed_releases.len() < OWED_RELEASES, "input taken while the owed releases were full");
        if self.owed_releases.len() < OWED_RELEASES {
            self.owed_releases.push(source);
        } else {
            self.status.dropped_events.incr();
        }
    }

    /// Whether the engine can take another live input (direct or held) in this block: not
    /// within [`COMMAND_OWED_RESERVE`] of a full list of owed releases (it could owe one more).
    fn takes_live_input(&self) -> bool {
        self.owed_releases.len() < OWED_RELEASES - COMMAND_OWED_RESERVE
    }

    /// Whether the engine can take another command in this block: not while the list of owed
    /// releases is full (it could owe one more). Only commands fill the last
    /// [`COMMAND_OWED_RESERVE`] entries, and every block begins by staging owed releases in the
    /// places every stage keeps for them, so MIDI traffic cannot keep the commands waiting.
    fn takes_command(&self) -> bool {
        self.owed_releases.len() < OWED_RELEASES
    }

    /// Whether an event of `source` for `channel` waits for a release owed before it: its
    /// source's, or an all-notes-off or All Sound Off owed to its channel that ends its notes.
    fn owes_release(&self, source: EventSource, channel: rawdawg_types::ChannelId) -> bool {
        self.owed_releases.iter().any(|o| o.is_none_or(|s| s == source))
            || self.owed_pedal_lifts.iter().any(|(c, e, _)| {
                e.source == source || (*c == channel && (ends_every_sources_notes(&e.kind) || matches!(e.kind, EventKind::AllNotesOff { source: Some(s) } if s == source)))
            })
    }

    /// Owe a pedal lift (a sustain pedal-up or a Reset All Controllers), or a channel's
    /// all-notes-off, a full stage refused to `channel`, with its place in the command stream
    /// (`seq`): a held pedal must not keep its notes sounding, and a channel's release must end
    /// that channel's notes only (review 6186630301: owed as its source's release, it cut the
    /// source's notes on every other channel too). Beyond [`OWED_PEDAL_LIFTS`] the source's
    /// release is owed instead (it ends the notes the pedal holds, and the channel's).
    fn owe_pedal_lift(&mut self, channel: rawdawg_types::ChannelId, ev: TimedEvent, seq: u64) {
        if self.owed_pedal_lifts.len() < OWED_PEDAL_LIFTS {
            self.owed_pedal_lifts.push((channel, ev, seq));
        } else if let EventKind::AllNotesOff { source } = ev.kind {
            self.owe_release(source);
        } else if ends_every_sources_notes(&ev.kind) {
            // (All Sound Off ends every source's notes: a panic of the whole graph ends them)
            self.owe_release(None);
        } else {
            self.owe_release(Some(ev.source));
        }
    }

    /// Stage the pedal lifts (and channel releases) owed from the last block, at its start, in
    /// the order they were owed; one whose channel's stage is still full stays owed, one whose
    /// channel is gone is dropped (counted). One whose processor the project rebuilt since it
    /// was sent is dropped: the pedal and the voices it would end went with the old processor,
    /// and its source's later events waited behind it, so the new one holds none it should end.
    /// Call after [`Self::deliver_owed_releases`].
    fn deliver_owed_pedal_lifts(&mut self) {
        let mut keep = 0;
        for i in 0..self.owed_pedal_lifts.len() {
            let (channel, mut ev, seq) = self.owed_pedal_lifts[i];
            ev.frame = 0;
            // (a command's sent after a plan still to come waits for it: it ends the notes of the
            // graph that was current when it was sent, review 6378680775. Direct live input has no
            // place among the commands, and the schedule's is for the plan that plays)
            if ev.source != EventSource::Transport && seq != Sent::DIRECT.seq && self.waits_for_plan(seq) {
                self.owed_pedal_lifts[keep] = (channel, ev, seq);
                keep += 1;
                continue;
            }
            // (its plan is in: the attacks queued for it before the release that it ends, due by
            // the start of this block, never start; each block until it plays, as later ones
            // become due)
            if seq != Sent::DIRECT.seq && matches!(ev.kind, EventKind::AllNotesOff { .. } | EventKind::Control { cc: 120, .. }) {
                self.purge_fenced_ended_by(channel, &ev, seq);
            }
            match self.plan.channel_index(channel) {
                Some(ci) if seq < self.plan.releases_from(ci) => {}
                Some(ci) if self.stage.push(ci, ev) => {
                    // (the schedule's own is no live input: not recorded)
                    if ev.source != EventSource::Transport {
                        self.echo_event(ci, ev);
                    }
                    self.note_staged_release(ci, &ev);
                }
                Some(_) => {
                    self.owed_pedal_lifts[keep] = (channel, ev, seq);
                    keep += 1;
                }
                None => self.status.dropped_events.incr(),
            }
        }
        self.owed_pedal_lifts.truncate(keep);
    }

    /// Stage the releases owed from the last block, in the places every stage keeps for them
    /// ([`OWED_RELEASE_RESERVE`]): early in a block, before any input (only the schedule's owed
    /// note-offs go first, within the stage's capacity).
    fn deliver_owed_releases(&mut self) {
        let n = self.owed_releases.len();
        if n == 0 {
            return;
        }
        let mut owed = [None; OWED_RELEASES];
        owed[..n].copy_from_slice(&self.owed_releases);
        self.owed_releases.clear();
        for source in owed.into_iter().take(n) {
            // (a panic of every source staged here leaves the schedule's notes to the note
            // stages, as at the command)
            if self.release(source, true) && source.is_none() {
                self.active.clear();
                self.releasing.clear();
                self.later_chokes = 0;
            }
        }
    }

    /// Keep a staged live event for the recorder, whatever the recording state when it was
    /// staged: the block's state is known once all its commands were taken, and
    /// [`Self::send_echo`] decides then. Bounded; what does not fit is counted there, when the
    /// block records.
    fn echo_event(&mut self, channel: usize, ev: TimedEvent) {
        if self.echo.len() < self.echo.capacity() {
            self.echo.push((channel, ev));
        } else {
            self.echo_lost += 1;
        }
    }

    /// Send this block's echo to the recorder, with the project frames its events land on: only
    /// what is still staged once every input of the block was taken (a cancellation drops its
    /// source's events from both), and the releases cancellations staged. Called after
    /// [`Self::schedule_block`] scheduled the block's `frames`: an event's offset is mapped to a
    /// project frame through where the block's transport went (`block_map`, every loop wrap of
    /// the block included), so an event after a wrap lands inside the loop, not past its end;
    /// its clock is the block's first clock frame plus the offset. Called once the channels
    /// played the block: then what the arpeggiators' release messages did follows the events
    /// ([`Recorded::ArpRelease`]).
    fn send_echo(&mut self, frames: usize) {
        self.flush_record_end();
        // in the order the processors apply them, not the order they were staged in (review
        // 6177186418: a pedal pressed earlier in the block but staged later took the pedal
        // from the one that pressed it last)
        sort_echo(&mut self.echo, &mut self.echo_scratch);
        // one recording state for the whole block: the one its commands left
        if self.recording && self.playing {
            let block_clock = self.transport_clock - frames as i64;
            // an end still waiting for room goes first: nothing of a later recording overtakes
            // it; then the recording's start, before its first event
            if self.record_end.is_none()
                && !self.recording_open
                && self
                    .record
                    .push(Recorded::Start {
                        frame: self.block_map.frame_at(0),
                        clock: block_clock,
                        mode: self.mode,
                        revision: self.plan.revision,
                        latency: self.plan.output_latency,
                    })
                    .is_ok()
            {
                self.recording_open = true;
            }
            if self.recording_open {
                self.status.record_overflows.add(self.echo_lost as u64);
                // (what an arpeggiator's release log had no room for is lost to the take too)
                for c in &self.plan.channels {
                    self.status.record_overflows.add(c.processor.arpeggiator_releases_lost());
                }
                // with the events, in time order, what each arpeggiator's All Notes Off,
                // cancellations and panics did in this block, press by press, at its own frame:
                // published where it happened, whatever the message's echo (a cancellation one
                // rack took while another was full is echoed only when all took it; reviews
                // 6420769437, 6420913777). An entry goes after the events of its frame (its
                // message's echo first). A take keeps only live performers' notes. One merge of
                // the two, each in frame order (review 6426295402)
                collect_releases(&self.plan.channels, block_clock, &mut self.releases_scratch, &self.status.record_overflows);
                let mut next = 0usize;
                for i in 0..=self.echo.len() {
                    let before = self.echo.get(i).map_or(u32::MAX, |e| e.1.frame);
                    while let Some(&(frame, _, entry)) = self.releases_scratch.get(next)
                        && frame < before
                    {
                        if self.record.push(entry).is_err() {
                            self.status.record_overflows.incr();
                        }
                        next += 1;
                    }
                    let Some(&(_, ev)) = self.echo.get(i) else { break };
                    let at = ev.frame as usize;
                    let frame = self.block_map.frame_at(at);
                    if self.record.push(Recorded::Event(RecordedEvent { frame, clock: block_clock + at as i64, event: ev })).is_err() {
                        self.status.record_overflows.incr();
                    }
                }
            } else {
                // no room for the start (or an end still waits): the block is not recorded, nor what
                // its release messages did in the arpeggiators
                self.status.record_overflows.add((self.echo.len() + self.echo_lost) as u64);
                for c in &self.plan.channels {
                    let mut live = 0u64;
                    c.processor.arpeggiator_releases(&mut |r| live += u64::from(live_performer(r.press.source)));
                    self.status.record_overflows.add(live + c.processor.arpeggiator_releases_lost());
                }
            }
        }
        self.echo.clear();
        self.echo_lost = 0;
    }

    /// The offset a live event of `source` asked for at `requested`, moved after the source's
    /// previous event in this block; `None` when that is past the block's end.
    fn ordered_offset(&mut self, source: EventSource, requested: u32) -> Option<u32> {
        let slot = self.live_order[..self.live_order_len].iter().position(|(s, _)| *s == source);
        let last = match slot {
            Some(i) => Some(self.live_order[i].1),
            None => self.live_order_rest,
        };
        let offset = last.map_or(requested, |l| requested.max(l + 1));
        if offset as usize >= self.block_frames.max(1) {
            return None;
        }
        match slot {
            Some(i) => self.live_order[i].1 = offset,
            None if self.live_order_len < LIVE_ORDER_SOURCES => {
                self.live_order[self.live_order_len] = (source, offset);
                self.live_order_len += 1;
            }
            None => self.live_order_rest = Some(offset),
        }
        Some(offset)
    }

    /// Nothing more of `source` goes into this block: what it sent is put off to the next one, and what
    /// it sends after that must not overtake it.
    fn close_source(&mut self, source: EventSource) {
        let last = self.block_frames.max(1) as u32 - 1;
        match self.live_order[..self.live_order_len].iter().position(|(s, _)| *s == source) {
            Some(i) => self.live_order[i].1 = last,
            None if self.live_order_len < LIVE_ORDER_SOURCES => {
                self.live_order[self.live_order_len] = (source, last);
                self.live_order_len += 1;
            }
            None => self.live_order_rest = Some(last),
        }
    }

    /// The offset for a controller of `source` asked for at `asked`. Controllers of one instrument's
    /// MIDI channel take effect in the order of the frames they were asked for at, whichever source
    /// sent them, and those whose frame has passed in the order they came in. Where one was moved (its
    /// frame had passed, or its source had an event there already), those asked for after it follow
    /// it. (Events of one offset are sorted by source: one more where that would put it before.) The
    /// answer may be past the block's end: it is put off then, like what its source has no room for.
    fn after_moved_controls(&self, place: ControlPlace, source: EventSource, asked: u32) -> u32 {
        let before = self.moved_controls.iter().filter(|m| m.place == place).chain(&self.moved_rest).filter(|m| m.asked <= asked);
        before.map(|m| m.at.0 + u32::from(source < m.at.1)).fold(asked, u32::max)
    }

    /// A controller for `place`, asked for at `asked`, is staged at `at`.
    fn note_moved_control(&mut self, place: ControlPlace, asked: u32, at: (u32, EventSource)) {
        // (at the start of the block: its frame may have passed)
        if at.0 == asked && asked != 0 {
            return;
        }
        // one that this one stands for: whatever follows that follows this too
        self.moved_controls.retain(|m| m.place != place || m.asked < asked || m.at > at);
        if self.moved_controls.len() < MOVED_CONTROLS {
            self.moved_controls.push(MovedControl { place, asked, at });
        } else {
            let rest = self.moved_rest.get_or_insert(MovedControl { place, asked, at });
            (rest.asked, rest.at) = (rest.asked.min(asked), rest.at.max(at));
        }
    }

    /// `event`, asked for at `asked` in this block, plays in the next one. A controller there that was
    /// asked for after it, from any source, waits as well ([`Self::follows_put_off`]).
    fn put_off(&mut self, channel: rawdawg_types::ChannelId, event: TimedEvent, asked: u32, seq: u64, sent: Sent) {
        if matches!(event.kind, EventKind::Control { .. }) {
            let place = (channel, event.channel);
            if let Some((_, first)) = self.put_off_controls.iter_mut().find(|(p, _)| *p == place) {
                *first = asked.min(*first);
            } else if self.put_off_controls.len() < MOVED_CONTROLS {
                self.put_off_controls.push((place, asked));
            } else {
                self.put_off_rest = Some(self.put_off_rest.map_or(asked, |first| asked.min(first)));
            }
        }
        self.hold_live(channel, event, self.rendered + self.block_frames as u64, seq, sent);
    }

    /// Whether `event`, asked for at `asked`, comes after a controller for the same place that was put
    /// off to the next block. One asked for before that plays here, though it came in after it (review
    /// 6574112973: a pedal waited, and the key release after it did not). (All Sound Off and All Notes Off
    /// wait for nothing: they are releases.)
    fn follows_put_off(&self, channel: rawdawg_types::ChannelId, event: &TimedEvent, asked: u32) -> bool {
        let place = (channel, event.channel);
        let mut put_off = self.put_off_controls.iter().filter(|(p, _)| *p == place).map(|(_, first)| *first).chain(self.put_off_rest);
        matches!(event.kind, EventKind::Control { cc, .. } if !matches!(cc, 120 | 123)) && put_off.any(|first| first <= asked)
    }

    /// Recording stops here (Rec off, Stop, Pause; handled at the start of a block, so the
    /// clock is the end of the last block recorded): when a recording is open on the record
    /// queue, its `End` follows every event already sent. When the queue is full it waits
    /// ([`Self::flush_record_end`]), and nothing is queued before it.
    fn end_recording(&mut self) {
        if !self.recording_open {
            return; // nothing recorded since the last end (or ever): no take to end
        }
        self.recording_open = false;
        if self.record_end.is_none() {
            self.record_end = Some(self.transport_clock);
            self.status.pending_record_end.store(self.transport_clock, Ordering::Release);
        }
        self.flush_record_end();
    }

    /// Send the end of a recording that waits for room in the record queue. While it waits it
    /// is published ([`EngineStatus::pending_record_end`]): a stream retired before the next
    /// block still hands it over.
    fn flush_record_end(&mut self) {
        if let Some(clock) = self.record_end
            && self.record.push(Recorded::End { clock }).is_ok()
        {
            self.record_end = None;
            self.status.pending_record_end.store(NO_RECORD_END, Ordering::Release);
        }
    }

    /// Hold a live event for a later block, at its place by arrival: an event held a second
    /// time (it did not fit in its block) goes back before the later events of its source, not
    /// behind them. When the hold is full the event is dropped and its source cancelled here,
    /// at this point of its stream (both counted): playing it at once instead could put a
    /// release before the note it ends, which the hold still has.
    fn hold_live(&mut self, channel: rawdawg_types::ChannelId, event: TimedEvent, stream_frame: u64, seq: u64, sent: Sent) {
        if self.pending_live.len() < MAX_PENDING_LIVE {
            let at = self.pending_live.partition_point(|h| h.3 < seq);
            self.pending_live.insert(at, (channel, event, stream_frame, seq, sent));
        } else if matches!(event.kind, EventKind::AllNotesOff { .. } | EventKind::Control { cc: 120, .. }) {
            // a release of more than its sender's notes on its rack (an all-notes-off, All Sound
            // Off) is owed to that rack and MIDI channel instead, first in the next block: not
            // dropped, so its sender is not cancelled, which would end its notes on every rack
            // (review 6381624428; review 6366759220: All Sound Off was dropped). The attacks held
            // before it that it would have ended at its frame never start
            self.purge_pending_ended_by(channel, &event, seq, stream_frame);
            self.owe_pedal_lift(channel, event, sent.seq);
        } else {
            self.status.late_events.incr();
            self.status.dropped_events.incr();
            self.report(sent.report_for(&event), false);
            self.cancel(Some(event.source));
        }
    }

    /// The arrival number of a live event entering the engine now.
    fn next_seq(&mut self) -> u64 {
        self.live_seq += 1;
        self.live_seq
    }

    /// Deliver a live event to a channel's instrument at `offset` frames into this block (and
    /// echo it to the recorder). An event is dropped when the channel's processor was built
    /// from the project after it was sent; a parameter change is reported when its sender asked.
    fn place_live(&mut self, channel: rawdawg_types::ChannelId, event: TimedEvent, offset: u32, seq: u64, sent: Sent) {
        let param = matches!(event.kind, EventKind::Param { .. });
        // the source's release is owed (it did not fit in this block): what it sends after
        // waits for the next block, where the release comes first. A parameter change ends no
        // note: it does not wait (or a later change could overtake it); nor does an all-notes-
        // off, which is a release itself and, once admitted, cancels the waiting input it ends
        // (review 6198226783: a release for B waited behind one owed on A, in a full hold)
        let release = matches!(event.kind, EventKind::AllNotesOff { .. });
        if !param && !release && self.owes_release(event.source, channel) {
            return self.put_off(channel, event, offset, seq, sent);
        }
        // sent after its source's cancellation, which kept an older release of every source for
        // this channel (held for later or waiting for its plan): it plays once that release has
        // (which does not end it)
        if !param
            && !self.release_fences.is_empty()
            && let Some(due) = self.release_fence_due(channel, &event, seq, sent)
        {
            let next_block = self.rendered + self.block_frames as u64;
            return self.hold_live(channel, event, due.max(next_block), seq, sent);
        }
        let Some(ci) = self.plan.channel_index(channel) else {
            self.status.dropped_events.incr();
            self.report(sent.report_for(&event), false);
            return;
        };
        // sent to a processor the project rebuilt (or replaced) since: it reaches the graph that
        // was current when it was sent or nothing (review 6185093348). The new processor has
        // the parameter's state, a key would start an old note on it, and a release or pedal
        // lift has no voice there to end (the old processor took its voices when it was retired)
        // (a release by the boundary of the releases the instrument takes: a synth that took its
        // predecessor's held keys takes their releases and pedal lifts queued before it, review
        // 6404702383. An attack queued for the old preset never reaches the new one, review
        // 6404863106)
        let boundary = if ends_notes(&event.kind) { self.plan.releases_from(ci) } else { self.plan.built_at(ci) };
        if sent.seq < boundary {
            self.report(sent.report_for(&event), false);
            return;
        }
        if param {
            if let Some(ev) = self.stage_param(ci, event, offset, sent) {
                self.echo_event(ci, ev);
            }
            return;
        }
        // after the source's previous event in this block, and a controller after those before it, or
        // in the next block when there is no room for that
        if self.follows_put_off(channel, &event, offset) {
            self.close_source(event.source);
            return self.put_off(channel, event, offset, seq, sent);
        }
        let place = matches!(event.kind, EventKind::Control { .. }).then_some((channel, event.channel));
        let asked = offset;
        let after = place.map_or(asked, |place| self.after_moved_controls(place, event.source, asked));
        let Some(offset) = self.ordered_offset(event.source, after) else {
            self.close_source(event.source);
            return self.put_off(channel, event, offset, seq, sent);
        };
        if let Some(place) = place {
            self.note_moved_control(place, asked, (offset, event.source));
        }
        let mut ev = event;
        ev.frame = offset;
        // an all-notes-off (or a reset) also cancels the notes of its source (every source) sent
        // to its channel before it: those still waiting for a later block, or they would start
        // after it, and those staged earlier in this block (the release sorts to the block
        // start, so a staged note-on would sound after it). Only once it is admitted, and only
        // there: staged (its room counted after the notes it cancels there, review 6186630301),
        // or for an all-notes-off with no room, owed to its channel (never dropped). A reset with
        // no room is dropped and changes nothing (reviews 6185392784, 6186277358). A panic of
        // the whole graph is a command of its own
        let fits = match ev.kind {
            EventKind::AllNotesOff { source } => self.stage.has_room_after_purge(ci, source),
            _ => self.stage.has_room(ci),
        };
        match ev.kind {
            EventKind::AllNotesOff { source } => {
                self.purge_pending_before(channel, source, seq);
                if fits {
                    self.stage.purge_channel(ci, source);
                    // (the releases of every source it drops there leave the list too)
                    if source.is_none() {
                        self.staged_releases.retain(|(c, ..)| *c != channel);
                    }
                    self.echo.retain(|(c, e)| *c != ci || survives_cancel(e, source));
                }
            }
            EventKind::Reset if fits => self.purge_pending_before(channel, None, seq),
            _ => {}
        }
        let staged = self.stage.push(ci, ev);
        self.report(sent.report_for(&event), staged);
        if staged {
            self.echo_event(ci, ev);
            self.note_staged_release(ci, &ev);
            // (kept for this block: a cancellation in it, and the fences, look it up)
            if ends_every_sources_notes(&ev.kind) {
                if self.staged_releases.len() < self.staged_releases.capacity() {
                    self.staged_releases.push((channel, sent, seq));
                } else {
                    self.status.dropped_events.incr();
                }
            }
            return;
        }
        self.status.dropped_events.incr();
        // a release that does not fit must not leave its note sounding: the source's release
        // is owed to the next block instead (all of its notes end there). All Notes Off
        // (CC 123) is a release too, a note off for each note of its channel (MIDI 1.0)
        match ev.kind {
            EventKind::NoteOff { .. } | EventKind::NoteChoke { .. } | EventKind::Control { cc: 123, .. } => self.owe_release(Some(ev.source)),
            // a hold pedal's lift (sustain, sostenuto, hold 2: the note stage's `HOLD_PEDALS`)
            // that does not fit must not leave the pedal holding its notes: owed to its channel,
            // first in the next block (reviews 6163823108, 6365889652)
            kind if crate::note_stage::lifts_hold_pedal(&kind) => self.owe_pedal_lift(channel, ev, sent.seq),
            EventKind::Control { cc: 121, .. } => self.owe_pedal_lift(channel, ev, sent.seq),
            // an all-notes-off ends its channel's notes: owed to that channel (review
            // 6186630301); All Sound Off too, every source's on its MIDI channel there (review
            // 6366759220: it was dropped)
            EventKind::AllNotesOff { .. } | EventKind::Control { cc: 120, .. } => self.owe_pedal_lift(channel, ev, sent.seq),
            _ => {}
        }
    }

    /// Stage a parameter change on `slot` at `offset` frames into this block: 0 for one to
    /// apply at once (from the UI, a mapped controller, a retry), its frame for a timed one.
    /// The changes of a block reach the processor in the order the engine took them: those at
    /// one frame keep it through the stable sort, and none is moved after its source's other
    /// events, so an older change never lands after a newer one (review 6185093348: a mouse
    /// change moved to frame 1 overtook a mapped controller's at frame 0). The sort orders the
    /// events of one frame by source and MIDI channel before their arrival, so every change is
    /// staged as [`LIVE_PARAM_SOURCE`] on MIDI channel 0: changes of one parameter from any
    /// sender compare equal (review 6185392784: a device's change sorted after a later
    /// `Param`). Counted when the stage is full, reported when its sender asked; returns the
    /// staged event.
    fn stage_param(&mut self, slot: usize, mut ev: TimedEvent, offset: u32, sent: Sent) -> Option<TimedEvent> {
        ev.frame = offset;
        ev.source = LIVE_PARAM_SOURCE;
        ev.channel = 0;
        let staged = self.stage.push(slot, ev);
        if !staged {
            self.status.dropped_events.incr();
        }
        self.report(sent.report_for(&ev), staged);
        staged.then_some(ev)
    }

    /// A live event due at `stream_frame`: inside this block at its frame, held when it is due
    /// later, played at once and counted as late when its frame has passed.
    fn place_timed(&mut self, channel: rawdawg_types::ChannelId, event: TimedEvent, stream_frame: u64, sent: Sent) {
        let start = self.rendered;
        let seq = self.next_seq();
        if stream_frame < start {
            // already past: as soon as possible, and counted
            self.status.late_events.incr();
            self.place_live(channel, event, 0, seq, sent);
        } else if stream_frame < start + self.block_frames as u64 {
            self.place_live(channel, event, (stream_frame - start) as u32, seq, sent);
        } else {
            // held with its place in the command stream: checked against the processor, and
            // reported, when it plays
            self.hold_live(channel, event, stream_frame, seq, sent);
        }
    }

    fn handle_command(&mut self, cmd: EngineCommand, sent: Sent) {
        match cmd {
            EngineCommand::Play => {
                if !self.playing {
                    self.playing = true;
                    self.reseek_cursor();
                }
            }
            EngineCommand::Stop => {
                self.end_recording();
                // a count-in under way is stopped too: it would start playing (and recording)
                self.count_in_left = 0;
                self.playing = false;
                self.pending_stop_release = true;
                self.position = 0;
                self.jumps = self.jumps.wrapping_add(1);
                self.reseek_cursor();
            }
            EngineCommand::Pause => {
                self.end_recording();
                self.count_in_left = 0;
                self.playing = false;
                self.pending_stop_release = true;
            }
            EngineCommand::SeekTick(t) => {
                // the playhead moves now, in command order: a Stop after it returns to the start,
                // a count-in after it is timed at the new position. Only the release of the
                // scheduled notes waits for the end of the commands, as for Stop
                self.position = self.plan.tempo_for(self.mode).tick_to_frame(rawdawg_types::units::Tick(t.max(0)), self.sample_rate);
                self.jumps = self.jumps.wrapping_add(1);
                self.pending_stop_release = true;
                self.reseek_cursor();
            }
            EngineCommand::SetMode(m) => {
                if m != self.mode {
                    // the playhead keeps its tick: the modes convert ticks and frames with their
                    // own tempo maps (Plan::tempo_for)
                    let tick = rawdawg_types::units::Tick(self.current_tick());
                    self.mode = m;
                    self.position = self.plan.tempo_for(m).tick_to_frame(tick, self.sample_rate);
                    self.jumps = self.jumps.wrapping_add(1);
                    self.publish_tempo();
                    self.pending_stop_release = true;
                    self.reseek_cursor();
                }
            }
            EngineCommand::SetLoopEnabled(b) => self.loop_enabled_override = Some(b),
            EngineCommand::Param { instance, id, value } => {
                let ev = TimedEvent::new(0, LIVE_PARAM_SOURCE, 0, EventKind::Param { id, value });
                match self.plan.slot_of(instance) {
                    // in order with the UI's live parameter events (one rule for every change)
                    Some(slot) if sent.seq >= self.plan.built_at(slot) => {
                        self.stage_param(slot, ev, 0, sent);
                    }
                    // a processor built from the project after this was sent already has its state
                    Some(_) => self.report(sent.report_for(&ev), false),
                    None => {
                        self.status.dropped_events.incr();
                        self.report(sent.report_for(&ev), false);
                    }
                }
            }
            EngineCommand::SetRecording(b) => {
                if !b {
                    self.end_recording();
                }
                self.recording = b;
                self.status.recording.store(b, Ordering::Relaxed);
            }
            EngineCommand::PlayWithCountInBars { bars } => {
                // the bars of the meter where playback will start, as the ruler shows it there
                self.enter_loop();
                let meter = self.plan.meter.meter_at(rawdawg_types::units::Tick(self.current_tick()));
                self.handle_command(EngineCommand::PlayWithCountIn { beats: bars.saturating_mul(u32::from(meter.numerator)) }, sent);
            }
            EngineCommand::PlayWithCountIn { beats } => {
                if !self.playing && self.count_in_left <= 0 {
                    self.enter_loop();
                    let tick = rawdawg_types::units::Tick(self.current_tick());
                    let beat_ticks = self.plan.meter.meter_at(tick).beat_ticks();
                    let f0 = self.plan.tempo_for(self.mode).tick_to_frame(tick, self.sample_rate);
                    let f1 = self.plan.tempo_for(self.mode).tick_to_frame(rawdawg_types::units::Tick(tick.0 + beat_ticks.0), self.sample_rate);
                    self.count_in_beat_frames = (f1 - f0).max(1);
                    self.count_in_total = self.count_in_beat_frames * i64::from(beats.min(64));
                    self.count_in_left = self.count_in_total;
                    if beats == 0 {
                        self.playing = true;
                        self.reseek_cursor();
                    }
                }
            }
            EngineCommand::Live { channel, event } => {
                let seq = self.next_seq();
                self.place_live(channel, event, 0, seq, sent)
            }
            EngineCommand::LiveAt { channel, event, stream_frame } => self.place_timed(channel, event, stream_frame, sent),
            // the keys of that source still waiting for their plan were sent before it: ended too
            EngineCommand::Panic { source } => {
                self.purge_fenced(source);
                self.cancel(source);
            }
            // each number applies once: a second copy would cut the live input sent after it
            EngineCommand::GlobalPanic(PanicEpoch(epoch)) if epoch > self.epoch_seen => {
                self.purge_fenced(None);
                self.cancel(None);
                self.epoch_seen = epoch;
            }
            EngineCommand::GlobalPanic(_) => {}
            EngineCommand::SetMasterProtection(b) => self.plan.master_protection = b,
            EngineCommand::SetMonitor(target) => {
                self.monitor_target = target;
                if target.is_none() {
                    self.monitor_ring.clear();
                }
            }
            EngineCommand::PreviewSample { asset, gain } => {
                // replacing drops our clone only (the sender still holds one): no deallocation
                self.preview = Some((asset, 0.0, gain));
                self.status.preview_active.store(true, Ordering::Relaxed);
            }
            EngineCommand::StopPreview => {
                self.preview = None;
                self.status.preview_active.store(false, Ordering::Relaxed);
            }
            EngineCommand::SetMetronome(b) => {
                self.metronome_enabled = b;
                self.status.metronome.store(b, Ordering::Relaxed);
            }
        }
    }

    /// The id of the next scheduled attack. It comes back only after 2^24 later attacks, the room
    /// a source's notes have in a hosted plugin's note ids (`host_note_id`).
    fn attack_id(&mut self) -> u32 {
        let id = self.attack_serial;
        self.attack_serial = (self.attack_serial + 1) & 0x00FF_FFFF;
        id
    }

    /// Stage a recorded release action at `at` (All Sound Off, CC 120: every source's notes on
    /// its MIDI channel; All Notes Off, CC 123: the transport's there), so not a controller a
    /// restore brings back nor one the recorded controllers' quarter of the stage may refuse. It
    /// takes any room in its rack's stage, and with none it is owed to the rack, first in the next
    /// block, never dropped (review 6378680775: refused for the quarter, the restore had nothing
    /// to restore, and every key on its MIDI channel sounded on; review 6381624428: the same for
    /// CC 123). An owed one goes with the instrument it was for: a plan that replaces it drops
    /// the debt (`move_scheduled`).
    fn stage_scheduled_release(&mut self, c: crate::schedule::ScheduledController, at: u32) {
        let ci = usize::from(c.channel_index);
        let ev = c.event(at);
        if self.stage.push(ci, ev) {
            self.note_staged_release(ci, &ev);
            return;
        }
        self.status.dropped_events.incr();
        let Some(channel) = self.plan.channels.get(ci).map(|ch| ch.id) else { return };
        let mut owed = ev;
        owed.frame = 0;
        // one owed for a rack and MIDI channel is enough (each ends the same notes, at the same
        // place); as a command applied now, so a plan rebuilding the rack drops it with the notes
        if !self.owed_pedal_lifts.iter().any(|(c, e, _)| *c == channel && *e == owed) {
            self.owe_pedal_lift(channel, owed, self.commands_applied);
        }
    }

    /// The recorded release actions (CC 120, CC 123) in `controllers[from..to]` that a block
    /// skips past its controller budget, staged at their frames all the same
    /// ([`Self::stage_scheduled_release`]): at most [`OWED_PEDAL_LIFTS`] of them; past it a panic
    /// of the whole graph is owed (it ends what they end, and more). Bounded by that, not by the
    /// skipped span.
    fn stage_skipped_releases(&mut self, from: usize, to: usize, start: i64, end: i64, block_offset: usize) {
        let lo = self.schedule().release_actions.partition_point(|&i| (i as usize) < from);
        let hi = self.schedule().release_actions.partition_point(|&i| (i as usize) < to);
        for (n, j) in (lo..hi).enumerate() {
            if n >= OWED_PEDAL_LIFTS {
                self.owe_release(None);
                return;
            }
            let c = self.schedule().controllers[self.schedule().release_actions[j] as usize];
            if c.frame < start || c.frame >= end {
                continue;
            }
            self.stage_scheduled_release(c, (c.frame - start) as u32 + block_offset as u32);
        }
    }

    /// A release of several keys was staged on channel `ci`: an all-notes-off ([`Self::note_panic`])
    /// or All Sound Off (CC 120), which ends every source's notes on its MIDI channel there, the
    /// transport's included (review 6378680775: the schedule kept the notes it ended, their places
    /// taken until their own ends).
    fn note_staged_release(&mut self, ci: usize, ev: &TimedEvent) {
        if let Some(released) = crate::note_stage::Released::by(ev) {
            self.note_panic(ci, released, ev);
        }
    }

    /// A release of all of some keys (`released`, [`crate::note_stage::Released`]) was staged on
    /// channel `ci`: when it ends some of the transport's notes, the channel is looked at once the
    /// block's events are final ([`Self::retire_panicked`]). A later purge may still take it
    /// away, so nothing is decided here (review 6360404367).
    fn note_panic(&mut self, ci: usize, released: crate::note_stage::Released, ev: &TimedEvent) {
        let frame = ev.frame;
        let Some(cut) = cut_code(released, ev) else { return };
        self.stage.note_release(ci);
        if !self.release_frames.contains(&frame) && self.release_frames.len() < self.release_frames.capacity() {
            self.release_frames.push(frame);
        }
        // (staged while the schedule plays, once its admission has indexed the block's releases:
        // final, as nothing purges the stage then)
        if self.cuts_indexed && self.cuts.len() < self.cuts.capacity() {
            self.cuts.push((ci as u16, cut, frame));
        }
    }

    /// Once the block's events are final (after the schedule): on each channel that a panic of
    /// the transport's notes was staged on and still is, the channel's note stage gives every
    /// scheduled note attacked before the latest such panic its release there (N2), so the
    /// schedule lets go of those notes now, not at their ends: their places in the pool (and in
    /// `releasing`) are free for other notes from the next block on (review 6359260330). A note
    /// released before the panic got its own release where it was due (it is no longer kept), a
    /// note-off staged after it finds no key (N3), and a note attacked at or after it plays on,
    /// its release kept (review 6360404367). Bounded: the channels noted, each stage's events
    /// once.
    ///
    /// All Sound Off (CC 120) counts as such a panic for its MIDI channel only: the note stage
    /// gives up every key of that MIDI channel at it, the schedule's included, and the notes of the
    /// rack's other MIDI channels keep their releases (review 6378680775). So does the transport's
    /// own All Notes Off (CC 123, recorded in a take), for the transport's keys on its MIDI
    /// channel (review 6381624428): each release ends what [`crate::note_stage::Released`] says,
    /// here as in the note stage.
    fn retire_panicked(&mut self) {
        // (from the stage itself: every release still staged, past the admission's index too)
        self.clear_cuts();
        for i in 0..self.stage.released.len() {
            let ci = usize::from(self.stage.released[i]);
            for j in 0..self.stage.staged_len(ci) {
                let e = self.stage.staged_at(ci, j);
                if let Some(cut) = crate::note_stage::Released::by(&e).and_then(|r| cut_code(r, &e)) {
                    mark_cut(&mut self.stage.cut[ci], cut, e.frame);
                }
            }
        }
        self.retire_cut();
    }

    /// [`Self::retire_panicked`] for the panics staged at block frames up to `limit`, for the
    /// schedule's admission of an attack at `limit` (review 6379441534: a panic earlier in the
    /// block freed its notes' places only from the next block on, so an attack later in it found
    /// the pool full and was refused). A panic after `limit` frees nothing yet: the notes it ends
    /// still sound at `limit`. Bounded (review 6381624428: each call scanned every noted rack's
    /// stage and walked the pool once per rack): the block's releases are indexed once, when the
    /// schedule first needs them (nothing purges the stage while it plays), at most
    /// [`BLOCK_RELEASE_CUTS`]; a call reads that index into the per-rack table and walks the pool
    /// once. A release past the index frees its places at the end of the block.
    fn retire_panicked_through(&mut self, limit: u32) {
        if !self.cuts_indexed {
            self.cuts_indexed = true;
            'racks: for i in 0..self.stage.released.len() {
                let ci = usize::from(self.stage.released[i]);
                for j in 0..self.stage.staged_len(ci) {
                    let e = self.stage.staged_at(ci, j);
                    if let Some(cut) = crate::note_stage::Released::by(&e).and_then(|r| cut_code(r, &e)) {
                        if self.cuts.len() == self.cuts.capacity() {
                            break 'racks;
                        }
                        self.cuts.push((ci as u16, cut, e.frame));
                    }
                }
            }
        }
        self.clear_cuts();
        for &(ci, cut, frame) in &self.cuts {
            if frame <= limit {
                mark_cut(&mut self.stage.cut[usize::from(ci)], cut, frame);
            }
        }
        self.retire_cut();
    }

    /// Empty the release table of every rack noted in the block.
    fn clear_cuts(&mut self) {
        for i in 0..self.stage.released.len() {
            let ci = usize::from(self.stage.released[i]);
            self.stage.cut[ci] = [None; CUTS];
        }
    }

    /// Let go of every scheduled note attacked before the latest release of the transport's
    /// notes on its rack (whole rack, or its MIDI channel) in the release table: one walk of the
    /// pool, each note looked up in its rack's entry. A note that owes a choke (a recorded one)
    /// keeps it, to its time: the release ended its key as a key-up does, and an arpeggiator may
    /// keep the key (under the pedal after All Notes Off, review 6406164792), or the instrument
    /// never got the release (a hosted plugin is told no source's cancellation, and one that
    /// takes CLAP notes no All Sound Off, review 6415184228), or a release tail still sounds
    /// (a panic, a cancellation). Only the choke stops it then. All Sound Off or a reset reaching
    /// a native instrument, which silences every note it reaches itself, lets go of the note,
    /// choke and all: its place is free (review 6415820971).
    fn retire_cut(&mut self) {
        let (rendered, stage, channels) = (self.rendered, &self.stage, &self.plan.channels);
        let keep = |n: &mut ScheduledNote| {
            let ci = usize::from(n.channel_index);
            if !stage.noted.get(ci).copied().unwrap_or(false) {
                return true;
            }
            let cut = &stage.cut[ci];
            let m = usize::from(n.midi_channel & 15);
            let before = |at: Option<u32>| at.is_some_and(|at| n.attacked < rendered + u64::from(at));
            if !before(cut[16].max(cut[m])) {
                return true;
            }
            // a release that silences every note it reaches in the rack's instrument: nothing is
            // owed
            if before(cut[17 + 16].max(cut[17 + m])) && channels.get(ci).is_some_and(|c| c.processor.silences_at_hard_releases()) {
                return false;
            }
            // its key has had its release there: only a choke is still owed
            let after = match n.owes {
                Owes::Choke | Owes::Unlatch => Some((n.off_frame, n.owes)),
                other => other.later(),
            };
            match after {
                Some((at, owes)) => {
                    *n = ScheduledNote { off_frame: at, owes, ..*n };
                    true
                }
                None => false,
            }
        };
        self.active.retain_mut(keep);
        self.releasing.retain_mut(keep);
        self.recount_later_chokes();
    }

    /// Let go of the scheduled notes whose attack a rack's ledger refused (it was full: their
    /// release goes nowhere, N3), before the releases put off are retried and before the
    /// schedule's admission looks for places (a refused note's release, retried, took a stage
    /// place a later attack needed: review 6382623717). Call after the plan migration: one walk of
    /// the pool, only after a block with such a refusal (review 6382386841: the refused notes kept
    /// their places to their ends, so a rack past its 512 keys left the whole pool full, and
    /// other racks' notes were refused). A note whose refusal is past what a stage remembers
    /// ([`crate::note_stage::REFUSED_TRANSPORT_IDS`] a block) keeps its place to its end.
    fn retire_refused(&mut self) {
        let mut any = false;
        for ch in self.plan.channels.iter_mut() {
            any |= ch.notes.sort_refused_transport();
        }
        if !any {
            return;
        }
        let channels = &self.plan.channels;
        let kept = |n: &ScheduledNote| !channels.get(usize::from(n.channel_index)).is_some_and(|c| c.notes.refused_transport_attack(n.id));
        self.active.retain(kept);
        self.releasing.retain(kept);
        self.recount_later_chokes();
        for ch in self.plan.channels.iter_mut() {
            ch.notes.forget_refused_transport();
        }
    }

    fn release_all_scheduled(&mut self) {
        // note-offs for every active scheduled note at frame 0
        while let Some(n) = self.active.pop() {
            self.release_scheduled(n, 0);
        }
        self.later_chokes = 0;
    }

    /// Count the notes in `active` that owe a later choke ([`Self::later_chokes`]).
    fn recount_later_chokes(&mut self) {
        self.later_chokes = self.active.iter().filter(|n| n.owes.later().is_some()).count();
    }

    /// A scheduled note reached its end at `at`, in the span of project frames `span` that starts
    /// at block offset `offset`: it gets what it owes there ([`Owes`]), and one choked after its
    /// end gets its choke in this span when it falls there, or is kept to it (review 6405732212).
    fn end_scheduled(&mut self, n: ScheduledNote, at: u32, span: std::ops::Range<i64>, offset: usize) {
        let later = n.owes.later();
        self.release_scheduled(ScheduledNote { owes: if later.is_some() { Owes::Release } else { n.owes }, ..n }, at);
        if let Some((choke, then)) = later {
            if choke < span.end {
                let choke_at = ((choke - span.start).max(0) as u32 + offset as u32).max(at);
                self.release_scheduled(ScheduledNote { owes: then, ..n }, choke_at);
            } else if self.active.len() < self.active.capacity() {
                self.active.push(ScheduledNote { off_frame: choke, owes: then, ..n });
            } else {
                // (no place to keep it: the choke is lost, counted)
                self.status.dropped_events.incr();
            }
        }
    }

    /// Stage what a scheduled note owes at `at`: its release, or its choke, or both when the
    /// schedule ends it early (a stop, a seek, the loop's end) before its key-up and a choke
    /// that was to come after it: the choke comes with the key-up then, or a hosted plugin's
    /// arpeggio, told no stop, would play on (review 6415184228's adversarial pass). When its
    /// channel's stage is full the note is kept (`releasing`) with what it still owes, staged
    /// first in the next block, where the stage is still empty: a transport note is never left
    /// sounding for lack of room.
    fn release_scheduled(&mut self, n: ScheduledNote, at: u32) {
        let Some(n) = self.stage_owed(n, at) else { return };
        if self.releasing.len() < self.releasing.capacity() {
            self.releasing.push(n);
        } else {
            self.status.dropped_events.incr();
        }
    }

    /// Stage the releases kept from the last block. Call first in a block.
    fn retry_scheduled_releases(&mut self) {
        let mut keep = 0;
        for i in 0..self.releasing.len() {
            if let Some(n) = self.stage_owed(self.releasing[i], 0) {
                self.releasing[keep] = n;
                keep += 1;
            }
        }
        self.releasing.truncate(keep);
    }

    /// Stage every end `n` owes at `at` ([`Self::release_scheduled`]); what the stage had no
    /// room for, if any.
    fn stage_owed(&mut self, n: ScheduledNote, at: u32) -> Option<ScheduledNote> {
        let ci = n.channel_index as usize;
        let n = if let Some((_, then)) = n.owes.later() {
            if !self.stage.push(ci, ScheduledNote { owes: Owes::Release, ..n }.end_event(at)) {
                return Some(n);
            }
            ScheduledNote { owes: then, ..n }
        } else {
            n
        };
        (!self.stage.push(ci, n.end_event(at))).then_some(n)
    }

    /// Schedule transport note events for `[self.position, self.position + frames)`.
    /// Handles loop wrap inside the block (notes crossing the end are truncated).
    fn schedule_block(&mut self, frames: usize) {
        self.span_count = 0;
        self.ctrl_budget = MAX_CONTROLLERS_PER_BLOCK;
        self.ctrl_chased = false;
        self.param_chase_budget = MAX_RESTORED_PARAMS_PER_BLOCK;
        // a block the transport does not play (stopped, counting in) plays no span: its start is
        // the playhead, but nothing of the song sounds in it (the metronome clicks none of its
        // beats, also when a count-in ends inside it and playback starts with the next block)
        self.block_map = BlockMap { first_start: self.position, first_len: if self.playing { frames } else { 0 }, loop_start: 0, loop_len: 0 };
        if !self.playing {
            return;
        }
        self.transport_clock += frames as i64;
        let mut block_offset = 0usize;
        let mut remaining = frames;
        while remaining > 0 {
            let loop_on = self.loop_enabled();
            let sched_end = self.schedule().loop_end_frame;
            let span_end = if loop_on && self.position < sched_end { (sched_end - self.position).min(remaining as i64) as usize } else { remaining };
            let start = self.position;
            let end = start + span_end as i64;
            // note-offs of active notes within the span
            let mut i = 0;
            while i < self.active.len() {
                let n = self.active[i];
                if n.off_frame < end {
                    let off_at = (n.off_frame - start).max(0) as u32 + block_offset as u32;
                    self.active.swap_remove(i);
                    if n.owes.later().is_some() {
                        self.later_chokes -= 1;
                    }
                    self.end_scheduled(n, off_at, start..end, block_offset);
                } else {
                    i += 1;
                }
            }
            // automation chase: the latest value of each parameter before the playhead
            if self.chase_params {
                self.restore_params(block_offset);
            }
            // recorded controllers: the latest of each (channel, CC / bend / pressure) before the
            // playhead, so a bend held there is in place when playback starts, seeks or loops
            // back. One binary search per controller in the schedule's index (at most
            // MAX_CHASED_CONTROLLERS of them), however long the recording before it; within the
            // block's controller budget, the rest in the next block. One with none before it
            // keeps its value
            if self.ctrl_chase && !self.ctrl_chased {
                self.ctrl_chase = false;
                self.ctrl_chased = true;
                self.chase_reads = 0;
                // the latest of each key before the playhead (its position in the schedule, or
                // none), by key: the keys are sorted, so a key's list is found by binary search
                let n_keys = self.schedule().controller_chase.len();
                let mut latest = [u32::MAX; crate::schedule::MAX_CHASED_CONTROLLERS];
                for (k, slot) in latest.iter_mut().enumerate().take(n_keys) {
                    let mut reads = 0usize;
                    let list = &self.schedule().controller_chase[k];
                    let n = partition_point_counted(list, |ix| (ix as usize) < self.ctrl_cursor, &mut reads);
                    if n > 0 {
                        *slot = list[n - 1];
                    }
                    self.chase_reads += reads;
                }
                // the state they leave, one write per controller still to restore (`chase_pending`:
                // all of them after a seek, a loop or a skip, and any whose value due in a block
                // found no room): a value, or its default when a reset of all controllers on its
                // channel came after it; a reset writes the defaults of what it covers that has no
                // value of its own here; the reset itself is never sent (its pedal-up would
                // release notes a later pedal-down holds). Within the restore's quarter of each
                // channel's stage and MAX_CHASED_CONTROLLERS writes a block, each a few binary
                // searches; what does not fit stays to restore at the next block (worked out
                // afresh there), a reset from the default it stopped at, so a restore always gets
                // further
                // A controller whose rack (channel) has no room left this block stays pending and the
                // others go on: one busy rack never holds back another's restore. Only the block's
                // write cap ends the walk
                let mut writes = 0usize;
                'keys: for step in 0..n_keys {
                    // from where the last restore stopped at the block's cap, round: a controller
                    // pending again and again early in the order never holds back the later ones
                    let k = (self.chase_start + step) % n_keys;
                    if self.chase_pending[k / 64] & (1 << (k % 64)) == 0 {
                        continue;
                    }
                    let sustain = |c: &crate::schedule::ScheduledController| matches!(c.kind, rawdawg_project::ControllerKind::Cc { cc: 64, .. });
                    let keep_pedal = self.chase_keep_pedal[k / 64] & (1 << (k % 64)) != 0;
                    if latest[k] != u32::MAX {
                        let c = self.schedule().controllers[latest[k] as usize];
                        if keep_pedal && sustain(&c) {
                            // a plan swap's restore leaves the pedal as it is
                        } else if c.is_controller_reset() {
                            let skip = usize::from(self.chase_from[k]);
                            for (n, d) in c.reset_writes().into_iter().enumerate().skip(skip) {
                                // a controller set after the reset keeps its value; one set before it
                                // takes the default, written by its own restore when that is
                                // pending, else here (a refused reset restored on its own)
                                let own = self
                                    .schedule()
                                    .controller_chase_keys
                                    .binary_search(&d.key())
                                    .ok()
                                    .is_some_and(|j| latest[j] != u32::MAX && (latest[j] > latest[k] || self.chase_pending[j / 64] & (1 << (j % 64)) != 0));
                                if !own && !(keep_pedal && sustain(&d)) {
                                    match self.stage_restored(d, block_offset, &mut writes) {
                                        Restored::Written => {}
                                        Restored::NoRoom => {
                                            // this reset goes on from this default when its rack has room
                                            self.chase_from[k] = n as u8;
                                            continue 'keys;
                                        }
                                        Restored::BlockFull => {
                                            self.chase_from[k] = n as u8;
                                            self.chase_start = k;
                                            break 'keys;
                                        }
                                    }
                                }
                            }
                        } else {
                            let reset_key = (c.channel_index, c.midi_channel, 121);
                            let reset_after = c.reset_default().is_some()
                                && self.schedule().controller_chase_keys.binary_search(&reset_key).ok().is_some_and(|j| latest[j] != u32::MAX && latest[j] > latest[k]);
                            let c = if reset_after { c.reset_default().unwrap_or(c) } else { c };
                            match self.stage_restored(c, block_offset, &mut writes) {
                                Restored::Written => {}
                                Restored::NoRoom => continue 'keys,
                                Restored::BlockFull => {
                                    self.chase_start = k;
                                    break 'keys;
                                }
                            }
                        }
                    }
                    self.chase_pending[k / 64] &= !(1 << (k % 64));
                    self.chase_keep_pedal[k / 64] &= !(1 << (k % 64));
                    self.chase_from[k] = 0;
                }
                self.ctrl_chase = self.chase_pending.iter().any(|w| *w != 0);
            }
            // automation events in [start, end)
            while let Some(p) = self.schedule().params.get(self.param_cursor).copied() {
                if p.frame >= end {
                    break;
                }
                self.param_cursor += 1;
                if p.frame < start {
                    continue;
                }
                if !self.stage_automation(p, (p.frame - start) as usize + block_offset, false) {
                    // counted, and the parameter's value at the playhead written next block
                    self.status.dropped_events.incr();
                    if let Some(k) = self.schedule().param_index.find(p.slot, p.id) {
                        self.plan.param_pending[k / 64] |= 1 << (k % 64);
                        self.chase_params = true;
                    }
                }
            }
            // recorded controllers in [start, end), before the note-ons of the same frame (a bend
            // recorded with a note is in place when it starts). At most the block's controller
            // budget: past it the rest of the span is skipped in one step (counted), and the next
            // block restores each controller's latest value, so the stage keeps room for notes
            // and the callback's work stays bounded however dense the recording
            while let Some(c) = self.schedule().controllers.get(self.ctrl_cursor).copied() {
                if c.frame >= end {
                    break;
                }
                if self.ctrl_budget == 0 {
                    let skipped = self.schedule().controllers[self.ctrl_cursor..].partition_point(|c| c.frame < end);
                    self.stage_skipped_releases(self.ctrl_cursor, self.ctrl_cursor + skipped, start, end, block_offset);
                    self.ctrl_cursor += skipped;
                    self.status.dropped_events.add(skipped as u64);
                    self.restore_all_controllers();
                    break;
                }
                self.ctrl_cursor += 1;
                if c.frame < start {
                    continue;
                }
                self.ctrl_budget -= 1;
                let at = (c.frame - start) as u32 + block_offset as u32;
                if c.is_release_action() {
                    self.stage_scheduled_release(c, at);
                } else if !self.stage.push_controller(c.channel_index as usize, c.event(at), false) {
                    // no room for it: counted, and its controller restored at the next block
                    // (whatever a restore under way has already passed)
                    self.status.dropped_events.incr();
                    self.restore_controller(c.key());
                }
            }
            // note-ons in [start, end)
            while let Some(n) = self.schedule().notes.get(self.cursor).copied() {
                if n.on_frame >= end {
                    break;
                }
                self.cursor += 1;
                if n.on_frame < start {
                    continue; // behind the playhead (after a seek): skip, no retroactive attack
                }
                let on_at = (n.on_frame - start) as u32 + block_offset as u32;
                // a note is attacked only with its release owned (review 6317198777): staged in
                // this span beside it, or kept to be released later (`active`, `releasing`,
                // which together never hold more than `releasing` can take, so every release
                // kept finds room there when its block's stage is full). Otherwise the attack
                // is refused and counted, never sent without a release
                let ends_here = n.off_frame < end;
                // every end it owes is owned too: a choke after its key-up (a recorded one) is a
                // second, staged in this span with the key-up, or kept in `active` to its time,
                // each of them kept in `releasing` when the stage is full (review 6406164792: a
                // choke the pool had no place for was dropped, and Latch played on)
                let (ends, choke_later) = match n.owes {
                    Owes::ReleaseThenChoke(c) | Owes::ReleaseThenUnlatch(c) => (2, c >= end),
                    _ => (1, false),
                };
                let owned = |e: &Self| {
                    // (a note kept to a later choke counts twice: its key-up and its choke)
                    let owed = e.active.len() + e.later_chokes + e.releasing.len();
                    let kept = owed + ends <= e.releasing.capacity();
                    if ends_here && !choke_later { e.stage.free(n.channel_index as usize) > ends || kept } else { e.active.len() < e.active.capacity() && kept }
                };
                // no place: the panics staged in this block up to the attack free the places of
                // the notes they end first (each panic's frame once a block: bounded)
                let mut owned_now = owned(self);
                if !owned_now && self.release_frames.iter().any(|&f| f <= on_at && self.retired_through.is_none_or(|r| f > r)) {
                    self.retire_panicked_through(on_at);
                    self.retired_through = Some(on_at);
                    owned_now = owned(self);
                }
                let owned = owned_now;
                // the attack's own id, kept with its release whatever the schedule becomes: a
                // schedule's ids are its notes' places, which an edit gives to other notes
                // (review 6318754212)
                let n = ScheduledNote { id: self.attack_id(), attacked: self.rendered + u64::from(on_at), ..n };
                let ev = TimedEvent::note_on(on_at, EventSource::Transport, n.midi_channel, n.id, n.pitch, n.velocity);
                if !owned || !self.stage.push(n.channel_index as usize, ev) {
                    self.status.dropped_events.incr();
                    continue;
                }
                if ends_here {
                    // note ends within this span as well
                    let off_at = (n.off_frame - start) as u32 + block_offset as u32;
                    self.end_scheduled(n, off_at.max(on_at), start..end, block_offset);
                } else {
                    self.later_chokes += usize::from(n.owes.later().is_some());
                    self.active.push(n);
                }
            }
            if block_offset == 0 {
                self.block_map.first_len = span_end;
            }
            if span_end > 0 {
                if self.span_count < MAX_SPANS {
                    self.spans[self.span_count] = (start, block_offset, span_end);
                    self.span_count += 1;
                } else {
                    self.status.dropped_events.incr();
                }
            }
            self.position = end;
            block_offset += span_end;
            remaining -= span_end;
            if loop_on && self.position >= sched_end {
                // loop boundary: truncate everything still active, wrap
                let at = block_offset as u32;
                while let Some(n) = self.active.pop() {
                    self.release_scheduled(n, at.saturating_sub(1));
                }
                self.later_chokes = 0;
                self.position = self.schedule().loop_start_frame;
                self.loops = self.loops.wrapping_add(1);
                // every later span of the block is a pass of the loop from its start
                self.block_map.loop_start = self.position;
                self.block_map.loop_len = (sched_end - self.position).max(1) as usize;
                self.reseek_cursor();
                if span_end == 0 {
                    break;
                }
            }
        }
    }

    /// Offline rendering: whether every streamed clip has the source frames the next
    /// `frames` of transport need (loops disabled); requests what is missing. Call from
    /// the rendering thread, not from an audio callback.
    ///
    /// The first call prepares the next block (plan swap, queued input and commands, seek) and
    /// later calls check that same block, so commands sent while waiting go to the block after
    /// it. Render it with [`Self::render_block`] and the same `frames`.
    pub fn streams_ready(&mut self, frames: usize) -> bool {
        if self.prepared.is_none() {
            self.prepare_block(frames.min(self.max_frames));
        }
        if !self.playing || self.mode != TransportMode::Song {
            return true;
        }
        let pos = self.position;
        let (start, end) = (pos, pos + frames as i64);
        let mut ready = true;
        for clip in self.plan.audio_clips.iter_mut() {
            let crate::plan::ClipSource::Streamed(stream) = &mut clip.source else { continue };
            let clip_end = clip.start_frame + clip.len_frames;
            if clip.start_frame >= end || clip_end <= start {
                continue;
            }
            let from = clip.start_frame.max(start);
            let to = clip_end.min(end);
            let s0 = (clip.source_offset + (from - clip.start_frame) as f64 * clip.rate).floor() as u64;
            let s1 = (clip.source_offset + (to - clip.start_frame) as f64 * clip.rate).ceil() as u64 + 2;
            let s1 = s1.min(stream.asset_frames);
            stream.pump();
            if !stream.has(s0, s1) {
                stream.request_once(s0);
                ready = false;
            }
        }
        ready
    }

    /// Attach the capture stream's monitor queue (non-RT, before the engine goes live).
    pub fn set_monitor_queue(&mut self, queue: Option<rawdawg_rt::QueueConsumer<rawdawg_audio_io::capture::CaptureBlock>>) {
        self.monitor = queue;
        self.monitor_ring.clear();
    }

    /// An automation value the transport reaches at block offset `at`, or one `restored` there, to
    /// its processor. An insert whose audio arrives late gets it when that audio does
    /// ([`Self::deliver_late_params`]). False when there is no room for it.
    fn stage_automation(&mut self, p: crate::schedule::ScheduledParam, at: usize, restored: bool) -> bool {
        if let Some(crate::plan::Slot::Insert { mixer, insert }) = self.plan.slots.get(usize::from(p.slot)).copied() {
            let ins = &mut self.plan.mixer[mixer].inserts[insert];
            if ins.input_latency > 0 {
                if restored && ins.late.is_on_its_way(p.id, p.value, self.rendered) {
                    return true;
                }
                let due = self.rendered + at as u64 + u64::from(ins.input_latency);
                return ins.late.push(crate::plan::LateParam { due, id: p.id, value: p.value });
            }
        }
        let slot = usize::from(p.slot);
        if restored && self.stage.staged_len(slot) >= self.stage.capacity / 2 {
            return false;
        }
        self.stage.push(slot, TimedEvent::new(at as u32, EventSource::Transport, 0, EventKind::Param { id: p.id, value: p.value }))
    }

    /// Stage the waiting automation whose audio reaches its insert in this block. It goes on
    /// after a stop: so does the audio. What finds no room waits on for the next block, the newest
    /// value of each parameter (the values those replace are counted as dropped).
    fn deliver_late_params(&mut self, frames: usize) {
        let start = self.rendered;
        for ins in self.plan.mixer.iter_mut().flat_map(|m| m.inserts.iter_mut()).filter(|i| i.input_latency > 0) {
            let end = start + frames as u64;
            while let Some(p) = ins.late.next_before(end) {
                let ev = TimedEvent::new(p.due.saturating_sub(start) as u32, EventSource::Transport, 0, EventKind::Param { id: p.id, value: p.value });
                if !self.stage.push(ins.slot, ev) {
                    self.status.dropped_events.add(ins.late.keep_newest_before(end) as u64);
                    break;
                }
                ins.late.pop();
            }
        }
    }

    /// Drain captured blocks into the ring and add `frames` of them to the monitored mixer
    /// channel. Bounded: at most the ring's capacity is held; older audio is dropped when
    /// the ring is full (counted as dropped events). No allocation.
    ///
    /// Not delayed by the node's latency, as its other sources are: whoever sings or plays would
    /// hear themselves that much later (ADR 0024).
    fn render_monitor(&mut self, frames: usize) {
        let Some(queue) = self.monitor.as_mut() else { return };
        let target = self.monitor_target;
        // always drain so a stale queue never piles up; only keep audio when monitoring
        while let Some(block) = queue.pop() {
            if target.is_none() {
                continue;
            }
            let n = usize::from(block.frames).min(rawdawg_audio_io::capture::BLOCK_FRAMES);
            let lost = self.monitor_ring.push(&block.left[..n], &block.right[..n]);
            self.status.dropped_events.add(lost as u64);
        }
        let Some(mi) = target else { return };
        if mi >= self.plan.mixer.len() {
            return;
        }
        let (l, r) = self.plan.mixer[mi].buffer.stereo_mut(frames);
        self.monitor_ring.play(l, r);
    }

    /// Capture post-fader stems of every mixer channel from the next block on (non-RT:
    /// allocates one buffer per channel of the current plan; offline export only).
    pub fn enable_stems(&mut self) {
        let n = self.plan.mixer.len();
        self.stems = Some((0..n).map(|_| AudioBuffer::new(2, self.max_frames)).collect());
    }
    /// Post-fader stem of mixer node `index` for the last rendered block (`frames` long).
    pub fn stem(&self, index: usize, frames: usize) -> Option<(&[f32], &[f32])> {
        let st = self.stems.as_ref()?.get(index)?;
        Some((&st.channel(0)[..frames], &st.channel(1)[..frames]))
    }
    /// Mixer channel ids in plan order (stems are addressed by this index).
    pub fn mixer_ids(&self) -> Vec<rawdawg_types::MixerChannelId> {
        self.plan.mixer.iter().map(|m| m.id).collect()
    }
    pub fn master_index(&self) -> usize {
        self.plan.master_index
    }

    /// Play the plan's audio clips over this block's transport spans: resident decoded
    /// assets read with Hermite interpolation at the clip's rate, clip gain and linear
    /// fades, summed into the track's mixer buffer. Bounded by the clips overlapping the
    /// spans; no allocation.
    fn render_audio_clips(&mut self) {
        let plan = &mut self.plan;
        for si in 0..self.span_count {
            let (start, offset, len) = self.spans[si];
            let end = start + len as i64;
            for clip in plan.audio_clips.iter_mut() {
                if clip.start_frame >= end {
                    break; // sorted by start
                }
                let clip_end = clip.start_frame + clip.len_frames;
                if clip_end <= start {
                    continue;
                }
                let from = clip.start_frame.max(start);
                let to = clip_end.min(end);
                let node = &mut plan.mixer[clip.mixer_index];
                let (bl, br) = node.clips.as_mut().map_or(&mut node.buffer, |c| &mut c.buffer).stereo_mut(offset + len);
                let mut dropouts = 0u64;
                let fades = ClipFades::of(clip);
                match &mut clip.source {
                    crate::plan::ClipSource::Resident(asset) => {
                        let stereo = asset.is_stereo();
                        for f in from..to {
                            let local = (f - clip.start_frame) as f64;
                            let src = clip.source_offset + local * clip.rate;
                            let g = fades.gain_at(local);
                            let i = offset + (f - start) as usize;
                            let l = asset.read(0, src) * g;
                            let r = if stereo { asset.read(1, src) * g } else { l };
                            bl[i] += l;
                            br[i] += r;
                        }
                    }
                    crate::plan::ClipSource::Streamed(stream) => {
                        stream.pump();
                        let first_src = clip.source_offset + (from - clip.start_frame) as f64 * clip.rate;
                        for f in from..to {
                            let local = (f - clip.start_frame) as f64;
                            let src = clip.source_offset + local * clip.rate;
                            let g = fades.gain_at(local);
                            let i = offset + (f - start) as usize;
                            match stream.read_or_head(src) {
                                Some((l, r)) => {
                                    bl[i] += l * g;
                                    br[i] += r * g;
                                }
                                None => {
                                    dropouts += 1;
                                    stream.request_once(src.floor() as u64);
                                }
                            }
                        }
                        // frames behind this block are done: let the worker run ahead
                        stream.release_before((first_src.floor() as u64).saturating_sub(4));
                    }
                }
                if dropouts > 0 {
                    self.status.stream_dropouts.add(dropouts);
                }
            }
        }
    }

    /// Copy a mixer channel's buffer into its send targets (main input or sidechain), with
    /// per-send gain and latency compensation. `pre` selects the pre- or post-fader taps.
    /// A muted channel still feeds its pre-fader sends; the post-fader signal is silent already.
    fn run_sends(plan: &mut Plan, mi: usize, frames: usize, pre: bool) {
        let n_sends = plan.mixer[mi].sends.len();
        for si in 0..n_sends {
            let (target, is_pre, sidechain, comp) = {
                let snd = &plan.mixer[mi].sends[si];
                (snd.target_index, snd.pre_fader, snd.sidechain, snd.comp_frames)
            };
            if is_pre != pre || target == mi {
                continue;
            }
            // (a latency compensation delay runs on behind a shut gate, or it would hold old sound
            // when it opens again)
            if is_shut(&plan.mixer[mi].sends[si].gate) && comp == 0 {
                continue;
            }
            let (src, dst) = if mi < target {
                let (a, b) = plan.mixer.split_at_mut(target);
                (&mut a[mi], &mut b[0])
            } else {
                let (a, b) = plan.mixer.split_at_mut(mi);
                (&mut b[0], &mut a[target])
            };
            let snd = &mut src.sends[si];
            let (sl, sr) = src.buffer.stereo_mut(frames);
            let (dl, dr) = if sidechain { dst.sidechain.stereo_mut(frames) } else { dst.buffer.stereo_mut(frames) };
            for i in 0..frames {
                let g = snd.gain.next();
                let (mut l, mut r) = (sl[i] * g, sr[i] * g);
                if comp > 0 {
                    snd.comp[0].push(l);
                    snd.comp[1].push(r);
                    l = snd.comp[0].read(comp);
                    r = snd.comp[1].read(comp);
                }
                let open = snd.gate.next();
                dl[i] += l * open;
                dr[i] += r * open;
            }
        }
    }

    /// Browser preview: the asset plays once through the master output at its own rate
    /// (converted), before protection. Ends itself; no allocation.
    fn preview_block(&mut self, l: &mut [f32], r: &mut [f32]) {
        let Some((asset, pos, gain)) = self.preview.as_mut() else { return };
        let step = f64::from(asset.sample_rate) / self.sample_rate.as_f64();
        let total = asset.frames() as f64;
        let stereo = asset.is_stereo();
        let mut done = false;
        for i in 0..l.len() {
            if *pos >= total {
                done = true;
                break;
            }
            let a = asset.read(0, *pos) * *gain;
            let b = if stereo { asset.read(1, *pos) * *gain } else { a };
            l[i] += a;
            r[i] += b;
            *pos += step;
        }
        if done {
            self.preview = None;
            self.status.preview_active.store(false, Ordering::Relaxed);
        }
    }

    /// The clicks of this block: the count-in's while it runs, also after its end in the block it
    /// ends in (which plays nothing of the song), else the metronome's.
    fn click_block(&mut self, l: &mut [f32], r: &mut [f32]) {
        if self.count_in_left > 0 {
            self.count_in_block(l, r);
        } else {
            self.metronome_block(l, r);
        }
    }

    /// Count-in clicks before playback starts (forced on, independent of the metronome toggle).
    fn count_in_block(&mut self, l: &mut [f32], r: &mut [f32]) {
        let frames = l.len();
        let decay = (-1.0 / (0.03 * self.sample_rate.as_f64() as f32)).exp();
        let beat = self.count_in_beat_frames.max(1);
        let beats_total = self.count_in_total / beat;
        let meter_beats = i64::from(self.plan.meter.meter_at(rawdawg_types::units::Tick(self.current_tick())).numerator.max(1));
        for i in 0..frames {
            if self.count_in_left <= 0 {
                self.metronome_ring(l, r, i, frames, decay);
                break;
            }
            let elapsed = self.count_in_total - self.count_in_left;
            if elapsed % beat == 0 {
                let beat_index = elapsed / beat;
                let accent = (beats_total - beat_index) % meter_beats == 0;
                self.metronome.set_frequency(if accent { 1760.0 } else { 1320.0 });
                self.metronome.reset_phase(0.0);
                self.metronome_env = 0.5;
            }
            self.metronome_ring(l, r, i, i + 1, decay);
            self.count_in_left -= 1;
            if self.count_in_left == 0 {
                self.playing = true;
                self.reseek_cursor();
            }
        }
    }

    /// Metronome sound for block offsets `from..to`: the click under way, decaying.
    fn metronome_ring(&mut self, l: &mut [f32], r: &mut [f32], from: usize, to: usize, decay: f32) {
        for i in from..to {
            if self.metronome_env > 1e-4 {
                let s = self.metronome.next() * self.metronome_env;
                self.metronome_env *= decay;
                l[i] += s;
                r[i] += s;
            }
        }
    }

    fn metronome_block(&mut self, l: &mut [f32], r: &mut [f32]) {
        if !self.playing {
            self.metronome_env = 0.0;
            return;
        }
        let frames = l.len();
        let decay = (-1.0 / (0.03 * self.sample_rate.as_f64() as f32)).exp();
        if !self.metronome_enabled {
            // no new click, but the last one (the count-in's, where playback starts) rings out
            self.metronome_ring(l, r, 0, frames, decay);
            return;
        }
        // the beats of the transport spans this block played: the first, then each pass of the
        // loop after a wrap inside the block (BlockMap), so a beat before or after the wrap
        // clicks where it was played. Each click is rendered as it is found: as many as the
        // block holds (at most one a frame), none dropped
        let map = self.block_map;
        let mut done = 0usize;
        let (mut span_start, mut offset, mut len) = (map.first_start, 0usize, map.first_len.min(frames));
        loop {
            if len > 0 {
                // the ruler's beats: each meter's from where it starts (MeterMap::beat_at_or_after)
                let first = self.plan.tempo_for(self.mode).first_tick_at_or_after_frame(span_start, self.sample_rate);
                let mut t = self.plan.meter.beat_at_or_after(first);
                loop {
                    let f = self.plan.tempo_for(self.mode).tick_to_frame(t, self.sample_rate);
                    if f >= span_start + len as i64 {
                        break;
                    }
                    if f >= span_start {
                        let at = offset + (f - span_start) as usize;
                        self.metronome_ring(l, r, done, at, decay);
                        done = at;
                        let pos = self.plan.meter.position(t);
                        self.metronome.set_frequency(if pos.beat == 0 && pos.tick == 0 { 1760.0 } else { 1320.0 });
                        self.metronome.reset_phase(0.0);
                        self.metronome_env = 0.5;
                    }
                    t = self.plan.meter.beat_at_or_after(rawdawg_types::units::Tick(t.0 + 1));
                }
            }
            offset += len;
            if offset >= frames || map.loop_len == 0 {
                break;
            }
            (span_start, len) = (map.loop_start, map.loop_len.min(frames - offset));
        }
        self.metronome_ring(l, r, done, frames, decay);
    }

    /// Steps 1–2 of a block: install a waiting plan, then take the held and queued input and the
    /// commands (transport, keys, parameter changes) and apply a stop's releases.
    fn prepare_block(&mut self, frames: usize) {
        // 0. a plan installed directly while the last block was prepared (see `install_plan`)
        if let Some(mut plan) = self.deferred_plan.take() {
            plan.migrate_from(&mut self.plan);
            move_scheduled(&self.plan, &mut self.active, &mut self.releasing, &mut self.owed_pedal_lifts);
            if !self.recording_open {
                keep_musical_place(&self.plan, &plan, self.mode, self.sample_rate, &mut self.position, &mut self.active);
            }
            self.recount_later_chokes();
            self.replaced_plan = Some(std::mem::replace(&mut self.plan, plan));
            self.on_plan_changed();
        }
        // 1. plan swap at block boundary (refused when retirement is full)
        let (active, releasing, owed) = (&mut self.active, &mut self.releasing, &mut self.owed_pedal_lifts);
        let (position, taking, mode, rate) = (&mut self.position, self.recording_open, self.mode, self.sample_rate);
        if self.plans.try_swap_with(&mut self.plan, |new, old| {
            new.migrate_from(old);
            move_scheduled(old, active, releasing, owed);
            if !taking {
                keep_musical_place(old, new, mode, rate, position, active);
            }
        }) {
            self.recount_later_chokes();
            self.on_plan_changed();
        }
        let refused = self.plans.refused_swaps();
        if refused > self.status.refused_swaps.get() {
            self.status.refused_swaps.add(refused - self.status.refused_swaps.get());
        }
        // 2. commands (timed live events due in this block first). The scheduled notes the racks
        // refused last block go first, in the plan just installed: their releases, put off when
        // the stage was full, would take places in this block's stage before any input
        // (review 6382623717)
        self.retire_refused();
        self.stage.clear();
        self.staged_releases.clear();
        self.release_frames.clear();
        self.retired_through = None;
        self.cuts.clear();
        self.cuts_indexed = false;
        self.block_frames = frames;
        // the stamp timed input is placed with: odd sequence while its three fields change
        self.status.stamp_seq.fetch_add(1, Ordering::AcqRel);
        self.status.block_wall_us.store(rawdawg_rt::clock::now_us(), Ordering::Release);
        self.status.block_frames.store(frames as u32, Ordering::Release);
        self.status.block_start_frame.store(self.rendered, Ordering::Release);
        self.status.stamp_seq.fetch_add(1, Ordering::AcqRel);
        let block_end = self.rendered + frames as u64;
        self.live_order_len = 0;
        self.live_order_rest = None;
        self.moved_controls.clear();
        self.moved_rest = None;
        self.put_off_controls.clear();
        self.put_off_rest = None;
        // held events due now, in the order they arrived (a source's order is its timing)
        let mut keep = 0;
        for i in 0..self.pending_live.len() {
            let item = self.pending_live[i];
            if item.2 < block_end {
                self.due_live.push(item);
            } else {
                self.pending_live[keep] = item;
                keep += 1;
            }
        }
        self.pending_live.truncate(keep);
        // releases kept from the last block first (transport notes, then live sources), then
        // what the live sources sent after theirs
        self.retry_scheduled_releases();
        self.deliver_owed_releases();
        self.deliver_owed_pedal_lifts();
        for i in 0..self.due_live.len() {
            let (channel, event, at, seq, sent) = self.due_live[i];
            if !self.takes_live_input() {
                // back into the hold at their place (they came from it: there is room)
                self.hold_live(channel, event, at, seq, sent);
                continue;
            }
            let offset = at.saturating_sub(self.rendered) as u32;
            self.place_live(channel, event, offset, seq, sent);
        }
        self.due_live.clear();
        // fences whose release has played (or gone) end
        let mut i = 0;
        while i < self.release_fences.len() {
            if self.fence_due(&self.release_fences[i], None).is_some() {
                i += 1;
            } else {
                self.release_fences.swap_remove(i);
            }
        }
        // timed input sent by the threads that received it, then the UI's commands. A panic of
        // every source is numbered, and so is the live input sent after it: live input sent
        // before a panic already applied is dropped (it ended), and live input sent after one
        // still queued waits until the commands reach it. Each queue gives at most what it held
        // when the block began, and never more than MAX_INPUTS_PER_BLOCK: a producer refilling
        // the slots this frees cannot keep the callback busy.
        // commands that waited for a plan installed now come before the ones still queued
        self.release_fenced(MAX_INPUTS_PER_BLOCK);
        let mut live_budget = self.live_in.len().min(MAX_INPUTS_PER_BLOCK);
        let mut command_budget = self.commands.len().min(MAX_INPUTS_PER_BLOCK);
        loop {
            while live_budget > 0 && self.takes_live_input() {
                match self.live_in.peek() {
                    Some(q) if q.epoch <= self.epoch_seen => {}
                    _ => break,
                }
                let Some(q) = self.live_in.pop() else { break };
                live_budget -= 1;
                if q.epoch < self.epoch_seen {
                    continue;
                }
                match q.input {
                    LiveInput::Event { channel, event, stream_frame } => self.place_timed(channel, event, stream_frame, Sent::DIRECT),
                    LiveInput::Cancel { source } => self.cancel(Some(source)),
                }
            }
            let epoch = self.epoch_seen;
            while command_budget > 0 && self.takes_command() {
                let Some(Queued { cmd, receipt }) = self.commands.pop() else { break };
                command_budget -= 1;
                let sent = Sent { seq: self.commands_applied, receipt };
                self.commands_applied += 1;
                self.take_command(cmd, sent);
                if self.epoch_seen != epoch {
                    break;
                }
            }
            if self.epoch_seen == epoch {
                break;
            }
        }
        // started or moved past the loop, or the loop was set or turned on before the playhead
        if self.playing {
            self.enter_loop();
        }
        if self.pending_stop_release {
            self.pending_stop_release = false;
            self.release_all_scheduled();
            // stopped, sought or switched to the other mode: what the schedule left in the
            // instruments goes too, with the transport's cancellation: the presses an
            // arpeggiator keeps after their notes left the pool (latched), and the pedal the
            // pattern pressed, or it would hold the notes played live after (one pedal per MIDI
            // channel, ADR 0012). Live notes stay. Playing on, the controllers restored at the
            // new position follow it on the block's first frame, as Play restores them (review
            // 6426295402: a seek kept the old position's latched arpeggio stepping). It has a
            // place of its own on every rack ([`TRANSPORT_RELEASE_RESERVE`]): never owed, it
            // never reaches the racks after the new position's notes. A seek is a stop and a
            // start: the pattern's pedal is lifted and pressed again there, and live notes it
            // held go, as at Stop (accepted limitation, ADR 0020)
            self.release(Some(EventSource::Transport), false);
        }
        self.prepared = Some(frames);
    }

    /// Render one block into `out_l`/`out_r` (already zeroed, equal length ≤ max_frames).
    /// This is the single render path for both real-time and offline operation.
    pub fn render_block(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        let t0 = std::time::Instant::now();
        let frames = out_l.len().min(out_r.len()).min(self.max_frames);
        // the block `streams_ready` prepared, or a new one
        let frames = match self.prepared {
            Some(p) => {
                debug_assert_eq!(p, frames, "render the block streams_ready prepared, with its length");
                p.min(frames)
            }
            None => {
                self.prepare_block(frames);
                frames
            }
        };
        self.prepared = None;
        // 3. transport schedule
        self.schedule_block(frames);
        self.deliver_late_params(frames);
        debug_assert_eq!(self.later_chokes, self.active.iter().filter(|n| n.owes.later().is_some()).count(), "the notes kept to a later choke, counted");
        // the block's events are final: a panic of one channel still staged lets the schedule go
        // of the notes it ends
        self.retire_panicked();
        // 4. channels → mixer buffers
        for m in &mut self.plan.mixer {
            m.buffer.clear(frames);
            if m.sidechain_fed {
                m.sidechain.clear(frames);
            }
            if let Some(c) = &mut m.clips {
                c.buffer.clear(frames);
            }
        }
        // 4a. audio clips (song mode) into their track's mixer channel, in time with what else
        // plays there (the delay runs on in pattern mode, so what is in it plays out)
        if self.mode == TransportMode::Song {
            self.render_audio_clips();
        }
        for m in &mut self.plan.mixer {
            let Some(c) = &mut m.clips else { continue };
            let (cl, cr) = c.buffer.stereo_mut(frames);
            c.comp[0].delay_block(cl, c.comp_frames);
            c.comp[1].delay_block(cr, c.comp_frames);
            let (bl, br) = m.buffer.stereo_mut(frames);
            for i in 0..frames {
                bl[i] += cl[i];
                br[i] += cr[i];
            }
        }
        // (so far the strips hold nothing but clips, which a solo silences like rack channels; the
        // delays above ran on)
        for m in &mut self.plan.mixer {
            if is_shut(&m.clip_gate) {
                m.buffer.clear(frames);
            } else if !m.clip_gate.is_settled() {
                let (bl, br) = m.buffer.stereo_mut(frames);
                for i in 0..frames {
                    let g = m.clip_gate.next();
                    bl[i] *= g;
                    br[i] *= g;
                }
            }
        }
        // 4b. input monitoring (off by default): captured blocks → the chosen mixer channel
        self.render_monitor(frames);
        // what processors (hosted plugins) are told: the playhead at the block's start (after a
        // loop wrap too) and the tempo there, both on the tempo map this mode plays
        let block_start = self.block_map.frame_at(0);
        let tempo = self.plan.tempo_for(self.mode);
        let start_ticks = tempo.frame_to_tick_f64(block_start, self.sample_rate);
        let bpm = tempo.tempo_at(rawdawg_types::units::Tick(start_ticks.floor() as i64)).bpm().0;
        self.status.tempo_bpm.store(bpm);
        // where the transport went in this block, on the tempo map its mode plays
        self.segments.clear();
        let (map, segments) = (self.block_map, &mut self.segments);
        let (mut offset, mut span_start, mut len) = (0usize, map.first_start, map.first_len.min(frames));
        loop {
            tempo.for_each_segment(span_start, len as u32, offset as u32, self.sample_rate, |offset, position_quarters, tempo_bpm| {
                if segments.len() < segments.capacity() {
                    segments.push(TransportSegment::moving(offset, position_quarters, tempo_bpm));
                }
            });
            offset += len;
            if offset >= frames || map.loop_len == 0 {
                break;
            }
            (span_start, len) = (map.loop_start, map.loop_len.min(frames - offset));
        }
        let plan = &mut self.plan;
        let transport = TransportView {
            segments: &self.segments,
            playing: self.playing,
            block_start_frame: block_start,
            tempo_bpm: bpm,
            position_quarters: start_ticks / rawdawg_types::units::PPQ as f64,
            meter_numerator: 4,
            meter_denominator: 4,
            sample_rate: plan.sample_rate.as_f64(),
        };
        let mut voices = 0u64;
        let note_out = &mut self.note_out;
        for (ci, ch) in plan.channels.iter_mut().enumerate() {
            let stage = &mut self.stage;
            // (its sources' releases join the rack's events now, from their own room)
            stage.merge_cancels(ci);
            if let Some(v) = stage.events.get_mut(ci) {
                sort_events_with(v, &mut stage.scratch);
            }
            let input: &[TimedEvent] = stage.events.get(ci).map_or(&[], |v| v.as_slice());
            let (sl, sr) = plan.scratch.stereo_mut(frames);
            {
                // the instrument gets its events from the channel's note stage, which owns every
                // release (an instrument that takes a sender's All Notes Off is passed it: it
                // releases those notes together; another gets their note-offs, review 6359260330)
                ch.notes.set_receiver_keeps_note_ids(ch.processor.addresses_notes_by_id());
                ch.notes.set_receiver_takes_wildcards(ch.processor.takes_note_wildcards());
                ch.notes.run_into(input, ch.processor.takes_sender_all_notes_off(), note_out);
                let events: &[TimedEvent] = note_out;
                let mut outs: [&mut [f32]; 2] = [sl, sr];
                let mut ctx = ProcessContext { audio: AudioBlock::output_only(frames, &mut outs), events, transport: &transport };
                // (what its arpeggiator's release messages do, this block's only)
                ch.processor.clear_arpeggiator_releases();
                ch.processor.process(&mut ctx);
            }
            let refused = ch.notes.take_refused();
            if refused > 0 {
                self.status.dropped_events.add(refused);
            }
            let (sl, sr) = plan.scratch.stereo_mut(frames);
            let bad = sanitize(sl) + sanitize(sr);
            if bad > 0 {
                self.status.nonfinite_blocks.incr();
                ch.processor.reset();
            }
            if ch.comp_frames > 0 {
                ch.comp[0].delay_block(sl, ch.comp_frames);
                ch.comp[1].delay_block(sr, ch.comp_frames);
            }
            let mut peak = 0.0f32;
            let dest = &mut plan.mixer[ch.mixer_index].buffer;
            let (dl, dr) = dest.stereo_mut(frames);
            for i in 0..frames {
                let g = ch.gain.next() * ch.gate.next();
                let l = sl[i] * g;
                let r = sr[i] * g;
                // channel pan: equal-power applied as balance between L/R feeds
                let pl = ch.pan_l.next() * std::f32::consts::SQRT_2;
                let pr = ch.pan_r.next() * std::f32::consts::SQRT_2;
                dl[i] += l * pl;
                dr[i] += r * pr;
                peak = peak.max(l.abs()).max(r.abs());
            }
            ch.peak = peak;
            voices += u64::from(ch.processor.active_voices());
        }
        // 5. mixer in topological order (sources before outputs): inserts → pre sends → fader → post sends → output
        for oi in 0..plan.mixer_order.len() {
            let mi = plan.mixer_order[oi];
            // inserts
            for ii in 0..plan.mixer[mi].inserts.len() {
                let slot = plan.mixer[mi].inserts[ii].slot;
                let stage = &mut self.stage;
                let events = stage.events.get_mut(slot).map(|v| v.as_mut_slice()).unwrap_or(&mut []);
                sort_events_with(events, &mut stage.scratch);
                let (node, fx_in, fading_in) = (&mut plan.mixer[mi], &mut plan.fx_in, &mut plan.scratch);
                let node_sidechain = &mut node.sidechain;
                let ins = &mut node.inserts[ii];
                let (bl, br) = node.buffer.stereo_mut(frames);
                if ins.switch.is_resting() {
                    // true bypass keeps the chain's latency so parallel paths stay aligned
                    if ins.latency > 0 {
                        ins.dry[0].delay_block(bl, ins.latency as usize);
                        ins.dry[1].delay_block(br, ins.latency as usize);
                    }
                    // parameters still arrive (bypassed effects keep their state current)
                    for ev in events.iter() {
                        if let EventKind::Param { id, value } = ev.kind {
                            ins.processor.set_param(id, value);
                        }
                    }
                    delay_sidechain(node_sidechain, ins, frames);
                    continue;
                }
                let (il, ir) = fx_in.stereo_mut(frames);
                il.copy_from_slice(bl);
                ir.copy_from_slice(br);
                {
                    let inputs: [&[f32]; 2] = if ins.switch.is_starting() {
                        let (sl, sr) = fading_in.stereo_mut(frames);
                        sl.copy_from_slice(il);
                        sr.copy_from_slice(ir);
                        ins.switch.feed(sl, sr);
                        [sl, sr]
                    } else {
                        [il, ir]
                    };
                    let (scl, scr) = node_sidechain.stereo_mut(frames);
                    let sidechain: [&[f32]; 2] = [scl, scr];
                    let mut outputs: [&mut [f32]; 2] = [bl, br];
                    let mut ctx = ProcessContext {
                        audio: AudioBlock { frames, inputs: &inputs, outputs: &mut outputs, sidechain: if node.sidechain_fed { &sidechain } else { &[] } },
                        events,
                        transport: &transport,
                    };
                    ins.processor.process(&mut ctx);
                }
                let (bl, br) = node.buffer.stereo_mut(frames);
                let bad = sanitize(bl) + sanitize(br);
                if bad > 0 {
                    self.status.nonfinite_blocks.incr();
                    ins.processor.reset();
                }
                let (lat, fading) = (ins.latency as usize, !ins.switch.is_on());
                if ins.has_mix || fading {
                    let (il, ir) = fx_in.stereo_mut(frames);
                    for i in 0..frames {
                        let (dl, dr) = if lat > 0 {
                            ins.dry[0].push(il[i]);
                            ins.dry[1].push(ir[i]);
                            (ins.dry[0].read(lat), ins.dry[1].read(lat))
                        } else {
                            (il[i], ir[i])
                        };
                        // how much of the effect is heard: its mix, and its bypass fading
                        let mut wet = if ins.has_mix { ins.mix.next() } else { 1.0 };
                        if fading {
                            wet *= ins.switch.next();
                        }
                        bl[i] = dl + (bl[i] - dl) * wet;
                        br[i] = dr + (br[i] - dr) * wet;
                    }
                } else if lat > 0 {
                    // keep the dry line in step for a later bypass
                    let (il, ir) = fx_in.stereo_mut(frames);
                    for i in 0..frames {
                        ins.dry[0].push(il[i]);
                        ins.dry[1].push(ir[i]);
                    }
                }
                delay_sidechain(node_sidechain, ins, frames);
                if let Some(m) = ins.processor.meter(0)
                    && let Some(a) = self.status.slot_meters.get(slot)
                {
                    a.store(m);
                }
            }
            // pre-fader sends (tap after the inserts)
            Self::run_sends(plan, mi, frames, true);
            // fader / pan / meters
            let mut pk_l = 0.0f32;
            let mut pk_r = 0.0f32;
            {
                let m = &mut plan.mixer[mi];
                let (bl, br) = m.buffer.stereo_mut(frames);
                for i in 0..frames {
                    let g = m.gain.next() * m.gate.next();
                    bl[i] *= g * (m.pan_l.next() * std::f32::consts::SQRT_2);
                    br[i] *= g * (m.pan_r.next() * std::f32::consts::SQRT_2);
                    pk_l = pk_l.max(bl[i].abs());
                    pk_r = pk_r.max(br[i].abs());
                }
                m.peak_l = pk_l;
                m.peak_r = pk_r;
                // stems: the post-fader signal of every channel (offline export)
                if let Some(stems) = self.stems.as_mut()
                    && let Some(st) = stems.get_mut(mi)
                {
                    let (sl, sr) = st.stereo_mut(frames);
                    sl.copy_from_slice(bl);
                    sr.copy_from_slice(br);
                }
            }
            if let (Some(a), Some(b)) = (self.status.mixer_peak_l.get(mi), self.status.mixer_peak_r.get(mi)) {
                a.fetch_max(pk_l);
                b.fetch_max(pk_r);
            }
            // post-fader sends
            Self::run_sends(plan, mi, frames, false);
            // main output
            let out_idx = plan.mixer[mi].output_index;
            if let Some(oi) = out_idx
                && oi != mi
            {
                let (src, dst) = if mi < oi {
                    let (a, b) = plan.mixer.split_at_mut(oi);
                    (&mut a[mi], &mut b[0])
                } else {
                    let (a, b) = plan.mixer.split_at_mut(mi);
                    (&mut b[0], &mut a[oi])
                };
                let comp = src.comp_frames;
                let (sl, sr) = src.buffer.stereo_mut(frames);
                if comp > 0 {
                    src.comp[0].delay_block(sl, comp);
                    src.comp[1].delay_block(sr, comp);
                }
                // (the delay above runs on, or it would hold old sound when the gate opens again)
                if is_shut(&src.output_gate) {
                    continue;
                }
                let (dl, dr) = dst.buffer.stereo_mut(frames);
                for i in 0..frames {
                    let g = src.output_gate.next();
                    dl[i] += sl[i] * g;
                    dr[i] += sr[i] * g;
                }
            }
        }
        // 6. master → output, protection, meters
        {
            let master = &mut plan.mixer[plan.master_index];
            let (ml, mr) = master.buffer.stereo_mut(frames);
            out_l[..frames].copy_from_slice(ml);
            out_r[..frames].copy_from_slice(mr);
        }
        // the recorder gets the live events this block played, now that no input can drop them,
        // placed on the transport spans the schedule played, and what its release messages did
        // in the arpeggiators that played them
        self.send_echo(frames);
        // the clicks, as late as the music they belong to (same left and right)
        let mut scratch = std::mem::replace(&mut self.plan.scratch, AudioBuffer::new(0, 0));
        scratch.clear(frames);
        let (cl, cr) = scratch.stereo_mut(frames);
        self.click_block(cl, cr);
        self.plan.click_comp.delay_block(cl, self.plan.output_latency as usize);
        for i in 0..frames {
            out_l[i] += cl[i];
            out_r[i] += cl[i];
        }
        self.plan.scratch = scratch;
        self.preview_block(&mut out_l[..frames], &mut out_r[..frames]);
        let plan = &mut self.plan;
        if plan.master_protection {
            plan.master_limiter.process(&mut out_l[..frames], &mut out_r[..frames]);
            self.status.master_reduction_db.store(plan.master_limiter.take_reduction_db());
        } else {
            self.status.master_reduction_db.store(0.0);
        }
        let bad = sanitize(&mut out_l[..frames]) + sanitize(&mut out_r[..frames]);
        if bad > 0 {
            self.status.nonfinite_blocks.incr();
        }
        {
            // scope: mono sum in 64-sample chunks through a stack buffer (no allocation)
            let mut tmp = [0.0f32; 64];
            let mut i = 0;
            while i < frames {
                let n = (frames - i).min(64);
                for k in 0..n {
                    tmp[k] = 0.5 * (out_l[i + k] + out_r[i + k]);
                }
                self.status.scope.push(&tmp[..n]);
                i += n;
            }
        }
        self.status.master_peak_l.fetch_max(rawdawg_dsp::math::peak(&out_l[..frames]));
        self.status.master_peak_r.fetch_max(rawdawg_dsp::math::peak(&out_r[..frames]));
        self.status.active_voices.store(voices, Ordering::Relaxed);
        self.status.playing.store(self.playing, Ordering::Relaxed);
        // after `playing` (Release): a reader that loads this first (Acquire) and sees a count-in
        // ended also sees the playing it ended in, never neither
        self.status.count_in_frames.store(self.count_in_left.max(0), Ordering::Release);
        self.status.mode.store(self.mode as u8, Ordering::Relaxed);
        self.status.position_frame.store(self.position, Ordering::Relaxed);
        let tick = self.current_tick();
        self.status.position_tick.store(tick, Ordering::Relaxed);
        self.status.playhead.store(Playhead { tick, loops: self.loops, jumps: self.jumps }.pack(), Ordering::Relaxed);
        self.status.transport_clock.store(self.transport_clock, Ordering::Relaxed);
        // last of the block's transport state: a reader that sees these commands applied also
        // sees what the block recorded and the transport it left (EngineHandle::applied)
        // (a command still waiting for its plan is not applied, nor any after it)
        let applied = self.fenced.front().map_or(self.commands_applied, |(_, sent)| sent.seq);
        self.status.commands_applied.store(applied, Ordering::Release);
        self.status.blocks.incr();
        self.status.frames.fetch_add(frames as u64, Ordering::Relaxed);
        self.rendered += frames as u64;
        let ns = t0.elapsed().as_nanos() as u64;
        self.status.last_block_ns.store(ns, Ordering::Relaxed);
        self.status.max_block_ns.fetch_max(ns, Ordering::Relaxed);
    }

    /// How many index entries the last catch-up of recorded controllers (at a start, seek or
    /// loop) read: bounded by the controllers restored times the log of their events.
    pub fn last_chase_reads(&self) -> usize {
        self.chase_reads
    }

    pub fn position_frame(&self) -> i64 {
        self.position
    }
    pub fn is_playing(&self) -> bool {
        self.playing
    }
}

/// Delay a node's sidechain signal by the latency of the insert it just passed, for the next one.
fn delay_sidechain(sidechain: &mut AudioBuffer, ins: &mut crate::plan::InsertNode, frames: usize) {
    if ins.sidechain_frames > 0 {
        let (l, r) = sidechain.stereo_mut(frames);
        ins.sidechain_comp[0].delay_block(l, ins.sidechain_frames);
        ins.sidechain_comp[1].delay_block(r, ins.sidechain_frames);
    }
}

/// RT-safe, bounded, no allocation: at a plan swap, move the playhead and the ends of the
/// sounding scheduled notes to the frames the new plan's tempo has their place in the music at
/// (issue #148: both stayed at their frames, and a tempo change threw the playhead to another
/// bar). Nothing moves where the tempo is the same. Not for a take in progress: its frames are
/// read with the tempo it started at, so they go on from where they are (ADR 0010, issue #52).
fn keep_musical_place(old: &Plan, new: &Plan, mode: TransportMode, rate: SampleRate, position: &mut i64, active: &mut [ScheduledNote]) {
    let (from, to) = (old.tempo_for(mode), new.tempo_for(mode));
    *position = from.frame_on(to, *position, rate);
    for n in active {
        n.off_frame = from.frame_on(to, n.off_frame, rate);
        n.owes = match n.owes {
            Owes::ReleaseThenChoke(at) => Owes::ReleaseThenChoke(from.frame_on(to, at, rate)),
            Owes::ReleaseThenUnlatch(at) => Owes::ReleaseThenUnlatch(from.frame_on(to, at, rate)),
            owes @ (Owes::Release | Owes::Choke | Owes::Unlatch) => owes,
        };
    }
}

/// RT-safe, bounded, no allocation: at a plan swap (after `new.migrate_from(old)`), point the
/// sounding scheduled notes and the releases kept for the next block at their channel's index in
/// `new`. A reorder moves a channel to another row: its note-offs (a panic's included) must reach
/// that channel's note stage and instrument, which carry over by channel and instance id, not
/// whatever now has the old row (review 6317460712). A note whose instrument does not go on in
/// `new` (its channel removed, its instrument rebuilt or replaced) is retired with it, active and
/// deferred release alike: the instrument that got its attack is gone, and its release would
/// reach one that never got it (review 6365105478).
fn move_scheduled(old: &Plan, active: &mut Vec<ScheduledNote>, releasing: &mut Vec<ScheduledNote>, owed: &mut Vec<(rawdawg_types::ChannelId, TimedEvent, u64)>) {
    let to = |ci: u16| old.channels.get(ci as usize).map_or(u16::MAX, |c| c.moved_to);
    for list in [active, releasing] {
        list.retain_mut(|n| {
            n.channel_index = to(n.channel_index);
            n.channel_index != u16::MAX
        });
    }
    // the schedule's own debt (a recorded release or pedal lift a full stage refused) is the
    // instrument's that got its notes: it goes on only with that instrument (review 6381624428:
    // a replacement built at the same command count took the old instrument's CC 120, as the
    // command stamp said nothing of it). Keyed by the rack's id, which a carried instrument keeps
    owed.retain(|(channel, ev, _)| ev.source != EventSource::Transport || old.channel_index(*channel).is_some_and(|ci| old.channels[ci].moved_to != u16::MAX));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peak(engine: &mut Engine, blocks: usize) -> f32 {
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let mut peak = 0.0f32;
        for _ in 0..blocks {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            peak = l.iter().chain(&r).fold(peak, |m, s| m.max(s.abs()));
        }
        peak
    }

    /// Review 6382386841 (1): a release of the transport's notes that a full stage put off (owed,
    /// as a recorded All Notes Off falls back to when the owed channel releases are full) ends the
    /// schedule's notes when it is staged, in the next block: the schedule lets go of them there
    /// (it kept them, their places taken to their ends).
    #[test]
    fn an_owed_release_of_the_transports_notes_lets_the_schedule_go_of_them() {
        let mut p = rawdawg_project::Project::new_default("t", serde_json::json!({}));
        p.patterns[0].lanes[0].notes = (0..3u8)
            .map(|k| rawdawg_project::Note {
                unlatch_keeps: false,
                unlatch_spares_steps: false,
                unlatch: None,
                order: None,
                choke: None,
                id: rawdawg_types::NoteId::new(),
                tick: rawdawg_types::units::Tick(0),
                duration_ticks: rawdawg_types::units::Tick(3000),
                pitch: 60 + k,
                velocity: 0.8,
                channel: 0,
            })
            .collect();
        let limits = EngineLimits::DEFAULT;
        let plan = crate::plan::compile(&p, 1, 256, &limits, &Default::default(), &crate::NoAssets).unwrap().plan;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(plan);
        handle.send(EngineCommand::Play).unwrap();
        peak(&mut engine, 4);
        assert_eq!(engine.active.len(), 3, "the three notes sound");
        engine.owe_release(Some(EventSource::Transport));
        peak(&mut engine, 1);
        assert!(engine.active.is_empty(), "the owed release ended them: {} kept", engine.active.len());
    }

    #[test]
    fn a_numbered_panic_applies_once() {
        let p = rawdawg_project::Project::new_default("t", serde_json::json!({}));
        let ch = p.channels[0].id;
        let limits = EngineLimits::DEFAULT;
        let plan = crate::plan::compile(&p, 1, 256, &limits, &Default::default(), &crate::NoAssets).unwrap().plan;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(plan);
        let mut live = handle.take_live_input().unwrap();
        peak(&mut engine, 1);
        handle.send(EngineCommand::Panic { source: None }).unwrap();
        assert!(live.send_event(ch, TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 60, 0.9), 256 + 10));
        // a second copy of the same number (what a panic retried by its caller used to be):
        // applied again it would cut the note sent after the first
        assert!(handle.commands.push(Queued { cmd: EngineCommand::GlobalPanic(PanicEpoch(1)), receipt: false }).is_ok());
        assert!(peak(&mut engine, 40) > 0.01, "the copy of the panic erased the note sent after it");
    }
}

#[cfg(test)]
mod echo_order_tests {
    use super::*;

    #[test]
    fn the_echo_is_sorted_by_frame_and_kind_keeping_the_arrival_order_of_equals() {
        // the order the processors apply a block's events (`TimedEvent::schedule_cmp`: frame,
        // kind, source, channel, …) and, among events equal in it, the order they came in,
        // across the merge of several runs of 16: one device's pedal values at frames 50 and 10
        // (equal but for the value, which the order does not look at), a note-on and a release
        let dev = EventSource::MidiDevice(0);
        let mut echo: Vec<(usize, TimedEvent)> = Vec::new();
        for n in 0..40u16 {
            let frame = if n % 2 == 0 { 50 } else { 10 };
            echo.push((usize::from(n), TimedEvent::new(frame, dev, 0, EventKind::Control { cc: 64, value: f32::from(n) / 100.0 })));
        }
        echo.push((40, TimedEvent::note_on(10, dev, 0, 1, 60, 0.9)));
        echo.push((41, TimedEvent::new(10, dev, 0, EventKind::AllNotesOff { source: Some(dev) })));
        let mut scratch = Vec::with_capacity(echo.len());
        let mut sorted = echo.clone();
        sort_echo(&mut sorted, &mut scratch);
        let mut want = vec![41];
        want.extend((0..40).filter(|n| n % 2 == 1));
        want.push(40);
        want.extend((0..40).filter(|n| n % 2 == 0));
        assert_eq!(sorted.iter().map(|(c, _)| *c).collect::<Vec<_>>(), want, "merged");
        // the same without scratch room (by insertion only)
        let mut sorted = echo.clone();
        sort_echo(&mut sorted, &mut Vec::new());
        assert_eq!(sorted.iter().map(|(c, _)| *c).collect::<Vec<_>>(), want, "by insertion");
    }
}
