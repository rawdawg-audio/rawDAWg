//! Typed, validated, invertible commands and undo history (ARCHITECTURE.md §7).
//!
//! Every persistent edit is a [`Command`]. `apply` validates, mutates and
//! returns the inverse command. Gestures (`begin_gesture` … `commit_gesture`)
//! coalesce many preview applications into one undo entry.

use crate::model::*;
use rawdawg_types::ids::*;
use rawdawg_types::units::{Db, Pan, Tick, UsPerQuarter};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    #[error("unknown {kind} {id}")]
    Unknown { kind: &'static str, id: String },
    #[error("invalid value: {0}")]
    Invalid(String),
    /// Something a project holds only so many of is full.
    #[error("{0}")]
    Full(String),
    #[error("would leave project invalid: {0}")]
    Validation(String),
    #[error("nothing to undo")]
    NothingToUndo,
    #[error("nothing to redo")]
    NothingToRedo,
    #[error("a gesture is already active")]
    GestureActive,
    #[error("no gesture is active")]
    NoGesture,
    #[error("another edit is under way")]
    NotGestureOwner,
    #[error("the project is being saved; changes wait until that is done")]
    Held,
}

/// All persistent edits. Each variant is invertible.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    RenameProject {
        name: String,
    },
    SetTempo {
        index: usize,
        us_per_quarter: UsPerQuarter,
    },
    /// Replace the whole tempo map (validated: sorted, first point at tick 0, ranges).
    SetTempoMap {
        tempo: Vec<TempoPoint>,
    },
    /// Replace the whole meter map (validated).
    SetMeterMap {
        meter: Vec<MeterPoint>,
    },
    AddChannel {
        channel: Channel,
        index: Option<usize>,
    },
    RemoveChannel {
        id: ChannelId,
    },
    RenameChannel {
        id: ChannelId,
        name: String,
    },
    SetChannelGain {
        id: ChannelId,
        gain_db: Db,
    },
    SetChannelPan {
        id: ChannelId,
        pan: Pan,
    },
    SetChannelMute {
        id: ChannelId,
        mute: bool,
    },
    SetChannelSolo {
        id: ChannelId,
        solo: bool,
    },
    MoveChannel {
        id: ChannelId,
        to_index: usize,
    },
    SetChannelMixer {
        id: ChannelId,
        mixer_id: MixerChannelId,
    },
    /// Replace an instance's native/opaque state (synth edits, preset load, parameter commits).
    SetInstanceState {
        instance_id: InstanceId,
        state_version: u32,
        state: Value,
    },
    /// Record which user preset an instance's state comes from (a preset load, a Save as preset);
    /// sound edits never change it (ADR 0016).
    SetInstancePreset {
        instance_id: InstanceId,
        preset: Option<PresetRef>,
    },
    SetInstanceBypass {
        instance_id: InstanceId,
        bypass: bool,
    },
    SetInstanceMix {
        instance_id: InstanceId,
        mix: f32,
    },
    AddPattern {
        pattern: Pattern,
    },
    RemovePattern {
        id: PatternId,
    },
    RenamePattern {
        id: PatternId,
        name: String,
    },
    SetPatternLength {
        id: PatternId,
        length_ticks: Tick,
        steps: u16,
        step_ticks: Tick,
    },
    SelectPattern {
        id: Option<PatternId>,
    },
    AddNotes {
        pattern_id: PatternId,
        channel_id: ChannelId,
        notes: Vec<Note>,
    },
    RemoveNotes {
        pattern_id: PatternId,
        channel_id: ChannelId,
        note_ids: Vec<NoteId>,
    },
    /// Takes away a channel's lane that holds nothing: the undo of notes added into a lane the
    /// pattern did not have (a saved pattern may omit a channel's lane), so the pattern is again
    /// exactly as it was.
    RemoveLane {
        pattern_id: PatternId,
        channel_id: ChannelId,
    },
    /// Puts an empty lane back at its place among the pattern's lanes (the undo of `RemoveLane`).
    InsertLane {
        pattern_id: PatternId,
        lane: Lane,
        index: usize,
    },
    AddControllerEvents {
        pattern_id: PatternId,
        channel_id: ChannelId,
        events: Vec<ControllerEvent>,
    },
    RemoveControllerEvents {
        pattern_id: PatternId,
        channel_id: ChannelId,
        ids: Vec<ControllerEventId>,
    },
    /// Set a lane's whole controller list, exactly as given: the undo of Clear controllers and
    /// of Delete channel, and Duplicate channel's copy. It holds the events to the rules a saved
    /// project is loaded under, not a new recording's: a pattern shortened after its recording
    /// keeps the controllers past its new end (lengthening it again uncovers them), and a lane
    /// stored with two events of one id comes back as it was (only new recordings refuse that).
    SetLaneControllers {
        pattern_id: PatternId,
        channel_id: ChannelId,
        controllers: Vec<ControllerEvent>,
    },
    /// Replace notes by id (move/resize/velocity edits).
    UpdateNotes {
        pattern_id: PatternId,
        channel_id: ChannelId,
        notes: Vec<Note>,
    },
    AddTrack {
        track: Track,
        index: Option<usize>,
    },
    RemoveTrack {
        id: TrackId,
    },
    RenameTrack {
        id: TrackId,
        name: String,
    },
    SetTrackMute {
        id: TrackId,
        mute: bool,
    },
    SetTrackMixer {
        id: TrackId,
        mixer_id: Option<MixerChannelId>,
    },
    SetTrackSolo {
        id: TrackId,
        solo: bool,
    },
    AddClip {
        clip: Clip,
    },
    /// A clip at `index` in the project's clip list (clamped to its end): where it decides,
    /// against other clips on its track, whose controller value plays at one moment (the later
    /// in the list wins). Split puts the right half just after the left; undoing a removal puts
    /// a clip back where it was.
    InsertClip {
        clip: Clip,
        index: usize,
    },
    RemoveClip {
        id: ClipId,
    },
    UpdateClip {
        clip: Clip,
    },
    AddMixerChannel {
        channel: MixerChannel,
        index: Option<usize>,
    },
    RemoveMixerChannel {
        id: MixerChannelId,
    },
    SetMixerGain {
        id: MixerChannelId,
        gain_db: Db,
    },
    RenameMixerChannel {
        id: MixerChannelId,
        name: String,
    },
    SetMixerPan {
        id: MixerChannelId,
        pan: Pan,
    },
    SetMixerMute {
        id: MixerChannelId,
        mute: bool,
    },
    SetMixerSolo {
        id: MixerChannelId,
        solo: bool,
    },
    SetMixerOutput {
        id: MixerChannelId,
        output_id: Option<MixerChannelId>,
    },
    SetMixerSends {
        id: MixerChannelId,
        sends: Vec<Send>,
    },
    AddInsert {
        mixer_id: MixerChannelId,
        instance: Instance,
        index: Option<usize>,
    },
    /// Replace a channel's instrument (native or hosted); the old instance is kept in the
    /// inverse, references to it (automation, MIDI mappings) are orphaned with undo.
    SetInstrument {
        channel_id: ChannelId,
        instance: Instance,
    },
    RemoveInsert {
        mixer_id: MixerChannelId,
        instance_id: InstanceId,
    },
    MoveInsert {
        mixer_id: MixerChannelId,
        instance_id: InstanceId,
        to_index: usize,
    },
    SetMasterProtection {
        enabled: bool,
    },
    SetLoop {
        range: Option<LoopRange>,
    },
    AddAutomationCurve {
        curve: AutomationCurve,
    },
    RemoveAutomationCurve {
        id: CurveId,
    },
    UpdateAutomationCurve {
        curve: AutomationCurve,
    },
    AddAsset {
        asset: Asset,
    },
    /// Inverse of `AddAsset` (not meant to be issued directly).
    RemoveAssetInternal {
        id: AssetId,
        idx: usize,
    },
    /// Inverse of `RemoveAssetInternal` (not meant to be issued directly): the asset comes back at
    /// its place in the list.
    InsertAssetInternal {
        asset: Asset,
        idx: usize,
    },
    SetMidiMappings {
        mappings: Vec<MidiMapping>,
    },
    /// Relink with different content: swap the asset entry and rewrite every reference
    /// (audio clips, instrument and insert states) from `old` to `new.id`. When the project
    /// holds `new` already, the references go to that entry and `old`'s goes.
    ReplaceAsset {
        old: AssetId,
        new: Asset,
    },
    /// Several commands applied atomically as one undo entry.
    Batch {
        commands: Vec<Command>,
    },
}

/// Rewrite every occurrence of an asset id inside a JSON state (sampler/SF2 `asset_id`,
/// convolution `ir_asset`, anything else that stores the hex id as a string).
fn rewrite_asset_refs(v: &mut Value, old: &str, new: &str) -> usize {
    match v {
        Value::String(s) if s == old => {
            *s = new.to_owned();
            1
        }
        Value::Array(items) => items.iter_mut().map(|i| rewrite_asset_refs(i, old, new)).sum(),
        Value::Object(map) => map.values_mut().map(|i| rewrite_asset_refs(i, old, new)).sum(),
        _ => 0,
    }
}

/// After an instance disappears: its automation curves become disabled orphans (kept, with
/// their points) and its MIDI mappings are dropped. Returns the commands that restore both
/// (appended to the removal's inverse).
fn orphan_references(p: &mut Project, instance_id: InstanceId) -> Vec<Command> {
    let mut restores = Vec::new();
    for c in p.automation.iter_mut().filter(|c| c.target.instance_id == instance_id && !c.disabled) {
        restores.push(Command::UpdateAutomationCurve { curve: c.clone() });
        c.disabled = true;
    }
    if p.midi_mappings.iter().any(|m| m.target.instance_id == instance_id) {
        let old = p.midi_mappings.clone();
        p.midi_mappings.retain(|m| m.target.instance_id != instance_id);
        restores.push(Command::SetMidiMappings { mappings: old });
    }
    restores
}

fn unknown<T: std::fmt::Display>(kind: &'static str, id: T) -> CommandError {
    CommandError::Unknown { kind, id: id.to_string() }
}

impl Command {
    /// Apply to the project, returning the inverse. On error the project is unchanged
    /// (the implementation validates before mutating; multi-step batches roll back).
    pub fn apply(self, p: &mut Project) -> Result<Command, CommandError> {
        match self {
            Command::RenameProject { name } => {
                let old = std::mem::replace(&mut p.name, name);
                Ok(Command::RenameProject { name: old })
            }
            Command::SetTempo { index, us_per_quarter } => {
                if !us_per_quarter.is_valid() {
                    return Err(CommandError::Invalid("tempo out of range".into()));
                }
                let t = p.tempo.get_mut(index).ok_or_else(|| unknown("tempo point", index))?;
                let old = std::mem::replace(&mut t.us_per_quarter, us_per_quarter);
                Ok(Command::SetTempo { index, us_per_quarter: old })
            }
            Command::SetTempoMap { tempo } => {
                if tempo.is_empty() || tempo.iter().any(|t| !t.us_per_quarter.is_valid() || t.tick.0 < 0) {
                    return Err(CommandError::Invalid("tempo map".into()));
                }
                let old = std::mem::replace(&mut p.tempo, tempo);
                if let Err(e) = p.tempo_map() {
                    p.tempo = old;
                    return Err(CommandError::Invalid(format!("tempo map: {e}")));
                }
                Ok(Command::SetTempoMap { tempo: old })
            }
            Command::SetMeterMap { meter } => {
                if meter.is_empty() || meter.iter().any(|m| !m.meter().is_valid() || m.tick.0 < 0) {
                    return Err(CommandError::Invalid("meter map".into()));
                }
                let old = std::mem::replace(&mut p.meter, meter);
                if let Err(e) = p.meter_map() {
                    p.meter = old;
                    return Err(CommandError::Invalid(format!("meter map: {e}")));
                }
                Ok(Command::SetMeterMap { meter: old })
            }
            Command::AddChannel { channel, index } => {
                if p.channel(channel.id).is_some() {
                    return Err(CommandError::Invalid("channel id already exists".into()));
                }
                if p.mixer_channel(channel.mixer_id).is_none() {
                    return Err(unknown("mixer channel", channel.mixer_id));
                }
                let id = channel.id;
                let idx = index.unwrap_or(p.channels.len()).min(p.channels.len());
                p.channels.insert(idx, channel);
                // every pattern gets a lane for the channel
                for pat in &mut p.patterns {
                    if !pat.lanes.iter().any(|l| l.channel_id == id) {
                        pat.lanes.push(Lane { channel_id: id, notes: vec![], controllers: vec![] });
                    }
                }
                Ok(Command::RemoveChannel { id })
            }
            Command::RemoveChannel { id } => {
                let idx = p.channels.iter().position(|c| c.id == id).ok_or_else(|| unknown("channel", id))?;
                let channel = p.channels.remove(idx);
                let instance_id = channel.instrument.id;
                let mut orphan_restores = orphan_references(p, instance_id);
                // Lanes with data are preserved in the inverse through a batch.
                let mut restores = Vec::new();
                for pat in &mut p.patterns {
                    if let Some(li) = pat.lanes.iter().position(|l| l.channel_id == id) {
                        let lane = pat.lanes.remove(li);
                        if !lane.notes.is_empty() {
                            restores.push(Command::AddNotes { pattern_id: pat.id, channel_id: id, notes: lane.notes });
                        }
                        // the lane's recorded expression comes back with its notes
                        if !lane.controllers.is_empty() {
                            restores.push(Command::SetLaneControllers { pattern_id: pat.id, channel_id: id, controllers: lane.controllers });
                        }
                    }
                }
                let mut cmds = vec![Command::AddChannel { channel, index: Some(idx) }];
                cmds.extend(restores);
                cmds.append(&mut orphan_restores);
                Ok(Command::Batch { commands: cmds })
            }
            Command::RenameChannel { id, name } => {
                let c = p.channel_mut(id).ok_or_else(|| unknown("channel", id))?;
                let old = std::mem::replace(&mut c.name, name);
                Ok(Command::RenameChannel { id, name: old })
            }
            Command::SetChannelGain { id, gain_db } => {
                if !gain_db.is_valid() {
                    return Err(CommandError::Invalid("gain".into()));
                }
                let c = p.channel_mut(id).ok_or_else(|| unknown("channel", id))?;
                let old = std::mem::replace(&mut c.gain_db, gain_db);
                Ok(Command::SetChannelGain { id, gain_db: old })
            }
            Command::SetChannelPan { id, pan } => {
                if !pan.is_valid() {
                    return Err(CommandError::Invalid("pan".into()));
                }
                let c = p.channel_mut(id).ok_or_else(|| unknown("channel", id))?;
                let old = std::mem::replace(&mut c.pan, pan);
                Ok(Command::SetChannelPan { id, pan: old })
            }
            Command::SetChannelMute { id, mute } => {
                let c = p.channel_mut(id).ok_or_else(|| unknown("channel", id))?;
                let old = std::mem::replace(&mut c.mute, mute);
                Ok(Command::SetChannelMute { id, mute: old })
            }
            Command::SetChannelSolo { id, solo } => {
                let c = p.channel_mut(id).ok_or_else(|| unknown("channel", id))?;
                let old = std::mem::replace(&mut c.solo, solo);
                Ok(Command::SetChannelSolo { id, solo: old })
            }
            Command::MoveChannel { id, to_index } => {
                let from = p.channels.iter().position(|c| c.id == id).ok_or_else(|| unknown("channel", id))?;
                let to = to_index.min(p.channels.len() - 1);
                let c = p.channels.remove(from);
                p.channels.insert(to, c);
                Ok(Command::MoveChannel { id, to_index: from })
            }
            Command::SetChannelMixer { id, mixer_id } => {
                if p.mixer_channel(mixer_id).is_none() {
                    return Err(unknown("mixer channel", mixer_id));
                }
                let c = p.channel_mut(id).ok_or_else(|| unknown("channel", id))?;
                let old = std::mem::replace(&mut c.mixer_id, mixer_id);
                Ok(Command::SetChannelMixer { id, mixer_id: old })
            }
            Command::SetInstanceState { instance_id, state_version, state } => {
                if state_version == 0 {
                    return Err(CommandError::Invalid("state_version".into()));
                }
                let i = p.instance_mut(instance_id).ok_or_else(|| unknown("instance", instance_id))?;
                let old_v = std::mem::replace(&mut i.state_version, state_version);
                let old = std::mem::replace(&mut i.state, state);
                Ok(Command::SetInstanceState { instance_id, state_version: old_v, state: old })
            }
            Command::SetInstancePreset { instance_id, preset } => {
                let i = p.instance_mut(instance_id).ok_or_else(|| unknown("instance", instance_id))?;
                let old = std::mem::replace(&mut i.preset, preset);
                Ok(Command::SetInstancePreset { instance_id, preset: old })
            }
            Command::SetInstanceBypass { instance_id, bypass } => {
                let i = p.instance_mut(instance_id).ok_or_else(|| unknown("instance", instance_id))?;
                let old = std::mem::replace(&mut i.bypass, bypass);
                Ok(Command::SetInstanceBypass { instance_id, bypass: old })
            }
            Command::SetInstanceMix { instance_id, mix } => {
                if !mix.is_finite() || !(0.0..=1.0).contains(&mix) {
                    return Err(CommandError::Invalid("mix".into()));
                }
                let i = p.instance_mut(instance_id).ok_or_else(|| unknown("instance", instance_id))?;
                let old = std::mem::replace(&mut i.mix, mix);
                Ok(Command::SetInstanceMix { instance_id, mix: old })
            }
            Command::AddPattern { mut pattern } => {
                if p.pattern(pattern.id).is_some() {
                    return Err(CommandError::Invalid("pattern id already exists".into()));
                }
                if pattern.length_ticks.0 <= 0 || pattern.steps == 0 || pattern.step_ticks.0 <= 0 {
                    return Err(CommandError::Invalid("pattern length".into()));
                }
                if let Some(n) = pattern.lanes.iter().flat_map(|l| &l.notes).find(|n| n.end_tick() > pattern.length_ticks) {
                    return Err(CommandError::Invalid(format!("note {} extends past pattern end", n.id)));
                }
                for c in &p.channels {
                    if !pattern.lanes.iter().any(|l| l.channel_id == c.id) {
                        pattern.lanes.push(Lane { channel_id: c.id, notes: vec![], controllers: vec![] });
                    }
                }
                let id = pattern.id;
                p.patterns.push(pattern);
                Ok(Command::RemovePattern { id })
            }
            Command::RemovePattern { id } => {
                let idx = p.patterns.iter().position(|x| x.id == id).ok_or_else(|| unknown("pattern", id))?;
                if p.clips.iter().any(|c| matches!(&c.content, ClipContent::Pattern { pattern_id, .. } if *pattern_id == id)) {
                    return Err(CommandError::Invalid("pattern is used by clips; remove them first".into()));
                }
                let pattern = p.patterns.remove(idx);
                let mut cmds = vec![Command::AddPattern { pattern }];
                // its pattern automation goes with it (and comes back on undo)
                let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut p.automation).into_iter().partition(|c| c.pattern_id == Some(id));
                p.automation = kept;
                cmds.extend(gone.into_iter().map(|curve| Command::AddAutomationCurve { curve }));
                if p.selected_pattern == Some(id) {
                    let new_sel = p.patterns.first().map(|x| x.id);
                    p.selected_pattern = new_sel;
                    cmds.push(Command::SelectPattern { id: Some(id) });
                }
                Ok(Command::Batch { commands: cmds })
            }
            Command::RenamePattern { id, name } => {
                let x = p.pattern_mut(id).ok_or_else(|| unknown("pattern", id))?;
                let old = std::mem::replace(&mut x.name, name);
                Ok(Command::RenamePattern { id, name: old })
            }
            Command::SetPatternLength { id, length_ticks, steps, step_ticks } => {
                if length_ticks.0 <= 0 || steps == 0 || step_ticks.0 <= 0 {
                    return Err(CommandError::Invalid("pattern length".into()));
                }
                let x = p.pattern_mut(id).ok_or_else(|| unknown("pattern", id))?;
                if x.lanes.iter().any(|l| l.notes.iter().any(|n| n.end_tick() > length_ticks)) {
                    return Err(CommandError::Invalid("notes extend past the new length; delete or move them first".into()));
                }
                let old = (x.length_ticks, x.steps, x.step_ticks);
                x.length_ticks = length_ticks;
                x.steps = steps;
                x.step_ticks = step_ticks;
                Ok(Command::SetPatternLength { id, length_ticks: old.0, steps: old.1, step_ticks: old.2 })
            }
            Command::SelectPattern { id } => {
                if let Some(i) = id
                    && p.pattern(i).is_none()
                {
                    return Err(unknown("pattern", i));
                }
                let old = std::mem::replace(&mut p.selected_pattern, id);
                Ok(Command::SelectPattern { id: old })
            }
            Command::AddControllerEvents { pattern_id, channel_id, events } => {
                let length = p.pattern(pattern_id).ok_or_else(|| unknown("pattern", pattern_id))?.length_ticks;
                if p.channel(channel_id).is_none() {
                    return Err(unknown("channel", channel_id));
                }
                for e in &events {
                    let v = match e.kind {
                        ControllerKind::Cc { cc, value } => {
                            if cc > 127 {
                                return Err(CommandError::Invalid("controller number".into()));
                            }
                            value
                        }
                        ControllerKind::PitchBend { value } => value.abs(),
                        ControllerKind::ChannelPressure { value } => value,
                    };
                    if e.tick.0 < 0 || e.tick > length || e.channel > 15 || !v.is_finite() || !(0.0..=1.0).contains(&v) {
                        return Err(CommandError::Invalid(format!("controller event {}", e.id)));
                    }
                }
                // a new recording's ids are new: none in the lane, none twice (one pass over a
                // set, a lane can hold many events); checked before anything changes. Stored
                // lanes that have an id twice load and restore as they are (`SetLaneControllers`)
                let pat = p.pattern(pattern_id).expect("checked");
                let mut seen: std::collections::HashSet<ControllerEventId> =
                    pat.lanes.iter().filter(|l| l.channel_id == channel_id).flat_map(|l| l.controllers.iter().map(|x| x.id)).collect();
                if !events.iter().all(|e| seen.insert(e.id)) {
                    return Err(CommandError::Invalid("controller event id already exists".into()));
                }
                let pat = p.pattern_mut(pattern_id).expect("checked");
                let lane = match pat.lanes.iter().position(|l| l.channel_id == channel_id) {
                    Some(i) => &mut pat.lanes[i],
                    None => {
                        pat.lanes.push(Lane { channel_id, notes: vec![], controllers: vec![] });
                        pat.lanes.last_mut().expect("just pushed")
                    }
                };
                let ids: Vec<ControllerEventId> = events.iter().map(|e| e.id).collect();
                lane.controllers.extend(events);
                lane.controllers.sort_by_key(|e| e.tick.0);
                Ok(Command::RemoveControllerEvents { pattern_id, channel_id, ids })
            }
            Command::RemoveControllerEvents { pattern_id, channel_id, ids } => {
                let pat = p.pattern_mut(pattern_id).ok_or_else(|| unknown("pattern", pattern_id))?;
                let lane = pat.lanes.iter_mut().find(|l| l.channel_id == channel_id).ok_or_else(|| unknown("lane", channel_id))?;
                // the undo puts the lane's list back exactly as it was
                let before = lane.controllers.clone();
                lane.controllers.retain(|e| !ids.contains(&e.id));
                Ok(Command::SetLaneControllers { pattern_id, channel_id, controllers: before })
            }
            Command::SetLaneControllers { pattern_id, channel_id, controllers } => {
                if p.pattern(pattern_id).is_none() {
                    return Err(unknown("pattern", pattern_id));
                }
                if p.channel(channel_id).is_none() {
                    return Err(unknown("channel", channel_id));
                }
                // the rules `validate` holds a loaded project to: no limit at the pattern's end,
                // no check of the ids
                for e in &controllers {
                    if !crate::validate::controller_event_ok(e) {
                        return Err(CommandError::Invalid(format!("controller event {}", e.id)));
                    }
                }
                let pat = p.pattern_mut(pattern_id).expect("checked");
                let lane = match pat.lanes.iter().position(|l| l.channel_id == channel_id) {
                    Some(i) => &mut pat.lanes[i],
                    None if controllers.is_empty() => return Ok(Command::Batch { commands: vec![] }),
                    None => {
                        pat.lanes.push(Lane { channel_id, notes: vec![], controllers: vec![] });
                        pat.lanes.last_mut().expect("just pushed")
                    }
                };
                let before = std::mem::replace(&mut lane.controllers, controllers);
                Ok(Command::SetLaneControllers { pattern_id, channel_id, controllers: before })
            }
            Command::AddNotes { pattern_id, channel_id, notes } => {
                let length = p.pattern(pattern_id).ok_or_else(|| unknown("pattern", pattern_id))?.length_ticks;
                if p.channel(channel_id).is_none() {
                    return Err(unknown("channel", channel_id));
                }
                for n in &notes {
                    if n.tick.0 < 0 || n.duration_ticks.0 <= 0 || n.pitch > 127 || !n.velocity.is_finite() || n.velocity <= 0.0 || n.velocity > 1.0 || n.channel > 15 {
                        return Err(CommandError::Invalid(format!("note {}", n.id)));
                    }
                    if n.end_tick() > length {
                        return Err(CommandError::Invalid(format!("note {} extends past pattern end", n.id)));
                    }
                }
                // ids checked against one index of the lane's (a paste of many notes into a long
                // lane stays linear), an id twice in the batch refused too, all before anything
                // changes: the lane is made only for a batch that goes in
                let existing = p.pattern(pattern_id).expect("checked").lanes.iter().find(|l| l.channel_id == channel_id);
                let mut taken: std::collections::HashSet<NoteId> = existing.map(|l| l.notes.iter().map(|e| e.id).collect()).unwrap_or_default();
                for n in &notes {
                    if !taken.insert(n.id) {
                        return Err(CommandError::Invalid(format!("note id {} already exists", n.id)));
                    }
                }
                let created = existing.is_none();
                let pat = p.pattern_mut(pattern_id).expect("checked");
                let lane = match pat.lanes.iter().position(|l| l.channel_id == channel_id) {
                    Some(i) => &mut pat.lanes[i],
                    None => {
                        pat.lanes.push(Lane { channel_id, notes: vec![], controllers: vec![] });
                        pat.lanes.last_mut().expect("just pushed")
                    }
                };
                let ids: Vec<NoteId> = notes.iter().map(|n| n.id).collect();
                lane.notes.extend(notes);
                lane.notes.sort_by_key(|n| (n.tick, n.order, n.pitch, n.id));
                let remove = Command::RemoveNotes { pattern_id, channel_id, note_ids: ids };
                // a lane made here goes again with the notes: the undo restores its absence
                Ok(if created { Command::Batch { commands: vec![remove, Command::RemoveLane { pattern_id, channel_id }] } } else { remove })
            }
            Command::RemoveNotes { pattern_id, channel_id, note_ids } => {
                let pat = p.pattern_mut(pattern_id).ok_or_else(|| unknown("pattern", pattern_id))?;
                let lane = pat.lanes.iter_mut().find(|l| l.channel_id == channel_id).ok_or_else(|| unknown("lane", channel_id))?;
                // every id checked against one index before anything is removed (linear, and a
                // refused removal changes nothing); the inverse lists them in the order asked
                let at: std::collections::HashMap<NoteId, usize> = lane.notes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
                let mut gone = std::collections::HashSet::with_capacity(note_ids.len());
                let mut removed = Vec::with_capacity(note_ids.len());
                for id in &note_ids {
                    let i = at.get(id).copied().filter(|_| gone.insert(*id)).ok_or_else(|| unknown("note", id))?;
                    removed.push(lane.notes[i]);
                }
                lane.notes.retain(|n| !gone.contains(&n.id));
                Ok(Command::AddNotes { pattern_id, channel_id, notes: removed })
            }
            Command::RemoveLane { pattern_id, channel_id } => {
                let pat = p.pattern_mut(pattern_id).ok_or_else(|| unknown("pattern", pattern_id))?;
                let index = pat.lanes.iter().position(|l| l.channel_id == channel_id).ok_or_else(|| unknown("lane", channel_id))?;
                if !pat.lanes[index].notes.is_empty() || !pat.lanes[index].controllers.is_empty() {
                    return Err(CommandError::Invalid("only an empty lane is taken away".into()));
                }
                let lane = pat.lanes.remove(index);
                Ok(Command::InsertLane { pattern_id, lane, index })
            }
            Command::InsertLane { pattern_id, lane, index } => {
                if p.channel(lane.channel_id).is_none() {
                    return Err(unknown("channel", lane.channel_id));
                }
                let pat = p.pattern_mut(pattern_id).ok_or_else(|| unknown("pattern", pattern_id))?;
                if !lane.notes.is_empty() || !lane.controllers.is_empty() {
                    return Err(CommandError::Invalid("only an empty lane is put back".into()));
                }
                if pat.lanes.iter().any(|l| l.channel_id == lane.channel_id) {
                    return Err(CommandError::Invalid("the channel has a lane already".into()));
                }
                let channel_id = lane.channel_id;
                pat.lanes.insert(index.min(pat.lanes.len()), lane);
                Ok(Command::RemoveLane { pattern_id, channel_id })
            }
            Command::UpdateNotes { pattern_id, channel_id, notes } => {
                let length = p.pattern(pattern_id).ok_or_else(|| unknown("pattern", pattern_id))?.length_ticks;
                for n in &notes {
                    if n.tick.0 < 0 || n.duration_ticks.0 <= 0 || n.pitch > 127 || !n.velocity.is_finite() || n.velocity <= 0.0 || n.velocity > 1.0 || n.end_tick() > length {
                        return Err(CommandError::Invalid(format!("note {}", n.id)));
                    }
                }
                let pat = p.pattern_mut(pattern_id).expect("checked");
                let lane = pat.lanes.iter_mut().find(|l| l.channel_id == channel_id).ok_or_else(|| unknown("lane", channel_id))?;
                // one index of the lane's ids, every id checked before any note changes; an id
                // twice in the batch is refused (its inverse could not restore the note)
                let at: std::collections::HashMap<NoteId, usize> = lane.notes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
                let mut seen = std::collections::HashSet::with_capacity(notes.len());
                let slots: Vec<usize> = notes
                    .iter()
                    .map(|n| {
                        if !seen.insert(n.id) {
                            return Err(CommandError::Invalid(format!("note {} twice in one edit", n.id)));
                        }
                        at.get(&n.id).copied().ok_or_else(|| unknown("note", n.id))
                    })
                    .collect::<Result<_, _>>()?;
                let mut old = Vec::with_capacity(notes.len());
                for (n, i) in notes.iter().zip(slots) {
                    old.push(std::mem::replace(&mut lane.notes[i], *n));
                }
                lane.notes.sort_by_key(|n| (n.tick, n.order, n.pitch, n.id));
                Ok(Command::UpdateNotes { pattern_id, channel_id, notes: old })
            }
            Command::AddTrack { track, index } => {
                if p.tracks.iter().any(|t| t.id == track.id) {
                    return Err(CommandError::Invalid("track id already exists".into()));
                }
                let id = track.id;
                let idx = index.unwrap_or(p.tracks.len()).min(p.tracks.len());
                p.tracks.insert(idx, track);
                Ok(Command::RemoveTrack { id })
            }
            Command::RemoveTrack { id } => {
                let idx = p.tracks.iter().position(|t| t.id == id).ok_or_else(|| unknown("track", id))?;
                // the track's clips with their places in the clip list: undone (or rolled back),
                // each goes back where it was, in ascending order, so the list is as before (the
                // place decides which clip's controller value plays at a shared moment)
                let clips: Vec<(usize, Clip)> = p.clips.iter().enumerate().filter(|(_, c)| c.track_id == id).map(|(i, c)| (i, c.clone())).collect();
                p.clips.retain(|c| c.track_id != id);
                let track = p.tracks.remove(idx);
                let mut cmds = vec![Command::AddTrack { track, index: Some(idx) }];
                cmds.extend(clips.into_iter().map(|(index, clip)| Command::InsertClip { clip, index }));
                Ok(Command::Batch { commands: cmds })
            }
            Command::RenameTrack { id, name } => {
                let t = p.tracks.iter_mut().find(|t| t.id == id).ok_or_else(|| unknown("track", id))?;
                let old = std::mem::replace(&mut t.name, name);
                Ok(Command::RenameTrack { id, name: old })
            }
            Command::SetTrackMute { id, mute } => {
                let t = p.tracks.iter_mut().find(|t| t.id == id).ok_or_else(|| unknown("track", id))?;
                let old = std::mem::replace(&mut t.mute, mute);
                Ok(Command::SetTrackMute { id, mute: old })
            }
            Command::SetTrackMixer { id, mixer_id } => {
                if let Some(m) = mixer_id
                    && !p.mixer.channels.iter().any(|c| c.id == m)
                {
                    return Err(unknown("mixer channel", m));
                }
                let t = p.tracks.iter_mut().find(|t| t.id == id).ok_or_else(|| unknown("track", id))?;
                let old = std::mem::replace(&mut t.mixer_id, mixer_id);
                Ok(Command::SetTrackMixer { id, mixer_id: old })
            }
            Command::SetTrackSolo { id, solo } => {
                let t = p.tracks.iter_mut().find(|t| t.id == id).ok_or_else(|| unknown("track", id))?;
                let old = std::mem::replace(&mut t.solo, solo);
                Ok(Command::SetTrackSolo { id, solo: old })
            }
            Command::AddClip { clip } => {
                check_clip(p, &clip)?;
                if p.clips.iter().any(|c| c.id == clip.id) {
                    return Err(CommandError::Invalid("clip id already exists".into()));
                }
                let id = clip.id;
                p.clips.push(clip);
                Ok(Command::RemoveClip { id })
            }
            Command::InsertClip { clip, index } => {
                check_clip(p, &clip)?;
                if p.clips.iter().any(|c| c.id == clip.id) {
                    return Err(CommandError::Invalid("clip id already exists".into()));
                }
                let id = clip.id;
                p.clips.insert(index.min(p.clips.len()), clip);
                Ok(Command::RemoveClip { id })
            }
            Command::RemoveClip { id } => {
                let idx = p.clips.iter().position(|c| c.id == id).ok_or_else(|| unknown("clip", id))?;
                let clip = p.clips.remove(idx);
                // undone, it comes back where it was
                Ok(Command::InsertClip { clip, index: idx })
            }
            Command::UpdateClip { clip } => {
                check_clip(p, &clip)?;
                let slot = p.clips.iter_mut().find(|c| c.id == clip.id).ok_or_else(|| unknown("clip", clip.id))?;
                let old = std::mem::replace(slot, clip);
                Ok(Command::UpdateClip { clip: old })
            }
            Command::RenameMixerChannel { id, name } => {
                if name.trim().is_empty() {
                    return Err(CommandError::Invalid("empty name".into()));
                }
                let m = p.mixer_channel_mut(id).ok_or_else(|| unknown("mixer channel", id))?;
                let old = std::mem::replace(&mut m.name, name);
                Ok(Command::RenameMixerChannel { id, name: old })
            }
            Command::AddMixerChannel { channel, index } => {
                if p.mixer_channel(channel.id).is_some() {
                    return Err(CommandError::Invalid("mixer channel id already exists".into()));
                }
                let id = channel.id;
                let idx = index.unwrap_or(p.mixer.channels.len()).min(p.mixer.channels.len());
                p.mixer.channels.insert(idx, channel);
                if let Err(e) = crate::validate::validate(p) {
                    p.mixer.channels.remove(idx);
                    return Err(CommandError::Validation(e.to_string()));
                }
                Ok(Command::RemoveMixerChannel { id })
            }
            Command::RemoveMixerChannel { id } => {
                if id == p.mixer.master_id {
                    return Err(CommandError::Invalid("the master channel cannot be removed".into()));
                }
                let idx = p.mixer.channels.iter().position(|c| c.id == id).ok_or_else(|| unknown("mixer channel", id))?;
                if p.channels.iter().any(|c| c.mixer_id == id)
                    || p.tracks.iter().any(|t| t.mixer_id == Some(id))
                    || p.mixer.channels.iter().any(|m| m.output_id == Some(id) || m.sends.iter().any(|s| s.target_id == id))
                {
                    return Err(CommandError::Invalid("mixer channel is still a routing target; reroute first".into()));
                }
                let channel = p.mixer.channels.remove(idx);
                let inserts: Vec<InstanceId> = channel.inserts.iter().map(|i| i.id).collect();
                // each insert's restores snapshot what was left after the previous insert went:
                // apply the latest first, so the first (complete) MIDI mapping list wins
                let mut restores = Vec::new();
                for i in inserts {
                    restores.push(orphan_references(p, i));
                }
                let mut cmds = vec![Command::AddMixerChannel { channel, index: Some(idx) }];
                for mut r in restores.into_iter().rev() {
                    cmds.append(&mut r);
                }
                if cmds.len() == 1 { Ok(cmds.pop().unwrap()) } else { Ok(Command::Batch { commands: cmds }) }
            }
            Command::SetMixerGain { id, gain_db } => {
                if !gain_db.is_valid() {
                    return Err(CommandError::Invalid("gain".into()));
                }
                let m = p.mixer_channel_mut(id).ok_or_else(|| unknown("mixer channel", id))?;
                let old = std::mem::replace(&mut m.gain_db, gain_db);
                Ok(Command::SetMixerGain { id, gain_db: old })
            }
            Command::SetMixerPan { id, pan } => {
                if !pan.is_valid() {
                    return Err(CommandError::Invalid("pan".into()));
                }
                let m = p.mixer_channel_mut(id).ok_or_else(|| unknown("mixer channel", id))?;
                let old = std::mem::replace(&mut m.pan, pan);
                Ok(Command::SetMixerPan { id, pan: old })
            }
            Command::SetMixerMute { id, mute } => {
                let m = p.mixer_channel_mut(id).ok_or_else(|| unknown("mixer channel", id))?;
                let old = std::mem::replace(&mut m.mute, mute);
                Ok(Command::SetMixerMute { id, mute: old })
            }
            Command::SetMixerSolo { id, solo } => {
                let m = p.mixer_channel_mut(id).ok_or_else(|| unknown("mixer channel", id))?;
                let old = std::mem::replace(&mut m.solo, solo);
                Ok(Command::SetMixerSolo { id, solo: old })
            }
            Command::SetMixerOutput { id, output_id } => {
                let m = p.mixer_channel_mut(id).ok_or_else(|| unknown("mixer channel", id))?;
                let old = std::mem::replace(&mut m.output_id, output_id);
                if let Err(e) = crate::validate::validate(p) {
                    p.mixer_channel_mut(id).expect("exists").output_id = old;
                    return Err(CommandError::Validation(e.to_string()));
                }
                Ok(Command::SetMixerOutput { id, output_id: old })
            }
            Command::SetMixerSends { id, sends } => {
                let m = p.mixer_channel_mut(id).ok_or_else(|| unknown("mixer channel", id))?;
                let old = std::mem::replace(&mut m.sends, sends);
                if let Err(e) = crate::validate::validate(p) {
                    p.mixer_channel_mut(id).expect("exists").sends = old;
                    return Err(CommandError::Validation(e.to_string()));
                }
                Ok(Command::SetMixerSends { id, sends: old })
            }
            Command::AddInsert { mixer_id, instance, index } => {
                if p.instance(instance.id).is_some() {
                    return Err(CommandError::Invalid("instance id already exists".into()));
                }
                let m = p.mixer_channel_mut(mixer_id).ok_or_else(|| unknown("mixer channel", mixer_id))?;
                let max = crate::validate::Limits::default().max_inserts;
                if m.inserts.len() >= max {
                    return Err(CommandError::Full(format!("{} holds {max} effects already, the most a mixer channel can", m.name)));
                }
                let id = instance.id;
                let idx = index.unwrap_or(m.inserts.len()).min(m.inserts.len());
                m.inserts.insert(idx, instance);
                Ok(Command::RemoveInsert { mixer_id, instance_id: id })
            }
            Command::SetInstrument { channel_id, instance } => {
                if instance.id != p.channel(channel_id).map(|c| c.instrument.id).unwrap_or(instance.id) && p.instance(instance.id).is_some() {
                    return Err(CommandError::Invalid("instance id already exists".into()));
                }
                let c = p.channels.iter_mut().find(|c| c.id == channel_id).ok_or_else(|| unknown("channel", channel_id))?;
                let old = std::mem::replace(&mut c.instrument, instance);
                let old_id = old.id;
                let mut cmds = vec![Command::SetInstrument { channel_id, instance: old }];
                if old_id != p.channel(channel_id).map(|c| c.instrument.id).unwrap_or(old_id) {
                    cmds.append(&mut orphan_references(p, old_id));
                }
                if cmds.len() == 1 { Ok(cmds.pop().unwrap()) } else { Ok(Command::Batch { commands: cmds }) }
            }
            Command::RemoveInsert { mixer_id, instance_id } => {
                let m = p.mixer_channel_mut(mixer_id).ok_or_else(|| unknown("mixer channel", mixer_id))?;
                let idx = m.inserts.iter().position(|i| i.id == instance_id).ok_or_else(|| unknown("insert", instance_id))?;
                let instance = m.inserts.remove(idx);
                let mut cmds = vec![Command::AddInsert { mixer_id, instance, index: Some(idx) }];
                cmds.append(&mut orphan_references(p, instance_id));
                if cmds.len() == 1 { Ok(cmds.pop().unwrap()) } else { Ok(Command::Batch { commands: cmds }) }
            }
            Command::MoveInsert { mixer_id, instance_id, to_index } => {
                let m = p.mixer_channel_mut(mixer_id).ok_or_else(|| unknown("mixer channel", mixer_id))?;
                let from = m.inserts.iter().position(|i| i.id == instance_id).ok_or_else(|| unknown("insert", instance_id))?;
                let to = to_index.min(m.inserts.len() - 1);
                let ins = m.inserts.remove(from);
                m.inserts.insert(to, ins);
                Ok(Command::MoveInsert { mixer_id, instance_id, to_index: from })
            }
            Command::SetMasterProtection { enabled } => {
                let old = std::mem::replace(&mut p.mixer.master_protection, enabled);
                Ok(Command::SetMasterProtection { enabled: old })
            }
            Command::SetLoop { range } => {
                if let Some(r) = &range
                    && (r.start_tick.0 < 0 || r.end_tick <= r.start_tick)
                {
                    return Err(CommandError::Invalid("loop range".into()));
                }
                let old = std::mem::replace(&mut p.r#loop, range);
                Ok(Command::SetLoop { range: old })
            }
            Command::AddAutomationCurve { curve } => {
                if p.automation.iter().any(|c| c.id == curve.id) {
                    return Err(CommandError::Invalid("curve id already exists".into()));
                }
                check_curve(&curve)?;
                let id = curve.id;
                p.automation.push(curve);
                Ok(Command::RemoveAutomationCurve { id })
            }
            Command::RemoveAutomationCurve { id } => {
                if p.clips.iter().any(|c| matches!(&c.content, ClipContent::Automation { curve_id, .. } if *curve_id == id)) {
                    return Err(CommandError::Invalid("curve is used by clips; remove them first".into()));
                }
                let idx = p.automation.iter().position(|c| c.id == id).ok_or_else(|| unknown("automation curve", id))?;
                let curve = p.automation.remove(idx);
                Ok(Command::AddAutomationCurve { curve })
            }
            Command::UpdateAutomationCurve { curve } => {
                check_curve(&curve)?;
                let slot = p.automation.iter_mut().find(|c| c.id == curve.id).ok_or_else(|| unknown("automation curve", curve.id))?;
                let old = std::mem::replace(slot, curve);
                Ok(Command::UpdateAutomationCurve { curve: old })
            }
            Command::AddAsset { asset } => {
                if p.assets.iter().any(|a| a.id == asset.id) {
                    // Content-addressed: adding the same asset twice is a no-op with no-op inverse.
                    return Ok(Command::Batch { commands: vec![] });
                }
                if !asset.id.is_valid() || !crate::validate::is_safe_relative_path(&asset.path) {
                    return Err(CommandError::Invalid("asset".into()));
                }
                let id = asset.id.clone();
                p.assets.push(asset);
                let idx = p.assets.len() - 1;
                // inverse: remove by position (assets are append-only otherwise)
                Ok(Command::Batch { commands: vec![Command::RemoveAssetInternal { id, idx }] })
            }
            Command::RemoveAssetInternal { id, idx } => {
                if p.assets.get(idx).is_some_and(|a| a.id == id) {
                    let asset = p.assets.remove(idx);
                    Ok(Command::InsertAssetInternal { asset, idx })
                } else {
                    Err(unknown("asset", id))
                }
            }
            Command::InsertAssetInternal { asset, idx } => {
                if p.assets.iter().any(|a| a.id == asset.id) {
                    return Err(CommandError::Invalid("asset id already exists".into()));
                }
                let id = asset.id.clone();
                let idx = idx.min(p.assets.len());
                p.assets.insert(idx, asset);
                Ok(Command::RemoveAssetInternal { id, idx })
            }
            Command::SetMidiMappings { mappings } => {
                let old = std::mem::replace(&mut p.midi_mappings, mappings);
                Ok(Command::SetMidiMappings { mappings: old })
            }
            Command::ReplaceAsset { old, new } => {
                if !new.id.is_valid() || !crate::validate::is_safe_relative_path(&new.path) {
                    return Err(CommandError::Invalid("asset".into()));
                }
                let idx = p.assets.iter().position(|a| a.id == old).ok_or_else(|| unknown("asset", &old))?;
                if new.id == old {
                    let previous = std::mem::replace(&mut p.assets[idx], new);
                    return Ok(Command::ReplaceAsset { old, new: previous });
                }
                // the inverse puts back what was rewritten, each as it was: looked up by id it
                // would also take the references `new` had before
                let previous = p.assets.remove(idx);
                let (o, n) = (old.to_string(), new.id.to_string());
                let mut undo = vec![Command::InsertAssetInternal { asset: previous, idx }];
                for c in p.clips.iter_mut() {
                    if matches!(&c.content, ClipContent::Audio { asset_id, .. } if *asset_id == old) {
                        undo.push(Command::UpdateClip { clip: c.clone() });
                        if let ClipContent::Audio { asset_id, .. } = &mut c.content {
                            *asset_id = new.id.clone();
                        }
                    }
                }
                for i in p.channels.iter_mut().map(|c| &mut c.instrument).chain(p.mixer.channels.iter_mut().flat_map(|m| m.inserts.iter_mut())) {
                    let mut state = i.state.clone();
                    if rewrite_asset_refs(&mut state, &o, &n) > 0 {
                        let state = std::mem::replace(&mut i.state, state);
                        undo.push(Command::SetInstanceState { instance_id: i.id, state_version: i.state_version, state });
                    }
                }
                if p.assets.iter().all(|a| a.id != new.id) {
                    // (undone after `old` came back at `idx`)
                    undo.push(Command::RemoveAssetInternal { id: new.id.clone(), idx: idx + 1 });
                    p.assets.insert(idx, new);
                }
                Ok(Command::Batch { commands: undo })
            }
            Command::Batch { commands } => {
                let mut inverses = Vec::with_capacity(commands.len());
                for c in commands {
                    match c.apply(p) {
                        Ok(inv) => inverses.push(inv),
                        Err(e) => {
                            // roll back what was applied
                            for inv in inverses.into_iter().rev() {
                                let _ = inv.apply(p);
                            }
                            return Err(e);
                        }
                    }
                }
                inverses.reverse();
                Ok(Command::Batch { commands: inverses })
            }
        }
    }

    pub fn is_noop(&self) -> bool {
        matches!(self, Command::Batch { commands } if commands.is_empty())
    }

    /// Short label for the Edit menu.
    pub fn label(&self) -> &'static str {
        match self {
            Command::RenameProject { .. } => "Rename project",
            Command::SetTempo { .. } => "Change tempo",
            Command::SetTempoMap { .. } => "Edit tempo map",
            Command::AddControllerEvents { .. } => "Record controllers",
            Command::RemoveControllerEvents { .. } => "Remove controllers",
            Command::SetLaneControllers { .. } => "Restore controllers",
            Command::SetMeterMap { .. } => "Edit time signatures",
            Command::AddChannel { .. } => "Add channel",
            Command::RemoveChannel { .. } => "Delete channel",
            Command::RenameChannel { .. } => "Rename channel",
            Command::SetChannelGain { .. } => "Channel gain",
            Command::SetChannelPan { .. } => "Channel pan",
            Command::SetChannelMute { .. } => "Mute channel",
            Command::SetChannelSolo { .. } => "Solo channel",
            Command::MoveChannel { .. } => "Move channel",
            Command::SetChannelMixer { .. } => "Route channel",
            Command::SetInstanceState { .. } => "Edit sound",
            Command::SetInstancePreset { .. } => "Current preset",
            Command::SetInstanceBypass { .. } => "Bypass",
            Command::RenameMixerChannel { .. } => "Rename mixer channel",
            Command::SetInstanceMix { .. } => "Mix",
            Command::AddPattern { .. } => "Add pattern",
            Command::RemovePattern { .. } => "Delete pattern",
            Command::RenamePattern { .. } => "Rename pattern",
            Command::SetPatternLength { .. } => "Pattern length",
            Command::SelectPattern { .. } => "Select pattern",
            Command::AddNotes { .. } => "Add notes",
            Command::RemoveNotes { .. } => "Delete notes",
            Command::RemoveLane { .. } => "Remove lane",
            Command::InsertLane { .. } => "Restore lane",
            Command::UpdateNotes { .. } => "Edit notes",
            Command::AddTrack { .. } => "Add track",
            Command::RemoveTrack { .. } => "Delete track",
            Command::RenameTrack { .. } => "Rename track",
            Command::SetTrackMixer { .. } => "Route track",
            Command::SetTrackMute { .. } => "Mute track",
            Command::SetTrackSolo { .. } => "Solo track",
            Command::AddClip { .. } | Command::InsertClip { .. } => "Add clip",
            Command::RemoveClip { .. } => "Delete clip",
            Command::UpdateClip { .. } => "Edit clip",
            Command::AddMixerChannel { .. } => "Add mixer channel",
            Command::RemoveMixerChannel { .. } => "Delete mixer channel",
            Command::SetMixerGain { .. } => "Mixer gain",
            Command::SetMixerPan { .. } => "Mixer pan",
            Command::SetMixerMute { .. } => "Mixer mute",
            Command::SetMixerSolo { .. } => "Mixer solo",
            Command::SetMixerOutput { .. } => "Mixer routing",
            Command::SetMixerSends { .. } => "Sends",
            Command::AddInsert { .. } => "Add effect",
            Command::SetInstrument { .. } => "Change instrument",
            Command::RemoveInsert { .. } => "Delete effect",
            Command::MoveInsert { .. } => "Move effect",
            Command::SetMasterProtection { .. } => "Master protection",
            Command::SetLoop { .. } => "Loop range",
            Command::AddAutomationCurve { .. } => "Add automation",
            Command::RemoveAutomationCurve { .. } => "Delete automation",
            Command::UpdateAutomationCurve { .. } => "Edit automation",
            Command::AddAsset { .. } => "Import asset",
            Command::RemoveAssetInternal { .. } => "Remove asset",
            Command::InsertAssetInternal { .. } => "Import asset",
            Command::SetMidiMappings { .. } => "MIDI mappings",
            Command::ReplaceAsset { .. } => "Relink asset",
            // a batch is named by what it does to the arrangement's structure, if anything
            Command::Batch { commands } => {
                let has = |f: fn(&Command) -> bool| commands.iter().any(f);
                if has(|c| matches!(c, Command::RemoveChannel { .. })) {
                    "Delete channel"
                } else if has(|c| matches!(c, Command::AddChannel { .. })) {
                    "Add channel"
                } else if has(|c| matches!(c, Command::RemoveMixerChannel { .. })) {
                    "Delete mixer channel"
                } else if has(|c| matches!(c, Command::AddMixerChannel { .. })) {
                    "Add mixer channel"
                } else if has(|c| matches!(c, Command::SetInstancePreset { .. })) && has(|c| matches!(c, Command::SetInstanceState { .. })) {
                    "Load preset"
                } else {
                    "Edit"
                }
            }
        }
    }
}

fn check_clip(p: &Project, clip: &Clip) -> Result<(), CommandError> {
    if !p.tracks.iter().any(|t| t.id == clip.track_id) {
        return Err(unknown("track", clip.track_id));
    }
    if clip.start_tick.0 < 0 || clip.length_ticks.0 <= 0 {
        return Err(CommandError::Invalid("clip position".into()));
    }
    match &clip.content {
        ClipContent::Pattern { pattern_id, .. } => {
            if p.pattern(*pattern_id).is_none() {
                return Err(unknown("pattern", pattern_id));
            }
        }
        ClipContent::Automation { curve_id, .. } => {
            if !p.automation.iter().any(|c| c.id == *curve_id) {
                return Err(unknown("automation curve", curve_id));
            }
        }
        ClipContent::Audio { source_length_frames, playback_rate, .. } => {
            if *source_length_frames == 0 || !playback_rate.is_finite() || *playback_rate <= 0.0 {
                return Err(CommandError::Invalid("audio clip".into()));
            }
        }
    }
    Ok(())
}

fn check_curve(c: &AutomationCurve) -> Result<(), CommandError> {
    let mut last = i64::MIN;
    for pt in &c.points {
        if pt.tick.0 < 0 || pt.tick.0 < last || !pt.value.is_finite() || !(0.0..=1.0).contains(&pt.value) {
            return Err(CommandError::Invalid("automation point".into()));
        }
        last = pt.tick.0;
    }
    Ok(())
}

/// The highest revision a history starts from; billions of edits above it still fit in a u64.
pub const MAX_REVISION: u64 = u64::MAX / 2;

/// Who opened the history's gesture (`History::begin_gesture`). Only that owner previews into
/// it, commits it or cancels it: an edit whose own gesture was refused (another one is open: the
/// quantize preview, a drag) can never resolve someone else's preview. A control uses its
/// widget's id, an editor a number of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GestureOwner(pub u64);

/// Undo/redo history with gesture coalescing and revision tracking.
#[derive(Debug, Default)]
pub struct History {
    undo: Vec<(Command, &'static str)>,
    redo: Vec<(Command, &'static str)>,
    /// Inverse that restores the pre-gesture state while a gesture is active.
    gesture: Option<(Command, &'static str)>,
    /// Who opened the gesture: the only one that previews into it, commits or cancels it.
    owner: Option<GestureOwner>,
    /// The project as it was when the open gesture first changed it (taken at its first
    /// preview): the committed project while the gesture is open (`committed`), however many
    /// preview steps it has taken since.
    baseline: Option<Project>,
    /// Preview steps the open gesture has taken (`gesture_steps`).
    steps: usize,
    revision: u64,
    saved_revision: u64,
    max_depth: usize,
    /// While set (a Save As writing a snapshot of the project), nothing changes the project.
    held: bool,
    /// How many times each instance's preset link was set, by an edit, an undo or a redo
    /// (`preset_link_sets`).
    preset_sets: std::collections::HashMap<InstanceId, u64>,
}

impl History {
    pub fn new() -> Self {
        Self { max_depth: 1000, ..Default::default() }
    }

    /// A history for a project opened at `revision`: clean, and every edit numbered above it,
    /// so an autosave of this session is newer than the saved manifest (revisions used to restart
    /// at 0 on open, and a crash in a reopened song was never offered for recovery).
    /// A damaged or hand-edited manifest's huge revision is clamped (to `MAX_REVISION`), so
    /// numbering edits can never overflow.
    pub fn continuing_from(revision: u64) -> Self {
        let revision = revision.min(MAX_REVISION);
        Self { revision, saved_revision: revision, max_depth: 1000, ..Default::default() }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn is_dirty(&self) -> bool {
        self.revision != self.saved_revision
    }
    /// Treat the current state as unsaved (e.g. after loading an autosave into memory).
    pub fn mark_dirty(&mut self) {
        self.saved_revision = u64::MAX;
    }
    /// Hold the project as it is (a Save As writes a snapshot of it): edits, gestures, undo and
    /// redo are refused with `CommandError::Held` until released. Holding fails while a gesture
    /// is open (it would be half applied).
    pub fn hold(&mut self) -> Result<(), CommandError> {
        if self.gesture.is_some() {
            return Err(CommandError::GestureActive);
        }
        self.held = true;
        Ok(())
    }
    pub fn release(&mut self) {
        self.held = false;
    }
    pub fn is_held(&self) -> bool {
        self.held
    }
    pub fn mark_saved(&mut self) {
        self.saved_revision = self.revision;
    }
    /// Record that a save completed for `revision` (clears dirty only if still current).
    pub fn mark_saved_at(&mut self, revision: u64) {
        self.saved_revision = revision;
    }
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty() && self.gesture.is_none()
    }
    /// Number of undo entries (tests: "one gesture = one entry").
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty() && self.gesture.is_none()
    }
    pub fn undo_label(&self) -> Option<&'static str> {
        self.undo.last().map(|(_, l)| *l)
    }
    pub fn redo_label(&self) -> Option<&'static str> {
        self.redo.last().map(|(_, l)| *l)
    }
    pub fn gesture_active(&self) -> bool {
        self.gesture.is_some()
    }

    /// Apply a command as one undo entry.
    pub fn apply(&mut self, p: &mut Project, cmd: Command) -> Result<(), CommandError> {
        if self.held {
            return Err(CommandError::Held);
        }
        if self.gesture.is_some() {
            return Err(CommandError::GestureActive);
        }
        let label = cmd.label();
        let inverse = cmd.apply(p)?;
        if inverse.is_noop() {
            return Ok(());
        }
        self.count_preset_sets(&inverse);
        self.push_undo(inverse, label);
        self.redo.clear();
        self.revision += 1;
        Ok(())
    }

    /// Apply a command that changes the project without being a step of its own (a preset save
    /// advancing the revision its link expects, ADR 0016): refused like `apply` while the project
    /// is held or a gesture is open, numbered as a new revision (so a save of an earlier revision
    /// leaves the project unsaved), with no undo entry and the redo stack kept.
    pub fn apply_without_undo(&mut self, p: &mut Project, cmd: Command) -> Result<(), CommandError> {
        if self.held {
            return Err(CommandError::Held);
        }
        if self.gesture.is_some() {
            return Err(CommandError::GestureActive);
        }
        let inverse = cmd.apply(p)?;
        if inverse.is_noop() {
            return Ok(());
        }
        self.count_preset_sets(&inverse);
        self.revision += 1;
        Ok(())
    }

    /// How many times `instance`'s preset link has been set (`SetInstancePreset`, alone or in a
    /// batch: a preset load, an import or a factory load, even one that leaves the link as it
    /// was), by an edit, an undo or a redo. A sound edit leaves it. A save that waited compares it
    /// with the count at its start: another source loaded meanwhile is not linked (ADR 0016).
    pub fn preset_link_sets(&self, instance: InstanceId) -> u64 {
        self.preset_sets.get(&instance).copied().unwrap_or(0)
    }

    fn count_preset_sets(&mut self, cmd: &Command) {
        match cmd {
            Command::SetInstancePreset { instance_id, .. } => *self.preset_sets.entry(*instance_id).or_default() += 1,
            Command::Batch { commands } => commands.iter().for_each(|c| self.count_preset_sets(c)),
            _ => {}
        }
    }

    fn push_undo(&mut self, inverse: Command, label: &'static str) {
        self.undo.push((inverse, label));
        if self.undo.len() > self.max_depth {
            self.undo.remove(0);
        }
    }

    /// Start a gesture owned by `owner`: its `preview` calls mutate without creating entries, and
    /// only `owner` previews, commits or cancels it. Refused while another gesture is open.
    pub fn begin_gesture(&mut self, owner: GestureOwner) -> Result<(), CommandError> {
        if self.held {
            return Err(CommandError::Held);
        }
        if self.gesture.is_some() {
            return Err(CommandError::GestureActive);
        }
        self.gesture = Some((Command::Batch { commands: vec![] }, "Edit"));
        self.owner = Some(owner);
        self.baseline = None;
        self.steps = 0;
        Ok(())
    }

    /// Who opened the gesture that is open, if one is.
    pub fn gesture_owner(&self) -> Option<GestureOwner> {
        self.gesture.as_ref().and(self.owner)
    }

    /// Whether `owner` opened the gesture that is open.
    pub fn owns_gesture(&self, owner: GestureOwner) -> bool {
        self.gesture.is_some() && self.owner == Some(owner)
    }

    /// Refused unless `owner` opened the gesture that is open.
    fn check_owner(&self, owner: GestureOwner) -> Result<(), CommandError> {
        match (&self.gesture, self.owner) {
            (None, _) => Err(CommandError::NoGesture),
            (Some(_), o) if o == Some(owner) => Ok(()),
            _ => Err(CommandError::NotGestureOwner),
        }
    }

    /// Apply a preview step inside `owner`'s gesture (inverse accumulated).
    pub fn preview(&mut self, owner: GestureOwner, p: &mut Project, cmd: Command) -> Result<(), CommandError> {
        if self.held {
            return Err(CommandError::Held);
        }
        self.check_owner(owner)?;
        let Some((acc, label)) = self.gesture.as_mut() else { return Err(CommandError::NoGesture) };
        *label = cmd.label();
        if self.baseline.is_none() {
            self.baseline = Some(p.clone());
        }
        let inv = cmd.apply(p)?;
        self.steps += 1;
        if let Command::Batch { commands } = acc {
            // inverses must run in reverse order of application
            commands.insert(0, inv);
        }
        Ok(())
    }

    /// Commit `owner`'s gesture as one undo entry (no entry if nothing changed).
    pub fn commit_gesture(&mut self, owner: GestureOwner) -> Result<(), CommandError> {
        self.check_owner(owner)?;
        let Some((inverse, label)) = self.gesture.take() else { return Err(CommandError::NoGesture) };
        self.owner = None;
        self.baseline = None;
        if inverse.is_noop() {
            return Ok(());
        }
        self.push_undo(inverse, label);
        self.redo.clear();
        self.revision += 1;
        Ok(())
    }

    /// The project as committed: `p` without the open gesture's preview (the copy taken at its
    /// first preview step), `p` as it is when no gesture is open or it changed nothing yet; at
    /// `p`'s revision (a gesture does not advance it). A preview (a drag, the quantize preview) is
    /// no edit until it is committed: what a write records (Save, an autosave, a never-saved
    /// project's first working manifest) is this. Its cost is one copy of the project, however
    /// long the gesture has been previewing. (Nothing changes the project outside the history
    /// while a gesture is open but its revision, which is `p`'s here.)
    pub fn committed(&self, p: &Project) -> Project {
        match (&self.gesture, &self.baseline) {
            (Some(_), Some(baseline)) => Project { revision: p.revision, ..baseline.clone() },
            _ => p.clone(),
        }
    }

    /// Preview steps the open gesture has taken (0 with none open): a preview that stays as it
    /// is (an idle drag, a quantize preview left open) takes none.
    pub fn gesture_steps(&self) -> usize {
        if self.gesture.is_some() { self.steps } else { 0 }
    }

    /// Cancel `owner`'s gesture, restoring the pre-gesture state exactly.
    pub fn cancel_gesture(&mut self, owner: GestureOwner, p: &mut Project) -> Result<(), CommandError> {
        self.check_owner(owner)?;
        let Some((inverse, _)) = self.gesture.take() else { return Err(CommandError::NoGesture) };
        self.owner = None;
        self.baseline = None;
        inverse.apply(p)?;
        Ok(())
    }

    pub fn undo(&mut self, p: &mut Project) -> Result<&'static str, CommandError> {
        if self.held {
            return Err(CommandError::Held);
        }
        if self.gesture.is_some() {
            return Err(CommandError::GestureActive);
        }
        let (inverse, label) = self.undo.pop().ok_or(CommandError::NothingToUndo)?;
        // a refused undo changes nothing (a batch rolls back) and stays to be tried again
        let redo = match inverse.clone().apply(p) {
            Ok(redo) => redo,
            Err(e) => {
                self.undo.push((inverse, label));
                return Err(e);
            }
        };
        self.count_preset_sets(&redo);
        self.redo.push((redo, label));
        self.revision += 1;
        Ok(label)
    }

    pub fn redo(&mut self, p: &mut Project) -> Result<&'static str, CommandError> {
        if self.held {
            return Err(CommandError::Held);
        }
        if self.gesture.is_some() {
            return Err(CommandError::GestureActive);
        }
        let (cmd, label) = self.redo.pop().ok_or(CommandError::NothingToRedo)?;
        let inverse = match cmd.clone().apply(p) {
            Ok(inverse) => inverse,
            Err(e) => {
                self.redo.push((cmd, label));
                return Err(e);
            }
        };
        self.count_preset_sets(&inverse);
        self.undo.push((inverse, label));
        self.revision += 1;
        Ok(label)
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.gesture = None;
        self.owner = None;
        self.baseline = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The owner of the gestures these tests open.
    const O: GestureOwner = GestureOwner(1);

    fn proj() -> Project {
        Project::new_default("t", serde_json::json!({"x": 1}))
    }

    fn note(tick: i64, pitch: u8) -> Note {
        Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(tick),
            duration_ticks: Tick(240),
            pitch,
            velocity: 0.8,
            channel: 0,
        }
    }

    #[test]
    fn a_held_project_takes_no_edit_gesture_undo_or_redo_until_released() {
        let mut p = proj();
        let mut h = History::new();
        h.apply(&mut p, Command::RenameProject { name: "one".into() }).unwrap();
        h.undo(&mut p).unwrap();
        h.redo(&mut p).unwrap();
        let (before, revision) = (p.clone(), h.revision());
        h.hold().unwrap();
        assert!(h.is_held());
        assert!(matches!(h.apply(&mut p, Command::RenameProject { name: "two".into() }), Err(CommandError::Held)));
        assert!(matches!(h.begin_gesture(O), Err(CommandError::Held)));
        assert!(matches!(h.undo(&mut p), Err(CommandError::Held)));
        assert!(matches!(h.redo(&mut p), Err(CommandError::Held)));
        assert_eq!((&p, h.revision()), (&before, revision), "nothing changed");
        h.release();
        h.apply(&mut p, Command::RenameProject { name: "two".into() }).unwrap();
        assert_eq!(p.name, "two");
        // a gesture in progress cannot be held (it would be half applied)
        h.begin_gesture(O).unwrap();
        assert!(matches!(h.hold(), Err(CommandError::GestureActive)));
        h.commit_gesture(O).unwrap();
    }

    #[test]
    fn loading_a_preset_is_one_undo_step_that_restores_the_previous_link() {
        let mut p = proj();
        let original = p.clone();
        let mut h = History::new();
        let iid = p.channels[0].instrument.id;
        let link = |name: &str| Some(PresetRef { preset_id: PresetId::new(), name: name.into(), file: format!("{name}.rawdawgpreset"), revision: format!("{name} r1") });
        let load = |state: Value, preset: Option<PresetRef>| Command::Batch {
            commands: vec![Command::SetInstanceState { instance_id: iid, state_version: 1, state }, Command::SetInstancePreset { instance_id: iid, preset }],
        };
        let (bass, pad) = (link("Bass"), link("Pad"));
        h.apply(&mut p, load(serde_json::json!({"x": "bass"}), bass.clone())).unwrap();
        assert_eq!((h.undo_len(), h.undo_label()), (1, Some("Load preset")), "one undo step");
        // a sound edit keeps the link
        h.apply(&mut p, Command::SetInstanceState { instance_id: iid, state_version: 1, state: serde_json::json!({"x": "bass, brighter"}) }).unwrap();
        assert_eq!(p.channels[0].instrument.preset, bass);
        h.apply(&mut p, load(serde_json::json!({"x": "pad"}), pad.clone())).unwrap();
        assert_eq!(p.channels[0].instrument.preset, pad);
        // undoing a load brings back the link and the sound it replaced
        h.undo(&mut p).unwrap();
        assert_eq!((&p.channels[0].instrument.preset, &p.channels[0].instrument.state), (&bass, &serde_json::json!({"x": "bass, brighter"})));
        h.undo(&mut p).unwrap();
        assert_eq!(p.channels[0].instrument.preset, bass);
        h.undo(&mut p).unwrap();
        assert_eq!(p, original, "no link, the first sound");
        // redo replays them
        h.redo(&mut p).unwrap();
        assert_eq!(p.channels[0].instrument.preset, bass);
        h.redo(&mut p).unwrap();
        h.redo(&mut p).unwrap();
        assert_eq!(p.channels[0].instrument.preset, pad);
        // the link alone (a Save as preset) is a step of its own
        h.apply(&mut p, Command::SetInstancePreset { instance_id: iid, preset: bass.clone() }).unwrap();
        assert_eq!(h.undo_label(), Some("Current preset"));
        h.undo(&mut p).unwrap();
        assert_eq!(p.channels[0].instrument.preset, pad);
    }

    #[test]
    fn a_change_without_undo_is_a_new_revision_and_waits_for_a_hold() {
        let mut p = proj();
        let mut h = History::new();
        let iid = p.channels[0].instrument.id;
        let id = PresetId::new();
        let link = |revision: &str| Some(PresetRef { preset_id: id, name: "Bass".into(), file: "Bass.rawdawgpreset".into(), revision: revision.into() });
        h.apply(&mut p, Command::SetInstancePreset { instance_id: iid, preset: link("r1") }).unwrap();
        h.apply(&mut p, Command::SetInstanceState { instance_id: iid, state_version: 1, state: serde_json::json!({"x": 1}) }).unwrap();
        h.undo(&mut p).unwrap();
        let (undo, revision) = (h.undo_len(), h.revision());
        // a Save As snapshot taken now (revision R) holds the project
        h.hold().unwrap();
        let advance = Command::SetInstancePreset { instance_id: iid, preset: link("r2") };
        assert!(matches!(h.apply_without_undo(&mut p, advance.clone()), Err(CommandError::Held)));
        assert_eq!(p.channels[0].instrument.preset, link("r1"), "nothing changes while held");
        h.release();
        h.apply_without_undo(&mut p, advance).unwrap();
        assert_eq!(p.channels[0].instrument.preset, link("r2"));
        assert_eq!((h.undo_len(), h.revision()), (undo, revision + 1), "a revision, but no undo step");
        // the Save As of revision R finishes: the change after it is still unsaved
        h.mark_saved_at(revision);
        assert!(h.is_dirty());
        assert!(h.can_redo(), "the redo stack is kept");
        // undo goes to the step before; the change itself is not a step
        h.undo(&mut p).unwrap();
        assert_eq!(p.channels[0].instrument.preset, None);
    }

    #[test]
    fn every_set_of_a_preset_link_is_counted_and_sound_edits_are_not() {
        let mut p = proj();
        let mut h = History::new();
        let iid = p.channels[0].instrument.id;
        let load = |x: i32| Command::Batch {
            commands: vec![
                Command::SetInstanceState { instance_id: iid, state_version: 1, state: serde_json::json!({"x": x}) },
                Command::SetInstancePreset { instance_id: iid, preset: None },
            ],
        };
        assert_eq!(h.preset_link_sets(iid), 0);
        // a factory load leaves the link None, and still counts
        h.apply(&mut p, load(1)).unwrap();
        assert_eq!(h.preset_link_sets(iid), 1);
        // a sound edit does not
        h.apply(&mut p, Command::SetInstanceState { instance_id: iid, state_version: 1, state: serde_json::json!({"x": 2}) }).unwrap();
        assert_eq!(h.preset_link_sets(iid), 1);
        h.undo(&mut p).unwrap();
        assert_eq!(h.preset_link_sets(iid), 1, "undoing the edit");
        // undoing and redoing the load do
        h.undo(&mut p).unwrap();
        assert_eq!(h.preset_link_sets(iid), 2);
        h.redo(&mut p).unwrap();
        assert_eq!(h.preset_link_sets(iid), 3);
        h.apply_without_undo(
            &mut p,
            Command::SetInstancePreset {
                instance_id: iid,
                preset: Some(PresetRef { preset_id: PresetId::new(), name: "B".into(), file: "B.rawdawgpreset".into(), revision: "r".into() }),
            },
        )
        .unwrap();
        assert_eq!(h.preset_link_sets(iid), 4);
    }

    #[test]
    fn add_remove_notes_round_trip_exactly() {
        let mut p = proj();
        let original = p.clone();
        let mut h = History::new();
        let pid = p.patterns[0].id;
        let cid = p.channels[0].id;
        let notes = vec![note(0, 60), note(960, 64), note(1920, 67)];
        h.apply(&mut p, Command::AddNotes { pattern_id: pid, channel_id: cid, notes: notes.clone() }).unwrap();
        assert_eq!(p.patterns[0].lanes[0].notes.len(), 3);
        assert!(h.is_dirty());
        assert_eq!(h.undo_label(), Some("Add notes"));
        h.undo(&mut p).unwrap();
        assert_eq!(p, original);
        h.redo(&mut p).unwrap();
        assert_eq!(p.patterns[0].lanes[0].notes.len(), 3);
        h.apply(&mut p, Command::RemoveNotes { pattern_id: pid, channel_id: cid, note_ids: vec![notes[1].id] }).unwrap();
        assert_eq!(p.patterns[0].lanes[0].notes.len(), 2);
        h.undo(&mut p).unwrap();
        assert_eq!(p.patterns[0].lanes[0].notes.len(), 3);
        assert!(p.patterns[0].lanes[0].notes.iter().any(|n| n.id == notes[1].id));
    }

    #[test]
    fn note_commands_on_long_lanes_stay_linear_and_refuse_whole() {
        // a paste of 100 000 notes into a lane of 100 000 (review 6446538227): with an id search
        // per note this is 10^10 comparisons, seconds even optimized; with one index, milliseconds.
        // The bound is generous so a loaded machine passes, and a quadratic search does not.
        let mut p = proj();
        let (pid, cid) = (p.patterns[0].id, p.channels[0].id);
        let many = |n: usize| (0..n).map(|i| note((i % 16) as i64 * 240, 40 + (i % 40) as u8)).collect::<Vec<_>>();
        let (first, second) = (many(100_000), many(100_000));
        let started = std::time::Instant::now();
        Command::AddNotes { pattern_id: pid, channel_id: cid, notes: first.clone() }.apply(&mut p).unwrap();
        Command::AddNotes { pattern_id: pid, channel_id: cid, notes: second.clone() }.apply(&mut p).unwrap();
        let moved: Vec<Note> = second.iter().map(|n| Note { pitch: n.pitch + 1, ..*n }).collect();
        Command::UpdateNotes { pattern_id: pid, channel_id: cid, notes: moved }.apply(&mut p).unwrap();
        let inverse = Command::RemoveNotes { pattern_id: pid, channel_id: cid, note_ids: second.iter().map(|n| n.id).collect() }.apply(&mut p).unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed < std::time::Duration::from_secs(3), "{elapsed:?}");
        assert_eq!(p.patterns[0].lanes[0].notes.len(), 100_000);
        let Command::AddNotes { notes: back, .. } = inverse else { panic!("{inverse:?}") };
        assert_eq!(back.iter().map(|n| n.id).collect::<Vec<_>>(), second.iter().map(|n| n.id).collect::<Vec<_>>(), "the inverse lists them in the order asked");
        // refused as a whole: an id twice in one batch, an unknown or repeated id to remove or update
        let before = p.clone();
        let twice = note(0, 60);
        assert!(Command::AddNotes { pattern_id: pid, channel_id: cid, notes: vec![twice, twice] }.apply(&mut p).is_err());
        let known = first[0].id;
        assert!(Command::RemoveNotes { pattern_id: pid, channel_id: cid, note_ids: vec![known, NoteId::new()] }.apply(&mut p).is_err());
        assert!(Command::RemoveNotes { pattern_id: pid, channel_id: cid, note_ids: vec![known, known] }.apply(&mut p).is_err());
        assert!(Command::UpdateNotes { pattern_id: pid, channel_id: cid, notes: vec![Note { pitch: 1, ..first[0] }, note(0, 60)] }.apply(&mut p).is_err());
        // an id twice in one update (its inverse would restore the middle value, not the first)
        assert!(Command::UpdateNotes { pattern_id: pid, channel_id: cid, notes: vec![Note { pitch: 61, ..first[0] }, Note { pitch: 62, ..first[0] }] }.apply(&mut p).is_err());
        assert_eq!(p, before, "nothing changed by the refused commands");
        // an add refused into a lane that does not exist yet makes no lane (a second channel,
        // its lane in this pattern taken away)
        let mut ch = p.channels[0].clone();
        ch.id = ChannelId::new();
        let other = ch.id;
        Command::AddChannel { channel: ch, index: None }.apply(&mut p).unwrap();
        p.patterns[0].lanes.retain(|l| l.channel_id != other);
        let before = p.clone();
        let again = note(0, 60);
        assert!(Command::AddNotes { pattern_id: pid, channel_id: other, notes: vec![again, again] }.apply(&mut p).is_err());
        assert_eq!(p, before, "no lane made for a refused add");
        // an add into that missing lane is undone and redone exactly: the lane goes with the notes
        // and comes back with them (review 6447185166)
        let mut h = History::new();
        h.apply(&mut p, Command::AddNotes { pattern_id: pid, channel_id: other, notes: vec![note(0, 60), note(240, 62)] }).unwrap();
        assert!(p.patterns[0].lanes.iter().any(|l| l.channel_id == other && l.notes.len() == 2));
        h.undo(&mut p).unwrap();
        assert_eq!(p, before, "undone: no lane, as before");
        h.redo(&mut p).unwrap();
        let redone = p.clone();
        assert!(redone.patterns[0].lanes.iter().any(|l| l.channel_id == other && l.notes.len() == 2));
        h.undo(&mut p).unwrap();
        assert_eq!(p, before, "undone again after the redo");
        // into an existing empty lane: undo leaves it, empty, where it was
        p.patterns[0].lanes.insert(0, Lane { channel_id: other, notes: vec![], controllers: vec![] });
        let with_empty = p.clone();
        h.apply(&mut p, Command::AddNotes { pattern_id: pid, channel_id: other, notes: vec![note(0, 60)] }).unwrap();
        h.undo(&mut p).unwrap();
        assert_eq!(p, with_empty, "the empty lane kept, at its place");
        h.redo(&mut p).unwrap();
        h.undo(&mut p).unwrap();
        assert_eq!(p, with_empty);
        // a lane that holds something is not taken away
        assert!(Command::RemoveLane { pattern_id: pid, channel_id: cid }.apply(&mut p).is_err());
    }

    #[test]
    fn invalid_commands_leave_project_untouched() {
        let mut p = proj();
        let original = p.clone();
        let mut h = History::new();
        let pid = p.patterns[0].id;
        let cid = p.channels[0].id;
        let bad = Command::AddNotes { pattern_id: pid, channel_id: cid, notes: vec![note(0, 60), note(3800, 60)] };
        assert!(h.apply(&mut p, bad).is_err());
        assert_eq!(p, original);
        assert!(!h.is_dirty());
        assert!(h.apply(&mut p, Command::SetChannelPan { id: cid, pan: Pan(2.0) }).is_err());
        assert!(h.apply(&mut p, Command::RemoveChannel { id: ChannelId::new() }).is_err());
        assert_eq!(p, original);
    }

    #[test]
    fn gesture_produces_single_undo_entry_and_cancel_restores() {
        let mut p = proj();
        let original = p.clone();
        let mut h = History::new();
        let cid = p.channels[0].id;
        h.begin_gesture(O).unwrap();
        for i in 0..50 {
            h.preview(O, &mut p, Command::SetChannelGain { id: cid, gain_db: Db(-f64::from(i)) }).unwrap();
        }
        assert!(h.gesture_active());
        assert!(!h.can_undo());
        h.commit_gesture(O).unwrap();
        assert_eq!(p.channels[0].gain_db, Db(-49.0));
        assert_eq!(h.revision(), 1);
        h.undo(&mut p).unwrap();
        assert_eq!(p, original);
        assert!(!h.can_undo());
        h.begin_gesture(O).unwrap();
        h.preview(O, &mut p, Command::SetChannelGain { id: cid, gain_db: Db(-20.0) }).unwrap();
        h.preview(O, &mut p, Command::RenameChannel { id: cid, name: "X".into() }).unwrap();
        h.cancel_gesture(O, &mut p).unwrap();
        assert_eq!(p, original);
    }

    #[test]
    fn the_committed_project_leaves_out_an_open_gestures_preview() {
        let mut p = proj();
        let mut h = History::new();
        let cid = p.channels[0].id;
        assert_eq!(h.committed(&p), p, "no gesture: the project as it is");
        h.apply(&mut p, Command::RenameChannel { id: cid, name: "Kept".into() }).unwrap();
        let committed = p.clone();
        h.begin_gesture(O).unwrap();
        h.preview(O, &mut p, Command::SetChannelGain { id: cid, gain_db: Db(-20.0) }).unwrap();
        h.preview(O, &mut p, Command::RenameChannel { id: cid, name: "Previewed".into() }).unwrap();
        assert_eq!(h.committed(&p), committed, "the committed edit kept, the preview left out");
        assert_eq!((p.channels[0].name.as_str(), p.channels[0].gain_db), ("Previewed", Db(-20.0)), "the live project untouched");
        assert!(h.gesture_active(), "and the gesture still open");
        assert_eq!(h.gesture_steps(), 2);
        // however many steps it takes, the committed project is the one from before them
        for i in 0..500 {
            h.preview(O, &mut p, Command::SetChannelGain { id: cid, gain_db: Db(-f64::from(i % 7)) }).unwrap();
        }
        assert_eq!(h.gesture_steps(), 502);
        assert_eq!(h.committed(&p), committed);
        h.commit_gesture(O).unwrap();
        assert_eq!((h.committed(&p), h.gesture_steps()), (p.clone(), 0), "committed: the preview is the project");
        // a gesture that changed nothing yet: the project as it is
        h.begin_gesture(O).unwrap();
        assert_eq!(h.committed(&p), p);
        h.cancel_gesture(O, &mut p).unwrap();
    }

    #[test]
    fn only_the_owner_of_the_open_gesture_previews_commits_or_cancels_it() {
        let mut p = proj();
        let original = p.clone();
        let mut h = History::new();
        let cid = p.channels[0].id;
        let other = GestureOwner(2);
        h.begin_gesture(O).unwrap();
        h.preview(O, &mut p, Command::RenameChannel { id: cid, name: "Previewed".into() }).unwrap();
        // another edit's gesture is refused, and so is anything it would do to this one
        assert_eq!(h.begin_gesture(other), Err(CommandError::GestureActive));
        assert!(h.owns_gesture(O) && !h.owns_gesture(other));
        assert_eq!(h.gesture_owner(), Some(O));
        assert_eq!(h.preview(other, &mut p, Command::SetChannelGain { id: cid, gain_db: Db(-20.0) }), Err(CommandError::NotGestureOwner));
        assert_eq!(h.commit_gesture(other), Err(CommandError::NotGestureOwner));
        assert_eq!(h.cancel_gesture(other, &mut p), Err(CommandError::NotGestureOwner));
        assert_eq!((p.channels[0].name.as_str(), h.gesture_steps(), h.revision()), ("Previewed", 1, 0), "the owner's preview untouched");
        // the owner cancels it: as it was, and no one owns a gesture any more
        h.cancel_gesture(O, &mut p).unwrap();
        assert_eq!(p, original);
        assert!(!h.owns_gesture(O));
        assert_eq!(h.commit_gesture(O), Err(CommandError::NoGesture));
    }

    #[test]
    fn dirty_flag_tracks_saved_revision() {
        let mut p = proj();
        let mut h = History::new();
        assert!(!h.is_dirty());
        h.apply(&mut p, Command::RenameProject { name: "A".into() }).unwrap();
        assert!(h.is_dirty());
        let rev = h.revision();
        h.apply(&mut p, Command::RenameProject { name: "B".into() }).unwrap();
        h.mark_saved_at(rev);
        assert!(h.is_dirty(), "save of an older revision must not clear dirty");
        h.mark_saved();
        assert!(!h.is_dirty());
        h.undo(&mut p).unwrap();
        assert!(h.is_dirty());
    }

    #[test]
    fn a_huge_saved_revision_is_clamped_so_edits_never_overflow() {
        let mut p = proj();
        let mut h = History::continuing_from(u64::MAX);
        assert_eq!(h.revision(), MAX_REVISION);
        assert!(!h.is_dirty());
        h.apply(&mut p, Command::RenameProject { name: "A".into() }).unwrap();
        assert_eq!(h.revision(), MAX_REVISION + 1);
        assert!(h.is_dirty());
        h.mark_dirty();
        h.undo(&mut p).unwrap();
        assert!(h.is_dirty(), "marked dirty stays dirty even back at the opened revision");
    }

    #[test]
    fn remove_channel_restores_lane_data_on_undo() {
        let mut p = proj();
        let mut h = History::new();
        let pid = p.patterns[0].id;
        let cid = p.channels[0].id;
        h.apply(&mut p, Command::AddNotes { pattern_id: pid, channel_id: cid, notes: vec![note(0, 60)] }).unwrap();
        let before = p.clone();
        h.apply(&mut p, Command::RemoveChannel { id: cid }).unwrap();
        assert!(p.channels.is_empty());
        assert!(p.patterns[0].lanes.is_empty());
        h.undo(&mut p).unwrap();
        assert_eq!(p, before);
    }

    #[test]
    fn undoing_a_channel_delete_restores_controllers_a_shortened_pattern_kept() {
        // review 6163174319: a bend recorded in bar 2, the pattern shortened to bar 1 (its notes
        // all in bar 1), the channel deleted: Undo re-added the bend as a new recording, which
        // refuses a controller past the pattern's end; the batch rolled back and the undo
        // entry was gone, so the channel and its expression stayed deleted
        let mut p = proj();
        let mut h = History::new();
        let pid = p.patterns[0].id;
        let cid = p.channels[0].id;
        h.apply(&mut p, Command::SetPatternLength { id: pid, length_ticks: Tick(7680), steps: 32, step_ticks: Tick(240) }).unwrap();
        h.apply(&mut p, Command::AddNotes { pattern_id: pid, channel_id: cid, notes: vec![note(0, 60)] }).unwrap();
        let bend = ControllerEvent { id: ControllerEventId::new(), tick: Tick(5760), channel: 0, kind: ControllerKind::PitchBend { value: -0.5 } };
        h.apply(&mut p, Command::AddControllerEvents { pattern_id: pid, channel_id: cid, events: vec![bend] }).unwrap();
        h.apply(&mut p, Command::SetPatternLength { id: pid, length_ticks: Tick(3840), steps: 16, step_ticks: Tick(240) }).unwrap();
        crate::validate::validate(&p).unwrap();
        let before = p.clone();
        h.apply(&mut p, Command::RemoveChannel { id: cid }).unwrap();
        assert!(p.channels.is_empty());
        assert_eq!(h.undo(&mut p), Ok("Delete channel"));
        assert_eq!(p, before, "the channel, its note and its bend are back");
        // redo and undo again round-trip
        h.redo(&mut p).unwrap();
        assert!(p.channels.is_empty());
        h.undo(&mut p).unwrap();
        assert_eq!(p, before);
        // lengthening the pattern uncovers the bend
        h.apply(&mut p, Command::SetPatternLength { id: pid, length_ticks: Tick(7680), steps: 32, step_ticks: Tick(240) }).unwrap();
        assert_eq!(p.patterns[0].lanes[0].controllers, vec![bend]);
        crate::validate::validate(&p).unwrap();

        // Clear controllers on the shortened pattern comes back the same way
        h.apply(&mut p, Command::SetPatternLength { id: pid, length_ticks: Tick(3840), steps: 16, step_ticks: Tick(240) }).unwrap();
        let shortened = p.clone();
        h.apply(&mut p, Command::RemoveControllerEvents { pattern_id: pid, channel_id: cid, ids: vec![bend.id] }).unwrap();
        assert!(p.patterns[0].lanes[0].controllers.is_empty());
        h.undo(&mut p).unwrap();
        assert_eq!(p, shortened);
        // a restore still holds the saved-project rules
        let wild = ControllerEvent { id: ControllerEventId::new(), tick: Tick(0), channel: 0, kind: ControllerKind::PitchBend { value: 2.0 } };
        assert!(Command::SetLaneControllers { pattern_id: pid, channel_id: cid, controllers: vec![wild] }.apply(&mut p).is_err());
        assert_eq!(p, shortened);
    }

    #[test]
    fn a_stored_lane_with_an_id_twice_comes_back_whole_from_clear_and_from_a_channel_delete() {
        // review 6163316731: the loader accepts a lane whose controllers share an id; Clear
        // controllers and Delete channel took it, and Undo refused to put it back (an id twice),
        // every retry too. The undo now restores the lane's list exactly
        let mut p = proj();
        let mut h = History::new();
        let pid = p.patterns[0].id;
        let cid = p.channels[0].id;
        let id = ControllerEventId::new();
        let ctl = |tick, value| ControllerEvent { id, tick: Tick(tick), channel: 0, kind: ControllerKind::Cc { cc: 1, value } };
        p.patterns[0].lanes[0].controllers = vec![ctl(0, 0.2), ctl(480, 0.8)];
        crate::validate::validate(&p).expect("the loader accepts it");
        let before = p.clone();
        h.apply(&mut p, Command::RemoveControllerEvents { pattern_id: pid, channel_id: cid, ids: vec![id] }).unwrap();
        assert!(p.patterns[0].lanes[0].controllers.is_empty());
        h.undo(&mut p).unwrap();
        assert_eq!(p, before, "Clear controllers undone");
        h.apply(&mut p, Command::RemoveChannel { id: cid }).unwrap();
        h.undo(&mut p).unwrap();
        assert_eq!(p, before, "Delete channel undone");
        h.redo(&mut p).unwrap();
        h.undo(&mut p).unwrap();
        assert_eq!(p, before, "and again");

        // a new recording still may not bring an id twice, nor one the lane has; refused, it
        // changes nothing, also on a pattern without a lane for the channel
        let fresh = ControllerEventId::new();
        let twice = vec![ControllerEvent { id: fresh, ..ctl(0, 0.5) }, ControllerEvent { id: fresh, ..ctl(10, 0.5) }];
        assert!(Command::AddControllerEvents { pattern_id: pid, channel_id: cid, events: twice.clone() }.apply(&mut p).is_err());
        assert!(Command::AddControllerEvents { pattern_id: pid, channel_id: cid, events: vec![ctl(0, 0.5)] }.apply(&mut p).is_err());
        assert_eq!(p, before);
        p.patterns[0].lanes.clear();
        let sparse = p.clone();
        assert!(Command::AddControllerEvents { pattern_id: pid, channel_id: cid, events: twice }.apply(&mut p).is_err());
        assert_eq!(p, sparse, "no lane added by a refused recording");
    }

    #[test]
    fn a_refused_undo_or_redo_keeps_its_entry() {
        // an undo that cannot apply changes nothing and stays on the stack to be tried again
        let mut p = proj();
        let mut h = History::new();
        let pid = p.patterns[0].id;
        let cid = p.channels[0].id;
        h.apply(&mut p, Command::AddNotes { pattern_id: pid, channel_id: cid, notes: vec![note(0, 60)] }).unwrap();
        let lane = p.patterns[0].lanes.remove(0);
        assert!(h.undo(&mut p).is_err());
        assert_eq!((h.undo_len(), h.undo_label()), (1, Some("Add notes")));
        p.patterns[0].lanes.push(lane);
        h.undo(&mut p).unwrap();
        assert!(p.patterns[0].lanes[0].notes.is_empty());
        // the same for redo
        let channels = std::mem::take(&mut p.channels);
        assert!(h.redo(&mut p).is_err());
        assert_eq!(h.redo_label(), Some("Add notes"));
        p.channels = channels;
        h.redo(&mut p).unwrap();
        assert_eq!(p.patterns[0].lanes[0].notes.len(), 1);
    }

    #[test]
    fn batch_rolls_back_on_failure() {
        let mut p = proj();
        let original = p.clone();
        let mut h = History::new();
        let cid = p.channels[0].id;
        let r = h.apply(&mut p, Command::Batch { commands: vec![Command::RenameChannel { id: cid, name: "ok".into() }, Command::SetChannelPan { id: cid, pan: Pan(9.0) }] });
        assert!(r.is_err());
        assert_eq!(p, original);
    }

    #[test]
    fn mixer_routing_commands_validate_cycles() {
        let mut p = proj();
        let mut h = History::new();
        let master = p.mixer.master_id;
        let insert = p.mixer.channels[1].id;
        assert!(h.apply(&mut p, Command::SetMixerOutput { id: master, output_id: Some(insert) }).is_err());
        assert_eq!(p.mixer_channel(master).unwrap().output_id, None);
        assert!(h.apply(&mut p, Command::RemoveMixerChannel { id: master }).is_err());
        assert!(h.apply(&mut p, Command::RemoveMixerChannel { id: insert }).is_err(), "still routed from channel");
    }

    #[test]
    fn commands_serialize() {
        let c = Command::SetChannelMute { id: ChannelId::from_u128(1), mute: true };
        let j = serde_json::to_string(&c).unwrap();
        assert!(j.contains("set_channel_mute"));
        let back: Command = serde_json::from_str(&j).unwrap();
        assert_eq!(back, c);
    }
}
