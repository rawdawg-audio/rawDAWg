//! Control messages from UI/MIDI threads to the real-time engine.

use rawdawg_types::ChannelId;
use rawdawg_types::events::{EventSource, TimedEvent};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TransportMode {
    #[default]
    Pattern,
    Song,
}

/// Bounded-size commands; none allocate when handled on the RT thread.
#[derive(Clone, Debug, PartialEq)]
pub enum EngineCommand {
    Play,
    Stop,
    Pause,
    /// Seek to an absolute project tick (applied at the next block boundary).
    SeekTick(i64),
    SetMode(TransportMode),
    SetLoopEnabled(bool),
    /// Route the live audio input (monitor queue) into a mixer channel by plan index;
    /// `None` switches monitoring off (the default).
    SetMonitor(Option<usize>),
    /// Audition a decoded asset through the master (browser preview) at a linear gain;
    /// replaces any running preview. The sender keeps its own `Arc` until the preview
    /// ended so the RT thread never drops the last reference.
    PreviewSample {
        asset: std::sync::Arc<rawdawg_sampler::SampleAsset>,
        gain: f32,
    },
    StopPreview,
    /// Live event (typing keyboard, MIDI, mouse) routed to a channel's instrument.
    /// `frame` is ignored and replaced by the block offset derived from the timestamp.
    Live {
        channel: ChannelId,
        event: TimedEvent,
    },
    /// A live event placed at a frame of the audio stream (`EngineStatus::block_start_frame`
    /// clock): sample-accurate inside its block, held when it is due later, played at once and
    /// counted as late when its frame has passed. Used for timestamped MIDI input.
    LiveAt {
        channel: ChannelId,
        event: TimedEvent,
        stream_frame: u64,
    },
    /// Release everything from a source (focus loss, device disconnect) or all: its notes
    /// sounding on every channel, its events held for later blocks and those already staged in
    /// the current one (so no note of the source starts after the panic).
    /// `EngineHandle::send` turns `Panic { source: None }` into [`Self::GlobalPanic`].
    Panic {
        source: Option<rawdawg_types::events::EventSource>,
    },
    /// A panic of every source, numbered: what [`crate::engine::EngineHandle::send`] makes of
    /// `Panic { source: None }`. Only the handle can number one ([`PanicEpoch`] has no public
    /// constructor); live input sent after it carries its number, so the engine orders the
    /// panic against the live input queue as well as against the commands queued before it,
    /// and applies each number once.
    GlobalPanic(PanicEpoch),
    /// Enable/disable the master protection limiter (explicit user choice).
    SetMasterProtection(bool),
    SetMetronome(bool),
    /// Start playing after `beats` metronome clicks (count-in); no-op while playing.
    PlayWithCountIn {
        beats: u32,
    },
    /// Start playing after `bars` bars of metronome clicks, in the meter at the playhead when
    /// the engine applies it (after any seek queued before it): one bar of 4/4 is four beats,
    /// one of 7/8 seven eighths. No-op while playing.
    PlayWithCountInBars {
        bars: u32,
    },
    /// Echo applied live events with their project frame to the record queue.
    SetRecording(bool),
    /// Parameter change for any processor instance (instruments or inserts).
    Param {
        instance: rawdawg_types::InstanceId,
        id: rawdawg_types::ParamId,
        value: f32,
    },
}

/// What became of a command that changes a parameter (`Param`, or `Live`/`LiveAt` carrying a
/// parameter event) sent with [`crate::engine::EngineHandle::send_numbered`], by its number in the
/// command stream. Plain [`crate::engine::EngineHandle::send`] asks for no report.
/// `applied` is false when the engine dropped it: its processor is not in the playing plan, its
/// block's event stage was full, it was superseded by a processor built after it, or a panic
/// cancelled it while it waited for its frame. Every such command gets exactly one report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParamReport {
    pub seq: u64,
    pub applied: bool,
}

impl EngineCommand {
    /// Whether this command is addressed to processors (a live event or parameter change for a
    /// channel or instance). It reaches the graph that was current when it was sent, or nothing:
    /// it waits for the plans published before it, and it is dropped by a processor the project
    /// rebuilt after it was sent (a plan installed before the engine read it). Transport, panic
    /// and settings commands never wait.
    pub fn needs_graph(&self) -> bool {
        matches!(self, EngineCommand::Param { .. } | EngineCommand::Live { .. } | EngineCommand::LiveAt { .. })
    }

    /// Whether this command changes a parameter (a numbered send of it gets a [`ParamReport`]).
    pub fn changes_param(&self) -> bool {
        match self {
            EngineCommand::Param { .. } => true,
            EngineCommand::Live { event, .. } | EngineCommand::LiveAt { event, .. } => matches!(event.kind, rawdawg_types::events::EventKind::Param { .. }),
            _ => false,
        }
    }
}

/// The number of a panic of every source ([`EngineCommand::GlobalPanic`]). Made only by
/// [`crate::engine::EngineHandle::send`], so a number on the command queue always matches the
/// numbers live input was sent under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PanicEpoch(pub(crate) u64);

/// What travels on the engine's live input queue ([`crate::engine::LiveInputSender`]). One
/// queue carries a source's events and its cancellation, so a cancellation can never overtake
/// the events sent before it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LiveInput {
    /// A timed live event: the same placement as [`EngineCommand::LiveAt`].
    Event { channel: ChannelId, event: TimedEvent, stream_frame: u64 },
    /// End everything from `source` on every channel: notes sounding, events held for a later
    /// block and events already staged in this one (see [`EngineCommand::Panic`]).
    Cancel { source: EventSource },
}

/// A live event as the engine applied it, with the project frame it landed on and the
/// transport clock at that moment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordedEvent {
    /// The playhead's project frame: where the event goes. It jumps back at a loop wrap (and a
    /// seek), so two of them do not measure a duration.
    pub frame: i64,
    /// Frames the transport has played, never set back ([`crate::EngineStatus::transport_clock`]):
    /// durations are measured on it, also across loop wraps.
    pub clock: i64,
    pub event: TimedEvent,
    /// For an All Notes Off or a panic: the arpeggiator of the rack it reached as the blocks
    /// before it left it (for one that reached them all, the rack live notes last went to), for
    /// the take to keep what it did (reviews 6418551113, 6419341296).
    /// Off for every other event.
    pub arp: rawdawg_dsp::processor::ArpState,
}

/// What travels on the engine's record queue, in the order the engine made it. A recording is
/// a `Start`, its events, then an `End`: the reader opens and closes a take on these, so a take
/// is exactly what the engine recorded, whatever the reader's own Rec switch says meanwhile.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Recorded {
    /// Recording started with the block that begins at this project frame and transport clock,
    /// played in this transport mode with the plan of this revision (its tempo map): the first
    /// block recorded after Rec on and Play (a count-in records nothing). The take is of this
    /// mode and tempo, whatever the toolbar and the project say by the time the reader takes it.
    Start { frame: i64, clock: i64, mode: TransportMode, revision: u64 },
    /// A live event the engine applied while recording.
    Event(RecordedEvent),
    /// A press that owns a step the arpeggiator had sounding when the next event, an All Notes
    /// Off or a panic, reached it ([`rawdawg_dsp::processor::Processor::arpeggiator_owners`]): the
    /// engine sends each right before that event, and a take keeps what the event did to exactly
    /// those presses' steps (review 6420111000).
    StepOwner(rawdawg_dsp::processor::PressId),
    /// Recording stopped (Rec switched off, Stop or Pause) at this transport clock: no event
    /// before it in the queue is later, none after it belongs to the take it ends. A take ends
    /// here, where the engine stopped recording, not where the UI last looked.
    End { clock: i64 },
}
