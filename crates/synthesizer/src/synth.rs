//! The `native.synth` processor.

use crate::arp::{Arp, Out};
use crate::graph::{self, CompiledGraph, GraphState, Workspace};
use crate::modulation::LfoState;
use crate::params::{self, DESCRIPTORS, ParamBlock};
use crate::patch::{FmAlgorithm, Generator, GrainWindow, Layer, LfoShape, MAX_LAYERS, MAX_LFOS, MAX_MOD_ROUTES, ModRoute, ModSource, ModTarget, Patch, VoiceMode};
use crate::registry::{ARP_SLOT, HeldNotes, NoteKey, Origin, SustainTable, source_slot};
use crate::tables::TableInbox;
use crate::voice::{CONTROL_INTERVAL, LayerEngine, NoteExpr, Voice, lfo_defs};
use rawdawg_dsp::math::sanitize;
use rawdawg_dsp::oscillator::{BasicTables, BasicWave};
use rawdawg_dsp::processor::{PrepareError, PrepareSpec, ProcessContext, Processor, Tail, find_descriptor};
use rawdawg_dsp::rng::DeterministicRng;
use rawdawg_dsp::smooth::Smoother;
use rawdawg_dsp::wavetable::MipTable;
use rawdawg_types::ParamId;
use rawdawg_types::events::{EventKind, EventSource, PITCH_NOTE_ID, TimedEvent};

/// Extra voice slots reserved so stolen voices can fade out instead of clicking.
pub const SPARE_VOICES: usize = 8;
const CC_MOD_WHEEL: u8 = 1;
const CC_SUSTAIN: u8 = 64;
/// MPE "timbre" / brightness.
const CC_TIMBRE: u8 = 74;
const CC_ALL_SOUND_OFF: u8 = 120;
const CC_RESET_ALL_CONTROLLERS: u8 = 121;
const CC_ALL_NOTES_OFF: u8 = 123;

/// Does a per-note event for `note_id` (from `source` on `channel`) address the note `key`?
/// A real id names one note of that source; a plain pitch id ([`PITCH_NOTE_ID`]) names the notes
/// at that pitch on that channel; a pitch id with an attack serial
/// (`rawdawg_types::events::pitch_attack_id`) names that one attack (review 6403223557).
fn addresses(key: NoteKey, source: u8, channel: u8, note_id: u32) -> bool {
    use rawdawg_types::events::PITCH_ATTACK_SERIAL;
    key.source == source
        && if note_id & PITCH_NOTE_ID == 0 || note_id & PITCH_ATTACK_SERIAL != 0 {
            key.note_id == note_id && (note_id & PITCH_NOTE_ID == 0 || key.channel == channel)
        } else {
            key.channel == channel && u32::from(key.pitch) == note_id & 0x7F
        }
}

/// What a mono patch keeps of a held key while another holds the voice: its expression, and the
/// press the arpeggiator played it for ([`Voice::origin`]).
#[derive(Clone, Copy, Default, Debug)]
struct Kept {
    expr: NoteExpr,
    origin: Option<Origin>,
    /// The exact sender of a key played directly ([`Voice::sender`]).
    sender: Option<EventSource>,
}

/// Health counters readable off-thread after `process` (copied, not shared).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SynthStats {
    pub active_voices: u32,
    pub stolen_voices: u64,
    pub nonfinite_samples: u64,
    pub rejected_events: u64,
    /// Key presses the arpeggiator had no room for (128 presses, 32 distinct pitches).
    pub arp_refused_presses: u64,
}

pub struct Synth {
    patch: Patch,
    /// Between the events and the voices (SYN-11). Taken out while it plays a block.
    arp: Option<Box<Arp>>,
    /// The voice count asked for (by the patch set, or a write within the voice pool). The patch
    /// plays this many, or fewer when its layers' unison leaves the oscillator budget fewer
    /// ([`Patch::voice_limit`]): the patch stays valid whatever writes come, and in any order,
    /// so two synths given the same last write of each parameter end on the same patch.
    asked_voices: u32,
    /// A write changed the voice count or the oscillators per note: the voices playing and
    /// fading are checked against it before the next sample renders (or a note takes a voice),
    /// so writes at the same sample count as one change ([`Self::keep_voices_within_the_count`]).
    voices_to_check: bool,
    layers: [LayerEngine; MAX_LAYERS],
    inbox: Option<TableInbox>,
    /// Boxed on purpose: unboxing would free the `Box` allocation on the audio thread.
    #[allow(clippy::vec_box)]
    pending_retire: Vec<Box<MipTable>>,
    tables: Option<BasicTables>,
    voices: Vec<Voice>,
    sustain: SustainTable,
    /// Mono modes' held keys, each with its expression while another holds the voice.
    held: HeldNotes<Kept>,
    bend: [f32; 16],
    mod_wheel: [f32; 16],
    aftertouch: [f32; 16],
    /// CC 74 per channel (MPE "timbre"), 0..1.
    timbre: [f32; 16],
    master: Smoother,
    age: u64,
    sample_rate: f64,
    prepared: bool,
    stats: SynthStats,
    /// Mono-mode note id of the voice currently sounding (slot 0).
    mono_active: Option<NoteKey>,
    /// The exact sender of the host event being handled ([`Self::handle_event`]); `None` for the
    /// arpeggiator's own notes.
    sender: Option<EventSource>,
    global_lfo: [LfoState; MAX_LFOS],
    global_lfo_values: [f32; MAX_LFOS],
    lfo_rng: DeterministicRng,
    tempo_bpm: f64,
    /// Compiled modular graphs (None = pass-through) and their scratch workspaces.
    voice_graph: Option<CompiledGraph>,
    global_graph: Option<CompiledGraph>,
    voice_ws: Workspace,
    global_ws: Workspace,
    global_state: Option<GraphState>,
    /// Test only: runs before each table update is considered, standing in for the collector
    /// freeing retire-queue room at that exact moment.
    #[cfg(test)]
    before_admission: Option<Box<dyn FnMut() + Send>>,
}

impl Default for Synth {
    fn default() -> Self {
        Self::new(Patch::default())
    }
}

/// The most tables a synth holds for retirement at once, parked (`pending_retire`) or still owed
/// by fades (`LayerEngine::owed_tables`): room for every frame of every layer fading from an old
/// table with a table waiting to fade to. `poll_tables` keeps the two within it.
const RETIRE_ROOM: usize = crate::patch::MAX_LAYERS * crate::patch::MAX_FRAMES * 2;

impl Synth {
    pub fn new(patch: Patch) -> Self {
        let layers = std::array::from_fn(|_| LayerEngine::disabled());
        Self {
            arp: Some(Box::new(Arp::new(patch.arp))),
            asked_voices: patch.max_voices,
            voices_to_check: false,
            patch,
            layers,
            inbox: None,
            // every frame of every layer fading with a table waiting: what the synth may owe
            pending_retire: Vec::with_capacity(RETIRE_ROOM),
            tables: None,
            voices: Vec::new(),
            sustain: SustainTable::new(),
            held: HeldNotes::new(),
            bend: [0.0; 16],
            mod_wheel: [0.0; 16],
            aftertouch: [0.0; 16],
            timbre: [0.5; 16],
            master: Smoother::new(0.0, 0.0, 48_000.0),
            age: 0,
            sample_rate: 48_000.0,
            prepared: false,
            stats: SynthStats::default(),
            mono_active: None,
            sender: None,
            global_lfo: [LfoState::default(); MAX_LFOS],
            global_lfo_values: [0.0; MAX_LFOS],
            lfo_rng: DeterministicRng::new(0x1F0, 0),
            tempo_bpm: 120.0,
            voice_graph: None,
            global_graph: None,
            voice_ws: Workspace::default(),
            global_ws: Workspace::default(),
            global_state: None,
            #[cfg(test)]
            before_admission: None,
        }
    }

    /// Whether the arpeggiator is on, or a note it started still sounds: the synth must go on
    /// being processed although no voice sounds.
    pub fn arp_active(&self) -> bool {
        self.patch.arp.on || self.arp.as_ref().is_some_and(|a| a.is_active())
    }

    /// Compiled voice/global graphs (for tests and UI diagnostics).
    pub fn compiled_graphs(&self) -> (Option<&CompiledGraph>, Option<&CompiledGraph>) {
        (self.voice_graph.as_ref(), self.global_graph.as_ref())
    }

    /// Expression diagnostics summed over all voices and the global graph.
    pub fn expr_diagnostics(&self) -> crate::expr::ExprDiagnostics {
        let mut d = self.global_state.as_ref().map(|g| g.expr_diagnostics()).unwrap_or_default();
        for v in &self.voices {
            let x = v.expr_diagnostics();
            d.division_by_zero += x.division_by_zero;
            d.domain_errors += x.domain_errors;
            d.nonfinite += x.nonfinite;
        }
        d
    }

    pub fn patch(&self) -> &Patch {
        &self.patch
    }

    /// Attach the RT side of a live wavetable channel (non-RT, before/after prepare).
    pub fn set_table_inbox(&mut self, inbox: TableInbox) {
        self.inbox = Some(inbox);
    }

    /// Per-layer crossfade progress (1.0 = settled), for tests/UI.
    pub fn layer_xfade(&self, layer: usize) -> f32 {
        self.layers.get(layer).map(|l| l.xfade).unwrap_or(1.0)
    }

    pub fn stats(&self) -> SynthStats {
        let mut s = self.stats;
        s.arp_refused_presses = self.arp.as_ref().map_or(0, |a| a.refused());
        s.active_voices = self.voices.iter().filter(|v| v.is_active()).count() as u32;
        s
    }

    /// Non-RT: replace the whole patch (rebuilds tables when prepared).
    pub fn set_patch(&mut self, patch: Patch) -> Result<(), String> {
        patch.validate()?;
        self.asked_voices = patch.max_voices;
        self.patch = patch;
        if self.prepared {
            self.rebuild_engines();
        }
        Ok(())
    }

    /// Non-RT: rebuild layer engines/tables and voice pool for the current patch.
    fn rebuild_engines(&mut self) {
        for (i, le) in self.layers.iter_mut().enumerate() {
            *le = match self.patch.layers.get(i) {
                Some(layer) => LayerEngine::build(layer),
                None => LayerEngine::disabled(),
            };
        }
        if self.tables.is_none() {
            self.tables = Some(BasicTables::build());
        }
        // Graphs were validated with the patch; an empty subgraph is a pass-through.
        self.voice_graph = if self.patch.graph.voice.is_empty() { None } else { graph::compile(&self.patch.graph.voice, graph::Scope::Voice).ok() };
        self.global_graph = if self.patch.graph.global.is_empty() { None } else { graph::compile(&self.patch.graph.global, graph::Scope::Global).ok() };
        self.voice_ws = self.voice_graph.as_ref().map(Workspace::new).unwrap_or_default();
        self.global_ws = self.global_graph.as_ref().map(Workspace::new).unwrap_or_default();
        self.global_state = self.global_graph.as_ref().map(|g| GraphState::new(g, self.sample_rate as f32, 0x6107));
        let wanted = self.patch.max_voices as usize + SPARE_VOICES;
        if self.voices.len() != wanted {
            self.voices = (0..wanted).map(|i| Voice::new(self.sample_rate, &self.patch, i, self.voice_graph.as_ref())).collect();
        } else {
            for v in &mut self.voices {
                v.kill();
                v.set_sample_rate(self.sample_rate);
                v.set_envelopes(self.patch.amp_env, self.patch.filter_env);
                v.set_graph(self.voice_graph.as_ref());
            }
        }
        // the voices are gone; the keys the player holds are not (a preset loaded into a plugin)
        if let Some(a) = &mut self.arp {
            a.voices_gone();
        }
        self.master.snap(rawdawg_dsp::math::db_to_lin(self.patch.master_db));
        self.master.set_time(0.01, self.sample_rate as f32);
        self.mono_active = None;
        self.held.clear();
        for l in &mut self.global_lfo {
            l.reset();
        }
    }

    /// RT: apply queued table updates and hand parked tables on for retirement. Retiring never
    /// grows `pending_retire` (QUAL-01, reviews 6232603691 and 6234068339): the tables the synth
    /// holds for retirement, parked or owed by fades, stay within `RETIRE_ROOM`, its capacity.
    /// Fades only move tables from owed to parked, and an update adds at most one: the table it
    /// replaces outright (parked when the retire queue is full), or one more owed by a fade. So
    /// an update is taken only while that one fits, whatever room the retire queue has: the
    /// collector may free queue room at any moment, but only parked tables count against it.
    fn poll_tables(&mut self) {
        let Some(inbox) = self.inbox.as_mut() else { return };
        while let Some(t) = self.pending_retire.pop() {
            if let Err(t) = inbox.retire(t) {
                self.pending_retire.push(t);
                break;
            }
        }
        let owed: usize = self.layers.iter().map(LayerEngine::owed_tables).sum();
        let room = RETIRE_ROOM.saturating_sub(self.pending_retire.len() + owed);
        let sr = self.sample_rate as f32;
        let layers = &mut self.layers;
        let pending = &mut self.pending_retire;
        for _ in 0..crate::tables::TABLE_QUEUE_DEPTH.min(room) {
            #[cfg(test)]
            if let Some(hook) = self.before_admission.as_mut() {
                hook();
            }
            let Some(popped) = inbox.pop() else { return };
            let mut retire = |t: Box<MipTable>| {
                if let Err(t) = inbox.retire(t) {
                    pending.push(t);
                }
            };
            match popped {
                Ok(update) if update.layer < layers.len() => layers[update.layer].install_table(update.frame, update.table, sr, &mut retire),
                Ok(update) => retire(update.table),
                Err(table) => retire(table),
            }
        }
    }

    /// RT: advance crossfades for every layer by `samples`, parking finished tables.
    #[inline]
    fn tick_xfades(&mut self, samples: usize) {
        let pending = &mut self.pending_retire;
        let mut retire = |t: Box<MipTable>| pending.push(t);
        for l in self.layers.iter_mut() {
            l.tick_xfade(samples, &mut retire);
        }
    }

    fn logical_voice_count(&self) -> usize {
        self.patch.max_voices as usize
    }

    /// Choose a slot for a new note. Deterministic: idle → oldest released → oldest active.
    fn allocate_voice(&mut self) -> usize {
        let n = self.voices.len();
        let active_logical = self.voices.iter().filter(|v| v.is_active() && !v.is_fading()).count();
        if active_logical < self.logical_voice_count()
            && let Some(i) = self.voices.iter().position(|v| !v.is_active())
        {
            return i;
        }
        let mut best: Option<(usize, u64)> = None;
        for (i, v) in self.voices.iter().enumerate() {
            if v.is_active() && v.released && !v.is_fading() && best.is_none_or(|(_, age)| v.age < age) {
                best = Some((i, v.age));
            }
        }
        if best.is_none() {
            for (i, v) in self.voices.iter().enumerate() {
                if v.is_active() && !v.is_fading() && best.is_none_or(|(_, age)| v.age < age) {
                    best = Some((i, v.age));
                }
            }
        }
        let victim = best.map(|(i, _)| i).unwrap_or(0);
        self.stats.stolen_voices += 1;
        self.voices[victim].steal();
        if let Some(i) = self.voices.iter().position(|v| !v.is_active()) {
            return i;
        }
        let mut oldest_fading: Option<(usize, u64)> = None;
        for (i, v) in self.voices.iter().enumerate() {
            if v.is_fading() && oldest_fading.is_none_or(|(_, age)| v.age < age) {
                oldest_fading = Some((i, v.age));
            }
        }
        let i = oldest_fading.map(|(i, _)| i).unwrap_or(victim.min(n - 1));
        self.voices[i].kill();
        i
    }

    fn target_pitch(&self, pitch: u8) -> f32 {
        f32::from(pitch) + self.patch.tuning.transpose_semitones as f32 + self.patch.tuning.detune_cents / 100.0
    }

    /// `origin`: for a note the arpeggiator plays, the press it plays it for ([`Voice::origin`]).
    fn handle_note_on(&mut self, key: NoteKey, velocity: f32, origin: Option<Origin>) {
        self.age += 1;
        let age = self.age;
        let target = self.target_pitch(key.pitch);
        let ch = usize::from(key.channel) % 16;
        let bend = self.bend[ch] * self.patch.tuning.bend_range_semitones;
        let (mw, at) = (self.mod_wheel[ch], self.aftertouch[ch]);
        let timbre = self.timbre[ch];
        match self.patch.voice_mode {
            VoiceMode::Poly => {
                // (a retrigger of its sender's own note: another sender sharing its voice slot gets
                // a voice of its own, review 6421546961)
                let sender = self.sender;
                let slot = match self.voices.iter().position(|v| v.key == Some(key) && v.sender == sender) {
                    Some(i) => i,
                    None => self.allocate_voice(),
                };
                let layers = &self.layers;
                let v = &mut self.voices[slot];
                v.set_bend(bend);
                v.set_controllers(mw, at);
                v.set_timbre(timbre);
                v.note_on(key, velocity, age, target, self.patch.portamento_s, true, layers);
                v.origin = origin;
                v.sender = self.sender;
                // a retrigger of a voice fading out, or a steal, adds a voice or a fade: what
                // renders stays within the count
                self.keep_voices_within_the_count();
            }
            VoiceMode::MonoRetrigger | VoiceMode::MonoLegato => {
                let was_sounding = self.mono_active.is_some_and(|k| self.voices[0].key == Some(k) && !self.voices[0].released);
                // each held key keeps its expression (`NoteExpression` updates it whether or not
                // the key holds the voice), for when it takes the voice back
                let sender = self.sender;
                self.held.push_with_if(key, velocity, Kept { expr: NoteExpr::default(), origin, sender }, |k| k.sender == sender);
                let legato = self.patch.voice_mode == VoiceMode::MonoLegato && was_sounding;
                let layers = &self.layers;
                let v = &mut self.voices[0];
                v.set_bend(bend);
                v.set_controllers(mw, at);
                v.set_timbre(timbre);
                v.note_on(key, velocity, age, target, self.patch.portamento_s, !legato, layers);
                v.origin = origin;
                v.sender = self.sender;
                self.mono_active = Some(key);
            }
        }
    }

    fn handle_note_off(&mut self, key: NoteKey) {
        self.end_note(key, false);
    }

    /// The notes `key` addresses end ([`NoteKey::ended_by`]): released (the pedal of their channel
    /// may hold them), or, `choke`, cut at once with no release, pedal or not.
    fn end_note(&mut self, key: NoteKey, choke: bool) {
        let pedal = !choke && self.sustain.is_down(key.channel);
        // (of its sender only: two MIDI devices may share a voice slot, review 6421546961)
        let sender = self.sender;
        let same = move |of: Option<EventSource>| sender.is_none_or(|s| of.is_none_or(|v| v == s));
        let end = |v: &mut Voice| {
            if choke {
                v.steal();
            } else if pedal {
                v.sustained = true;
            } else {
                v.note_off();
            }
        };
        match self.patch.voice_mode {
            VoiceMode::Poly => {
                for v in self.voices.iter_mut() {
                    // (a choke also cuts a release or a pedal's hold)
                    if v.key.is_some_and(|k| k.ended_by(&key)) && same(v.sender) && (!v.released || choke) {
                        end(v);
                    }
                }
            }
            _ => {
                self.held.remove_ended_by_if(key, |kept| same(kept.sender));
                if self.mono_active.is_some_and(|k| k.ended_by(&key)) && same(self.voices[0].sender) {
                    if let Some((prev, vel, kept)) = self.held.top_with() {
                        let age = self.age;
                        let target = self.target_pitch(prev.pitch);
                        let legato = self.patch.voice_mode == VoiceMode::MonoLegato;
                        let layers = &self.layers;
                        self.voices[0].note_on(prev, vel, age, target, self.patch.portamento_s, !legato, layers);
                        self.voices[0].restore_expression(kept.expr);
                        self.voices[0].origin = kept.origin;
                        self.voices[0].sender = kept.sender;
                        self.mono_active = Some(prev);
                    } else {
                        end(&mut self.voices[0]);
                        if !self.voices[0].sustained {
                            self.mono_active = None;
                        }
                    }
                }
                if choke {
                    // a note it addresses that is no longer the held key sounds on in the voice
                    // too: its release, or a voice a poly patch left. The choke cuts it (review
                    // 6404702383); a key the voice went back to is another note
                    for v in self.voices.iter_mut() {
                        if v.key.is_some_and(|k| k.ended_by(&key)) && same(v.sender) {
                            v.steal();
                        }
                    }
                }
            }
        }
    }

    /// A choke `by` reached the arpeggiator: the notes it played for the presses `by` addresses
    /// that are past their gate, in their release (or held by the pedal), are cut at once. Those
    /// still within their gate it cut itself ([`Out::Choke`]); a released note is in no held
    /// stack.
    fn cut_released(&mut self, by: Origin) {
        for v in self.voices.iter_mut() {
            if v.key.is_some() && (v.released || v.sustained) && v.origin.is_some_and(|o| o.ended_by(&by)) {
                v.steal();
                if self.patch.voice_mode != VoiceMode::Poly && self.mono_active == v.key {
                    self.mono_active = None;
                }
            }
        }
    }

    /// The pedal of `channel` lifted: the notes it held end, whoever played them (ADR 0012).
    fn release_sustained(&mut self, channel: u8) {
        for v in self.voices.iter_mut() {
            if let Some(k) = v.key
                && v.sustained
                && k.channel == channel
            {
                v.note_off();
            }
        }
        if self.mono_active.is_some_and(|k| k.channel == channel) && self.voices[0].sustained {
            self.voices[0].note_off();
            self.mono_active = None;
        }
    }

    fn all_notes_off(&mut self, source: Option<u8>) {
        for v in self.voices.iter_mut() {
            if let Some(k) = v.key
                && source.is_none_or(|s| s == k.source)
            {
                v.note_off();
            }
        }
        match source {
            Some(s) => self.held.remove_source(s),
            None => self.held.clear(),
        }
        if self.mono_active.is_some_and(|k| source.is_none_or(|s| s == k.source)) {
            self.mono_active = None;
        }
    }

    /// A note off for every note of `source`, on every channel, the channel pedal holding them
    /// (the engine's cancellation of a device). One pass; in a mono patch all its keys leave
    /// the stack before a key of another source takes the voice back.
    fn notes_off_source(&mut self, source: u8, exact: EventSource) {
        // (its own notes only: another sender sharing its voice slot keeps its, review 6426266594)
        let its = move |of: Option<EventSource>| of.is_none_or(|v| v == exact);
        match self.patch.voice_mode {
            VoiceMode::Poly => {
                for v in self.voices.iter_mut() {
                    if let Some(k) = v.key
                        && k.source == source
                        && its(v.sender)
                        && !v.released
                    {
                        if self.sustain.is_down(k.channel) {
                            v.sustained = true;
                        } else {
                            v.note_off();
                        }
                    }
                }
                self.held.remove_source_if(source, |kept| its(kept.sender));
            }
            _ => {
                self.held.remove_source_if(source, |kept| its(kept.sender));
                if let Some(active) = self.mono_active.filter(|k| k.source == source && its(self.voices[0].sender)) {
                    match self.held.top_with() {
                        Some((prev, vel, kept)) => {
                            let age = self.age;
                            let target = self.target_pitch(prev.pitch);
                            let legato = self.patch.voice_mode == VoiceMode::MonoLegato;
                            let layers = &self.layers;
                            self.voices[0].note_on(prev, vel, age, target, self.patch.portamento_s, !legato, layers);
                            self.voices[0].restore_expression(kept.expr);
                            self.voices[0].origin = kept.origin;
                            self.voices[0].sender = kept.sender;
                            self.mono_active = Some(prev);
                        }
                        None if self.sustain.is_down(active.channel) => self.voices[0].sustained = true,
                        None => {
                            self.voices[0].note_off();
                            self.mono_active = None;
                        }
                    }
                }
                // voices a poly patch left (a preset change carries them over) end as in poly
                for v in self.voices.iter_mut() {
                    if let Some(k) = v.key
                        && k.source == source
                        && its(v.sender)
                        && !v.released
                    {
                        if self.sustain.is_down(k.channel) {
                            v.sustained = true;
                        } else {
                            v.note_off();
                        }
                    }
                }
            }
        }
    }

    /// All Notes Off (CC 123) on MIDI `channel`: a note off for every note `source` plays on
    /// that channel, the other channels' play on. The sustain pedal holds them as it holds a
    /// note off (MIDI 1.0, All Notes Off under the Hold pedal): with the pedal down they sound until it lifts. The
    /// engine's own cancellation of a source is `EventKind::AllNotesOff`, every channel, pedal
    /// or not.
    fn all_notes_off_channel(&mut self, source: u8, channel: u8, exact: EventSource) {
        let pedal = self.sustain.is_down(channel);
        // (its sender's notes only: another sharing its voice slot keeps its, review 6426266594)
        let its = move |of: Option<EventSource>| of.is_none_or(|v| v == exact);
        let addressed = |k: NoteKey| k.source == source && k.channel == channel;
        match self.patch.voice_mode {
            VoiceMode::Poly => {
                for v in self.voices.iter_mut() {
                    if v.key.is_some_and(addressed) && its(v.sender) && !v.released {
                        if pedal {
                            v.sustained = true;
                        } else {
                            v.note_off();
                        }
                    }
                }
                self.held.remove_source_channel_if(source, channel, |kept| its(kept.sender));
            }
            _ => {
                // the addressed keys leave the stack together; if the sounding one was among
                // them, the note off of the last of them decides what follows, as
                // `handle_note_off` does: a key still held elsewhere takes the voice back, else
                // the pedal holds it, else it ends
                self.held.remove_source_channel_if(source, channel, |kept| its(kept.sender));
                if self.mono_active.is_some_and(addressed) && its(self.voices[0].sender) {
                    match self.held.top_with() {
                        Some((prev, vel, kept)) => {
                            let age = self.age;
                            let target = self.target_pitch(prev.pitch);
                            let legato = self.patch.voice_mode == VoiceMode::MonoLegato;
                            let layers = &self.layers;
                            self.voices[0].note_on(prev, vel, age, target, self.patch.portamento_s, !legato, layers);
                            self.voices[0].restore_expression(kept.expr);
                            self.voices[0].origin = kept.origin;
                            self.voices[0].sender = kept.sender;
                            self.mono_active = Some(prev);
                        }
                        None if pedal => self.voices[0].sustained = true,
                        None => {
                            self.voices[0].note_off();
                            self.mono_active = None;
                        }
                    }
                }
                // voices a poly patch left sounding (a preset change carries them over) end as
                // they would in poly (the mono voice is settled above: released, held by the
                // pedal, or playing a key this message does not address)
                for v in self.voices.iter_mut() {
                    if v.key.is_some_and(addressed) && its(v.sender) && !v.released {
                        if pedal {
                            v.sustained = true;
                        } else {
                            v.note_off();
                        }
                    }
                }
            }
        }
    }

    /// All sound off (CC 120) on MIDI `channel`: its voices stop at once, the other channels'
    /// play on; the controllers (bend, mod wheel, pressure, pedal) keep their values, as MIDI
    /// has it (Reset All Controllers is CC 121). The instrument-wide reset is `EventKind::Reset`.
    fn all_sound_off(&mut self, channel: u8) {
        for v in self.voices.iter_mut() {
            if v.key.is_some_and(|k| k.channel == channel) {
                v.kill();
            }
        }
        self.held.remove_channel(channel);
        if self.mono_active.is_some_and(|k| k.channel == channel) {
            self.mono_active = None;
        }
    }

    fn hard_reset(&mut self) {
        // (taken out while it plays a block: it resets itself before it passes a reset on)
        if let Some(a) = &mut self.arp {
            a.reset();
        }
        for v in self.voices.iter_mut() {
            v.kill();
        }
        if let Some(g) = &mut self.global_state {
            g.reset();
        }
        self.held.clear();
        self.sustain.clear();
        self.bend = [0.0; 16];
        self.timbre = [0.5; 16];
        self.mono_active = None;
    }

    /// What the arpeggiator hands the voices.
    fn take_from_arp(&mut self, out: Out<'_>) {
        let key = |channel: u8, note_id: u32, pitch: u8| NoteKey { source: ARP_SLOT, channel, note_id, pitch };
        match out {
            Out::Pass(ev) => self.handle_event(ev),
            Out::Pedal { channel, source, down } => {
                self.sustain.set(source, channel, down);
                if !down {
                    self.release_sustained(channel);
                }
            }
            // (its own notes have ended: every voice still held is played directly)
            Out::EndDirect => self.all_notes_off(None),
            Out::Start { channel, id, pitch, velocity, volume, from } => {
                let origin = Origin { source: from.source, channel, note_id: from.note_id, pitch: from.pitch };
                self.handle_note_on(key(channel, id, pitch), velocity, Some(origin));
                // (before the voice sounds: a silent press's step starts silent)
                if let Some(v) = volume {
                    self.note_expression(ARP_SLOT, channel, id, rawdawg_types::events::NoteExpression::Volume, v);
                }
            }
            Out::End { channel, id, pitch } => self.handle_note_off(key(channel, id, pitch)),
            Out::Choke { channel, id, pitch } => self.end_note(key(channel, id, pitch), true),
            Out::CutReleased { channel, by } => self.cut_released(Origin { source: by.source, channel, note_id: by.note_id, pitch: by.pitch }),
        }
    }

    /// Per-note expression for the notes `note_id` addresses from the voice slot `source`.
    fn note_expression(&mut self, source: u8, channel: u8, note_id: u32, expression: rawdawg_types::events::NoteExpression, value: f32) {
        // expression keeps shaping a released note's tail (a pitch glide on release is musical)
        for v in self.voices.iter_mut() {
            if v.key.is_some_and(|k| addresses(k, source, channel, note_id)) {
                v.set_expression(expression, value);
            }
        }
        // and every held mono key keeps it, the one sounding and those another holds the voice
        // from, for when they take the voice back (review 6386807115)
        self.held.for_each_kept(|k, kept| {
            if addresses(k, source, channel, note_id) {
                kept.expr.apply(expression, value);
            }
        });
    }

    fn handle_event(&mut self, ev: &TimedEvent) {
        self.sender = Some(ev.source);
        self.handle_host_event(ev);
        self.sender = None;
    }

    fn handle_host_event(&mut self, ev: &TimedEvent) {
        if !ev.kind.is_valid() || ev.channel > 15 {
            self.stats.rejected_events += 1;
            return;
        }
        let source = source_slot(ev.source);
        let ch = usize::from(ev.channel);
        match ev.kind {
            EventKind::NoteOn { note_id, pitch, velocity } => {
                self.handle_note_on(NoteKey { source, channel: ev.channel, note_id, pitch }, velocity, None);
            }
            EventKind::NoteOff { note_id, pitch } => {
                self.handle_note_off(NoteKey { source, channel: ev.channel, note_id, pitch });
            }
            EventKind::NoteChoke { note_id, pitch } => self.end_note(NoteKey { source, channel: ev.channel, note_id, pitch }, true),
            EventKind::Control { cc, value } => match cc {
                CC_MOD_WHEEL => {
                    self.mod_wheel[ch] = value;
                    let at = self.aftertouch[ch];
                    for v in self.voices.iter_mut() {
                        if v.key.is_some_and(|k| k.channel == ev.channel) {
                            v.set_controllers(value, at);
                        }
                    }
                }
                CC_SUSTAIN => {
                    let down = value >= 0.5;
                    self.sustain.set(ev.source, ev.channel, down);
                    if !down {
                        self.release_sustained(ev.channel);
                    }
                }
                CC_TIMBRE if self.patch.cc74_brightness => {
                    self.timbre[ch] = value;
                    for v in self.voices.iter_mut() {
                        if v.key.is_some_and(|k| k.channel == ev.channel) {
                            v.set_timbre(value);
                        }
                    }
                }
                // a MIDI channel message: the notes of this source on this channel
                CC_ALL_NOTES_OFF => self.all_notes_off_channel(source, ev.channel, ev.source),
                // MIDI separates silencing the voices from resetting the controllers
                CC_ALL_SOUND_OFF => self.all_sound_off(ev.channel),
                CC_RESET_ALL_CONTROLLERS => {
                    // the defaults of MIDI's RP-015 for the controllers this synth keeps: bend
                    // centre, mod wheel and pressure off, pedal up (the engine restores a reset
                    // as these and the other RP-015 defaults a hosted plugin may keep,
                    // `rawdawg_audio_engine::schedule::ScheduledController::reset_writes`)
                    for kind in [
                        EventKind::PitchBend { value: 0.0 },
                        EventKind::ChannelPressure { value: 0.0 },
                        EventKind::Control { cc: CC_MOD_WHEEL, value: 0.0 },
                        EventKind::Control { cc: CC_SUSTAIN, value: 0.0 },
                    ] {
                        self.handle_event(&TimedEvent { kind, ..*ev });
                    }
                }
                _ => {}
            },
            EventKind::ChannelPressure { value } => {
                self.aftertouch[ch] = value;
                let mw = self.mod_wheel[ch];
                for v in self.voices.iter_mut() {
                    if v.key.is_some_and(|k| k.channel == ev.channel) {
                        v.set_controllers(mw, value);
                    }
                }
            }
            EventKind::PitchBend { value } => {
                self.bend[ch] = value;
                let semis = value * self.patch.tuning.bend_range_semitones;
                for v in self.voices.iter_mut() {
                    if let Some(k) = v.key
                        && k.channel == ev.channel
                    {
                        v.set_bend(semis);
                    }
                }
            }
            EventKind::AllNotesOff { source: src } => {
                // the engine's cancellation of a source (a device gone or flooded, its panic)
                // lifts the pedals it pressed: a pedal-up it sent before may not have come, and
                // a pedal left down would hold the next notes (reviews 6163823108, 6164028285)
                let lifted = self.sustain.cancel(src);
                for ch in 0..16u8 {
                    if lifted & (1 << ch) != 0 {
                        self.release_sustained(ch);
                    }
                }
                let transport = source_slot(EventSource::Transport);
                match src.map(source_slot) {
                    // a panic of everything silences every voice, and the transport's
                    // cancellation (Stop, Pause) its notes, whatever pedal is down
                    None => self.all_notes_off(None),
                    Some(s) if s == transport => self.all_notes_off(Some(s)),
                    // a device's cancellation is a note off for each of its notes, as its All
                    // Notes Off is: a pedal another input holds keeps them, as it keeps that
                    // input's own, so a take replays it as it was heard (ADR 0012, review
                    // 6165370230)
                    Some(s) => self.notes_off_source(s, src.unwrap_or(ev.source)),
                }
            }
            EventKind::Reset => self.hard_reset(),
            EventKind::Param { id, value } => {
                self.apply_param(id, value);
            }
            EventKind::NotePressure { note_id, value } => {
                for v in self.voices.iter_mut() {
                    if v.key.is_some_and(|k| addresses(k, source, ev.channel, note_id)) {
                        v.set_note_pressure(value);
                    }
                }
            }
            EventKind::NoteExpression { note_id, expression, value } => self.note_expression(source, ev.channel, note_id, expression, value),
            // (an arpeggiator's latch only: no voice is played for it)
            EventKind::ParamMod { .. } | EventKind::NoteUnlatch { .. } => {}
        }
    }

    /// RT-safe parameter application (no allocation; structure changes are not params).
    fn apply_param(&mut self, id: ParamId, normalized: f32) -> bool {
        let Some(d) = find_descriptor(&DESCRIPTORS, id) else { return false };
        if d.flags.read_only {
            return false;
        }
        let phys = d.to_physical(normalized);
        let Some(block) = params::decode(id.0) else { return false };
        let mut env_changed = false;
        let mut mode_changed = false;
        let mut voices_changed = false;
        match block {
            // (the arpeggiator reads the patch; a change inside a block reached it first)
            ParamBlock::Arp => return self.patch.arp.set_normalized(id.0, normalized),
            ParamBlock::Global => {
                let p = &mut self.patch;
                match id.0 {
                    params::MASTER_GAIN => {
                        p.master_db = phys as f32;
                        self.master.set_target(rawdawg_dsp::math::db_to_lin(p.master_db));
                    }
                    params::VELOCITY_SENS => p.velocity_sensitivity = phys as f32,
                    params::AMP_ATTACK => {
                        p.amp_env.attack_s = phys as f32;
                        env_changed = true;
                    }
                    params::AMP_DECAY => {
                        p.amp_env.decay_s = phys as f32;
                        env_changed = true;
                    }
                    params::AMP_SUSTAIN => {
                        p.amp_env.sustain = phys as f32;
                        env_changed = true;
                    }
                    params::AMP_RELEASE => {
                        p.amp_env.release_s = phys as f32;
                        env_changed = true;
                    }
                    params::FILTER_CUTOFF => p.filter.cutoff_hz = phys as f32,
                    params::FILTER_RESONANCE => p.filter.resonance = phys as f32,
                    params::FILTER_MODE => p.filter.mode = rawdawg_dsp::filter::FilterMode::from_index(phys as usize),
                    params::FILTER_ENV_AMOUNT => p.filter.env_octaves = phys as f32,
                    params::FILTER_KEYTRACK => p.filter.key_track = phys as f32,
                    params::FILTER_ENABLED => p.filter.enabled = phys >= 0.5,
                    params::FENV_ATTACK => {
                        p.filter_env.attack_s = phys as f32;
                        env_changed = true;
                    }
                    params::FENV_DECAY => {
                        p.filter_env.decay_s = phys as f32;
                        env_changed = true;
                    }
                    params::FENV_SUSTAIN => {
                        p.filter_env.sustain = phys as f32;
                        env_changed = true;
                    }
                    params::FENV_RELEASE => {
                        p.filter_env.release_s = phys as f32;
                        env_changed = true;
                    }
                    params::VOICE_MODE => {
                        let m = VoiceMode::from_index(phys as usize);
                        if m != p.voice_mode {
                            p.voice_mode = m;
                            mode_changed = true;
                        }
                    }
                    params::PORTAMENTO => p.portamento_s = phys as f32,
                    params::BEND_RANGE => p.tuning.bend_range_semitones = phys as f32,
                    params::MAX_VOICES => {
                        let want = (phys as u32 + 1).clamp(1, 64);
                        let pool_logical = (self.voices.len().saturating_sub(SPARE_VOICES)).max(1) as u32;
                        self.asked_voices = want.min(pool_logical);
                        p.max_voices = self.asked_voices.min(p.voice_limit());
                        voices_changed = true;
                    }
                    params::TRANSPOSE => p.tuning.transpose_semitones = phys as i32 - 48,
                    params::DETUNE => p.tuning.detune_cents = phys as f32,
                    params::CC74_BRIGHTNESS => {
                        p.cc74_brightness = phys >= 0.5;
                        if !p.cc74_brightness {
                            // switched off: every channel back to neutral brightness
                            self.timbre = [0.5; 16];
                            for v in self.voices.iter_mut() {
                                v.set_timbre(0.5);
                            }
                        }
                    }
                    _ => return false,
                }
            }
            ParamBlock::Layer { layer: li, offset } => {
                let Some(layer) = self.patch.layers.get_mut(li) else { return false };
                match offset {
                    params::L_ENABLED => layer.enabled = phys >= 0.5,
                    params::L_WAVE => {
                        if let Generator::Basic { wave, .. } = &mut layer.generator {
                            *wave = BasicWave::from_index(phys as usize);
                        } else {
                            return false;
                        }
                    }
                    params::L_PULSE_WIDTH => {
                        if let Generator::Basic { pulse_width, .. } = &mut layer.generator {
                            *pulse_width = phys as f32;
                        }
                    }
                    params::L_LEVEL => layer.level_db = phys as f32,
                    params::L_PAN => layer.pan = phys as f32,
                    params::L_COARSE => layer.coarse_semitones = phys as i32 - 48,
                    params::L_TRANSPOSE => layer.transpose_semitones = phys as i32 - crate::patch::MAX_TRANSPOSE,
                    params::L_FINE => layer.fine_cents = phys as f32,
                    params::L_RESET_PHASE => layer.reset_phase = phys >= 0.5,
                    params::L_UNISON => layer.unison = (phys as u8 + 1).clamp(1, 8),
                    params::L_UNISON_DETUNE => layer.unison_detune_cents = phys as f32,
                    params::L_UNISON_SPREAD => layer.unison_spread = phys as f32,
                    params::L_WT_POSITION => {
                        if let Generator::Wavetable { position, .. } = &mut layer.generator {
                            *position = phys as f32;
                        }
                    }
                    _ => return false,
                }
                self.layers[li].update_mix(layer);
                if matches!(offset, params::L_ENABLED | params::L_UNISON) {
                    // the oscillator budget: as many of the voices asked for as it leaves
                    self.patch.max_voices = self.asked_voices.min(self.patch.voice_limit());
                    self.voices_to_check = true;
                }
                return true;
            }
            ParamBlock::Gen { layer: li, offset } => {
                let Some(layer) = self.patch.layers.get_mut(li) else { return false };
                let ok = match (&mut layer.generator, offset) {
                    (Generator::Fm(s), o) if o <= params::G_FM_ALGORITHM => {
                        match o {
                            params::G_FM_RATIO1..=params::G_FM_RATIO4 => s.operators[(o - params::G_FM_RATIO1) as usize].ratio = phys as f32,
                            params::G_FM_LEVEL1..=params::G_FM_LEVEL4 => s.operators[(o - params::G_FM_LEVEL1) as usize].level = phys as f32,
                            params::G_FM_FEEDBACK => s.feedback = phys as f32,
                            _ => s.algorithm = FmAlgorithm::from_index(phys as usize),
                        }
                        true
                    }
                    (Generator::Additive(s), params::G_ADD_STRETCH) => {
                        s.stretch = phys as f32;
                        true
                    }
                    (Generator::Additive(s), params::G_ADD_DETUNED) => {
                        s.detuned = phys >= 0.5;
                        true
                    }
                    (Generator::Granular { settings, .. }, o) if (params::G_GRAIN_SIZE..=params::G_GRAIN_WINDOW).contains(&o) => {
                        match o {
                            params::G_GRAIN_SIZE => settings.size_ms = phys as f32,
                            params::G_GRAIN_DENSITY => settings.density_hz = phys as f32,
                            params::G_GRAIN_JITTER => settings.jitter = phys as f32,
                            params::G_GRAIN_SPREAD => settings.pitch_spread_semitones = phys as f32,
                            _ => settings.window = [GrainWindow::Hann, GrainWindow::Triangle, GrainWindow::Rect][(phys as usize).min(2)],
                        }
                        true
                    }
                    (Generator::Pluck(s), o) if o >= params::G_PLUCK_DAMPING => {
                        match o {
                            params::G_PLUCK_DAMPING => s.damping = phys as f32,
                            params::G_PLUCK_BRIGHTNESS => s.brightness = phys as f32,
                            _ => s.excitation = [crate::patch::Excitation::Noise, crate::patch::Excitation::Impulse, crate::patch::Excitation::Pick][(phys as usize).min(2)],
                        }
                        true
                    }
                    _ => false,
                };
                if ok {
                    self.layers[li].update_mix(layer);
                }
                return ok;
            }
            ParamBlock::Lfo { lfo, offset } => {
                let Some(l) = self.patch.lfos.get_mut(lfo) else { return false };
                match offset {
                    params::LFO_SHAPE => l.shape = LfoShape::from_index(phys as usize),
                    params::LFO_RATE => l.rate_hz = phys as f32,
                    params::LFO_SYNC => l.sync_beats = phys as f32,
                    params::LFO_DEPTH => l.depth = phys as f32,
                    params::LFO_PER_VOICE => l.per_voice = phys >= 0.5,
                    _ => return false,
                }
                return true;
            }
            ParamBlock::Mod { route, offset } => {
                // routes beyond the current count become enabled defaults (no allocation
                // beyond MAX_MOD_ROUTES: the Vec was sized at prepare)
                while self.patch.mod_routes.len() <= route && self.patch.mod_routes.len() < MAX_MOD_ROUTES {
                    if self.patch.mod_routes.capacity() == self.patch.mod_routes.len() {
                        return false; // would allocate on the RT thread
                    }
                    self.patch.mod_routes.push(ModRoute { source: ModSource::Lfo1, target: ModTarget::Pitch, depth: 0.0, enabled: false });
                }
                let Some(r) = self.patch.mod_routes.get_mut(route) else { return false };
                match offset {
                    params::MOD_SOURCE => r.source = ModSource::from_index(phys as usize),
                    params::MOD_TARGET => r.target = ModTarget::from_index(phys as usize),
                    params::MOD_DEPTH => r.depth = phys as f32,
                    params::MOD_ENABLED => r.enabled = phys >= 0.5,
                    _ => return false,
                }
                return true;
            }
        }
        if env_changed {
            let (a, f) = (self.patch.amp_env.clamped(), self.patch.filter_env.clamped());
            self.patch.amp_env = a;
            self.patch.filter_env = f;
            for v in &mut self.voices {
                v.set_envelopes(a, f);
            }
        }
        if mode_changed {
            self.all_notes_off(None);
        }
        if voices_changed {
            self.voices_to_check = true;
        }
        true
    }

    /// RT: before rendering after the voice count went down (or the unison per note up), and
    /// after every note a voice was taken for, what renders stays within the count: the voices playing beyond the count fade out as a stolen voice does
    /// (oldest released first, then oldest), and the voices fading beyond the spare slots end
    /// now (oldest first). So no more voices play than the count, and no more fade than
    /// `SPARE_VOICES`: as when notes steal voices. Bounded by the pool's size.
    fn keep_voices_within_the_count(&mut self) {
        self.voices_to_check = false;
        let count = self.logical_voice_count();
        for _ in 0..self.voices.len() {
            let playing = self.voices.iter().filter(|v| v.is_active() && !v.is_fading()).count();
            if playing <= count {
                break;
            }
            let oldest = |released: bool| {
                self.voices.iter().enumerate().filter(|(_, v)| v.is_active() && !v.is_fading() && (v.released || !released)).min_by_key(|(_, v)| v.age).map(|(i, _)| i)
            };
            let Some(i) = oldest(true).or_else(|| oldest(false)) else { break };
            self.stats.stolen_voices += 1;
            self.voices[i].steal();
        }
        for _ in 0..self.voices.len() {
            let fading = self.voices.iter().filter(|v| v.is_active() && v.is_fading()).count();
            if fading <= SPARE_VOICES {
                break;
            }
            let Some(i) = self.voices.iter().enumerate().filter(|(_, v)| v.is_active() && v.is_fading()).min_by_key(|(_, v)| v.age).map(|(i, _)| i) else { break };
            self.voices[i].kill();
        }
    }

    /// The voices rendering now: playing, and fading out (stolen).
    pub fn rendering_voices(&self) -> (usize, usize) {
        let fading = self.voices.iter().filter(|v| v.is_active() && v.is_fading()).count();
        (self.voices.iter().filter(|v| v.is_active()).count() - fading, fading)
    }

    /// Render a span in control-interval chunks: global LFOs and crossfades advance per chunk.
    fn render_span(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        // the writes since the last sample, together (an edit that lowers the voices and one
        // that raises them back at the same sample end no note)
        if self.voices_to_check {
            self.keep_voices_within_the_count();
        }
        if self.tables.is_none() {
            return;
        }
        let defs = lfo_defs(&self.patch);
        let n = out_l.len();
        let mut pos = 0;
        while pos < n {
            let end = (pos + CONTROL_INTERVAL).min(n);
            let chunk = end - pos;
            for (i, lfo) in defs.iter().enumerate() {
                if !lfo.per_voice {
                    self.global_lfo_values[i] = self.global_lfo[i].advance(lfo, chunk, self.sample_rate, self.tempo_bpm, &mut self.lfo_rng);
                }
            }
            {
                let tables = self.tables.as_ref().expect("checked above");
                let lfo_vals = self.global_lfo_values;
                let graph = self.voice_graph.as_ref();
                for v in self.voices.iter_mut() {
                    if v.is_active() {
                        v.render_add(&mut out_l[pos..end], &mut out_r[pos..end], &self.patch, &self.layers, tables, &lfo_vals, self.tempo_bpm, graph, &mut self.voice_ws);
                    }
                }
            }
            if let (Some(g), Some(state)) = (self.global_graph.as_ref(), self.global_state.as_mut()) {
                let tables = self.tables.as_ref().expect("checked above");
                let mut in_l = [0.0f32; CONTROL_INTERVAL];
                let mut in_r = [0.0f32; CONTROL_INTERVAL];
                in_l[..chunk].copy_from_slice(&out_l[pos..end]);
                in_r[..chunk].copy_from_slice(&out_r[pos..end]);
                let src = graph::Sources {
                    mix_l: &in_l,
                    mix_r: &in_r,
                    pitch_norm: 69.0 / 127.0,
                    gate: &in_l,
                    velocity: 1.0,
                    amp_env: 1.0,
                    filter_env: 1.0,
                    lfo: self.global_lfo_values,
                    a4_hz: self.patch.tuning.a4_hz,
                    tables,
                };
                g.run(state, &mut self.global_ws, &src, &mut out_l[pos..end], &mut out_r[pos..end]);
            }
            self.tick_xfades(chunk);
            pos = end;
        }
    }
}

impl Processor for Synth {
    fn type_id(&self) -> &'static str {
        crate::TYPE_ID
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    /// Take over the live voices, note bookkeeping, tables and the table inbox from
    /// the previously running instance. Bounded moves only; `old` ends up with this
    /// instance's fresh (silent) state and is retired by the worker.
    fn migrate_from(&mut self, old: &mut dyn Processor) {
        let Some(old) = old.as_any_mut().downcast_mut::<Synth>() else { return };
        if !old.prepared || !self.prepared || old.sample_rate != self.sample_rate {
            return;
        }
        // the arpeggiator plays on: keys held or latched, the cycle, the clock, its notes still to
        // end. It takes on this patch's settings at the next block, as parameter changes there
        std::mem::swap(&mut self.arp, &mut old.arp);
        if old.voices.len() != self.voices.len() {
            if let Some(a) = &mut self.arp {
                a.voices_gone();
            }
            return;
        }
        // Voice graph state: carry over when the node layout is unchanged, otherwise move the
        // fresh (silent) states of this instance into the live voices (bounded swaps, no allocation).
        let carry = match (&self.voice_graph, &old.voice_graph) {
            (Some(a), Some(b)) => a.state_compatible(b),
            (None, None) => true,
            _ => false,
        };
        if !carry {
            for (n, o) in self.voices.iter_mut().zip(old.voices.iter_mut()) {
                n.swap_graph_state(o);
            }
        }
        let carry_global = match (&self.global_graph, &old.global_graph) {
            (Some(a), Some(b)) => a.state_compatible(b),
            _ => false,
        };
        if carry_global {
            std::mem::swap(&mut self.global_state, &mut old.global_state);
        }
        std::mem::swap(&mut self.voices, &mut old.voices);
        std::mem::swap(&mut self.sustain, &mut old.sustain);
        std::mem::swap(&mut self.held, &mut old.held);
        std::mem::swap(&mut self.bend, &mut old.bend);
        std::mem::swap(&mut self.mod_wheel, &mut old.mod_wheel);
        std::mem::swap(&mut self.aftertouch, &mut old.aftertouch);
        std::mem::swap(&mut self.timbre, &mut old.timbre);
        std::mem::swap(&mut self.age, &mut old.age);
        std::mem::swap(&mut self.mono_active, &mut old.mono_active);
        std::mem::swap(&mut self.layers, &mut old.layers);
        std::mem::swap(&mut self.inbox, &mut old.inbox);
        std::mem::swap(&mut self.pending_retire, &mut old.pending_retire);
        std::mem::swap(&mut self.global_lfo, &mut old.global_lfo);
        self.master.continue_from(&old.master);
        let (a, f) = (self.patch.amp_env, self.patch.filter_env);
        for v in &mut self.voices {
            v.set_envelopes(a, f);
        }
        for (i, le) in self.layers.iter_mut().enumerate() {
            if let Some(layer) = self.patch.layers.get(i) {
                le.update_mix(layer);
            }
        }
    }

    /// Keys held or latched go on arpeggiating (or start to) with this patch's arpeggiator.
    fn keep_playing_from(&mut self, old: &mut dyn Processor) -> bool {
        let Some(old) = old.as_any_mut().downcast_mut::<Synth>() else { return false };
        if !(old.prepared && self.prepared && old.sample_rate == self.sample_rate) {
            return false;
        }
        std::mem::swap(&mut self.arp, &mut old.arp);
        let Some(a) = &mut self.arp else { return false };
        a.voices_gone();
        // (no key held: nothing of the player's goes on, and the synth starts as any rebuilt one)
        a.holds_keys()
    }

    fn descriptors(&self) -> &'static [rawdawg_types::ParamDescriptor] {
        &DESCRIPTORS
    }

    fn prepare(&mut self, spec: &PrepareSpec) -> Result<(), PrepareError> {
        if !spec.is_valid() {
            return Err(PrepareError::UnsupportedSampleRate);
        }
        if spec.layout != rawdawg_dsp::BusLayout::Stereo {
            return Err(PrepareError::UnsupportedLayout);
        }
        self.patch.validate().map_err(PrepareError::InvalidState)?;
        // reserve the modulation route capacity so RT param events never allocate
        self.patch.mod_routes.reserve(MAX_MOD_ROUTES.saturating_sub(self.patch.mod_routes.len()));
        self.sample_rate = spec.sample_rate;
        self.prepared = true;
        self.voices.clear();
        if let Some(a) = &mut self.arp {
            a.reset();
        }
        self.rebuild_engines();
        Ok(())
    }

    fn process(&mut self, ctx: &mut ProcessContext<'_>) {
        let frames = ctx.audio.frames;
        ctx.audio.clear_outputs();
        if !self.prepared || ctx.audio.outputs.len() < 2 {
            return;
        }
        if ctx.transport.tempo_bpm.is_finite() && ctx.transport.tempo_bpm > 0.0 {
            self.tempo_bpm = ctx.transport.tempo_bpm;
        }
        self.poll_tables();
        let (first, rest) = ctx.audio.outputs.split_at_mut(1);
        let out_l: &mut [f32] = &mut first[0][..frames];
        let out_r: &mut [f32] = &mut rest[0][..frames];
        let mut pos = 0usize;
        if let Some(mut arp) = self.arp.take() {
            arp.run(ctx.events, self.patch.arp, frames as u32, ctx.transport, self.sample_rate, &mut |frame, out| {
                let at = (frame as usize).min(frames);
                if at > pos {
                    self.render_span(&mut out_l[pos..at], &mut out_r[pos..at]);
                    pos = at;
                }
                self.take_from_arp(out);
            });
            self.arp = Some(arp);
        }
        if pos < frames {
            self.render_span(&mut out_l[pos..], &mut out_r[pos..]);
        }
        for i in 0..frames {
            let g = self.master.next();
            out_l[i] *= g;
            out_r[i] *= g;
        }
        let bad = sanitize(out_l) + sanitize(out_r);
        if bad > 0 {
            self.stats.nonfinite_samples += u64::from(bad);
            self.hard_reset();
        }
    }

    fn reset(&mut self) {
        self.hard_reset();
    }

    fn tail(&self) -> Tail {
        // between two steps no voice may sound, and more notes come
        if self.arp_active() {
            return Tail::Infinite;
        }
        // a delay of the global graph may feed back, ringing past every voice: no bound (the
        // adversarial pass on review 6421392492, now that the VST3 synth reports a finite tail)
        if self.patch.graph.global.nodes.iter().any(|n| matches!(n.kind, crate::graph::NodeKind::Delay)) {
            return Tail::Unknown;
        }
        Tail::Frames((self.patch.amp_env.release_s * self.sample_rate as f32).ceil() as u32 + 64)
    }

    /// CC 123 releases the sender's notes on its MIDI channel together (`all_notes_off_channel`).
    fn takes_sender_all_notes_off(&self) -> bool {
        true
    }
    /// A note is its sender's and note id's, whatever its key.
    fn addresses_notes_by_id(&self) -> bool {
        true
    }
    /// A release of every note on a key ends its sender's there (`NoteKey::ended_by`).
    fn takes_note_wildcards(&self) -> bool {
        true
    }
    fn arpeggiator_releases(&self, each: &mut dyn FnMut(rawdawg_dsp::processor::ArpRelease)) {
        if let Some(arp) = &self.arp {
            arp.releases(each);
        }
    }
    fn clear_arpeggiator_releases(&mut self) {
        if let Some(arp) = &mut self.arp {
            arp.clear_releases();
        }
    }
    fn arpeggiator_releases_lost(&self) -> u64 {
        self.arp.as_ref().map_or(0, |a| a.releases_lost())
    }
    /// All Sound Off and a reset silence its notes, latched ones too.
    fn silences_at_hard_releases(&self) -> bool {
        true
    }
    fn active_voices(&self) -> u32 {
        self.voices.iter().filter(|v| v.is_active()).count() as u32
    }

    fn param(&self, id: ParamId) -> Option<f32> {
        let d = find_descriptor(&DESCRIPTORS, id)?;
        let p = &self.patch;
        let phys: f64 = match params::decode(id.0)? {
            ParamBlock::Arp => return p.arp.normalized(id.0),
            ParamBlock::Global => match id.0 {
                params::MASTER_GAIN => p.master_db.into(),
                params::VELOCITY_SENS => p.velocity_sensitivity.into(),
                params::AMP_ATTACK => p.amp_env.attack_s.into(),
                params::AMP_DECAY => p.amp_env.decay_s.into(),
                params::AMP_SUSTAIN => p.amp_env.sustain.into(),
                params::AMP_RELEASE => p.amp_env.release_s.into(),
                params::FILTER_CUTOFF => p.filter.cutoff_hz.into(),
                params::FILTER_RESONANCE => p.filter.resonance.into(),
                params::FILTER_MODE => p.filter.mode.index() as f64,
                params::FILTER_ENV_AMOUNT => p.filter.env_octaves.into(),
                params::FILTER_KEYTRACK => p.filter.key_track.into(),
                params::FILTER_ENABLED => f64::from(u8::from(p.filter.enabled)),
                params::FENV_ATTACK => p.filter_env.attack_s.into(),
                params::FENV_DECAY => p.filter_env.decay_s.into(),
                params::FENV_SUSTAIN => p.filter_env.sustain.into(),
                params::FENV_RELEASE => p.filter_env.release_s.into(),
                params::VOICE_MODE => p.voice_mode.index() as f64,
                params::PORTAMENTO => p.portamento_s.into(),
                params::BEND_RANGE => p.tuning.bend_range_semitones.into(),
                params::MAX_VOICES => f64::from(p.max_voices - 1),
                params::TRANSPOSE => f64::from(p.tuning.transpose_semitones + 48),
                params::DETUNE => p.tuning.detune_cents.into(),
                params::CC74_BRIGHTNESS => f64::from(u8::from(p.cc74_brightness)),
                _ => return None,
            },
            ParamBlock::Layer { layer: li, offset } => {
                let layer = p.layers.get(li)?;
                match offset {
                    params::L_ENABLED => f64::from(u8::from(layer.enabled)),
                    params::L_WAVE => match &layer.generator {
                        Generator::Basic { wave, .. } => wave.index() as f64,
                        _ => 0.0,
                    },
                    params::L_PULSE_WIDTH => match &layer.generator {
                        Generator::Basic { pulse_width, .. } => f64::from(*pulse_width),
                        _ => 0.5,
                    },
                    params::L_LEVEL => layer.level_db.into(),
                    params::L_PAN => layer.pan.into(),
                    params::L_COARSE => f64::from(layer.coarse_semitones + 48),
                    params::L_TRANSPOSE => f64::from(layer.transpose_semitones + crate::patch::MAX_TRANSPOSE),
                    params::L_FINE => layer.fine_cents.into(),
                    params::L_RESET_PHASE => f64::from(u8::from(layer.reset_phase)),
                    params::L_UNISON => f64::from(layer.unison.saturating_sub(1)),
                    params::L_UNISON_DETUNE => layer.unison_detune_cents.into(),
                    params::L_UNISON_SPREAD => layer.unison_spread.into(),
                    params::L_WT_POSITION => match &layer.generator {
                        Generator::Wavetable { position, .. } => f64::from(*position),
                        _ => 0.0,
                    },
                    params::L_KIND => layer.generator.kind_index() as f64,
                    _ => return None,
                }
            }
            ParamBlock::Gen { layer: li, offset } => {
                let layer = p.layers.get(li)?;
                match (&layer.generator, offset) {
                    (Generator::Fm(s), o) if o <= params::G_FM_RATIO4 => s.operators[o as usize].ratio.into(),
                    (Generator::Fm(s), o) if o <= params::G_FM_LEVEL4 => s.operators[(o - params::G_FM_LEVEL1) as usize].level.into(),
                    (Generator::Fm(s), params::G_FM_FEEDBACK) => s.feedback.into(),
                    (Generator::Fm(s), params::G_FM_ALGORITHM) => s.algorithm.index() as f64,
                    (Generator::Additive(s), params::G_ADD_STRETCH) => s.stretch.into(),
                    (Generator::Additive(s), params::G_ADD_DETUNED) => f64::from(u8::from(s.detuned)),
                    (Generator::Granular { settings, .. }, params::G_GRAIN_SIZE) => settings.size_ms.into(),
                    (Generator::Granular { settings, .. }, params::G_GRAIN_DENSITY) => settings.density_hz.into(),
                    (Generator::Granular { settings, .. }, params::G_GRAIN_JITTER) => settings.jitter.into(),
                    (Generator::Granular { settings, .. }, params::G_GRAIN_SPREAD) => settings.pitch_spread_semitones.into(),
                    (Generator::Granular { settings, .. }, params::G_GRAIN_WINDOW) => {
                        [GrainWindow::Hann, GrainWindow::Triangle, GrainWindow::Rect].iter().position(|w| *w == settings.window).unwrap_or(0) as f64
                    }
                    (Generator::Pluck(s), params::G_PLUCK_DAMPING) => s.damping.into(),
                    (Generator::Pluck(s), params::G_PLUCK_BRIGHTNESS) => s.brightness.into(),
                    (Generator::Pluck(s), params::G_PLUCK_EXCITATION) => {
                        [crate::patch::Excitation::Noise, crate::patch::Excitation::Impulse, crate::patch::Excitation::Pick].iter().position(|e| *e == s.excitation).unwrap_or(0)
                            as f64
                    }
                    _ => return None,
                }
            }
            ParamBlock::Lfo { lfo, offset } => {
                let l = p.lfos.get(lfo)?;
                match offset {
                    params::LFO_SHAPE => l.shape.index() as f64,
                    params::LFO_RATE => l.rate_hz.into(),
                    params::LFO_SYNC => l.sync_beats.into(),
                    params::LFO_DEPTH => l.depth.into(),
                    params::LFO_PER_VOICE => f64::from(u8::from(l.per_voice)),
                    _ => return None,
                }
            }
            ParamBlock::Mod { route, offset } => {
                let r = p.mod_routes.get(route).copied().unwrap_or(ModRoute { source: ModSource::Lfo1, target: ModTarget::Pitch, depth: 0.0, enabled: false });
                match offset {
                    params::MOD_SOURCE => r.source.index() as f64,
                    params::MOD_TARGET => r.target.index() as f64,
                    params::MOD_DEPTH => r.depth.into(),
                    params::MOD_ENABLED => f64::from(u8::from(r.enabled)),
                    _ => return None,
                }
            }
        };
        Some(d.to_normalized(phys))
    }

    fn set_param(&mut self, id: ParamId, normalized: f32) -> bool {
        if !normalized.is_finite() {
            return false;
        }
        self.apply_param(id, normalized.clamp(0.0, 1.0))
    }

    fn save_state(&self) -> Vec<u8> {
        self.patch.to_json()
    }

    fn load_state(&mut self, bytes: &[u8]) -> Result<(), String> {
        let patch = Patch::from_json(bytes)?;
        self.set_patch(patch)
    }
}

/// Keep the unused-import check honest for `Layer` (used by callers via patch).
#[allow(dead_code)]
fn _layer_marker(_: &Layer) {}

#[cfg(test)]
mod retire_tests {
    use super::*;
    use crate::patch::{Generator, MAX_FRAMES};
    use crate::tables::table_channel;
    use rawdawg_dsp::processor::TransportView;
    use rawdawg_dsp::wavetable::{CYCLE_LEN, TableBuilder};
    use rawdawg_dsp::{AudioBlock, BusLayout};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    const SR: f64 = 48_000.0;

    fn run(synth: &mut Synth, n: usize) {
        let (mut l, mut r) = (vec![0.0; n], vec![0.0; n]);
        let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
        let transport = TransportView::stopped(SR);
        let mut ctx = ProcessContext { audio: AudioBlock::output_only(n, &mut outs), events: &[], transport: &transport };
        synth.process(&mut ctx);
    }

    /// The tables held for retirement, parked or owed by fades, stay within the room reserved,
    /// and the parked ones never outgrow their vector (which would allocate in the callback).
    fn assert_within_room(synth: &Synth, capacity: usize, when: &str) {
        let owed: usize = synth.layers.iter().map(LayerEngine::owed_tables).sum();
        let parked = synth.pending_retire.len();
        assert!(parked + owed <= RETIRE_ROOM, "{when}: {parked} parked and {owed} owed, room for {RETIRE_ROOM}");
        assert_eq!(synth.pending_retire.capacity(), capacity, "{when}: the parked tables outgrew their room");
    }

    /// Review 6234068339's schedule: four 16-frame layers, every frame fading with a table
    /// waiting, the waiting tables replaced until the retire queue is full, then one long call
    /// that parks every fade's tables. From then on, in every call, the collector frees one queue
    /// slot right before the first update is considered (after the callback's hand-on has found
    /// the queue full), and updates keep coming.
    #[test]
    fn a_collector_freeing_room_mid_callback_never_grows_the_parked_tables() {
        let mut layer = Layer::basic(rawdawg_dsp::oscillator::BasicWave::Sine);
        let frames = vec![vec![0.0f32; CYCLE_LEN]; MAX_FRAMES];
        layer.generator = Generator::Wavetable { cycle: frames[0].clone(), remove_dc: true, frames, position: 0.5 };
        let patch = Patch { layers: vec![layer; MAX_LAYERS], ..Patch::default() };
        patch.validate().expect("a valid patch");
        let (sender, inbox) = table_channel();
        let sender = Arc::new(Mutex::new(sender));
        let mut synth = Synth::new(patch);
        synth.set_table_inbox(inbox);
        synth.prepare(&PrepareSpec::new(SR, 2048, BusLayout::Stereo)).unwrap();
        let capacity = synth.pending_retire.capacity();
        let silent = TableBuilder::new().build(&vec![0.0; CYCLE_LEN], true);
        let send = |slot: usize| {
            // (a full queue refuses the update: it waits, as the app's do)
            let _ = sender.lock().unwrap().send(slot % MAX_LAYERS, (slot / MAX_LAYERS) % MAX_FRAMES, Box::new(silent.clone()));
        };
        let mut slot = 0;
        for batch in 0..18 {
            for _ in 0..8 {
                send(slot);
                slot += 1;
            }
            run(&mut synth, 8);
            assert_within_room(&synth, capacity, &format!("batch {batch}"));
        }
        run(&mut synth, 1024);
        assert_within_room(&synth, capacity, "every fade ended");
        let collector = Arc::clone(&sender);
        let armed = Arc::new(AtomicBool::new(false));
        let fire = Arc::clone(&armed);
        synth.before_admission = Some(Box::new(move || {
            if fire.swap(false, Ordering::Relaxed) {
                collector.lock().unwrap().collect_one();
            }
        }));
        send(slot);
        slot += 1;
        armed.store(true, Ordering::Relaxed);
        run(&mut synth, 512);
        assert_within_room(&synth, capacity, "one more update");
        for call in 0..60 {
            for _ in 0..8 {
                send(slot);
                slot += 1;
            }
            armed.store(true, Ordering::Relaxed);
            run(&mut synth, [512, 8, 1024, 64][call % 4]);
            assert_within_room(&synth, capacity, &format!("call {call}"));
        }
        // once the collector catches up, every update waiting is taken
        synth.before_admission = None;
        for _ in 0..200 {
            sender.lock().unwrap().collect_retired();
            run(&mut synth, 512);
        }
        assert_eq!(sender.lock().unwrap().pending(), 0, "every waiting update was taken");
        assert_within_room(&synth, capacity, "caught up");
    }
}
