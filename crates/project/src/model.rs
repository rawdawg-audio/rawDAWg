//! Schema v1 data types. Field semantics are normative per PROJECT_FORMAT.md.

use rawdawg_types::ids::*;
use rawdawg_types::units::{Db, Meter, Pan, SampleRate, Tick, UsPerQuarter};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub schema_version: u32,
    pub project_id: ProjectId,
    pub name: String,
    pub ppq: i64,
    pub sample_rate_hz: SampleRate,
    pub tempo: Vec<TempoPoint>,
    pub meter: Vec<MeterPoint>,
    #[serde(default)]
    pub assets: Vec<Asset>,
    pub channels: Vec<Channel>,
    pub patterns: Vec<Pattern>,
    #[serde(default)]
    pub tracks: Vec<Track>,
    #[serde(default)]
    pub clips: Vec<Clip>,
    pub mixer: Mixer,
    #[serde(default)]
    pub automation: Vec<AutomationCurve>,
    #[serde(default)]
    pub midi_mappings: Vec<MidiMapping>,
    #[serde(default)]
    pub r#loop: Option<LoopRange>,
    /// Which pattern the rack/piano roll currently show and pattern mode plays.
    #[serde(default)]
    pub selected_pattern: Option<PatternId>,
    /// Edit revision written by the last save (autosaves carry theirs; a newer autosave
    /// than the saved manifest means a recovery candidate).
    #[serde(default)]
    pub revision: u64,
    /// Unknown/forward-compatible fields are preserved here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extensions: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TempoPoint {
    pub tick: Tick,
    pub us_per_quarter: UsPerQuarter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeterPoint {
    pub tick: Tick,
    pub numerator: u8,
    pub denominator: u8,
}

impl MeterPoint {
    pub fn meter(&self) -> Meter {
        Meter { numerator: self.numerator, denominator: self.denominator }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopRange {
    pub start_tick: Tick,
    pub end_tick: Tick,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    Audio,
    Sf2,
    ImpulseResponse,
    Midi,
    Other,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Asset {
    pub id: AssetId,
    /// Relative portable path (`assets/sha256/<hash>.<ext>`), `/` separators.
    pub path: String,
    pub kind: AssetKind,
    pub source_name: String,
    #[serde(default)]
    pub original_rate_hz: Option<u32>,
    #[serde(default)]
    pub channels: Option<u16>,
    #[serde(default)]
    pub frames: Option<u64>,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginFormat {
    Native,
    Clap,
    Vst3,
}

/// A processor instance (instrument or insert).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Instance {
    pub id: InstanceId,
    pub format: PluginFormat,
    pub type_id: TypeId,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub version: String,
    pub state_version: u32,
    /// Native state inline (JSON), or external opaque state as base64 in `opaque_state`.
    #[serde(default)]
    pub state: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opaque_state_path: Option<String>,
    #[serde(default)]
    pub bypass: bool,
    /// Wet/dry 0..1 where meaningful (1 = fully wet). Instruments ignore.
    #[serde(default = "one")]
    pub mix: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_hint: Option<String>,
    /// The user preset this instance's state was last loaded from or saved as (`None`: none, a
    /// factory preset or an imported file). Sound edits leave it as it is; only
    /// `Command::SetInstancePreset` changes it, so undo and redo follow it (ADR 0016).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<PresetRef>,
}

/// Which user preset an instance's state came from (ADR 0016): the file in the local user preset
/// library with exactly the name `file` that carries `preset_id`. `file` is only compared with the
/// names of listed files, never used as a path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetRef {
    pub preset_id: PresetId,
    /// The preset's name when it was linked; shown when the preset cannot be found.
    pub name: String,
    /// The preset's file name in the library.
    pub file: String,
    /// The revision of that file the instance's sound came from (loaded, or last saved into it).
    /// Undo restores it with the sound, so a save into the file expects the revision this sound
    /// is based on. Empty: unknown (a save then always asks).
    #[serde(default)]
    pub revision: String,
}

fn one() -> f32 {
    1.0
}

impl Instance {
    /// A hosted third-party plugin instance (state starts empty; the host fills it).
    pub fn external(format: PluginFormat, plugin_id: &str, display_name: &str, vendor: &str, version: &str, path_hint: Option<String>) -> Self {
        Self {
            id: InstanceId::new(),
            format,
            type_id: TypeId::new(plugin_id),
            display_name: display_name.to_owned(),
            vendor: vendor.to_owned(),
            version: version.to_owned(),
            state_version: 1,
            state: Value::Null,
            opaque_state_path: None,
            bypass: false,
            mix: 1.0,
            path_hint,
            preset: None,
        }
    }

    pub fn native(type_id: &str, state: Value) -> Self {
        Self {
            id: InstanceId::new(),
            format: PluginFormat::Native,
            type_id: TypeId::new(type_id),
            display_name: String::new(),
            vendor: String::new(),
            version: String::new(),
            state_version: 1,
            state,
            opaque_state_path: None,
            bypass: false,
            mix: 1.0,
            path_hint: None,
            preset: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Channel {
    pub id: ChannelId,
    pub name: String,
    #[serde(default)]
    pub color: Option<[u8; 3]>,
    pub instrument: Instance,
    pub gain_db: Db,
    pub pan: Pan,
    pub mute: bool,
    #[serde(default)]
    pub solo: bool,
    pub mixer_id: MixerChannelId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pattern {
    pub id: PatternId,
    pub name: String,
    #[serde(default)]
    pub color: Option<[u8; 3]>,
    pub length_ticks: Tick,
    #[serde(default = "default_steps")]
    pub steps: u16,
    /// Step subdivision as ticks per step (default sixteenth = 240).
    #[serde(default = "default_step_ticks")]
    pub step_ticks: Tick,
    pub lanes: Vec<Lane>,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn default_steps() -> u16 {
    16
}
fn default_step_ticks() -> Tick {
    Tick(240)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lane {
    pub channel_id: ChannelId,
    pub notes: Vec<Note>,
    #[serde(default)]
    pub controllers: Vec<ControllerEvent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub id: NoteId,
    pub tick: Tick,
    pub duration_ticks: Tick,
    pub pitch: u8,
    /// (0, 1].
    pub velocity: f32,
    #[serde(default)]
    pub channel: u8,
    /// A choke of the note, in ticks from its start (review 6405732212): it cuts what still
    /// sounds of it, release and all, and drops its key from an arpeggiator that holds it
    /// (Latch). At or before the note's end the note ends with a choke at its end, in place of
    /// its key-up (a note lengthened is choked at its new end); after it, the key-up comes first
    /// and the choke later (the note sounding its release, or kept by Latch). One past its
    /// pattern's end is never sent. `None` for a note that ends with its key-up alone. A take
    /// records it where the player choked the note.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choke: Option<Tick>,
    /// Among notes that start on the same tick, the order they were pressed in (lower first),
    /// as a take records it (review 6417011446: an arpeggiator playing As Played steps through
    /// them in that order). `None`: by pitch, as before. Saved only where it tells notes apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<u32>,
    /// What an All Notes Off, a cancellation or a panic did there in an arpeggiator to its press,
    /// in ticks from its start (at or after its end; review 6417011446 and the reviews of PR
    /// #81 after it): the steps of it sounding enter their release there (they do not play on
    /// to their gates' end; not when `unlatch_spares_steps`), and the press leaves the latch,
    /// unless `unlatch_keeps` (the pedal kept it). Nothing is cut, and an instrument without an arpeggiator hears nothing. `None`:
    /// nothing such reached it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlatch: Option<Tick>,
    /// At its `unlatch`, the press stays (an All Notes Off under the pedal): only the steps of it
    /// sounding end, released (review 6418551113). Not written when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unlatch_keeps: bool,
    /// At its `unlatch`, no step of it was sounding to end: the press alone is settled there
    /// (review 6426295402: a clip trimmed before it keeps the steps it plays to their gates). Not
    /// written when false (older takes: the steps end).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unlatch_spares_steps: bool,
}

impl Note {
    /// End position; saturates (validated projects stay far below the bound, see `MAX_TICK`).
    pub fn end_tick(&self) -> Tick {
        Tick(self.tick.0.saturating_add(self.duration_ticks.0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControllerKind {
    Cc { cc: u8, value: f32 },
    PitchBend { value: f32 },
    ChannelPressure { value: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ControllerEvent {
    pub id: ControllerEventId,
    pub tick: Tick,
    pub channel: u8,
    #[serde(flatten)]
    pub kind: ControllerKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub id: TrackId,
    pub name: String,
    #[serde(default)]
    pub color: Option<[u8; 3]>,
    #[serde(default)]
    pub mute: bool,
    #[serde(default)]
    pub solo: bool,
    #[serde(default)]
    pub height: Option<f32>,
    /// Mixer channel that audio clips on this track play into; `None` = master.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixer_id: Option<MixerChannelId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClipContent {
    Pattern {
        pattern_id: PatternId,
        #[serde(default)]
        source_offset_ticks: Tick,
        #[serde(default)]
        looped: bool,
    },
    Audio {
        asset_id: AssetId,
        source_offset_frames: u64,
        source_length_frames: u64,
        #[serde(default)]
        gain_db: Db,
        #[serde(default)]
        fade_in_frames: u64,
        #[serde(default)]
        fade_out_frames: u64,
        #[serde(default = "one_f64")]
        playback_rate: f64,
        /// How far into its fade-in the clip starts (source frames): the right half of a clip
        /// split inside its fade-in continues the same ramp. 0 for a whole fade.
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        fade_in_offset_frames: u64,
        /// How much of its fade-out lies after the clip's end (source frames): the left half of
        /// a clip split inside its fade-out continues the same ramp. 0 for a whole fade.
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        fade_out_offset_frames: u64,
    },
    Automation {
        curve_id: CurveId,
        #[serde(default)]
        source_offset_ticks: Tick,
        #[serde(default)]
        looped: bool,
    },
}

fn one_f64() -> f64 {
    1.0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub id: ClipId,
    pub track_id: TrackId,
    pub start_tick: Tick,
    /// For audio clips this is a derived display cache; the source bounds are authoritative.
    pub length_ticks: Tick,
    #[serde(default)]
    pub muted: bool,
    #[serde(flatten)]
    pub content: ClipContent,
    /// The clip this one is the right half of, when Split made it (review 6416545368): while it
    /// still starts where that clip stops, on its track and in its source, a pattern note of
    /// that clip plays on into it, as it did before the split (Split sets it on audio and
    /// automation halves too, where nothing reads it). `None` for clips Split did not make: two
    /// clips placed or trimmed to meet stay separate, and a note ends at its clip's end, as
    /// before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_from: Option<ClipId>,
}

impl Clip {
    /// End position; saturates (validated projects stay far below the bound, see `MAX_TICK`).
    pub fn end_tick(&self) -> Tick {
        Tick(self.start_tick.0.saturating_add(self.length_ticks.0))
    }
}

impl Pattern {
    /// An independent copy under new ids (pattern, notes, controller events) — "make unique".
    pub fn duplicate(&self, name: String) -> Pattern {
        let mut p = self.clone();
        p.id = PatternId::new();
        p.name = name;
        for lane in &mut p.lanes {
            for n in &mut lane.notes {
                n.id = NoteId::new();
            }
            for c in &mut lane.controllers {
                c.id = ControllerEventId::new();
            }
        }
        p
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendTap {
    PreFader,
    PostFader,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Send {
    pub target_id: MixerChannelId,
    pub level_db: Db,
    pub tap: SendTap,
    /// `true` routes into the target's sidechain input instead of its main input.
    #[serde(default)]
    pub sidechain: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MixerChannel {
    pub id: MixerChannelId,
    pub name: String,
    #[serde(default)]
    pub color: Option<[u8; 3]>,
    pub gain_db: Db,
    pub pan: Pan,
    #[serde(default)]
    pub mute: bool,
    #[serde(default)]
    pub solo: bool,
    pub inserts: Vec<Instance>,
    pub sends: Vec<Send>,
    /// Main output target; `None` for master only.
    #[serde(default)]
    pub output_id: Option<MixerChannelId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mixer {
    pub master_id: MixerChannelId,
    pub channels: Vec<MixerChannel>,
    /// Master output protection (limiter) enabled. Disabling is an explicit user choice.
    #[serde(default = "default_true")]
    pub master_protection: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Interpolation {
    Step,
    Linear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationMode {
    Off,
    Read,
    Touch,
    Write,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AutomationPoint {
    pub id: PointId,
    pub tick: Tick,
    /// Normalized [0,1].
    pub value: f32,
    pub interpolation: Interpolation,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AutomationTarget {
    pub instance_id: InstanceId,
    pub param_id: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AutomationCurve {
    pub id: CurveId,
    pub name: String,
    pub target: AutomationTarget,
    pub points: Vec<AutomationPoint>,
    #[serde(default = "default_mode")]
    pub mode: AutomationMode,
    /// Orphaned (target missing) curves stay disabled until repaired.
    #[serde(default)]
    pub disabled: bool,
    /// Pattern automation: ticks are relative to the pattern's start and the curve plays
    /// whenever the pattern plays (looping in pattern mode, inside each of its clips in song
    /// mode). `None`: song automation, placed by automation clips.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern_id: Option<PatternId>,
}

fn default_mode() -> AutomationMode {
    AutomationMode::Read
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MidiMapping {
    pub id: MappingId,
    /// Persistent device fingerprint (name), or `None` for any input.
    pub device: Option<String>,
    pub channel: Option<u8>,
    pub cc: u8,
    pub target: AutomationTarget,
    pub min: f32,
    pub max: f32,
    pub invert: bool,
}

impl Project {
    /// A new playable project: one default synth channel, one empty pattern,
    /// master mixer channel, 120 BPM 4/4 48 kHz.
    pub fn new_default(name: &str, synth_state: Value) -> Self {
        let master_id = MixerChannelId::new();
        let channel_mixer_id = MixerChannelId::new();
        let pattern_id = PatternId::new();
        let channel_id = ChannelId::new();
        Self {
            schema_version: crate::SCHEMA_VERSION,
            project_id: ProjectId::new(),
            name: name.to_owned(),
            ppq: rawdawg_types::units::PPQ,
            sample_rate_hz: SampleRate::DEFAULT,
            tempo: vec![TempoPoint { tick: Tick::ZERO, us_per_quarter: UsPerQuarter::DEFAULT }],
            meter: vec![MeterPoint { tick: Tick::ZERO, numerator: 4, denominator: 4 }],
            assets: vec![],
            channels: vec![Channel {
                id: channel_id,
                name: "Synth".to_owned(),
                color: Some([0x87, 0xC8, 0xA2]),
                instrument: Instance::native(rawdawg_types::ids::native_types::SYNTH, synth_state),
                gain_db: Db::UNITY,
                pan: Pan::CENTER,
                mute: false,
                solo: false,
                mixer_id: channel_mixer_id,
            }],
            patterns: vec![Pattern {
                id: pattern_id,
                name: "Pattern 1".to_owned(),
                color: None,
                length_ticks: Tick(3840),
                steps: 16,
                step_ticks: Tick(240),
                lanes: vec![Lane { channel_id, notes: vec![], controllers: vec![] }],
            }],
            tracks: vec![],
            clips: vec![],
            mixer: Mixer {
                master_id,
                channels: vec![
                    MixerChannel {
                        id: master_id,
                        name: "Master".to_owned(),
                        color: None,
                        gain_db: Db::UNITY,
                        pan: Pan::CENTER,
                        mute: false,
                        solo: false,
                        inserts: vec![],
                        sends: vec![],
                        output_id: None,
                    },
                    MixerChannel {
                        id: channel_mixer_id,
                        name: "Insert 1".to_owned(),
                        color: None,
                        gain_db: Db::UNITY,
                        pan: Pan::CENTER,
                        mute: false,
                        solo: false,
                        inserts: vec![],
                        sends: vec![],
                        output_id: Some(master_id),
                    },
                ],
                master_protection: true,
            },
            automation: vec![],
            midi_mappings: vec![],
            r#loop: None,
            selected_pattern: Some(pattern_id),
            revision: 0,
            extensions: BTreeMap::new(),
        }
    }

    pub fn channel(&self, id: ChannelId) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }
    pub fn channel_mut(&mut self, id: ChannelId) -> Option<&mut Channel> {
        self.channels.iter_mut().find(|c| c.id == id)
    }
    pub fn pattern(&self, id: PatternId) -> Option<&Pattern> {
        self.patterns.iter().find(|p| p.id == id)
    }
    pub fn pattern_mut(&mut self, id: PatternId) -> Option<&mut Pattern> {
        self.patterns.iter_mut().find(|p| p.id == id)
    }
    pub fn mixer_channel(&self, id: MixerChannelId) -> Option<&MixerChannel> {
        self.mixer.channels.iter().find(|c| c.id == id)
    }
    pub fn mixer_channel_mut(&mut self, id: MixerChannelId) -> Option<&mut MixerChannel> {
        self.mixer.channels.iter_mut().find(|c| c.id == id)
    }
    /// Find any instance (instrument or insert) by id.
    pub fn instance(&self, id: InstanceId) -> Option<&Instance> {
        self.channels.iter().map(|c| &c.instrument).chain(self.mixer.channels.iter().flat_map(|m| m.inserts.iter())).find(|i| i.id == id)
    }
    pub fn instance_mut(&mut self, id: InstanceId) -> Option<&mut Instance> {
        if let Some(c) = self.channels.iter_mut().find(|c| c.instrument.id == id) {
            return Some(&mut c.instrument);
        }
        self.mixer.channels.iter_mut().flat_map(|m| m.inserts.iter_mut()).find(|i| i.id == id)
    }
    pub fn tempo_map(&self) -> Result<rawdawg_transport::TempoMap, rawdawg_transport::MapError> {
        rawdawg_transport::TempoMap::new(self.tempo.iter().map(|t| rawdawg_transport::TempoEntry { tick: t.tick, us_per_quarter: t.us_per_quarter }).collect())
    }
    pub fn meter_map(&self) -> Result<rawdawg_transport::MeterMap, rawdawg_transport::MapError> {
        rawdawg_transport::MeterMap::new(self.meter.iter().map(|m| rawdawg_transport::MeterEntry { tick: m.tick, meter: m.meter() }).collect())
    }
}
