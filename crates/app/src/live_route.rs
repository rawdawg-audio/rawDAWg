//! The direct route from MIDI device threads to the audio engine.
//!
//! A note used to wait for the UI thread: the device thread queued it, the UI polled the queue
//! once per frame (16–33 ms apart) and only then sent it to the engine, and the jitter buffer
//! held every note by that worst case so their spacing stayed even. Here the device's own
//! thread places the event on the audio stream and queues it for the engine, so the latency is
//! one audio block plus a small margin, whatever the UI is doing (a slow frame, a file dialog).
//!
//! Threads: MIDI device threads and the UI thread share [`LiveRoute`] behind a mutex (neither
//! is real-time; the lock is held for a few instructions). The audio thread never touches it:
//! it pops the lock-free queue whose sending end lives here.
//!
//! **One ordered stream per source.** While the route has an engine and a channel, every timed
//! note event of a device goes through this one queue and nowhere else, so a release can never
//! overtake its note. When the queue is full the event is dropped (counted), and the source is
//! cancelled on the same queue (a reserved slot): everything of that device sent before the
//! drop is released, and its events resume after the cancellation. Ending a device (disable,
//! unplug) is a cancellation on the same queue too, sent after its thread has stopped.

use rawdawg_audio_engine::LiveInputSender;
use rawdawg_audio_engine::timing::{JitterBuffer, place_event};
use rawdawg_midi::{LiveTap, MidiClock, MidiTime, TapFactory};
use rawdawg_types::ChannelId;
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use std::sync::{Arc, Mutex, MutexGuard};

/// Notes the route remembers the channel of at once.
const MAX_SOUNDING: usize = 1024;

/// Rack channels the route remembers a held sustain pedal on at once.
const MAX_PEDALS: usize = 256;

/// A note the route sent to an engine channel and has not seen released.
#[derive(Clone, Copy)]
struct Sounding {
    source: EventSource,
    note_id: u32,
    pitch: u8,
    midi_channel: u8,
    channel: ChannelId,
}

/// The channel the note `note_id` of `source` went to (it is released now: forgotten).
fn take_sounding(sounding: &mut Vec<Sounding>, source: EventSource, note_id: u32) -> Option<ChannelId> {
    let i = sounding.iter().position(|s| s.source == source && s.note_id == note_id)?;
    Some(sounding.swap_remove(i).channel)
}

/// Where an ended device's releases go: each note-off to the channel its note went to (the
/// selected one may have changed since), the selected channel for one the route does not know;
/// the device's notes are forgotten.
fn release_targets(sounding: &mut Vec<Sounding>, selected: Option<ChannelId>, source: EventSource, releases: &[TimedEvent]) -> Vec<(ChannelId, TimedEvent)> {
    let targets = releases
        .iter()
        .filter(|e| e.source == source)
        .filter_map(|ev| {
            let channel = match ev.kind {
                EventKind::NoteOff { note_id, .. } => take_sounding(sounding, source, note_id).or(selected),
                _ => selected,
            };
            channel.map(|c| (c, *ev))
        })
        .collect();
    sounding.retain(|s| s.source != source);
    targets
}

/// Controllers the UI handles itself, by the rule the UI maps them with
/// (`App::handle_midi_control`): a mapping matches a CC number, a device by name (or any) and a
/// MIDI channel (or any). While MIDI learn waits, every controller is the UI's.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UiControls {
    pub learn: bool,
    pub mapped: Vec<UiControl>,
}

/// One mapped controller ([`UiControls`]).
#[derive(Clone, Debug, PartialEq)]
pub struct UiControl {
    /// The device's name, `None` for any device.
    pub device: Option<String>,
    /// The MIDI channel (0–15), `None` for any.
    pub channel: Option<u8>,
    pub cc: u8,
}

impl UiControls {
    /// Whether the UI handles controller `cc` on MIDI channel `channel` of the device named
    /// `device`. Everything else travels with the notes, in the device's order.
    pub fn takes(&self, device: Option<&str>, channel: u8, cc: u8) -> bool {
        self.learn || self.mapped.iter().any(|m| m.cc == cc && m.device.as_deref().is_none_or(|d| Some(d) == device) && m.channel.is_none_or(|c| c == channel))
    }
}

#[derive(Default)]
struct RouteState {
    /// The running engine's live input and its sample rate.
    target: Option<(LiveInputSender, u32)>,
    /// The channel live input plays (the selected one).
    channel: Option<ChannelId>,
    /// Controllers the UI handles itself.
    ui_controls: UiControls,
    /// Notes the route sent and has not seen released, with the channel each went to: a
    /// note-off goes where its note-on went, also after another channel was selected.
    /// Bounded ([`MAX_SOUNDING`]); a note beyond it is released on the selected channel.
    sounding: Vec<Sounding>,
    /// (source, MIDI channel, rack channel) of every sustain pedal (CC 64) the route sent down
    /// and has not sent up there: a pedal-up (for a pedal-up or a Reset All Controllers, CC 121,
    /// which lifts it) goes to each of them, also after another channel was selected, or notes
    /// the pedal holds there would sound on. Bounded ([`MAX_PEDALS`]); a pedal beyond it lifts on the
    /// selected channel only.
    pedals: Vec<(EventSource, u8, ChannelId)>,
    /// Sources that lost an event to a full queue and were cancelled for it: until one of
    /// their events fits again, the rest are dropped without another cancellation (one per
    /// overflow, so a noisy device cannot use up the reserve).
    overflowed: Vec<EventSource>,
    /// Cancellations owed but not queued yet (the queue was completely full), in order. Each
    /// is an exact position in its source's stream: until it is queued, that source's events
    /// are dropped, so it covers everything the source sent before and nothing after.
    owed: Vec<EventSource>,
    /// Counts the engines the route was connected to: a device's timing belongs to one
    /// engine's stream clock and starts over with the next.
    generation: u64,
}

/// What a device's thread keeps to place its events: its clock mapped onto the process clock,
/// its jitter buffer, and the stream frame of its last event.
#[derive(Default)]
pub struct SourceTiming {
    /// The device's name, for the controllers the UI maps by device.
    device: Option<String>,
    clock: MidiClock,
    jitter: JitterBuffer,
    /// The engine generation `jitter` and `last_frame` were measured on.
    generation: u64,
    last_frame: Option<u64>,
}

impl SourceTiming {
    /// The frame for an event placed at `placed`: never before the source's previous event and
    /// never on its frame. Events of one frame are sorted by kind (releases first), so a note-on
    /// and its note-off on one frame (two messages of one USB packet carry the same timestamp)
    /// would leave the note stuck; one frame later (21 µs at 48 kHz) keeps the source's order.
    fn after_last(&mut self, placed: u64) -> u64 {
        let frame = self.last_frame.map_or(placed, |last| placed.max(last + 1));
        self.last_frame = Some(frame);
        frame
    }
}

#[derive(Default)]
pub struct LiveRoute {
    state: Mutex<RouteState>,
}

impl LiveRoute {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> MutexGuard<'_, RouteState> {
        // a panic elsewhere must not silence the keyboard: the state is plain data
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Point the route at a running engine.
    pub fn connect(&self, sender: LiveInputSender, sample_rate: u32) {
        let mut st = self.lock();
        st.target = Some((sender, sample_rate));
        // a new engine: a new stream clock (it starts at frame 0), and nothing of the old one's
        // to cancel
        st.generation += 1;
        st.overflowed.clear();
        st.owed.clear();
        st.sounding.clear();
        st.pedals.clear();
    }

    /// End a device that was disabled or unplugged (call it once its thread has stopped),
    /// ordered after every event it sent through the route: first a note-off for each note it
    /// held (`releases`, each on the MIDI channel it was played on: what a hosted plugin
    /// understands), then the cancellation of the source (which also ends sustained notes and
    /// notes whose note-off was lost, in rawDAWg's instruments). `false` when no engine is
    /// connected: the caller cancels another way.
    pub fn end_source(&self, source: EventSource, releases: &[TimedEvent]) -> bool {
        let mut st = self.lock();
        let selected = st.channel;
        let RouteState { target, overflowed, owed, sounding, .. } = &mut *st;
        let Some((sender, _)) = target.as_mut() else { return false };
        Self::queue_owed(sender, owed);
        // at the next block's start: after the device's events placed so far, or (one still
        // held for later) before it, and then the cancellation drops that one
        let at = sender.status().block_stamp().map_or(0, |s| s.start_frame + u64::from(s.frames));
        for (channel, ev) in release_targets(sounding, selected, source, releases) {
            // a full queue refuses the rest (counted); the cancellation still ends them in
            // rawDAWg's instruments
            if !sender.send_event(channel, ev, at) {
                break;
            }
        }
        overflowed.retain(|s| *s != source);
        if !owed.contains(&source) {
            owed.push(source);
        }
        Self::queue_owed(sender, owed);
        true
    }

    /// Queue the cancellations still owed, as far as there is room. The UI thread calls it
    /// every frame, so a stopped device's cancellation goes out without any event from it.
    pub fn flush(&self) {
        let mut st = self.lock();
        let RouteState { target, owed, .. } = &mut *st;
        if let Some((sender, _)) = target.as_mut() {
            Self::queue_owed(sender, owed);
        }
    }

    fn queue_owed(sender: &mut LiveInputSender, owed: &mut Vec<EventSource>) {
        while let Some(&source) = owed.first() {
            if !sender.send_cancel(source) {
                return;
            }
            owed.remove(0);
        }
    }

    /// No engine runs: nothing plays a device's events (the UI shows the keys).
    pub fn disconnect(&self) {
        self.lock().target = None;
    }

    #[cfg(test)]
    pub fn is_connected(&self) -> bool {
        self.lock().target.is_some()
    }

    /// Items waiting in the connected engine's live queue (0 without one).
    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.lock().target.as_ref().map_or(0, |(s, _)| s.capacity() - s.free_slots())
    }

    /// What the UI last decided: the channel that plays and the controllers it keeps.
    #[cfg(test)]
    pub fn destination(&self) -> (Option<ChannelId>, UiControls) {
        let st = self.lock();
        (st.channel, st.ui_controls.clone())
    }

    /// What the UI decides each frame: the channel that plays, and the controllers it keeps.
    pub fn set_destination(&self, channel: Option<ChannelId>, ui_controls: &UiControls) {
        let mut st = self.lock();
        st.channel = channel;
        if st.ui_controls != *ui_controls {
            st.ui_controls = ui_controls.clone();
        }
    }

    /// The tap of the MIDI device named `device`: its timing lives on its thread.
    pub fn tap(self: &Arc<Self>, device: &str) -> LiveTap {
        let route = self.clone();
        let mut timing = SourceTiming { device: Some(device.to_owned()), ..SourceTiming::default() };
        Box::new(move |event, time| route.deliver(&mut timing, event, time))
    }

    pub fn tap_factory(self: &Arc<Self>) -> TapFactory {
        let route = self.clone();
        Arc::new(move |_source, name| route.tap(name))
    }

    /// Place a timed event on the audio stream and queue it for the engine. `true` when the
    /// route took the event (queued it, or dropped it on overflow: counted, and the source is
    /// cancelled), and also when there is nothing to play it: no channel selected, or no engine
    /// (audio is off or restarting). The UI then shows the key and plays nothing. Such an
    /// event was left to the UI at first, which played it a frame later: by then a restarted
    /// engine could be connected and have the key's note-off directly, and the note-on played
    /// behind it sounded for good (independent review of 6180048666). `false` leaves the event
    /// to the UI thread, only where the UI is the right place: a controller the UI handles, or
    /// an event rawDAWg made itself (untimed).
    pub fn deliver(&self, timing: &mut SourceTiming, event: &TimedEvent, time: MidiTime) -> bool {
        if time.is_untimed() {
            return false;
        }
        let mut st = self.lock();
        if let EventKind::Control { cc, .. } = event.kind
            && st.ui_controls.takes(timing.device.as_deref(), event.channel, cc)
        {
            return false;
        }
        Self::place(&mut st, timing, event, time);
        true
    }

    /// A controller [`Self::deliver`] left to the UI, which did not use it after all (MIDI learn
    /// took the one before it, a mapping was removed meanwhile): it goes where the device's own
    /// thread would have sent it. So the route knows of every pedal it sent down, whichever
    /// thread saw it, and lifts it there (issue #49). `timing` is the UI's own for that device.
    pub fn deliver_kept(&self, timing: &mut SourceTiming, event: &TimedEvent, time: MidiTime) {
        Self::place(&mut self.lock(), timing, event, time);
    }

    /// Place `event` on the audio stream and queue it, on the selected channel or where its note
    /// or pedal went down. Nothing without an engine or a selected channel.
    fn place(st: &mut RouteState, timing: &mut SourceTiming, event: &TimedEvent, time: MidiTime) {
        let Some(selected) = st.channel else { return };
        let RouteState { target, overflowed, owed, generation, sounding, pedals, .. } = st;
        let Some((sender, sample_rate)) = target.as_mut() else { return };
        let source = event.source;
        // a cancellation owed to this source comes first; until it is queued its events wait
        // behind it by being dropped (counted), never ahead of it
        Self::queue_owed(sender, owed);
        if owed.contains(&source) {
            sender.status().live_input_overflows.incr();
            return;
        }
        if timing.generation != *generation {
            // this device last played into another engine: its frames meant that stream
            timing.generation = *generation;
            timing.jitter = JitterBuffer::default();
            timing.last_frame = None;
        }
        // no stamp (the engine has not rendered yet, or a reader kept meeting the writer): as
        // soon as possible, which the engine counts as late if its block has passed
        let placed = match sender.status().block_stamp() {
            Some(stamp) => place_event(&mut timing.jitter, stamp.start_frame, stamp.wall_us, stamp.frames, *sample_rate, timing.clock.wall_time(time), rawdawg_rt::clock::now_us()),
            None => 0,
        };
        // a note-off goes where its note-on went; an all-notes-off of the device also ends its
        // notes on the channels it played before another was selected, with their note-offs, and
        // so does its All Notes Off (CC 123) for the notes of the MIDI channel it addresses (a
        // note off for each, MIDI 1.0). The selected channel's instrument takes the CC 123
        // itself; its notes stay known there, so their keys' note-offs still find them after
        // another channel is selected (a plugin that takes no CC 123 still needs them, #54)
        let mut channel = selected;
        let ends: Option<Option<u8>> = match event.kind {
            EventKind::NoteOff { note_id, .. } => {
                channel = take_sounding(sounding, source, note_id).unwrap_or(selected);
                None
            }
            EventKind::AllNotesOff { .. } => Some(None),
            EventKind::Control { cc: 123, .. } => Some(Some(event.channel)),
            _ => None,
        };
        if let Some(midi_channel) = ends {
            let mut i = 0;
            while i < sounding.len() {
                if sounding[i].source != source || midi_channel.is_some_and(|c| sounding[i].midi_channel != c || sounding[i].channel == selected) {
                    i += 1;
                    continue;
                }
                let s = sounding.swap_remove(i);
                if s.channel != selected {
                    let off = TimedEvent::new(0, source, s.midi_channel, EventKind::NoteOff { note_id: s.note_id, pitch: s.pitch });
                    if !sender.send_event(s.channel, off, timing.after_last(placed)) {
                        Self::overflow(sender, overflowed, owed, sounding, source);
                        return;
                    }
                }
            }
        }
        // a sustain pedal goes down on the selected channel and comes up on every channel it went
        // down on (review 6163609630: held on A, B selected, the pedal-up reached only B and A's
        // notes sounded on)
        match event.kind {
            EventKind::Control { cc: 64, value } if value >= 0.5 => {
                if pedals.len() < MAX_PEDALS && !pedals.contains(&(source, event.channel, selected)) {
                    pedals.push((source, event.channel, selected));
                }
            }
            EventKind::Control { cc: 64 | 121, .. } => {
                let mut i = 0;
                while i < pedals.len() {
                    let (s, midi_channel, rack) = pedals[i];
                    if s != source || midi_channel != event.channel {
                        i += 1;
                        continue;
                    }
                    pedals.swap_remove(i);
                    // there the pedal only: a CC 121 would also reset the bend, mod wheel and
                    // pressure of everything that channel plays on that MIDI channel
                    let up = TimedEvent { kind: EventKind::Control { cc: 64, value: 0.0 }, ..*event };
                    if rack != selected && !sender.send_event(rack, up, timing.after_last(placed)) {
                        Self::overflow(sender, overflowed, owed, sounding, source);
                        return;
                    }
                }
            }
            _ => {}
        }
        let stream_frame = timing.after_last(placed);
        if sender.send_event(channel, *event, stream_frame) {
            overflowed.retain(|s| *s != source);
            if let EventKind::NoteOn { note_id, pitch, .. } = event.kind {
                take_sounding(sounding, source, note_id);
                if sounding.len() < MAX_SOUNDING {
                    sounding.push(Sounding { source, note_id, pitch, midi_channel: event.channel, channel });
                }
            }
        } else {
            Self::overflow(sender, overflowed, owed, sounding, source);
        }
    }

    /// `source` lost an event to a full queue (counted): cancel it after everything it sent,
    /// once per overflow (while it stays overflowed none of its events is accepted, so the
    /// cancellation already queued is still the boundary after all of them). The cancellation
    /// ends its notes: forget where they went.
    fn overflow(sender: &mut LiveInputSender, overflowed: &mut Vec<EventSource>, owed: &mut Vec<EventSource>, sounding: &mut Vec<Sounding>, source: EventSource) {
        sounding.retain(|s| s.source != source);
        if !overflowed.contains(&source) {
            overflowed.push(source);
            owed.push(source);
            Self::queue_owed(sender, owed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rawdawg_audio_engine::Engine;
    use rawdawg_types::events::EventSource;
    use rawdawg_types::limits::EngineLimits;
    use rawdawg_types::units::SampleRate;

    const SR: u32 = 48_000;
    const BLOCK: usize = 64;

    /// An engine with the default project's synth channel, and the route into it.
    fn rig() -> (Engine, rawdawg_audio_engine::EngineHandle, Arc<LiveRoute>, ChannelId) {
        let limits = EngineLimits::DEFAULT;
        let rate = SampleRate::new(SR).unwrap();
        let (mut engine, mut handle) = Engine::new(rate, 8192, &limits);
        let mut project = rawdawg_project::Project::new_default("route", serde_json::json!({}));
        project.sample_rate_hz = rate;
        let plan = rawdawg_audio_engine::plan::compile(&project, 1, 8192, &limits, &std::collections::HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        engine.install_plan(plan);
        let route = LiveRoute::new();
        route.connect(handle.take_live_input().expect("an engine has one live input"), SR);
        assert!(handle.take_live_input().is_none(), "taken once");
        (engine, handle, route, project.channels[0].id)
    }

    /// [`rig`] with a second synth channel: the route into it, and the two channels.
    fn rig2() -> (Engine, rawdawg_audio_engine::EngineHandle, Arc<LiveRoute>, ChannelId, ChannelId) {
        let limits = EngineLimits::DEFAULT;
        let rate = SampleRate::new(SR).unwrap();
        let (mut engine, mut handle) = Engine::new(rate, 8192, &limits);
        let mut project = rawdawg_project::Project::new_default("route", serde_json::json!({}));
        project.sample_rate_hz = rate;
        let mut b = project.channels[0].clone();
        b.id = ChannelId::new();
        b.instrument.id = rawdawg_types::InstanceId::new();
        b.name = "B".into();
        project.channels.push(b);
        let plan = rawdawg_audio_engine::plan::compile(&project, 1, 8192, &limits, &std::collections::HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        engine.install_plan(plan);
        let route = LiveRoute::new();
        route.connect(handle.take_live_input().unwrap(), SR);
        (engine, handle, route, project.channels[0].id, project.channels[1].id)
    }

    fn render(engine: &mut Engine, blocks: usize) -> f32 {
        let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
        let mut peak = 0.0f32;
        for _ in 0..blocks {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            peak = l.iter().chain(r.iter()).fold(peak, |p, v| p.max(v.abs()));
        }
        peak
    }

    fn now() -> MidiTime {
        let t = rawdawg_rt::clock::now_us();
        MidiTime { device_us: t, arrival_us: t }
    }

    #[test]
    fn a_note_reaches_the_engine_from_the_device_thread_without_the_ui() {
        let (mut engine, handle, route, channel) = rig();
        let mut tap = route.tap("microKEY2");
        let src = EventSource::MidiDevice(0);
        let on = TimedEvent::note_on(0, src, 0, 1, 69, 0.9);
        route.set_destination(Some(channel), &UiControls::default());
        assert_eq!(render(&mut engine, 2), 0.0, "silence before any note");
        // the device thread delivers; nothing else runs in between but the audio callback
        assert!(tap(&on, now()), "delivered by the device thread");
        assert!(render(&mut engine, 40) > 0.01, "the note sounds");
        assert_eq!(handle.status.late_events.get(), 0, "placed ahead of the engine, not late");
        assert_eq!(handle.status.dropped_events.get(), 0);
        // its release too, and the note dies away
        assert!(tap(&TimedEvent::note_off(0, src, 0, 1, 69), now()));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "released");
    }

    #[test]
    fn the_ui_keeps_what_is_its_own_and_the_route_says_so() {
        let (mut engine, handle, route, channel) = rig();
        render(&mut engine, 1);
        let mut timing = SourceTiming::default();
        let src = EventSource::MidiDevice(0);
        let cc = |cc: u8| TimedEvent::new(0, src, 0, EventKind::Control { cc, value: 1.0 });
        let on = TimedEvent::note_on(0, src, 0, 1, 60, 0.8);
        // no channel selected: nothing can play it, and the route says it is dealt with (the
        // UI shows the key; it must not play it a frame later, when a channel may be selected)
        route.set_destination(None, &UiControls::default());
        assert!(route.deliver(&mut timing, &on, now()));
        assert_eq!(route.queued(), 0, "nothing was queued for it");
        // a mapped controller is the UI's (it moves a parameter); the sustain pedal is not
        route.set_destination(Some(channel), &UiControls { learn: false, mapped: vec![UiControl { device: None, channel: None, cc: 74 }] });
        assert!(!route.deliver(&mut timing, &cc(74), now()), "mapped CC 74 stays with the UI");
        assert!(route.deliver(&mut timing, &cc(64), now()), "the pedal travels with the notes");
        assert!(route.deliver(&mut timing, &on, now()));
        // while MIDI learn waits, every controller is the UI's; notes still play
        route.set_destination(Some(channel), &UiControls { learn: true, mapped: vec![] });
        assert!(!route.deliver(&mut timing, &cc(64), now()));
        assert!(route.deliver(&mut timing, &on, now()));
        // events rawDAWg makes itself carry no time and are the UI's
        assert!(!route.deliver(&mut timing, &on, MidiTime::UNTIMED));
        // audio stops (or restarts): nothing plays a note, and the UI is not left to play it
        // once an engine is back, behind a note-off that engine got directly; a controller the
        // UI keeps is still the UI's
        route.disconnect();
        assert!(!route.is_connected());
        assert!(route.deliver(&mut timing, &on, now()), "dealt with: shown by the UI, played by nothing");
        assert!(!route.deliver(&mut timing, &cc(64), now()), "while MIDI learn waits, a controller is the UI's with or without an engine");
        assert_eq!(handle.status.live_input_overflows.get(), 0);
    }

    #[test]
    fn a_note_sent_before_the_engine_ran_plays_in_its_first_block() {
        let (mut engine, handle, route, channel) = rig();
        let mut tap = route.tap("microKEY2");
        route.set_destination(Some(channel), &UiControls::default());
        // no block rendered: no stamp to place it with, so as soon as possible, on the same
        // queue as everything after it (never through the UI, where a release could pass it)
        assert!(tap(&TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 69, 0.9), now()));
        assert!(render(&mut engine, 40) > 0.01);
        assert_eq!(handle.status.late_events.get(), 0, "its block had not passed");
    }

    /// Fill the live queue with pitch bends from another device, as a stalled audio device would.
    fn stall(route: &LiveRoute) -> usize {
        let mut timing = SourceTiming::default();
        let bend = TimedEvent::new(0, EventSource::MidiDevice(9), 0, EventKind::PitchBend { value: 0.1 });
        let mut n = 0;
        while route.lock().target.as_ref().is_some_and(|(s, _)| s.free_slots() > rawdawg_audio_engine::engine::LIVE_CANCEL_RESERVE) {
            assert!(route.deliver(&mut timing, &bend, now()));
            n += 1;
        }
        n
    }

    #[test]
    fn a_release_never_overtakes_its_note_when_the_queue_overflows() {
        // the reviewer's case: the queue is full when the note-on comes; a block frees a slot;
        // the note-off arrives. The note-on used to go to the UI (and start later, for good)
        let (mut engine, handle, route, channel) = rig();
        render(&mut engine, 1);
        route.set_destination(Some(channel), &UiControls::default());
        let mut tap = route.tap("microKEY2");
        let src = EventSource::MidiDevice(0);
        // a note held from before the stall, delivered normally
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now()));
        assert!(render(&mut engine, 20) > 0.01);
        stall(&route);
        let before = handle.status.live_input_overflows.get();
        assert!(tap(&TimedEvent::note_on(0, src, 0, 2, 64, 0.9), now()), "taken by the route (dropped), not handed to the UI");
        assert_eq!(handle.status.live_input_overflows.get(), before + 1, "the drop is counted");
        render(&mut engine, 1);
        assert!(tap(&TimedEvent::note_off(0, src, 0, 2, 64), now()));
        // everything drains; the source was cancelled after the drop: nothing of it sustains,
        // neither the dropped note nor the one held from before
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "a note of the overflowed source is still sounding");
        // and it plays normally again afterwards
        assert!(tap(&TimedEvent::note_on(0, src, 0, 3, 67, 0.9), now()));
        assert!(render(&mut engine, 20) > 0.01);
    }

    #[test]
    fn a_noisy_overflow_cancels_once_and_a_stopped_device_is_cancelled_without_room() {
        let (mut engine, handle, route, channel) = rig();
        render(&mut engine, 1);
        route.set_destination(Some(channel), &UiControls::default());
        let mut noisy = route.tap("microKEY2");
        let quiet = EventSource::MidiDevice(0);
        let mut quiet_tap = route.tap("microKEY2");
        assert!(quiet_tap(&TimedEvent::note_on(0, quiet, 0, 1, 60, 0.9), now()));
        stall(&route);
        // a noisy device keeps sending into the full queue: one cancellation, not one per event
        let free = || route.lock().target.as_ref().map_or(0, |(s, _)| s.free_slots());
        let before = free();
        for k in 0..100 {
            assert!(noisy(&TimedEvent::new(0, EventSource::MidiDevice(9), 0, EventKind::PitchBend { value: k as f32 / 100.0 }), now()));
        }
        assert_eq!(before - free(), 1, "the reserve is not used up by repeated overflows");
        // the reserve filled by other means: the quiet device is disabled with no room at all
        while route.lock().target.as_mut().is_some_and(|(s, _)| s.send_cancel(EventSource::MidiDevice(7))) {}
        drop(quiet_tap);
        assert!(route.end_source(quiet, &[]), "taken: owed until there is room");
        // the queue drains with nothing more from the stopped device; the UI's frames queue
        // the cancellation as soon as there is room, and its note ends
        for _ in 0..4000 {
            render(&mut engine, 1);
            route.flush();
        }
        assert!(render(&mut engine, 20) < 1e-3, "the stopped device is still sounding");
        assert!(handle.status.live_input_overflows.get() >= 100);
    }

    #[test]
    fn an_owed_cancellation_ends_what_came_before_and_spares_what_comes_after() {
        // the review's case: the queue completely full, a cancellation asked for, one batch
        // drains, then a fresh key on that source. It must play: the cancellation is a
        // position in the stream, not a flag cleared when the queue happens to be empty
        let (mut engine, _handle, route, channel) = rig();
        render(&mut engine, 1);
        route.set_destination(Some(channel), &UiControls::default());
        let mut tap = route.tap("microKEY2");
        let src = EventSource::MidiDevice(0);
        // a note of the source that is cancelled, queued behind four batches of other traffic,
        // then the queue fills up completely
        let reserve = rawdawg_audio_engine::engine::LIVE_CANCEL_RESERVE;
        let free = |route: &LiveRoute| route.lock().target.as_ref().map_or(0, |(s, _)| s.free_slots());
        let mut other = SourceTiming::default();
        while free(&route) > reserve + 1 {
            assert!(route.deliver(&mut other, &TimedEvent::new(0, EventSource::MidiDevice(9), 0, EventKind::PitchBend { value: 0.1 }), now()));
        }
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now()));
        assert_eq!(free(&route), reserve, "the note was queued");
        while route.lock().target.as_mut().is_some_and(|(s, _)| s.send_cancel(EventSource::MidiDevice(7))) {}
        assert!(route.end_source(src, &[]));
        assert_eq!(route.lock().owed, vec![src], "no room left: owed");
        // one batch drains; the next UI frame queues the cancellation behind everything before
        render(&mut engine, 1);
        route.flush();
        assert!(route.lock().owed.is_empty());
        // a fresh key on that source, with plenty of other traffic still queued
        assert!(tap(&TimedEvent::note_on(0, src, 0, 2, 64, 0.9), now()));
        let mut heard = 0.0f32;
        for _ in 0..40 {
            heard = heard.max(render(&mut engine, 1));
        }
        assert!(heard > 0.01, "the key sent after the cancellation was erased");
        assert!(tap(&TimedEvent::note_off(0, src, 0, 2, 64), now()));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "note 1, sent before the cancellation, still sounds");
        // while a cancellation is owed the source's events are dropped, not sent ahead of it
        let (mut engine, handle, route, channel) = rig();
        render(&mut engine, 1);
        route.set_destination(Some(channel), &UiControls::default());
        let mut tap = route.tap("microKEY2");
        stall(&route);
        while route.lock().target.as_mut().is_some_and(|(s, _)| s.send_cancel(EventSource::MidiDevice(7))) {}
        assert!(route.end_source(src, &[]));
        let dropped = handle.status.live_input_overflows.get();
        render(&mut engine, 1);
        // room now, but the cancellation goes first, then the event
        assert!(tap(&TimedEvent::note_on(0, src, 0, 3, 67, 0.9), now()));
        assert!(route.lock().owed.is_empty(), "queued by the event's own delivery, before it");
        assert_eq!(handle.status.live_input_overflows.get(), dropped, "the event itself was sent");
    }

    #[test]
    fn a_device_left_enabled_plays_at_once_into_the_next_engine() {
        // the reviewer's case: minutes into one engine, audio restarts (Settings › Apply) and
        // the keyboard, still enabled, keeps its tap
        let (mut engine, _handle, route, channel) = rig();
        route.set_destination(Some(channel), &UiControls::default());
        let mut tap = route.tap("microKEY2");
        let src = EventSource::MidiDevice(0);
        render(&mut engine, 4000); // 5.3 s of the first engine
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now()));
        assert!(tap(&TimedEvent::note_off(0, src, 0, 1, 60), now()));
        let limits = EngineLimits::DEFAULT;
        let rate = SampleRate::new(SR).unwrap();
        let (mut fresh, mut handle) = Engine::new(rate, 8192, &limits);
        let mut project = rawdawg_project::Project::new_default("route", serde_json::json!({}));
        project.sample_rate_hz = rate;
        fresh.install_plan(rawdawg_audio_engine::plan::compile(&project, 1, 8192, &limits, &std::collections::HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        route.connect(handle.take_live_input().unwrap(), SR);
        route.set_destination(Some(project.channels[0].id), &UiControls::default());
        render(&mut fresh, 1);
        assert!(tap(&TimedEvent::note_on(0, src, 0, 2, 64, 0.9), now()));
        assert!(render(&mut fresh, 40) > 0.01, "the first note into the new engine waited for the old one's frame count");
        assert_eq!(handle.status.late_events.get(), 0);
    }

    #[test]
    fn a_note_on_and_its_release_with_one_timestamp_keep_their_order() {
        let (mut engine, _handle, route, channel) = rig();
        render(&mut engine, 1);
        route.set_destination(Some(channel), &UiControls::default());
        let mut tap = route.tap("microKEY2");
        let src = EventSource::MidiDevice(0);
        // a very short hit: both messages in one USB packet, one timestamp
        let t = now();
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), t));
        assert!(tap(&TimedEvent::note_off(0, src, 0, 1, 60), t));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "the release was sorted before its note and the note stuck");
        let mut timing = SourceTiming::default();
        assert_eq!([100, 100, 90, 300].map(|f| timing.after_last(f)), [100, 101, 102, 300], "one source's frames only move forward");
    }

    #[test]
    fn ending_a_device_releases_each_held_note_on_its_channel_before_cancelling_it() {
        use rawdawg_audio_engine::EngineCommand;
        // a hosted plugin cannot be told which device a note came from: it needs the device's
        // own note-offs, on the channels its notes were played on, before the cancellation
        let (mut engine, mut handle, route, channel) = rig();
        handle.send(EngineCommand::SetRecording(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render(&mut engine, 1);
        route.set_destination(Some(channel), &UiControls::default());
        let mut tap = route.tap("microKEY2");
        let (src, other) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 57, 0.9), now()));
        assert!(tap(&TimedEvent::note_on(0, src, 1, 2, 60, 0.9), now()));
        render(&mut engine, 40);
        drop(tap);
        let releases = [TimedEvent::note_off(0, src, 0, 1, 57), TimedEvent::note_off(0, src, 1, 2, 60), TimedEvent::note_off(0, other, 0, 9, 64)];
        assert!(route.end_source(src, &releases));
        render(&mut engine, 4);
        let ended: Vec<TimedEvent> = std::iter::from_fn(|| handle.poll_recorded()).map(|r| r.event).filter(|e| !matches!(e.kind, EventKind::NoteOn { .. })).collect();
        let kinds: Vec<(u8, EventKind)> = ended.iter().map(|e| (e.channel, e.kind)).collect();
        assert_eq!(
            kinds,
            // all at the next block's start, recorded in the order the processors apply them:
            // the cancellation (rank 1) before the note-offs at the same frame (review
            // 6177186418); a hosted plugin, which learns of no per-device cancellation, gets the
            // note-offs on the channels the notes were played on
            vec![(0, EventKind::AllNotesOff { source: Some(src) }), (0, EventKind::NoteOff { note_id: 1, pitch: 57 }), (1, EventKind::NoteOff { note_id: 2, pitch: 60 })],
            "the device's note-offs on their channels with its cancellation; another device's release is not its to send"
        );
        assert_eq!(handle.status.late_events.get(), 0, "placed at the next block, not late");
    }

    #[test]
    fn a_release_goes_where_its_note_went_after_another_channel_is_selected() {
        // the review's case: a note held on A, B selected as IN while it is held, then the key
        // is let go. The release went to B, and A's note sounded on
        let (mut engine, handle, route, a, b) = rig2();
        render(&mut engine, 1);
        let none = UiControls::default();
        route.set_destination(Some(a), &none);
        let mut tap = route.tap("microKEY2");
        let src = EventSource::MidiDevice(0);
        assert!(tap(&TimedEvent::note_on(0, src, 1, 1, 60, 0.9), now()));
        assert!(render(&mut engine, 40) > 0.01);
        route.set_destination(Some(b), &none);
        assert!(tap(&TimedEvent::note_off(0, src, 1, 1, 60), now()));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "A's note was not released");
        // a key pressed now plays on B, and its release finds it there
        assert!(tap(&TimedEvent::note_on(0, src, 1, 2, 64, 0.9), now()));
        assert!(render(&mut engine, 40) > 0.01);
        assert!(tap(&TimedEvent::note_off(0, src, 1, 2, 64), now()));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "B's note was not released");
        assert_eq!(handle.status.dropped_events.get(), 0);
    }

    #[test]
    fn all_notes_off_ends_the_devices_notes_of_its_midi_channel_where_they_went() {
        // MIDI 1.0: All Notes Off (CC 123) ends every note of its channel. Notes held on A, B
        // selected, CC 123: it reached B only, and A's note on that MIDI channel sounded on. A's
        // note on another MIDI channel is not addressed and plays on
        let (mut engine, handle, route, a, b) = rig2();
        render(&mut engine, 1);
        let none = UiControls::default();
        route.set_destination(Some(a), &none);
        let mut tap = route.tap("microKEY2");
        let src = EventSource::MidiDevice(0);
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now()));
        route.set_destination(Some(b), &none);
        assert!(tap(&TimedEvent::note_on(0, src, 0, 2, 64, 0.9), now()));
        render(&mut engine, 40);
        assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 }), now()));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "A's and B's notes on MIDI channel 0 end");
        // another MIDI channel's note on A plays on through a CC 123 on channel 0
        route.set_destination(Some(a), &none);
        assert!(tap(&TimedEvent::note_on(0, src, 1, 3, 67, 0.9), now()));
        route.set_destination(Some(b), &none);
        assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 }), now()));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) > 0.01, "A's note on MIDI channel 1 sounds");
        assert!(tap(&TimedEvent::note_off(0, src, 1, 3, 67), now()));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "and its own note off still finds it on A");
        assert_eq!(handle.status.dropped_events.get(), 0);
        // the selected channel's notes stay known through its CC 123 (an instrument there that
        // takes no CC 123, a VST3 plugin, still needs their note-offs): selected B, CC 123 on
        // MIDI channel 0, then A selected before the key comes up: its note-off goes to B
        assert!(tap(&TimedEvent::note_on(0, src, 0, 4, 60, 0.9), now()));
        assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 }), now()));
        let known = |route: &LiveRoute| route.lock().sounding.iter().map(|s| (s.note_id, s.channel)).collect::<Vec<_>>();
        assert_eq!(known(&route), vec![(2, b), (4, b)], "B's notes (its key 64 is still down too) stay known on B");
        route.set_destination(Some(a), &none);
        assert!(tap(&TimedEvent::note_off(0, src, 0, 4, 60), now()));
        assert_eq!(known(&route), vec![(2, b)], "the note-off went where its note went");
    }

    #[test]
    fn a_pedal_lifted_after_another_channel_is_selected_lifts_where_it_went_down() {
        // review 6163609630: a note held by the sustain pedal on A, B selected, then All Notes
        // Off: A's note waits for the pedal (MIDI 1.0), but the pedal-up went to B only and A's
        // note sounded on. The pedal-up now reaches A too; so does a Reset All Controllers
        // (CC 121), which lifts the pedal. Each MIDI channel's pedal on its own: the pedal of
        // MIDI channel 1 still holds its note there until it lifts
        let src = EventSource::MidiDevice(0);
        let pedal = |ch, value| TimedEvent::new(0, src, ch, EventKind::Control { cc: 64, value });
        for lift in [pedal(0, 0.0), TimedEvent::new(0, src, 0, EventKind::Control { cc: 121, value: 0.0 })] {
            let (mut engine, handle, route, a, b) = rig2();
            render(&mut engine, 1);
            let none = UiControls::default();
            route.set_destination(Some(a), &none);
            let mut tap = route.tap("microKEY2");
            assert!(tap(&pedal(0, 1.0), now()));
            assert!(tap(&pedal(1, 1.0), now()));
            assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now()));
            assert!(tap(&TimedEvent::note_on(0, src, 1, 2, 67, 0.9), now()));
            render(&mut engine, 40);
            route.set_destination(Some(b), &none);
            assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 }), now()));
            assert!(tap(&TimedEvent::note_off(0, src, 1, 2, 67), now()));
            render(&mut engine, 4000);
            assert!(render(&mut engine, 20) > 0.01, "the pedals hold A's notes");
            assert!(tap(&lift, now()));
            render(&mut engine, 4000);
            assert!(render(&mut engine, 20) > 0.01, "MIDI channel 1's pedal still holds its note on A");
            assert!(tap(&pedal(1, 0.0), now()));
            render(&mut engine, 4000);
            assert!(render(&mut engine, 20) < 1e-3, "{:?} and channel 1's pedal-up, B selected, lift A's pedals", lift.kind);
            assert!(route.lock().pedals.is_empty());
            assert_eq!(handle.status.dropped_events.get(), 0);
        }
    }

    #[test]
    fn a_reset_all_controllers_lifts_only_the_pedal_on_a_channel_selected_before() {
        use rawdawg_audio_engine::EngineCommand;
        // independent review of 6163609630: forwarded as it came, a CC 121 also reset the bend,
        // mod wheel and pressure of what the earlier channel plays on that MIDI channel. The
        // selected channel takes the CC 121; the earlier one a pedal-up only
        let (mut engine, mut handle, route, a, b) = rig2();
        handle.send(EngineCommand::SetRecording(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render(&mut engine, 1);
        let none = UiControls::default();
        route.set_destination(Some(a), &none);
        let mut tap = route.tap("microKEY2");
        let src = EventSource::MidiDevice(0);
        assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 }), now()));
        route.set_destination(Some(b), &none);
        assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 121, value: 0.0 }), now()));
        render(&mut engine, 40);
        let mut sent: Vec<(u8, u8)> = std::iter::from_fn(|| handle.poll_recorded())
            .filter_map(|r| match r.event.kind {
                EventKind::Control { cc, value } => Some((cc, (value * 127.0).round() as u8)),
                _ => None,
            })
            .collect();
        sent.sort();
        assert_eq!(sent, vec![(64, 0), (64, 127), (121, 0)], "pedal down on A, pedal up on A, CC 121 on B");
    }

    #[test]
    fn an_ended_devices_releases_go_where_its_notes_went() {
        // the device's end, after B was selected while it held notes on A: a hosted plugin on
        // A ignores the per-device cancellation, so the note-offs must reach A
        let (a, b) = (ChannelId::new(), ChannelId::new());
        let (src, other) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let held = |source, note_id, channel| Sounding { source, note_id, pitch: 60, midi_channel: 1, channel };
        let mut sounding = vec![held(src, 1, a), held(other, 1, a), held(src, 2, b)];
        let releases = [TimedEvent::note_off(0, src, 1, 1, 60), TimedEvent::note_off(0, src, 1, 2, 62), TimedEvent::note_off(0, src, 1, 3, 64)];
        let targets: Vec<(ChannelId, u32)> = release_targets(&mut sounding, Some(b), src, &releases)
            .into_iter()
            .map(|(c, e)| (c, if let EventKind::NoteOff { note_id, .. } = e.kind { note_id } else { 0 }))
            .collect();
        assert_eq!(targets, vec![(a, 1), (b, 2), (b, 3)], "A's note to A; a note the route does not know to the selected channel");
        assert_eq!(sounding.len(), 1, "the ended device's notes forgotten, the other device's kept");
        assert_eq!(sounding[0].source, other);
        // with no channel selected, a known note still finds its channel
        let mut sounding = vec![held(src, 1, a)];
        assert_eq!(release_targets(&mut sounding, None, src, &releases[..2]).len(), 1);
    }

    #[test]
    fn a_controller_mapped_on_another_midi_channel_or_device_still_travels_with_the_notes() {
        use rawdawg_types::events::EventKind::Control;
        // the review's case: CC 64 mapped on MIDI channel 2 (and on another device), the pedal
        // played on channel 1. The route kept every CC 64 for the UI, so with the UI not
        // polling the note-off reached the synth before the pedal and the note ended
        let (mut engine, handle, route, channel) = rig();
        render(&mut engine, 1);
        let mapped = UiControls {
            learn: false,
            mapped: vec![UiControl { device: None, channel: Some(2), cc: 64 }, UiControl { device: Some("Other keyboard".into()), channel: None, cc: 64 }],
        };
        assert!(mapped.takes(Some("microKEY2"), 2, 64) && mapped.takes(Some("Other keyboard"), 1, 64), "what is mapped is the UI's");
        route.set_destination(Some(channel), &mapped);
        let mut tap = route.tap("microKEY2");
        let src = EventSource::MidiDevice(0);
        assert!(tap(&TimedEvent::note_on(0, src, 1, 1, 60, 0.9), now()));
        assert!(tap(&TimedEvent::new(0, src, 1, Control { cc: 64, value: 1.0 }), now()), "the channel-1 pedal travels with the notes");
        assert!(tap(&TimedEvent::note_off(0, src, 1, 1, 60), now()));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) > 1e-3, "sustained: the pedal came before the note-off");
        assert!(!tap(&TimedEvent::new(0, src, 2, Control { cc: 64, value: 1.0 }), now()), "the mapped channel-2 pedal stays with the UI");
        // the device a mapping names is told by the name its tap was made with
        let mut other = route.tap_factory()(1, "Other keyboard");
        assert!(!other(&TimedEvent::new(0, EventSource::MidiDevice(1), 1, Control { cc: 64, value: 1.0 }), now()), "the other keyboard's pedal is mapped");
        assert_eq!(handle.status.dropped_events.get(), 0);
    }

    #[test]
    fn ending_a_device_cancels_it_after_everything_it_sent() {
        let (mut engine, _handle, route, channel) = rig();
        render(&mut engine, 1);
        route.set_destination(Some(channel), &UiControls::default());
        let mut tap = route.tap("microKEY2");
        let src = EventSource::MidiDevice(0);
        // a note queued for this very block, and the device is disabled before the block runs
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now()));
        drop(tap);
        assert!(route.end_source(src, &[]));
        assert_eq!(render(&mut engine, 40), 0.0, "the note must not start after its device was ended");
        // without an engine the caller is told to cancel another way
        route.disconnect();
        assert!(!route.end_source(src, &[]));
    }
}
