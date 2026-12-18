//! The plugin editor (CLAP `gui` extension, PLUGIN_API.md §2, ADR 0006).
//!
//! The editor is `rawdawg_ui::PluginEditorUi` in a native child window of the host's parent
//! (X11 on Linux, Win32 on Windows). It is ticked on the host's main thread by CLAP
//! `timer-support`. On Linux a host without `timer-support` is told the GUI is unsupported,
//! so it falls back to its generic controls instead of showing a frozen editor. On Windows,
//! without host timers, a Win32 timer on the editor window ticks it from the host's message
//! loop.
//!
//! Edits made in the editor update the main-thread state at once, and are queued in
//! [`PendingEdits`] for the audio thread to apply (as sample-accurate parameter events) and to
//! report to the host as CLAP output events with gestures, so the host records automation.
//! While the plugin is inactive, the main-thread `params.flush` reports them instead. A state
//! the host loads replaces the edits made before it: they are neither applied nor reported.

use crate::{Core, MainThread};
use clack_extensions::gui::{AspectRatioStrategy, GuiApiType, GuiConfiguration, GuiResizeHints, GuiSize, PluginGuiImpl, Window};
use clack_extensions::params::HostParams;
use clack_extensions::timer::{HostTimer, PluginTimerImpl, TimerId};
use clack_plugin::prelude::*;
use rawdawg_types::{ParamDescriptor, ParamId};
use rawdawg_ui::plugin_editor::{DEFAULT_SIZE, MIN_SIZE, ParamPort, PluginEditorUi};
use rawdawg_ui::window::Parent;
use rawdawg_ui::{Editor, Tick};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub(crate) const BEGIN: u8 = 1;
pub(crate) const VALUE: u8 = 2;
pub(crate) const END: u8 = 4;
/// In place of `VALUE` when [`PendingEdits::drain`] drops a value a load replaced.
pub(crate) const REPLACED: u8 = 8;

/// The values an edit count takes ([`Tag::seq`]): 13 bits, so a slot's marks fit in the same
/// word as its value and tag ([`PendingEdits`]).
pub(crate) const SEQ_MASK: u16 = 0x1FFF;
/// The marks of what a slot has not given yet, in [`PendingEdits`]' word: a value, and the
/// start and end of a gesture.
const UNTAKEN: u64 = 1 << 47;
const GESTURE_BEGIN: u64 = 1 << 46;
const GESTURE_END: u64 = 1 << 45;
const GESTURES: u64 = GESTURE_BEGIN | GESTURE_END;
const MARKS: u64 = UNTAKEN | GESTURES;

/// The gesture marks of `earlier` then `later`, as one: a gesture that begins before the end of
/// the one before was taken continues it (the end goes, and the begin), so the host never gets
/// an end before the begin it closes.
fn after(earlier: u64, later: u64) -> u64 {
    let (earlier, later) = (earlier & GESTURES, later & GESTURES);
    if earlier & GESTURE_END != 0 && later & GESTURE_BEGIN != 0 { (earlier & !GESTURE_END) | (later & !GESTURE_BEGIN) } else { earlier | later }
}

/// The edit count after `seq`.
pub(crate) fn next_seq(seq: u16) -> u16 {
    seq.wrapping_add(1) & SEQ_MASK
}

/// Editor repaint / input rate (ms between host timer ticks).
const TICK_MS: u32 = 16;

/// Whether load generation `a` came after `b` (they count loads and wrap).
pub(crate) fn later(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) > 0
}

/// What a value carries across the threads ([`crate::Core`]): the load generation it belongs
/// to, and the parameter's editor-edit count it includes (an edit's own number; for a value the
/// audio thread played, the number of the last edit of that parameter it had applied). The
/// count wraps at [`SEQ_MASK`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Tag {
    pub generation: u16,
    pub seq: u16,
}

/// Latest value per parameter, lock-free, with its [`Tag`] and the editor's gestures. One
/// thread writes: the editor's main thread for [`crate::Core::edits`], the audio thread for what
/// it played. One thread takes them (for the editor's, the audio thread or, while inactive, the
/// main thread: CLAP never runs both flushes at once). Everything a slot has to give is taken in
/// one step: a value at most once, and with the gesture marks published before it, so a value
/// never comes before the begin of its gesture or after its end; what is written meanwhile
/// stays for the next take.
pub(crate) struct PendingEdits {
    ids: Vec<u32>,
    /// Per slot, one word: the tag (generation in bits 48–63, the edit count in bits 32–44), the
    /// marks (`UNTAKEN` bit 47, `GESTURE_BEGIN` 46, `GESTURE_END` 45) and the value's bits (low
    /// half).
    words: Vec<AtomicU64>,
    /// Per slot, a word the taker took and holds back for a load it does not have yet (0: none).
    /// Only the taker reads and writes it, so holding back never contends with the writer.
    held: Vec<AtomicU64>,
    any: AtomicBool,
}

/// `earlier` (a word held back) then `later` (one taken after it), as one word: the later value
/// if there is one, and the gesture marks of both in order.
fn merged(earlier: u64, later: u64) -> u64 {
    let value = if later & UNTAKEN != 0 { later & !GESTURES } else { earlier & !GESTURES };
    value | after(earlier, later)
}

impl PendingEdits {
    pub(crate) fn new(ids: impl Iterator<Item = u32>) -> Self {
        let mut ids: Vec<u32> = ids.collect();
        ids.sort_unstable();
        ids.dedup();
        Self { words: ids.iter().map(|_| AtomicU64::new(0)).collect(), held: ids.iter().map(|_| AtomicU64::new(0)).collect(), ids, any: AtomicBool::new(false) }
    }

    /// The number of slots.
    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    /// The slot of `id` (queues made from the same ids share slots).
    pub(crate) fn slot(&self, id: u32) -> Option<usize> {
        self.ids.binary_search(&id).ok()
    }

    /// Change slot `i`'s word (the writer's side), then say something waits. The writer may
    /// retry while the taker takes: only the editor's (main) thread writes this way.
    fn publish(&self, i: usize, f: impl Fn(u64) -> u64) {
        let _ = self.words[i].try_update(Ordering::AcqRel, Ordering::Acquire, |w| Some(f(w)));
        self.any.store(true, Ordering::Release);
    }

    /// Record an editor value in slot `i`: after the gesture marks already there (main thread).
    pub(crate) fn push_value(&self, i: usize, value: f32, tag: Tag) {
        let word = Self::word(value, tag);
        self.publish(i, |w| word | (w & GESTURES));
    }

    /// Record a value the audio thread played in slot `i`, in one store (no gestures here, and
    /// nothing to retry on the audio thread).
    pub(crate) fn push_played(&self, i: usize, value: f32, tag: Tag) {
        self.words[i].store(Self::word(value, tag), Ordering::Release);
        self.any.store(true, Ordering::Release);
    }

    fn word(value: f32, tag: Tag) -> u64 {
        u64::from(tag.generation) << 48 | u64::from(tag.seq & SEQ_MASK) << 32 | UNTAKEN | u64::from(value.to_bits())
    }

    /// Record the start (`BEGIN`) or end (`END`) of a gesture on `id`.
    pub(crate) fn push_gesture(&self, id: u32, flag: u8) {
        let Some(i) = self.slot(id) else { return };
        let mark = if flag & BEGIN != 0 {
            GESTURE_BEGIN
        } else if flag & END != 0 {
            GESTURE_END
        } else {
            return;
        };
        self.publish(i, |w| (w & !GESTURES) | after(w, mark));
    }

    /// Take what slot `i` has to give: its word as it was, its marks cleared at once.
    fn take(&self, i: usize) -> u64 {
        let word = self.words[i].fetch_and(!MARKS, Ordering::AcqRel);
        #[cfg(test)]
        tests::after_take(i);
        word
    }

    pub(crate) fn pending(&self) -> bool {
        self.any.load(Ordering::Acquire)
    }

    /// Take the pending values for generation `current`: `f(slot, id, flags, latest value, its
    /// tag)`, each value once, with the gestures published before it. Allocation-free. A value
    /// of an earlier generation was replaced by a load: it comes as `REPLACED` instead of
    /// `VALUE` (its gestures still go). A value of a later generation was made after a load that
    /// `current` does not have yet: the taker holds it back, with its gestures, for a later
    /// call, and what is written meanwhile follows it. A fixed number of steps per slot.
    pub(crate) fn drain(&self, current: u16, mut f: impl FnMut(usize, u32, u8, f32, Tag)) {
        if !self.any.swap(false, Ordering::AcqRel) {
            return;
        }
        let mut kept = false;
        for (i, id) in self.ids.iter().enumerate() {
            let taken = self.take(i);
            let held = self.held[i].load(Ordering::Relaxed);
            if taken & MARKS == 0 && held == 0 {
                continue;
            }
            let word = if held == 0 { taken } else { merged(held, taken) };
            let tag = Tag { generation: (word >> 48) as u16, seq: (word >> 32) as u16 & SEQ_MASK };
            let untaken = word & UNTAKEN != 0;
            if untaken && later(tag.generation, current) {
                self.held[i].store(word, Ordering::Relaxed);
                kept = true;
                continue;
            }
            self.held[i].store(0, Ordering::Relaxed);
            let mut flags = 0;
            for (mark, flag) in [(GESTURE_BEGIN, BEGIN), (UNTAKEN, VALUE), (GESTURE_END, END)] {
                if word & mark != 0 {
                    flags |= flag;
                }
            }
            if untaken && tag.generation != current {
                flags = flags & !VALUE | REPLACED;
            }
            f(i, *id, flags, f32::from_bits(word as u32), tag);
        }
        if kept {
            self.any.store(true, Ordering::Release);
        }
    }
}

/// The editor's view of the plugin's parameters.
pub(crate) struct ClapPort {
    core: Arc<Core>,
    descriptors: Vec<ParamDescriptor>,
}

impl ParamPort for ClapPort {
    fn descriptors(&self) -> Vec<ParamDescriptor> {
        self.descriptors.clone()
    }
    fn value(&self, id: ParamId) -> Option<f32> {
        self.core.value(id.0)
    }
    fn begin_edit(&self, id: ParamId) {
        self.core.edits.push_gesture(id.0, BEGIN);
    }
    fn edit(&self, id: ParamId, normalized: f32) {
        self.core.edit(id.0, normalized.clamp(0.0, 1.0));
    }
    fn end_edit(&self, id: ParamId) {
        self.core.edits.push_gesture(id.0, END);
    }
}

/// Editor state of one plugin instance (main thread only).
#[derive(Default)]
pub(crate) struct GuiState {
    created: bool,
    scale: f32,
    /// Size in points.
    size: (u32, u32),
    editor: Option<Rc<RefCell<Editor>>>,
    timer: Option<TimerId>,
}

#[cfg(target_os = "linux")]
fn platform_api() -> GuiApiType<'static> {
    GuiApiType::X11
}

#[cfg(target_os = "windows")]
fn platform_api() -> GuiApiType<'static> {
    GuiApiType::WIN32
}

impl MainThread<'_> {
    fn host_timer(&self) -> Option<HostTimer> {
        self.host.get_extension::<HostTimer>()
    }

    fn physical(&self, logical: (u32, u32), scale: f32) -> GuiSize {
        GuiSize { width: (logical.0 as f32 * scale).round() as u32, height: (logical.1 as f32 * scale).round() as u32 }
    }

    /// Tick the editor and tell the host about edits waiting to be reported.
    fn tick_editor(&self) -> Option<Tick> {
        let editor = self.gui.borrow().editor.clone()?;
        let tick = editor.borrow_mut().tick();
        if self.shared.edits.pending()
            && let Some(params) = self.host.get_extension::<HostParams>()
        {
            params.request_flush(&self.host.shared());
        }
        Some(tick)
    }
}

impl PluginGuiImpl for MainThread<'_> {
    fn is_api_supported(&self, configuration: GuiConfiguration) -> bool {
        configuration.api_type == platform_api() && !configuration.is_floating && (cfg!(target_os = "windows") || self.host_timer().is_some())
    }

    fn get_preferred_api(&self) -> Option<GuiConfiguration<'_>> {
        let c = GuiConfiguration { api_type: platform_api(), is_floating: false };
        self.is_api_supported(c).then_some(c)
    }

    fn create(&self, configuration: GuiConfiguration) -> Result<(), PluginError> {
        if !self.is_api_supported(configuration) {
            return Err(PluginError::Message("this editor needs an embedded x11 / win32 window and, on Linux, host timer support"));
        }
        let mut gui = self.gui.borrow_mut();
        *gui = GuiState { created: true, scale: 1.0, size: DEFAULT_SIZE, editor: None, timer: None };
        Ok(())
    }

    fn destroy(&self) {
        let (timer, editor) = {
            let mut gui = self.gui.borrow_mut();
            gui.created = false;
            (gui.timer.take(), gui.editor.take())
        };
        if let (Some(id), Some(t)) = (timer, self.host_timer()) {
            let _ = t.unregister_timer(&self.host, id);
        }
        // dropping the editor ends a gesture still in progress and destroys the window
        drop(editor);
        if self.shared.edits.pending()
            && let Some(params) = self.host.get_extension::<HostParams>()
        {
            params.request_flush(&self.host.shared());
        }
    }

    fn set_scale(&self, scale: f64) -> Result<(), PluginError> {
        let scale = scale as f32;
        if !scale.is_finite() || scale <= 0.25 {
            return Err(PluginError::Message("unsupported scale"));
        }
        let mut gui = self.gui.borrow_mut();
        gui.scale = scale.min(4.0);
        if let Some(e) = &gui.editor {
            let mut e = e.borrow_mut();
            e.set_scale(scale);
            let _ = e.set_logical_size(gui.size.0, gui.size.1);
        }
        Ok(())
    }

    fn get_size(&self) -> Option<GuiSize> {
        let gui = self.gui.borrow();
        gui.created.then(|| self.physical(gui.size, gui.scale))
    }

    fn can_resize(&self) -> bool {
        true
    }

    fn get_resize_hints(&self) -> Option<GuiResizeHints> {
        Some(GuiResizeHints { can_resize_horizontally: true, can_resize_vertically: true, strategy: AspectRatioStrategy::Disregard })
    }

    fn adjust_size(&self, size: GuiSize) -> Option<GuiSize> {
        let scale = self.gui.borrow().scale.max(0.25);
        let min = self.physical(MIN_SIZE, scale);
        Some(GuiSize { width: size.width.max(min.width), height: size.height.max(min.height) })
    }

    fn set_size(&self, size: GuiSize) -> Result<(), PluginError> {
        let mut gui = self.gui.borrow_mut();
        let scale = gui.scale.max(0.25);
        gui.size = (((size.width as f32 / scale).round() as u32).max(MIN_SIZE.0), ((size.height as f32 / scale).round() as u32).max(MIN_SIZE.1));
        if let Some(e) = &gui.editor {
            e.borrow_mut().set_logical_size(gui.size.0, gui.size.1).map_err(|_| PluginError::Message("resize failed"))?;
        }
        Ok(())
    }

    fn set_parent(&self, window: Window) -> Result<(), PluginError> {
        // `c_ulong` is 32 bits on Windows and 64 on Linux: only the platform's branch is built
        #[cfg(target_os = "windows")]
        let parent = Parent::Win32(window.as_win32_hwnd().ok_or(PluginError::Message("expected a win32 parent window"))? as isize);
        #[cfg(not(target_os = "windows"))]
        let parent = Parent::X11(window.as_x11_handle().ok_or(PluginError::Message("expected an x11 parent window"))? as u32);
        let (size, scale) = {
            let gui = self.gui.borrow();
            if !gui.created {
                return Err(PluginError::Message("set_parent before create"));
            }
            (gui.size, gui.scale)
        };
        let wrapper = rawdawg_plugin_api::wrap::wrapper_descriptors(self.shared.is_synth, self.shared.has_mix);
        let descriptors: Vec<ParamDescriptor> = {
            let main = self.shared.main().ok_or(PluginError::Message("state lock poisoned"))?;
            main.processor.descriptors().iter().filter(|d| !d.flags.hidden).chain(wrapper.iter()).copied().collect()
        };
        let port = ClapPort { core: self.shared.core.clone(), descriptors };
        let ui = PluginEditorUi::new(self.shared.exported.name.clone(), port).with_visual(rawdawg_plugin_api::visuals::visual_for(&self.shared.exported.clap_id));
        let editor = Editor::open(parent, size, scale, &self.shared.exported.name, Box::new(ui)).map_err(|_| PluginError::Message("cannot open the editor window"))?;
        let editor = Rc::new(RefCell::new(editor));
        let timer = match self.host_timer() {
            Some(t) => Some(t.register_timer(&self.host, TICK_MS).map_err(|_| PluginError::Message("host refused the editor timer"))?),
            None => {
                // only reachable on Windows (is_api_supported): tick from a Win32 timer
                #[cfg(target_os = "windows")]
                {
                    let weak = Rc::downgrade(&editor);
                    editor.borrow_mut().window_mut().set_timer(
                        TICK_MS,
                        Box::new(move || {
                            if let Some(e) = weak.upgrade()
                                && let Ok(mut e) = e.try_borrow_mut()
                            {
                                e.tick();
                            }
                        }),
                    );
                }
                None
            }
        };
        let mut gui = self.gui.borrow_mut();
        gui.editor = Some(editor);
        gui.timer = timer;
        Ok(())
    }

    fn set_transient(&self, _window: Window) -> Result<(), PluginError> {
        Err(PluginError::Message("the editor is embedded only"))
    }

    fn show(&self) -> Result<(), PluginError> {
        if let Some(e) = &self.gui.borrow().editor {
            e.borrow_mut().set_visible(true).map_err(|_| PluginError::Message("show failed"))?;
        }
        Ok(())
    }

    fn hide(&self) -> Result<(), PluginError> {
        if let Some(e) = &self.gui.borrow().editor {
            e.borrow_mut().set_visible(false).map_err(|_| PluginError::Message("hide failed"))?;
        }
        Ok(())
    }
}

impl PluginTimerImpl for MainThread<'_> {
    fn on_timer(&self, timer_id: TimerId) {
        if self.gui.borrow().timer == Some(timer_id) {
            self.tick_editor();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;

    type Hook = Option<(usize, Box<dyn FnOnce()>)>;
    thread_local! {
        static AFTER_TAKE: RefCell<Hook> = const { RefCell::new(None) };
    }

    /// Run `f` once, on this thread, right after the next take of slot `slot`'s value: what
    /// another thread does between the take and what follows it.
    pub(crate) fn after_next_take(slot: usize, f: impl FnOnce() + 'static) {
        AFTER_TAKE.with(|h| *h.borrow_mut() = Some((slot, Box::new(f))));
    }

    pub(super) fn after_take(slot: usize) {
        let hook = AFTER_TAKE.with(|h| {
            let mut h = h.borrow_mut();
            if h.as_ref().is_some_and(|(s, _)| *s == slot) { h.take() } else { None }
        });
        if let Some((_, f)) = hook {
            f();
        }
    }

    fn tag(generation: u16, seq: u16) -> Tag {
        Tag { generation, seq }
    }

    /// `(id, flags, value)` of what `drain(current)` gives.
    fn drained(e: &PendingEdits, current: u16) -> Vec<(u32, u8, f32)> {
        let mut seen = Vec::new();
        e.drain(current, |_, id, flags, v, _| seen.push((id, flags, v)));
        seen
    }

    #[test]
    fn pending_edits_keep_the_latest_value_and_every_gesture_flag() {
        let e = PendingEdits::new([7u32, 3, 9, 3].into_iter());
        assert!(!e.pending());
        let (three, nine) = (e.slot(3).unwrap(), e.slot(9).unwrap());
        assert_eq!(e.slot(42), None, "unknown ids have no slot");
        e.push_gesture(3, BEGIN);
        e.push_value(three, 0.25, tag(0, 1));
        e.push_value(three, 0.75, tag(0, 2));
        e.push_gesture(3, END);
        e.push_value(nine, 1.0, tag(0, 1));
        assert!(e.pending());
        let mut seen = Vec::new();
        e.drain(0, |i, id, flags, v, t| seen.push((i, id, flags, v, t)));
        assert_eq!(seen, vec![(three, 3, BEGIN | VALUE | END, 0.75, tag(0, 2)), (nine, 9, VALUE, 1.0, tag(0, 1))]);
        assert!(!e.pending());
        assert!(drained(&e, 0).is_empty(), "drained once");
    }

    #[test]
    fn a_value_is_taken_once_and_one_written_during_a_take_waits_for_the_next() {
        let e = Arc::new(PendingEdits::new([1u32].into_iter()));
        e.push_value(0, 0.5, tag(0, 1));
        let writer = e.clone();
        after_next_take(0, move || writer.push_value(0, 0.25, tag(0, 2)));
        assert_eq!(drained(&e, 0), vec![(1, VALUE, 0.5)]);
        assert_eq!(drained(&e, 0), vec![(1, VALUE, 0.25)]);
        assert!(drained(&e, 0).is_empty() && !e.pending());
        // held back for a later load, and replaced while held: the latest value comes, once
        e.push_value(0, 0.7, tag(1, 3));
        let writer = e.clone();
        after_next_take(0, move || writer.push_value(0, 0.8, tag(1, 4)));
        assert!(drained(&e, 0).is_empty());
        assert_eq!(drained(&e, 1), vec![(1, VALUE, 0.8)]);
        assert!(drained(&e, 1).is_empty());
        // edit counts wrap within their bits
        assert_eq!(next_seq(SEQ_MASK), 0);
        e.push_value(0, 0.1, tag(2, SEQ_MASK));
        let mut tags = Vec::new();
        e.drain(2, |_, _, _, _, t| tags.push(t));
        assert_eq!(tags, vec![tag(2, SEQ_MASK)]);
    }

    #[test]
    fn a_value_comes_with_the_gesture_marks_written_before_it_and_never_before_its_begin() {
        let e = Arc::new(PendingEdits::new([1u32, 2].into_iter()));
        // a whole gesture written right after the take of its slot: all of it at the next take
        e.push_value(0, 0.5, tag(0, 1));
        let writer = e.clone();
        after_next_take(1, move || {
            writer.push_gesture(2, BEGIN);
            writer.push_value(1, 0.3, tag(0, 1));
            writer.push_gesture(2, END);
        });
        assert_eq!(drained(&e, 0), vec![(1, VALUE, 0.5)]);
        assert_eq!(drained(&e, 0), vec![(2, BEGIN | VALUE | END, 0.3)]);
        // a begin taken alone: the value and end come together after it
        e.push_gesture(2, BEGIN);
        assert_eq!(drained(&e, 0), vec![(2, BEGIN, 0.3)]);
        e.push_value(1, 0.4, tag(0, 2));
        e.push_gesture(2, END);
        assert_eq!(drained(&e, 0), vec![(2, VALUE | END, 0.4)]);
        // a gesture that begins before the end of the one before was taken continues it
        e.push_gesture(2, BEGIN);
        e.push_value(1, 0.5, tag(0, 3));
        e.push_gesture(2, END);
        e.push_gesture(2, BEGIN);
        e.push_value(1, 0.6, tag(0, 4));
        assert_eq!(drained(&e, 0), vec![(2, BEGIN | VALUE, 0.6)]);
        e.push_gesture(2, END);
        assert_eq!(drained(&e, 0), vec![(2, END, 0.6)]);
        // held back for a later load with its begin; its end, written meanwhile, follows it
        e.push_gesture(2, BEGIN);
        e.push_value(1, 0.7, tag(1, 5));
        let writer = e.clone();
        after_next_take(1, move || writer.push_gesture(2, END));
        assert!(drained(&e, 0).is_empty());
        assert_eq!(drained(&e, 1), vec![(2, BEGIN | VALUE | END, 0.7)]);
    }

    #[test]
    fn a_held_back_value_and_its_gestures_come_once_whatever_is_written_while_it_waits() {
        // review 6384993661: the taker holds a value back on its own side; the editor writing
        // to the same slot right after every take neither delays a take nor loses anything
        let e = Arc::new(PendingEdits::new([1u32].into_iter()));
        e.push_gesture(1, BEGIN);
        e.push_value(0, 0.1, tag(1, 1));
        for k in 0..50u16 {
            let writer = e.clone();
            after_next_take(0, move || {
                writer.push_value(0, 0.2 + f32::from(k) / 100.0, tag(1, k + 2));
                if k == 49 {
                    writer.push_gesture(1, END);
                }
            });
            assert!(drained(&e, 0).is_empty(), "held for load 1");
            assert!(e.pending());
        }
        assert_eq!(drained(&e, 1), vec![(1, BEGIN | VALUE | END, 0.2 + 49.0 / 100.0)]);
        assert!(drained(&e, 1).is_empty() && !e.pending());
        // a value the audio thread played is one store
        e.push_played(0, 0.9, tag(1, 0));
        assert_eq!(drained(&e, 1), vec![(1, VALUE, 0.9)]);
    }

    /// Checks what a taker gave across its drains, `(generation drained, flags, value)`: no
    /// value before its generation (1) is current, every value inside a gesture, begins and ends
    /// alternating; returns the last value given.
    fn delivered_in_order(given: &[(u16, u8, f32)]) -> Option<f32> {
        let mut open = false;
        let mut last = None;
        for &(generation, flags, value) in given {
            if flags & BEGIN != 0 {
                assert!(!open, "a begin inside a gesture: {given:?}");
                open = true;
            }
            if flags & VALUE != 0 {
                assert_eq!(generation, 1, "a value before its load: {given:?}");
                assert!(open, "a value outside its gesture: {given:?}");
                last = Some(value);
            }
            if flags & END != 0 {
                assert!(open, "an end before its begin: {given:?}");
                open = false;
            }
        }
        assert!(!open, "a gesture left open: {given:?}");
        last
    }

    #[test]
    fn a_begin_taken_before_its_value_comes_alone_and_the_rest_follows_at_the_load() {
        // review 6385591635: the taker comes between the begin and the value
        let e = Arc::new(PendingEdits::new([1u32].into_iter()));
        let mut given = Vec::new();
        e.push_gesture(1, BEGIN);
        let writer = e.clone();
        after_next_take(0, move || {
            writer.push_value(0, 0.5, tag(1, 1));
            writer.push_gesture(1, END);
        });
        e.drain(0, |_, _, flags, v, _| given.push((0, flags, v)));
        assert_eq!(given, vec![(0, BEGIN, 0.0)], "the begin, alone");
        e.drain(0, |_, _, flags, v, _| given.push((0, flags, v)));
        e.drain(1, |_, _, flags, v, _| given.push((1, flags, v)));
        assert_eq!(given[1..], [(1, VALUE | END, 0.5)]);
        assert_eq!(delivered_in_order(&given), Some(0.5));
    }

    #[test]
    fn a_taker_racing_a_writer_on_another_thread_ends_with_the_last_value_and_whole_gestures() {
        let e = Arc::new(PendingEdits::new([1u32].into_iter()));
        let writer = {
            let e = e.clone();
            std::thread::spawn(move || {
                for k in 0..20_000u16 {
                    e.push_gesture(1, BEGIN);
                    e.push_value(0, f32::from(k), tag(1, k & SEQ_MASK));
                    e.push_gesture(1, END);
                }
            })
        };
        let mut given = Vec::new();
        while !writer.is_finished() {
            e.drain(0, |_, _, flags, v, _| given.push((0, flags, v)));
        }
        writer.join().unwrap();
        e.drain(0, |_, _, flags, v, _| given.push((0, flags, v)));
        e.drain(1, |_, _, flags, v, _| given.push((1, flags, v)));
        assert_eq!(delivered_in_order(&given), Some(19_999.0));
        assert!(!e.pending());
    }

    #[test]
    fn a_load_drops_the_values_made_before_it_and_holds_back_the_values_made_after_it() {
        let e = PendingEdits::new([1u32, 2, 3].into_iter());
        e.push_gesture(1, BEGIN);
        e.push_value(0, 0.9, tag(4, 1)); // before load 5: replaced by it
        e.push_value(1, 0.5, tag(4, 1));
        e.push_value(1, 0.6, tag(5, 2)); // the latest value of 2 is after the load
        e.push_value(2, 0.7, tag(6, 1)); // after a load the taker does not have yet
        assert_eq!(drained(&e, 5), vec![(1, BEGIN | REPLACED, 0.9), (2, VALUE, 0.6)], "the gesture still goes, the replaced value marked");
        assert!(e.pending(), "3 waits");
        assert_eq!(drained(&e, 6), vec![(3, VALUE, 0.7)]);
        assert!(!e.pending());
        // generations wrap
        assert!(later(0, u16::MAX) && !later(u16::MAX, 0) && !later(3, 3));
    }
}
