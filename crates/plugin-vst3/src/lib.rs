//! VST3 export via the `vst3` (coupler-rs) COM bindings. PLUGIN_API.md §2, PLUG-01.
//!
//! Thin adapter over the format-neutral catalogue in `rawdawg_plugin_api`: every
//! exported plugin (the flagship synth and each effect family) is a pair of
//! classes — a [`Component`] (IComponent + IAudioProcessor, f32 processing with
//! sample-accurate parameter queues, note events, process context, latency and
//! tail) and a [`Controller`] (IEditController over the native descriptors plus
//! the shared `Bypass`/`Mix` wrapper parameters, state hand-off). Class ids are
//! derived from the slots recorded in `rawdawg_plugin_api::exported::VST3_SLOTS`
//! and never change. No DSP lives in this crate.
//!
//! Threading: the host calls `process` on its audio thread and state/activation
//! on the main thread, possibly overlapping. The audio state sits behind a mutex
//! that `process` only `try_lock`s (never blocks): a block that collides with a
//! state operation passes the input through instead, and keeps the host's events
//! for the next block ([`Missed`]). A state load prepares its processor off the
//! lock and holds it only to swap it in (review 6405504064).
#![allow(non_snake_case, non_upper_case_globals, clippy::missing_safety_doc)]
#![allow(clippy::unnecessary_cast, reason = "The VST3 binding's enum constants are `u32` on Linux and `i32` on MSVC: a cast that one platform needs is redundant on the other")]

use rawdawg_dsp::processor::{PrepareSpec, ProcessContext, Processor, Tail, TransportSegment, TransportView};
use rawdawg_dsp::{AudioBlock, BusLayout};
use rawdawg_plugin_api::wrap::{EffectWrapper, parse_state, save_envelope, wrapper_descriptors};
use rawdawg_plugin_api::{ExportedPlugin, WRAP_BYPASS, WRAP_MIX};
use rawdawg_types::events::{EventKind, EventSource, NoteExpression, PITCH_NOTE_ID, TimedEvent, pitch_attack_id, pitch_note_id, sort_delivery_with};
use rawdawg_types::{ParamDescriptor, ParamId, ParamMapping, ParamUnit};
use std::cell::{Cell, RefCell};
use std::ffi::{CString, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use vst3::Steinberg::Vst::*;
use vst3::Steinberg::*;
use vst3::{Class, ComRef, ComWrapper, uid};

mod editor;

pub use rawdawg_plugin_api::exported::{URL, VENDOR};
pub use rawdawg_plugin_api::wrap::{WRAP_BYPASS as WRAP_BYPASS_ID, WRAP_MIX as WRAP_MIX_ID};

/// SDK version string reported in class info (the `vst3` bindings track this SDK line).
pub const SDK_VERSION: &str = "VST 3.7.9";
/// Maximum frames per process call we prepare for; larger host blocks are split.
const MAX_FRAMES: usize = 8192;
/// Maximum events accepted per process call (bounded, preallocated): other events and
/// releases, each within its own allowance, and the volume each silent note-on brings, at most
/// one per other event and apart from the host's allowance ([`admit_event`]).
const MAX_EVENTS: usize = 2 * rawdawg_types::limits::MAX_BLOCK_EVENTS + rawdawg_types::limits::RELEASE_ALLOWANCE;
/// Hard cap for host-provided state blobs.
const MAX_STATE_BYTES: usize = 16 * 1024 * 1024;

fn catalogue() -> &'static [ExportedPlugin] {
    static ALL: OnceLock<Vec<ExportedPlugin>> = OnceLock::new();
    ALL.get_or_init(rawdawg_plugin_api::exported_plugins)
}

fn tuid(u: rawdawg_plugin_api::exported::Vst3Uid) -> TUID {
    uid(u.0, u.1, u.2, u.3)
}

/// (processor, controller) class ids of an exported plugin.
pub fn class_ids(plugin: &ExportedPlugin) -> (TUID, TUID) {
    let (p, c) = plugin.vst3_class_ids();
    (tuid(p), tuid(c))
}

/// Every exported plugin in factory order.
pub fn exported_plugins() -> &'static [ExportedPlugin] {
    catalogue()
}

fn copy_cstring(src: &str, dst: &mut [c_char]) {
    let c = CString::new(src).unwrap_or_default();
    let bytes = c.as_bytes_with_nul();
    for (s, d) in bytes.iter().zip(dst.iter_mut()) {
        *d = *s as c_char;
    }
    if bytes.len() > dst.len()
        && let Some(last) = dst.last_mut()
    {
        *last = 0;
    }
}

fn copy_wstring(src: &str, dst: &mut [TChar]) {
    let mut len = 0;
    for (s, d) in src.encode_utf16().zip(dst.iter_mut()) {
        *d = s as TChar;
        len += 1;
    }
    if len < dst.len() {
        dst[len] = 0;
    } else if let Some(last) = dst.last_mut() {
        *last = 0;
    }
}

fn read_wstring(src: *const TChar, max: usize) -> String {
    if src.is_null() {
        return String::new();
    }
    let mut len = 0;
    while len < max && unsafe { *src.add(len) } != 0 {
        len += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(src, len) })
}

fn read_stream(stream: &ComRef<IBStream>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let mut read: int32 = 0;
        let r = unsafe { stream.read(buf.as_mut_ptr() as *mut c_void, buf.len() as int32, &mut read) };
        if r != kResultOk || read <= 0 {
            break;
        }
        out.extend_from_slice(&buf[..read as usize]);
        if out.len() > MAX_STATE_BYTES {
            return None;
        }
        if (read as usize) < buf.len() {
            break;
        }
    }
    Some(out)
}

fn write_stream(stream: &ComRef<IBStream>, bytes: &[u8]) -> bool {
    let mut off = 0usize;
    while off < bytes.len() {
        let chunk = (bytes.len() - off).min(i32::MAX as usize) as int32;
        let mut written: int32 = 0;
        let r = unsafe { stream.write(bytes[off..].as_ptr() as *mut c_void, chunk, &mut written) };
        if r != kResultOk || written <= 0 {
            return false;
        }
        off += written as usize;
    }
    true
}

/// Parameters exposed to the host: visible native descriptors, then the wrapper's.
fn visible_descriptors(plugin: &ExportedPlugin, native: &'static [ParamDescriptor]) -> Vec<&'static ParamDescriptor> {
    native.iter().filter(|d| !d.flags.hidden).chain(wrapper_descriptors(plugin.is_synth(), plugin.has_mix).iter()).collect()
}

fn unit_label(u: ParamUnit) -> &'static str {
    match u {
        ParamUnit::None => "",
        ParamUnit::Percent => "%",
        ParamUnit::Decibel => "dB",
        ParamUnit::Hertz => "Hz",
        ParamUnit::Seconds => "s",
        ParamUnit::Milliseconds => "ms",
        ParamUnit::Semitones => "st",
        ParamUnit::Cents => "ct",
        ParamUnit::Degrees => "°",
        ParamUnit::Ratio => ":1",
        ParamUnit::Bpm => "BPM",
    }
}

/// Audio-thread state of a component (behind a non-blocking mutex).
struct AudioState {
    processor: Box<dyn Processor>,
    wrapper: EffectWrapper,
    events: Vec<TimedEvent>,
    /// Scratch of the events' sort, as large as they can be: sorting allocates nothing on the
    /// audio thread (review 6323958831).
    sort_scratch: Vec<TimedEvent>,
    in_l: Vec<f32>,
    in_r: Vec<f32>,
    sc_l: Vec<f32>,
    sc_r: Vec<f32>,
    out_l: Vec<f32>,
    out_r: Vec<f32>,
    sample_rate: f64,
    max_frames: usize,
    prepared: bool,
    /// Pending state from `setState` while inactive (applied on the next prepare).
    steady_frame: i64,
    /// The last reset the processor took (`Component::resets` then): the skipped blocks' notes
    /// queued before it are ended by it, those after play (review 6426266594's adversarial pass:
    /// judged by the count alone, a block in which a reset was counted but not yet taken dropped
    /// a queued key-up while the processor played on).
    applied_reset: u64,
    /// The transport segments of the chunk being played (preallocated, one).
    segments: Vec<TransportSegment>,
    /// The host's attacks without a note id still open ([`UnnamedAttacks`]).
    unnamed: UnnamedAttacks,
}

/// Attacks without a host note id open at once, at most (`noteId` -1).
const UNNAMED_ATTACKS: usize = 512;

/// The host's attacks without a note id (`noteId` -1) still open, by MIDI channel and key, oldest
/// first, with the id each was given: a silent one (velocity 0) gets an id of its own
/// ([`pitch_attack_id`]), so the volume of 0 the plugin sends with it reaches that voice alone
/// (review 6403223557: under the plain pitch id it reached every voice at the pitch, and muted a
/// held note with an id of its own); an audible one keeps the plain pitch id (a repeated key
/// takes its own voice again, as before). A note-off without an id ends the oldest open attack
/// at its key, under the id that attack was given. Preallocated, bounded; past
/// [`UNNAMED_ATTACKS`] open ones a silent attack keeps the plain pitch id.
struct UnnamedAttacks {
    open: Vec<(u8, u8, u32)>,
    serial: u32,
}

impl UnnamedAttacks {
    /// Off the audio thread: allocates.
    fn new() -> Self {
        Self { open: Vec::with_capacity(UNNAMED_ATTACKS), serial: 0 }
    }

    /// The id of a new attack without a host id on `channel` and `pitch`.
    fn attack(&mut self, channel: u8, pitch: u8, silent: bool) -> u32 {
        if self.open.len() >= UNNAMED_ATTACKS {
            return pitch_note_id(pitch);
        }
        let id = if silent {
            // (at most `UNNAMED_ATTACKS` ids are open: one of the next `UNNAMED_ATTACKS + 1` is free)
            loop {
                // (1..=0xFF_FFFE: the last serial is the release wildcard's, `ANY_ATTACK_SERIAL`)
                self.serial = (self.serial % (rawdawg_types::events::ANY_ATTACK_SERIAL - 1)) + 1;
                let id = pitch_attack_id(pitch, self.serial);
                if !self.open.iter().any(|a| a.2 == id) {
                    break id;
                }
            }
        } else {
            pitch_note_id(pitch)
        };
        self.open.push((channel, pitch, id));
        id
    }

    /// The id a note-off without a host id on `channel` and `pitch` ends: the oldest open attack
    /// there (it leaves the table), or the plain pitch id.
    fn release(&mut self, channel: u8, pitch: u8) -> u32 {
        match self.open.iter().position(|a| a.0 == channel && a.1 == pitch) {
            Some(i) => self.open.remove(i).2,
            None => pitch_note_id(pitch),
        }
    }

    /// Every note ended (a reset, or a block that ended every note).
    fn clear(&mut self) {
        self.open.clear();
    }
}

/// The load and reset a skipped block's event came after ([`Missed`]): `Component::loads` and
/// `Component::resets` when it was queued; and whether it is a flushed value queued in order
/// with them (no event of a block's: it takes none of the allowances).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Epochs {
    load: u64,
    reset: u64,
    flushed: bool,
}

impl Epochs {
    /// The one lifecycle rule for a queued event, for what plays and for the room it takes alike:
    /// a parameter value queued before load `load` is superseded by it; a note queued before the
    /// reset numbered `ended` was ended by it.
    fn live(self, kind: &EventKind, load: u64, ended: u64) -> bool {
        if matches!(kind, EventKind::Param { .. }) { self.load == load } else { self.reset >= ended }
    }
}

/// Flushed values the skipped blocks' list holds in order with their events, a parameter: past
/// that many, a further flushed value waits for the block that plays, which then ends every note.
const FLUSHES_A_PARAMETER: usize = 4;

/// The host's events of blocks that collided with a state operation (the audio state was
/// locked), for the next block that plays: a key-up there must not be lost (review 6405504064:
/// a state load that kept a held key's arpeggio dropped its release). Each counts against that
/// block's allowances (a flushed value queued with them has room of its own); past them, the
/// block ends every note. What a load or a reset superseded leaves the list, and its room, by
/// one rule ([`Epochs::live`]) at the next skipped block and at the block that plays. Only `process` touches it (its
/// lock is never contended, and never waited for): a state load or a reset on another thread
/// leaves it to the next block, which drops what they superseded by its stamp (review
/// 6426266594: a load filtering it under its lock let a block play before the key-up it held).
struct Missed {
    /// In the order they play: each skipped block's sorted on its own, then set at frame 0.
    events: Vec<TimedEvent>,
    /// Each event's [`Epochs`]: a parameter value queued before the last load is superseded by
    /// it, a note queued before the last reset ended by it.
    stamps: Vec<Epochs>,
    /// Scratch of the sort (preallocated).
    scratch: Vec<TimedEvent>,
    /// The allowances the events take (as the block that plays them would count them), and the
    /// flushed values queued with them, of `flush_room` places.
    others: usize,
    releases: usize,
    flushes: usize,
    flush_room: usize,
    /// A skipped block had to end every note, after the reset numbered so.
    over: Option<u64>,
}

impl Missed {
    fn clear(&mut self) {
        self.events.clear();
        self.stamps.clear();
        (self.others, self.releases, self.flushes, self.over) = (0, 0, 0, None);
    }

    /// Take out what load `load` and the reset numbered `ended` superseded ([`Epochs::live`]):
    /// it no longer plays, so it no longer takes room. In place, no allocation.
    fn retire(&mut self, load: u64, ended: u64) {
        let mut kept = 0;
        (self.others, self.releases, self.flushes) = (0, 0, 0);
        for i in 0..self.events.len() {
            let (e, s) = (self.events[i], self.stamps[i]);
            if s.live(&e.kind, load, ended) {
                self.events[kept] = e;
                self.stamps[kept] = s;
                kept += 1;
                self.count(&e.kind, s);
            }
        }
        self.events.truncate(kept);
        self.stamps.truncate(kept);
        self.over = self.over.filter(|&r| r >= ended);
    }

    fn count(&mut self, kind: &EventKind, s: Epochs) {
        if s.flushed {
            self.flushes += 1;
        } else if matches!(kind, EventKind::NoteOff { .. }) {
            self.releases += 1;
        } else {
            self.others += 1;
        }
    }
}

/// The parameter values the host was answered for and no block has played yet, one current value
/// a parameter (the effect wrapper's bypass and mix included): those flushed with no samples (a
/// call with no buffers), and those of blocks skipped since (reviews 6421392492, 6421546961,
/// 6426295402). A flushed value waits here for the next block (it takes no block's event
/// allowance and outlasts a reset); one queued in order with a skipped block's events
/// ([`Missed`]) is marked `QUEUED`, and the next block takes it from there. A state save reads
/// them all, at one moment ([`Self::snapshot`]), and changes nothing. Each value carries the
/// load it came after (`Component::loads`): one older than the last load is no value. One atomic
/// place a parameter, no lock: only the processing thread writes them, and a save that read
/// while it wrote reads again (a sequence count); none waits on another or fails.
struct Flushed {
    ids: Vec<u32>,
    /// `PRESENT` with the value's bits, `QUEUED` and the load's tag ([`load_tag`]), or 0.
    values: Vec<AtomicU64>,
    /// Writes begun and writes ended: a save's reading is whole when no write began or ended
    /// meanwhile.
    begun: AtomicU64,
    ended: AtomicU64,
}

const PRESENT: u64 = 1 << 32;
const QUEUED: u64 = 1 << 33;
const TAG_SHIFT: u32 = 34;

/// The bits of a pending value that tell the load it came after.
fn load_tag(load: u64) -> u64 {
    (load & ((1 << (64 - TAG_SHIFT)) - 1)) << TAG_SHIFT
}

impl Flushed {
    fn new(ids: Vec<u32>) -> Self {
        let values = ids.iter().map(|_| AtomicU64::new(0)).collect();
        Self { ids, values, begun: AtomicU64::new(0), ended: AtomicU64::new(0) }
    }
    fn slot(&self, id: u32) -> Option<&AtomicU64> {
        self.ids.iter().position(|i| *i == id).map(|i| &self.values[i])
    }
    /// One write of the processing thread's (a save reading meanwhile reads again).
    fn write<R>(&self, f: impl FnOnce() -> R) -> R {
        self.begun.fetch_add(1, Ordering::SeqCst);
        let r = f();
        self.ended.fetch_add(1, Ordering::SeqCst);
        r
    }
    /// Keep `value` as `id`'s current value, after load `load`: flushed (`queued`: false), or
    /// queued with a skipped block's events. An id the plugin does not have is no parameter.
    fn set(&self, id: u32, value: f32, load: u64, queued: bool) {
        if let Some(s) = self.slot(id) {
            let q = if queued { QUEUED } else { 0 };
            s.store(PRESENT | q | load_tag(load) | u64::from(value.to_bits()), Ordering::SeqCst);
        }
    }
    /// The flushed values of load `load` not queued yet, in parameter order: `f` queues each it
    /// has room for (then marked so).
    fn queue_flushed(&self, load: u64, mut f: impl FnMut(u32, f32) -> bool) {
        for (i, s) in self.values.iter().enumerate() {
            let x = s.load(Ordering::SeqCst);
            if x & PRESENT != 0 && x & QUEUED == 0 && x & !((1 << TAG_SHIFT) - 1) == load_tag(load) && f(self.ids[i], f32::from_bits(x as u32)) {
                s.store(x | QUEUED, Ordering::SeqCst);
            }
        }
    }
    /// Take every value: `f` gets each flushed one of load `load` not queued (a queued one is
    /// taken with the queue, an older load's is none).
    fn drain(&self, load: u64, mut f: impl FnMut(u32, f32)) {
        for (i, s) in self.values.iter().enumerate() {
            let x = s.swap(0, Ordering::SeqCst);
            if x & PRESENT != 0 && x & QUEUED == 0 && x & !((1 << TAG_SHIFT) - 1) == load_tag(load) {
                f(self.ids[i], f32::from_bits(x as u32));
            }
        }
    }
    /// Every value of load `load`, at one moment, into `out`, left in place. Not on the audio
    /// thread: it reads again while the processing thread writes.
    fn snapshot(&self, load: u64, out: &mut Vec<(u32, f32)>) {
        loop {
            let ended = self.ended.load(Ordering::SeqCst);
            if self.begun.load(Ordering::SeqCst) == ended {
                out.clear();
                for (i, s) in self.values.iter().enumerate() {
                    let x = s.load(Ordering::SeqCst);
                    if x & PRESENT != 0 && x & !((1 << TAG_SHIFT) - 1) == load_tag(load) {
                        out.push((self.ids[i], f32::from_bits(x as u32)));
                    }
                }
                if self.begun.load(Ordering::SeqCst) == ended {
                    return;
                }
            }
            std::thread::yield_now();
        }
    }
}

/// Audio component + processor for one exported plugin.
pub struct Component {
    plugin: &'static ExportedPlugin,
    audio: Mutex<AudioState>,
    /// Events of skipped blocks ([`Missed`]).
    missed: Mutex<Missed>,
    /// Parameter values answered for and not played yet ([`Flushed`]).
    flushed: Flushed,
    /// States loaded: counted under the audio lock, with the processor's swap, so a block plays
    /// either before a load or after it, with the values of its side ([`Epochs`]).
    loads: AtomicU64,
    /// Resets (processing switched off, deactivation): counted before the processor resets, so
    /// the notes of blocks skipped before it are ended with it ([`Epochs`]).
    resets: AtomicU64,
    /// The last reset that ends the skipped blocks' notes queued before it for certain: taken by
    /// the processor, or due before the next block plays (`reset_due`). A reset counted and not
    /// yet either ends nothing: a block may still play before it.
    resets_ending: AtomicU64,
    latency: AtomicU32,
    active: AtomicBool,
    processing: AtomicBool,
    /// Processing was switched off while a state operation held the audio state: the next block
    /// resets the processor first.
    reset_due: AtomicBool,
    /// Mix target as f32 bits (shared with state save while active).
    mix_bits: AtomicU32,
    bypass: AtomicBool,
    /// Blocks skipped because a state operation held the audio state.
    skipped_blocks: AtomicU64,
}

impl Class for Component {
    type Interfaces = (IComponent, IAudioProcessor, IProcessContextRequirements);
}

impl Component {
    pub fn new(plugin: &'static ExportedPlugin) -> Result<Self, String> {
        let mut processor = plugin.make()?;
        let _ = processor.prepare(&PrepareSpec::new(48_000.0, 512, BusLayout::Stereo));
        let latency = processor.latency_frames();
        // (a value for each parameter, the wrapper's two included)
        let ids: Vec<u32> = processor.descriptors().iter().map(|d| d.id.0).chain([WRAP_BYPASS, WRAP_MIX]).collect();
        let params = ids.len();
        let flush_room = FLUSHES_A_PARAMETER * params;
        // a block's events, an All Notes Off, the values flushed since and those queued in order
        let room = MAX_EVENTS + 1 + params + flush_room;
        let state = AudioState {
            processor,
            wrapper: EffectWrapper::new(plugin.has_mix),
            events: Vec::with_capacity(room),
            sort_scratch: Vec::with_capacity(room),
            unnamed: UnnamedAttacks::new(),
            in_l: Vec::new(),
            in_r: Vec::new(),
            sc_l: Vec::new(),
            sc_r: Vec::new(),
            out_l: Vec::new(),
            out_r: Vec::new(),
            sample_rate: 48_000.0,
            max_frames: 512,
            prepared: false,
            steady_frame: 0,
            applied_reset: 0,
            segments: Vec::with_capacity(1),
        };
        Ok(Self {
            plugin,
            audio: Mutex::new(state),
            missed: Mutex::new(Missed {
                events: Vec::with_capacity(room),
                stamps: Vec::with_capacity(room),
                scratch: Vec::with_capacity(room),
                others: 0,
                releases: 0,
                flushes: 0,
                flush_room,
                over: None,
            }),
            flushed: Flushed::new(ids),
            loads: AtomicU64::new(0),
            resets: AtomicU64::new(0),
            resets_ending: AtomicU64::new(0),
            latency: AtomicU32::new(latency),
            active: AtomicBool::new(false),
            processing: AtomicBool::new(false),
            reset_due: AtomicBool::new(false),
            mix_bits: AtomicU32::new(1.0f32.to_bits()),
            bypass: AtomicBool::new(false),
            skipped_blocks: AtomicU64::new(0),
        })
    }

    pub fn skipped_blocks(&self) -> u64 {
        self.skipped_blocks.load(Ordering::Relaxed)
    }

    fn mix(&self) -> f32 {
        f32::from_bits(self.mix_bits.load(Ordering::Relaxed))
    }

    /// Silence every voice and tail; the parameters keep their values. Allocates nothing.
    fn reset_processor(&self, st: &mut AudioState) {
        // (the resets counted so far are taken now)
        st.applied_reset = self.resets.load(Ordering::SeqCst);
        self.resets_ending.fetch_max(st.applied_reset, Ordering::SeqCst);
        st.processor.reset();
        st.wrapper.reset(self.mix());
        st.unnamed.clear();
    }

    fn audio_bus_count(&self, dir: BusDirection) -> i32 {
        if dir as BusDirections == BusDirections_::kInput { if self.plugin.is_synth() { 0 } else { 1 + i32::from(self.plugin.has_sidechain) } } else { 1 }
    }

    /// Translate the host's events and parameter queues into sorted [`TimedEvent`]s: first those
    /// of blocks skipped since the last one played ([`Missed`]), at its start in the order they
    /// played, then its own (review 6405732212: sorted together, a parameter at this block's
    /// start went before a note of a skipped block).
    fn collect_events(&self, pd: &ProcessData, st: &mut AudioState, frames: u32) {
        st.events.clear();
        let (mut others, mut releases, mut over) = (0usize, 0usize, false);
        // (under the audio lock: no load counts meanwhile)
        let load = self.loads.load(Ordering::SeqCst);
        // (only the audio thread takes it, so it is free)
        if let Ok(mut m) = self.missed.try_lock()
            && (!m.events.is_empty() || m.over.is_some())
        {
            // a value older than the last load is superseded by it; a note older than the last
            // reset the processor took was ended by it (review 6426266594); the rest in order,
            // first
            // (the flushed values among them take no allowance of the block's)
            m.retire(load, st.applied_reset);
            st.events.extend_from_slice(&m.events);
            (others, releases) = (m.others, m.releases);
            over = m.over.is_some();
            m.clear();
        }
        // then the values flushed since (no allowance of the block's: they are no events of it)
        self.flushed.write(|| {
            self.flushed.drain(load, |id, value| st.events.push(TimedEvent::new(0, EventSource::Host, 0, EventKind::Param { id: ParamId(id), value })));
        });
        let missed = st.events.len();
        over |= read_host_events(pd, frames, &mut st.events, &mut others, &mut releases);
        // in time, keeping the host's order within a frame (parameter values first): a mono
        // patch lets the notes of a frame go in the order they come, not by key
        sort_delivery_with(&mut st.events[missed..], &mut st.sort_scratch);
        // then, in that order, the notes without a host id resolved and the silent ones expanded,
        // through the scratch (as large as the list can grow: no allocation)
        resolve_notes(&st.events, &mut st.unnamed, &mut st.sort_scratch);
        std::mem::swap(&mut st.events, &mut st.sort_scratch);
        if over {
            // its own room past `MAX_EVENTS`: always taken, and last, after every event of the
            // final frame (an attack there would otherwise outlive it)
            st.events.push(TimedEvent::new(frames.saturating_sub(1), EventSource::Host, 0, EventKind::AllNotesOff { source: None }));
            st.unnamed.clear();
        }
    }

    /// Load a state (`setState`). The synth's processor is made and prepared here, off the lock,
    /// and the lock is held only to swap it in, between two blocks. It goes on from silence with the keys
    /// the player holds (`keep_playing_from`), as the engine and the CLAP plugin do: a held key's
    /// release that comes later reaches it (review 6405504064).
    fn load_bytes(&self, bytes: Vec<u8>) -> tresult {
        // Values answered for before a state loads are older than it: they go (review
        // 6421546961's adversarial pass), the queued notes stay, in order. The load is counted
        // under the audio lock, with the swap, and only once the state was taken: a rejected one
        // changes nothing, the values waiting included (review 6426266594). The skipped blocks'
        // list is not touched here: the next block drops the older values from it by their
        // stamps, so no block plays while the list is held (review 6426266594)
        let commit = || {
            self.loads.fetch_add(1, Ordering::SeqCst);
        };
        let parsed = if self.plugin.is_synth() {
            rawdawg_plugin_api::wrap::ParsedState { processor: bytes, bypass: None, mix: None }
        } else {
            match parse_state(self.plugin.native_type_id, &bytes) {
                Ok(p) => p,
                Err(_) => return kResultFalse,
            }
        };
        if !self.plugin.is_synth() {
            // an effect takes the state where it runs: its latency and the wrapper's dry and
            // bypass delay stay those of its activation, as the host was told (a prepared
            // replacement could change its latency with no `restartComponent`, review
            // 6405732212). It holds no keys. The state is tried on a copy first: one the effect
            // refuses leaves the one that runs as it was
            let Ok(mut probe) = self.plugin.make() else { return kResultFalse };
            if probe.load_state(&parsed.processor).is_err() {
                return kResultFalse;
            }
            drop(probe);
            let Ok(mut st) = self.audio.lock() else { return kResultFalse };
            if st.processor.load_state(&parsed.processor).is_err() {
                return kResultFalse;
            }
            commit();
            if let Some(b) = parsed.bypass {
                self.bypass.store(b, Ordering::Relaxed);
                st.wrapper.bypass = b;
            }
            if let Some(m) = parsed.mix {
                self.mix_bits.store(m.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
                st.wrapper.set_mix(m);
            }
            return kResultOk;
        }
        let spec = |st: &AudioState| st.prepared.then(|| PrepareSpec::new(st.sample_rate, st.max_frames, BusLayout::Stereo));
        let Some(wanted) = self.audio.lock().ok().map(|st| spec(&st)) else { return kResultFalse };
        let Ok(mut next) = self.plugin.make() else { return kResultFalse };
        if next.load_state(&parsed.processor).is_err() || wanted.as_ref().is_some_and(|w| next.prepare(w).is_err()) {
            return kResultFalse;
        }
        let Ok(mut guard) = self.audio.lock() else { return kResultFalse };
        let st = &mut *guard;
        let now = spec(st);
        if now != wanted
            && let Some(w) = &now
            && next.prepare(w).is_err()
        {
            // (the host changed the setup meanwhile: rare, prepared under the lock)
            return kResultFalse;
        }
        std::mem::swap(&mut st.processor, &mut next);
        commit();
        if now.is_some() {
            st.processor.keep_playing_from(next.as_mut());
            self.latency.store(st.processor.latency_frames(), Ordering::Relaxed);
        }
        if let Some(b) = parsed.bypass {
            self.bypass.store(b, Ordering::Relaxed);
            st.wrapper.bypass = b;
        }
        if let Some(m) = parsed.mix {
            self.mix_bits.store(m.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
            st.wrapper.set_mix(m);
        }
        drop(guard);
        // (the processor it replaced is freed here, on the host's thread)
        drop(next);
        kResultOk
    }

    /// A block that collided with a state operation: its events wait for the next one played.
    /// The state `getState` saves: the processor's, with the values answered for since its last
    /// block (flushed, or in skipped blocks) applied to a copy, never to the processor that
    /// sounds (whose queued notes and writes keep their order, review 6421546961). Under the
    /// audio lock, which no block holds meanwhile: the processor, the wrapper's values and the
    /// values waiting are read at one moment, and a block locked out keeps its events in the
    /// skipped blocks' list, which this does not touch (the adversarial pass on review
    /// 6421546961, review 6426295402). Changes nothing. Main thread.
    fn state_bytes(&self) -> Option<Vec<u8>> {
        let mut pending: Vec<(u32, f32)> = Vec::with_capacity(self.flushed.ids.len());
        // one boundary: the processor, the wrapper's values (a block sets them under the lock)
        // and the values waiting, read together (review 6426295402)
        let (raw, mut bypass, mut mix) = {
            let st = self.audio.lock().ok()?;
            self.flushed.snapshot(self.loads.load(Ordering::SeqCst), &mut pending);
            (st.processor.save_state(), self.bypass.load(Ordering::Relaxed), self.mix())
        };
        let raw = if pending.iter().any(|(id, _)| *id != WRAP_BYPASS && *id != WRAP_MIX) {
            let mut copy = self.plugin.make().ok()?;
            copy.load_state(&raw).ok()?;
            for &(id, value) in &pending {
                copy.set_param(ParamId(id), value);
            }
            copy.save_state()
        } else {
            raw
        };
        for &(id, value) in &pending {
            match id {
                WRAP_BYPASS => bypass = value >= 0.5,
                WRAP_MIX => mix = value,
                _ => {}
            }
        }
        if self.plugin.is_synth() { Some(raw) } else { save_envelope(self.plugin.native_type_id, &raw, bypass, mix).ok() }
    }

    /// A call with no samples: its parameters' last values kept ([`Flushed`]), its other events
    /// with the skipped blocks'.
    fn keep_flushed(&self, pd: &ProcessData) {
        if let Some(changes) = unsafe { ComRef::from_raw(pd.inputParameterChanges) } {
            let load = self.loads.load(Ordering::SeqCst);
            let n = unsafe { changes.getParameterCount() }.clamp(0, rawdawg_types::limits::MAX_INSPECTED_EVENTS as i32);
            self.flushed.write(|| {
                for i in 0..n {
                    let Some(q) = (unsafe { ComRef::from_raw(changes.getParameterData(i)) }) else { continue };
                    let id = unsafe { q.getParameterId() };
                    let points = unsafe { q.getPointCount() };
                    let (mut off, mut v) = (0, 0.0);
                    // (the last point: the value the parameter is left at)
                    if points > 0 && unsafe { q.getPoint(points - 1, &mut off, &mut v) } == kResultTrue && v.is_finite() {
                        self.flushed.set(id, (v as f32).clamp(0.0, 1.0), load, false);
                    }
                }
            });
        }
        if unsafe { ComRef::from_raw(pd.inputEvents) }.is_some_and(|l| unsafe { l.getEventCount() } > 0) {
            let mut events_only = *pd;
            events_only.inputParameterChanges = std::ptr::null_mut();
            self.keep_missed(&events_only, 1);
        }
    }

    /// A reset: counted before the processor takes it, so the block after it ends the skipped
    /// blocks' notes queued before it, by the reset the processor took (their
    /// parameter values stay, and outlast it as flushed ones do: the adversarial pass on review
    /// 6421546961), without taking the skipped blocks' list from a block that plays them (review
    /// 6426266594). No allocation, no lock (a host may reset on its processing thread).
    fn count_reset(&self) {
        self.resets.fetch_add(1, Ordering::SeqCst);
    }

    /// A block that collided with a state operation: its events wait for the next one played,
    /// stamped with the load and reset they came after; its parameter values wait with the
    /// flushed ones too, for a save to see (review 6426295402: moved out of reach of a save, an
    /// acknowledged flush left the next save until audio played it).
    fn keep_missed(&self, pd: &ProcessData, frames: u32) {
        if let Ok(mut guard) = self.missed.try_lock() {
            let m = &mut *guard;
            let stamp = Epochs { load: self.loads.load(Ordering::SeqCst), reset: self.resets.load(Ordering::SeqCst), flushed: false };
            // what a load or a reset since superseded takes no room: the rule that drops it from
            // the block that plays (`collect_events`), by the resets certain to have ended it
            m.retire(stamp.load, self.resets_ending.load(Ordering::SeqCst));
            self.flushed.write(|| {
                // values flushed before this block go before its events, in order, in room of
                // their own (they take none of the allowances: a key-up after them still comes
                // after them, and a later block's attack keeps its place). Past that room they
                // wait for the block that plays, which ends every note
                let flushed = Epochs { flushed: true, ..stamp };
                let mut full = false;
                self.flushed.queue_flushed(stamp.load, |id, value| {
                    let room = m.flushes < m.flush_room && m.events.len() < m.events.capacity();
                    if room {
                        m.events.push(TimedEvent::new(0, EventSource::Host, 0, EventKind::Param { id: ParamId(id), value }));
                        m.stamps.push(flushed);
                        m.flushes += 1;
                    }
                    full |= !room;
                    room
                });
                if full {
                    m.over = Some(stamp.reset);
                }
                let (mut others, mut releases) = (m.others, m.releases);
                let from = m.events.len();
                if read_host_events(pd, frames, &mut m.events, &mut others, &mut releases) {
                    m.over = Some(stamp.reset);
                }
                (m.others, m.releases) = (others, releases);
                // in the order the block plays them, after the blocks skipped before it: then at
                // the start of the block that plays them
                sort_delivery_with(&mut m.events[from..], &mut m.scratch);
                for e in &mut m.events[from..] {
                    e.frame = 0;
                    if let EventKind::Param { id, value } = e.kind {
                        self.flushed.set(id.0, value, stamp.load, true);
                    }
                }
            });
            // (within capacity: no allocation)
            m.stamps.resize(m.events.len(), stamp);
        }
    }
}

/// Read the host's events and parameter queues of a block into `out`, unsorted, each within the
/// allowances `others` and `releases` count. Returns whether the block must end every note
/// instead of a release it could not take.
fn read_host_events(pd: &ProcessData, frames: u32, out: &mut Vec<TimedEvent>, others: &mut usize, releases: &mut usize) -> bool {
    let clamp_t = |t: i32| (t.max(0) as u32).min(frames.saturating_sub(1));
    // a bounded look at the host's lists (events, parameter queues and their points): past
    // `MAX_INSPECTED_EVENTS` the rest is not read, and the block ends every note instead (a
    // release there would be missed), review 6322210675
    let mut budget = rawdawg_types::limits::MAX_INSPECTED_EVENTS;
    let mut over = false;
    if let Some(list) = unsafe { ComRef::from_raw(pd.inputEvents) } {
        let n = unsafe { list.getEventCount() };
        for i in 0..n.max(0) {
            if budget == 0 {
                over = true;
                break;
            }
            budget -= 1;
            let mut e: Event = unsafe { std::mem::zeroed() };
            if unsafe { list.getEvent(i, &mut e) } != kResultOk {
                continue;
            }
            // one reading of the event, for admission and delivery alike: a release with no
            // room ends every note at the end of the block instead
            if !admit_event(&e, clamp_t(e.sampleOffset), others, releases, out) {
                over = true;
            }
        }
    }
    if let Some(changes) = unsafe { ComRef::from_raw(pd.inputParameterChanges) } {
        let n = unsafe { changes.getParameterCount() };
        'queues: for i in 0..n.max(0) {
            if budget == 0 {
                over = true;
                break;
            }
            budget -= 1;
            let Some(q) = (unsafe { ComRef::from_raw(changes.getParameterData(i)) }) else { continue };
            let id = unsafe { q.getParameterId() };
            let points = unsafe { q.getPointCount() };
            for p in 0..points.max(0) {
                if *others >= rawdawg_types::limits::MAX_BLOCK_EVENTS {
                    // parameter points past the allowance are dropped unread
                    continue 'queues;
                }
                if budget == 0 {
                    over = true;
                    break 'queues;
                }
                budget -= 1;
                let mut off = 0;
                let mut v = 0.0;
                if unsafe { q.getPoint(p, &mut off, &mut v) } == kResultTrue && v.is_finite() {
                    *others += 1;
                    out.push(TimedEvent::new(clamp_t(off), EventSource::Host, 0, EventKind::Param { id: ParamId(id), value: (v as f32).clamp(0.0, 1.0) }));
                }
            }
        }
    }
    over
}

impl Component {
    /// The host's transport at the block's start, and where the song position goes from there
    /// (nowhere while stopped or where the host reports no position). VST3 tells one position and
    /// tempo a block, so a loop wrap inside one is followed from the next block on.
    fn transport(&self, pd: &ProcessData, st: &AudioState) -> (TransportView<'static>, Option<TransportSegment>) {
        let mut segment = None;
        let mut t = TransportView::stopped(st.sample_rate);
        t.block_start_frame = st.steady_frame;
        if let Some(ctx) = unsafe { pd.processContext.as_ref() } {
            let s = ctx.state;
            // the binding's enum constants are `i32` on MSVC and `u32` elsewhere
            use ProcessContext_::StatesAndFlags_ as F;
            t.playing = s & F::kPlaying as u32 != 0;
            if s & F::kTempoValid as u32 != 0 && ctx.tempo.is_finite() && ctx.tempo > 0.0 {
                t.tempo_bpm = ctx.tempo.clamp(1.0, 999.0);
            }
            if s & F::kProjectTimeMusicValid as u32 != 0 && ctx.projectTimeMusic.is_finite() {
                t.position_quarters = ctx.projectTimeMusic.max(0.0);
                // (negative in a pre-roll: the position itself, not clamped)
                segment = t.playing.then_some(TransportSegment::moving(0, ctx.projectTimeMusic, t.tempo_bpm));
            }
            if s & F::kTimeSigValid as u32 != 0 && ctx.timeSigNumerator > 0 && ctx.timeSigDenominator > 0 {
                t.meter_numerator = ctx.timeSigNumerator.min(32) as u8;
                t.meter_denominator = ctx.timeSigDenominator.min(32) as u8;
            }
            if ctx.projectTimeSamples >= 0 {
                t.block_start_frame = ctx.projectTimeSamples;
            }
        }
        (t, segment)
    }
}

impl IPluginBaseTrait for Component {
    unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
        kResultOk
    }
    unsafe fn terminate(&self) -> tresult {
        kResultOk
    }
}

impl IComponentTrait for Component {
    unsafe fn getControllerClassId(&self, class_id: *mut TUID) -> tresult {
        unsafe { *class_id = class_ids(self.plugin).1 };
        kResultOk
    }
    unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
        kResultOk
    }
    unsafe fn getBusCount(&self, media_type: MediaType, dir: BusDirection) -> i32 {
        match media_type as MediaTypes {
            MediaTypes_::kAudio => self.audio_bus_count(dir),
            MediaTypes_::kEvent if self.plugin.is_synth() && dir as BusDirections == BusDirections_::kInput => 1,
            _ => 0,
        }
    }
    unsafe fn getBusInfo(&self, media_type: MediaType, dir: BusDirection, index: i32, bus: *mut BusInfo) -> tresult {
        if index < 0 || index >= unsafe { self.getBusCount(media_type, dir) } {
            return kInvalidArgument;
        }
        let bus = unsafe { &mut *bus };
        bus.mediaType = media_type;
        bus.direction = dir;
        bus.flags = BusInfo_::BusFlags_::kDefaultActive as uint32;
        if media_type as MediaTypes == MediaTypes_::kEvent {
            bus.channelCount = 16;
            copy_wstring("Notes", &mut bus.name);
            bus.busType = BusTypes_::kMain as BusType;
            return kResultOk;
        }
        bus.channelCount = 2;
        let is_input = dir as BusDirections == BusDirections_::kInput;
        if is_input && index == 1 {
            copy_wstring("Sidechain", &mut bus.name);
            bus.busType = BusTypes_::kAux as BusType;
            bus.flags = 0;
        } else {
            copy_wstring(if is_input { "Input" } else { "Output" }, &mut bus.name);
            bus.busType = BusTypes_::kMain as BusType;
        }
        kResultOk
    }
    unsafe fn getRoutingInfo(&self, _i: *mut RoutingInfo, _o: *mut RoutingInfo) -> tresult {
        kNotImplemented
    }
    unsafe fn activateBus(&self, _m: MediaType, _d: BusDirection, _i: i32, _s: TBool) -> tresult {
        kResultOk
    }
    unsafe fn setActive(&self, state: TBool) -> tresult {
        let on = state != 0;
        if on {
            let Ok(mut guard) = self.audio.lock() else { return kResultFalse };
            let st = &mut *guard;
            let spec = PrepareSpec::new(st.sample_rate, st.max_frames, BusLayout::Stereo);
            if st.processor.prepare(&spec).is_err() {
                return kResultFalse;
            }
            let latency = st.processor.latency_frames();
            self.latency.store(latency, Ordering::Relaxed);
            let n = st.max_frames;
            for b in [&mut st.in_l, &mut st.in_r, &mut st.sc_l, &mut st.sc_r, &mut st.out_l, &mut st.out_r] {
                b.clear();
                b.resize(n, 0.0);
            }
            if !self.plugin.is_synth() {
                let (mix, sr) = (self.mix(), st.sample_rate);
                st.wrapper.prepare(latency, sr, mix);
                st.wrapper.bypass = self.bypass.load(Ordering::Relaxed);
            }
            st.prepared = true;
        } else {
            self.count_reset();
            if let Ok(mut st) = self.audio.lock() {
                st.processor.reset();
                st.unnamed.clear();
                st.prepared = false;
                st.applied_reset = self.resets.load(Ordering::SeqCst);
                self.resets_ending.fetch_max(st.applied_reset, Ordering::SeqCst);
            }
        }
        self.active.store(on, Ordering::Relaxed);
        kResultOk
    }
    unsafe fn setState(&self, state: *mut IBStream) -> tresult {
        let Some(stream) = (unsafe { ComRef::from_raw(state) }) else { return kInvalidArgument };
        let Some(bytes) = read_stream(&stream) else { return kResultFalse };
        self.load_bytes(bytes)
    }
    unsafe fn getState(&self, state: *mut IBStream) -> tresult {
        let Some(stream) = (unsafe { ComRef::from_raw(state) }) else { return kInvalidArgument };
        let Some(bytes) = self.state_bytes() else { return kResultFalse };
        if write_stream(&stream, &bytes) { kResultOk } else { kResultFalse }
    }
}

impl IAudioProcessorTrait for Component {
    unsafe fn setBusArrangements(&self, inputs: *mut SpeakerArrangement, num_ins: i32, outputs: *mut SpeakerArrangement, num_outs: i32) -> tresult {
        let want_ins = self.audio_bus_count(BusDirections_::kInput as BusDirection);
        if num_ins != want_ins || num_outs != 1 {
            return kResultFalse;
        }
        for i in 0..num_ins as usize {
            if unsafe { *inputs.add(i) } != SpeakerArr::kStereo {
                return kResultFalse;
            }
        }
        if unsafe { *outputs } != SpeakerArr::kStereo {
            return kResultFalse;
        }
        kResultTrue
    }
    unsafe fn getBusArrangement(&self, dir: BusDirection, index: i32, arr: *mut SpeakerArrangement) -> tresult {
        if index < 0 || index >= self.audio_bus_count(dir) {
            return kInvalidArgument;
        }
        unsafe { *arr = SpeakerArr::kStereo };
        kResultOk
    }
    unsafe fn canProcessSampleSize(&self, symbolic_sample_size: i32) -> tresult {
        if symbolic_sample_size as SymbolicSampleSizes == SymbolicSampleSizes_::kSample32 { kResultOk } else { kNotImplemented }
    }
    unsafe fn getLatencySamples(&self) -> u32 {
        self.latency.load(Ordering::Relaxed)
    }
    unsafe fn setupProcessing(&self, setup: *mut ProcessSetup) -> tresult {
        let setup = unsafe { &*setup };
        if setup.symbolicSampleSize as SymbolicSampleSizes != SymbolicSampleSizes_::kSample32 {
            return kResultFalse;
        }
        let spec = PrepareSpec::new(setup.sampleRate, (setup.maxSamplesPerBlock.max(1) as usize).min(MAX_FRAMES), BusLayout::Stereo);
        if !spec.is_valid() {
            return kResultFalse;
        }
        let Ok(mut st) = self.audio.lock() else { return kResultFalse };
        st.sample_rate = spec.sample_rate;
        st.max_frames = spec.max_frames;
        st.prepared = false;
        kResultOk
    }
    unsafe fn setProcessing(&self, state: TBool) -> tresult {
        self.processing.store(state != 0, Ordering::Relaxed);
        if state == 0 {
            // the notes skipped blocks left end with the reset: none of them plays after it
            self.count_reset();
            // a host may call this on its processing thread (rawDAWg does at a panic): never wait
            // for a state operation there
            match self.audio.try_lock() {
                Ok(mut st) => self.reset_processor(&mut st),
                Err(_) => {
                    // the next block takes it before it plays anything: the notes queued
                    // before it are ended now
                    self.reset_due.store(true, Ordering::Release);
                    self.resets_ending.fetch_max(self.resets.load(Ordering::SeqCst), Ordering::SeqCst);
                }
            }
        }
        kResultOk
    }
    unsafe fn process(&self, data: *mut ProcessData) -> tresult {
        let pd = unsafe { &*data };
        if pd.numSamples <= 0 {
            // a call with no samples flushes parameters (VST3 allows it, with no buffers): their
            // last values are kept, one a parameter, for the start of the next block (reviews
            // 6421392492, 6421546961: they were dropped, Arp On with them), and its other
            // events with the skipped blocks'
            self.keep_flushed(pd);
            return kResultOk;
        }
        let total = pd.numSamples as usize;
        let outputs = if pd.numOutputs >= 1 && !pd.outputs.is_null() { Some(unsafe { &*pd.outputs }) } else { None };
        let main_in = if pd.numInputs >= 1 && !pd.inputs.is_null() { Some(unsafe { &*pd.inputs }) } else { None };
        let sc_in = if self.plugin.has_sidechain && pd.numInputs >= 2 && !pd.inputs.is_null() { Some(unsafe { &*pd.inputs.add(1) }) } else { None };
        let chan = |bus: &AudioBusBuffers, c: usize| -> Option<*mut f32> {
            if (c as i32) < bus.numChannels {
                let p = unsafe { *bus.__field0.channelBuffers32.add(c) };
                if p.is_null() { None } else { Some(p) }
            } else {
                None
            }
        };
        let (Some(out_bus), Some(o0)) = (outputs, outputs.and_then(|b| chan(b, 0))) else { return kResultOk };
        let o1 = chan(out_bus, 1);
        let in0 = main_in.and_then(|b| chan(b, 0));
        let in1 = main_in.and_then(|b| chan(b, 1)).or(in0);
        // Never block the audio thread: a colliding main-thread state call wins and this
        // block passes the input through (counted); its events play in the next block
        let Ok(mut st) = self.audio.try_lock() else {
            self.skipped_blocks.fetch_add(1, Ordering::Relaxed);
            self.keep_missed(pd, total as u32);
            let ol = unsafe { std::slice::from_raw_parts_mut(o0, total) };
            match in0 {
                Some(i) if !std::ptr::eq(i, o0) => ol.copy_from_slice(unsafe { std::slice::from_raw_parts(i, total) }),
                Some(_) => {}
                None => ol.fill(0.0),
            }
            if let Some(o1) = o1 {
                let or = unsafe { std::slice::from_raw_parts_mut(o1, total) };
                match in1 {
                    Some(i) if !std::ptr::eq(i, o1) => or.copy_from_slice(unsafe { std::slice::from_raw_parts(i, total) }),
                    Some(_) => {}
                    None => or.fill(0.0),
                }
            }
            return kResultOk;
        };
        let st = &mut *st;
        if self.reset_due.swap(false, Ordering::AcqRel) {
            self.reset_processor(st);
        }
        if !st.prepared {
            // the host skipped setActive(true): prepare lazily (allocates once, off the hot path)
            let spec = PrepareSpec::new(st.sample_rate, st.max_frames, BusLayout::Stereo);
            if st.processor.prepare(&spec).is_err() {
                return kResultFalse;
            }
            let latency = st.processor.latency_frames();
            self.latency.store(latency, Ordering::Relaxed);
            let n = st.max_frames;
            for b in [&mut st.in_l, &mut st.in_r, &mut st.sc_l, &mut st.sc_r, &mut st.out_l, &mut st.out_r] {
                b.clear();
                b.resize(n, 0.0);
            }
            if !self.plugin.is_synth() {
                let (mix, sr) = (self.mix(), st.sample_rate);
                st.wrapper.prepare(latency, sr, mix);
                st.wrapper.bypass = self.bypass.load(Ordering::Relaxed);
            }
            st.prepared = true;
        }
        self.collect_events(pd, st, total as u32);
        if !self.plugin.is_synth() {
            st.wrapper.take_wrapper_events(&mut st.events);
            // keep the main-thread copies in sync for state saves
            self.bypass.store(st.wrapper.bypass, Ordering::Relaxed);
            self.mix_bits.store(st.wrapper.mix_target().to_bits(), Ordering::Relaxed);
        }
        let (transport, segment) = self.transport(pd, st);
        let mut done = 0usize;
        let mut ev_cursor = 0usize;
        while done < total {
            let n = (total - done).min(st.max_frames);
            let end = done + n;
            let start_idx = ev_cursor;
            while ev_cursor < st.events.len() && (st.events[ev_cursor].frame as usize) < end {
                ev_cursor += 1;
            }
            let slice_end = ev_cursor;
            for e in &mut st.events[start_idx..slice_end] {
                e.frame -= done as u32;
            }
            let chunk_events = std::mem::take(&mut st.events);
            let chunk = &chunk_events[start_idx..slice_end];
            TransportSegment::part(segment.as_slice(), done as u32, end as u32, st.sample_rate, &mut st.segments);
            let AudioState { segments, processor, wrapper, in_l, in_r, sc_l, sc_r, out_l, out_r, .. } = st;
            let transport = TransportView { segments, ..transport.advanced(done) };
            if self.plugin.is_synth() {
                {
                    let mut outs: [&mut [f32]; 2] = [&mut out_l[..n], &mut out_r[..n]];
                    let mut ctx = ProcessContext { audio: AudioBlock::output_only(n, &mut outs), events: chunk, transport: &transport };
                    processor.process(&mut ctx);
                }
            } else {
                match in0 {
                    Some(i) => in_l[..n].copy_from_slice(unsafe { std::slice::from_raw_parts(i.add(done), n) }),
                    None => in_l[..n].fill(0.0),
                }
                match in1 {
                    Some(i) => in_r[..n].copy_from_slice(unsafe { std::slice::from_raw_parts(i.add(done), n) }),
                    None => in_r[..n].fill(0.0),
                }
                let sidechain_fed = match sc_in {
                    Some(bus) => match (chan(bus, 0), chan(bus, 1)) {
                        (Some(a), b) => {
                            sc_l[..n].copy_from_slice(unsafe { std::slice::from_raw_parts(a.add(done), n) });
                            sc_r[..n].copy_from_slice(unsafe { std::slice::from_raw_parts(b.unwrap_or(a).add(done), n) });
                            true
                        }
                        _ => false,
                    },
                    None => false,
                };
                let sidechain = sidechain_fed.then_some([&sc_l[..n], &sc_r[..n]]);
                wrapper.process_chunk(processor.as_mut(), n, chunk, &transport, [&in_l[..n], &in_r[..n]], sidechain, [&mut out_l[..n], &mut out_r[..n]]);
            }
            // scratch → host buffers (mono hosts get a downmix); non-finite output is muted
            let bad = out_l[..n].iter().chain(out_r[..n].iter()).any(|v| !v.is_finite());
            let ol = unsafe { std::slice::from_raw_parts_mut(o0.add(done), n) };
            match o1 {
                Some(o1) => {
                    let or = unsafe { std::slice::from_raw_parts_mut(o1.add(done), n) };
                    if bad {
                        ol.fill(0.0);
                        or.fill(0.0);
                    } else {
                        ol.copy_from_slice(&out_l[..n]);
                        or.copy_from_slice(&out_r[..n]);
                    }
                }
                None => {
                    for i in 0..n {
                        ol[i] = if bad { 0.0 } else { 0.5 * (out_l[i] + out_r[i]) };
                    }
                }
            }
            st.events = chunk_events;
            done = end;
        }
        // extra output buses (none declared) stay untouched; silence flags not claimed
        st.steady_frame = st.steady_frame.wrapping_add(total as i64);
        kResultOk
    }
    unsafe fn getTailSamples(&self) -> u32 {
        let Ok(st) = self.audio.try_lock() else { return kInfiniteTail };
        if self.plugin.is_synth() {
            // (an arpeggiator that is on starts notes after a silence of its own making: infinite;
            // off, the release of the notes still sounding, review 6421392492)
            return match st.processor.tail() {
                Tail::None => 0,
                Tail::Frames(n) => n.min(kInfiniteTail - 1),
                Tail::Unknown | Tail::Infinite => kInfiniteTail,
            };
        }
        match st.wrapper.tail_frames(st.processor.as_ref()) {
            Some(n) => n,
            None => kInfiniteTail,
        }
    }
}

impl IProcessContextRequirementsTrait for Component {
    unsafe fn getProcessContextRequirements(&self) -> u32 {
        use IProcessContextRequirements_::Flags_ as F;
        // `i32` on MSVC, `u32` elsewhere
        (F::kNeedTempo | F::kNeedTransportState | F::kNeedProjectTimeMusic | F::kNeedTimeSignature) as u32
    }
}

/// The controller's state, shared with its editor view (UI thread only).
pub struct ControllerState {
    plugin: &'static ExportedPlugin,
    /// Main-thread processor copy holding the controller's parameter values.
    mirror: RefCell<Box<dyn Processor>>,
    visible: Vec<&'static ParamDescriptor>,
    bypass: Cell<bool>,
    mix: Cell<f32>,
    /// The host's component handler (edits from the editor go through it).
    handler: RefCell<Option<vst3::ComPtr<IComponentHandler>>>,
}

/// Edit controller for one exported plugin: parameter info and values from the native
/// descriptors (plus the wrapper's), formatting through the descriptors, and the editor.
pub struct Controller {
    state: std::rc::Rc<ControllerState>,
}

impl std::ops::Deref for Controller {
    type Target = ControllerState;
    fn deref(&self) -> &ControllerState {
        &self.state
    }
}

impl Class for Controller {
    type Interfaces = (IEditController, INoteExpressionController);
}

/// The note expressions the synth understands: (VST3 type id, title, short title, units,
/// bipolar, default normalized value).
const NOTE_EXPRESSIONS: [(u32, &str, &str, &str, bool, f64); 6] = [
    (NoteExpressionTypeIDs_::kVolumeTypeID, "Volume", "Vol", "dB", false, 0.25),
    (NoteExpressionTypeIDs_::kPanTypeID, "Pan", "Pan", "", true, 0.5),
    (NoteExpressionTypeIDs_::kTuningTypeID, "Tuning", "Tune", "semitones", true, 0.5),
    (NoteExpressionTypeIDs_::kVibratoTypeID, "Vibrato", "Vib", "", false, 0.0),
    (NoteExpressionTypeIDs_::kExpressionTypeID, "Expression", "Expr", "", false, 1.0),
    (NoteExpressionTypeIDs_::kBrightnessTypeID, "Brightness", "Bright", "", true, 0.5),
];

/// One host event as the instrument gets it, at `t`; `None` for an event it takes nothing from.
/// A note-on is an attack whatever its velocity: VST3 defines a note-on of velocity 0 as one (a
/// host sends a MIDI note-on of velocity 0 as a note-off), review 6386162187.
fn translate_event(e: &Event, t: u32) -> Option<TimedEvent> {
    let note_id = |id: i32, pitch: u8| if id < 0 { u32::from(pitch) | 0x8000_0000 } else { id as u32 };
    match e.r#type as Event_::EventTypes {
        Event_::EventTypes_::kNoteOnEvent => {
            // SAFETY: the event's type says `noteOn` holds it.
            let n = unsafe { e.__field0.noteOn };
            let pitch = n.pitch.clamp(0, 127) as u8;
            n.velocity.is_finite().then(|| TimedEvent::note_on(t, EventSource::Host, n.channel.clamp(0, 15) as u8, note_id(n.noteId, pitch), pitch, n.velocity.clamp(0.0, 1.0)))
        }
        Event_::EventTypes_::kNoteOffEvent => {
            // SAFETY: the event's type says `noteOff` holds it.
            let n = unsafe { e.__field0.noteOff };
            let pitch = n.pitch.clamp(0, 127) as u8;
            Some(TimedEvent::note_off(t, EventSource::Host, n.channel.clamp(0, 15) as u8, note_id(n.noteId, pitch), pitch))
        }
        Event_::EventTypes_::kPolyPressureEvent => {
            // SAFETY: the event's type says `polyPressure` holds it.
            let n = unsafe { e.__field0.polyPressure };
            let pitch = n.pitch.clamp(0, 127) as u8;
            Some(TimedEvent::new(
                t,
                EventSource::Host,
                n.channel.clamp(0, 15) as u8,
                EventKind::NotePressure { note_id: note_id(n.noteId, pitch), value: n.pressure.clamp(0.0, 1.0) },
            ))
        }
        Event_::EventTypes_::kNoteExpressionValueEvent => {
            // SAFETY: the event's type says `noteExpressionValue` holds it.
            let x = unsafe { e.__field0.noteExpressionValue };
            // VST3 addresses note expressions by note id only
            if x.noteId < 0 {
                return None;
            }
            let (expression, value) = note_expression_from_vst3(x.typeId, x.value)?;
            Some(TimedEvent::new(t, EventSource::Host, 0, EventKind::NoteExpression { note_id: x.noteId as u32, expression, value }))
        }
        _ => None,
    }
}

/// Admit one host event into `out`: a release (a note-off) in the releases' allowance, any
/// other event in the other events' (review 6324340546: the note-offs a host adds at a panic
/// never take the room of an attack after them), each read as [`translate_event`] gives it (review
/// 6386162187: a note-on of velocity 0, an attack, took a release's place and was delivered as a
/// note-off). Past what rawDAWg's host sends, only the end of a note: a note that sounds is never
/// left without its release. `false` for a release with no room left (the block then ends every
/// note).
fn admit_event(e: &Event, t: u32, others: &mut usize, releases: &mut usize, out: &mut Vec<TimedEvent>) -> bool {
    let Some(event) = translate_event(e, t) else { return true };
    if matches!(event.kind, EventKind::NoteOff { .. }) {
        if *releases >= rawdawg_types::limits::RELEASE_ALLOWANCE {
            return false;
        }
        *releases += 1;
    } else {
        if *others >= rawdawg_types::limits::MAX_BLOCK_EVENTS {
            return true;
        }
        *others += 1;
    }
    out.push(event);
    true
}

/// The block's notes as the synth plays them, `events` sorted in time (the host's order within a
/// frame), into `out`: each note without a host id resolved in the order the notes play
/// ([`UnnamedAttacks`]: review 6403857368, resolved in the order the host listed them, a release
/// listed before an attack it came after took the wrong attack's id, and a note sounded on), and
/// each silent note-on (velocity 0) expanded. A note-on of velocity 0 is a silent note-on
/// (Steinberg): the voice starts in silence and a volume note expression raises it. The synth
/// plays it as an attack at full velocity (its loudness then the volume's, whatever the
/// velocity sensitivity) with a volume of 0 right after it, under the attack's own id, which
/// applies before the voice sounds. That volume is the attack's own: it takes no place of the
/// host's allowance (review 6386807115), and is bounded by the attacks admitted (owner decision
/// 2026-12-17: a CLAP note-on of velocity 0 follows the velocity curve instead, and a MIDI one is
/// a note-off). `out` has room for `events` and one volume each.
fn resolve_notes(events: &[TimedEvent], unnamed: &mut UnnamedAttacks, out: &mut Vec<TimedEvent>) {
    // (a plain pitch id here is a host event without a note id)
    let unnamed_id = |id: u32| id & PITCH_NOTE_ID != 0;
    out.clear();
    for &event in events {
        match event.kind {
            EventKind::NoteOff { note_id, pitch } if unnamed_id(note_id) => {
                out.push(TimedEvent { kind: EventKind::NoteOff { note_id: unnamed.release(event.channel, pitch), pitch }, ..event });
            }
            EventKind::NoteOn { note_id, pitch, velocity } => {
                let silent = velocity <= 0.0;
                let note_id = if unnamed_id(note_id) { unnamed.attack(event.channel, pitch, silent) } else { note_id };
                if silent {
                    out.push(TimedEvent { kind: EventKind::NoteOn { note_id, pitch, velocity: 1.0 }, ..event });
                    out.push(TimedEvent { kind: EventKind::NoteExpression { note_id, expression: NoteExpression::Volume, value: 0.0 }, ..event });
                } else {
                    out.push(TimedEvent { kind: EventKind::NoteOn { note_id, pitch, velocity }, ..event });
                }
            }
            _ => out.push(event),
        }
    }
}

/// A VST3 note expression value (normalized) as rawDAWg's expression in CLAP ranges: volume
/// `4·v` (0.25 = 0 dB), tuning `240·(v − 0.5)` semitones, the others unchanged.
pub fn note_expression_from_vst3(type_id: u32, normalized: f64) -> Option<(NoteExpression, f32)> {
    if !normalized.is_finite() {
        return None;
    }
    let v = normalized.clamp(0.0, 1.0);
    let (expression, value) = match type_id {
        NoteExpressionTypeIDs_::kVolumeTypeID => (NoteExpression::Volume, v * 4.0),
        NoteExpressionTypeIDs_::kPanTypeID => (NoteExpression::Pan, v),
        NoteExpressionTypeIDs_::kTuningTypeID => (NoteExpression::Tuning, (v - 0.5) * 240.0),
        NoteExpressionTypeIDs_::kVibratoTypeID => (NoteExpression::Vibrato, v),
        NoteExpressionTypeIDs_::kExpressionTypeID => (NoteExpression::Expression, v),
        NoteExpressionTypeIDs_::kBrightnessTypeID => (NoteExpression::Brightness, v),
        _ => return None,
    };
    // computed in f64 so values survive the host's normalization exactly
    Some((expression, value as f32))
}

/// Readout of a note expression value, as hosts show it.
fn note_expression_text(type_id: u32, normalized: f64) -> Option<String> {
    let (expression, v) = note_expression_from_vst3(type_id, normalized)?;
    Some(match expression {
        NoteExpression::Volume if v <= 0.0 => "-inf dB".to_owned(),
        NoteExpression::Volume => format!("{:.1} dB", 20.0 * v.log10()),
        NoteExpression::Pan if (v - 0.5).abs() < 0.005 => "C".to_owned(),
        NoteExpression::Pan if v < 0.5 => format!("L{:.0}", (0.5 - v) * 200.0),
        NoteExpression::Pan => format!("R{:.0}", (v - 0.5) * 200.0),
        NoteExpression::Tuning => format!("{v:+.2} st"),
        _ => format!("{:.0} %", v * 100.0),
    })
}

impl INoteExpressionControllerTrait for Controller {
    unsafe fn getNoteExpressionCount(&self, bus_index: i32, _channel: i16) -> i32 {
        if self.plugin.is_synth() && bus_index == 0 { NOTE_EXPRESSIONS.len() as i32 } else { 0 }
    }
    unsafe fn getNoteExpressionInfo(&self, bus_index: i32, _channel: i16, index: i32, info: *mut NoteExpressionTypeInfo) -> tresult {
        if !self.plugin.is_synth() || bus_index != 0 || info.is_null() {
            return kInvalidArgument;
        }
        let Some(&(type_id, title, short, units, bipolar, default)) = usize::try_from(index).ok().and_then(|i| NOTE_EXPRESSIONS.get(i)) else {
            return kInvalidArgument;
        };
        // SAFETY: the host passes a valid, writable NoteExpressionTypeInfo (checked non-null).
        let info = unsafe { &mut *info };
        info.typeId = type_id;
        copy_wstring(title, &mut info.title);
        copy_wstring(short, &mut info.shortTitle);
        copy_wstring(units, &mut info.units);
        info.unitId = -1;
        info.valueDesc = NoteExpressionValueDescription { defaultValue: default, minimum: 0.0, maximum: 1.0, stepCount: 0 };
        info.associatedParameterId = u32::MAX;
        let flags = NoteExpressionTypeInfo_::NoteExpressionTypeFlags_::kIsAbsolute | if bipolar { NoteExpressionTypeInfo_::NoteExpressionTypeFlags_::kIsBipolar } else { 0 };
        // the flag enum's integer type differs between the SDK's Windows and Linux headers
        info.flags = flags as i32;
        kResultOk
    }
    unsafe fn getNoteExpressionStringByValue(&self, _bus_index: i32, _channel: i16, id: u32, value: f64, string: *mut String128) -> tresult {
        let Some(text) = note_expression_text(id, value) else { return kInvalidArgument };
        if string.is_null() {
            return kInvalidArgument;
        }
        // SAFETY: non-null, and the host passes a writable String128.
        copy_wstring(&text, unsafe { &mut *string });
        kResultOk
    }
    unsafe fn getNoteExpressionValueByString(&self, _bus_index: i32, _channel: i16, id: u32, string: *const TChar, value: *mut f64) -> tresult {
        if string.is_null() || value.is_null() || note_expression_from_vst3(id, 0.5).is_none() {
            return kInvalidArgument;
        }
        let Some(normalized) = note_expression_parse(id, &read_wstring(string, 128)) else { return kResultFalse };
        // SAFETY: checked non-null; the host passes a writable f64.
        unsafe { *value = normalized };
        kResultOk
    }
}

/// Parse a note expression readout ([`note_expression_text`]) back to its normalized value.
fn note_expression_parse(type_id: u32, text: &str) -> Option<f64> {
    let t = text.trim();
    let number = |t: &str| t.trim_end_matches(|c: char| c.is_alphabetic() || c == '%' || c == ' ').trim().parse::<f64>().ok().filter(|n| n.is_finite());
    let normalized = match type_id {
        NoteExpressionTypeIDs_::kVolumeTypeID if t.starts_with("-inf") => 0.0,
        NoteExpressionTypeIDs_::kVolumeTypeID => 10f64.powf(number(t)? / 20.0) / 4.0,
        NoteExpressionTypeIDs_::kTuningTypeID => number(t)? / 240.0 + 0.5,
        NoteExpressionTypeIDs_::kPanTypeID => match t.chars().next()? {
            'C' | 'c' => 0.5,
            'L' | 'l' => 0.5 - number(&t[1..])? / 200.0,
            'R' | 'r' => 0.5 + number(&t[1..])? / 200.0,
            _ => number(t)? / 200.0 + 0.5,
        },
        _ if note_expression_from_vst3(type_id, 0.5).is_some() => number(t)? / 100.0,
        _ => return None,
    };
    Some(normalized.clamp(0.0, 1.0))
}

impl Controller {
    pub fn new(plugin: &'static ExportedPlugin) -> Result<Self, String> {
        let mirror = plugin.make()?;
        let visible = visible_descriptors(plugin, mirror.descriptors());
        let state = ControllerState { plugin, mirror: RefCell::new(mirror), visible, bypass: Cell::new(false), mix: Cell::new(1.0), handler: RefCell::new(None) };
        Ok(Self { state: std::rc::Rc::new(state) })
    }
}

impl ControllerState {
    fn descriptor(&self, id: u32) -> Option<&'static ParamDescriptor> {
        self.visible.iter().copied().find(|d| d.id.0 == id)
    }
    fn value(&self, id: u32) -> Option<f64> {
        match id {
            WRAP_BYPASS if !self.plugin.is_synth() => Some(if self.bypass.get() { 1.0 } else { 0.0 }),
            WRAP_MIX if self.plugin.has_mix => Some(f64::from(self.mix.get())),
            _ => self.mirror.borrow().param(ParamId(id)).map(f64::from),
        }
    }
}

impl IPluginBaseTrait for Controller {
    unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
        kResultOk
    }
    unsafe fn terminate(&self) -> tresult {
        kResultOk
    }
}

impl IEditControllerTrait for Controller {
    unsafe fn setComponentState(&self, state: *mut IBStream) -> tresult {
        let Some(stream) = (unsafe { ComRef::from_raw(state) }) else { return kInvalidArgument };
        let Some(bytes) = read_stream(&stream) else { return kResultFalse };
        let parsed = if self.plugin.is_synth() {
            rawdawg_plugin_api::wrap::ParsedState { processor: bytes, bypass: None, mix: None }
        } else {
            match parse_state(self.plugin.native_type_id, &bytes) {
                Ok(p) => p,
                Err(_) => return kResultFalse,
            }
        };
        if self.mirror.borrow_mut().load_state(&parsed.processor).is_err() {
            return kResultFalse;
        }
        if let Some(b) = parsed.bypass {
            self.bypass.set(b);
        }
        if let Some(m) = parsed.mix {
            self.mix.set(m.clamp(0.0, 1.0));
        }
        kResultOk
    }
    unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
        kResultOk
    }
    unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
        kResultOk
    }
    unsafe fn getParameterCount(&self) -> i32 {
        self.visible.len() as i32
    }
    unsafe fn getParameterInfo(&self, index: i32, info: *mut ParameterInfo) -> tresult {
        let Some(d) = usize::try_from(index).ok().and_then(|i| self.visible.get(i)) else { return kInvalidArgument };
        let info = unsafe { &mut *info };
        info.id = d.id.0;
        copy_wstring(d.name, &mut info.title);
        copy_wstring(d.name, &mut info.shortTitle);
        copy_wstring(unit_label(d.unit), &mut info.units);
        info.stepCount = match d.mapping {
            ParamMapping::Toggle => 1,
            ParamMapping::Discrete { steps } => steps.saturating_sub(1) as i32,
            // stepped integer ranges (lookahead 1–10 ms): VST3 steps are evenly spaced in the
            // normalized value, exactly like the linear mapping
            ParamMapping::Linear { min, max } if d.flags.stepped && min.fract() == 0.0 && max.fract() == 0.0 && max > min => (max - min) as i32,
            _ => 0,
        };
        info.defaultNormalizedValue = f64::from(d.default_normalized);
        info.unitId = kRootUnitId;
        let mut flags = 0;
        if d.flags.automatable {
            flags |= ParameterInfo_::ParameterFlags_::kCanAutomate;
        }
        if d.flags.is_bypass {
            flags |= ParameterInfo_::ParameterFlags_::kIsBypass;
        }
        if d.flags.read_only {
            flags |= ParameterInfo_::ParameterFlags_::kIsReadOnly;
        }
        if d.labels.is_some() {
            flags |= ParameterInfo_::ParameterFlags_::kIsList;
        }
        info.flags = flags;
        kResultOk
    }
    unsafe fn getParamStringByValue(&self, id: u32, value: f64, string: *mut String128) -> tresult {
        let Some(d) = self.descriptor(id) else { return kInvalidArgument };
        copy_wstring(&d.format(value as f32), unsafe { &mut *string });
        kResultOk
    }
    unsafe fn getParamValueByString(&self, id: u32, string: *mut TChar, value: *mut f64) -> tresult {
        let Some(d) = self.descriptor(id) else { return kInvalidArgument };
        let text = read_wstring(string, 128);
        match d.parse(&text) {
            Some(v) => {
                unsafe { *value = f64::from(v) };
                kResultOk
            }
            None => kResultFalse,
        }
    }
    unsafe fn normalizedParamToPlain(&self, id: u32, v: f64) -> f64 {
        self.descriptor(id).map(|d| d.to_physical(v as f32)).unwrap_or(v)
    }
    unsafe fn plainParamToNormalized(&self, id: u32, v: f64) -> f64 {
        self.descriptor(id).map(|d| f64::from(d.to_normalized(v))).unwrap_or(v)
    }
    unsafe fn getParamNormalized(&self, id: u32) -> f64 {
        self.value(id).unwrap_or(0.0)
    }
    unsafe fn setParamNormalized(&self, id: u32, value: f64) -> tresult {
        self.state.set_normalized(id, value)
    }
    unsafe fn setComponentHandler(&self, handler: *mut IComponentHandler) -> tresult {
        // SAFETY: the host passes a live handler (or null); `to_com_ptr` takes its own reference.
        *self.handler.borrow_mut() = unsafe { ComRef::from_raw(handler) }.map(|h| h.to_com_ptr());
        kResultOk
    }
    unsafe fn createView(&self, name: FIDString) -> *mut IPlugView {
        // SAFETY: a NUL-terminated string from the host.
        if name.is_null() || unsafe { std::ffi::CStr::from_ptr(name) } != c"editor" {
            return std::ptr::null_mut();
        }
        editor::PlugView::create(self.state.clone())
    }
}

impl ControllerState {
    fn set_normalized(&self, id: u32, value: f64) -> tresult {
        if !value.is_finite() {
            return kInvalidArgument;
        }
        let v = value.clamp(0.0, 1.0) as f32;
        match id {
            WRAP_BYPASS if !self.plugin.is_synth() => {
                self.bypass.set(v >= 0.5);
                kResultOk
            }
            WRAP_MIX if self.plugin.has_mix => {
                self.mix.set(v);
                kResultOk
            }
            _ => {
                if self.mirror.borrow_mut().set_param(ParamId(id), v) {
                    kResultOk
                } else {
                    kInvalidArgument
                }
            }
        }
    }
}

pub struct Factory;

impl Class for Factory {
    type Interfaces = (IPluginFactory, IPluginFactory2);
}

impl Factory {
    fn entry(index: i32) -> Option<(&'static ExportedPlugin, bool)> {
        let i = usize::try_from(index).ok()?;
        let plugin = catalogue().get(i / 2)?;
        Some((plugin, i % 2 == 0))
    }
}

impl IPluginFactoryTrait for Factory {
    unsafe fn getFactoryInfo(&self, info: *mut PFactoryInfo) -> tresult {
        let info = unsafe { &mut *info };
        copy_cstring(VENDOR, &mut info.vendor);
        copy_cstring(URL, &mut info.url);
        copy_cstring("", &mut info.email);
        info.flags = PFactoryInfo_::FactoryFlags_::kUnicode as int32;
        kResultOk
    }
    unsafe fn countClasses(&self) -> i32 {
        (catalogue().len() * 2) as i32
    }
    unsafe fn getClassInfo(&self, index: i32, info: *mut PClassInfo) -> tresult {
        let Some((plugin, is_processor)) = Self::entry(index) else { return kInvalidArgument };
        let info = unsafe { &mut *info };
        let (pcid, ccid) = class_ids(plugin);
        info.cid = if is_processor { pcid } else { ccid };
        info.cardinality = PClassInfo_::ClassCardinality_::kManyInstances as int32;
        copy_cstring(if is_processor { "Audio Module Class" } else { "Component Controller Class" }, &mut info.category);
        copy_cstring(&plugin.name, &mut info.name);
        kResultOk
    }
    unsafe fn createInstance(&self, cid: FIDString, iid: FIDString, obj: *mut *mut c_void) -> tresult {
        if cid.is_null() || iid.is_null() || obj.is_null() {
            return kInvalidArgument;
        }
        let cid = unsafe { *(cid as *const TUID) };
        let mut instance = None;
        for plugin in catalogue() {
            let (pcid, ccid) = class_ids(plugin);
            if cid == pcid {
                instance = Component::new(plugin).ok().and_then(|c| ComWrapper::new(c).to_com_ptr::<FUnknown>());
                break;
            }
            if cid == ccid {
                instance = Controller::new(plugin).ok().and_then(|c| ComWrapper::new(c).to_com_ptr::<FUnknown>());
                break;
            }
        }
        match instance {
            Some(instance) => {
                let ptr = instance.as_ptr();
                unsafe { ((*(*ptr).vtbl).queryInterface)(ptr, iid as *mut TUID, obj) }
            }
            None => kNoInterface,
        }
    }
}

impl IPluginFactory2Trait for Factory {
    unsafe fn getClassInfo2(&self, index: i32, info: *mut PClassInfo2) -> tresult {
        let Some((plugin, is_processor)) = Self::entry(index) else { return kInvalidArgument };
        let info = unsafe { &mut *info };
        let (pcid, ccid) = class_ids(plugin);
        info.cid = if is_processor { pcid } else { ccid };
        info.cardinality = PClassInfo_::ClassCardinality_::kManyInstances as int32;
        copy_cstring(if is_processor { "Audio Module Class" } else { "Component Controller Class" }, &mut info.category);
        copy_cstring(&plugin.name, &mut info.name);
        info.classFlags = 0;
        copy_cstring(if is_processor { plugin.vst3_subcategories() } else { "" }, &mut info.subCategories);
        copy_cstring(VENDOR, &mut info.vendor);
        copy_cstring(rawdawg_types::VERSION, &mut info.version);
        copy_cstring(SDK_VERSION, &mut info.sdkVersion);
        kResultOk
    }
}

/// Create the factory COM object (also used by in-process tests).
pub fn create_factory() -> *mut IPluginFactory {
    ComWrapper::new(Factory).to_com_ptr::<IPluginFactory>().expect("factory implements IPluginFactory").into_raw()
}

#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
pub extern "system" fn InitDll() -> bool {
    true
}
#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
pub extern "system" fn ExitDll() -> bool {
    true
}
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub extern "system" fn ModuleEntry(_library_handle: *mut c_void) -> bool {
    true
}
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
pub extern "system" fn ModuleExit() -> bool {
    true
}
#[unsafe(no_mangle)]
pub extern "system" fn GetPluginFactory() -> *mut IPluginFactory {
    create_factory()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(on: bool, pitch: i16, id: i32, velocity: f32) -> Event {
        // SAFETY: a plain C struct; every field the event type uses is written below.
        let mut e: Event = unsafe { std::mem::zeroed() };
        e.r#type = if on { Event_::EventTypes_::kNoteOnEvent } else { Event_::EventTypes_::kNoteOffEvent } as u16;
        if on {
            e.__field0.noteOn = NoteOnEvent { channel: 0, pitch, tuning: 0.0, velocity, length: 0, noteId: id };
        } else {
            e.__field0.noteOff = NoteOffEvent { channel: 0, pitch, velocity: 0.0, noteId: id, tuning: 0.0 };
        }
        e
    }

    /// The host's events of one block, `(sample offset, event)` in list order, as the plugin
    /// takes them (`collect_events`): admitted, sorted in time, then resolved. With the places
    /// taken of the other events' and the releases' allowances.
    fn intake(events: &[(u32, Event)], unnamed: &mut UnnamedAttacks) -> (Vec<TimedEvent>, usize, usize) {
        let (mut others, mut releases) = (0, 0);
        let mut admitted = Vec::with_capacity(MAX_EVENTS + 1);
        for (t, e) in events {
            assert!(admit_event(e, *t, &mut others, &mut releases, &mut admitted), "no release goes without room");
        }
        let mut scratch = Vec::with_capacity(MAX_EVENTS + 1);
        sort_delivery_with(&mut admitted, &mut scratch);
        resolve_notes(&admitted, unnamed, &mut scratch);
        (scratch, others, releases)
    }

    fn note_id_of(e: &TimedEvent) -> u32 {
        match e.kind {
            EventKind::NoteOn { note_id, .. } | EventKind::NoteOff { note_id, .. } | EventKind::NoteExpression { note_id, .. } => note_id,
            _ => panic!("{e:?}"),
        }
    }

    #[test]
    fn a_note_on_of_velocity_zero_is_an_attack() {
        // review 6386162187: VST3 defines a note-on of velocity 0 as an attack (it went in as a
        // note-off, admitted as a release); a note-off stays a release. Reviews 6386547410,
        // 6386807115: a silent one (Steinberg), played as an attack at full velocity with a volume
        // of 0 right after it, taking one place of the host's allowance
        let mut unnamed = UnnamedAttacks::new();
        let (out, others, releases) = intake(&[(0, note(true, 60, 1, 0.0)), (1, note(false, 62, 2, 0.0))], &mut unnamed);
        assert!(matches!(out[0].kind, EventKind::NoteOn { pitch: 60, velocity: 1.0, note_id: 1 }), "{out:?}");
        assert!(matches!(out[1].kind, EventKind::NoteExpression { note_id: 1, expression: NoteExpression::Volume, value: 0.0 }), "{out:?}");
        assert!(matches!(out[2].kind, EventKind::NoteOff { pitch: 62, .. }), "{out:?}");
        assert_eq!((others, releases), (1, 1), "one place for the attack, one release");
        // an audible attack goes on as it came
        let (out, _, _) = intake(&[(0, note(true, 60, 3, 0.5))], &mut unnamed);
        assert!(matches!(out[..], [TimedEvent { kind: EventKind::NoteOn { velocity: 0.5, .. }, .. }]), "{out:?}");
    }

    #[test]
    fn a_silent_attack_without_a_host_id_is_addressed_alone_and_released_in_order() {
        // review 6403223557: a silent note-on without a host id (-1) gets an id of its own, its
        // volume of 0 under it (under the plain pitch id it reached every voice at the pitch);
        // an audible one keeps the plain pitch id; a note-off without an id ends the oldest open
        // attack at its key, under that attack's id, and one with an id ends that note
        let mut unnamed = UnnamedAttacks::new();
        let (out, _, _) = intake(&[(0, note(true, 69, -1, 0.0))], &mut unnamed);
        let silent = note_id_of(&out[0]);
        assert!(matches!(out[0].kind, EventKind::NoteOn { velocity: 1.0, .. }), "{out:?}");
        assert!(matches!(out[1].kind, EventKind::NoteExpression { expression: NoteExpression::Volume, value: 0.0, .. }), "{out:?}");
        assert_eq!(note_id_of(&out[1]), silent, "its volume goes to the silent attack itself");
        assert_ne!(silent, pitch_note_id(69), "an id of its own, not the plain pitch id");
        assert_eq!(silent & 0x7F, 69, "still at its pitch");
        let (out, _, _) = intake(&[(0, note(true, 69, -1, 0.8))], &mut unnamed);
        assert_eq!(out.iter().map(note_id_of).collect::<Vec<_>>(), [pitch_note_id(69)], "an audible one keeps the plain pitch id");
        let (out, _, _) = intake(&[(0, note(false, 69, -1, 0.0)), (0, note(false, 69, -1, 0.0)), (0, note(false, 69, 17, 0.0))], &mut unnamed);
        assert_eq!(out.iter().map(note_id_of).collect::<Vec<_>>(), [silent, pitch_note_id(69), 17], "the oldest open attack first, each under its id; an id ends its own note");
    }

    #[test]
    fn notes_without_a_host_id_are_resolved_in_the_order_they_play() {
        // review 6403857368: a silent A4 without an id held from the last block, then three A4
        // events without an id listed `off@64, on@32 (audible), off@0`: in time the held note
        // ends at 0 and the new one plays 32 to 64. Each release takes the attack it ends (they
        // were resolved in list order: the release at 64 took the held note's id and the one at
        // 0 the new note's, before its attack, and the new note sounded on)
        let mut unnamed = UnnamedAttacks::new();
        let (held, _, _) = intake(&[(0, note(true, 69, -1, 0.0))], &mut unnamed);
        let held = note_id_of(&held[0]);
        let (out, _, _) = intake(&[(64, note(false, 69, -1, 0.0)), (32, note(true, 69, -1, 0.9)), (0, note(false, 69, -1, 0.0))], &mut unnamed);
        let played: Vec<(u32, bool, u32)> = out.iter().map(|e| (e.frame, matches!(e.kind, EventKind::NoteOn { .. }), note_id_of(e))).collect();
        assert_eq!(played, [(0, false, held), (32, true, pitch_note_id(69)), (64, false, pitch_note_id(69))], "in time, each release ending the attack before it");
    }

    #[test]
    fn a_batch_of_attacks_past_the_release_allowance_ends_no_note() {
        // review 6386162187: more note-ons of velocity 0 than the releases' allowance, with
        // distinct ids and no release: attacks, taken up to the other events' allowance, and no
        // release found the reserve full (they took its room, and the block ended every note)
        let batch: Vec<(u32, Event)> = (0..rawdawg_types::limits::RELEASE_ALLOWANCE + 1).map(|k| (0, note(true, (k % 128) as i16, k as i32, 0.0))).collect();
        let (out, others, releases) = intake(&batch, &mut UnnamedAttacks::new());
        assert_eq!(releases, 0);
        assert_eq!(others, rawdawg_types::limits::MAX_BLOCK_EVENTS, "the attacks the other events' allowance takes, one place each");
        assert_eq!(out.len(), 2 * rawdawg_types::limits::MAX_BLOCK_EVENTS, "each with its volume, apart from the allowance");
        assert!(out.len() < MAX_EVENTS, "within the room the plugin keeps");
        assert!(out.iter().all(|e| matches!(e.kind, EventKind::NoteOn { .. } | EventKind::NoteExpression { expression: NoteExpression::Volume, .. })));
    }

    fn controller(synth: bool) -> Controller {
        let plugin = exported_plugins().iter().find(|p| p.is_synth() == synth).expect("an exported plugin of that kind");
        Controller::new(plugin).expect("controller")
    }

    #[test]
    fn the_synth_lists_its_note_expressions_and_effects_list_none() {
        let synth = controller(true);
        // SAFETY (all calls below): plain Rust calls on our own controller with valid pointers.
        assert_eq!(unsafe { synth.getNoteExpressionCount(0, 3) }, NOTE_EXPRESSIONS.len() as i32);
        assert_eq!(unsafe { synth.getNoteExpressionCount(1, 0) }, 0, "only the event bus");
        assert_eq!(unsafe { controller(false).getNoteExpressionCount(0, 0) }, 0);
        let mut info: NoteExpressionTypeInfo = unsafe { std::mem::zeroed() };
        let mut ids = Vec::new();
        for i in 0..NOTE_EXPRESSIONS.len() as i32 {
            assert_eq!(unsafe { synth.getNoteExpressionInfo(0, 0, i, &mut info) }, kResultOk);
            assert_eq!(info.valueDesc.minimum, 0.0);
            assert_eq!(info.valueDesc.maximum, 1.0);
            let bipolar = info.flags as u32 & NoteExpressionTypeInfo_::NoteExpressionTypeFlags_::kIsBipolar as u32 != 0;
            assert_eq!(bipolar, matches!(info.typeId, NoteExpressionTypeIDs_::kPanTypeID | NoteExpressionTypeIDs_::kTuningTypeID | NoteExpressionTypeIDs_::kBrightnessTypeID));
            assert!(read_wstring(info.title.as_ptr(), 128).len() > 2);
            // the default is neutral: no change to the note
            let (expression, neutral) = note_expression_from_vst3(info.typeId, info.valueDesc.defaultValue).unwrap();
            let expected = match expression {
                NoteExpression::Volume | NoteExpression::Expression => 1.0,
                NoteExpression::Pan | NoteExpression::Brightness => 0.5,
                _ => 0.0,
            };
            assert_eq!(neutral, expected, "{expression:?}");
            ids.push(info.typeId);
        }
        assert_eq!(ids.len(), 6);
        assert_eq!(unsafe { synth.getNoteExpressionInfo(0, 0, 6, &mut info) }, kInvalidArgument);
        assert_eq!(unsafe { synth.getNoteExpressionInfo(0, 0, -1, &mut info) }, kInvalidArgument);
    }

    #[test]
    fn note_expression_values_convert_to_clap_ranges_and_readouts_parse_back() {
        assert_eq!(note_expression_from_vst3(NoteExpressionTypeIDs_::kVolumeTypeID, 0.25), Some((NoteExpression::Volume, 1.0)));
        assert_eq!(note_expression_from_vst3(NoteExpressionTypeIDs_::kTuningTypeID, 0.55), Some((NoteExpression::Tuning, 12.0)));
        assert_eq!(note_expression_from_vst3(NoteExpressionTypeIDs_::kTuningTypeID, 0.0), Some((NoteExpression::Tuning, -120.0)));
        assert_eq!(note_expression_from_vst3(NoteExpressionTypeIDs_::kTextTypeID, 0.5), None, "text and phonemes are not sounds");
        assert_eq!(note_expression_from_vst3(NoteExpressionTypeIDs_::kPanTypeID, f64::NAN), None);
        let synth = controller(true);
        for &(id, ..) in &NOTE_EXPRESSIONS {
            for v in [0.0, 0.1, 0.25, 0.5, 0.8, 1.0] {
                let mut text: String128 = [0; 128];
                assert_eq!(unsafe { synth.getNoteExpressionStringByValue(0, 0, id, v, &mut text) }, kResultOk);
                let shown = read_wstring(text.as_ptr(), 128);
                let mut back = -1.0;
                let r = unsafe { synth.getNoteExpressionValueByString(0, 0, id, text.as_ptr(), &mut back) };
                if id == NoteExpressionTypeIDs_::kVolumeTypeID && v == 0.0 {
                    assert_eq!(shown, "-inf dB");
                }
                assert_eq!(r, kResultOk, "{id} {v} {shown:?}");
                // readouts are rounded for display: tolerance of one display step
                assert!((back - v).abs() < 0.006, "{id}: {v} → {shown:?} → {back}");
            }
        }
    }

    /// The host's events of one block.
    struct HostEvents {
        events: Vec<Event>,
    }
    impl Class for HostEvents {
        type Interfaces = (IEventList,);
    }
    impl IEventListTrait for HostEvents {
        unsafe fn getEventCount(&self) -> int32 {
            self.events.len() as int32
        }
        unsafe fn getEvent(&self, index: int32, e: *mut Event) -> tresult {
            let Some(ev) = self.events.get(index as usize) else { return kResultFalse };
            unsafe { *e = *ev };
            kResultOk
        }
        unsafe fn addEvent(&self, _e: *mut Event) -> tresult {
            kNotImplemented
        }
    }

    /// One parameter's points in a block.
    struct HostQueue {
        id: u32,
        points: Vec<(i32, f64)>,
    }
    impl Class for HostQueue {
        type Interfaces = (IParamValueQueue,);
    }
    impl IParamValueQueueTrait for HostQueue {
        unsafe fn getParameterId(&self) -> ParamID {
            self.id
        }
        unsafe fn getPointCount(&self) -> int32 {
            self.points.len() as int32
        }
        unsafe fn getPoint(&self, index: int32, offset: *mut int32, value: *mut ParamValue) -> tresult {
            let Some(&(o, v)) = self.points.get(index as usize) else { return kResultFalse };
            // SAFETY: the plugin passes valid out-pointers.
            unsafe {
                *offset = o;
                *value = v;
            }
            kResultTrue
        }
        unsafe fn addPoint(&self, _o: int32, _v: ParamValue, _i: *mut int32) -> tresult {
            kNotImplemented
        }
    }

    /// The parameter changes of a block.
    struct HostChanges {
        queues: Vec<vst3::ComPtr<IParamValueQueue>>,
    }
    impl Class for HostChanges {
        type Interfaces = (IParameterChanges,);
    }
    impl IParameterChangesTrait for HostChanges {
        unsafe fn getParameterCount(&self) -> int32 {
            self.queues.len() as int32
        }
        unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
            self.queues.get(index as usize).map_or(std::ptr::null_mut(), |q| q.as_ptr())
        }
        unsafe fn addParameterData(&self, _id: *const ParamID, _index: *mut int32) -> *mut IParamValueQueue {
            std::ptr::null_mut()
        }
    }

    /// One block of `frames` through `c`, playing at 120 BPM from `beats`; the left output's peak.
    fn block(c: &Component, events: Vec<Event>, beats: f64, frames: usize) -> f32 {
        block_with(c, events, vec![], beats, frames)
    }

    /// [`block`] with parameter changes `(id, [(offset, normalized)])`.
    fn block_with(c: &Component, events: Vec<Event>, params: Vec<(u32, Vec<(i32, f64)>)>, beats: f64, frames: usize) -> f32 {
        block_samples(c, events, params, beats, frames).iter().fold(0.0f32, |m, v| m.max(v.abs()))
    }

    /// [`block_with`]'s left output.
    fn block_samples(c: &Component, events: Vec<Event>, params: Vec<(u32, Vec<(i32, f64)>)>, beats: f64, frames: usize) -> Vec<f32> {
        let list = ComWrapper::new(HostEvents { events });
        let list = list.to_com_ptr::<IEventList>().unwrap();
        let queues = params.into_iter().map(|(id, points)| ComWrapper::new(HostQueue { id, points }).to_com_ptr::<IParamValueQueue>().unwrap()).collect();
        let changes = ComWrapper::new(HostChanges { queues }).to_com_ptr::<IParameterChanges>().unwrap();
        let (mut l, mut r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        let mut channels = [l.as_mut_ptr(), r.as_mut_ptr()];
        // SAFETY: plain C structs; every field the plugin reads is written below.
        let mut out: AudioBusBuffers = unsafe { std::mem::zeroed() };
        out.numChannels = 2;
        out.__field0.channelBuffers32 = channels.as_mut_ptr();
        // SAFETY: as above.
        let mut ctx: vst3::Steinberg::Vst::ProcessContext = unsafe { std::mem::zeroed() };
        use ProcessContext_::StatesAndFlags_ as F;
        ctx.state = (F::kPlaying | F::kTempoValid | F::kProjectTimeMusicValid) as u32;
        ctx.sampleRate = 48_000.0;
        ctx.tempo = 120.0;
        ctx.projectTimeMusic = beats;
        // SAFETY: as above.
        let mut data: ProcessData = unsafe { std::mem::zeroed() };
        data.symbolicSampleSize = SymbolicSampleSizes_::kSample32 as i32;
        data.numSamples = frames as i32;
        data.numOutputs = 1;
        data.outputs = &mut out;
        data.inputEvents = list.as_ptr();
        data.inputParameterChanges = changes.as_ptr();
        data.processContext = &mut ctx;
        // SAFETY: every pointer in `data` lives to the end of the call.
        assert_eq!(unsafe { c.process(&mut data) }, kResultOk);
        l
    }

    #[test]
    fn a_key_up_in_a_block_a_state_load_blocks_ends_the_key_the_new_state_keeps() {
        // review 6405504064 (1): C4 held, the arpeggiator on (Latch off); its key-up comes in a
        // block that finds the audio state locked (a state operation on the main thread), then
        // another arpeggiating preset loads: the key-up plays in the next block, and the key the
        // new preset kept comes up
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let state = |mode: f32| {
            let mut p = synth.make().unwrap();
            p.set_param(ParamId(rawdawg_synthesizer::arp::P_ON), 1.0);
            p.set_param(ParamId(rawdawg_synthesizer::arp::P_MODE), mode);
            p.save_state()
        };
        let c = Component::new(synth).unwrap();
        assert_eq!(c.load_bytes(state(0.0)), kResultOk);
        let mut setup = ProcessSetup {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            maxSamplesPerBlock: 256,
            sampleRate: 48_000.0,
        };
        // SAFETY: the host's calls, in their order.
        unsafe {
            assert_eq!(c.setupProcessing(&mut setup), kResultOk);
            assert_eq!(c.setActive(1), kResultOk);
            assert_eq!(c.setProcessing(1), kResultOk);
        }
        let beats = |b: usize| b as f64 * 256.0 / 24_000.0;
        block(&c, vec![note(true, 60, 1, 0.8)], 0.0, 256);
        let mut heard = 0.0f32;
        for b in 1..40 {
            heard = heard.max(block(&c, vec![], beats(b), 256));
        }
        assert!(heard > 0.01, "the arpeggio plays");
        {
            let _held = c.audio.lock().unwrap();
            assert_eq!(block(&c, vec![note(false, 60, 1, 0.0)], beats(40), 256), 0.0, "the block is skipped");
        }
        assert_eq!(c.skipped_blocks(), 1);
        assert_eq!(c.load_bytes(state(0.5)), kResultOk);
        let mut last = 0.0f32;
        for b in 41..160 {
            let p = block(&c, vec![], beats(b), 256);
            if b >= 100 {
                last = last.max(p);
            }
        }
        assert_eq!(last, 0.0, "the key came up: the arpeggio ended");
        // a key held through a load plays on with the new preset's arpeggiator, to its key-up
        block(&c, vec![note(true, 62, 2, 0.8)], beats(160), 256);
        for b in 161..180 {
            block(&c, vec![], beats(b), 256);
        }
        assert_eq!(c.load_bytes(state(0.0)), kResultOk);
        let mut heard = 0.0f32;
        for b in 180..220 {
            heard = heard.max(block(&c, vec![], beats(b), 256));
        }
        assert!(heard > 0.01, "the key held through the load arpeggiates");
        block(&c, vec![note(false, 62, 2, 0.0)], beats(220), 256);
        let mut last = 0.0f32;
        for b in 221..340 {
            let p = block(&c, vec![], beats(b), 256);
            if b >= 280 {
                last = last.max(p);
            }
        }
        assert_eq!(last, 0.0, "and ends at its key-up");
    }

    /// A call with no samples and no buffers through `c`, flushing the parameter changes
    /// `(id, [(offset, normalized)])`.
    fn flush(c: &Component, params: Vec<(u32, Vec<(i32, f64)>)>) {
        let queues = params.into_iter().map(|(id, points)| ComWrapper::new(HostQueue { id, points }).to_com_ptr::<IParamValueQueue>().unwrap()).collect();
        let changes = ComWrapper::new(HostChanges { queues }).to_com_ptr::<IParameterChanges>().unwrap();
        // SAFETY: a plain C struct; every field the plugin reads is written below.
        let mut data: ProcessData = unsafe { std::mem::zeroed() };
        data.symbolicSampleSize = SymbolicSampleSizes_::kSample32 as i32;
        data.numSamples = 0;
        data.inputParameterChanges = changes.as_ptr();
        // SAFETY: every pointer in `data` lives to the end of the call.
        assert_eq!(unsafe { c.process(&mut data) }, kResultOk);
    }

    #[test]
    fn a_parameter_flush_with_no_samples_reaches_the_next_block() {
        // review 6421392492 (4) and its adversarial pass: a host flushes Arp On in a call with no
        // samples, then plays a chord without sending it again: the synth arpeggiates it. The
        // same when the flush comes while processing is off and the host deactivates and
        // activates again before playing, and a state saved after the flush keeps it
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let setup = || ProcessSetup {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            maxSamplesPerBlock: 256,
            sampleRate: 48_000.0,
        };
        let on = |c: &Component| c.audio.lock().unwrap().processor.param(ParamId(rawdawg_synthesizer::arp::P_ON));
        let arp_on = vec![(rawdawg_synthesizer::arp::P_ON, vec![(0, 1.0)])];
        for reactivated in [false, true] {
            let c = Component::new(synth).unwrap();
            // SAFETY: the host's calls, in their order.
            unsafe {
                assert_eq!(c.setupProcessing(&mut setup()), kResultOk);
                assert_eq!(c.setActive(1), kResultOk);
                assert_eq!(c.setProcessing(1), kResultOk);
            }
            assert_eq!(on(&c), Some(0.0), "off at first");
            if reactivated {
                // SAFETY: as above.
                unsafe { assert_eq!(c.setProcessing(0), kResultOk) };
                flush(&c, arp_on.clone());
                // SAFETY: as above.
                unsafe {
                    assert_eq!(c.setActive(0), kResultOk);
                    assert_eq!(c.setActive(1), kResultOk);
                    assert_eq!(c.setProcessing(1), kResultOk);
                }
            } else {
                flush(&c, arp_on.clone());
                // a state saved before the next block keeps the flushed value
                let saved = c.state_bytes().expect("state");
                let mut fresh = synth.make().unwrap();
                fresh.load_state(&saved).unwrap();
                assert_eq!(fresh.param(ParamId(rawdawg_synthesizer::arp::P_ON)), Some(1.0), "the saved state keeps Arp On");
            }
            block(&c, vec![note(true, 60, 1, 0.8), note(true, 64, 2, 0.8)], 0.0, 256);
            assert_eq!(on(&c), Some(1.0), "reactivated {reactivated}: the flushed Arp On took effect in the first block");
        }
    }

    /// An active, processing component of `plugin` with blocks of up to 256.
    fn running(plugin: &'static ExportedPlugin) -> Component {
        let c = Component::new(plugin).unwrap();
        let mut setup = ProcessSetup {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            maxSamplesPerBlock: 256,
            sampleRate: 48_000.0,
        };
        // SAFETY: the host's calls, in their order.
        unsafe {
            assert_eq!(c.setupProcessing(&mut setup), kResultOk);
            assert_eq!(c.setActive(1), kResultOk);
            assert_eq!(c.setProcessing(1), kResultOk);
        }
        c
    }

    #[test]
    fn many_idle_flushes_keep_the_last_value_and_the_next_blocks_room() {
        // review 6421546961 (4): 20 000 flushes of the gate while stopped, then a last, distinct
        // value, then the first audio block with a key: the gate is the last value, and the key
        // sounds, nothing refused for want of room
        use rawdawg_synthesizer::arp::P_GATE;
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let c = running(synth);
        for k in 0..20_000 {
            flush(&c, vec![(P_GATE, vec![(0, f64::from(k % 7) / 10.0)])]);
        }
        flush(&c, vec![(P_GATE, vec![(0, 0.95)])]);
        let heard = block(&c, vec![note(true, 60, 1, 0.8)], 0.0, 256);
        let gate = c.audio.lock().unwrap().processor.param(ParamId(P_GATE)).unwrap();
        // (stored as the gate it means, read back normalized: within a step; the others were 0.6 at most)
        assert!((gate - 0.95).abs() < 0.01, "the last value: {gate}");
        assert!(heard > 0.01, "the key sounds");
    }

    #[test]
    fn a_state_save_leaves_the_sounding_processor_and_what_is_queued_alone() {
        // review 6421546961 (1): the arpeggiator on (Latch off), C4 held. A block a state
        // operation locked out holds C4's key-up, then Latch On. A state saved before the next
        // block saves the values the host was answered for (Latch On, review 6426295402), on a
        // copy, and leaves the sounding processor as it is (Latch off: the queued Latch On
        // reaches it in order): replayed in order, the key-up comes before Latch On, and C4 goes
        use rawdawg_synthesizer::arp::P_LATCH;
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let mut p = synth.make().unwrap();
        p.set_param(ParamId(rawdawg_synthesizer::arp::P_ON), 1.0);
        let c = running(synth);
        assert_eq!(c.load_bytes(p.save_state()), kResultOk);
        let beats = |b: usize| b as f64 * 256.0 / 24_000.0;
        block(&c, vec![note(true, 60, 1, 0.8)], 0.0, 256);
        let mut heard = 0.0f32;
        for b in 1..40 {
            heard = heard.max(block(&c, vec![], beats(b), 256));
        }
        assert!(heard > 0.01, "the arpeggio plays");
        {
            let _held = c.audio.lock().unwrap();
            block_with(&c, vec![note(false, 60, 1, 0.0)], vec![(P_LATCH, vec![(100, 1.0)])], beats(40), 256);
        }
        let saved = c.state_bytes().expect("state");
        let mut fresh = synth.make().unwrap();
        fresh.load_state(&saved).unwrap();
        assert_eq!(fresh.param(ParamId(P_LATCH)), Some(1.0), "the save has the value the host was answered for");
        assert_eq!(c.audio.lock().unwrap().processor.param(ParamId(P_LATCH)), Some(0.0), "the sounding processor waits for it in order");
        let mut last = 0.0f32;
        for b in 41..160 {
            let p = block(&c, vec![], beats(b), 256);
            if b >= 100 {
                last = last.max(p);
            }
        }
        assert_eq!(last, 0.0, "C4's key-up came before Latch On: it went");
    }

    #[test]
    fn a_flushed_wrapper_value_is_saved_and_a_flush_during_a_save_is_kept() {
        // review 6421546961 (1): an effect's flushed mix is in a state saved before the next
        // block; a flush while a save holds the audio state is kept, and reaches the processor
        let effect = catalogue().iter().find(|p| !p.is_synth() && p.has_mix).expect("an effect with a mix");
        let c = running(effect);
        flush(&c, vec![(WRAP_MIX, vec![(0, 0.25)])]);
        let saved = c.state_bytes().expect("state");
        let parsed = rawdawg_plugin_api::wrap::parse_state(effect.native_type_id, &saved).unwrap();
        assert_eq!(parsed.mix, Some(0.25), "the flushed mix is saved");
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let c = running(synth);
        {
            let _saving = c.audio.lock().unwrap();
            flush(&c, vec![(rawdawg_synthesizer::arp::P_ON, vec![(0, 1.0)])]);
        }
        block(&c, vec![], 0.0, 256);
        assert_eq!(c.audio.lock().unwrap().processor.param(ParamId(rawdawg_synthesizer::arp::P_ON)), Some(1.0), "the flush reached the processor");
    }

    #[test]
    fn a_flushed_value_outlasts_a_reset_and_a_loaded_state_outlasts_older_flushes() {
        // the adversarial pass on review 6421546961: Arp On flushed, then a block a state
        // operation locked out (the value goes with its events), then a reset (processing off and
        // on): Arp On still reaches the processor. And a gate flushed before a state loads with
        // another gate: the loaded gate plays
        use rawdawg_synthesizer::arp::{P_GATE, P_ON};
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let c = running(synth);
        flush(&c, vec![(P_ON, vec![(0, 1.0)])]);
        {
            let _held = c.audio.lock().unwrap();
            block(&c, vec![], 0.0, 256);
        }
        // SAFETY: the host's calls, in their order.
        unsafe {
            assert_eq!(c.setProcessing(0), kResultOk);
            assert_eq!(c.setProcessing(1), kResultOk);
        }
        block(&c, vec![], 0.0, 256);
        assert_eq!(c.audio.lock().unwrap().processor.param(ParamId(P_ON)), Some(1.0), "Arp On outlasts the reset");
        let c = running(synth);
        flush(&c, vec![(P_GATE, vec![(0, 0.9)])]);
        let mut p = synth.make().unwrap();
        p.set_param(ParamId(P_GATE), 0.2);
        let loaded = p.param(ParamId(P_GATE)).unwrap();
        assert_eq!(c.load_bytes(p.save_state()), kResultOk);
        block(&c, vec![], 0.0, 256);
        assert_eq!(c.audio.lock().unwrap().processor.param(ParamId(P_GATE)), Some(loaded), "the loaded gate, not the older flush");
    }

    #[test]
    fn the_tail_is_the_release_once_the_arpeggiator_is_off() {
        // review 6421392492 (5): the arpeggiator on, the tail is infinite (it starts notes after
        // silences of its own); switched off with a note sounding, the tail is the amp release
        // still to sound, not none
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let mut p = synth.make().unwrap();
        p.set_param(ParamId(rawdawg_synthesizer::arp::P_ON), 1.0);
        let c = Component::new(synth).unwrap();
        assert_eq!(c.load_bytes(p.save_state()), kResultOk);
        let mut setup = ProcessSetup {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            maxSamplesPerBlock: 256,
            sampleRate: 48_000.0,
        };
        // SAFETY: the host's calls, in their order.
        unsafe {
            assert_eq!(c.setupProcessing(&mut setup), kResultOk);
            assert_eq!(c.setActive(1), kResultOk);
            assert_eq!(c.setProcessing(1), kResultOk);
        }
        block(&c, vec![note(true, 60, 1, 0.8)], 0.0, 256);
        // SAFETY: a host's query.
        assert_eq!(unsafe { c.getTailSamples() }, kInfiniteTail, "on: infinite");
        block_with(&c, vec![], vec![(rawdawg_synthesizer::arp::P_ON, vec![(0, 0.0)])], 256.0 / 24_000.0, 256);
        // SAFETY: as above.
        let tail = unsafe { c.getTailSamples() };
        assert!(tail > 0 && tail < kInfiniteTail, "off: the release still to sound: {tail}");
    }

    #[test]
    fn a_skipped_blocks_events_play_before_the_next_blocks_own() {
        // review 6405732212 (1): the arpeggiator on, C4's note-on in a block a state operation
        // locked out, then Off at the start of the next block: C4 went into the arpeggiator,
        // and Off ended it there (the key stays silent until pressed again). Played after Off,
        // it would sound on as a direct note
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let mut p = synth.make().unwrap();
        p.set_param(ParamId(rawdawg_synthesizer::arp::P_ON), 1.0);
        let c = Component::new(synth).unwrap();
        assert_eq!(c.load_bytes(p.save_state()), kResultOk);
        let mut setup = ProcessSetup {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            maxSamplesPerBlock: 256,
            sampleRate: 48_000.0,
        };
        // SAFETY: the host's calls, in their order.
        unsafe {
            assert_eq!(c.setupProcessing(&mut setup), kResultOk);
            assert_eq!(c.setActive(1), kResultOk);
            assert_eq!(c.setProcessing(1), kResultOk);
        }
        let beats = |b: usize| b as f64 * 256.0 / 24_000.0;
        block(&c, vec![], 0.0, 256);
        {
            let _held = c.audio.lock().unwrap();
            block(&c, vec![note(true, 60, 1, 0.8)], beats(1), 256);
        }
        block_with(&c, vec![], vec![(rawdawg_synthesizer::arp::P_ON, vec![(0, 0.0)])], beats(2), 256);
        let mut last = 0.0f32;
        for b in 3..80 {
            let p = block(&c, vec![], beats(b), 256);
            if b >= 50 {
                last = last.max(p);
            }
        }
        assert_eq!(last, 0.0, "the key went into the arpeggiator, and Off ended it");
        // the same when the operation was a state load with other arpeggiator settings (the
        // synth then takes them at the next block's start, with the parameters that lead it)
        let mut q = synth.make().unwrap();
        q.set_param(ParamId(rawdawg_synthesizer::arp::P_ON), 1.0);
        q.set_param(ParamId(rawdawg_synthesizer::arp::P_MODE), 0.5);
        block_with(&c, vec![], vec![(rawdawg_synthesizer::arp::P_ON, vec![(0, 1.0)])], beats(80), 256);
        {
            let _held = c.audio.lock().unwrap();
            block(&c, vec![note(true, 64, 2, 0.8)], beats(81), 256);
        }
        assert_eq!(c.load_bytes(q.save_state()), kResultOk);
        block_with(&c, vec![], vec![(rawdawg_synthesizer::arp::P_ON, vec![(0, 0.0)])], beats(82), 256);
        let mut last = 0.0f32;
        for b in 83..160 {
            let p = block(&c, vec![], beats(b), 256);
            if b >= 130 {
                last = last.max(p);
            }
        }
        assert_eq!(last, 0.0, "after a state load too");
    }

    /// One block of `input` (both channels) through the effect `c`; its left output.
    fn effect_block(c: &Component, input: &[f32]) -> Vec<f32> {
        let frames = input.len();
        let (mut il, mut ir) = (input.to_vec(), input.to_vec());
        let (mut l, mut r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        let mut ins = [il.as_mut_ptr(), ir.as_mut_ptr()];
        let mut outs = [l.as_mut_ptr(), r.as_mut_ptr()];
        // SAFETY: plain C structs; every field the plugin reads is written below.
        let mut in_bus: AudioBusBuffers = unsafe { std::mem::zeroed() };
        in_bus.numChannels = 2;
        in_bus.__field0.channelBuffers32 = ins.as_mut_ptr();
        // SAFETY: as above.
        let mut out_bus: AudioBusBuffers = unsafe { std::mem::zeroed() };
        out_bus.numChannels = 2;
        out_bus.__field0.channelBuffers32 = outs.as_mut_ptr();
        // SAFETY: as above.
        let mut data: ProcessData = unsafe { std::mem::zeroed() };
        data.symbolicSampleSize = SymbolicSampleSizes_::kSample32 as i32;
        data.numSamples = frames as i32;
        data.numInputs = 1;
        data.inputs = &mut in_bus;
        data.numOutputs = 1;
        data.outputs = &mut out_bus;
        // SAFETY: every pointer in `data` lives to the end of the call.
        assert_eq!(unsafe { c.process(&mut data) }, kResultOk);
        l
    }

    #[test]
    fn an_effects_state_loaded_while_active_keeps_the_latency_the_host_was_told() {
        // review 6405732212 (2): the limiter active with 1 ms of lookahead (48 frames), bypassed;
        // a bypassed state with 10 ms loaded while active. The host was told 48 frames, and the
        // bypass path delays by 48: both stay so (a new latency needs the host's restart)
        let limiter = catalogue().iter().find(|p| p.native_type_id == rawdawg_effects::dynamics::limiter::TYPE_ID).expect("limiter");
        let state_with = |lookahead: f32, bypass: bool| {
            let mut p = limiter.make().unwrap();
            p.set_param(ParamId(rawdawg_effects::dynamics::limiter::P_LOOKAHEAD), lookahead);
            save_envelope(limiter.native_type_id, &p.save_state(), bypass, 1.0).unwrap()
        };
        let state = |lookahead: f32| state_with(lookahead, true);
        let c = Component::new(limiter).unwrap();
        assert_eq!(c.load_bytes(state(0.0)), kResultOk);
        let mut setup = ProcessSetup {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            maxSamplesPerBlock: 256,
            sampleRate: 48_000.0,
        };
        // SAFETY: the host's calls, in their order.
        let told = unsafe {
            assert_eq!(c.setupProcessing(&mut setup), kResultOk);
            assert_eq!(c.setActive(1), kResultOk);
            assert_eq!(c.setProcessing(1), kResultOk);
            c.getLatencySamples()
        };
        assert_eq!(told, 48);
        effect_block(&c, &[0.0; 256]);
        assert_eq!(c.load_bytes(state(1.0)), kResultOk);
        // SAFETY: a host's query.
        assert_eq!(unsafe { c.getLatencySamples() }, told, "the latency the host was told");
        let mut impulse = vec![0.0f32; 256];
        impulse[0] = 0.5;
        let out = effect_block(&c, &impulse);
        let at = out.iter().position(|v| v.abs() > 0.25).expect("the impulse comes through the bypass");
        assert_eq!(at as u32, told, "delayed by the latency the host was told");
        // and through the limiter itself (not bypassed): its lookahead stays the one reported
        // until the host restarts it (the review's adversarial pass: it moved to 480 frames)
        assert_eq!(c.load_bytes(state_with(1.0, false)), kResultOk);
        effect_block(&c, &[0.0; 1024]);
        let out = effect_block(&c, &impulse);
        let at = out.iter().position(|v| v.abs() > 0.1).expect("the impulse comes through the limiter");
        assert_eq!(at as u32, told, "the limiter delays by the latency the host was told");
    }

    /// [`effect_block`] with parameter changes `(id, [(offset, normalized)])`.
    fn effect_block_with(c: &Component, input: &[f32], params: Vec<(u32, Vec<(i32, f64)>)>) -> Vec<f32> {
        let queues = params.into_iter().map(|(id, points)| ComWrapper::new(HostQueue { id, points }).to_com_ptr::<IParamValueQueue>().unwrap()).collect();
        let changes = ComWrapper::new(HostChanges { queues }).to_com_ptr::<IParameterChanges>().unwrap();
        let frames = input.len();
        let (mut il, mut ir) = (input.to_vec(), input.to_vec());
        let (mut l, mut r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        let mut ins = [il.as_mut_ptr(), ir.as_mut_ptr()];
        let mut outs = [l.as_mut_ptr(), r.as_mut_ptr()];
        // SAFETY: plain C structs; every field the plugin reads is written below.
        let mut in_bus: AudioBusBuffers = unsafe { std::mem::zeroed() };
        in_bus.numChannels = 2;
        in_bus.__field0.channelBuffers32 = ins.as_mut_ptr();
        // SAFETY: as above.
        let mut out_bus: AudioBusBuffers = unsafe { std::mem::zeroed() };
        out_bus.numChannels = 2;
        out_bus.__field0.channelBuffers32 = outs.as_mut_ptr();
        // SAFETY: as above.
        let mut data: ProcessData = unsafe { std::mem::zeroed() };
        data.symbolicSampleSize = SymbolicSampleSizes_::kSample32 as i32;
        data.numSamples = frames as i32;
        data.numInputs = 1;
        data.inputs = &mut in_bus;
        data.numOutputs = 1;
        data.outputs = &mut out_bus;
        data.inputParameterChanges = changes.as_ptr();
        // SAFETY: every pointer in `data` lives to the end of the call.
        assert_eq!(unsafe { c.process(&mut data) }, kResultOk);
        l
    }

    #[test]
    fn a_rejected_state_keeps_the_values_waiting_and_an_accepted_one_supersedes_them() {
        // review 6426266594 (4): the EQ's output gain and the wrapper's bypass flushed to
        // distinct values; a state of an effect-state version the EQ does not take is refused,
        // and the next block plays the flushed values. Flushed again, a state the EQ takes
        // supersedes them. The same for the synth: Arp On flushed, a state it refuses, Arp On plays
        use rawdawg_effects::eq::{P_OUTPUT, TYPE_ID};
        let eq = catalogue().iter().find(|p| p.native_type_id == TYPE_ID).expect("eq");
        let output = |c: &Component| c.audio.lock().unwrap().processor.param(ParamId(P_OUTPUT)).unwrap();
        let c = running(eq);
        let value = if output(&c) > 0.5 { 0.2 } else { 0.8 };
        let pending = vec![(P_OUTPUT, vec![(0, f64::from(value))]), (WRAP_BYPASS, vec![(0, 1.0)])];
        flush(&c, pending.clone());
        let refused = save_envelope(TYPE_ID, br#"{"version":99,"params":{}}"#, false, 1.0).unwrap();
        assert_eq!(c.load_bytes(refused), kResultFalse);
        effect_block(&c, &[0.0; 256]);
        assert_eq!(output(&c), value, "the flushed output gain plays");
        assert!(c.bypass.load(Ordering::Relaxed), "the flushed bypass plays");
        flush(&c, pending);
        let mut p = eq.make().unwrap();
        p.set_param(ParamId(P_OUTPUT), 0.5);
        let loaded = p.param(ParamId(P_OUTPUT)).unwrap();
        assert_eq!(c.load_bytes(save_envelope(TYPE_ID, &p.save_state(), false, 1.0).unwrap()), kResultOk);
        effect_block(&c, &[0.0; 256]);
        assert_eq!(output(&c), loaded, "the loaded output gain");
        assert!(!c.bypass.load(Ordering::Relaxed), "the loaded bypass");
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let c = running(synth);
        flush(&c, vec![(rawdawg_synthesizer::arp::P_ON, vec![(0, 1.0)])]);
        assert_eq!(c.load_bytes(b"not a state".to_vec()), kResultFalse);
        block(&c, vec![], 0.0, 256);
        assert_eq!(c.audio.lock().unwrap().processor.param(ParamId(rawdawg_synthesizer::arp::P_ON)), Some(1.0), "the flushed Arp On plays");
    }

    #[test]
    fn a_save_sees_the_values_answered_for_through_a_skipped_block() {
        // review 6426295402: Arp Off; Arp On flushed; a save has it. A callback skipped (a state
        // operation holds the audio state), with no values of its own; a second save, before any
        // block plays, still has Arp On. A skipped callback's own value (a gate) is in the next
        // save too. And an effect's flushed bypass and mix, through a skipped callback
        use rawdawg_synthesizer::arp::{P_GATE, P_ON};
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let saved = |c: &Component, id: u32| {
            let mut fresh = synth.make().unwrap();
            fresh.load_state(&c.state_bytes().expect("state")).unwrap();
            fresh.param(ParamId(id)).unwrap()
        };
        let c = running(synth);
        flush(&c, vec![(P_ON, vec![(0, 1.0)])]);
        assert_eq!(saved(&c, P_ON), 1.0, "the first save");
        {
            let _held = c.audio.lock().unwrap();
            block(&c, vec![], 0.0, 256);
        }
        assert_eq!(c.skipped_blocks(), 1);
        assert_eq!(saved(&c, P_ON), 1.0, "the second save, the callback skipped");
        let mut p = synth.make().unwrap();
        p.set_param(ParamId(P_GATE), 0.9);
        let gate = p.param(ParamId(P_GATE)).unwrap();
        {
            let _held = c.audio.lock().unwrap();
            block_with(&c, vec![], vec![(P_GATE, vec![(10, 0.9)])], 0.0, 256);
        }
        assert_eq!(saved(&c, P_GATE), gate, "the skipped callback's gate");
        assert_eq!(saved(&c, P_ON), 1.0, "and Arp On");
        block(&c, vec![], 0.0, 256);
        assert_eq!(c.audio.lock().unwrap().processor.param(ParamId(P_ON)), Some(1.0), "then played");
        assert_eq!(c.audio.lock().unwrap().processor.param(ParamId(P_GATE)), Some(gate), "in order");
        let effect = catalogue().iter().find(|p| !p.is_synth() && p.has_mix).expect("an effect with a mix");
        let c = running(effect);
        flush(&c, vec![(WRAP_BYPASS, vec![(0, 1.0)]), (WRAP_MIX, vec![(0, 0.25)])]);
        {
            let _held = c.audio.lock().unwrap();
            effect_block(&c, &[0.0; 256]);
        }
        for save in 0..2 {
            let parsed = rawdawg_plugin_api::wrap::parse_state(effect.native_type_id, &c.state_bytes().expect("state")).unwrap();
            assert_eq!((parsed.bypass, parsed.mix), (Some(true), Some(0.25)), "save {save}: the flushed bypass and mix");
        }
    }

    #[test]
    fn queued_notes_play_after_a_load_and_end_with_a_reset_during_one() {
        // review 6426266594 (2): (a) C4's attack in a callback skipped while a state operation
        // holds the audio state (the arpeggiator off), then a state loads: the next block plays
        // C4 (a load keeps the queued notes, in order). (b) The same attack queued, and the host
        // switches processing off while the operation still holds the audio state, then on: the
        // reset ended it, and it never sounds
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let state = synth.make().unwrap().save_state();
        for reset in [false, true] {
            let c = running(synth);
            block(&c, vec![], 0.0, 256);
            {
                let _held = c.audio.lock().unwrap();
                block(&c, vec![note(true, 60, 1, 0.8)], 0.0, 256);
                if reset {
                    // SAFETY: the host's call.
                    unsafe { assert_eq!(c.setProcessing(0), kResultOk) };
                }
            }
            if reset {
                // SAFETY: as above.
                unsafe { assert_eq!(c.setProcessing(1), kResultOk) };
            } else {
                assert_eq!(c.load_bytes(state.clone()), kResultOk);
            }
            let mut heard = 0.0f32;
            for _ in 0..8 {
                heard = heard.max(block(&c, vec![], 0.0, 256));
            }
            if reset {
                assert_eq!(heard, 0.0, "the reset ended the queued attack");
            } else {
                assert!(heard > 0.01, "the queued attack plays after the load");
            }
        }
    }

    #[test]
    fn a_save_reads_the_processor_the_wrapper_and_the_values_waiting_at_one_moment() {
        // review 6426295402: one thread plays blocks of an effect with a mix that each set its
        // first parameter and the wrapper's mix to the same value (each block plays, or is
        // skipped while a save holds the audio state and waits); another saves meanwhile. Every
        // save has the two values of one block: never the parameter of one and the mix of another.
        // The player plays at least 4000 blocks and goes on until one of them has met a save:
        // whether a save holds the lock when a block comes depends on the scheduler (on one busy
        // core 4000 blocks often met none), so the count alone did not make the test see one
        let effect = catalogue().iter().find(|p| !p.is_synth() && p.has_mix).expect("an effect with a mix");
        let id = effect.make().unwrap().descriptors()[0].id.0;
        let as_param = |v: f32| {
            let mut p = effect.make().unwrap();
            p.set_param(ParamId(id), v);
            p.param(ParamId(id)).unwrap()
        };
        let c = std::sync::Arc::new(running(effect));
        let player = {
            let c = c.clone();
            std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                let mut k = 0u32;
                while k < 4000 || (c.skipped_blocks() == 0 && std::time::Instant::now() < deadline) {
                    k += 1;
                    let v = f64::from(k % 97 + 1) / 128.0;
                    effect_block_with(&c, &[0.0; 16], vec![(id, vec![(0, v)]), (WRAP_MIX, vec![(0, v)])]);
                }
            })
        };
        let (mut saves, mut checked) = (0, 0);
        while !player.is_finished() || saves == 0 {
            let bytes = c.state_bytes().expect("state");
            let parsed = rawdawg_plugin_api::wrap::parse_state(effect.native_type_id, &bytes).unwrap();
            let mut p = effect.make().unwrap();
            p.load_state(&parsed.processor).unwrap();
            let value = p.param(ParamId(id)).unwrap();
            let mix = parsed.mix.unwrap();
            if mix != 1.0 {
                assert_eq!(value, as_param(mix), "save {saves}: one block's values");
                checked += 1;
            }
            saves += 1;
        }
        assert!(checked > 0, "saves after the first block");
        player.join().unwrap();
        assert!(c.skipped_blocks() > 0, "some blocks met a save ({saves} saves)");
    }

    #[test]
    fn a_saves_reading_of_the_values_waiting_waits_for_a_write_under_way() {
        // review 6426295402: the processing thread writes two values in one write (a skipped
        // block's parameter and mix); a save reading meanwhile reads both or neither, never one
        let flushed = std::sync::Arc::new(Flushed::new(vec![1, 2]));
        flushed.write(|| {
            flushed.set(1, 0.1, 0, false);
            flushed.set(2, 0.1, 0, false);
        });
        let (mid, go) = (std::sync::Arc::new(std::sync::Barrier::new(2)), std::sync::Arc::new(std::sync::Barrier::new(2)));
        let writer = {
            let (f, mid, go) = (flushed.clone(), mid.clone(), go.clone());
            std::thread::spawn(move || {
                f.write(|| {
                    f.set(1, 0.7, 0, false);
                    mid.wait();
                    go.wait();
                    f.set(2, 0.7, 0, false);
                });
            })
        };
        mid.wait();
        let reader = {
            let f = flushed.clone();
            std::thread::spawn(move || {
                let mut out = Vec::new();
                f.snapshot(0, &mut out);
                out
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!reader.is_finished(), "the save waits for the write under way");
        go.wait();
        writer.join().unwrap();
        assert_eq!(reader.join().unwrap(), [(1, 0.7), (2, 0.7)], "and reads both of its values");
    }

    #[test]
    fn a_block_between_a_resets_count_and_the_processor_taking_it_plays_what_was_queued() {
        // review 6426266594's adversarial pass: C4's attack in a skipped callback; the host
        // switches processing off while a block holds the audio state (the reset is counted, and
        // left to the next block); that block plays the queued attack (the processor has not
        // reset yet: it comes before the reset), and the next block takes the reset, which ends it
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let c = running(synth);
        block(&c, vec![], 0.0, 256);
        {
            let _held = c.audio.lock().unwrap();
            block(&c, vec![note(true, 60, 1, 0.8)], 0.0, 256);
        }
        // (as `setProcessing(0)` does while a block holds the audio state: counted, then due)
        c.count_reset();
        let heard = block(&c, vec![], 0.0, 256);
        assert!(heard > 0.01, "the queued attack plays, before the reset: {heard}");
        c.reset_due.store(true, Ordering::Release);
        block(&c, vec![], 0.0, 256);
        let mut after = 0.0f32;
        for _ in 0..4 {
            after = after.max(block(&c, vec![], 0.0, 256));
        }
        assert_eq!(after, 0.0, "the reset ended it");
    }

    /// The synth running, its arpeggiator on (sixteenths, `latch`).
    fn arpeggiating(latch: bool) -> Component {
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let mut p = synth.make().unwrap();
        p.set_param(ParamId(rawdawg_synthesizer::arp::P_ON), 1.0);
        p.set_param(ParamId(rawdawg_synthesizer::arp::P_LATCH), if latch { 1.0 } else { 0.0 });
        let c = running(synth);
        assert_eq!(c.load_bytes(p.save_state()), kResultOk);
        c
    }

    /// A parameter of the synth's outside the arpeggiator, and `n` points of it at its value.
    fn unrelated_points(n: usize) -> Vec<(u32, Vec<(i32, f64)>)> {
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let p = synth.make().unwrap();
        let d = p.descriptors().iter().find(|d| !(rawdawg_synthesizer::arp::P_ON..=rawdawg_synthesizer::arp::P_LATCH).contains(&d.id.0)).unwrap();
        vec![(d.id.0, vec![(0, f64::from(p.param(d.id).unwrap())); n])]
    }

    fn beats(b: usize) -> f64 {
        b as f64 * 256.0 / 24_000.0
    }

    /// The loudest sample of blocks `from..to` (nothing sent).
    fn heard(c: &Component, from: usize, to: usize) -> f32 {
        (from..to).map(|b| block(c, vec![], beats(b), 256)).fold(0.0, f32::max)
    }

    #[test]
    fn what_a_load_or_reset_superseded_in_skipped_blocks_takes_no_room_from_later_ones() {
        // Skipped callbacks fill the deferred queue: (load) the other events' allowance with
        // parameter points; (resets) both allowances with notes and releases. A state loads, or
        // processing goes off and on (with the audio state free: the reset taken; held: the reset
        // due at the next block). One more callback is skipped, with C4's attack: what the load or
        // the reset ended takes no room, so C4 plays, and its key-up, skipped too, ends it
        use rawdawg_types::limits::{MAX_BLOCK_EVENTS, RELEASE_ALLOWANCE};
        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let state = synth.make().unwrap().save_state();
        for case in ["load", "reset taken", "reset due"] {
            let c = running(synth);
            block(&c, vec![], 0.0, 256);
            {
                let _held = c.audio.lock().unwrap();
                if case == "load" {
                    block_with(&c, vec![], unrelated_points(MAX_BLOCK_EVENTS), 0.0, 256);
                } else {
                    let mut old: Vec<Event> = (0..MAX_BLOCK_EVENTS as i32).map(|k| note(true, 40, 10 + k, 0.8)).collect();
                    old.extend((0..RELEASE_ALLOWANCE as i32).map(|k| note(false, 40, 10 + k, 0.0)));
                    block(&c, old, 0.0, 256);
                }
                if case == "reset due" {
                    // SAFETY: the host's calls.
                    unsafe {
                        assert_eq!(c.setProcessing(0), kResultOk);
                        assert_eq!(c.setProcessing(1), kResultOk);
                    }
                }
            }
            match case {
                "load" => assert_eq!(c.load_bytes(state.clone()), kResultOk),
                // SAFETY: the host's calls.
                "reset taken" => unsafe {
                    assert_eq!(c.setProcessing(0), kResultOk);
                    assert_eq!(c.setProcessing(1), kResultOk);
                },
                _ => {}
            }
            {
                let _held = c.audio.lock().unwrap();
                block(&c, vec![note(true, 60, 1, 0.8)], 0.0, 256);
            }
            assert!(heard(&c, 0, 8) > 0.01, "{case}: the new attack plays");
            {
                let _held = c.audio.lock().unwrap();
                block(&c, vec![note(false, 60, 1, 0.0)], 0.0, 256);
            }
            let _ = heard(&c, 0, 280);
            assert_eq!(heard(&c, 280, 300), 0.0, "{case}: and its key-up ends it");
        }
    }

    #[test]
    fn a_flushed_value_keeps_its_place_among_skipped_events_and_takes_none_of_their_room() {
        // (a) Arp on, Latch off, C4 held. A skipped callback fills the other events' allowance
        // with points unrelated to the arpeggiator; Latch On is flushed (no samples); a skipped
        // callback has C4's key-up. Latch went on before the key-up: the arpeggio goes on once
        // blocks play. (b) Arp off: one place of the allowance left, a value flushed, then a
        // skipped callback with C4's attack: the flushed value takes no place, and C4 plays
        use rawdawg_types::limits::MAX_BLOCK_EVENTS;
        let c = arpeggiating(false);
        block(&c, vec![note(true, 60, 1, 0.8)], beats(0), 256);
        {
            let _held = c.audio.lock().unwrap();
            block_with(&c, vec![], unrelated_points(MAX_BLOCK_EVENTS), beats(1), 256);
        }
        flush(&c, vec![(rawdawg_synthesizer::arp::P_LATCH, vec![(0, 1.0)])]);
        {
            let _held = c.audio.lock().unwrap();
            block(&c, vec![note(false, 60, 1, 0.0)], beats(2), 256);
        }
        assert!(heard(&c, 100, 200) > 0.01, "Latch kept C4: the arpeggio goes on");

        let synth = catalogue().iter().find(|p| p.is_synth()).expect("synth");
        let c = running(synth);
        block(&c, vec![], 0.0, 256);
        {
            let _held = c.audio.lock().unwrap();
            block_with(&c, vec![], unrelated_points(MAX_BLOCK_EVENTS - 1), 0.0, 256);
        }
        flush(&c, unrelated_points(1));
        {
            let _held = c.audio.lock().unwrap();
            block(&c, vec![note(true, 60, 1, 0.8)], 0.0, 256);
        }
        assert!(heard(&c, 0, 8) > 0.01, "the attack keeps its place: C4 plays");
    }

    /// A VST3 volume note expression (normalized: 0.25 is 0 dB) for the note `id`.
    fn volume(id: i32, v: f64) -> Event {
        // SAFETY: a plain C struct; every field the event type uses is written below.
        let mut e: Event = unsafe { std::mem::zeroed() };
        e.r#type = Event_::EventTypes_::kNoteExpressionValueEvent as u16;
        e.__field0.noteExpressionValue = NoteExpressionValueEvent { typeId: NoteExpressionTypeIDs_::kVolumeTypeID, noteId: id, value: v };
        e
    }

    #[test]
    fn a_silent_attack_arpeggiates_silently_until_its_volume_rises_and_its_key_up_ends_it() {
        // Arp on, an audible patch. A note-on of velocity 0 (with a host id, and without) held
        // through many steps: every step is silent. With an id, a volume of 0 dB raises the
        // steps after it; the key-up ends the press: nothing plays after, and a volume sent then
        // raises nothing. An audible attack is heard (the patch sounds)
        let c = arpeggiating(false);
        block(&c, vec![note(true, 60, 3, 0.8)], beats(0), 256);
        assert!(heard(&c, 1, 60) > 0.01, "the patch sounds");
        for id in [7, -1] {
            let c = arpeggiating(false);
            block(&c, vec![note(true, 60, id, 0.0)], beats(0), 256);
            assert_eq!(heard(&c, 1, 100), 0.0, "id {id}: every step of a silent attack is silent");
            if id >= 0 {
                block(&c, vec![volume(id, 0.25)], beats(100), 256);
                assert!(heard(&c, 101, 160) > 0.01, "id {id}: the volume raises the steps after it");
            }
            block(&c, vec![note(false, 60, id, 0.0)], beats(160), 256);
            let _ = heard(&c, 161, 260);
            assert_eq!(heard(&c, 260, 300), 0.0, "id {id}: the key-up ends the press");
            if id >= 0 {
                block(&c, vec![volume(id, 0.25)], beats(300), 256);
                assert_eq!(heard(&c, 301, 400), 0.0, "id {id}: and nothing is left to raise");
            }
        }
    }

    #[test]
    fn a_skipped_key_up_and_the_next_blocks_attack_act_in_their_order() {
        // Arp and Latch on: C4 played; its key-up in a callback a state operation locked out;
        // E4 pressed at the start of the next block. The key-up came first: E4 starts a chord of
        // its own and every step after is E4, as when the callback is not skipped
        use rawdawg_dsp::analysis::dominant_frequency;
        for skipped in [false, true] {
            let c = arpeggiating(true);
            block(&c, vec![note(true, 60, 1, 0.8)], beats(0), 256);
            let _ = heard(&c, 1, 40);
            {
                let _held = skipped.then(|| c.audio.lock().unwrap());
                block(&c, vec![note(false, 60, 1, 0.0)], beats(40), 256);
            }
            let mut out = Vec::new();
            for b in 41..140 {
                let events = if b == 41 { vec![note(true, 64, 2, 0.8)] } else { vec![] };
                out.extend(block_samples(&c, events, vec![], beats(b), 256));
            }
            let mut steps = 0;
            for w in out.as_chunks::<4096>().0 {
                if w.iter().fold(0.0f32, |m, v| m.max(v.abs())) > 0.02 {
                    let f = dominant_frequency(w, 48_000.0);
                    assert!((f - 329.6).abs() < 15.0, "skipped {skipped}: only E4 plays: {f}");
                    steps += 1;
                }
            }
            assert!(steps > 3, "skipped {skipped}: E4 arpeggiates");
        }
    }
}
