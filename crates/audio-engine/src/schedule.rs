//! Pattern/song note schedule compiled off-thread into frame positions.

use rawdawg_project::{ClipContent, Project};
use rawdawg_transport::TempoMap;
use rawdawg_types::units::{SampleRate, Tick};

/// A scheduled note with absolute project frame positions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScheduledNote {
    pub on_frame: i64,
    pub off_frame: i64,
    pub channel_index: u16,
    pub pitch: u8,
    pub velocity: f32,
    pub midi_channel: u8,
    /// Deterministic unique id within the schedule (index); the engine gives each attack its own.
    pub id: u32,
    /// The engine's: the stream frame its attack was staged at, once attacked (0 in a
    /// schedule). A panic of its channel staged after it ends it (`Engine::retire_panicked`).
    pub attacked: u64,
    /// What it owes its instrument at `off_frame` (a choke recorded with it, review 6405732212).
    pub owes: Owes,
    /// Its press order among the notes starting on its frame (`Note::order`; 0: none), before
    /// pitch.
    pub order: u32,
    /// Its unlatch keeps the press (`Note::unlatch_keeps`).
    pub unlatch_keeps: bool,
    /// Its unlatch leaves the steps sounding (`Note::unlatch_spares_steps`).
    pub unlatch_spares_steps: bool,
}

/// What a scheduled note owes its instrument next, at its `off_frame`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owes {
    /// Its key-up.
    Release,
    /// Its key-up, then a choke at this project frame (a note choked after its end:
    /// `Note::choke`). The schedule keeps the note until then.
    ReleaseThenChoke(i64),
    /// A choke: in place of its key-up (choked at or before its end), or after the key-up it
    /// already got.
    Choke,
    /// Its key-up, then its press leaves an arpeggiator's latch at this project frame (a
    /// recorded All Notes Off: `Note::unlatch`, review 6417011446).
    ReleaseThenUnlatch(i64),
    /// Its press leaves an arpeggiator's latch, after the key-up it already got.
    Unlatch,
}

impl Owes {
    /// What it owes after its key-up, and when (a choke or an unlatch), if anything.
    pub fn later(self) -> Option<(i64, Owes)> {
        match self {
            Owes::ReleaseThenChoke(c) => Some((c, Owes::Choke)),
            Owes::ReleaseThenUnlatch(u) => Some((u, Owes::Unlatch)),
            _ => None,
        }
    }
}

impl ScheduledNote {
    /// A note that sounds from `on` to `off`, choked at `choke` and its press unlatched at
    /// `unlatch` (`None`: not): its end and what it owes there. A choke at or before its end
    /// makes the end a choke (the note lasts to its end: lengthened, it is choked at its new
    /// end), and nothing follows (the choke takes the press from the latch too); otherwise the
    /// earlier of a later choke and the unlatch comes after the key-up (a choke on a tie), and
    /// the other is not sent: either takes the press from the latch, but for an unlatch that
    /// keeps it (`Note::unlatch_keeps`), whose later choke is lost (an accepted limitation of
    /// ADR 0020: nothing in the app sends a choke after a key-up today).
    pub fn ends(on: i64, off: i64, choke: Option<i64>, unlatch: Option<i64>) -> (i64, Owes) {
        let off = off.max(on + 1);
        match (choke, unlatch.map(|u| u.max(off))) {
            (Some(c), _) if c <= off => (off, Owes::Choke),
            (Some(c), Some(u)) if u < c => (off, Owes::ReleaseThenUnlatch(u)),
            (Some(c), _) => (off, Owes::ReleaseThenChoke(c)),
            (None, Some(u)) => (off, Owes::ReleaseThenUnlatch(u)),
            (None, None) => (off, Owes::Release),
        }
    }

    /// The event it owes at `at`: its release, its choke, or its unlatch.
    pub fn end_event(&self, at: u32) -> rawdawg_types::events::TimedEvent {
        use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
        let (note_id, pitch) = (self.id, self.pitch);
        let kind = match self.owes {
            Owes::Choke => EventKind::NoteChoke { note_id, pitch },
            Owes::Unlatch => EventKind::NoteUnlatch { note_id, pitch, keep: self.unlatch_keeps, end_steps: !self.unlatch_spares_steps },
            _ => EventKind::NoteOff { note_id, pitch },
        };
        TimedEvent::new(at, EventSource::Transport, self.midi_channel, kind)
    }
}

/// A recorded controller (CC, pitch bend, channel pressure of a pattern's expression lane) to
/// replay on a channel's instrument, absolute project frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScheduledController {
    pub frame: i64,
    pub channel_index: u16,
    pub midi_channel: u8,
    pub kind: rawdawg_project::ControllerKind,
}

impl ScheduledController {
    /// What the controller sets: its channel and MIDI channel, and the CC number (0–127), 128
    /// for pitch bend, 129 for channel pressure. A later value of the same key replaces it.
    pub fn key(&self) -> (u16, u8, u8) {
        let what = match self.kind {
            rawdawg_project::ControllerKind::Cc { cc, .. } => cc.min(127),
            rawdawg_project::ControllerKind::PitchBend { .. } => 128,
            rawdawg_project::ControllerKind::ChannelPressure { .. } => 129,
        };
        (self.channel_index, self.midi_channel, what)
    }

    /// The live event that plays it at block offset `at`.
    pub fn event(&self, at: u32) -> rawdawg_types::events::TimedEvent {
        use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
        let kind = match self.kind {
            rawdawg_project::ControllerKind::Cc { cc, value } => EventKind::Control { cc: cc.min(127), value: value.clamp(0.0, 1.0) },
            rawdawg_project::ControllerKind::PitchBend { value } => EventKind::PitchBend { value: value.clamp(-1.0, 1.0) },
            rawdawg_project::ControllerKind::ChannelPressure { value } => EventKind::ChannelPressure { value: value.clamp(0.0, 1.0) },
        };
        TimedEvent::new(at, EventSource::Transport, self.midi_channel, kind)
    }
}

/// How many controllers (keys, [`ScheduledController::key`]) a seek or loop restores; more in
/// one schedule are played but not restored (counted in `Schedule::unchased_controllers`).
pub const MAX_CHASED_CONTROLLERS: usize = 256;

/// Notes and controllers one schedule may hold: past it the Song schedule is refused (a
/// recoverable compile error), before anything is placed.
pub const MAX_SCHEDULED_EVENTS: u128 = 1 << 21;

impl ScheduledController {
    /// A value that only replaces the one before it: pitch bend, channel pressure and the
    /// continuous CCs. Not: the switches 64–69 (a sustain lift releases the notes it held, even
    /// when the pedal goes down again at the same sample), data entry and increment and the
    /// (N)RPN selects 6, 38, 96–101 (each one counts, in order) and the channel-mode messages
    /// 120–127 (actions, such as all notes off).
    pub fn overwrites(&self) -> bool {
        match self.kind {
            rawdawg_project::ControllerKind::Cc { cc, .. } => !matches!(cc, 6 | 38 | 64..=69 | 96..=101 | 120..=127),
            _ => true,
        }
    }

    /// An action that releases notes: All Sound Off (CC 120, every source's notes on its MIDI
    /// channel) or All Notes Off (CC 123, the transport's own there). Staged whatever the
    /// recorded controllers' room and the block's controller budget
    /// (`Engine::stage_scheduled_release`), and never left to a restore, which brings back no
    /// action (review 6381624428: a recorded CC 123 refused for room was lost, its notes
    /// sounding to their ends).
    pub fn is_release_action(&self) -> bool {
        matches!(self.kind, rawdawg_project::ControllerKind::Cc { cc: 120 | 123, .. })
    }

    /// A reset of all controllers (CC 121).
    pub fn is_controller_reset(&self) -> bool {
        matches!(self.kind, rawdawg_project::ControllerKind::Cc { cc: 121, .. })
    }

    /// The value a reset of all controllers (CC 121) on this channel leaves this controller at,
    /// when it is one the reset touches (MIDI's RP-015: bend centre, pressure and mod wheel off,
    /// expression full, the pedals up); `None` for the others (volume, pan, …), which keep theirs.
    pub fn reset_default(&self) -> Option<Self> {
        use rawdawg_project::ControllerKind::{Cc, ChannelPressure, PitchBend};
        let kind = match self.kind {
            PitchBend { .. } => PitchBend { value: 0.0 },
            ChannelPressure { .. } => ChannelPressure { value: 0.0 },
            Cc { cc: 1, .. } => Cc { cc: 1, value: 0.0 },
            Cc { cc: 11, .. } => Cc { cc: 11, value: 1.0 },
            Cc { cc: cc @ 64..=67, .. } => Cc { cc, value: 0.0 },
            _ => return None,
        };
        Some(Self { kind, ..*self })
    }

    /// What a reset of all controllers (this one, CC 121) writes on its channel: the default
    /// of every controller [`Self::reset_default`] covers, whether or not it was set before.
    pub fn reset_writes(&self) -> [Self; 8] {
        use rawdawg_project::ControllerKind::{Cc, ChannelPressure, PitchBend};
        [
            PitchBend { value: 0.0 },
            ChannelPressure { value: 0.0 },
            Cc { cc: 1, value: 0.0 },
            Cc { cc: 11, value: 1.0 },
            Cc { cc: 64, value: 0.0 },
            Cc { cc: 65, value: 0.0 },
            Cc { cc: 66, value: 0.0 },
            Cc { cc: 67, value: 0.0 },
        ]
        .map(|kind| Self { kind, ..*self })
    }

    /// A state a seek or loop restores: a value ([`Self::overwrites`]), a switch (64–69), or a
    /// reset of all controllers (121), restored in recorded order with the values so it still
    /// cancels the ones set before it. Not a sequence message or an action on voices: a
    /// restored all-notes-off or all-sound-off would cut the notes at every loop wrap.
    pub fn restorable(&self) -> bool {
        self.overwrites() || matches!(self.kind, rawdawg_project::ControllerKind::Cc { cc: 64..=69 | 121, .. })
    }
}

/// Controllers in playing order: by frame, recorded order kept within a frame (stable). Of
/// several values of one controller at one frame only the last is kept when each only replaces
/// the one before ([`ScheduledController::overwrites`]): the others would be replaced at the
/// same sample, so a flood of them costs the audio thread nothing. Pedal transitions and other
/// events whose every occurrence acts are all kept, in order.
fn sort_controllers(controllers: &mut Vec<ScheduledController>) {
    controllers.sort_by_key(|c| c.frame);
    let mut keep = vec![true; controllers.len()];
    let mut last_at: std::collections::HashMap<((u16, u8, u8), i64), usize> = std::collections::HashMap::new();
    for (i, c) in controllers.iter().enumerate().filter(|(_, c)| c.overwrites()) {
        if let Some(earlier) = last_at.insert((c.key(), c.frame), i) {
            keep[earlier] = false;
        }
    }
    let mut k = keep.iter();
    controllers.retain(|_| *k.next().expect("one flag per controller"));
}

/// For each controller key, the indices of its events in `controllers` (ascending), so a seek
/// finds the latest of each before the playhead with one binary search per key; and how many
/// keys past [`MAX_CHASED_CONTROLLERS`] are left out. Built with the plan, off the audio thread.
/// The keys of the restorable controllers (sorted), each key's event indices, and how many keys
/// are left out.
type ControllerIndex = (Vec<(u16, u8, u8)>, Vec<Vec<u32>>, usize);

/// The indices of the release actions (CC 120, CC 123) in `controllers`
/// ([`Schedule::release_actions`]).
fn index_release_actions(controllers: &[ScheduledController]) -> Vec<u32> {
    controllers.iter().enumerate().filter(|(_, c)| c.is_release_action()).map(|(i, _)| i as u32).collect()
}

fn index_controllers(controllers: &[ScheduledController]) -> ControllerIndex {
    let mut by_key: std::collections::BTreeMap<(u16, u8, u8), Vec<u32>> = std::collections::BTreeMap::new();
    for (i, c) in controllers.iter().enumerate().filter(|(_, c)| c.restorable()) {
        by_key.entry(c.key()).or_default().push(i as u32);
    }
    let left_out = by_key.len().saturating_sub(MAX_CHASED_CONTROLLERS);
    if left_out > 0 {
        log::warn!("{left_out} recorded controller(s) past {MAX_CHASED_CONTROLLERS} are not restored at a seek or loop");
    }
    let (keys, lists) = by_key.into_iter().take(MAX_CHASED_CONTROLLERS).unzip();
    (keys, lists, left_out)
}

/// A scheduled parameter value (automation), absolute project frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScheduledParam {
    pub frame: i64,
    /// Processor slot (see `plan::slot_layout`).
    pub slot: u16,
    pub id: rawdawg_types::ParamId,
    pub value: f32,
}

/// Linear automation segments are sampled every this many frames (the instrument
/// smooths in between); step points are exact.
pub const AUTOMATION_STEP_FRAMES: i64 = 64;
/// Upper bound of generated automation events per schedule.
pub const MAX_AUTOMATION_EVENTS: usize = 1 << 20;

/// Immutable compiled schedule, sorted by `on_frame` then deterministic order.
#[derive(Clone, Debug, Default)]
pub struct Schedule {
    pub notes: Vec<ScheduledNote>,
    /// Recorded controllers sorted by frame (the patterns' expression lanes, placed as their
    /// notes are).
    pub controllers: Vec<ScheduledController>,
    /// Per controller key, its events' indices in `controllers`: what a seek or loop restores
    /// from (at most [`MAX_CHASED_CONTROLLERS`] keys).
    pub controller_chase: Vec<Vec<u32>>,
    /// The key of each list of `controller_chase`, ascending (a restore finds a key's list,
    /// such as the reset of its channel, by binary search).
    pub controller_chase_keys: Vec<(u16, u8, u8)>,
    /// Controller keys past [`MAX_CHASED_CONTROLLERS`]: played, not restored at a seek.
    pub unchased_controllers: usize,
    /// The indices in `controllers` of the release actions (All Sound Off, CC 120; All Notes
    /// Off, CC 123), ascending: a block that skips its controllers past its budget still plays
    /// these (they end notes on their MIDI channel, and no restore brings an action back;
    /// reviews 6378680775, 6381624428).
    pub release_actions: Vec<u32>,
    /// Automation events sorted by frame (song automation clips; pattern automation in both modes).
    pub params: Vec<ScheduledParam>,
    /// Loop region in frames (pattern length in pattern mode; loop range or song end in song mode).
    pub loop_start_frame: i64,
    pub loop_end_frame: i64,
    pub loop_enabled: bool,
}

impl Schedule {
    /// Pattern mode: the selected pattern repeats with the tempo at tick 0.
    pub fn for_pattern(project: &Project, pattern_id: rawdawg_types::PatternId, tempo: &TempoMap, rate: SampleRate) -> Self {
        let Some(pat) = project.pattern(pattern_id) else { return Self::default() };
        // pattern mode uses the tempo at the playhead start (tick 0 of the pattern)
        let constant = TempoMap::constant(tempo.tempo_at(Tick::ZERO));
        let mut notes = Vec::new();
        let mut controllers = Vec::new();
        for lane in &pat.lanes {
            let Some(ci) = project.channels.iter().position(|c| c.id == lane.channel_id) else { continue };
            for n in &lane.notes {
                let on = constant.tick_to_frame(n.tick, rate);
                // (a choke past the pattern's end is never sent: the loop cuts the note there)
                // (one past the pattern's end is never sent, as a choke there)
                let at = |t: Option<Tick>| t.filter(|t| n.tick.0 + t.0 <= pat.length_ticks.0).map(|t| constant.tick_to_frame(Tick(n.tick.0 + t.0), rate));
                let (off, owes) = ScheduledNote::ends(on, constant.tick_to_frame(n.end_tick(), rate), at(n.choke), at(n.unlatch));
                notes.push(ScheduledNote {
                    on_frame: on,
                    off_frame: off,
                    channel_index: ci as u16,
                    pitch: n.pitch,
                    velocity: n.velocity,
                    midi_channel: n.channel,
                    id: 0,
                    attacked: 0,
                    owes,
                    order: n.order.unwrap_or(0),
                    unlatch_keeps: n.unlatch_keeps,
                    unlatch_spares_steps: n.unlatch_spares_steps,
                });
            }
            // the lane's expression, inside the pattern (it loops with it)
            for c in lane.controllers.iter().filter(|c| (0..pat.length_ticks.0.max(1)).contains(&c.tick.0)) {
                controllers.push(ScheduledController { frame: constant.tick_to_frame(c.tick, rate), channel_index: ci as u16, midi_channel: c.channel, kind: c.kind });
            }
        }
        finish(&mut notes);
        sort_controllers(&mut controllers);
        let (controller_chase_keys, controller_chase, unchased_controllers) = index_controllers(&controllers);
        let release_actions = index_release_actions(&controllers);
        // the pattern's own automation, looping with it
        let mut params: Vec<ScheduledParam> = Vec::new();
        let slots = crate::plan::slot_layout(project);
        let len = pat.length_ticks.0.max(1);
        for curve in project.automation.iter().filter(|c| c.pattern_id == Some(pattern_id) && playable(c)) {
            let Some(ci) = slots.iter().position(|i| *i == curve.target.instance_id) else { continue };
            let placement = Placement { start: 0, length: len, offset: 0, looped: false, period: len };
            emit_curve(curve, ci as u16, &placement, &|t| constant.tick_to_frame(Tick(t), rate), &mut params);
        }
        params.sort_by_key(|p| (p.frame, p.slot, p.id.0));
        Self {
            notes,
            controllers,
            controller_chase,
            controller_chase_keys,
            unchased_controllers,
            release_actions,
            params,
            loop_start_frame: 0,
            loop_end_frame: constant.tick_to_frame(pat.length_ticks, rate).max(1),
            loop_enabled: true,
        }
    }

    /// Value of a curve at `tick` (step/linear between points; held outside).
    pub fn curve_value(curve: &rawdawg_project::AutomationCurve, tick: i64) -> Option<f32> {
        let pts = &curve.points;
        if pts.is_empty() {
            return None;
        }
        if tick <= pts[0].tick.0 {
            return Some(pts[0].value);
        }
        let i = pts.partition_point(|p| p.tick.0 <= tick);
        if i >= pts.len() {
            return Some(pts[pts.len() - 1].value);
        }
        let (a, b) = (&pts[i - 1], &pts[i]);
        Some(match b.interpolation {
            rawdawg_project::Interpolation::Step => a.value,
            rawdawg_project::Interpolation::Linear => {
                let span = (b.tick.0 - a.tick.0).max(1) as f32;
                a.value + (b.value - a.value) * ((tick - a.tick.0) as f32 / span)
            }
        })
    }

    /// How many notes and controllers the Song schedule would place (an upper bound, counted
    /// without placing any): each pattern clip's repetitions times its lanes' events.
    /// The same clips and lanes the placement below walks ([`clip_plays`], a lane of an
    /// existing channel).
    ///
    /// The first and last pass count exactly what of them the clip keeps, the passes between
    /// them every event; a late entry adds the state [`entry_state`] carries in.
    pub fn song_events(project: &Project) -> u128 {
        let mut total: u128 = 0;
        let index = SongClips::of(project);
        for (i, clip) in project.clips.iter().enumerate().filter(|(i, _)| index.plays[*i]) {
            let ClipContent::Pattern { pattern_id, source_offset_ticks, looped } = &clip.content else { continue };
            let Some(pat) = project.pattern(*pattern_id) else { continue };
            let plen = pat.length_ticks.0.max(1);
            let (offset, length) = (source_offset_ticks.0, clip.length_ticks.0);
            let passes = clip_passes(length, offset, plen, *looped);
            for l in pat.lanes.iter().filter(|l| project.channels.iter().any(|c| c.id == l.channel_id)) {
                let first = pass_events(l, passes.start, plen, offset, length);
                let rest = match passes.end - passes.start {
                    1 => 0,
                    2 => pass_events(l, passes.start + 1, plen, offset, length),
                    n => pass_events(l, passes.end - 1, plen, offset, length).saturating_add(((n - 2) as u128).saturating_mul(playable_events(l, plen))),
                };
                total = total.saturating_add(first).saturating_add(rest);
                if !index.continues[i] {
                    total = total.saturating_add(entry_state(l, plen, offset, *looped, 0, 0).len() as u128);
                }
            }
        }
        total
    }

    /// Song mode: pattern clips placed on tracks, using the full tempo map. Refused, before
    /// anything is placed, when it would hold more than [`MAX_SCHEDULED_EVENTS`].
    pub fn for_song(project: &Project, tempo: &TempoMap, rate: SampleRate) -> Result<Self, String> {
        let events = Self::song_events(project);
        if events > MAX_SCHEDULED_EVENTS {
            return Err(format!("the song would play {events} notes and controllers (clips repeating their patterns); at most {MAX_SCHEDULED_EVENTS} are played"));
        }
        let mut notes = Vec::new();
        // each with its clip's precedence ([`SongClips::precedence`]), for controllers at one frame
        let mut tagged: Vec<((usize, usize), ScheduledController)> = Vec::new();
        let mut end_tick = Tick::ZERO;
        let index = SongClips::of(project);
        for (i, clip) in project.clips.iter().enumerate().filter(|(i, _)| index.plays[*i]) {
            let precedence = index.precedence[i];
            let clip_end = clip.start_tick + clip.length_ticks;
            if clip_end > end_tick {
                end_tick = clip_end;
            }
            let ClipContent::Pattern { pattern_id, source_offset_ticks, looped } = &clip.content else { continue };
            let Some(pat) = project.pattern(*pattern_id) else { continue };
            let plen = pat.length_ticks.0.max(1);
            // the repetitions meeting the clip's source window when looped; a single pass otherwise
            let passes = clip_passes(clip.length_ticks.0, source_offset_ticks.0, plen, *looped);
            for lane in &pat.lanes {
                let Some(ci) = project.channels.iter().position(|c| c.id == lane.channel_id) else { continue };
                // nothing to place: no walk through the clip's repetitions
                if lane.notes.is_empty() && !lane.controllers.iter().any(|c| (0..plen).contains(&c.tick.0)) {
                    continue;
                }
                // a clip entering the pattern past its start (a source offset) starts with the
                // expression recorded before that point, the latest of each controller, at the
                // clip's first frame: before an event recorded at the entry itself (pushed first,
                // the sort keeps the order) and before its notes (event rank). Found in the
                // pattern itself, not by walking the repetitions before the entry: the latest
                // before the entry's place in the pattern, or, for one entered on a later pass
                // of a looped clip, the latest anywhere in it
                let clip_frame = tempo.tick_to_frame(clip.start_tick, rate);
                if !index.continues[i] {
                    tagged.extend(entry_state(lane, plen, source_offset_ticks.0, *looped, ci as u16, clip_frame).into_iter().map(|c| (precedence, c)));
                }
                // the controllers a pass can place, picked once: the passes walk only these
                let playable: Vec<&rawdawg_project::ControllerEvent> = lane.controllers.iter().filter(|c| (0..plen).contains(&c.tick.0)).collect();
                for rep in passes.clone() {
                    for n in &lane.notes {
                        let local_on = n.tick.0 + rep * plen - source_offset_ticks.0;
                        if local_on < 0 || local_on >= clip.length_ticks.0 {
                            continue;
                        }
                        // (cut at the end of the source as the song plays it on: the clip's, or
                        // that of the clips that carry it on, so a split changes nothing)
                        let reach = index.reach[i];
                        let local_off = (n.end_tick().0 + rep * plen - source_offset_ticks.0).min(reach);
                        let on_tick = Tick(clip.start_tick.0 + local_on);
                        let off_tick = Tick(clip.start_tick.0 + local_off);
                        let on = tempo.tick_to_frame(on_tick, rate);
                        // (a choke past its pattern's end is never sent, as in Pattern mode;
                        // one past the end of the clip, and of the clips that carry it on, comes
                        // there, which cuts the note and what still sounds of it: a latched
                        // arpeggio stops with the clip)
                        let at = |t: Option<Tick>| {
                            t.filter(|t| n.tick.0 + t.0 <= plen)
                                .map(|t| (n.tick.0 + t.0 + rep * plen - source_offset_ticks.0).min(reach))
                                .map(|t| tempo.tick_to_frame(Tick(clip.start_tick.0 + t), rate))
                        };
                        // (an unlatch as a choke: past the pattern never, past the clip at its end)
                        let (off, owes) = ScheduledNote::ends(on, tempo.tick_to_frame(off_tick, rate), at(n.choke), at(n.unlatch));
                        notes.push(ScheduledNote {
                            on_frame: on,
                            off_frame: off,
                            channel_index: ci as u16,
                            pitch: n.pitch,
                            velocity: n.velocity,
                            midi_channel: n.channel,
                            id: 0,
                            attacked: 0,
                            owes,
                            order: n.order.unwrap_or(0),
                            unlatch_keeps: n.unlatch_keeps,
                            unlatch_spares_steps: n.unlatch_spares_steps,
                        });
                    }
                    // the lane's expression, placed and repeated as its notes are
                    for c in &playable {
                        let local = c.tick.0 + rep * plen - source_offset_ticks.0;
                        if local < 0 || local >= clip.length_ticks.0 {
                            continue;
                        }
                        let frame = tempo.tick_to_frame(Tick(clip.start_tick.0 + local), rate);
                        tagged.push((precedence, ScheduledController { frame, channel_index: ci as u16, midi_channel: c.channel, kind: c.kind }));
                    }
                }
            }
        }
        finish(&mut notes);
        // at one frame in precedence order (the last of one controller is the one kept), each
        // clip's in its own order
        tagged.sort_by_key(|(p, c)| (c.frame, *p));
        let mut controllers: Vec<ScheduledController> = tagged.into_iter().map(|(_, c)| c).collect();
        sort_controllers(&mut controllers);
        let (controller_chase_keys, controller_chase, unchased_controllers) = index_controllers(&controllers);
        let release_actions = index_release_actions(&controllers);
        // automation clips → parameter events (curves in Off mode are skipped)
        let mut params: Vec<ScheduledParam> = Vec::new();
        let slots = crate::plan::slot_layout(project);
        for (i, clip) in project.clips.iter().enumerate() {
            if !index.plays[i] {
                continue;
            }
            let ClipContent::Automation { curve_id, source_offset_ticks, looped } = &clip.content else { continue };
            let Some(curve) = project.automation.iter().find(|c| c.id == *curve_id) else { continue };
            // a pattern curve plays with its pattern's clips, never through an automation clip
            if !playable(curve) || curve.pattern_id.is_some() {
                continue;
            }
            let Some(ci) = slots.iter().position(|i| *i == curve.target.instance_id) else { continue };
            let period = curve.points.last().map(|p| p.tick.0).unwrap_or(0).max(1);
            let placement = Placement { start: clip.start_tick.0, length: clip.length_ticks.0, offset: source_offset_ticks.0, looped: *looped, period };
            emit_curve(curve, ci as u16, &placement, &|t| tempo.tick_to_frame(Tick(t), rate), &mut params);
        }
        // pattern automation plays inside every clip of its pattern, like the pattern's notes
        for (i, clip) in project.clips.iter().enumerate() {
            if !index.plays[i] {
                continue;
            }
            let ClipContent::Pattern { pattern_id, source_offset_ticks, looped } = &clip.content else { continue };
            let Some(pat) = project.pattern(*pattern_id) else { continue };
            for curve in project.automation.iter().filter(|c| c.pattern_id == Some(*pattern_id) && playable(c)) {
                let Some(ci) = slots.iter().position(|i| *i == curve.target.instance_id) else { continue };
                let placement =
                    Placement { start: clip.start_tick.0, length: clip.length_ticks.0, offset: source_offset_ticks.0, looped: *looped, period: pat.length_ticks.0.max(1) };
                emit_curve(curve, ci as u16, &placement, &|t| tempo.tick_to_frame(Tick(t), rate), &mut params);
            }
        }
        params.sort_by_key(|p| (p.frame, p.slot, p.id.0));
        let (ls, le, en) = match project.r#loop {
            Some(l) if l.enabled => (tempo.tick_to_frame(l.start_tick, rate), tempo.tick_to_frame(l.end_tick, rate), true),
            _ => (0, tempo.tick_to_frame(end_tick, rate).max(1), false),
        };
        Ok(Self {
            notes,
            controllers,
            controller_chase,
            controller_chase_keys,
            unchased_controllers,
            release_actions,
            params,
            loop_start_frame: ls,
            loop_end_frame: le.max(ls + 1),
            loop_enabled: en,
        })
    }
}

/// The events of a lane a pass can place: every note, and the controllers inside the pattern
/// (`[0, plen)`: one at its end, which the project allows, belongs to no pass). What a full pass
/// places, and what the placement walks the passes for.
fn playable_events(lane: &rawdawg_project::Lane, plen: i64) -> u128 {
    (lane.notes.len() + lane.controllers.iter().filter(|c| (0..plen).contains(&c.tick.0)).count()) as u128
}

/// What pass `rep` of a lane places in a clip entering its pattern (of `plen` ticks) at `offset`
/// for `length` ticks: the notes and controllers the placement keeps from it.
fn pass_events(lane: &rawdawg_project::Lane, rep: i64, plen: i64, offset: i64, length: i64) -> u128 {
    let kept = |tick: i64| (0..length).contains(&(tick + rep * plen - offset));
    let notes = lane.notes.iter().filter(|n| kept(n.tick.0)).count();
    let controllers = lane.controllers.iter().filter(|c| (0..plen).contains(&c.tick.0) && kept(c.tick.0)).count();
    (notes + controllers) as u128
}

/// The expression a clip entering its pattern late (`offset` ticks in) starts with, at its first
/// frame: of each restorable controller ([`ScheduledController::restorable`]) the latest value
/// recorded before the entry, in recorded order (so a reset of all controllers still cancels the
/// values set before it), before anything recorded at the entry itself. Found in the pattern,
/// not by walking the passes before it: before the entry's place in the pattern, or, for a
/// looped clip entered on a later pass, anywhere in it (this pass's events being later). Used by
/// the placement and by [`Schedule::song_events`] alike.
fn entry_state(lane: &rawdawg_project::Lane, plen: i64, offset: i64, looped: bool, channel_index: u16, clip_frame: i64) -> Vec<ScheduledController> {
    let offset = offset.max(0);
    if offset == 0 {
        return Vec::new();
    }
    let into = if looped { offset.rem_euclid(plen) } else { offset };
    let earlier_pass = looped && offset >= plen;
    // the restorable controllers before the entry, in recorded order (this pass's after the
    // earlier pass's; within one, by tick, then as recorded)
    // where an event was recorded (this pass, tick, index in the lane), and the event
    type Placed = ((bool, i64, usize), ScheduledController);
    let mut before: Vec<Placed> = lane
        .controllers
        .iter()
        .enumerate()
        .filter(|(_, c)| (0..plen).contains(&c.tick.0))
        .filter_map(|(i, c)| {
            let this_pass = c.tick.0 < into;
            let at = ScheduledController { frame: clip_frame, channel_index, midi_channel: c.channel, kind: c.kind };
            // a state, not a command: an all-sound-off recorded before the entry is not replayed
            ((this_pass || earlier_pass) && at.restorable()).then_some(((this_pass, c.tick.0, i), at))
        })
        .collect();
    before.sort_by_key(|(rank, _)| *rank);
    // the state they leave, applied in order: a value replaces its controller's; a reset of all
    // controllers sets the ones it touches to their defaults (and is not itself sent: replayed,
    // its pedal-up would release notes a later pedal-down holds in the whole clip)
    let mut state: std::collections::BTreeMap<(u16, u8, u8), Placed> = std::collections::BTreeMap::new();
    for (rank, c) in before {
        if c.is_controller_reset() {
            // the defaults of everything it covers, set before or not (a value after it replaces one)
            for d in c.reset_writes() {
                state.insert(d.key(), (rank, d));
            }
        } else {
            state.insert(c.key(), (rank, c));
        }
    }
    let mut state: Vec<_> = state.into_values().collect();
    state.sort_by_key(|(rank, _)| *rank);
    state.into_iter().map(|(_, c)| c).collect()
}

/// What the Song schedule knows of each clip of the project (by index), built once in one pass
/// over the clips, so neither the size check nor the placement scans the arrangement per clip.
pub struct SongClips {
    /// It plays: not muted, nor on a muted track ([`clip_plays`]).
    pub plays: Vec<bool>,
    /// It carries on where another playing clip of the same pattern stops, in the song and in
    /// the source (what Split makes): its entry is a seam, not a new start, so it gets no entry
    /// state ([`entry_state`]) and the song's merged timeline holds across it.
    pub continues: Vec<bool>,
    /// The ticks from each clip's start to the end of its source as the song plays it on: its
    /// own length, and that of each playing clip that carries on where it stops (a split's right
    /// half). A note of the clip, and its choke, are cut there, not at a seam (review 6415184228:
    /// a split ended the left half's notes at the split, though the right half plays on).
    pub reach: Vec<i64>,
    /// Which of two controllers at one frame (same instrument, channel and controller) wins: the
    /// higher. The clip's track's place in the playlist (lower tracks win), then its own place
    /// in the project's clip list (the later wins). Split keeps that place for both halves (the
    /// right inserted just after the left, `Command::InsertClip`), so a split never changes which
    /// value is heard; nothing here guesses which clip a piece came from.
    pub precedence: Vec<(usize, usize)>,
}

impl SongClips {
    pub fn of(project: &Project) -> Self {
        let tracks: std::collections::HashMap<rawdawg_types::TrackId, (usize, bool)> = project.tracks.iter().enumerate().map(|(i, t)| (t.id, (i, t.mute))).collect();
        let clips = &project.clips;
        let plays: Vec<bool> = clips.iter().map(|c| !c.muted && !tracks.get(&c.track_id).is_some_and(|t| t.1)).collect();
        // the clip that carries on each one: Split's right half (`Clip::split_from`), while it
        // still starts where its left half stops, on its track and in its source, and both play.
        // Only Split says so: two clips placed or trimmed to meet stay separate, as before
        // (review 6416545368: inferred from where clips lay, independent clips were joined and
        // notes of existing projects ran on past their clip). One pass over the clips
        let place: std::collections::HashMap<rawdawg_types::ClipId, usize> = clips.iter().enumerate().map(|(i, c)| (c.id, i)).collect();
        let mut next: Vec<Option<usize>> = vec![None; clips.len()];
        for (j, right) in clips.iter().enumerate() {
            let Some(i) = right.split_from.and_then(|id| place.get(&id).copied()) else { continue };
            let left = &clips[i];
            let carries_on = match (&left.content, &right.content) {
                (ClipContent::Pattern { pattern_id: lp, source_offset_ticks: lo, looped: ll }, ClipContent::Pattern { pattern_id: rp, source_offset_ticks: ro, looped: rl }) => {
                    lp == rp && ll == rl && ro.0 == lo.0 + left.length_ticks.0
                }
                _ => false,
            };
            if i != j
                && carries_on
                && plays[i]
                && plays[j]
                && left.length_ticks.0 > 0
                && right.track_id == left.track_id
                && right.start_tick.0 == left.end_tick().0
                && next[i].is_none()
            {
                next[i] = Some(j);
            }
        }
        // where each playing pattern clip stops: in the song, in its source, its pattern and loop.
        // Not a split's left half: its end is a seam Split made, not an end of a clip, and a clip
        // of another track entering there keeps its entry state, as before the split (review
        // 6417011446); the right half is a seam by its link
        let mut stops: std::collections::HashMap<(i64, i64, rawdawg_types::PatternId, bool), usize> = std::collections::HashMap::new();
        for (i, c) in clips.iter().enumerate() {
            if let ClipContent::Pattern { pattern_id, source_offset_ticks, looped } = &c.content
                && plays[i]
                && c.length_ticks.0 > 0
                && next[i].is_none()
            {
                stops.entry((c.start_tick.0 + c.length_ticks.0, source_offset_ticks.0 + c.length_ticks.0, *pattern_id, *looped)).or_insert(i);
            }
        }
        let before: Vec<Option<usize>> = clips
            .iter()
            .enumerate()
            .map(|(i, c)| match &c.content {
                ClipContent::Pattern { pattern_id, source_offset_ticks, looped } if source_offset_ticks.0 > 0 => {
                    stops.get(&(c.start_tick.0, source_offset_ticks.0, *pattern_id, *looped)).copied().filter(|j| *j != i)
                }
                _ => None,
            })
            .collect();
        let precedence = clips.iter().enumerate().map(|(i, c)| (tracks.get(&c.track_id).map_or(usize::MAX, |t| t.0), i)).collect();
        // from the latest start back: a continuation starts where its clip ends, later, so its
        // reach is known first (one pass)
        let mut order: Vec<usize> = (0..clips.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(clips[i].start_tick.0));
        let mut reach = vec![0i64; clips.len()];
        for &i in &order {
            reach[i] = match next[i] {
                Some(j) => clips[j].start_tick.0 - clips[i].start_tick.0 + reach[j],
                None => clips[i].length_ticks.0,
            };
        }
        let mut continues: Vec<bool> = before.iter().map(Option::is_some).collect();
        for j in next.iter().flatten() {
            continues[*j] = true;
        }
        Self { plays, continues, reach, precedence }
    }
}

/// The passes of a source of `period` ticks (a pattern, a curve) a clip plays: the repetitions
/// in the returned range meet its source window `[offset, offset + length)`; one pass (0) when
/// not looped. What the Song schedule places and what [`Schedule::song_events`] counts: a clip
/// entering late (a split's right half) neither walks nor is charged for the passes before it.
pub fn clip_passes(length: i64, offset: i64, period: i64, looped: bool) -> std::ops::Range<i64> {
    if !looped {
        return 0..1;
    }
    let (len, off, p) = (length.max(0), offset.max(0), period.max(1));
    let first = off / p;
    first..((off + len + p - 1) / p).max(first + 1)
}

/// Whether a clip plays in Song mode: not muted, nor on a muted track. What the Song schedule
/// places and what [`Schedule::song_events`] counts.
pub fn clip_plays(project: &Project, clip: &rawdawg_project::Clip) -> bool {
    !clip.muted && !project.tracks.iter().find(|t| t.id == clip.track_id).is_some_and(|t| t.mute)
}

/// Whether a curve plays at all (Off curves, orphans and empty curves do not).
fn playable(curve: &rawdawg_project::AutomationCurve) -> bool {
    !curve.disabled && curve.mode != rawdawg_project::AutomationMode::Off && !curve.points.is_empty()
}

/// Where a curve plays: from tick `start` for `length` ticks, entering the curve at `offset`
/// and, when `looped`, repeating every `period` ticks.
struct Placement {
    start: i64,
    length: i64,
    offset: i64,
    looped: bool,
    period: i64,
}

/// Parameter events of one curve placement: the chased value at the start, then step points
/// exactly and linear segments sampled every [`AUTOMATION_STEP_FRAMES`].
fn emit_curve(curve: &rawdawg_project::AutomationCurve, slot: u16, at: &Placement, frame_of: &dyn Fn(i64) -> i64, params: &mut Vec<ScheduledParam>) {
    let id = rawdawg_types::ParamId(curve.target.param_id);
    let (start, offset, plen) = (at.start, at.offset, at.period.max(1));
    let clip_end = start + at.length;
    let passes = clip_passes(at.length, offset, plen, at.looped);
    let push = |frame: i64, value: f32, params: &mut Vec<ScheduledParam>| {
        if params.len() < MAX_AUTOMATION_EVENTS {
            params.push(ScheduledParam { frame, slot, id, value: value.clamp(0.0, 1.0) });
        }
    };
    // value at the clip start (chase into the curve)
    let entry = if at.looped { offset.rem_euclid(plen) } else { offset };
    if let Some(v) = Schedule::curve_value(curve, entry) {
        push(frame_of(start), v, params);
    }
    for rep in passes {
        // each repetition starts the curve again from its beginning
        let restart = start + rep * plen - offset;
        if rep > 0
            && restart > start
            && restart < clip_end
            && let Some(v) = Schedule::curve_value(curve, 0)
        {
            push(frame_of(restart), v, params);
        }
        for w in curve.points.windows(2) {
            let (a, b) = (&w[0], &w[1]);
            let ta = start + a.tick.0 + rep * plen - offset;
            let tb = start + b.tick.0 + rep * plen - offset;
            if tb <= start || ta >= clip_end {
                continue;
            }
            match b.interpolation {
                rawdawg_project::Interpolation::Step => {
                    if tb < clip_end && tb > start {
                        push(frame_of(tb), b.value, params);
                    }
                }
                rawdawg_project::Interpolation::Linear => {
                    let (fa, fb) = (frame_of(ta), frame_of(tb));
                    let (f_lo, f_hi) = (frame_of(start), frame_of(clip_end));
                    let span_frames = (fb - fa).max(1);
                    let step = AUTOMATION_STEP_FRAMES.max(span_frames / 4096);
                    let mut f = fa + step;
                    while f < fb {
                        if f > f_lo && f < f_hi {
                            let v = a.value + (b.value - a.value) * ((f - fa) as f32 / span_frames as f32);
                            push(f, v, params);
                        }
                        f += step;
                    }
                    if fb > f_lo && fb < f_hi {
                        push(fb, b.value, params);
                    }
                }
            }
        }
    }
}

fn finish(notes: &mut [ScheduledNote]) {
    // (notes starting together in the order they were pressed, then by MIDI channel and pitch,
    // as the transport's attacks of a frame always reached their instrument: the engine attacks
    // them in this order, with increasing ids, reviews 6417011446 and 6418077480)
    notes.sort_by_key(|n| (n.on_frame, n.channel_index, n.order, n.midi_channel, n.pitch));
    for (i, n) in notes.iter_mut().enumerate() {
        n.id = i as u32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawdawg_project::Note;
    use rawdawg_types::NoteId;

    #[test]
    fn pattern_schedule_frames_at_120bpm() {
        let mut p = Project::new_default("t", serde_json::json!({}));
        let pid = p.patterns[0].id;
        let lane = &mut p.patterns[0].lanes[0];
        lane.notes.push(Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(960),
            duration_ticks: Tick(480),
            pitch: 60,
            velocity: 0.5,
            channel: 0,
        });
        lane.notes.push(Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(0),
            duration_ticks: Tick(240),
            pitch: 64,
            velocity: 0.5,
            channel: 0,
        });
        let s = Schedule::for_pattern(&p, pid, &p.tempo_map().unwrap(), SampleRate(48_000));
        assert_eq!(s.notes.len(), 2);
        assert_eq!(s.notes[0].on_frame, 0);
        assert_eq!(s.notes[0].off_frame, 6000);
        assert_eq!(s.notes[1].on_frame, 24_000);
        assert_eq!(s.notes[1].off_frame, 36_000);
        assert_eq!(s.loop_end_frame, 96_000);
        assert!(s.loop_enabled);
    }
}
