//! Format-neutral view of a hosted plugin's main-thread instance, so the app and
//! the engine provider treat CLAP and VST3 instances alike.

use crate::clap::ClapInstance;
use crate::vst3::Vst3Instance;
use rawdawg_dsp::processor::{PrepareSpec, Processor};
use rawdawg_types::events::{EventKind, EventSource, PITCH_HOST_TAG, TimedEvent};
use std::cell::RefCell;
use std::collections::HashMap;

/// The next panic (an all-notes-off of every source, or a reset) in a block's events, sorted by
/// frame: the frame of the first one at a frame after `after` (any frame when `None`), and the
/// index to look from next. `from` is where the last call left off, so a block's panics are found
/// in one pass. The adapters split the block and reset the plugin at each one (ADR 0019: several
/// panics in a block each stop what sounds at their own frame, review 6365105478).
pub(crate) fn next_panic(events: &[TimedEvent], from: usize, after: Option<usize>, frames: usize) -> Option<(usize, usize)> {
    let last = frames.saturating_sub(1);
    events.iter().enumerate().skip(from).find_map(|(i, e)| {
        let at = (e.frame as usize).min(last);
        (matches!(e.kind, EventKind::AllNotesOff { source: None } | EventKind::Reset) && after.is_none_or(|a| at > a)).then_some((at, i + 1))
    })
}

/// Parameter writes made to a running plugin between blocks (`Processor::set_param`: a bypassed
/// insert's automation, the UI), delivered at the start of the next block, all at its first
/// frame: so only each parameter's latest value matters, and that is what is kept. One slot a
/// parameter, preallocated: every write is admitted (none refused), a later one replacing an
/// earlier one's value, so the plugin gets the value the host reads back (review 6385555528: a
/// queue of writes refused those past its length while the host took them as the plugin's
/// values). In the order the parameters were first written.
pub(crate) struct QueuedParams {
    values: Vec<Option<f32>>,
    order: Vec<u32>,
}

impl QueuedParams {
    /// Off the audio thread: allocates a slot for each of `params` parameters.
    pub(crate) fn new(params: usize) -> Self {
        Self { values: vec![None; params], order: Vec::with_capacity(params) }
    }

    /// Queue `value` for the parameter at descriptor `index` (its earlier queued value goes).
    pub(crate) fn set(&mut self, index: usize, value: f32) {
        let Some(slot) = self.values.get_mut(index) else { return };
        if slot.is_none() {
            self.order.push(index as u32);
        }
        *slot = Some(value);
    }

    /// The parameters queued (at most one entry each).
    pub(crate) fn len(&self) -> usize {
        self.order.len()
    }

    /// The `k`th queued parameter: (descriptor index, latest value).
    pub(crate) fn get(&self, k: usize) -> Option<(usize, f32)> {
        let i = *self.order.get(k)? as usize;
        Some((i, self.values[i]?))
    }

    pub(crate) fn clear(&mut self) {
        for &i in &self.order {
            self.values[i as usize] = None;
        }
        self.order.clear();
    }
}

/// Attacks known only by their pitch a hosted plugin may hold at once: a channel's note stage
/// holds at most `LEDGER_KEYS` (512) keys.
pub(crate) const PITCH_KEYS: usize = 512;

/// The ids an adapter gave the attacks known only by their pitch (a pitch id is a wildcard in a
/// plugin that addresses notes by id, review 6379441534): each attack gets an id of its own under
/// [`PITCH_HOST_TAG`], kept with its input address (source, MIDI channel, key) until its release,
/// which goes out under that id. A release addresses the oldest attack of its address, as the
/// note stage's ledger does, so the two agree on which attack it ends. Preallocated, bounded
/// ([`PITCH_KEYS`]), no allocation on the audio thread.
pub(crate) struct PitchIds {
    keys: Vec<(EventSource, u8, u8, u32)>,
    serial: u32,
}

impl PitchIds {
    /// Off the audio thread: allocates.
    pub(crate) fn new() -> Self {
        Self { keys: Vec::with_capacity(PITCH_KEYS), serial: 0 }
    }

    /// The id of a new attack of `source` on MIDI `channel` and `pitch`; `None` when the table is
    /// full (the attack is refused). An id still held is never given again.
    pub(crate) fn attack(&mut self, source: EventSource, channel: u8, pitch: u8) -> Option<u32> {
        if self.keys.len() >= PITCH_KEYS.min(self.keys.capacity()) {
            return None;
        }
        // (at most `PITCH_KEYS` ids are held: one of the next `PITCH_KEYS + 1` is free)
        let id = loop {
            let id = (PITCH_HOST_TAG << 24) | self.serial;
            self.serial = (self.serial + 1) & 0x00FF_FFFF;
            if !self.keys.iter().any(|k| k.3 == id) {
                break id;
            }
        };
        self.keys.push((source, channel, pitch, id));
        Some(id)
    }

    /// The id of the oldest attack of `source` on MIDI `channel` and `pitch`, which the release
    /// ends (it leaves the table); `None` when there is none.
    pub(crate) fn release(&mut self, source: EventSource, channel: u8, pitch: u8) -> Option<u32> {
        let i = self.keys.iter().position(|k| k.0 == source && k.1 == channel && k.2 == pitch)?;
        // (in order: the oldest stays first)
        Some(self.keys.remove(i).3)
    }

    /// A panic ended every note the plugin holds: their ids go with them, so a release after it
    /// finds none (a retrigger gets an id of its own, its key-up that id), and the table is never
    /// held full by notes no longer sounding (review 6381333743).
    pub(crate) fn clear(&mut self) {
        self.keys.clear();
    }
}

/// The events of frames `start..end` of a block, sorted by frame.
pub(crate) fn span_events(events: &[TimedEvent], start: usize, end: usize) -> &[TimedEvent] {
    let at = |frame: usize| events.partition_point(|e| (e.frame as usize) < frame);
    &events[at(start)..at(end)]
}

/// Longest readout taken from a plugin's own value text (characters).
pub const MAX_PARAM_TEXT_CHARS: usize = 48;

/// Readouts already asked of the plugin, by (parameter id, value), so the UI asks again
/// only for values it has not shown yet (the generic panel draws every row each frame, and
/// a choice list asks for every step). Bounded: cleared when it reaches
/// [`MAX_CACHED_TEXTS`]. Main thread only.
#[derive(Default)]
pub(crate) struct ParamTextCache(RefCell<HashMap<(u32, u32), Option<String>>>);

/// Entries kept before the readout cache starts over.
pub const MAX_CACHED_TEXTS: usize = 8192;

impl ParamTextCache {
    pub(crate) fn get_or(&self, id: u32, normalized: f32, ask: impl FnOnce() -> Option<String>) -> Option<String> {
        let key = (id, normalized.to_bits());
        if let Some(text) = self.0.borrow().get(&key) {
            return text.clone();
        }
        let text = ask();
        let mut map = self.0.borrow_mut();
        if map.len() >= MAX_CACHED_TEXTS {
            map.clear();
        }
        map.insert(key, text.clone());
        text
    }

    /// Forget every readout (after a state load, which can change how a plugin formats).
    pub(crate) fn clear(&self) {
        self.0.borrow_mut().clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.borrow().len()
    }
}

pub trait HostedInstance: Processor {
    /// Produce the realtime half for a plan compiled with `spec` (activating if needed).
    fn activate_for_rt(&mut self, spec: &PrepareSpec) -> Result<Box<dyn Processor>, String>;
    /// Take back realtime halves returned by dropped plans and deactivate.
    fn collect_returns(&mut self);
    /// Render without real-time limits from the next activation on (the copy an export plays,
    /// ADR 0025). `Err` with the reason when the plugin cannot: it only runs in real time.
    fn set_offline(&mut self) -> Result<(), String>;
    fn is_active(&self) -> bool;
    fn plugin_id(&self) -> &str;
    fn display_name(&self) -> &str;
    fn problem_count(&self) -> u32;
    fn refresh_values(&mut self);
    /// Whether the plugin has an editor rawDAWg can show in a window on this platform.
    fn has_editor(&self) -> bool {
        false
    }
    fn editor_is_open(&self) -> bool {
        false
    }
    /// Open the plugin's own editor in a rawDAWg window titled `title` (main thread).
    fn open_editor(&mut self, _title: &str) -> Result<(), String> {
        Err("rawDAWg cannot show this plugin's editor yet; use the controls in the panel".into())
    }
    /// Service an open editor; call every UI frame while it is open.
    fn editor_idle(&mut self) -> crate::clap::EditorIdle {
        crate::clap::EditorIdle::default()
    }
    fn close_editor(&mut self) {}
    /// The native id of the window holding an open editor (X11 window id / HWND).
    fn editor_window_id(&self) -> Option<u64> {
        None
    }
    /// `clap:<id>` / `vst3:<cid>`.
    fn live_id(&self) -> String {
        Processor::type_id(self).to_owned()
    }
}

impl HostedInstance for ClapInstance {
    fn activate_for_rt(&mut self, spec: &PrepareSpec) -> Result<Box<dyn Processor>, String> {
        ClapInstance::activate_for_rt(self, spec).map(|p| Box::new(p) as Box<dyn Processor>)
    }
    fn collect_returns(&mut self) {
        ClapInstance::collect_returns(self)
    }
    fn set_offline(&mut self) -> Result<(), String> {
        ClapInstance::set_offline(self)
    }
    fn is_active(&self) -> bool {
        ClapInstance::is_active(self)
    }
    fn plugin_id(&self) -> &str {
        ClapInstance::plugin_id(self)
    }
    fn display_name(&self) -> &str {
        &self.info.name
    }
    fn problem_count(&self) -> u32 {
        ClapInstance::problem_count(self)
    }
    fn refresh_values(&mut self) {
        ClapInstance::refresh_values(self)
    }
    fn has_editor(&self) -> bool {
        ClapInstance::has_editor(self)
    }
    fn editor_is_open(&self) -> bool {
        ClapInstance::editor_is_open(self)
    }
    fn open_editor(&mut self, title: &str) -> Result<(), String> {
        ClapInstance::open_editor(self, title)
    }
    fn editor_idle(&mut self) -> crate::clap::EditorIdle {
        ClapInstance::editor_idle(self)
    }
    fn close_editor(&mut self) {
        ClapInstance::close_editor(self)
    }
    fn editor_window_id(&self) -> Option<u64> {
        ClapInstance::editor_window_id(self)
    }
}

impl HostedInstance for Vst3Instance {
    fn activate_for_rt(&mut self, spec: &PrepareSpec) -> Result<Box<dyn Processor>, String> {
        Vst3Instance::activate_for_rt(self, spec).map(|p| Box::new(p) as Box<dyn Processor>)
    }
    fn collect_returns(&mut self) {
        Vst3Instance::collect_returns(self)
    }
    fn set_offline(&mut self) -> Result<(), String> {
        Vst3Instance::set_offline(self)
    }
    fn is_active(&self) -> bool {
        Vst3Instance::is_active(self)
    }
    fn plugin_id(&self) -> &str {
        Vst3Instance::plugin_id(self)
    }
    fn display_name(&self) -> &str {
        &self.info.name
    }
    fn problem_count(&self) -> u32 {
        Vst3Instance::problem_count(self)
    }
    fn refresh_values(&mut self) {
        Vst3Instance::refresh_values(self)
    }
    fn has_editor(&self) -> bool {
        Vst3Instance::has_editor(self)
    }
    fn editor_is_open(&self) -> bool {
        Vst3Instance::editor_is_open(self)
    }
    fn open_editor(&mut self, title: &str) -> Result<(), String> {
        Vst3Instance::open_editor(self, title)
    }
    fn editor_idle(&mut self) -> crate::clap::EditorIdle {
        Vst3Instance::editor_idle(self)
    }
    fn close_editor(&mut self) {
        Vst3Instance::close_editor(self)
    }
    fn editor_window_id(&self) -> Option<u64> {
        Vst3Instance::editor_window_id(self)
    }
}

/// Whether a mirror processor is a hosted plugin instance.
pub fn is_hosted(p: &dyn Processor) -> bool {
    let t = Processor::type_id(p);
    t.starts_with("clap:") || t.starts_with("vst3:")
}

/// Downcast a mirror to its hosted instance, for either format.
pub fn hosted_mut(p: &mut dyn Processor) -> Option<&mut dyn HostedInstance> {
    if !is_hosted(p) {
        return None;
    }
    let any = p.as_any_mut();
    if any.is::<ClapInstance>() {
        return any.downcast_mut::<ClapInstance>().map(|c| c as &mut dyn HostedInstance);
    }
    any.downcast_mut::<Vst3Instance>().map(|v| v as &mut dyn HostedInstance)
}

#[cfg(test)]
mod tests {
    use super::{MAX_CACHED_TEXTS, ParamTextCache};
    use std::cell::Cell;

    #[test]
    fn readout_cache_asks_once_per_value_and_stays_bounded() {
        let cache = ParamTextCache::default();
        let asked = Cell::new(0);
        let ask = |t: &str| {
            asked.set(asked.get() + 1);
            Some(t.to_owned())
        };
        assert_eq!(cache.get_or(1, 0.5, || ask("a")).as_deref(), Some("a"));
        assert_eq!(cache.get_or(1, 0.5, || ask("b")).as_deref(), Some("a"), "cached");
        assert_eq!(cache.get_or(1, 0.25, || ask("c")).as_deref(), Some("c"));
        assert_eq!(cache.get_or(2, 0.5, || None), None);
        assert_eq!(cache.get_or(2, 0.5, || ask("d")), None, "a missing text is cached too");
        assert_eq!(asked.get(), 2);
        for i in 0..(MAX_CACHED_TEXTS as u32 * 2) {
            cache.get_or(3, i as f32, || Some(String::new()));
            assert!(cache.len() <= MAX_CACHED_TEXTS);
        }
        cache.clear();
        assert_eq!(cache.len(), 0);
    }
}
