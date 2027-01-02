//! Recording and MIDI-learn glue for the app (IO-01/IO-03, CORE-08 subset):
//! starts/finishes takes from the engine's applied-event echo, commits them as
//! undoable commands, maps learned CCs to instrument parameters.

use super::{App, AudioState, EditorView, EngineCommand, TransportMode};
use rawdawg_audio_engine::{Recorded, Take};
use rawdawg_dsp::processor::Processor;
use rawdawg_project::{AutomationTarget, Clip, ClipContent, Command, Lane, MidiMapping, Pattern, Track};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use rawdawg_types::units::{PPQ, Tick};
use rawdawg_types::{ClipId, InstanceId, MappingId, ParamId, PatternId, TrackId};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct RecordState {
    pub armed: bool,
    pub take: Option<Take>,
    /// Song-mode takes record into a fresh pattern placed as a clip on this track.
    pub song_pattern: Option<(PatternId, String)>,
    /// Playlist track armed for audio recording (its clips come from the input device).
    pub armed_track: Option<TrackId>,
    /// Running audio take.
    pub audio: Option<AudioTake>,
    /// Takes that ended and are not in the project yet, in the order they ended. One leaves
    /// this queue only when the project accepted it ([`App::place_finished_takes`]).
    pub finished: std::collections::VecDeque<FinishedTake>,
    /// MIDI takes the project refused (it is full, for example). They are nowhere else, so they
    /// stay until the user tries again with room made for them, or discards them
    /// ([`refused_takes_window`]).
    pub refused: Vec<RefusedTake>,
    /// "Discard…" was clicked in that window: it asks.
    pub confirm_discard: bool,
    /// Last take's report (lost frames, placement) for the status line.
    pub last_audio_report: Option<String>,
    /// Loopback latency measurement of a take (shown in its own window until closed).
    pub latency_check: Option<(ClipId, Result<crate::calibrate::LoopbackMeasurement, String>)>,
    /// Input level per channel (peak, falling back), sampled once per frame.
    pub input_meter: [f32; 2],
    /// The input reached full scale since the meter was last reset (click to reset).
    pub input_clipped: bool,
    /// Rec switches and transport commands the engine has not taken yet (its command queue
    /// refused them), sent again every poll, in order, so the engine stops or starts recording
    /// without a second click.
    pub pending: PendingTransport,
    /// Play was sent with Rec on, or Rec turned on while playing: a recording is starting
    /// (a count-in, or the block before the engine's start reaches the queue). Until the
    /// engine's start is read, or Stop, Pause or Rec off, it counts as a recording session.
    pub start_sent: bool,
    /// A Rec switch, or a transport command sent while a recording was armed or starting, that
    /// the engine may not have applied yet: the number of commands sent through the engine's
    /// handle up to it. Until the engine reports it applied that many and what it recorded by
    /// then is read, the recording session holds: an engine that already took Play may be
    /// recording a block whose start the app cannot see yet.
    pub fence: Option<u64>,
    /// The tempo map of each plan revision the engine accepted and may still record with: a take
    /// is read with the one its recording started under ([`Recorded::Start`]'s revision).
    pub plan_tempos: PlanTempos,
}

/// A take that ended and waits to go into the project ([`RecordState::finished`]).
pub(crate) enum FinishedTake {
    /// A MIDI take; a Song-mode one with the pattern (id and name) it makes.
    Midi {
        take: Box<Take>,
        song_pattern: Option<(PatternId, String)>,
    },
    Audio(RecordedAudio),
}

/// A MIDI take the project refused, and why ([`RecordState::refused`]).
pub(crate) struct RefusedTake {
    take: Box<Take>,
    song_pattern: Option<(PatternId, String)>,
    pub why: String,
}

/// The files of an audio take whose clip is in the project, but not saved yet: a crash, or an
/// autosave from before the take, would lose the clip. They are deleted when the project is saved
/// ([`App::forget_placed_takes`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlacedTake {
    pub journal: PathBuf,
    pub wav: PathBuf,
    /// Left by an earlier session. Kept also when this one's work is discarded: what was recorded
    /// then has never been saved or given up.
    pub recovered: bool,
}

/// A finished audio take: its files in `recovery/takes` and where it goes.
#[derive(Clone, Debug)]
pub(crate) struct RecordedAudio {
    pub wav_path: std::path::PathBuf,
    pub journal_path: std::path::PathBuf,
    /// The id its clip gets (`TakeJournal::clip_id`).
    pub clip: ClipId,
    pub track: TrackId,
    /// Negative when the take began before what was heard at the song's start ([`aligned_start_frame`]).
    pub start_frame: i64,
    pub frames: u64,
    pub lost: u64,
    pub sample_rate: u32,
}

/// The tempo maps of the plans the engine accepted, by revision, from the one it plays on: an
/// accepted plan is kept until the engine plays a later one and every recording start queued
/// with it has been read ([`App::poll_record`]). The handoff holds a few plans at most, so
/// this holds those and the one playing.
#[derive(Default)]
pub(crate) struct PlanTempos(std::collections::BTreeMap<u64, rawdawg_transport::TempoMap>);

impl PlanTempos {
    pub(crate) fn remember(&mut self, revision: u64, tempo: rawdawg_transport::TempoMap) {
        self.0.insert(revision, tempo);
    }

    fn get(&self, revision: u64) -> Option<&rawdawg_transport::TempoMap> {
        self.0.get(&revision)
    }

    /// Forget the plans before `revision`: the engine plays a later one, and the recording
    /// starts queued with them have been read.
    fn forget_before(&mut self, revision: u64) {
        self.0 = self.0.split_off(&revision);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

/// The engine's transport plays or counts in. The count-in is read first: the engine publishes
/// it after `playing`, so a count-in seen ended comes with the playing it ended in.
fn transport_runs(status: &rawdawg_audio_engine::EngineStatus) -> bool {
    status.count_in_frames.load(std::sync::atomic::Ordering::Acquire) > 0 || status.playing.load(std::sync::atomic::Ordering::Relaxed)
}

/// Rec switches and transport commands (Play, Stop, Pause, the mode) waiting for room in the
/// engine's command queue, in the order they were given: a Stop is kept until the engine takes
/// it, and a Play or Rec switch given after it follows it, so the engine applies them as they
/// were clicked. Each carries whether it fences the recording session ([`RecordState::fence`]).
/// Bounded: while it is full the engine has taken nothing for that many clicks, and a new
/// command is refused visibly ([`App::send`]), never dropped.
#[derive(Default, Debug)]
pub(crate) struct PendingTransport(std::collections::VecDeque<(EngineCommand, bool)>);

impl PendingTransport {
    pub(crate) const MAX: usize = 64;

    /// The commands waiting, oldest first.
    #[cfg(test)]
    pub(crate) fn commands(&self) -> Vec<EngineCommand> {
        self.0.iter().map(|(c, _)| c.clone()).collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The commands that wait their turn in [`PendingTransport`]: what starts, stops or shapes a
/// recording, and what moves the playhead Stop resets (a seek clicked after a Stop must not
/// reach the engine before it).
pub(crate) fn is_transport(cmd: &EngineCommand) -> bool {
    matches!(
        cmd,
        EngineCommand::Play
            | EngineCommand::PlayWithCountIn { .. }
            | EngineCommand::PlayWithCountInBars { .. }
            | EngineCommand::Stop
            | EngineCommand::Pause
            | EngineCommand::SetRecording(_)
            | EngineCommand::SetMode(_)
            | EngineCommand::SeekTick(_)
    )
}

impl RecordState {
    /// Queue a transport command behind those waiting (`fences`: the session holds until the
    /// engine applied it). `false` when the queue is full.
    pub(crate) fn queue_transport(&mut self, cmd: EngineCommand, fences: bool) -> bool {
        // seeks in a row (a ruler drag while the engine is busy): the last one is where it goes
        if let (EngineCommand::SeekTick(_), Some((last @ EngineCommand::SeekTick(_), _))) = (&cmd, self.pending.0.back_mut()) {
            *last = cmd;
            return true;
        }
        if self.pending.0.len() >= PendingTransport::MAX {
            return false;
        }
        self.pending.0.push_back((cmd, fences));
        true
    }

    /// Send the waiting transport commands to `engine`, oldest first; what the command queue
    /// refuses stays, and nothing after it is sent. The recording session then holds until the
    /// engine applied the fencing ones ([`Self::fence`]).
    pub(crate) fn deliver_pending(&mut self, engine: &mut rawdawg_audio_engine::EngineHandle) {
        while let Some((cmd, fences)) = self.pending.0.front() {
            if engine.send(cmd.clone()).is_err() {
                return;
            }
            if *fences {
                self.fence = Some(engine.commands_sent());
            }
            self.pending.0.pop_front();
        }
    }

    /// Hand `plan` to the engine. Its tempo map (`tempo`) is kept for the takes recorded with it
    /// only once the engine accepted it: a refused plan never plays, so it never stands in for
    /// one that does.
    pub(crate) fn publish_plan(
        &mut self,
        engine: &mut rawdawg_audio_engine::EngineHandle,
        plan: rawdawg_audio_engine::plan::Plan,
        tempo: Option<rawdawg_transport::TempoMap>,
    ) -> Result<u64, Box<rawdawg_audio_engine::plan::Plan>> {
        let revision = plan.revision;
        let published = engine.publish_plan(plan)?;
        if let Some(tempo) = tempo {
            self.plan_tempos.remember(revision, tempo);
        }
        Ok(published)
    }
}

/// An audio take in progress: the disk writer, the target track and the aligned start.
pub(crate) struct AudioTake {
    pub writer: rawdawg_audio_io::capture_writer::CaptureWriter,
    pub track: TrackId,
    /// Project frame the first captured sample corresponds to (latency-aligned).
    pub start_frame: i64,
    pub sample_rate: u32,
}

/// Project frame the first captured sample belongs to: the transport position when the
/// take started, moved earlier by the output latency (what the performer heard was that
/// late), the input latency (the sound reached the converter before the callback delivered
/// it) and the user offset (positive = earlier). Negative for a take from the song's start: that
/// much of it was captured before the song could be heard, and is not part of its clip.
pub(crate) fn aligned_start_frame(position_frame: i64, output_latency_frames: i64, input_latency_frames: i64, offset_ms: f32, sample_rate: u32) -> i64 {
    let offset = (f64::from(offset_ms) / 1000.0 * f64::from(sample_rate)).round() as i64;
    position_frame - output_latency_frames - input_latency_frames - offset
}

/// How long a MIDI-controlled parameter may rest before its state is committed as one undo entry.
const MIDI_COMMIT_QUIET: Duration = Duration::from_millis(300);

/// The pattern `id` holding `take` on its channel, `length` ticks long.
fn take_pattern(take: &Take, channel_id: rawdawg_types::ChannelId, origin: i64, id: PatternId, name: String, length: i64) -> Pattern {
    let (mut notes, mut controllers) = (take.notes.clone(), take.controllers.clone());
    notes.iter_mut().for_each(|n| n.tick.0 -= origin);
    controllers.iter_mut().for_each(|c| c.tick.0 -= origin);
    Pattern {
        id,
        name,
        color: None,
        length_ticks: Tick(length),
        steps: (length / (PPQ / 4)).clamp(1, 1024) as u16,
        step_ticks: Tick(PPQ / 4),
        lanes: vec![Lane { channel_id, notes, controllers }],
    }
}

impl App {
    /// Play from the toolbar/space: count in first when recording is armed. With Rec on this
    /// starts a recording, which waits while the project is being saved (project persistence
    /// and recording are exclusive).
    pub(crate) fn play_pressed(&mut self) {
        if self.record.armed {
            if self.saving_now() {
                self.status_line = "Saving… record once the save is done".into();
                return;
            }
            self.record.start_sent = true;
        }
        if self.record.armed && self.prefs.count_in_bars > 0 {
            // in bars: the engine counts them in the meter where playback starts
            self.send(EngineCommand::PlayWithCountInBars { bars: self.prefs.count_in_bars });
        } else {
            self.send(EngineCommand::Play);
        }
    }

    /// Rec on or off. Rec on waits while the project is being saved (project persistence and
    /// recording are exclusive); Rec off is always taken.
    pub(crate) fn set_record_armed(&mut self, armed: bool) {
        if armed && self.saving_now() {
            self.status_line = "Saving… record once the save is done".into();
            return;
        }
        let running = self.engine_running();
        if !self.send(EngineCommand::SetRecording(armed)) {
            return;
        }
        self.record.armed = armed;
        if !armed {
            self.record.start_sent = false;
        } else if running {
            self.record.start_sent = true;
        }
    }

    /// A Save or Save As is writing the project (its worker, or the hold it keeps).
    pub(crate) fn saving_now(&self) -> bool {
        self.files.save_job.is_some() || self.history.is_held()
    }

    /// The engine's transport runs or counts in.
    fn engine_running(&mut self) -> bool {
        engine_handle!(self).is_some_and(|e| transport_runs(&e.status))
    }

    /// A recording session is on: from Play with Rec on (its count-in included), or Rec on while
    /// playing, until the engine ended the recording and its take is committed. What the engine
    /// already recorded is taken up first, so a recording it ended is committed, not waited on.
    /// Project persistence (Save, Save As, Open, New, Close) waits for it.
    pub(crate) fn recording_session(&mut self) -> bool {
        self.poll_record();
        self.place_finished_takes();
        let running = self.engine_running();
        let engine_recording = engine_handle!(self).is_some_and(|e| e.status.recording.load(std::sync::atomic::Ordering::Relaxed));
        self.record.take.is_some()
            || self.record.audio.is_some()
            || !self.record.finished.is_empty()
            || !self.record.refused.is_empty()
            || self.record.start_sent
            || self.record.fence.is_some()
            || !self.record.pending.is_empty()
            || (running && (self.record.armed || engine_recording))
    }

    /// Called every UI frame: deliver pending Rec switches, then open, feed and close takes
    /// from the engine's record queue. The engine says where each recording starts and ends
    /// ([`Recorded::Start`], [`Recorded::End`], in order with its events): a take is what it
    /// recorded, whatever the Rec button says by the time the queue is read.
    pub(crate) fn poll_record(&mut self) {
        let rate = match &self.audio {
            AudioState::Running(s) => s.sample_rate,
            _ => rawdawg_types::units::SampleRate(48_000),
        };
        let Some(engine) = engine_handle!(self) else {
            // nothing records without an engine: a new one is told the Rec arm, and does not
            // start playing on its own (a take of the last one ended with it, end_midi_take)
            self.record.pending = PendingTransport::default();
            self.record.start_sent = false;
            self.record.fence = None;
            return;
        };
        self.record.deliver_pending(engine);
        // read before the queue is drained: what the engine published them after is then read
        let settled = self.record.pending.is_empty() && self.record.fence.is_none_or(|f| engine.applied() >= f);
        let in_use = engine.plan_in_use();
        let recorded: Vec<Recorded> = std::iter::from_fn(|| engine.poll_record()).collect();
        let runs = transport_runs(&engine.status);
        self.record_poll(recorded, rate);
        if settled {
            self.record.fence = None;
            // everything sent is applied and what it recorded read: a transport that neither
            // plays nor counts in now starts no recording (Rec on reached a transport stopping,
            // or the queue refused Play)
            if !runs {
                self.record.start_sent = false;
            }
        }
        // every recording start queued with an earlier plan has been read now
        self.record.plan_tempos.forget_before(in_use);
    }

    /// What the engine recorded (at `rate`), in its order: a start opens a take, an event goes
    /// into it, an end closes it there.
    pub(crate) fn record_poll(&mut self, recorded: Vec<Recorded>, rate: rawdawg_types::units::SampleRate) {
        for r in recorded {
            match r {
                Recorded::Start { frame, clock, mode, revision, latency } => {
                    // the recording that was starting has started: its take covers it now
                    self.record.start_sent = false;
                    // the engine ends a recording before it starts the next: a take still
                    // open here lost its end with an engine that went away
                    self.finish_take(clock);
                    self.start_take(frame, rate, mode, revision);
                    // played to what is heard: late by the mix's latency, the clicks too
                    if let Some(take) = self.record.take.as_mut() {
                        take.heard_late(i64::from(latency), frame, clock);
                    }
                }
                Recorded::Event(_) | Recorded::ArpRelease { .. } => {
                    if let Some(take) = self.record.take.as_mut() {
                        take.read(r);
                    }
                }
                Recorded::End { clock } => self.finish_take(clock),
            }
        }
    }

    /// End the MIDI take with the engine that recorded it (at `rate`): what it recorded that the
    /// recorder had not taken yet, in its order, then the take still open finished at that
    /// engine's last transport clock (`clock`), so a note held when it ended lasts until then,
    /// across a loop wrap too.
    pub(crate) fn end_midi_take(&mut self, mut recorded: Vec<Recorded>, clock: i64, rate: rawdawg_types::units::SampleRate) {
        // the take still open ends with the engine (an end after a closed take changes nothing)
        recorded.push(Recorded::End { clock });
        self.record_poll(recorded, rate);
        // nothing is starting on an engine that is gone (a new one does not resume playback, and
        // is told the Rec arm: what waited for the old one is not sent to it)
        self.record.start_sent = false;
        self.record.pending = PendingTransport::default();
        self.record.fence = None;
    }

    /// Start a MIDI take of the recording the engine started at `frame` of a stream at `sr`, in
    /// transport `mode` with the plan of `revision` (the mode and tempo it recorded with, not the
    /// toolbar's and the project's now; the project's tempo when that revision is no longer
    /// kept).
    pub(crate) fn start_take(&mut self, frame: i64, sr: rawdawg_types::units::SampleRate, mode: TransportMode, revision: u64) {
        if self.held_for_saving() {
            return;
        }
        let Some(channel) = self.selected_channel else { return };
        let tempo = match self.record.plan_tempos.get(revision) {
            Some(t) => t.clone(),
            None => match self.project.tempo_map() {
                Ok(t) => t,
                Err(_) => return,
            },
        };
        match mode {
            TransportMode::Pattern => {
                let Some(pid) = self.project.selected_pattern.or_else(|| self.project.patterns.first().map(|p| p.id)) else { return };
                let len = self.project.pattern(pid).map(|p| p.length_ticks.0).unwrap_or(PPQ * 4);
                let constant = rawdawg_transport::TempoMap::constant(tempo.tempo_at(Tick::ZERO));
                self.record.take = Some(Take::new(pid, channel, len, 0, true, constant, sr, self.prefs.record_offset_ms));
                self.record.song_pattern = None;
            }
            TransportMode::Song => {
                let bar = self.project.meter_map().ok().map(|m| m.bar_start_tick(1).0).filter(|t| *t > 0).unwrap_or(PPQ * 4);
                let now = tempo.tick_at_frame(frame, sr).0;
                let origin = now.div_euclid(bar) * bar;
                let pid = PatternId::new();
                let name = format!("Take {}", self.project.patterns.len() + 1);
                self.record.take = Some(Take::new(pid, channel, i64::MAX / 4, origin, false, tempo, sr, self.prefs.record_offset_ms));
                self.record.song_pattern = Some((pid, name));
            }
        }
        self.status_line = "Recording…".into();
    }

    /// Finish the MIDI take at transport clock `clock` and put it into the project, now or as
    /// soon as the project takes edits ([`Self::place_finished_takes`]).
    pub(crate) fn finish_take(&mut self, clock: i64) {
        let Some(mut take) = self.record.take.take() else { return };
        let song_pattern = self.record.song_pattern.take();
        take.finish(clock);
        if take.is_empty() {
            self.status_line = "Recording stopped: nothing played".into();
            return;
        }
        self.take_ended(FinishedTake::Midi { take: Box::new(take), song_pattern });
    }

    /// A take ended: it goes into the project now, or waits and the status line says so.
    fn take_ended(&mut self, take: FinishedTake) {
        self.record.finished.push_back(take);
        self.place_finished_takes();
        if !self.record.finished.is_empty() {
            self.status_line = "Recorded: it goes into the project once the edit you are making is done".into();
        }
    }

    /// Put the takes that ended into the project, in order (each a single undo step). The project
    /// refuses edits while another edit is open, so they wait for a drag to end; the quantize
    /// preview, which stays open for as long as the user likes, steps aside instead (it starts
    /// again on its next frame). Called when a take ends and every UI frame. A MIDI take the
    /// project refuses is kept ([`RecordState::refused`]), and does not hold up the ones after it;
    /// an audio take has its files.
    pub(crate) fn place_finished_takes(&mut self) {
        if self.record.finished.is_empty() || self.history.is_held() {
            return;
        }
        super::piano_roll::suspend_quantize_preview(self);
        if self.history.gesture_active() {
            return;
        }
        while let Some(finished) = self.record.finished.pop_front() {
            match finished {
                FinishedTake::Midi { take, song_pattern } => {
                    if let Err(why) = self.place_midi_take(&take, song_pattern.as_ref()) {
                        self.record.refused.push(RefusedTake { take, song_pattern, why });
                    }
                }
                FinishedTake::Audio(audio) => {
                    self.place_take(&audio);
                }
            }
        }
    }

    /// Try the refused takes again, in order, into the project as it is now.
    pub(crate) fn retry_refused_takes(&mut self) {
        self.record.confirm_discard = false;
        for RefusedTake { take, song_pattern, .. } in std::mem::take(&mut self.record.refused).into_iter().rev() {
            self.record.finished.push_front(FinishedTake::Midi { take, song_pattern });
        }
        self.place_finished_takes();
    }

    /// Put a finished MIDI take into the project as it is now: into the pattern it was recorded
    /// in, made as long again as it was when notes lie past its end, or a new pattern (Song mode,
    /// or its pattern was deleted), on its channel, or a new one when that was deleted. When the
    /// project refuses it (the error says why), the project is as it was. The take is only read, so
    /// that every attempt starts from what was recorded.
    fn place_midi_take(&mut self, take: &Take, song_pattern: Option<&(PatternId, String)>) -> Result<(), String> {
        let mut channel = take.channel;
        let note_ids: Vec<_> = take.notes.iter().map(|n| n.id).collect();
        let count = take.notes.len();
        let mut batch = Vec::new();
        let mut moved = String::new();
        if self.project.channel(take.channel).is_none() {
            let (command, id) = super::channels::new_synth_channel(&self.project, None);
            batch.push(command);
            channel = id;
            moved.push_str(", on a new channel (its own was deleted)");
        }
        match song_pattern {
            None => match self.project.pattern(take.pattern) {
                Some(pattern) => {
                    let end = take.notes.iter().map(|n| n.end_tick().0).chain(take.controllers.iter().map(|c| c.tick.0)).max().unwrap_or(0);
                    if end > pattern.length_ticks.0 {
                        // (no event of a Pattern take lies past the length it was recorded at)
                        let length = take.length_ticks.max(end);
                        batch.push(Command::SetPatternLength {
                            id: take.pattern,
                            length_ticks: Tick(length),
                            steps: (length / pattern.step_ticks.0.max(1)).clamp(1, 1024) as u16,
                            step_ticks: pattern.step_ticks,
                        });
                        moved.push_str(", the pattern made longer again to hold it");
                    }
                    if !take.notes.is_empty() {
                        batch.push(Command::AddNotes { pattern_id: take.pattern, channel_id: channel, notes: take.notes.clone() });
                    }
                    if !take.controllers.is_empty() {
                        batch.push(Command::AddControllerEvents { pattern_id: take.pattern, channel_id: channel, events: take.controllers.clone() });
                    }
                }
                None => {
                    let pid = PatternId::new();
                    let name = format!("Take {}", self.project.patterns.len() + 1);
                    batch.push(Command::AddPattern { pattern: take_pattern(take, channel, 0, pid, name, take.length_ticks) });
                    batch.push(Command::SelectPattern { id: Some(pid) });
                    moved.push_str(", in a new pattern (its own was deleted)");
                }
            },
            Some((pid, name)) => {
                let pid = *pid;
                // the clip starts at the bar where recording started, or earlier when a loop
                // brought the playhead back before it; the pattern is whole bars covering the take
                let bar = self.project.meter_map().ok().map(|m| m.bar_start_tick(1).0).filter(|t| *t > 0).unwrap_or(PPQ * 4);
                let origin = take.song_origin(bar);
                // (a note's choke too: past the pattern's end it would never be sent, review
                // 6406164792)
                // (and its unlatch: a recorded All Notes Off stopping a latched arpeggio, review
                // 6417011446's adversarial pass)
                let last = take
                    .notes
                    .iter()
                    .map(|n| n.tick.0 + n.duration_ticks.0.max(n.choke.map_or(0, |c| c.0)).max(n.unlatch.map_or(0, |u| u.0)))
                    .chain(take.controllers.iter().map(|c| c.tick.0))
                    .max()
                    .map_or(0, |last| last - origin);
                let length = ((last / bar) + 1).max(1) * bar;
                batch.push(Command::AddPattern { pattern: take_pattern(take, channel, origin, pid, name.clone(), length) });
                // a clip at the take origin on the first track (created when the playlist is empty)
                let track_id = match self.project.tracks.first() {
                    Some(t) => t.id,
                    None => {
                        let id = TrackId::new();
                        batch.push(Command::AddTrack {
                            track: Track { id, name: "Track 1".into(), color: None, mute: false, solo: false, height: None, mixer_id: None },
                            index: None,
                        });
                        id
                    }
                };
                batch.push(Command::AddClip {
                    clip: Clip {
                        split_from: None,
                        id: ClipId::new(),
                        track_id,
                        start_tick: Tick(origin),
                        length_ticks: Tick(length),
                        muted: false,
                        content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick::ZERO, looped: false },
                    },
                });
                batch.push(Command::SelectPattern { id: Some(pid) });
            }
        }
        if !self.try_apply(Command::Batch { commands: batch }) {
            let why = self.status_line.trim_start_matches("Edit rejected: ").to_owned();
            log::warn!("a finished MIDI take was refused: {why}");
            self.status_line = format!("The recording is not in the project yet: {why}");
            return Err(why);
        }
        if self.selected_channel.is_none_or(|c| self.project.channel(c).is_none()) {
            self.selected_channel = Some(channel);
        }
        self.piano_roll.selection = note_ids.into_iter().collect();
        self.piano_roll.channel = Some(channel);
        let late = if take.late_events > 0 { format!(", {} late", take.late_events) } else { String::new() };
        self.status_line = format!("Recorded {count} note(s), {} controller event(s){late}{moved} — raw timing kept; use Quantize… (F7) to snap", take.controllers.len());
        if count > 0 && self.editor_view == EditorView::Rack {
            self.editor_view = EditorView::PianoRoll;
        }
        Ok(())
    }

    /// MIDI learn arming (from a parameter's context menu).
    pub(crate) fn arm_midi_learn(&mut self, instance_id: InstanceId, param_id: u32) {
        self.midi_learn = Some(AutomationTarget { instance_id, param_id });
        self.status_line = "MIDI learn: move a controller…".into();
    }

    pub(crate) fn midi_mapping_for(&self, instance_id: InstanceId, param_id: u32) -> Option<&MidiMapping> {
        self.project.midi_mappings.iter().find(|m| m.target.instance_id == instance_id && m.target.param_id == param_id)
    }

    pub(crate) fn remove_midi_mapping(&mut self, instance_id: InstanceId, param_id: u32) {
        let mappings: Vec<MidiMapping> = self.project.midi_mappings.iter().filter(|m| !(m.target.instance_id == instance_id && m.target.param_id == param_id)).cloned().collect();
        self.apply(Command::SetMidiMappings { mappings });
    }

    /// Audio take lifecycle (every UI frame): start the disk writer when the transport
    /// records with an armed track and an input device, stop it when recording ends and
    /// place the take as an audio clip; drain the capture queue while idle.
    pub(crate) fn poll_audio_take(&mut self) {
        // a track that is gone (deleted, or of a project no longer open) is not armed
        if self.record.armed_track.is_some_and(|t| !self.project.tracks.iter().any(|x| x.id == t)) {
            self.record.armed_track = None;
        }
        let (playing, frame, out_latency, in_latency_s, sample_rate, has_input) = match &self.audio {
            AudioState::Running(s) => (
                s.handle.status.playing.load(std::sync::atomic::Ordering::Relaxed),
                s.handle.status.position_frame.load(std::sync::atomic::Ordering::Relaxed),
                i64::from(s.handle.status.output_latency.load(std::sync::atomic::Ordering::Relaxed)),
                s.input.as_ref().map(|i| i.stream.status.input_latency_s.load()).unwrap_or(0.0),
                s.sample_rate.0,
                s.input.is_some(),
            ),
            _ => (false, 0, 0, 0.0, 48_000, false),
        };
        let recording = self.record.armed && playing && self.transport_mode == TransportMode::Song;
        if self.record.audio.is_none() {
            if let AudioState::Running(s) = &mut self.audio {
                s.drain_idle_capture();
            }
            if recording
                && has_input
                && let Some(track) = self.record.armed_track
            {
                self.start_audio_take(frame, out_latency, in_latency_s, sample_rate, track);
            }
        } else if !recording {
            self.finish_audio_take();
        }
    }

    pub(crate) fn start_audio_take(&mut self, frame: i64, out_latency: i64, in_latency_s: f64, sample_rate: u32, track: TrackId) {
        if self.held_for_saving() {
            return;
        }
        self.status_line.clear();
        let Some(dir) = self.working_dir() else {
            self.status_line = self.why_no_folder("the recording");
            return;
        };
        let in_latency = (in_latency_s * f64::from(sample_rate)).round() as i64;
        let start_frame = aligned_start_frame(frame, out_latency, in_latency, self.prefs.record_offset_ms, sample_rate);
        let AudioState::Running(sys) = &mut self.audio else { return };
        let Some(input) = sys.input.as_mut() else { return };
        let Some(queue) = input.writer_queue.take() else { return };
        // drop whatever was captured before the take began
        let mut queue = queue;
        while queue.pop().is_some() {}
        match rawdawg_audio_io::capture_writer::CaptureWriter::start(&dir, queue, sample_rate, start_frame) {
            Ok(writer) => {
                self.record.audio = Some(AudioTake { writer, track, start_frame, sample_rate });
                self.status_line = "Recording audio…".into();
            }
            Err(e) => self.status_line = format!("Could not start the audio take: {e}"),
        }
    }

    pub(crate) fn finish_audio_take(&mut self) {
        let Some(take) = self.record.audio.take() else { return };
        let AudioTake { writer, track, start_frame, sample_rate } = take;
        let wav_path = writer.wav_path.clone();
        let journal_path = writer.journal_path.clone();
        match writer.stop() {
            Ok((journal, queue)) => {
                if let AudioState::Running(sys) = &mut self.audio
                    && let Some(input) = sys.input.as_mut()
                {
                    input.writer_queue = Some(queue);
                }
                if journal.frames_written == 0 {
                    let _ = std::fs::remove_file(&wav_path);
                    let _ = std::fs::remove_file(&journal_path);
                    self.status_line = "Audio take stopped: nothing captured".into();
                    return;
                }
                let (frames, lost) = (journal.frames_written, journal.lost_frames);
                self.take_ended(FinishedTake::Audio(RecordedAudio {
                    wav_path,
                    journal_path,
                    clip: journal.clip_id.unwrap_or_default(),
                    track,
                    start_frame,
                    frames,
                    lost,
                    sample_rate,
                }));
            }
            Err(e) => self.status_line = format!("Audio take failed: {e} (the file stays in recovery/takes)"),
        }
    }

    /// Import a finished take as an asset and place it as a clip (one undo step), on a new track
    /// when its own is gone. Whether the project took it. Its files stay in recovery/takes, where
    /// an open of the project finds them ([`Self::recover_takes`]): once placed, until the clip is
    /// saved or given up ([`PlacedTake`]); else for as long as it takes, and the status line says so.
    pub(crate) fn place_take(&mut self, audio: &RecordedAudio) -> bool {
        self.place_take_on(audio, None)
    }

    /// [`Self::place_take`]; `recovered` is the track that recovered takes share, made with the
    /// first of them that goes in.
    fn place_take_on(&mut self, audio: &RecordedAudio, recovered: Option<&Track>) -> bool {
        let RecordedAudio { ref wav_path, ref journal_path, clip, track, start_frame, frames, lost, sample_rate } = *audio;
        self.status_line.clear();
        let Some(dir) = self.working_dir() else {
            self.status_line = format!("The recording could not be placed: {}. It stays in {}", self.why_no_folder("it"), wav_path.display());
            return false;
        };
        let asset = match rawdawg_project::assets::import_asset(&dir, wav_path) {
            Ok(a) => a,
            Err(e) => {
                self.status_line = format!("The recording could not be imported: {e}. It stays in {}", wav_path.display());
                return false;
            }
        };
        let rate = rawdawg_types::SampleRate::new(sample_rate).unwrap_or(self.project.sample_rate_hz);
        // what was captured before the song's start stays in the file, before the clip's left edge
        // (issue #180: the whole take moved later by it). A take that ended before the start was
        // heard has nothing after it, and is placed whole
        let early = start_frame.min(0).unsigned_abs();
        let skipped = if early < frames { early } else { 0 };
        let length = frames - skipped;
        let start_tick = self.project.tempo_map().map(|t| t.tick_at_frame(start_frame.max(0), rate).0).unwrap_or(0).max(0);
        let out_frames = length as f64 * self.project.sample_rate_hz.as_f64() / f64::from(sample_rate);
        let length_ticks = self
            .project
            .tempo_map()
            .map(|t| {
                (t.frame_to_tick_f64(t.tick_to_frame(Tick(start_tick), self.project.sample_rate_hz) + out_frames.round() as i64, self.project.sample_rate_hz) - start_tick as f64)
                    .round() as i64
            })
            .unwrap_or(PPQ)
            .max(1);
        let mut commands = Vec::new();
        let mut where_to = String::new();
        let track_id = if self.project.tracks.iter().any(|t| t.id == track) {
            track
        } else if let Some(new) = recovered {
            commands.push(Command::AddTrack { track: new.clone(), index: None });
            new.id
        } else {
            let id = TrackId::new();
            let new = Track { id, name: "Recorded".into(), color: None, mute: false, solo: false, height: None, mixer_id: None };
            commands.push(Command::AddTrack { track: new, index: None });
            where_to.push_str(" on a new track “Recorded” (its own was deleted)");
            id
        };
        let clip = Clip {
            split_from: None,
            id: clip,
            track_id,
            start_tick: Tick(start_tick),
            length_ticks: Tick(length_ticks),
            muted: false,
            content: ClipContent::Audio {
                asset_id: asset.id.clone(),
                source_offset_frames: skipped,
                source_length_frames: length,
                gain_db: rawdawg_types::units::Db::UNITY,
                fade_in_frames: 0,
                fade_out_frames: 0,
                playback_rate: 1.0,
                fade_in_offset_frames: 0,
                fade_out_offset_frames: 0,
            },
        };
        if self.project.assets.iter().all(|a| a.id != asset.id) {
            commands.push(Command::AddAsset { asset });
        }
        commands.push(Command::AddClip { clip });
        if !self.try_apply(Command::Batch { commands }) {
            self.status_line = format!("The recording could not be placed ({}). It stays in {}", self.status_line, wav_path.display());
            return false;
        }
        self.files.placed_takes.push(PlacedTake { journal: journal_path.clone(), wav: wav_path.clone(), recovered: recovered.is_some() });
        let report = if lost > 0 {
            format!(
                "Recorded {:.2} s at bar {}{where_to} — {} frames were lost (queue overflow) and replaced by silence",
                frames as f64 / f64::from(sample_rate),
                start_tick / (PPQ * 4) + 1,
                lost
            )
        } else {
            format!("Recorded {:.2} s, placed at bar {}{where_to}", frames as f64 / f64::from(sample_rate), start_tick / (PPQ * 4) + 1)
        };
        self.record.last_audio_report = Some(report.clone());
        self.status_line = report;
        true
    }

    /// Bring back the takes left in the folder of the project that was opened, once it is settled
    /// which project that is: while autosaves of it are offered, one of them may replace it.
    pub(crate) fn settle_takes(&mut self) {
        if self.files.recovery.is_empty() && std::mem::take(&mut self.files.takes_owed) {
            self.recover_takes();
        }
    }

    /// Takes not in the project (left unfinished by a crash, their headers rebuilt; kept because
    /// they could not be placed; or placed in work that was never saved) come back as clips on a
    /// "Recovered" track. The status line says so.
    pub(crate) fn recover_takes(&mut self) {
        let Some(dir) = self.project_path.clone() else { return };
        // those this session has: being recorded, about to go in, or in
        let mut ours: Vec<PathBuf> = self.files.placed_takes.iter().map(|t| t.journal.clone()).collect();
        ours.extend(self.record.audio.iter().map(|t| t.writer.journal_path.clone()));
        ours.extend(self.record.finished.iter().filter_map(|t| if let FinishedTake::Audio(a) = t { Some(a.journal_path.clone()) } else { None }));
        let track = Track { id: TrackId::new(), name: "Recovered".into(), color: Some([0xE6, 0x6E, 0x6E]), mute: false, solo: false, height: None, mixer_id: None };
        let tid = track.id;
        let mut found = Vec::new();
        let unread = rawdawg_audio_io::capture_writer::scan_left(&dir).unread.into_iter().find(|(path, _)| !ours.contains(path));
        for (journal_path, mut journal) in rawdawg_audio_io::capture_writer::scan_unplaced(&dir) {
            if ours.contains(&journal_path) {
                continue;
            }
            let wav_path = rawdawg_audio_io::capture_writer::takes_dir(&dir).join(&journal.wav);
            // (a finished one has its header already)
            let frames = if journal.finished { Ok(journal.frames_written) } else { rawdawg_audio_io::capture_writer::finalize_from_data(&wav_path) };
            match frames {
                Ok(frames) if frames > 0 => found.push(RecordedAudio {
                    clip: rawdawg_audio_io::capture_writer::clip_of(&journal_path, &mut journal),
                    wav_path,
                    journal_path,
                    track: tid,
                    start_frame: journal.start_project_frame,
                    frames,
                    lost: journal.lost_frames,
                    sample_rate: journal.sample_rate,
                }),
                Ok(_) => {}
                Err(e) => log::warn!("take {} not recoverable: {e}", journal.id),
            }
        }
        // one whose clip the project has (an autosave from after it was placed) is only waiting
        // for the project to be saved. That very clip: another take may have the same samples
        found.retain(|a| {
            let has = self.project.clips.iter().any(|c| c.id == a.clip);
            if has {
                self.files.placed_takes.push(PlacedTake { journal: a.journal_path.clone(), wav: a.wav_path.clone(), recovered: true });
            }
            !has
        });
        if !found.is_empty() {
            self.place_left_takes(&found, &track);
        }
        // one we cannot read is not ours to give up: where it is, for the user to fetch it
        if let Some((path, why)) = unread {
            let sep = if self.status_line.is_empty() { "" } else { ". " };
            self.status_line.push_str(&format!("{sep}A recording could not be read ({}: {why}); its files stay there", path.display()));
        }
    }

    fn place_left_takes(&mut self, found: &[RecordedAudio], track: &Track) {
        let placed = found.iter().filter(|audio| self.place_take_on(audio, Some(track))).count();
        // (one that was not placed said why)
        if placed == found.len() {
            self.status_line = format!("Recovered {placed} unfinished recording(s) onto the “Recovered” track");
        } else {
            self.status_line = format!("Recovered {placed} of {} recording(s) onto the “Recovered” track. {}", found.len(), self.status_line);
        }
    }

    /// Route a MIDI controller event: learning, or mapped parameter control.
    /// Returns true when the event was consumed by a mapping (not forwarded as a live CC).
    pub(crate) fn handle_midi_control(&mut self, ev: &TimedEvent) -> bool {
        let EventKind::Control { cc, value } = ev.kind else { return false };
        let EventSource::MidiDevice(dev) = ev.source else { return false };
        if let Some(target) = self.midi_learn.take() {
            let device = self.midi.devices().iter().find(|d| d.source_index == dev).map(|d| d.name.clone());
            let mut mappings = self.project.midi_mappings.clone();
            let replaced: Vec<String> = mappings.iter().filter(|m| m.cc == cc && (m.device.is_none() || m.device == device)).map(|m| format!("{}", m.target.param_id)).collect();
            mappings.retain(|m| !(m.cc == cc && (m.device.is_none() || m.device == device)));
            mappings.retain(|m| m.target != target);
            mappings.push(MidiMapping { id: MappingId::new(), device, channel: None, cc, target: target.clone(), min: 0.0, max: 1.0, invert: false });
            self.apply(Command::SetMidiMappings { mappings });
            self.status_line = if replaced.is_empty() {
                format!("Mapped CC {cc} → parameter {}", target.param_id)
            } else {
                format!("Mapped CC {cc} → parameter {} (replaced {} earlier mapping(s) of this CC)", target.param_id, replaced.len())
            };
            return true;
        }
        let device_name = self.midi.devices().iter().find(|d| d.source_index == dev).map(|d| d.name.clone());
        let hits: Vec<MidiMapping> = self
            .project
            .midi_mappings
            .iter()
            .filter(|m| m.cc == cc && (m.device.is_none() || m.device == device_name) && m.channel.is_none_or(|c| c == ev.channel))
            .cloned()
            .collect();
        if hits.is_empty() {
            return false;
        }
        for m in hits {
            // an auditioned instrument's sound is held: its controllers are ignored, not kept for
            // later (replayed after the audition, they would move it unexpectedly)
            if super::synth_panel::auditioned(self) == Some(m.target.instance_id) {
                continue;
            }
            let v = if m.invert { m.max - (m.max - m.min) * value } else { m.min + (m.max - m.min) * value };
            let v = v.clamp(0.0, 1.0);
            let id = ParamId(m.target.param_id);
            // the target's controls are made from the project when none exist yet (its editor
            // never opened): the change is kept there, sent again with that value if the engine
            // refuses it, and committed once the controller rests (review 6187303019)
            self.ensure_controls(m.target.instance_id);
            if let Some(s) = self.synth_mirrors.get_mut(&m.target.instance_id) {
                s.set_param(id, v);
            } else if let Some(o) = self.other_mirrors.get_mut(&m.target.instance_id) {
                o.set_param(id, v);
            }
            self.send(EngineCommand::Param { instance: m.target.instance_id, id, value: v });
            self.midi_dirty.insert(m.target.instance_id, Instant::now());
            // an armed Touch/Write curve records the controller like a mouse gesture
            super::automation::capture_edit(self, m.target.instance_id, m.target.param_id, v, false, false);
        }
        true
    }

    /// Make the controls (mirror) of `instance` from the project when it has none: an effect's as
    /// its editor makes them, an instrument other than the synth as its panel does.
    pub(crate) fn ensure_controls(&mut self, instance: InstanceId) {
        if self.synth_mirrors.contains_key(&instance) || self.other_mirrors.contains_key(&instance) {
            return;
        }
        let Some(channel) = self.project.channels.iter().find(|c| c.instrument.id == instance).cloned() else {
            // an insert
            if let Err(e) = super::effect_panel::ensure_mirror(self, instance) {
                log::warn!("controls for a mapped parameter not made: {e}");
            }
            return;
        };
        if channel.instrument.format != rawdawg_project::PluginFormat::Native {
            if let Err(e) = crate::plugins::ensure_external_mirror(&mut self.plugin_host, &mut self.other_mirrors, &channel.instrument) {
                log::warn!("controls for a mapped parameter not made: {e}");
            }
        } else if channel.instrument.type_id.as_str() != rawdawg_types::ids::native_types::SYNTH {
            match rawdawg_audio_engine::plan::make_instrument(&channel.instrument, &channel.name, &self.assets) {
                Ok((p, _)) => {
                    self.other_mirrors.insert(instance, p);
                }
                Err(e) => log::warn!("controls for a mapped parameter not made: {e}"),
            }
        }
    }

    /// Commit MIDI-driven parameter changes once the controller has rested (one undo entry per burst).
    pub(crate) fn commit_quiet_midi_changes(&mut self) {
        self.commit_midi_changes(false);
    }

    /// Commit MIDI-driven changes: once the controller rested, or (`now`) all of them at once.
    pub(crate) fn commit_midi_changes(&mut self, all: bool) {
        // held while a Save As writes the project, or while another edit's drag holds the history:
        // the controller's changes keep sounding and are committed once that is done
        if self.history.is_held() || self.history.gesture_active() {
            return;
        }
        let now = Instant::now();
        let due: Vec<InstanceId> = self.midi_dirty.iter().filter(|(_, t)| all || now.duration_since(**t) >= MIDI_COMMIT_QUIET).map(|(id, _)| *id).collect();
        for id in due {
            self.midi_dirty.remove(&id);
            // the controller rested: a touch capture ends here
            super::automation::release_touch(self, id);
            let (type_id, bytes) = if let Some(s) = self.synth_mirrors.get(&id) {
                (rawdawg_synthesizer::TYPE_ID.to_owned(), s.save_state())
            } else if let Some(o) = self.other_mirrors.get(&id) {
                (Processor::type_id(o.as_ref()).to_owned(), o.save_state())
            } else {
                continue;
            };
            let state: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            self.mark_live_state(id, &type_id, &state);
            if let Err(e) = self.history.apply(&mut self.project, Command::SetInstanceState { instance_id: id, state_version: 1, state }) {
                self.status_line = format!("MIDI edit rejected: {e}");
            }
        }
    }
}

impl App {
    /// Sample the input level once per frame (the meters in the toolbar, the armed track and
    /// Settings all read this; the stream's peak registers are reset here only).
    pub(crate) fn sample_input_meter(&mut self) {
        let read = match &self.audio {
            AudioState::Running(s) => s.input.as_ref().map(|i| {
                let st = &i.stream.status;
                let v = [st.peak_l.load(), st.peak_r.load()];
                st.peak_l.store(0.0);
                st.peak_r.store(0.0);
                v
            }),
            _ => None,
        };
        let m = &mut self.record;
        update_input_meter(&mut m.input_meter, &mut m.input_clipped, read);
    }

    /// Whether an input device is open (the input meters show).
    pub(crate) fn input_open(&self) -> bool {
        matches!(&self.audio, AudioState::Running(s) if s.input.is_some())
    }

    /// Measure where the metronome clicks of an audio take land (a loopback recording) and show
    /// the result with an offer to correct the recording offset.
    pub(crate) fn measure_take_latency(&mut self, clip_id: ClipId) {
        self.assets.sync(self.project_path.clone(), &self.project);
        let result = self.take_latency(clip_id);
        self.record.latency_check = Some((clip_id, result));
    }

    fn take_latency(&self, clip_id: ClipId) -> Result<crate::calibrate::LoopbackMeasurement, String> {
        use rawdawg_audio_engine::AssetResolver;
        let clip = self.project.clips.iter().find(|c| c.id == clip_id).ok_or("the take was removed")?;
        let ClipContent::Audio { asset_id, source_offset_frames, playback_rate, .. } = &clip.content else {
            return Err("not an audio clip".into());
        };
        let asset = self.assets.sample(asset_id).ok_or("the take is too long to measure here (or its file is missing): record 4 to 8 bars")?;
        let first = asset.channels.first().ok_or("the take has no audio")?;
        // one channel: the mix of all of them
        let n = first.len();
        let audio: Vec<f32> = (0..n).map(|i| asset.channels.iter().map(|c| c.get(i).copied().unwrap_or(0.0)).sum::<f32>() / asset.channels.len() as f32).collect();
        let tempo = self.project.tempo_map().map_err(|e| e.to_string())?;
        let meter = self.project.meter_map().map_err(|e| e.to_string())?;
        let rate = self.project.sample_rate_hz;
        // the beats the metronome clicks on, each meter's from where it starts (issue #182); where
        // each lands in the take's file
        let start_frame = tempo.tick_to_frame(clip.start_tick, rate);
        let to_asset = f64::from(asset.sample_rate) / f64::from(rate.0) * playback_rate;
        let beats: Vec<i64> = std::iter::successors(Some(meter.beat_at_or_after(clip.start_tick)), |t| Some(meter.beat_at_or_after(Tick(t.0 + 1))))
            .take_while(|t| *t < clip.end_tick())
            .map(|t| ((tempo.tick_to_frame(t, rate) - start_frame) as f64 * to_asset).round() as i64 + *source_offset_frames as i64)
            .collect();
        crate::calibrate::measure_loopback(&audio, asset.sample_rate, &beats)
    }

    /// Apply a measurement: the clicks landed `late_ms` late, so recordings move that much
    /// earlier from now on.
    pub(crate) fn apply_latency_correction(&mut self, late_ms: f64) {
        let before = self.prefs.record_offset_ms;
        self.prefs.record_offset_ms = (f64::from(before) + late_ms).clamp(-100.0, 100.0) as f32;
        self.save_prefs();
        self.status_line = format!("Recording offset {before:.1} ms → {:.1} ms (new takes are placed with it)", self.prefs.record_offset_ms);
    }
}

/// One frame of the input meter: each channel holds its peak and falls back by a fixed factor
/// per frame; full scale lights the clip light; no input clears it; junk values read as silence.
pub(crate) fn update_input_meter(meter: &mut [f32; 2], clipped: &mut bool, read: Option<[f32; 2]>) {
    const FALL: f32 = 0.85;
    let Some(v) = read else {
        *meter = [0.0; 2];
        return;
    };
    for (m, x) in meter.iter_mut().zip(v) {
        let x = if x.is_finite() { x.abs() } else { 0.0 };
        *m = x.max(*m * FALL);
        if x >= 0.999 {
            *clipped = true;
        }
    }
}

/// A compact input level meter (left/right bars); click resets the clip light.
pub(crate) fn input_meter(app: &mut App, ui: &mut egui::Ui, width: f32) {
    use crate::theme;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 12.0), egui::Sense::click());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, theme::BACKGROUND);
    let clip_w = 6.0;
    let bars = egui::Rect::from_min_max(rect.min, egui::pos2(rect.max.x - clip_w - 2.0, rect.max.y));
    for (k, peak) in app.record.input_meter.iter().enumerate() {
        let db = rawdawg_dsp::math::lin_to_db(*peak).clamp(-60.0, 0.0);
        let frac = (db + 60.0) / 60.0;
        let y0 = bars.min.y + k as f32 * bars.height() / 2.0;
        let bar = egui::Rect::from_min_size(egui::pos2(bars.min.x, y0 + 0.5), egui::vec2(bars.width() * frac, bars.height() / 2.0 - 1.0));
        let color = if db > -1.0 {
            theme::ERROR
        } else if db > -6.0 {
            theme::WARNING
        } else {
            theme::ACCENT
        };
        painter.rect_filled(bar, 1.0, color);
    }
    let light = egui::Rect::from_min_max(egui::pos2(rect.max.x - clip_w, rect.min.y), rect.max);
    painter.rect_filled(light, 1.0, if app.record.input_clipped { theme::ERROR } else { theme::RAISED });
    let [l, r] = app.record.input_meter;
    let resp = resp.on_hover_text(format!(
        "Input level L {:.0} dB · R {:.0} dB{} (click to reset the clip light)",
        rawdawg_dsp::math::lin_to_db(l).max(-90.0),
        rawdawg_dsp::math::lin_to_db(r).max(-90.0),
        if app.record.input_clipped { " · clipped" } else { "" }
    ));
    if resp.clicked() {
        app.record.input_clipped = false;
    }
}

/// The window of the MIDI takes the project refused ([`RecordState::refused`]): why, and what can be
/// done. It cannot be closed without an answer: they are nowhere else. The project can be edited
/// behind it, to make room.
pub(crate) fn refused_takes_window(app: &mut App, ctx: &egui::Context) {
    use crate::theme;
    let Some(first) = app.record.refused.first() else { return };
    let (count, why) = (app.record.refused.len(), first.why.clone());
    let them = if count == 1 { "the recording".to_owned() } else { format!("the {count} recordings") };
    let asks = app.record.confirm_discard;
    let (mut retry, mut discard) = (false, false);
    egui::Window::new("Recording not in the project").collapsible(false).resizable(false).show(ctx, |ui| {
        ui.set_max_width(420.0);
        ui.colored_label(theme::WARNING, format!("The project does not take {them}: {why}"));
        if asks {
            ui.label(format!("Discard {them}? This cannot be undone."));
        } else {
            ui.label(format!("Make room in the project (delete what is too many), then try again. Saving, opening and closing wait until then, or until you discard {them}."));
        }
        ui.horizontal(|ui| {
            if asks {
                discard = ui.button("Discard for good").clicked();
                if ui.button("Keep").clicked() {
                    app.record.confirm_discard = false;
                }
            } else {
                retry = ui.button("Try again").clicked();
                if ui.button("Discard…").clicked() {
                    app.record.confirm_discard = true;
                }
            }
        });
    });
    if retry {
        app.retry_refused_takes();
    }
    if discard {
        app.record.refused.clear();
        app.record.confirm_discard = false;
        app.status_line = "Recording discarded".into();
    }
}

/// The measurement window: where the clicks landed, and Apply.
pub(crate) fn latency_window(app: &mut App, ctx: &egui::Context) {
    use crate::theme;
    let Some((_, result)) = app.record.latency_check.clone() else { return };
    let mut open = true;
    let mut apply = None;
    egui::Window::new("Recording latency").collapsible(false).resizable(false).open(&mut open).show(ctx, |ui| {
        match &result {
            Ok(m) => {
                let when = if m.late_ms.abs() < 0.05 {
                    "on the beat".to_owned()
                } else if m.late_ms > 0.0 {
                    format!("{:.1} ms late", m.late_ms)
                } else {
                    format!("{:.1} ms early", -m.late_ms)
                };
                ui.label(format!("The clicks land {when} ({} clicks, spread {:.1} ms).", m.clicks, m.spread_ms));
                if m.spread_ms > crate::calibrate::MAX_RELIABLE_SPREAD_MS {
                    ui.colored_label(theme::WARNING, "The clicks are irregular: this does not look like a loopback of the metronome. Check the cable, turn the metronome on, and record again.");
                }
                let new = (f64::from(app.prefs.record_offset_ms) + m.late_ms).clamp(-100.0, 100.0);
                ui.label(egui::RichText::new(format!("Recording offset now {:.1} ms; with the correction {new:.1} ms.", app.prefs.record_offset_ms)).color(theme::TEXT_SECONDARY));
                if ui.button("Apply to new recordings").clicked() {
                    apply = Some(m.late_ms);
                }
            }
            Err(e) => {
                ui.colored_label(theme::WARNING, format!("Could not measure: {e}"));
            }
        }
        ui.label(
            egui::RichText::new("How: turn the metronome on, connect an output to the input with a cable (or hold the microphone to a speaker), arm a track, record a few bars, then measure the take.")
                .small()
                .color(theme::TEXT_SECONDARY),
        );
    });
    if let Some(late) = apply {
        app.apply_latency_correction(late);
        open = false;
    }
    if !open {
        app.record.latency_check = None;
    }
}
