//! Compile a project into a prepared render plan (off the RT thread).

use crate::assets::AssetResolver;
use crate::note_stage::NoteStage;
use crate::schedule::Schedule;
use rawdawg_dsp::delayline::DelayLine;
use rawdawg_dsp::limiter::PeakLimiter;
use rawdawg_dsp::processor::{PrepareSpec, Processor};
use rawdawg_dsp::smooth::{BypassSwitch, Smoother};
use rawdawg_dsp::{AudioBuffer, BusLayout};
use rawdawg_project::{ClipContent, Project};
use rawdawg_synthesizer::Synth;
use rawdawg_synthesizer::TableSender;
use rawdawg_transport::{MeterMap, TempoMap};
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::{Db, SampleRate};
use rawdawg_types::{ChannelId, InstanceId, MixerChannelId};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

#[derive(Debug, thiserror::Error)]
pub enum CompileError {
    #[error("project invalid: {0}")]
    Invalid(String),
    #[error("unsupported instrument type {0}")]
    UnsupportedInstrument(String),
    #[error("instrument state for channel {0} is invalid: {1}")]
    InstrumentState(String, String),
    #[error("prepare failed for {0}: {1}")]
    Prepare(String, String),
    #[error("limit exceeded: {0}")]
    Limit(String),
}

pub struct ChannelNode {
    pub id: ChannelId,
    pub instance_id: InstanceId,
    pub name: String,
    pub processor: Box<dyn Processor>,
    /// Hash of (type id, serialized state) this processor was built from.
    pub fingerprint: u64,
    /// The live instance with this id matches `fingerprint`: migrate its state on swap.
    pub carry_over: bool,
    /// Where in the app's command stream this processor was built from the project: parameter
    /// events sent before it are superseded by that state. Set when the plan is published
    /// ([`crate::engine::EngineHandle::publish_plan`]) and kept from the previous plan when the
    /// processor carries over ([`Plan::migrate_from`]).
    pub built_at: u64,
    /// Where in the command stream the releases this instrument takes begin (note-offs, chokes,
    /// all-notes-off, All Sound Off, hold pedal lifts): those sent before it end notes of an
    /// instrument that is gone. `built_at`, except for a synth rebuilt from silence that took its
    /// predecessor's held keys ([`Processor::keep_playing_from`]): their releases, queued before
    /// the rebuild, are its own (review 6404702383). Attacks and everything else sent before
    /// `built_at` stay the old instrument's (review 6404863106).
    pub releases_from: u64,
    pub gain: Smoother,
    pub pan_l: Smoother,
    pub pan_r: Smoother,
    pub mute: bool,
    pub solo: bool,
    /// 1 while mute and solo let the channel play, else 0 ([`gate`]).
    pub gate: Smoother,
    pub mixer_index: usize,
    /// Peak meter of the last block (copied to status).
    pub peak: f32,
    pub latency: u32,
    pub comp_frames: usize,
    pub comp: [DelayLine; 2],
    /// The note stage between the channel's events and its instrument (CORE-09). Its ledger is
    /// the running instrument's: a plan swap carries it with the instrument that got the attacks
    /// (same channel, same instance, carried over), and a rebuilt or replaced instrument starts
    /// with an empty one (review 6365105478).
    pub notes: NoteStage,
    /// Scratch of a plan swap: this channel's index in the plan replacing this one, when its
    /// running instrument (and note stage) goes on there; `u16::MAX` otherwise (no such channel,
    /// or its instrument rebuilt or replaced). Written by [`Plan::migrate_from`].
    pub moved_to: u16,
}

/// What a processor slot refers to (slots: channels first, then inserts in mixer order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Channel(usize),
    Insert { mixer: usize, insert: usize },
}

pub struct MixerNode {
    pub id: MixerChannelId,
    pub name: String,
    pub gain: Smoother,
    pub pan_l: Smoother,
    pub pan_r: Smoother,
    pub mute: bool,
    /// 1 while mute and solo let the strip play, else 0 ([`gate`]).
    pub gate: Smoother,
    /// The same for what reaches its output: a strip that only feeds a soloed one's sidechain
    /// plays, but not into the mix.
    pub output_gate: Smoother,
    /// The same for the audio clips playing into it ([`Plan::plays_all`]).
    pub clip_gate: Smoother,
    pub output_index: Option<usize>,
    pub buffer: AudioBuffer,
    pub peak_l: f32,
    pub peak_r: f32,
    pub inserts: Vec<InsertNode>,
    pub sends: Vec<SendNode>,
    /// Indices into `sends` in [`SendKey`] order, prepared off-thread so migration matches the
    /// sends of two plans in one linear merge.
    pub send_order: Vec<usize>,
    /// External sidechain input summed from `sidechain` sends.
    pub sidechain: AudioBuffer,
    pub sidechain_fed: bool,
    /// Compensation delay on the main-output contribution (frames).
    pub comp_frames: usize,
    pub comp: [DelayLine; 2],
    /// Latency at this node's input (max over its sources) and output (+ inserts).
    pub latency_in: u32,
    pub latency_out: u32,
    /// The audio clips playing into this node, delayed by `latency_in` like its other sources.
    /// `None`: nothing here is late, and clips go straight into `buffer`.
    pub clips: Option<ClipBus>,
}

/// Where a node's audio clips are summed before their compensation delay.
pub struct ClipBus {
    pub buffer: AudioBuffer,
    pub comp_frames: usize,
    pub comp: [DelayLine; 2],
}

/// Automation on its way to an insert: the audio a value belongs to arrives there later, by the
/// latency before the insert, so the value waits as long. In the order it falls due (the wait is
/// the same for all). Bounded; allocated off the audio thread.
pub struct LateParams {
    queue: std::collections::VecDeque<LateParam>,
    capacity: usize,
    /// The insert's automated parameters, ascending, each with the last value queued for it.
    last: Vec<LastQueued>,
}

#[derive(Clone, Copy, Debug)]
struct LastQueued {
    id: rawdawg_types::ParamId,
    queued: Option<LateParam>,
    /// Scratch of [`LateParams::keep_newest_before`]: the newest value waiting.
    newest: Option<f32>,
}

#[derive(Clone, Copy, Debug)]
pub struct LateParam {
    /// Frame of the engine's own count of rendered frames.
    pub due: u64,
    pub id: rawdawg_types::ParamId,
    pub value: f32,
}

impl LateParams {
    /// For an insert with these `automated` parameters (ascending).
    pub fn new(capacity: usize, automated: impl IntoIterator<Item = rawdawg_types::ParamId>) -> Self {
        let last = automated.into_iter().map(|id| LastQueued { id, queued: None, newest: None }).collect();
        Self { queue: std::collections::VecDeque::with_capacity(capacity), capacity, last }
    }
    fn last_of(&mut self, id: rawdawg_types::ParamId) -> Option<&mut LastQueued> {
        self.last.binary_search_by_key(&id.0, |l| l.id.0).ok().map(|k| &mut self.last[k])
    }
    /// `false` when full (nothing is allocated here).
    pub fn push(&mut self, p: LateParam) -> bool {
        let room = self.queue.len() < self.capacity;
        if room {
            self.queue.push_back(p);
            if let Some(l) = self.last_of(p.id) {
                l.queued = Some(p);
            }
        }
        room
    }
    /// Whether the last value queued for `id` is this one, and is not due before frame `now` (so
    /// it still waits): the parameter keeps it from there on, and writing it again changes
    /// nothing. Edits in quick succession restore every value each time, and would fill the queue
    /// with them.
    pub fn is_on_its_way(&mut self, id: rawdawg_types::ParamId, value: f32, now: u64) -> bool {
        self.last_of(id).and_then(|l| l.queued).is_some_and(|q| q.value == value && q.due >= now)
    }
    /// Go on with what waits in `old`, the queue of the plan before: audio already on its way
    /// keeps its values, also those of a curve this plan no longer has. In the larger of the two
    /// buffers, which has room for both: at any time what waits is one stretch of automation,
    /// its front from the old plan and the rest from this one, and each buffer has room for
    /// twice the densest stretch of its own.
    fn take_over(&mut self, old: &mut Self) {
        if old.capacity >= self.capacity {
            std::mem::swap(&mut self.queue, &mut old.queue);
            std::mem::swap(&mut self.capacity, &mut old.capacity);
        } else {
            // (fewer than fit in the smaller one)
            self.queue.append(&mut old.queue);
        }
        let mut before = old.last.iter().peekable();
        for l in &mut self.last {
            while before.next_if(|b| b.id.0 < l.id.0).is_some() {}
            if let Some(b) = before.next_if(|b| b.id == l.id) {
                l.queued = b.queued;
            }
        }
    }
    /// The next value due before frame `end`. It waits on until it is taken ([`Self::pop`]).
    pub fn next_before(&self, end: u64) -> Option<LateParam> {
        self.queue.front().copied().filter(|p| p.due < end)
    }
    pub fn pop(&mut self) {
        self.queue.pop_front();
    }
    /// Of the values due before frame `end`, keep the newest of each parameter, at the place in
    /// the queue of the one that waits longest: the insert had no room for them all, and however
    /// long that lasts, no more wait for it than it has parameters, and each gets its turn. How
    /// many were left out.
    pub fn keep_newest_before(&mut self, end: u64) -> usize {
        let due = self.queue.partition_point(|p| p.due < end);
        for i in 0..due {
            let p = self.queue[i];
            if let Some(l) = self.last_of(p.id) {
                l.newest = Some(p.value);
            }
        }
        let mut kept = 0;
        for i in 0..due {
            let mut p = self.queue[i];
            // (a parameter this plan no longer automates keeps all)
            if let Some(l) = self.last_of(p.id) {
                let Some(newest) = l.newest.take() else { continue };
                p.value = newest;
            }
            self.queue[kept] = p;
            kept += 1;
        }
        self.queue.drain(kept..due);
        due - kept
    }
}

/// Room for every automation value that can wait `delay` frames for one insert, whose values are
/// scheduled at `frames` (ascending): the densest stretch of the song that long, twice over
/// for a seek or a loop wrap inside it, the whole loop as often as it fits, and the values the
/// restore at each pass writes, one for each of its `automated` parameters. (A plan swap's
/// restore writes only what is not on its way already, [`LateParams::is_on_its_way`]. Edits that
/// each change many curves within one such delay may still find it full: what is refused then is
/// counted, and written once there is room.)
fn late_capacity(frames: &[i64], automated: usize, delay: u32, max_frames: usize, (loop_start, loop_end): (i64, i64)) -> usize {
    if frames.is_empty() || delay == 0 {
        return 0;
    }
    let window = i64::from(delay) + max_frames as i64;
    let (mut most, mut lo) = (0usize, 0usize);
    for hi in 0..frames.len() {
        while frames[hi] - frames[lo] > window {
            lo += 1;
        }
        most = most.max(hi - lo + 1);
    }
    let in_loop = frames.partition_point(|f| *f < loop_end).saturating_sub(frames.partition_point(|f| *f < loop_start));
    let passes = (window / (loop_end - loop_start).max(1)) as usize + 2;
    (2 * most).max(in_loop.saturating_mul(passes)).saturating_add(automated.saturating_mul(passes).max(256)).min(MAX_LATE_PARAMS)
}

/// Most automation values that wait for one insert.
const MAX_LATE_PARAMS: usize = 1 << 16;

/// One effect in a mixer channel's insert chain.
pub struct InsertNode {
    pub instance_id: InstanceId,
    pub processor: Box<dyn Processor>,
    pub fingerprint: u64,
    pub carry_over: bool,
    /// As [`ChannelNode::built_at`].
    pub built_at: u64,
    pub bypass: bool,
    /// `bypass` as it is heard: a fade each way. The processor runs until it rests.
    pub switch: BypassSwitch,
    pub has_mix: bool,
    pub mix: Smoother,
    pub latency: u32,
    /// Dry copy delayed by `latency` for wet/dry mixing and true bypass alignment.
    pub dry: [DelayLine; 2],
    /// Processor slot (event stage / meter index).
    pub slot: usize,
    /// How late the audio is when it reaches this insert: the node's `latency_in` and the
    /// inserts before it. Automation waits as long (`late`).
    pub input_latency: u32,
    pub late: LateParams,
    /// Delay of the node's sidechain signal after this insert, so that it reaches the next one
    /// with the audio (0: no sidechain, no later insert, or no latency here).
    pub sidechain_frames: usize,
    pub sidechain_comp: [DelayLine; 2],
}

/// A send edge into another mixer channel (main input or sidechain).
pub struct SendNode {
    pub target_index: usize,
    /// What makes this send the same edge in another plan (indices may differ between plans).
    pub key: SendKey,
    pub gain: Smoother,
    /// 1 while solo lets the send deliver, else 0 ([`gate`]).
    pub gate: Smoother,
    pub pre_fader: bool,
    pub sidechain: bool,
    pub comp_frames: usize,
    pub comp: [DelayLine; 2],
}

/// A send's identity across recompiles: its target, kind, and which of the strip's sends with
/// that target and kind it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SendKey {
    pub target: MixerChannelId,
    pub sidechain: bool,
    pub pre_fader: bool,
    pub ordinal: u32,
}

/// Continue a running processor in the new plan (see [`Plan::migrate_from`]).
fn carry_processor(new: &mut Box<dyn Processor>, old: &mut Box<dyn Processor>) {
    if !new.carries_live_state() && Processor::type_id(new.as_ref()) == Processor::type_id(old.as_ref()) {
        // same type and state, prepared with the same spec: the running instance continues
        std::mem::swap(new, old);
    } else {
        new.migrate_from(old.as_mut());
    }
}

/// Turn an effect that rested while bypassed on again in the new plan: with the parameter values
/// it has by now, without the sound it still held (echoes and tails from before the bypass),
/// unless it holds it on purpose ([`Processor::holds_sound`]: Freeze). The new plan's own native processor is silent already, so it takes the values over; emptying
/// the old one's buffers here would take too long (a long impulse response has tens of MB).
fn start_processor(new: &mut Box<dyn Processor>, old: &mut Box<dyn Processor>) {
    if new.carries_live_state() {
        carry_processor(new, old);
        if !new.holds_sound() {
            new.silence();
        }
    } else if old.holds_sound() {
        carry_processor(new, old);
    } else if Processor::type_id(new.as_ref()) == Processor::type_id(old.as_ref()) {
        for d in old.descriptors() {
            if let Some(value) = old.param(d.id)
                && new.param(d.id) != Some(value)
            {
                new.set_param(d.id, value);
            }
        }
    }
}

/// Everything the RT thread needs; immutable topology, mutable DSP state.
pub struct Plan {
    pub revision: u64,
    /// Commands the app had sent when it published this plan ([`crate::engine::EngineHandle::publish_plan`]);
    /// parameter events among them are superseded for processors this plan built fresh.
    pub commands_before: u64,
    pub sample_rate: SampleRate,
    pub max_frames: usize,
    pub channels: Vec<ChannelNode>,
    pub mixer: Vec<MixerNode>,
    /// Mixer processing order (sources before their outputs; master last).
    pub mixer_order: Vec<usize>,
    pub master_index: usize,
    pub master_limiter: PeakLimiter,
    pub master_protection: bool,
    pub scratch: AudioBuffer,
    pub pattern_schedule: Schedule,
    pub song_schedule: Schedule,
    /// The automated parameters (by their place in the schedule's [`ParamIndex`], one bit each)
    /// whose value at the playhead is still to be written. Room for either schedule's.
    ///
    /// [`ParamIndex`]: crate::schedule::ParamIndex
    pub param_pending: Vec<u64>,
    /// The project's tempo map: Song mode's.
    pub tempo: TempoMap,
    /// Pattern mode's: the tempo at tick 0 throughout, as the pattern schedule and a Pattern
    /// take use it ([`Schedule::for_pattern`]).
    pub pattern_tempo: TempoMap,
    pub meter: MeterMap,
    pub any_solo: bool,
    pub solo_mixer: Vec<bool>,
    /// Mixer nodes that are not on a soloed path but feed one through a sidechain send
    /// (and everything upstream of them): they keep processing and delivering to those
    /// dependencies, while their own output to the mix stays silent.
    pub solo_feed: Vec<bool>,
    /// Mixer nodes that play all that is routed straight to them: every one while nothing is
    /// soloed; else those soloed themselves and those of `solo_feed`. Another node on a soloed
    /// path (the strip of a soloed rack channel, a bus or the master below a soloed strip) plays
    /// its soloed rack channels and the strips it gets, not the channels and audio clips
    /// that share it (issue #140).
    pub plays_all: Vec<bool>,
    /// Processor slots (events and meters are addressed by slot index).
    pub slots: Vec<Slot>,
    pub slot_instances: Vec<InstanceId>,
    /// Input copy for inserts (frames × 2).
    pub fx_in: AudioBuffer,
    /// Latency from the master's sources to its output, frames (published for UI/export).
    pub output_latency: u32,
    /// Delay of the metronome and the count-in by `output_latency`: a click falls on the beat heard.
    pub click_comp: DelayLine,
    /// Audio clips of unmuted tracks (song mode), sorted by start frame.
    pub audio_clips: Vec<AudioClipNode>,
}

/// An audio clip resolved for playback (song mode): resident decoded asset, project-frame
/// bounds and the mixer node it plays into. Rates and fades are in output frames.
/// Where an audio clip's samples come from.
pub enum ClipSource {
    Resident(std::sync::Arc<rawdawg_sampler::SampleAsset>),
    Streamed(crate::stream::ClipStream),
}

pub struct AudioClipNode {
    pub clip_id: rawdawg_types::ClipId,
    pub source: ClipSource,
    /// First project frame of the clip and its length in output frames.
    pub start_frame: i64,
    pub len_frames: i64,
    /// Source frame of the clip's first output frame and source frames per output frame.
    pub source_offset: f64,
    pub rate: f64,
    pub gain: f32,
    /// Fades in output frames: the whole ramp's length, and how far into the fade-in the clip
    /// starts / how much of the fade-out lies after its end (a split clip's halves).
    pub fade_in: f64,
    pub fade_out: f64,
    pub fade_in_offset: f64,
    pub fade_out_offset: f64,
    pub mixer_index: usize,
}

/// Maximum audio clips a plan plays (bounded per-block work).
pub const MAX_AUDIO_CLIPS: usize = 4096;

/// Processor slot layout shared by the compiler and the scheduler: channels in project
/// order, then every insert of every mixer channel in project order.
pub fn slot_layout(project: &Project) -> Vec<InstanceId> {
    let mut v: Vec<InstanceId> = project.channels.iter().map(|c| c.instrument.id).collect();
    for m in &project.mixer.channels {
        v.extend(m.inserts.iter().map(|i| i.id));
    }
    v
}

/// The left and right gain of a pan position; a changed one is glided to, as a fader's.
fn pan_gains(pan: rawdawg_types::units::Pan, sample_rate: f64) -> (Smoother, Smoother) {
    let (l, r) = pan.equal_power_gains();
    (Smoother::new(l, 0.01, sample_rate as f32), Smoother::new(r, 0.01, sample_rate as f32))
}

/// What mute or solo opens and shuts, as a gain that glides between 0 and 1 when a plan changes
/// it: cut in the middle of a wave, the sound would click.
fn gate(open: bool, sample_rate: f64) -> Smoother {
    Smoother::new(if open { 1.0 } else { 0.0 }, 0.01, sample_rate as f32)
}

/// The gate lets nothing through, and no fade is running.
pub(crate) fn is_shut(gate: &Smoother) -> bool {
    gate.is_settled() && gate.target() == 0.0
}

/// Stable in-process fingerprint of an instance's committed state.
pub fn fingerprint_state(type_id: &str, state: &serde_json::Value) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    type_id.hash(&mut h);
    serde_json::to_vec(state).unwrap_or_default().hash(&mut h);
    h.finish()
}

fn state_bytes(inst: &rawdawg_project::Instance, channel_name: &str) -> Result<Option<Vec<u8>>, CompileError> {
    if inst.state.is_null() || !inst.state.as_object().is_some_and(|o| !o.is_empty()) {
        return Ok(None);
    }
    serde_json::to_vec(&inst.state).map(Some).map_err(|e| CompileError::InstrumentState(channel_name.to_owned(), e.to_string()))
}

/// Build an (unprepared) processor for a native instrument instance, plus its
/// live table channel for synths. Also used by the app for main-thread mirrors.
/// Stand-in for a third-party plugin that is not available (format not hosted yet, or the
/// plugin is missing): instruments stay silent, inserts pass audio through; the project's
/// state (inline or opaque file) is never touched. Reported in `CompileOutput::missing_plugins`.
pub struct MissingPlugin {
    type_id: &'static str,
    insert: bool,
}

impl Processor for MissingPlugin {
    fn type_id(&self) -> &'static str {
        self.type_id
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn descriptors(&self) -> &'static [rawdawg_types::ParamDescriptor] {
        &[]
    }
    fn prepare(&mut self, _spec: &rawdawg_dsp::processor::PrepareSpec) -> Result<(), rawdawg_dsp::processor::PrepareError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut rawdawg_dsp::processor::ProcessContext<'_>) {
        if self.insert {
            ctx.audio.copy_input_to_output();
        } else {
            for out in ctx.audio.outputs.iter_mut() {
                out[..ctx.audio.frames].fill(0.0);
            }
        }
    }
    fn reset(&mut self) {}
    fn param(&self, _id: rawdawg_types::ParamId) -> Option<f32> {
        None
    }
    fn set_param(&mut self, _id: rawdawg_types::ParamId, _v: f32) -> bool {
        false
    }
    fn save_state(&self) -> Vec<u8> {
        Vec::new()
    }
    fn load_state(&mut self, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

fn missing_label(inst: &rawdawg_project::Instance, owner: &str) -> String {
    format!("{} is not available — its state is preserved", plugin_label(inst, owner))
}

/// A plugin as a message names it: whose it is, its name and its format.
pub fn plugin_label(inst: &rawdawg_project::Instance, owner: &str) -> String {
    format!("{owner}: {} ({:?})", if inst.display_name.is_empty() { inst.type_id.as_str() } else { inst.display_name.as_str() }, inst.format)
}

/// The type of the silent stand-in for an instrument that is not available, and of the one that
/// passes on what an effect that is not available would have processed.
pub(crate) const MISSING_INSTRUMENT: &str = "missing.instrument";
pub(crate) const MISSING_EFFECT: &str = "missing.effect";

pub fn make_instrument(inst: &rawdawg_project::Instance, channel_name: &str, assets: &dyn AssetResolver) -> Result<(Box<dyn Processor>, Option<TableSender>), CompileError> {
    if inst.format != rawdawg_project::PluginFormat::Native {
        return Ok((Box::new(MissingPlugin { type_id: MISSING_INSTRUMENT, insert: false }), None));
    }
    match inst.type_id.as_str() {
        rawdawg_types::ids::native_types::SYNTH => {
            let mut synth = Synth::default();
            if let Some(bytes) = state_bytes(inst, channel_name)? {
                synth.load_state(&bytes).map_err(|e| CompileError::InstrumentState(channel_name.to_owned(), e))?;
            }
            let (sender, inbox) = rawdawg_synthesizer::table_channel();
            synth.set_table_inbox(inbox);
            Ok((Box::new(synth), Some(sender)))
        }
        rawdawg_types::ids::native_types::MORPH => {
            let mut rack = rawdawg_synthesizer::morph_rack::MorphRack::default();
            if let Some(bytes) = state_bytes(inst, channel_name)? {
                rack.load_state(&bytes).map_err(|e| CompileError::InstrumentState(channel_name.to_owned(), e))?;
            }
            Ok((Box::new(rack), None))
        }
        rawdawg_types::ids::native_types::SAMPLER => {
            let patch = match state_bytes(inst, channel_name)? {
                Some(bytes) => rawdawg_sampler::SamplerPatch::from_json(&bytes).map_err(|e| CompileError::InstrumentState(channel_name.to_owned(), e))?,
                None => rawdawg_sampler::SamplerPatch::default(),
            };
            let asset = patch.asset_id.as_ref().and_then(|id| assets.sample(id));
            Ok((Box::new(rawdawg_sampler::Sampler::new(patch, asset)), None))
        }
        rawdawg_types::ids::native_types::SF2 => {
            let patch = match state_bytes(inst, channel_name)? {
                Some(bytes) => serde_json::from_slice::<rawdawg_sampler::Sf2Patch>(&bytes).map_err(|e| CompileError::InstrumentState(channel_name.to_owned(), e.to_string()))?,
                None => rawdawg_sampler::Sf2Patch::default(),
            };
            let font = patch.asset_id.as_ref().and_then(|id| assets.soundfont(id));
            Ok((Box::new(rawdawg_sampler::Sf2Player::new(patch, font)), None))
        }
        other => Err(CompileError::UnsupportedInstrument(other.to_owned())),
    }
}

/// Result of a compile: the plan plus coordinator-side handles.
pub struct CompileOutput {
    pub plan: Plan,
    /// Live table senders for instances that were (re)created; absent for carried-over ones.
    pub table_senders: Vec<(InstanceId, TableSender)>,
    /// Fingerprints of every instrument and insert instance in the plan.
    pub fingerprints: HashMap<InstanceId, u64>,
    /// Processor slot of every instance (meters, parameter events).
    pub slots: HashMap<InstanceId, usize>,
    pub output_latency: u32,
    /// Decoding worker for streamed audio clips; keep it alive while the plan plays.
    pub stream_worker: Option<crate::stream::StreamWorker>,
    /// Third-party instances replaced by silent/pass-through stand-ins (state preserved).
    pub missing_plugins: Vec<String>,
}

/// Build an (unprepared) native effect processor for an insert instance. Effects that
/// reference project assets (convolution impulse responses) get them resolved here, off-thread.
pub fn make_effect(inst: &rawdawg_project::Instance, owner: &str, _assets: &dyn AssetResolver) -> Result<Box<dyn Processor>, CompileError> {
    if inst.format != rawdawg_project::PluginFormat::Native {
        return Ok(Box::new(MissingPlugin { type_id: MISSING_EFFECT, insert: true }));
    }
    if !inst.type_id.as_str().starts_with(rawdawg_types::ids::native_types::FX_PREFIX) {
        return Err(CompileError::UnsupportedInstrument(inst.type_id.as_str().to_owned()));
    }
    let bytes = state_bytes(inst, owner)?;
    rawdawg_effects::make_effect(inst.type_id.as_str(), bytes.as_deref()).map_err(|e| CompileError::InstrumentState(owner.to_owned(), e))
}

/// Resolve asset-backed effect data after `prepare` (the IR is partitioned at the final rate).
pub fn attach_effect_assets(p: &mut dyn Processor, assets: &dyn AssetResolver) {
    if let Some(c) = p.as_any_mut().downcast_mut::<rawdawg_effects::convolution::Convolution>() {
        let ir = c
            .ir_asset_id()
            .and_then(rawdawg_types::AssetId::from_hex)
            .and_then(|id| assets.sample(&id))
            .map(|s| std::sync::Arc::new(rawdawg_effects::convolution::ImpulseResponse { name: s.name.clone(), sample_rate: s.sample_rate, channels: s.channels.clone() }));
        c.set_ir(ir);
    }
}

/// The ticks `clip` lasts from its start. An audio clip plays its piece of the recording at the
/// recording's own speed, whatever the tempo, so its length in ticks follows from that piece and
/// the tempo where it lies; the length the project keeps is only what that was when the clip was
/// last edited (issue #149: a raised tempo ended the song, and its export, before its last
/// recording had finished). To the nearest tick, as an edit sets it: a loop a few samples longer
/// than its bars does not push the song's end off the bar. The project's length where nothing is
/// known of the file, and for the other clips, whose length is in ticks.
pub fn played_length(project: &Project, tempo: &TempoMap, rate: SampleRate, assets: &dyn AssetResolver, clip: &rawdawg_project::Clip) -> rawdawg_types::units::Tick {
    let ClipContent::Audio { asset_id, source_offset_frames, source_length_frames, playback_rate, .. } = &clip.content else { return clip.length_ticks };
    // the file as the engine plays it, else as the project describes it
    let file = assets
        .sample(asset_id)
        .map(|s| (s.sample_rate, s.frames() as u64))
        .or_else(|| assets.stream_info(asset_id).map(|i| (i.sample_rate, i.frames)))
        .or_else(|| project.assets.iter().find(|a| a.id == *asset_id).and_then(|a| Some((a.original_rate_hz?, a.frames?))))
        .filter(|(file_rate, frames)| *file_rate > 0 && *frames > 0);
    let Some((file_rate, frames)) = file else { return clip.length_ticks };
    let step = (playback_rate * f64::from(file_rate) / rate.as_f64()).max(1e-6);
    let source = (*source_length_frames).min(frames.saturating_sub(*source_offset_frames)).max(1);
    let end = tempo.tick_to_frame(clip.start_tick, rate).saturating_add((source as f64 / step).ceil() as i64);
    rawdawg_types::units::Tick(((tempo.frame_to_tick_f64(end, rate) - clip.start_tick.0 as f64).round() as i64).max(1))
}

/// Compile and prepare. Allocates; never called on the RT thread.
///
/// `live` maps instance ids to the fingerprint of the state the currently running
/// processor is known to hold; matching nodes are flagged `carry_over` so the
/// audio thread migrates their voices/tables instead of restarting them.
/// Resolve the project's audio clips against the asset store. Clips on muted tracks and
/// clips whose asset is missing are skipped (missing assets are reported by the resolver).
fn audio_clip_nodes(
    project: &Project,
    tempo: &TempoMap,
    rate: SampleRate,
    master_index: usize,
    assets: &dyn AssetResolver,
    loop_frames: (i64, i64),
) -> (Vec<AudioClipNode>, Option<crate::stream::StreamWorker>) {
    let mut out = Vec::new();
    let mut stream_requests: Vec<crate::stream::StreamRequest> = Vec::new();
    let plays = rawdawg_project::arrangement::playing_clips(project);
    for (clip, plays) in project.clips.iter().zip(plays) {
        let ClipContent::Audio {
            asset_id,
            source_offset_frames,
            source_length_frames,
            gain_db,
            fade_in_frames,
            fade_out_frames,
            playback_rate,
            fade_in_offset_frames,
            fade_out_offset_frames,
        } = &clip.content
        else {
            continue;
        };
        if !plays || out.len() >= MAX_AUDIO_CLIPS {
            continue;
        }
        let Some(track) = project.tracks.iter().find(|t| t.id == clip.track_id) else { continue };
        // resident when the cache allows it, otherwise streamed from disk
        let (source, asset_rate, asset_frames) = match assets.sample(asset_id) {
            Some(asset) if asset.is_valid() && asset.frames() > 0 => {
                let (r, f) = (asset.sample_rate, asset.frames() as u64);
                (ClipSource::Resident(asset), r, f)
            }
            _ => match assets.stream_info(asset_id) {
                Some(info) if info.frames > 0 => {
                    // where the loop wrap enters this clip again: at the loop start when the clip
                    // spans it, at the clip's own start when it starts inside the loop
                    let start = tempo.tick_to_frame(clip.start_tick, rate);
                    let eff = (playback_rate * f64::from(info.sample_rate) / rate.as_f64()).max(1e-6);
                    let len = ((*source_length_frames as f64) / eff).ceil() as i64;
                    let (ls, le) = loop_frames;
                    let loop_entry = if start < ls && ls < start + len {
                        Some(*source_offset_frames + ((ls - start) as f64 * eff) as u64)
                    } else if ls <= start && start < le {
                        Some(*source_offset_frames)
                    } else {
                        None
                    };
                    stream_requests.push(crate::stream::StreamRequest { info: info.clone(), first_frame: *source_offset_frames, loop_entry });
                    (ClipSource::Streamed(crate::stream::ClipStream::placeholder(info.frames)), info.sample_rate, info.frames)
                }
                _ => continue,
            },
        };
        let mixer_index = track.mixer_id.and_then(|m| project.mixer.channels.iter().position(|c| c.id == m)).unwrap_or(master_index);
        let eff_rate = (playback_rate * f64::from(asset_rate) / rate.as_f64()).max(1e-6);
        let src_len = (*source_length_frames).min(asset_frames - (*source_offset_frames).min(asset_frames - 1)) as f64;
        let len_frames = (src_len / eff_rate).ceil().max(1.0) as i64;
        out.push(AudioClipNode {
            clip_id: clip.id,
            source,
            start_frame: tempo.tick_to_frame(clip.start_tick, rate),
            len_frames,
            source_offset: *source_offset_frames as f64,
            rate: eff_rate,
            gain: gain_db.to_linear() as f32,
            fade_in: *fade_in_frames as f64 / eff_rate,
            fade_out: *fade_out_frames as f64 / eff_rate,
            fade_in_offset: *fade_in_offset_frames as f64 / eff_rate,
            fade_out_offset: *fade_out_offset_frames as f64 / eff_rate,
            mixer_index,
        });
    }
    // start the streams (one worker for the plan) and hand the RT ends to their nodes
    let mut worker = None;
    if !stream_requests.is_empty() {
        match crate::stream::start_streams(&stream_requests) {
            Ok((rts, w)) => {
                let mut it = rts.into_iter();
                for node in out.iter_mut() {
                    if let ClipSource::Streamed(slot) = &mut node.source
                        && let Some(rt) = it.next()
                    {
                        *slot = rt;
                    }
                }
                worker = Some(w);
            }
            Err(e) => {
                log::warn!("audio clip streaming unavailable: {e}");
                out.retain(|n| matches!(n.source, ClipSource::Resident(_)));
            }
        }
    }
    out.sort_by_key(|c| c.start_frame);
    (out, worker)
}

/// What a plan compiled for `rate`, blocks of at most `max_frames` and `limits` prepares its
/// processors for. A processor made before the compile (a hosted plugin's audio half,
/// [`crate::externals::PreparedExternals`]) is made for this.
pub fn prepare_spec(rate: SampleRate, max_frames: usize, limits: &EngineLimits) -> PrepareSpec {
    PrepareSpec::new(rate.as_f64(), max_frames, BusLayout::Stereo).with_max_events(crate::engine::delivery_bound(limits))
}

pub fn compile(
    project: &Project,
    revision: u64,
    max_frames: usize,
    limits: &EngineLimits,
    live: &HashMap<InstanceId, u64>,
    assets: &dyn AssetResolver,
) -> Result<CompileOutput, CompileError> {
    compile_with(project, revision, max_frames, limits, live, assets, &mut crate::externals::NoExternals)
}

/// [`compile`] with a provider for hosted third-party plugins (the app's plugin host).
pub fn compile_with(
    project: &Project,
    revision: u64,
    max_frames: usize,
    limits: &EngineLimits,
    live: &HashMap<InstanceId, u64>,
    assets: &dyn AssetResolver,
    externals: &mut dyn crate::externals::ExternalPlugins,
) -> Result<CompileOutput, CompileError> {
    let mut missing_plugins: Vec<String> = Vec::new();
    rawdawg_project::validate(project).map_err(|e| CompileError::Invalid(e.to_string()))?;
    let sends: usize = project.mixer.channels.iter().map(|m| m.sends.len()).sum();
    if sends > limits.max_sends as usize {
        return Err(CompileError::Limit(format!("{sends} sends (at most {}); remove some to play the project", limits.max_sends)));
    }
    if project.channels.len() + project.mixer.channels.len() > limits.max_processing_nodes as usize {
        return Err(CompileError::Limit(format!("{} processing nodes (max {})", project.channels.len() + project.mixer.channels.len(), limits.max_processing_nodes)));
    }
    if project.mixer.channels.len() > limits.max_mixer_channels as usize {
        return Err(CompileError::Limit(format!("{} mixer channels (max {})", project.mixer.channels.len(), limits.max_mixer_channels)));
    }
    let rate = project.sample_rate_hz;
    let sr = rate.as_f64();
    let spec = prepare_spec(rate, max_frames, limits);

    let n_channels = project.channels.len();
    let mut fingerprints = HashMap::new();
    let mut slots: Vec<Slot> = (0..n_channels).map(Slot::Channel).collect();
    let mut slot_instances: Vec<InstanceId> = project.channels.iter().map(|c| c.instrument.id).collect();
    let mut mixer = Vec::with_capacity(project.mixer.channels.len());
    for (mi, m) in project.mixer.channels.iter().enumerate() {
        let (pl, pr) = pan_gains(m.pan, sr);
        let mut inserts = Vec::with_capacity(m.inserts.len());
        for (ii, inst) in m.inserts.iter().enumerate() {
            let owner = format!("{} / {}", m.name, inst.display_name);
            let external = if inst.format != rawdawg_project::PluginFormat::Native {
                externals.instantiate(inst, crate::externals::PluginRole::Insert, &spec).map_err(|e| CompileError::Prepare(owner.clone(), e))?
            } else {
                None
            };
            let mut processor = match external {
                Some(p) => p,
                None => {
                    if inst.format != rawdawg_project::PluginFormat::Native {
                        missing_plugins.push(missing_label(inst, &owner));
                    }
                    make_effect(inst, &owner, assets)?
                }
            };
            processor.prepare(&spec).map_err(|e| CompileError::Prepare(owner.clone(), e.to_string()))?;
            attach_effect_assets(processor.as_mut(), assets);
            let fingerprint = fingerprint_state(inst.type_id.as_str(), &inst.state);
            let carry_over = live.get(&inst.id) == Some(&fingerprint) || processor.carries_live_state();
            fingerprints.insert(inst.id, fingerprint);
            let latency = processor.latency_frames();
            let has_mix = rawdawg_effects::info(inst.type_id.as_str()).is_some_and(|i| i.has_mix);
            let slot = slots.len();
            slots.push(Slot::Insert { mixer: mi, insert: ii });
            slot_instances.push(inst.id);
            inserts.push(InsertNode {
                instance_id: inst.id,
                processor,
                fingerprint,
                carry_over,
                built_at: 0,
                bypass: inst.bypass,
                switch: BypassSwitch::new(!inst.bypass, sr as f32),
                has_mix,
                mix: Smoother::new(if has_mix { inst.mix } else { 1.0 }, 0.01, sr as f32),
                latency,
                dry: [DelayLine::new(latency as usize), DelayLine::new(latency as usize)],
                slot,
                input_latency: 0,
                late: LateParams::new(0, []),
                sidechain_frames: 0,
                sidechain_comp: [DelayLine::new(0), DelayLine::new(0)],
            });
        }
        let mut keys: Vec<SendKey> = Vec::with_capacity(m.sends.len());
        let sends: Vec<SendNode> = m
            .sends
            .iter()
            .filter_map(|snd| {
                let target_index = project.mixer.channels.iter().position(|c| c.id == snd.target_id)?;
                let (sidechain, pre_fader) = (snd.sidechain, snd.tap == rawdawg_project::SendTap::PreFader);
                let ordinal = keys.iter().filter(|k| (k.target, k.sidechain, k.pre_fader) == (snd.target_id, sidechain, pre_fader)).count() as u32;
                let key = SendKey { target: snd.target_id, sidechain, pre_fader, ordinal };
                keys.push(key);
                Some(SendNode {
                    target_index,
                    key,
                    gain: Smoother::new(snd.level_db.to_linear() as f32, 0.01, sr as f32),
                    gate: gate(true, sr),
                    pre_fader: snd.tap == rawdawg_project::SendTap::PreFader,
                    sidechain: snd.sidechain,
                    comp_frames: 0,
                    comp: [DelayLine::new(0), DelayLine::new(0)],
                })
            })
            .collect();
        let mut send_order: Vec<usize> = (0..sends.len()).collect();
        send_order.sort_by_key(|&k| sends[k].key);
        mixer.push(MixerNode {
            id: m.id,
            name: m.name.clone(),
            gain: Smoother::new(m.gain_db.to_linear() as f32, 0.01, sr as f32),
            pan_l: pl,
            pan_r: pr,
            mute: m.mute,
            gate: gate(true, sr),
            output_gate: gate(true, sr),
            clip_gate: gate(true, sr),
            output_index: m.output_id.and_then(|o| project.mixer.channels.iter().position(|c| c.id == o)),
            buffer: AudioBuffer::new(2, max_frames),
            peak_l: 0.0,
            peak_r: 0.0,
            inserts,
            sends,
            send_order,
            sidechain: AudioBuffer::new(2, max_frames),
            sidechain_fed: false,
            comp_frames: 0,
            comp: [DelayLine::new(0), DelayLine::new(0)],
            latency_in: 0,
            latency_out: 0,
            clips: None,
        });
    }
    for mi in 0..mixer.len() {
        let targets: Vec<usize> = mixer[mi].sends.iter().filter(|s| s.sidechain).map(|s| s.target_index).collect();
        for t in targets {
            mixer[t].sidechain_fed = true;
        }
    }
    let master_index = project.mixer.channels.iter().position(|c| c.id == project.mixer.master_id).ok_or_else(|| CompileError::Invalid("missing master".into()))?;
    // topological order: depth-first post-order following output and send edges (validated acyclic)
    let mut order = Vec::with_capacity(mixer.len());
    let mut visited = vec![false; mixer.len()];
    fn feeds(m: &MixerNode, i: usize) -> bool {
        m.output_index == Some(i) || m.sends.iter().any(|s| s.target_index == i)
    }
    fn visit(i: usize, mixer: &[MixerNode], visited: &mut [bool], order: &mut Vec<usize>) {
        if visited[i] {
            return;
        }
        visited[i] = true;
        for (j, m) in mixer.iter().enumerate() {
            if j != i && feeds(m, i) {
                visit(j, mixer, visited, order);
            }
        }
        order.push(i);
    }
    for i in 0..mixer.len() {
        visit(i, &mixer, &mut visited, &mut order);
    }

    let mut channels = Vec::with_capacity(project.channels.len());
    let mut table_senders = Vec::new();
    for c in &project.channels {
        let external = if c.instrument.format != rawdawg_project::PluginFormat::Native {
            externals.instantiate(&c.instrument, crate::externals::PluginRole::Instrument, &spec).map_err(|e| CompileError::Prepare(c.name.clone(), e))?
        } else {
            None
        };
        let (mut processor, sender) = match external {
            Some(p) => (p, None),
            None => {
                if c.instrument.format != rawdawg_project::PluginFormat::Native {
                    missing_plugins.push(missing_label(&c.instrument, &c.name));
                }
                make_instrument(&c.instrument, &c.name, assets)?
            }
        };
        processor.prepare(&spec).map_err(|e| CompileError::Prepare(c.name.clone(), e.to_string()))?;
        let fingerprint = fingerprint_state(c.instrument.type_id.as_str(), &c.instrument.state);
        let carry_over = live.get(&c.instrument.id) == Some(&fingerprint) || processor.carries_live_state();
        fingerprints.insert(c.instrument.id, fingerprint);
        if !carry_over && let Some(s) = sender {
            table_senders.push((c.instrument.id, s));
        }
        let (pl, pr) = pan_gains(c.pan, sr);
        let mixer_index = project.mixer.channels.iter().position(|m| m.id == c.mixer_id).ok_or_else(|| CompileError::Invalid("channel routed to missing mixer channel".into()))?;
        channels.push(ChannelNode {
            id: c.id,
            instance_id: c.instrument.id,
            name: c.name.clone(),
            processor,
            fingerprint,
            carry_over,
            built_at: 0,
            releases_from: 0,
            gain: Smoother::new(c.gain_db.to_linear() as f32, 0.01, sr as f32),
            pan_l: pl,
            pan_r: pr,
            mute: c.mute,
            solo: c.solo,
            gate: gate(true, sr),
            mixer_index,
            peak: 0.0,
            latency: 0,
            comp_frames: 0,
            comp: [DelayLine::new(0), DelayLine::new(0)],
            notes: NoteStage::new(),
            moved_to: u16::MAX,
        });
    }
    for ch in channels.iter_mut() {
        ch.latency = ch.processor.latency_frames();
    }
    // Latency compensation: longest path. Every source feeding a node is delayed up to the
    // slowest source at that summing point; intentional delays inside inserts are not compensated away.
    let max_comp = (f64::from(limits.max_compensated_latency_seconds) * sr) as u32;
    for &mi in &order {
        let mut lat_in = 0u32;
        for ch in channels.iter().filter(|c| c.mixer_index == mi) {
            lat_in = lat_in.max(ch.latency);
        }
        for (j, m) in mixer.iter().enumerate() {
            if j != mi && feeds(m, mi) {
                lat_in = lat_in.max(m.latency_out);
            }
        }
        let inserts_latency: u32 = mixer[mi].inserts.iter().map(|i| i.latency).sum();
        mixer[mi].latency_in = lat_in;
        mixer[mi].latency_out = lat_in.saturating_add(inserts_latency);
        if mixer[mi].latency_out > max_comp {
            return Err(CompileError::Limit(format!("compensated latency {} frames on {} exceeds {} frames", mixer[mi].latency_out, mixer[mi].name, max_comp)));
        }
    }
    for ch in channels.iter_mut() {
        let need = mixer[ch.mixer_index].latency_in.saturating_sub(ch.latency) as usize;
        ch.comp_frames = need;
        if need > 0 {
            ch.comp = [DelayLine::new(need), DelayLine::new(need)];
        }
    }
    for mi in 0..mixer.len() {
        let lat_out = mixer[mi].latency_out;
        if let Some(oi) = mixer[mi].output_index {
            let need = mixer[oi].latency_in.saturating_sub(lat_out) as usize;
            mixer[mi].comp_frames = need;
            if need > 0 {
                mixer[mi].comp = [DelayLine::new(need), DelayLine::new(need)];
            }
        }
        let targets: Vec<usize> = mixer[mi].sends.iter().map(|s| s.target_index).collect();
        for (si, t) in targets.into_iter().enumerate() {
            let need = mixer[t].latency_in.saturating_sub(lat_out) as usize;
            let snd = &mut mixer[mi].sends[si];
            snd.comp_frames = need;
            if need > 0 {
                snd.comp = [DelayLine::new(need), DelayLine::new(need)];
            }
        }
    }
    let output_latency = mixer[master_index].latency_out;
    let any_solo = project.channels.iter().any(|c| c.solo) || project.mixer.channels.iter().any(|m| m.solo);
    // A mixer channel is audible under solo if it is soloed, feeds a soloed channel's path,
    // or is downstream of a soloed source. Compute the set of mixer nodes on soloed paths.
    let mut solo_mixer = vec![false; mixer.len()];
    if any_solo {
        let mark = |start: usize, solo_mixer: &mut Vec<bool>| {
            let mut i = Some(start);
            while let Some(idx) = i {
                solo_mixer[idx] = true;
                i = mixer[idx].output_index;
            }
        };
        for c in project.channels.iter().filter(|c| c.solo) {
            if let Some(mi) = project.mixer.channels.iter().position(|m| m.id == c.mixer_id) {
                mark(mi, &mut solo_mixer);
            }
        }
        for (i, m) in project.mixer.channels.iter().enumerate() {
            if m.solo {
                mark(i, &mut solo_mixer);
            }
        }
    }
    // Solo keeps sidechain dependencies: a node sidechain-sending into a soloed node feeds it,
    // and so does anything whose main output or send lands in a feeding node (bounded fixpoint).
    let mut solo_feed = vec![false; mixer.len()];
    if any_solo {
        let index_of = |id: rawdawg_types::MixerChannelId| project.mixer.channels.iter().position(|c| c.id == id);
        for _ in 0..mixer.len() + 1 {
            let mut changed = false;
            for (i, m) in project.mixer.channels.iter().enumerate() {
                if solo_mixer[i] || solo_feed[i] {
                    continue;
                }
                let via_sends = m.sends.iter().any(|snd| index_of(snd.target_id).is_some_and(|t| if snd.sidechain { solo_mixer[t] || solo_feed[t] } else { solo_feed[t] }));
                let via_output = mixer[i].output_index.is_some_and(|o| solo_feed[o]);
                if via_sends || via_output {
                    solo_feed[i] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }
    let plays_all: Vec<bool> = project.mixer.channels.iter().zip(&solo_feed).map(|(m, feed)| !any_solo || m.solo || *feed).collect();
    // what mute and solo let through
    for ch in channels.iter_mut() {
        ch.gate = gate(!ch.mute && (ch.solo || plays_all[ch.mixer_index]), sr);
    }
    for (mi, node) in mixer.iter_mut().enumerate() {
        let audible = !any_solo || solo_mixer[mi];
        // a sidechain dependency of a soloed node keeps running; only its deliveries are gated:
        // its sidechain sends reach soloed and feeding nodes, all else feeding nodes only, never
        // the mix
        let feed = !audible && solo_feed[mi];
        node.gate = gate(!node.mute && (audible || feed), sr);
        node.output_gate = gate(audible || (feed && node.output_index.is_some_and(|o| solo_feed[o])), sr);
        node.clip_gate = gate(plays_all[mi], sr);
        for snd in node.sends.iter_mut() {
            let t = snd.target_index;
            snd.gate = gate(audible || (feed && (solo_feed[t] || (snd.sidechain && solo_mixer[t]))), sr);
        }
    }
    let tempo = project.tempo_map().map_err(|e| CompileError::Invalid(e.to_string()))?;
    let meter = project.meter_map().map_err(|e| CompileError::Invalid(e.to_string()))?;
    let pattern_schedule =
        project.selected_pattern.or_else(|| project.patterns.first().map(|p| p.id)).map(|pid| Schedule::for_pattern(project, pid, &tempo, rate)).unwrap_or_default();
    let song_schedule = Schedule::for_song_lasting(project, &tempo, rate, &|c| played_length(project, &tempo, rate, assets, c)).map_err(CompileError::Invalid)?;
    let loop_frames = (song_schedule.loop_start_frame, song_schedule.loop_end_frame);
    let (audio_clips, stream_worker) = audio_clip_nodes(project, &tempo, rate, master_index, assets, loop_frames);
    let _ = Db::UNITY;
    // (whether or not a clip plays there: when an edit takes the last one away, what of it is on
    // its way still has to come out)
    for node in mixer.iter_mut() {
        let need = node.latency_in as usize;
        if need > 0 {
            node.clips = Some(ClipBus { buffer: AudioBuffer::new(2, max_frames), comp_frames: need, comp: [DelayLine::new(need), DelayLine::new(need)] });
        }
    }
    // what each late insert's automation and sidechain wait for
    for node in mixer.iter_mut() {
        let last = node.inserts.len().saturating_sub(1);
        let mut late = node.latency_in;
        for (ii, ins) in node.inserts.iter_mut().enumerate() {
            ins.input_latency = late;
            if late > 0 {
                let capacity = |s: &Schedule| {
                    let frames: Vec<i64> = s.params.iter().filter(|p| usize::from(p.slot) == ins.slot).map(|p| p.frame).collect();
                    late_capacity(&frames, s.param_index.of_slot(ins.slot).count(), late, max_frames, (s.loop_start_frame, s.loop_end_frame))
                };
                let automated: std::collections::BTreeSet<u32> = [&pattern_schedule, &song_schedule].iter().flat_map(|s| s.param_index.of_slot(ins.slot)).map(|id| id.0).collect();
                ins.late = LateParams::new(capacity(&pattern_schedule).max(capacity(&song_schedule)), automated.into_iter().map(rawdawg_types::ParamId));
            }
            if node.sidechain_fed && ii < last && ins.latency > 0 {
                let need = ins.latency as usize;
                ins.sidechain_frames = need;
                ins.sidechain_comp = [DelayLine::new(need), DelayLine::new(need)];
            }
            late += ins.latency;
        }
    }
    let plan = Plan {
        revision,
        commands_before: 0,
        sample_rate: rate,
        max_frames,
        channels,
        mixer,
        mixer_order: order,
        master_index,
        master_limiter: PeakLimiter::new(sr as f32, 0.001, 0.05, rawdawg_dsp::math::db_to_lin(-0.3)),
        master_protection: project.mixer.master_protection,
        scratch: AudioBuffer::new(2, max_frames),
        param_pending: vec![0; pattern_schedule.param_index.len().max(song_schedule.param_index.len()).div_ceil(64)],
        pattern_schedule,
        song_schedule,
        pattern_tempo: TempoMap::constant(tempo.tempo_at(rawdawg_types::units::Tick::ZERO)),
        tempo,
        meter,
        any_solo,
        solo_mixer,
        solo_feed,
        plays_all,
        audio_clips,
        slots,
        slot_instances: slot_instances.clone(),
        fx_in: AudioBuffer::new(2, max_frames),
        output_latency,
        click_comp: DelayLine::new(output_latency as usize),
    };
    let slot_map: HashMap<InstanceId, usize> = slot_instances.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    Ok(CompileOutput { stream_worker, missing_plugins, plan, table_senders, fingerprints, slots: slot_map, output_latency })
}

impl Plan {
    /// The tempo map ticks and frames are converted with in `mode`: the one its schedule was
    /// built with, so a seek, the playhead, a count-in and the metronome agree with what plays
    /// and with how a take of that mode is read.
    pub fn tempo_for(&self, mode: crate::commands::TransportMode) -> &TempoMap {
        match mode {
            crate::commands::TransportMode::Pattern => &self.pattern_tempo,
            crate::commands::TransportMode::Song => &self.tempo,
        }
    }

    /// An empty plan (no channels) used before the first compile and in no-project states.
    pub fn empty(rate: SampleRate, max_frames: usize) -> Self {
        let sr = rate.as_f64();
        let (pan_l, pan_r) = pan_gains(rawdawg_types::units::Pan::CENTER, sr);
        Self {
            revision: 0,
            commands_before: 0,
            sample_rate: rate,
            max_frames,
            channels: vec![],
            mixer: vec![MixerNode {
                id: MixerChannelId::nil(),
                name: "Master".into(),
                gain: Smoother::new(1.0, 0.01, sr as f32),
                pan_l,
                pan_r,
                mute: false,
                gate: gate(true, sr),
                output_gate: gate(true, sr),
                clip_gate: gate(true, sr),
                output_index: None,
                buffer: AudioBuffer::new(2, max_frames),
                peak_l: 0.0,
                peak_r: 0.0,
                inserts: vec![],
                sends: vec![],
                send_order: vec![],
                sidechain: AudioBuffer::new(2, max_frames),
                sidechain_fed: false,
                comp_frames: 0,
                comp: [DelayLine::new(0), DelayLine::new(0)],
                latency_in: 0,
                latency_out: 0,
                clips: None,
            }],
            mixer_order: vec![0],
            master_index: 0,
            master_limiter: PeakLimiter::new(sr as f32, 0.001, 0.05, rawdawg_dsp::math::db_to_lin(-0.3)),
            master_protection: true,
            scratch: AudioBuffer::new(2, max_frames),
            pattern_schedule: Schedule::default(),
            song_schedule: Schedule::default(),
            param_pending: Vec::new(),
            tempo: TempoMap::default(),
            pattern_tempo: TempoMap::default(),
            meter: MeterMap::default(),
            any_solo: false,
            solo_mixer: vec![false],
            solo_feed: vec![false],
            plays_all: vec![true],
            audio_clips: Vec::new(),
            slots: vec![],
            slot_instances: vec![],
            fx_in: AudioBuffer::new(2, max_frames),
            output_latency: 0,
            click_comp: DelayLine::new(0),
        }
    }

    /// Mark every processor as built at `commands_before` in the app's command stream (non-RT,
    /// before publishing; carried-over processors take their own boundary back on migration).
    pub fn stamp_commands_before(&mut self, commands_before: u64) {
        self.commands_before = commands_before;
        for c in &mut self.channels {
            c.built_at = commands_before;
            c.releases_from = commands_before;
        }
        for i in self.mixer.iter_mut().flat_map(|m| m.inserts.iter_mut()) {
            i.built_at = commands_before;
        }
    }

    /// Command-stream boundary of a slot's processor (0: none, nothing is superseded).
    pub fn built_at(&self, slot: usize) -> u64 {
        match self.slots.get(slot) {
            Some(Slot::Channel(ci)) => self.channels.get(*ci).map_or(0, |c| c.built_at),
            Some(Slot::Insert { mixer, insert }) => self.mixer.get(*mixer).and_then(|m| m.inserts.get(*insert)).map_or(0, |i| i.built_at),
            None => 0,
        }
    }

    /// Command-stream boundary of the releases a slot's processor takes ([`ChannelNode::releases_from`];
    /// an insert's is its `built_at`).
    pub fn releases_from(&self, slot: usize) -> u64 {
        match self.slots.get(slot) {
            Some(Slot::Channel(ci)) => self.channels.get(*ci).map_or(0, |c| c.releases_from),
            _ => self.built_at(slot),
        }
    }

    pub fn channel_index(&self, id: ChannelId) -> Option<usize> {
        self.channels.iter().position(|c| c.id == id)
    }

    /// RT-safe, bounded linear scan: processor slot of an instance.
    pub fn slot_of(&self, id: InstanceId) -> Option<usize> {
        self.slot_instances.iter().position(|x| *x == id)
    }

    /// The processor of instance `id`, and whether it is carried over from the plan playing
    /// (`false`: built from the project for this plan).
    pub fn processor_of(&self, id: InstanceId) -> Option<(&dyn Processor, bool)> {
        match self.slots.get(self.slot_of(id)?)? {
            Slot::Channel(ci) => self.channels.get(*ci).map(|c| (c.processor.as_ref(), c.carry_over)),
            Slot::Insert { mixer, insert } => self.mixer.get(*mixer)?.inserts.get(*insert).map(|i| (i.processor.as_ref(), i.carry_over)),
        }
    }

    /// RT-safe, bounded: move live state from `old` into this plan, so a recompile changes
    /// only what was edited.
    ///
    /// - A processor whose state did not change (`carry_over`) continues running: native
    ///   processors are swapped in whole (voices, delay lines, reverb tails, envelopes and
    ///   smoothers continue sample for sample); hosted plugins move their running audio half
    ///   through `migrate_from`.
    /// - Latency compensation and dry lines of channels, mixer nodes, inserts and sends that
    ///   still exist carry their contents when their lengths match, and so do those of a node's
    ///   audio clips, an insert's sidechain, the automation on its way to it, and the clicks.
    /// - Their gain and mix smoothers continue from the level that is playing toward the value
    ///   this plan was compiled with: an edited volume glides to the new value, an unchanged
    ///   one stays where it is.
    /// - An insert's bypass fades from where it is heard. One that is on again after resting
    ///   starts from silence, with the parameter values of the running one; what Freeze holds stays.
    /// - The master limiter keeps its envelope and lookahead.
    /// - Pan and the gates of mute and solo glide on as the gains do.
    /// - A channel's note stage goes on with the instrument that got its attacks: only when the
    ///   instrument carries over on the same channel. In `old`, [`ChannelNode::moved_to`] then
    ///   names the channel's index here (`u16::MAX` for every other), so the engine keeps the
    ///   scheduled releases of that instrument only (review 6365105478).
    ///
    /// Only pointer swaps, smoother hand-overs and the parameters of inserts that are on again;
    /// `old` ends up holding the fresh state and is retired off the audio thread.
    pub fn migrate_from(&mut self, old: &mut Plan) {
        for prev in old.channels.iter_mut() {
            prev.moved_to = u16::MAX;
        }
        if old.sample_rate != self.sample_rate || old.max_frames != self.max_frames {
            return;
        }
        for (ni, node) in self.channels.iter_mut().enumerate() {
            let Some(prev) = old.channels.iter_mut().find(|o| o.instance_id == node.instance_id) else { continue };
            if node.carry_over {
                carry_processor(&mut node.processor, &mut prev.processor);
                node.built_at = prev.built_at;
                node.releases_from = prev.releases_from;
                // the ledger is the instrument's that got the attacks: it goes on with it. A
                // rebuilt or replaced instrument starts with an empty one, so no release of a
                // note it never got reaches it (a plugin that takes only MIDI would end its own
                // note on that key and channel)
                if prev.id == node.id {
                    node.notes.migrate_from(&mut prev.notes);
                    prev.moved_to = ni as u16;
                }
            } else if node.processor.keep_playing_from(prev.processor.as_mut()) && prev.id == node.id {
                // a rebuilt synth that took its predecessor's held keys (its arpeggiator's) goes
                // on with the attacks: their releases must reach it, or the arpeggio never ends,
                // those sent before the rebuild included (its parameters keep the new boundary)
                node.notes.migrate_from(&mut prev.notes);
                node.releases_from = prev.releases_from;
                prev.moved_to = ni as u16;
            }
            node.gain.continue_from(&prev.gain);
            node.pan_l.continue_from(&prev.pan_l);
            node.pan_r.continue_from(&prev.pan_r);
            node.gate.continue_from(&prev.gate);
            if node.comp_frames == prev.comp_frames {
                std::mem::swap(&mut node.comp, &mut prev.comp);
            }
        }
        for mi in 0..self.mixer.len() {
            let id = self.mixer[mi].id;
            let Some(pi) = old.mixer.iter().position(|o| o.id == id) else { continue };
            let (node, prev) = (&mut self.mixer[mi], &mut old.mixer[pi]);
            node.gain.continue_from(&prev.gain);
            node.pan_l.continue_from(&prev.pan_l);
            node.pan_r.continue_from(&prev.pan_r);
            node.gate.continue_from(&prev.gate);
            if node.comp_frames == prev.comp_frames {
                std::mem::swap(&mut node.comp, &mut prev.comp);
            }
            node.output_gate.continue_from(&prev.output_gate);
            node.clip_gate.continue_from(&prev.clip_gate);
            if let (Some(c), Some(p)) = (&mut node.clips, &mut prev.clips)
                && c.comp_frames == p.comp_frames
            {
                std::mem::swap(&mut c.comp, &mut p.comp);
            }
            for ins in node.inserts.iter_mut() {
                let Some(p) = prev.inserts.iter_mut().find(|o| o.instance_id == ins.instance_id) else { continue };
                ins.switch = p.switch;
                let starts = ins.switch.turn(!ins.bypass, ins.latency);
                if ins.carry_over {
                    if starts {
                        start_processor(&mut ins.processor, &mut p.processor);
                    } else {
                        carry_processor(&mut ins.processor, &mut p.processor);
                    }
                    ins.built_at = p.built_at;
                }
                ins.mix.continue_from(&p.mix);
                if ins.latency == p.latency {
                    std::mem::swap(&mut ins.dry, &mut p.dry);
                }
                if ins.sidechain_frames == p.sidechain_frames {
                    std::mem::swap(&mut ins.sidechain_comp, &mut p.sidechain_comp);
                }
                if ins.input_latency == p.input_latency {
                    ins.late.take_over(&mut p.late);
                }
            }
            // the same edges in both plans: one merge over the key orders prepared at compile time
            let (mut a, mut b) = (0, 0);
            while a < node.send_order.len() && b < prev.send_order.len() {
                let (k, j) = (node.send_order[a], prev.send_order[b]);
                match node.sends[k].key.cmp(&prev.sends[j].key) {
                    std::cmp::Ordering::Less => a += 1,
                    std::cmp::Ordering::Greater => b += 1,
                    std::cmp::Ordering::Equal => {
                        let (send, p) = (&mut node.sends[k], &mut prev.sends[j]);
                        send.gain.continue_from(&p.gain);
                        send.gate.continue_from(&p.gate);
                        if send.comp_frames == p.comp_frames {
                            std::mem::swap(&mut send.comp, &mut p.comp);
                        }
                        a += 1;
                        b += 1;
                    }
                }
            }
        }
        std::mem::swap(&mut self.master_limiter, &mut old.master_limiter);
        if self.output_latency == old.output_latency {
            std::mem::swap(&mut self.click_comp, &mut old.click_comp);
        }
    }
}
