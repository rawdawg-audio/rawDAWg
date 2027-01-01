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
//!
//! **Controllers left to the UI.** The UI maps some controllers, and all of them while MIDI learn
//! waits; one it did not use after all comes back to the route ([`LiveRoute::deliver_kept`]). Until
//! the UI has dealt with it, the device's next messages of that controller go the same way, also
//! when the device's thread could send them itself again: a pedal-up never overtakes the
//! pedal-down before it. A message for which the UI's queue has no room does not go that way and get
//! lost: the route sends it at once, and what the UI still has of that controller, which is older,
//! is not played when it comes back. So the last state of a pedal or a wheel always arrives.
//! Reset All Controllers (CC 121) never waits: it is the route's own unless a mapping uses it, and
//! what the UI still has of the controllers it resets is older, and not played either.
//!
//! **Devices that share an instrument.** A MIDI channel of an instrument has one pedal, one mod
//! wheel and so on, whichever device moves them. So what the route sends there outdates what the UI
//! still has for it of every device, and is rendered after what came back from the UI before it. A
//! message goes to the rack channel that was selected when it was played, also when it comes back.
//! A pedal can be down on several rack channels, and each has its own newest message: a press on one
//! says nothing about another, so a pedal-up that comes back still lifts the pedal wherever nothing
//! newer moved it. The newest message says where the pedal is, but a pedal-up also ends the notes the
//! pedal held: before a press goes to an instrument, the route lifts the pedal there when the UI still
//! has an older pedal-up for it.
//!
//! **One order.** Each device has a queue to the UI of its own, so what two of them left to it can
//! come back in either order, and the times their threads took can be out of step with the order in
//! which they got here. So every message gets a number under the route's lock, the order it was played
//! in, and keeps it on its way through the UI. What is older and newer is told by that number alone:
//! the newest message of a controller stands, whichever way and however late each one came.

use rawdawg_audio_engine::LiveInputSender;
use rawdawg_audio_engine::note_stage::{HOLD_PEDALS, lifts_hold_pedal};
use rawdawg_audio_engine::timing::{JitterBuffer, place_event};
use rawdawg_midi::{LiveTap, MidiClock, MidiTime, TapFactory};
use rawdawg_types::ChannelId;
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

/// Notes the route remembers the channel of at once.
const MAX_SOUNDING: usize = 1024;

/// Hold pedals the route remembers as down at once, on all rack channels.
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
    /// `device`. Everything else travels with the notes, in the device's order. MIDI learn takes no
    /// Reset All Controllers: it is no control to turn, and would reset what was played after it.
    pub fn takes(&self, device: Option<&str>, channel: u8, cc: u8) -> bool {
        (self.learn && cc != RESET_ALL_CONTROLLERS) || self.maps(device, channel, cc)
    }

    /// Whether a mapping uses that controller: it never plays the instrument.
    fn maps(&self, device: Option<&str>, channel: u8, cc: u8) -> bool {
        self.mapped.iter().any(|m| m.cc == cc && m.device.as_deref().is_none_or(|d| Some(d) == device) && m.channel.is_none_or(|c| c == channel))
    }
}

/// Messages of one controller of a device, one after the other, that were left to the UI, which has
/// not dealt with them yet. ([`RouteState::with_ui`] has them in the order they were played: after
/// another channel is selected, the next ones are an entry of their own.)
struct WithUi {
    source: EventSource,
    midi_channel: u8,
    controller: u8,
    /// The rack channel they play: the one selected when they arrived.
    rack: Option<ChannelId>,
    /// Their numbers ([`RouteState::last`]), and whether each lifts a hold pedal ([`Waiting`]).
    messages: VecDeque<Waiting>,
    /// How many of them, the first ones, are older than one the route has sent since that replaces
    /// them (this device's or another's, or one of another's that came back from the UI first): they
    /// are not played any more.
    outdated: usize,
    /// When the last of them arrived.
    arrival_us: u64,
}

/// One message that was left to the UI ([`WithUi`]).
#[derive(Clone, Copy)]
struct Waiting {
    order: u64,
    /// Whether it is a hold pedal's lift that plays: a mapping's own never does.
    lifts: bool,
    /// Whether it lifted the pedal of its rack channel when it was played ([`Way::HeldOnly`]): it does not
    /// play there again when it comes back.
    lifted: bool,
}

/// The value a hold pedal is down from.
const PEDAL_DOWN: f32 = 0.5;

/// Whether `kind` puts the hold pedal `cc` down.
fn presses(kind: &EventKind) -> Option<u8> {
    match *kind {
        EventKind::Control { cc, value } if HOLD_PEDALS.contains(&cc) && value >= PEDAL_DOWN => Some(cc),
        _ => None,
    }
}

impl WithUi {
    fn is(&self, event: &TimedEvent, cc: u8) -> bool {
        (self.source, self.midi_channel, self.controller) == (event.source, event.channel, cc)
    }

    /// Whether a message of `cc` sent after them to their instrument, on their MIDI channel, says all
    /// there is to say about their controller.
    fn is_replaced_by(&self, cc: u8) -> bool {
        (self.controller == cc && replaces_earlier(cc)) || (cc == RESET_ALL_CONTROLLERS && is_reset(self.controller))
    }
}

/// How an event comes to [`LiveRoute::place`].
#[derive(Clone, Copy)]
enum Way {
    /// From the device's thread: it plays the selected channel.
    Direct,
    /// Back from the UI: it plays the channel that was selected when it arrived. `outdated`: something
    /// newer replaces it, or it was played there already, so only a pedal-up plays, and lifts what nothing
    /// newer moved.
    Kept { rack: Option<ChannelId>, outdated: bool },
    /// A pedal-up that itself plays nothing (it is a mapping's): it only lifts the pedal where its device
    /// holds it down.
    HeldOnly,
}

/// A rack channel's hold pedal (CC 64, 66 or 69) that a device holds down.
#[derive(Clone, Copy)]
struct Pedal {
    source: EventSource,
    midi_channel: u8,
    cc: u8,
    rack: ChannelId,
    /// The number of the message that put it down: a pedal-up lifts the presses before it.
    order: u64,
    /// The number of another device's last message that moved the instrument's pedal there, or of the
    /// pedal-up it was lifted for ([`LiveRoute::lifted_for`]); 0: none since. A pedal-up from before, or that
    /// one, lifts nothing there.
    moved: u64,
}

impl Pedal {
    /// Whether a message of `cc`, on its MIDI channel of its instrument, moves it.
    fn is_moved_by(&self, cc: u8) -> bool {
        self.cc == cc || (cc == RESET_ALL_CONTROLLERS && is_reset(self.cc))
    }
}

/// The stream frame of the last message of a controller sent to a MIDI channel of a rack channel. Each
/// device has a delay of its own, and the UI's messages are placed later than a device's own, so
/// without this the engine could render one behind what another device sent after it.
struct SentFrame {
    rack: ChannelId,
    midi_channel: u8,
    /// `None`: whichever controller came back from the UI last. Every controller waits for it.
    cc: Option<u8>,
    frame: u64,
}

impl SentFrame {
    /// Whether a message of `cc` sent after it, to the same place, has to be rendered after it.
    fn holds_back(&self, cc: u8) -> bool {
        self.cc.is_none_or(|sent| sent == cc || (sent == RESET_ALL_CONTROLLERS && is_reset(cc)) || (cc == RESET_ALL_CONTROLLERS && is_reset(sent)))
    }
}

/// The channel mode message that puts a MIDI channel's controllers back ([`is_reset`]).
pub(crate) const RESET_ALL_CONTROLLERS: u8 = 121;

/// Whether messages of `cc` keep their order while the UI has some of them: a late one would undo
/// the one after it. Not the channel mode messages: they end notes, which never wait for the UI,
/// or reset the controllers, which [`LiveRoute::deliver`] does at once.
fn keeps_order(cc: u8) -> bool {
    cc < 120
}

/// Whether a message of `cc` says all there is to say about that controller, so that an earlier
/// one need not be played any more. Data increment and decrement are steps: each counts.
fn replaces_earlier(cc: u8) -> bool {
    !matches!(cc, 96 | 97)
}

/// Whether Reset All Controllers puts `cc` back (MIDI RP-015: mod wheel, expression, the pedals 64
/// to 67, the parameter selection; not volume, pan, sounds or effects).
fn is_reset(cc: u8) -> bool {
    matches!(cc, 1 | 11 | 64..=67 | 98..=101)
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
    /// Every hold pedal the route sent down and has not sent up there (the engine took the one and not yet
    /// the other): a pedal-up (for a pedal-up or a Reset All Controllers, CC 121, which lifts those it
    /// resets) goes to each of them, also after another channel was selected, or notes the pedal holds
    /// there would sound on. Bounded ([`MAX_PEDALS`]); a pedal beyond it lifts on the selected channel only.
    pedals: Vec<Pedal>,
    /// Where the last controllers are placed ahead of the engine.
    sent_frames: Vec<SentFrame>,
    /// Controllers on their way through the UI.
    with_ui: Vec<WithUi>,
    /// The number of the last message that came in, of all devices: they count up in the order they
    /// were played.
    last: u64,
    /// The stream frame of each source's last event, whichever thread placed it.
    last_frames: Vec<(EventSource, LastFrame)>,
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

/// What a thread keeps to place a device's events: the device's clock mapped onto the process clock,
/// and its jitter buffer.
#[derive(Default)]
pub struct SourceTiming {
    /// The device's name, for the controllers the UI maps by device.
    device: Option<String>,
    clock: MidiClock,
    jitter: JitterBuffer,
    /// The engine generation `jitter` was measured on.
    generation: u64,
}

/// The stream frame of a source's last event.
#[derive(Clone, Copy, Default)]
struct LastFrame(Option<u64>);

impl LastFrame {
    /// `source`'s, made when it has none yet.
    fn of(frames: &mut Vec<(EventSource, Self)>, source: EventSource) -> &mut Self {
        let i = frames.iter().position(|(s, _)| *s == source).unwrap_or_else(|| {
            frames.push((source, Self::default()));
            frames.len() - 1
        });
        &mut frames[i].1
    }

    /// The frame for an event placed at `placed`: never before the source's previous event and
    /// never on its frame. Events of one frame are sorted by kind (releases first), so a note-on
    /// and its note-off on one frame (two messages of one USB packet carry the same timestamp)
    /// would leave the note stuck; one frame later (21 µs at 48 kHz) keeps the source's order.
    fn after_last(&mut self, placed: u64) -> u64 {
        let frame = self.0.map_or(placed, |last| placed.max(last + 1));
        self.0 = Some(frame);
        frame
    }
}

impl RouteState {
    /// The number of a message that comes in now.
    fn number(&mut self) -> u64 {
        self.last += 1;
        self.last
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
        st.sent_frames.clear();
        st.last_frames.clear();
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
        // nothing of it comes through the UI any more
        st.with_ui.retain(|w| w.source != source);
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
        Box::new(move |event, time, ui_has_room| route.deliver(&mut timing, event, time, ui_has_room))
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
    /// to the UI thread, only where the UI is the right place: a controller the UI handles, one
    /// behind a message of that controller which the UI still has, or an event rawDAWg made
    /// itself (untimed). With no room in the UI's queue (`ui_has_room`) an event left to the UI is
    /// lost, so only a mapped controller's is: it moves a knob on the screen and plays nothing.
    pub fn deliver(&self, timing: &mut SourceTiming, event: &TimedEvent, time: MidiTime, ui_has_room: bool) -> bool {
        if time.is_untimed() {
            return false;
        }
        let mut st = self.lock();
        let order = st.number();
        if let EventKind::Control { cc, .. } = event.kind {
            let maps = st.ui_controls.maps(timing.device.as_deref(), event.channel, cc);
            let takes = st.ui_controls.takes(timing.device.as_deref(), event.channel, cc);
            if cc == RESET_ALL_CONTROLLERS && !takes {
                Self::outdate_own(&mut st, event, cc);
                Self::place(&mut st, timing, event, time, order, Way::Direct);
                return true;
            }
            // a mapping's pedal-up turns its knob and plays nothing, but the pedal it lets go of is up: what
            // the route sent down before there was a mapping comes up now. The UI may have no mapping any
            // more when it gets there, and by then another press may have taken its place (review 6577347832)
            let lifted = maps && lifts_hold_pedal(&event.kind) && Self::place(&mut st, timing, event, time, order, Way::HeldOnly);
            if !ui_has_room {
                // (what plays first looks at what the UI has: a pedal-up it is to follow)
                if !maps {
                    Self::place(&mut st, timing, event, time, order, Way::Direct);
                }
                Self::outdate_own(&mut st, event, cc);
                return !maps;
            } else if takes || st.with_ui.iter().any(|w| w.is(event, cc)) {
                if keeps_order(cc) {
                    let rack = st.channel;
                    let message = Waiting { order, lifts: !maps && lifts_hold_pedal(&event.kind), lifted };
                    match st.with_ui.iter_mut().rfind(|w| w.is(event, cc)).filter(|w| w.rack == rack) {
                        Some(w) => {
                            w.messages.push_back(message);
                            w.arrival_us = time.arrival_us;
                        }
                        None => {
                            let messages = VecDeque::from([message]);
                            st.with_ui.push(WithUi { source: event.source, midi_channel: event.channel, controller: cc, rack, messages, outdated: 0, arrival_us: time.arrival_us });
                        }
                    }
                }
                return false;
            }
        }
        Self::place(&mut st, timing, event, time, order, Way::Direct);
        true
    }

    /// `event`, a message of `cc`, does not wait behind what the UI has of its device: what it
    /// replaces there is not played any more, whether or not `event` finds its way. That is what plays
    /// the same rack channel. (A pedal-up and a reset lift the device's pedal on every rack channel, so
    /// also one that is still to go down. A press goes down on its own only: what the UI has for the
    /// others stands.)
    fn outdate_own(st: &mut RouteState, event: &TimedEvent, cc: u8) {
        let rack = st.channel;
        let lifts = presses(&event.kind).is_none();
        for w in st
            .with_ui
            .iter_mut()
            .filter(|w| w.source == event.source && w.midi_channel == event.channel && w.is_replaced_by(cc) && (w.rack == rack || (HOLD_PEDALS.contains(&w.controller) && lifts)))
        {
            w.outdated = w.messages.len();
        }
    }

    /// Message `order`, of `cc` of `source`, went to `rack` on `midi_channel`: what the UI still has for
    /// that instrument of other devices from before it is not played any more. (All of it when the
    /// message came straight from the device's thread; one that came back from the UI itself may have
    /// come before an older one of another device, or before a newer one.)
    fn outdate_others(with_ui: &mut [WithUi], source: EventSource, midi_channel: u8, rack: ChannelId, cc: u8, order: u64) {
        for w in with_ui.iter_mut().filter(|w| w.source != source && w.midi_channel == midi_channel && w.rack == Some(rack) && w.is_replaced_by(cc)) {
            w.outdated = w.outdated.max(w.messages.partition_point(|m| m.order < order));
        }
    }

    /// The pedal-ups the UI still has from before message `order`, a press of the hold pedal `cc` on
    /// `rack`, that are to lift that pedal: those for that rack channel, and those that lift it there
    /// because their device put it down there. Once something newer has moved the pedal they lift nothing
    /// any more. Of each device the number of the last one.
    fn waiting_lifts(with_ui: &[WithUi], pedals: &[Pedal], midi_channel: u8, rack: ChannelId, cc: u8, order: u64) -> Vec<(EventSource, u64)> {
        let last_lift = |w: &WithUi| {
            let held = pedals.iter().find(|p| (p.source, p.midi_channel, p.rack, p.cc) == (w.source, midi_channel, rack, cc));
            let lifts = |(i, m): &(usize, &Waiting)| {
                let here = w.rack == Some(rack) && *i >= w.outdated;
                m.lifts && m.order < order && (here || held.is_some_and(|p| p.order < m.order && p.moved < m.order))
            };
            w.messages.iter().enumerate().filter(lifts).map(|(_, m)| (w.source, m.order)).next_back()
        };
        with_ui.iter().filter(|w| (w.midi_channel, w.controller) == (midi_channel, cc)).filter_map(last_lift).collect()
    }

    /// The hold pedal `cc` of `rack` was lifted in the place of pedal-up `lift`, which the UI still has:
    /// that one, and what came before it, has nothing more to do there. What came after it has: whether the
    /// press it was lifted for finds room says nothing about that (review 6580571299).
    fn lifted_for(with_ui: &mut [WithUi], pedals: &mut [Pedal], midi_channel: u8, rack: ChannelId, cc: u8, lift: u64) {
        for w in with_ui.iter_mut().filter(|w| (w.midi_channel, w.controller, w.rack) == (midi_channel, cc, Some(rack))) {
            w.outdated = w.outdated.max(w.messages.partition_point(|m| m.order <= lift));
        }
        for p in pedals.iter_mut().filter(|p| (p.midi_channel, p.cc, p.rack) == (midi_channel, cc, rack)) {
            p.moved = p.moved.max(lift);
        }
    }

    /// A controller [`Self::deliver`] left to the UI, which did not use it after all (MIDI learn
    /// took the one before it, a mapping was removed meanwhile): it goes where the device's own
    /// thread would have sent it. So the route knows of every pedal it sent down, whichever
    /// thread saw it, and lifts it there (issue #49). `timing` is the UI's own for that device.
    pub fn deliver_kept(&self, timing: &mut SourceTiming, event: &TimedEvent, time: MidiTime) {
        let mut st = self.lock();
        if let EventKind::Control { cc, .. } = event.kind {
            // (its own rack channel and number, and whether something newer went there, or it lifted the pedal
            // there itself when it was played: a second time it would lift one that the song has put down since
            // (review 6578706743). One the route does not know of plays the selected one, as the newest)
            let known = st.with_ui.iter().find(|w| w.is(event, cc)).and_then(|w| {
                let first = w.messages.front()?;
                Some((w.rack, first.order, w.outdated > 0 || first.lifted))
            });
            let (rack, order, outdated) = known.unwrap_or_else(|| (st.channel, st.number(), false));
            // (a reset comes this way only when a mapping had it and is gone: it was a knob's, and as
            // a reset it would come after what was played since)
            let plays = cc != RESET_ALL_CONTROLLERS && !outdated;
            // (an outdated pedal-up still lifts the device's pedal wherever nothing newer moved it)
            if plays || lifts_hold_pedal(&event.kind) {
                Self::place(&mut st, timing, event, time, order, Way::Kept { rack, outdated });
            }
        }
        // (under the same lock: the device's thread sends its next one itself only behind this)
        Self::back_from_ui(&mut st, event, time);
    }

    /// The UI used a controller [`Self::deliver`] left to it (a mapping, MIDI learn): nothing of
    /// that message comes back to the route.
    pub fn used_by_ui(&self, event: &TimedEvent, time: MidiTime) {
        Self::back_from_ui(&mut self.lock(), event, time);
    }

    /// The UI has seen `event`, sent by the route itself, on the queue that brings it everything
    /// of the device in order: what the device left to it before that and has not arrived will not
    /// come, and is not waited for (nothing is left to it that its queue has no room for).
    pub fn seen_by_ui(&self, event: &TimedEvent, time: MidiTime) {
        self.lock().with_ui.retain(|w| w.source != event.source || w.arrival_us >= time.arrival_us);
    }

    fn back_from_ui(st: &mut RouteState, event: &TimedEvent, time: MidiTime) {
        let EventKind::Control { cc, .. } = event.kind else { return };
        let first = st.with_ui.iter().position(|w| w.is(event, cc));
        let mut i = 0;
        st.with_ui.retain_mut(|w| {
            let this = first == Some(i);
            i += 1;
            if w.source != event.source {
                return true;
            }
            if this {
                w.messages.pop_front();
                w.outdated = w.outdated.saturating_sub(1);
            }
            !w.messages.is_empty() && w.arrival_us >= time.arrival_us
        });
    }

    /// Place `event`, message `order`, on the audio stream and queue it, on the selected channel (or the
    /// one it comes back for) or where its note or pedal went down. Nothing without an engine or a channel.
    /// Answers whether a pedal-up that is not played itself ([`Way::HeldOnly`], or outdated) lifted the pedal
    /// on its own rack channel.
    fn place(st: &mut RouteState, timing: &mut SourceTiming, event: &TimedEvent, time: MidiTime, order: u64, way: Way) -> bool {
        let (rack, outdated) = match way {
            Way::Direct => (st.channel, false),
            Way::HeldOnly => (st.channel, true),
            Way::Kept { rack, outdated } => (rack, outdated),
        };
        let Some(selected) = rack else { return false };
        let RouteState { target, overflowed, owed, generation, sounding, pedals, last_frames, with_ui, sent_frames, .. } = st;
        let Some((sender, sample_rate)) = target.as_mut() else { return false };
        let source = event.source;
        // a cancellation owed to this source comes first; until it is queued its events wait
        // behind it by being dropped (counted), never ahead of it
        Self::queue_owed(sender, owed);
        if owed.contains(&source) {
            sender.status().live_input_overflows.incr();
            return false;
        }
        if timing.generation != *generation {
            // this device last played into another engine: its frames meant that stream
            timing.generation = *generation;
            timing.jitter = JitterBuffer::default();
        }
        // one order for the source, also while some of its events come through the UI
        let last = LastFrame::of(last_frames, source);
        // no stamp (the engine has not rendered yet, or a reader kept meeting the writer): as
        // soon as possible, which the engine counts as late if its block has passed
        let stamp = sender.status().block_stamp();
        let placed = match &stamp {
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
                    if !sender.send_event(s.channel, off, last.after_last(placed)) {
                        Self::overflow(sender, overflowed, owed, sounding, source);
                        return false;
                    }
                }
            }
        }
        // a controller is rendered after its last message for that instrument, whichever device sent
        // that, and after those that came back from the UI; and it is newer than what the UI still
        // has for it from before
        let after_sent = |sent: &[SentFrame], rack, cc: u8| {
            sent.iter().filter(|k| (k.rack, k.midi_channel) == (rack, event.channel) && k.holds_back(cc)).map(|k| k.frame + 1).max().unwrap_or(0)
        };
        let sent_at = |sent: &mut Vec<SentFrame>, rack: ChannelId, cc: u8, frame: u64| {
            let key = if let Way::Kept { .. } = way { None } else { Some(cc) };
            // (those the engine has rendered hold nothing back)
            sent.retain(|k| (k.rack, k.midi_channel, k.cc) != (rack, event.channel, key) && stamp.as_ref().is_none_or(|s| k.frame > s.start_frame));
            sent.push(SentFrame { rack, midi_channel: event.channel, cc: key, frame });
        };
        // (only for what the engine took: a message it refused replaces nothing)
        let sent_control = |with_ui: &mut [WithUi], sent: &mut Vec<SentFrame>, pedals: &mut [Pedal], rack: ChannelId, cc: u8, frame: u64| {
            Self::outdate_others(with_ui, source, event.channel, rack, cc, order);
            sent_at(sent, rack, cc, frame);
            for p in pedals.iter_mut().filter(|p| (p.rack, p.midi_channel) == (rack, event.channel) && p.source != source && p.is_moved_by(cc)) {
                p.moved = p.moved.max(order);
            }
        };
        // a pedal-up from before this press that the UI still has would come back too late: the notes it
        // ends would sound on under the new press (review 6574531672). So the pedal is lifted here first,
        // behind what its device sent straight there
        if let Some(cc) = presses(&event.kind) {
            let waiting = Self::waiting_lifts(with_ui, pedals, event.channel, selected, cc, order);
            if let Some(lift) = waiting.iter().map(|(_, lift)| *lift).max() {
                let up = TimedEvent { kind: EventKind::Control { cc, value: 0.0 }, ..*event };
                let after = waiting.iter().filter_map(|(s, _)| LastFrame::of(last_frames, *s).0).map(|f| f + 1).max().unwrap_or(0);
                let frame = LastFrame::of(last_frames, source).after_last(placed.max(after).max(after_sent(sent_frames, selected, cc)));
                if !sender.send_event(selected, up, frame) {
                    Self::overflow(sender, overflowed, owed, sounding, source);
                    return false;
                }
                // (it is what those of the UI were to do there, also when the press itself finds no room)
                Self::lifted_for(with_ui, pedals, event.channel, selected, cc, lift);
                sent_at(sent_frames, selected, cc, frame);
            }
        }
        let last = LastFrame::of(last_frames, source);
        // a hold pedal goes down on the selected channel and comes up on every channel it went
        // down on (review 6163609630: held on A, B selected, the pedal-up reached only B and A's
        // notes sounded on)
        match event.kind {
            EventKind::Control { cc, .. } if presses(&event.kind).is_none() && (HOLD_PEDALS.contains(&cc) || cc == RESET_ALL_CONTROLLERS) => {
                let (mut i, mut lifted_here) = (0, false);
                while i < pedals.len() {
                    let Pedal { source: s, midi_channel, cc: pedal, rack, order: pressed, moved } = pedals[i];
                    if s != source || midi_channel != event.channel || pressed > order || !pedals[i].is_moved_by(cc) {
                        i += 1;
                        continue;
                    }
                    // (something newer has moved it since)
                    if moved >= order {
                        pedals.swap_remove(i);
                        continue;
                    }
                    // (on its own rack channel the message itself follows, unless it is outdated there)
                    if rack == selected && !outdated {
                        i += 1;
                        continue;
                    }
                    // there the pedal only: a CC 121 would also reset the bend, mod wheel and
                    // pressure of everything that channel plays on that MIDI channel
                    let up = TimedEvent { kind: EventKind::Control { cc: pedal, value: 0.0 }, ..*event };
                    let frame = last.after_last(placed.max(after_sent(sent_frames, rack, pedal)));
                    if !sender.send_event(rack, up, frame) {
                        Self::overflow(sender, overflowed, owed, sounding, source);
                        // (the lift that went out on its own rack channel before stands (review 6580571299),
                        // and where none did the pedal is still to lift)
                        return lifted_here;
                    }
                    pedals.swap_remove(i);
                    sent_control(with_ui, sent_frames, pedals, rack, pedal, frame);
                    lifted_here |= rack == selected;
                }
                if outdated {
                    return lifted_here;
                }
            }
            _ => {}
        }
        let after = if let EventKind::Control { cc, .. } = event.kind { after_sent(sent_frames, channel, cc) } else { 0 };
        let stream_frame = last.after_last(placed.max(after));
        if sender.send_event(channel, *event, stream_frame) {
            overflowed.retain(|s| *s != source);
            if let EventKind::Control { cc, .. } = event.kind {
                sent_control(with_ui, sent_frames, pedals, channel, cc, stream_frame);
                // (a pedal-up or a reset; a press puts its own there)
                pedals.retain(|p| (p.source, p.midi_channel, p.rack) != (source, event.channel, channel) || p.order > order || !p.is_moved_by(cc));
            }
            // (one that found no room is not down there: its pedal-up would lift another device's)
            if let Some(cc) = presses(&event.kind) {
                let pedal = Pedal { source, midi_channel: event.channel, cc, rack: selected, order, moved: 0 };
                if pedals.len() < MAX_PEDALS {
                    pedals.push(pedal);
                }
            }
            if let EventKind::NoteOn { note_id, pitch, .. } = event.kind {
                take_sounding(sounding, source, note_id);
                if sounding.len() < MAX_SOUNDING {
                    sounding.push(Sounding { source, note_id, pitch, midi_channel: event.channel, channel });
                }
            }
        } else {
            Self::overflow(sender, overflowed, owed, sounding, source);
        }
        false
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
        rig_with(&|_| {})
    }

    /// [`rig`] with a project that `change` has changed.
    fn rig_with(change: &dyn Fn(&mut rawdawg_project::Project)) -> (Engine, rawdawg_audio_engine::EngineHandle, Arc<LiveRoute>, ChannelId) {
        let limits = EngineLimits::DEFAULT;
        let rate = SampleRate::new(SR).unwrap();
        let (mut engine, mut handle) = Engine::new(rate, 8192, &limits);
        let mut project = rawdawg_project::Project::new_default("route", serde_json::json!({}));
        project.sample_rate_hz = rate;
        change(&mut project);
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
        assert!(tap(&on, now(), true), "delivered by the device thread");
        assert!(render(&mut engine, 40) > 0.01, "the note sounds");
        assert_eq!(handle.status.late_events.get(), 0, "placed ahead of the engine, not late");
        assert_eq!(handle.status.dropped_events.get(), 0);
        // its release too, and the note dies away
        assert!(tap(&TimedEvent::note_off(0, src, 0, 1, 69), now(), true));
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
        assert!(route.deliver(&mut timing, &on, now(), true));
        assert_eq!(route.queued(), 0, "nothing was queued for it");
        // a mapped controller is the UI's (it moves a parameter); the sustain pedal is not
        route.set_destination(Some(channel), &UiControls { learn: false, mapped: vec![UiControl { device: None, channel: None, cc: 74 }] });
        assert!(!route.deliver(&mut timing, &cc(74), now(), true), "mapped CC 74 stays with the UI");
        assert!(route.deliver(&mut timing, &cc(64), now(), true), "the pedal travels with the notes");
        assert!(route.deliver(&mut timing, &on, now(), true));
        // while MIDI learn waits, every controller is the UI's; notes still play
        route.set_destination(Some(channel), &UiControls { learn: true, mapped: vec![] });
        assert!(!route.deliver(&mut timing, &cc(64), now(), true));
        assert!(route.deliver(&mut timing, &on, now(), true));
        // events rawDAWg makes itself carry no time and are the UI's
        assert!(!route.deliver(&mut timing, &on, MidiTime::UNTIMED, true));
        // audio stops (or restarts): nothing plays a note, and the UI is not left to play it
        // once an engine is back, behind a note-off that engine got directly; a controller the
        // UI keeps is still the UI's
        route.disconnect();
        assert!(!route.is_connected());
        assert!(route.deliver(&mut timing, &on, now(), true), "dealt with: shown by the UI, played by nothing");
        assert!(!route.deliver(&mut timing, &cc(64), now(), true), "while MIDI learn waits, a controller is the UI's with or without an engine");
        assert_eq!(handle.status.live_input_overflows.get(), 0);
    }

    #[test]
    fn a_note_sent_before_the_engine_ran_plays_in_its_first_block() {
        let (mut engine, handle, route, channel) = rig();
        let mut tap = route.tap("microKEY2");
        route.set_destination(Some(channel), &UiControls::default());
        // no block rendered: no stamp to place it with, so as soon as possible, on the same
        // queue as everything after it (never through the UI, where a release could pass it)
        assert!(tap(&TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 69, 0.9), now(), true));
        assert!(render(&mut engine, 40) > 0.01);
        assert_eq!(handle.status.late_events.get(), 0, "its block had not passed");
    }

    /// Fill the live queue with pitch bends from another device, as a stalled audio device would.
    fn stall(route: &LiveRoute) -> usize {
        stall_but(route, 0)
    }

    /// [`stall`], with room for `spare` more events.
    fn stall_but(route: &LiveRoute, spare: usize) -> usize {
        let mut timing = SourceTiming::default();
        let bend = TimedEvent::new(0, EventSource::MidiDevice(9), 0, EventKind::PitchBend { value: 0.1 });
        let mut n = 0;
        while route.lock().target.as_ref().is_some_and(|(s, _)| s.free_slots() > rawdawg_audio_engine::engine::LIVE_CANCEL_RESERVE + spare) {
            assert!(route.deliver(&mut timing, &bend, now(), true));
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
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now(), true));
        assert!(render(&mut engine, 20) > 0.01);
        stall(&route);
        let before = handle.status.live_input_overflows.get();
        assert!(tap(&TimedEvent::note_on(0, src, 0, 2, 64, 0.9), now(), true), "taken by the route (dropped), not handed to the UI");
        assert_eq!(handle.status.live_input_overflows.get(), before + 1, "the drop is counted");
        render(&mut engine, 1);
        assert!(tap(&TimedEvent::note_off(0, src, 0, 2, 64), now(), true));
        // everything drains; the source was cancelled after the drop: nothing of it sustains,
        // neither the dropped note nor the one held from before
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "a note of the overflowed source is still sounding");
        // and it plays normally again afterwards
        assert!(tap(&TimedEvent::note_on(0, src, 0, 3, 67, 0.9), now(), true));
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
        assert!(quiet_tap(&TimedEvent::note_on(0, quiet, 0, 1, 60, 0.9), now(), true));
        stall(&route);
        // a noisy device keeps sending into the full queue: one cancellation, not one per event
        let free = || route.lock().target.as_ref().map_or(0, |(s, _)| s.free_slots());
        let before = free();
        for k in 0..100 {
            assert!(noisy(&TimedEvent::new(0, EventSource::MidiDevice(9), 0, EventKind::PitchBend { value: k as f32 / 100.0 }), now(), true));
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
        let (mut engine, mut handle, route, channel) = rig();
        handle.send(rawdawg_audio_engine::EngineCommand::SetRecording(true)).unwrap();
        handle.send(rawdawg_audio_engine::EngineCommand::Play).unwrap();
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
            assert!(route.deliver(&mut other, &TimedEvent::new(0, EventSource::MidiDevice(9), 0, EventKind::PitchBend { value: 0.1 }), now(), true));
        }
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now(), true));
        assert_eq!(free(&route), reserve, "the note was queued");
        while route.lock().target.as_mut().is_some_and(|(s, _)| s.send_cancel(EventSource::MidiDevice(7))) {}
        assert!(route.end_source(src, &[]));
        assert_eq!(route.lock().owed, vec![src], "no room left: owed");
        // one batch drains; the next UI frame queues the cancellation behind everything before
        render(&mut engine, 1);
        route.flush();
        assert!(route.lock().owed.is_empty());
        // a fresh key on that source, with plenty of other traffic still queued
        assert!(tap(&TimedEvent::note_on(0, src, 0, 2, 64, 0.9), now(), true));
        // (the traffic before it is placed by the clock: it takes longer when this thread was slow to
        // fill the queue)
        let played = (0..4000).any(|_| {
            render(&mut engine, 1);
            std::iter::from_fn(|| handle.poll_recorded()).any(|r| matches!(r.event.kind, EventKind::NoteOn { note_id: 2, .. }))
        });
        assert!(played && render(&mut engine, 40) > 0.01, "the key sent after the cancellation was erased");
        assert!(tap(&TimedEvent::note_off(0, src, 0, 2, 64), now(), true));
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
        assert!(tap(&TimedEvent::note_on(0, src, 0, 3, 67, 0.9), now(), true));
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
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now(), true));
        assert!(tap(&TimedEvent::note_off(0, src, 0, 1, 60), now(), true));
        let limits = EngineLimits::DEFAULT;
        let rate = SampleRate::new(SR).unwrap();
        let (mut fresh, mut handle) = Engine::new(rate, 8192, &limits);
        let mut project = rawdawg_project::Project::new_default("route", serde_json::json!({}));
        project.sample_rate_hz = rate;
        fresh.install_plan(rawdawg_audio_engine::plan::compile(&project, 1, 8192, &limits, &std::collections::HashMap::new(), &rawdawg_audio_engine::NoAssets).unwrap().plan);
        route.connect(handle.take_live_input().unwrap(), SR);
        route.set_destination(Some(project.channels[0].id), &UiControls::default());
        render(&mut fresh, 1);
        assert!(tap(&TimedEvent::note_on(0, src, 0, 2, 64, 0.9), now(), true));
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
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), t, true));
        assert!(tap(&TimedEvent::note_off(0, src, 0, 1, 60), t, true));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "the release was sorted before its note and the note stuck");
        let mut last = LastFrame::default();
        assert_eq!([100, 100, 90, 300].map(|f| last.after_last(f)), [100, 101, 102, 300], "one source's frames only move forward");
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
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 57, 0.9), now(), true));
        assert!(tap(&TimedEvent::note_on(0, src, 1, 2, 60, 0.9), now(), true));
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
        assert!(tap(&TimedEvent::note_on(0, src, 1, 1, 60, 0.9), now(), true));
        assert!(render(&mut engine, 40) > 0.01);
        route.set_destination(Some(b), &none);
        assert!(tap(&TimedEvent::note_off(0, src, 1, 1, 60), now(), true));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "A's note was not released");
        // a key pressed now plays on B, and its release finds it there
        assert!(tap(&TimedEvent::note_on(0, src, 1, 2, 64, 0.9), now(), true));
        assert!(render(&mut engine, 40) > 0.01);
        assert!(tap(&TimedEvent::note_off(0, src, 1, 2, 64), now(), true));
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
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now(), true));
        route.set_destination(Some(b), &none);
        assert!(tap(&TimedEvent::note_on(0, src, 0, 2, 64, 0.9), now(), true));
        render(&mut engine, 40);
        assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 }), now(), true));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "A's and B's notes on MIDI channel 0 end");
        // another MIDI channel's note on A plays on through a CC 123 on channel 0
        route.set_destination(Some(a), &none);
        assert!(tap(&TimedEvent::note_on(0, src, 1, 3, 67, 0.9), now(), true));
        route.set_destination(Some(b), &none);
        assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 }), now(), true));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) > 0.01, "A's note on MIDI channel 1 sounds");
        assert!(tap(&TimedEvent::note_off(0, src, 1, 3, 67), now(), true));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "and its own note off still finds it on A");
        assert_eq!(handle.status.dropped_events.get(), 0);
        // the selected channel's notes stay known through its CC 123 (an instrument there that
        // takes no CC 123, a VST3 plugin, still needs their note-offs): selected B, CC 123 on
        // MIDI channel 0, then A selected before the key comes up: its note-off goes to B
        assert!(tap(&TimedEvent::note_on(0, src, 0, 4, 60, 0.9), now(), true));
        assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 }), now(), true));
        let known = |route: &LiveRoute| route.lock().sounding.iter().map(|s| (s.note_id, s.channel)).collect::<Vec<_>>();
        assert_eq!(known(&route), vec![(2, b), (4, b)], "B's notes (its key 64 is still down too) stay known on B");
        route.set_destination(Some(a), &none);
        assert!(tap(&TimedEvent::note_off(0, src, 0, 4, 60), now(), true));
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
            assert!(tap(&pedal(0, 1.0), now(), true));
            assert!(tap(&pedal(1, 1.0), now(), true));
            assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now(), true));
            assert!(tap(&TimedEvent::note_on(0, src, 1, 2, 67, 0.9), now(), true));
            render(&mut engine, 40);
            route.set_destination(Some(b), &none);
            assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 123, value: 0.0 }), now(), true));
            assert!(tap(&TimedEvent::note_off(0, src, 1, 2, 67), now(), true));
            render(&mut engine, 4000);
            assert!(render(&mut engine, 20) > 0.01, "the pedals hold A's notes");
            assert!(tap(&lift, now(), true));
            render(&mut engine, 4000);
            assert!(render(&mut engine, 20) > 0.01, "MIDI channel 1's pedal still holds its note on A");
            assert!(tap(&pedal(1, 0.0), now(), true));
            render(&mut engine, 4000);
            assert!(render(&mut engine, 20) < 1e-3, "{:?} and channel 1's pedal-up, B selected, lift A's pedals", lift.kind);
            assert!(route.lock().pedals.is_empty());
            assert_eq!(handle.status.dropped_events.get(), 0);
        }
    }

    /// The recorder's events of a controller: its number and value (0–127), in the order played.
    fn played_controls(handle: &mut rawdawg_audio_engine::EngineHandle) -> Vec<(u8, u8)> {
        std::iter::from_fn(|| handle.poll_recorded())
            .filter_map(|r| match r.event.kind {
                EventKind::Control { cc, value } => Some((cc, (value * 127.0).round() as u8)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_pedal_up_never_overtakes_the_pedal_down_that_the_ui_still_has() {
        use rawdawg_audio_engine::EngineCommand;
        // review of 2026-12-26: MIDI learn ends while the pedal-down is on its way through the UI.
        // The route is told so before the UI comes to the pedal, and the pedal-up went to the
        // engine directly: the down behind it held the notes for good
        let src = EventSource::MidiDevice(0);
        let control = |ch, cc, value| TimedEvent::new(0, src, ch, EventKind::Control { cc, value });
        let learning = UiControls { learn: true, mapped: Vec::new() };
        let lift = control(0, 64, 0.0);
        let (mut engine, mut handle, route, channel) = rig();
        handle.send(EngineCommand::SetRecording(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render(&mut engine, 1);
        let mut tap = route.tap("microKEY2");
        let mut ui = SourceTiming::default();
        route.set_destination(Some(channel), &learning);
        let (down, pressed) = (control(0, 64, 1.0), now());
        assert!(!tap(&down, pressed, true), "every controller is the UI's while MIDI learn waits");
        assert!(!tap(&control(0, 123, 0.0), pressed, true));
        route.set_destination(Some(channel), &UiControls::default());
        let lifted = now();
        assert!(!tap(&lift, lifted, true), "behind the pedal-down, which the UI has");
        // other controllers, another MIDI channel's pedal and notes do not wait
        assert!(tap(&control(0, 1, 0.5), now(), true));
        assert!(tap(&control(1, 64, 0.0), now(), true));
        assert!(tap(&control(0, 123, 0.0), now(), true));
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now(), true));
        assert!(tap(&TimedEvent::note_off(0, src, 0, 1, 60), now(), true));
        route.deliver_kept(&mut ui, &down, pressed);
        assert!(!route.lock().pedals.is_empty(), "down");
        let again = now();
        assert!(!tap(&down, again, true), "the pedal-up is still with the UI");
        route.deliver_kept(&mut ui, &lift, lifted);
        route.deliver_kept(&mut ui, &down, again);
        assert!(route.lock().with_ui.is_empty());
        assert!(tap(&lift, now(), true), "nothing of the pedal is with the UI: the device's own thread again");
        render(&mut engine, 40);
        let pedal: Vec<_> = played_controls(&mut handle).into_iter().filter(|c| c.0 == 64).collect();
        assert_eq!(pedal.iter().skip_while(|c| **c == (64, 0)).copied().collect::<Vec<_>>(), [(64, 127), (64, 0), (64, 127), (64, 0)]);
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) < 1e-3, "the pedal is up");
    }

    #[test]
    fn a_reset_of_all_controllers_never_waits_and_only_what_it_resets_is_outdated() {
        use rawdawg_audio_engine::EngineCommand;
        // review of 2026-12-28: a reset that waited behind the UI was dropped for a pedal message
        // the UI had no room for, and the bend from before it stayed. It never waits now
        let src = EventSource::MidiDevice(0);
        let event = |kind| TimedEvent::new(0, src, 0, kind);
        let control = |cc, value| event(EventKind::Control { cc, value });
        let reset = control(121, 0.0);
        let learning = UiControls { learn: true, mapped: Vec::new() };
        let recording = || {
            let (mut engine, mut handle, route, channel) = rig();
            handle.send(EngineCommand::SetRecording(true)).unwrap();
            handle.send(EngineCommand::Play).unwrap();
            render(&mut engine, 1);
            let tap = route.tap("microKEY2");
            (engine, handle, route, channel, tap)
        };
        let played = |handle: &mut rawdawg_audio_engine::EngineHandle| -> Vec<(u8, u8)> {
            std::iter::from_fn(|| handle.poll_recorded())
                .filter_map(|r| match r.event.kind {
                    EventKind::PitchBend { value } => Some((200, (value * 100.0).round() as u8)),
                    EventKind::Control { cc, value } => Some((cc, (value * 127.0).round() as u8)),
                    _ => None,
                })
                .collect()
        };
        // MIDI learn waits, a bend is held: the reset, then a pedal-down without room, then a bend
        for room in [true, false] {
            let (mut engine, mut handle, route, channel, mut tap) = recording();
            route.set_destination(Some(channel), &learning);
            assert!(tap(&event(EventKind::PitchBend { value: 0.5 }), now(), true));
            assert!(tap(&reset, now(), room), "no control to learn");
            assert!(tap(&control(64, 1.0), now(), false));
            assert!(tap(&event(EventKind::PitchBend { value: 0.25 }), now(), true));
            assert!(route.lock().with_ui.is_empty() && !route.lock().pedals.is_empty());
            render(&mut engine, 40);
            assert_eq!(played(&mut handle), [(200, 50), (121, 0), (64, 127), (200, 25)]);
        }
        // what the UI still has when the reset comes: older, so what the reset puts back is not
        // played after it, and the rest is; another MIDI channel's is not concerned
        let (mut engine, mut handle, route, channel, mut tap) = recording();
        let mut ui = SourceTiming::default();
        route.set_destination(Some(channel), &learning);
        let before = now();
        let other = TimedEvent { channel: 1, ..control(1, 0.25) };
        let left = [control(1, 1.0), control(11, 0.5), control(64, 1.0), control(66, 1.0), control(101, 0.0), control(7, 0.5), control(74, 0.75), other];
        for e in &left {
            assert!(!tap(e, before, true));
        }
        assert!(tap(&reset, now(), true));
        let after = now();
        assert!(!tap(&control(1, 0.5), after, true), "behind the ones the UI has");
        for e in &left {
            route.deliver_kept(&mut ui, e, before);
        }
        route.deliver_kept(&mut ui, &control(1, 0.5), after);
        assert!(route.lock().with_ui.is_empty() && route.lock().pedals.is_empty());
        render(&mut engine, 40);
        assert_eq!(played(&mut handle), [(121, 0), (7, 64), (74, 95), (1, 32), (1, 64)]);
        // steps add up: one that found no room does not stand for the ones before it
        let (mut engine, mut handle, route, channel, mut tap) = recording();
        route.set_destination(Some(channel), &learning);
        let before = now();
        assert!(!tap(&control(96, 0.0), before, true));
        assert!(tap(&control(96, 0.0), now(), false));
        route.deliver_kept(&mut ui, &control(96, 0.0), before);
        render(&mut engine, 40);
        assert_eq!(played(&mut handle), [(96, 0), (96, 0)]);
        // a mapping's reset moves a knob: it never plays, also when the mapping is gone meanwhile
        let (mut engine, mut handle, route, channel, mut tap) = recording();
        route.set_destination(Some(channel), &UiControls { learn: true, mapped: vec![UiControl { device: None, channel: None, cc: 121 }] });
        let before = now();
        assert!(!tap(&reset, before, true) && !tap(&reset, before, false));
        route.set_destination(Some(channel), &UiControls::default());
        assert!(tap(&control(64, 1.0), now(), true), "nothing to wait for");
        route.deliver_kept(&mut ui, &reset, before);
        render(&mut engine, 40);
        assert_eq!(played(&mut handle), [(64, 127)]);
    }

    /// Whether the instrument of `rack` holds the notes of `midi_channel` with its pedal: a key is
    /// pressed there and let go, by a device of its own.
    fn pedal_is_down(engine: &mut Engine, route: &Arc<LiveRoute>, rack: ChannelId, midi_channel: u8) -> bool {
        let (selected, controls) = route.destination();
        route.set_destination(Some(rack), &UiControls::default());
        let (mut tap, probe) = (route.tap("probe"), EventSource::MidiDevice(9));
        assert!(tap(&TimedEvent::note_on(0, probe, midi_channel, 1, 60, 0.9), now(), true));
        render(engine, 40);
        assert!(tap(&TimedEvent::note_off(0, probe, midi_channel, 1, 60), now(), true));
        render(engine, 4000);
        let holds = render(engine, 20) > 0.01;
        assert!(tap(&TimedEvent::new(0, probe, midi_channel, EventKind::Control { cc: 120, value: 0.0 }), now(), true));
        render(engine, 100);
        route.set_destination(selected, &controls);
        holds
    }

    #[test]
    fn what_one_device_sends_an_instrument_outdates_what_the_ui_has_for_it_of_another() {
        // review of 2026-12-28 (6526475273): the pedal-down of A was with the UI when B's reset went to
        // the engine, and put the pedal, which the instrument's devices share, down again behind it
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let control = |source, ch, cc, value| TimedEvent::new(0, source, ch, EventKind::Control { cc, value });
        let learning = UiControls { learn: true, mapped: Vec::new() };
        let none = UiControls::default();
        let (reset, up) = (control(b, 0, 121, 0.0), control(b, 0, 64, 0.0));
        for lift in [reset, up] {
            let (mut engine, _handle, route, x, y) = rig2();
            render(&mut engine, 1);
            let (mut tap_a, mut tap_b, mut ui) = (route.tap("A"), route.tap("B"), SourceTiming::default());
            // A's pedal goes down three times: on X, on X's next MIDI channel, and on Y
            route.set_destination(Some(x), &learning);
            let pressed = now();
            assert!(!tap_a(&control(a, 0, 64, 1.0), pressed, true) && !tap_a(&control(a, 1, 64, 1.0), pressed, true));
            route.set_destination(Some(y), &learning);
            assert!(!tap_a(&control(a, 0, 64, 1.0), pressed, true));
            // MIDI learn ends, and B's message goes to X
            route.set_destination(Some(x), &none);
            assert!(tap_b(&lift, now(), true));
            render(&mut engine, 40);
            route.deliver_kept(&mut ui, &control(a, 0, 64, 1.0), pressed);
            route.deliver_kept(&mut ui, &control(a, 1, 64, 1.0), pressed);
            route.deliver_kept(&mut ui, &control(a, 0, 64, 1.0), pressed);
            assert!(route.lock().with_ui.is_empty());
            render(&mut engine, 40);
            assert!(!pedal_is_down(&mut engine, &route, x, 0), "{:?}", lift.kind);
            assert!(pedal_is_down(&mut engine, &route, x, 1), "another MIDI channel");
            assert!(pedal_is_down(&mut engine, &route, y, 0), "another rack channel, where it was pressed");
            // a press after B's message counts
            assert!(tap_a(&control(a, 0, 64, 1.0), now(), true));
            render(&mut engine, 40);
            assert!(pedal_is_down(&mut engine, &route, x, 0));
        }
        // B lifts its own pedal on Y with X selected: what the UI has for Y is older too
        let (mut engine, _handle, route, x, y) = rig2();
        render(&mut engine, 1);
        let (mut tap_a, mut tap_b, mut ui) = (route.tap("A"), route.tap("B"), SourceTiming::default());
        route.set_destination(Some(y), &none);
        assert!(tap_b(&control(b, 0, 64, 1.0), now(), true));
        route.set_destination(Some(y), &learning);
        let pressed = now();
        assert!(!tap_a(&control(a, 0, 64, 1.0), pressed, true));
        route.set_destination(Some(x), &none);
        assert!(tap_b(&up, now(), true));
        render(&mut engine, 40);
        route.deliver_kept(&mut ui, &control(a, 0, 64, 1.0), pressed);
        render(&mut engine, 40);
        assert!(!pedal_is_down(&mut engine, &route, y, 0));
    }

    #[test]
    fn what_another_device_sends_is_rendered_after_what_came_back_from_the_ui_before_it() {
        use rawdawg_audio_engine::EngineCommand;
        // the UI's messages are placed later than a device's own: B's reset, sent after A's
        // pedal-down came back, was rendered before it
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let control = |source, cc, value| TimedEvent::new(0, source, 0, EventKind::Control { cc, value });
        let (mut engine, mut handle, route, channel) = rig();
        handle.send(EngineCommand::SetRecording(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render(&mut engine, 1);
        route.set_destination(Some(channel), &UiControls::default());
        let (mut tap_b, mut ui) = (route.tap("B"), SourceTiming::default());
        let ago = |ms: u64| {
            let t = now().arrival_us - ms * 1000;
            MidiTime { device_us: t, arrival_us: t }
        };
        // (the first says how late the UI gets them)
        route.deliver_kept(&mut ui, &control(a, 7, 0.5), ago(60));
        route.deliver_kept(&mut ui, &control(a, 64, 1.0), ago(0));
        assert!(tap_b(&control(b, 121, 0.0), ago(0), true));
        assert_eq!(route.lock().sent_frames.iter().filter(|k| k.cc.is_none()).count(), 1);
        render(&mut engine, 1000);
        assert_eq!(played_controls(&mut handle), [(7, 64), (64, 127), (121, 0)]);
        assert!(!pedal_is_down(&mut engine, &route, channel, 0));
        // A's own thread is held up, so its events are placed later than B's: B's pedal-up, after A's
        // pedal-down, waits for it. Another controller of B does not
        for up in [control(b, 64, 0.0), control(b, 121, 0.0)] {
            let (mut engine, mut handle, route, channel) = rig();
            handle.send(EngineCommand::SetRecording(true)).unwrap();
            handle.send(EngineCommand::Play).unwrap();
            render(&mut engine, 1);
            route.set_destination(Some(channel), &UiControls::default());
            let (mut tap_a, mut tap_b) = (route.tap("A"), route.tap("B"));
            assert!(tap_a(&control(a, 7, 0.5), ago(60), true));
            assert!(tap_a(&control(a, 64, 1.0), ago(0), true));
            assert!(tap_b(&control(b, 11, 0.5), ago(0), true));
            assert!(tap_b(&up, ago(0), true));
            render(&mut engine, 1000);
            let EventKind::Control { cc, .. } = up.kind else { unreachable!() };
            assert_eq!(played_controls(&mut handle), [(7, 64), (11, 64), (64, 127), (cc, 0)]);
            assert!(!pedal_is_down(&mut engine, &route, channel, 0));
        }
    }

    #[test]
    fn a_pedal_message_the_ui_kept_goes_where_it_was_played() {
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let pedal = |source, value| TimedEvent::new(0, source, 0, EventKind::Control { cc: 64, value });
        let learning = UiControls { learn: true, mapped: Vec::new() };
        let none = UiControls::default();
        // the pedal goes down on X, MIDI learn waits, Y is selected, and it comes up. What was sent
        // to Y meanwhile outdates that pedal-up there, and X is lifted all the same: B pressed its
        // pedal on Y; or A did again, with no room for it on the way to the UI
        for (presser, room) in [(b, true), (a, false)] {
            let (mut engine, _handle, route, x, y) = rig2();
            render(&mut engine, 1);
            let (mut tap_a, mut tap_b, mut ui) = (route.tap("A"), route.tap("B"), SourceTiming::default());
            route.set_destination(Some(x), &none);
            assert!(tap_a(&pedal(a, 1.0), now(), true));
            route.set_destination(Some(y), &learning);
            let lifted = now();
            assert!(!tap_a(&pedal(a, 0.0), lifted, true));
            route.set_destination(Some(y), &none);
            std::thread::sleep(std::time::Duration::from_millis(1));
            let tap = if presser == a { &mut tap_a } else { &mut tap_b };
            assert!(tap(&pedal(presser, 1.0), now(), room));
            route.deliver_kept(&mut ui, &pedal(a, 0.0), lifted);
            assert!(route.lock().with_ui.is_empty());
            render(&mut engine, 100);
            assert!(!pedal_is_down(&mut engine, &route, x, 0), "{presser:?}");
            assert!(pedal_is_down(&mut engine, &route, y, 0), "{presser:?}");
        }
        // a press on X after that pedal-up stays: the pedal-up lifts what went down before it
        let (mut engine, _handle, route, x, y) = rig2();
        render(&mut engine, 1);
        let (mut tap_a, mut ui) = (route.tap("A"), SourceTiming::default());
        route.set_destination(Some(x), &none);
        assert!(tap_a(&pedal(a, 1.0), now(), true));
        route.set_destination(Some(y), &learning);
        let lifted = now();
        assert!(!tap_a(&pedal(a, 0.0), lifted, true));
        route.set_destination(Some(x), &none);
        std::thread::sleep(std::time::Duration::from_millis(1));
        assert!(tap_a(&pedal(a, 1.0), now(), false));
        route.deliver_kept(&mut ui, &pedal(a, 0.0), lifted);
        render(&mut engine, 100);
        assert!(pedal_is_down(&mut engine, &route, x, 0) && !pedal_is_down(&mut engine, &route, y, 0));
        // the press is still with the UI when Y is selected and the pedal comes up, with no room for
        // it there: it does not go down on X any more
        let (mut engine, _handle, route, x, y) = rig2();
        render(&mut engine, 1);
        let (mut tap_a, mut ui) = (route.tap("A"), SourceTiming::default());
        route.set_destination(Some(x), &learning);
        let pressed = now();
        assert!(!tap_a(&pedal(a, 1.0), pressed, true));
        route.set_destination(Some(y), &none);
        assert!(tap_a(&pedal(a, 0.0), now(), false));
        route.deliver_kept(&mut ui, &pedal(a, 1.0), pressed);
        render(&mut engine, 100);
        assert!(!pedal_is_down(&mut engine, &route, x, 0) && !pedal_is_down(&mut engine, &route, y, 0));
        assert!(route.lock().pedals.is_empty());
        // down on X, up on Y, all through the UI: each where it was played, in order
        route.set_destination(Some(x), &learning);
        let pressed = now();
        assert!(!tap_a(&pedal(a, 1.0), pressed, true));
        route.set_destination(Some(y), &learning);
        assert!(!tap_a(&pedal(a, 0.0), pressed, true));
        route.set_destination(Some(y), &none);
        route.deliver_kept(&mut ui, &pedal(a, 1.0), pressed);
        render(&mut engine, 100);
        assert!(pedal_is_down(&mut engine, &route, x, 0) && !pedal_is_down(&mut engine, &route, y, 0));
        route.deliver_kept(&mut ui, &pedal(a, 0.0), pressed);
        render(&mut engine, 100);
        assert!(!pedal_is_down(&mut engine, &route, x, 0));
        assert!(route.lock().pedals.is_empty() && route.lock().with_ui.is_empty());
    }

    #[test]
    fn a_pedal_on_one_rack_channel_says_nothing_about_another() {
        // review of 2026-12-31 (6569786971): X's pedal-up was with the UI when the pedal went down
        // again on Y, sent straight there; that outdated the pedal-up, and X sounded on for good
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let pedal = |source, value| TimedEvent::new(0, source, 0, EventKind::Control { cc: 64, value });
        let learning = UiControls { learn: true, mapped: Vec::new() };
        let none = UiControls::default();
        // (arrival times that differ, however fast this runs)
        let later = || {
            std::thread::sleep(std::time::Duration::from_millis(1));
            now()
        };
        let (mut engine, _handle, route, x, y) = rig2();
        render(&mut engine, 1);
        let (mut tap_a, mut ui) = (route.tap("A"), SourceTiming::default());
        route.set_destination(Some(x), &none);
        assert!(tap_a(&pedal(a, 1.0), later(), true));
        route.set_destination(Some(x), &learning);
        let lifted = later();
        assert!(!tap_a(&pedal(a, 0.0), lifted, true));
        route.set_destination(Some(y), &none);
        assert!(tap_a(&pedal(a, 1.0), later(), false), "no room on the way to the UI");
        route.deliver_kept(&mut ui, &pedal(a, 0.0), lifted);
        render(&mut engine, 100);
        assert!(!pedal_is_down(&mut engine, &route, x, 0) && pedal_is_down(&mut engine, &route, y, 0));
        assert_eq!(route.lock().pedals.iter().map(|p| p.rack).collect::<Vec<_>>(), [y]);
        // a press for X that is with the UI goes down there too, and one pedal-up lifts both
        let (mut engine, _handle, route, x, y) = rig2();
        render(&mut engine, 1);
        let (mut tap_a, mut ui) = (route.tap("A"), SourceTiming::default());
        route.set_destination(Some(x), &learning);
        let pressed = later();
        assert!(!tap_a(&pedal(a, 0.6), pressed, true));
        route.set_destination(Some(y), &none);
        assert!(tap_a(&pedal(a, 0.7), later(), false));
        route.deliver_kept(&mut ui, &pedal(a, 0.6), pressed);
        render(&mut engine, 100);
        assert!(pedal_is_down(&mut engine, &route, x, 0) && pedal_is_down(&mut engine, &route, y, 0));
        assert!(tap_a(&pedal(a, 0.0), later(), true));
        render(&mut engine, 100);
        assert!(!pedal_is_down(&mut engine, &route, x, 0) && !pedal_is_down(&mut engine, &route, y, 0));
        // a pedal-up for X outdated by one that plays nowhere (no channel is selected) still lifts X
        route.set_destination(Some(x), &none);
        assert!(tap_a(&pedal(a, 1.0), later(), true));
        route.set_destination(Some(x), &learning);
        let lifted = later();
        assert!(!tap_a(&pedal(a, 0.1), lifted, true));
        route.set_destination(None, &none);
        assert!(tap_a(&pedal(a, 0.0), later(), false));
        assert!(route.lock().with_ui.iter().all(|w| w.outdated == 1));
        route.deliver_kept(&mut ui, &pedal(a, 0.1), lifted);
        render(&mut engine, 100);
        assert!(!pedal_is_down(&mut engine, &route, x, 0) && route.lock().pedals.is_empty());
        // the other way round: A's pedal-up, played on Y, comes back after B's pedal went down on X,
        // where A's was. X is B's now; when B's was there before that pedal-up, it lifts X
        for b_first in [false, true] {
            let (mut engine, _handle, route, x, y) = rig2();
            render(&mut engine, 1);
            let (mut tap_a, mut tap_b, mut ui) = (route.tap("A"), route.tap("B"), SourceTiming::default());
            route.set_destination(Some(x), &none);
            assert!(tap_a(&pedal(a, 1.0), later(), true));
            if b_first {
                assert!(tap_b(&pedal(b, 1.0), later(), true));
            }
            route.set_destination(Some(y), &learning);
            let lifted = later();
            assert!(!tap_a(&pedal(a, 0.0), lifted, true));
            route.set_destination(Some(x), &none);
            if !b_first {
                assert!(tap_b(&pedal(b, 1.0), later(), true));
            }
            render(&mut engine, 100);
            route.deliver_kept(&mut ui, &pedal(a, 0.0), lifted);
            render(&mut engine, 100);
            assert_eq!(pedal_is_down(&mut engine, &route, x, 0), !b_first, "the last one to move it: B first {b_first}");
            assert!(route.lock().pedals.iter().all(|p| p.source == b), "A's is up");
            assert!(tap_b(&pedal(b, 0.0), later(), true));
            render(&mut engine, 100);
            assert!(!pedal_is_down(&mut engine, &route, x, 0));
        }
    }

    #[test]
    fn what_two_devices_left_to_the_ui_counts_in_the_order_it_was_played() {
        // review of 2026-12-31 (6571584108): A's pedal-down and B's pedal-up after it were both with the
        // UI, which had them back the other way round, and the pedal stayed down
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let pedal = |source, value| TimedEvent::new(0, source, 0, EventKind::Control { cc: 64, value });
        let learning = UiControls { learn: true, mapped: Vec::new() };
        let none = UiControls::default();
        // the times say nothing: both arrived in the same moment, or the first one's thread was late
        for (first_us, then_us) in [(5, 5), (9, 5), (5, 9)] {
            let at = |us| MidiTime { device_us: us, arrival_us: us };
            for back in [[0, 1, 2], [0, 2, 1], [2, 0, 1]] {
                // A (which held it before, or not) and B move the pedal; A does it twice
                for (held, moves, down) in [(false, [0.0, 1.0, 0.0], false), (true, [1.0, 0.0, 1.0], true), (true, [1.0, 1.0, 0.0], false), (false, [1.0, 0.0, 1.0], true)] {
                    let (mut engine, _handle, route, x, y) = rig2();
                    render(&mut engine, 1);
                    let (mut tap_a, mut tap_b) = (route.tap("A"), route.tap("B"));
                    let (mut ui_a, mut ui_b) = (SourceTiming::default(), SourceTiming::default());
                    if held {
                        // on another rack channel too, where nobody else plays
                        for rack in [y, x] {
                            route.set_destination(Some(rack), &none);
                            assert!(tap_a(&pedal(a, 1.0), at(1), true));
                        }
                    }
                    route.set_destination(Some(x), &learning);
                    let played = [(pedal(a, moves[0]), at(first_us)), (pedal(a, moves[1]), at(first_us)), (pedal(b, moves[2]), at(then_us))];
                    for (event, time) in &played {
                        let tap = if event.source == a { &mut tap_a } else { &mut tap_b };
                        assert!(!tap(event, *time, true));
                    }
                    route.set_destination(Some(x), &none);
                    for i in back {
                        let (event, time) = &played[i];
                        route.deliver_kept(if event.source == a { &mut ui_a } else { &mut ui_b }, event, *time);
                        render(&mut engine, 100);
                    }
                    let case = format!("{first_us}, {then_us} back {back:?}: {held} {moves:?}");
                    assert_eq!(pedal_is_down(&mut engine, &route, x, 0), down, "{case}");
                    // A's pedal-ups lift it where only A had it
                    assert_eq!(pedal_is_down(&mut engine, &route, y, 0), held && moves[..2] == [1.0, 1.0], "{case}");
                    assert!(route.lock().with_ui.is_empty(), "{case}");
                }
            }
        }
        // A's own pedal-up, played directly on another rack channel (the UI has no room), replaced all it had left with the UI
        // for this one: B's, older than A's second, does not bring that one back to life
        let (mut engine, _handle, route, x, y) = rig2();
        render(&mut engine, 1);
        let (mut tap_a, mut tap_b) = (route.tap("A"), route.tap("B"));
        let (mut ui_a, mut ui_b) = (SourceTiming::default(), SourceTiming::default());
        let t = now();
        route.set_destination(Some(x), &learning);
        assert!(!tap_a(&pedal(a, 0.0), t, true) && !tap_b(&pedal(b, 0.0), t, true) && !tap_a(&pedal(a, 1.0), t, true));
        route.set_destination(Some(y), &none);
        assert!(tap_a(&pedal(a, 0.0), t, false));
        route.deliver_kept(&mut ui_b, &pedal(b, 0.0), t);
        route.deliver_kept(&mut ui_a, &pedal(a, 0.0), t);
        route.deliver_kept(&mut ui_a, &pedal(a, 1.0), t);
        render(&mut engine, 100);
        assert!(!pedal_is_down(&mut engine, &route, x, 0) && route.lock().with_ui.is_empty());
        // what B played on another rack channel, or another controller, replaces nothing of A's
        let (mut engine, _handle, route, x, y) = rig2();
        render(&mut engine, 1);
        let (mut tap_a, mut tap_b, mut ui) = (route.tap("A"), route.tap("B"), SourceTiming::default());
        let wheel = TimedEvent::new(0, b, 0, EventKind::Control { cc: 1, value: 0.5 });
        let t = now();
        route.set_destination(Some(x), &learning);
        assert!(!tap_a(&pedal(a, 1.0), t, true) && !tap_b(&wheel, t, true));
        route.set_destination(Some(y), &learning);
        assert!(!tap_b(&pedal(b, 0.0), t, true));
        for (event, ui) in [(&wheel, &mut SourceTiming::default()), (&pedal(b, 0.0), &mut SourceTiming::default()), (&pedal(a, 1.0), &mut ui)] {
            route.deliver_kept(ui, event, t);
        }
        render(&mut engine, 100);
        assert!(pedal_is_down(&mut engine, &route, x, 0) && !pedal_is_down(&mut engine, &route, y, 0));
    }

    #[test]
    fn a_pedal_that_goes_down_ends_what_an_older_pedal_up_the_ui_still_has_is_to_end() {
        use rawdawg_audio_engine::EngineCommand;
        // review of 2026-12-31 (6574531672): the last message of a pedal stands, but the one before it did
        // something too. A's pedal-up was with the UI when B's pedal went down: it was not played any
        // more, and the note A's pedal had held sounded on under B's
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let control = |source, cc, value| TimedEvent::new(0, source, 0, EventKind::Control { cc, value });
        let learning = UiControls { learn: true, mapped: Vec::new() };
        let none = UiControls::default();
        let ago = |ms: u64| {
            let t = now().arrival_us - ms * 1000;
            MidiTime { device_us: t, arrival_us: t }
        };
        let sounding = |engine: &mut Engine, handle: &rawdawg_audio_engine::EngineHandle| {
            render(engine, 4000);
            handle.status.active_voices.load(std::sync::atomic::Ordering::Relaxed)
        };
        for (cc, way) in [
            (64, "straight there"),
            (66, "straight there"),
            (69, "straight there"),
            (64, "after a late key-up"),
            (64, "back from the UI first"),
            (69, "back from the UI first"),
            (64, "of the same device, without room"),
            (66, "of the same device, without room"),
            (64, "where another channel was selected in between"),
            (64, "there, and of the same device, without room"),
        ] {
            let (mut engine, mut handle, route, x, y) = rig2();
            handle.send(EngineCommand::SetRecording(true)).unwrap();
            handle.send(EngineCommand::Play).unwrap();
            render(&mut engine, 1);
            let (mut tap_a, mut tap_b) = (route.tap("A"), route.tap("B"));
            let (mut ui_a, mut ui_b) = (SourceTiming::default(), SourceTiming::default());
            let case = format!("CC {cc}, {way}");
            // (our own instruments have the sustain pedal only; the others are for hosted ones)
            let holds = u64::from(cc == 64);
            route.set_destination(Some(x), &none);
            // (a device whose first message took long has a longer delay: its key-up is placed well after
            // its pedal, and after what B plays next)
            let late = way == "after a late key-up";
            let times = if late { [60, 40, 0] } else { [0; 3] };
            assert!(tap_a(&TimedEvent::note_on(0, a, 0, 1, 60, 0.9), ago(times[0]), true));
            assert!(tap_a(&control(a, cc, 1.0), ago(times[1]), true));
            assert!(tap_a(&TimedEvent::note_off(0, a, 0, 1, 60), ago(times[2]), true));
            if !late {
                assert_eq!(sounding(&mut engine, &handle), holds, "{case}: A's pedal holds it");
            }
            let elsewhere = way.contains("there, and") || way.contains("another channel");
            route.set_destination(Some(if elsewhere { y } else { x }), &learning);
            let (lifted, pressed) = (now(), now());
            assert!(!tap_a(&control(a, cc, 0.0), lifted, true));
            let by_a = way.contains("same device");
            let press = control(if by_a { a } else { b }, cc, 1.0);
            if way == "back from the UI first" {
                assert!(!tap_b(&press, pressed, true));
                route.set_destination(Some(x), &none);
                route.deliver_kept(&mut ui_b, &press, pressed);
            } else {
                route.set_destination(Some(x), &none);
                assert!(if by_a { tap_a(&press, pressed, false) } else { tap_b(&press, pressed, true) });
            }
            assert!(tap_b(&TimedEvent::note_on(0, b, 0, 1, 72, 0.9), now(), true));
            assert_eq!(sounding(&mut engine, &handle), 1, "{case}: the new one only");
            assert_eq!(played_controls(&mut handle), [(cc, 127), (cc, 0), (cc, 127)], "{case}");
            // the new one is held by the new pedal
            assert!(tap_b(&TimedEvent::note_off(0, b, 0, 1, 72), now(), true));
            assert_eq!(sounding(&mut engine, &handle), holds, "{case}");
            // what the UI has comes back, and says nothing any more here (it goes where it was played)
            route.deliver_kept(&mut ui_a, &control(a, cc, 0.0), lifted);
            assert_eq!(sounding(&mut engine, &handle), holds, "{case}");
            assert_eq!(played_controls(&mut handle), if elsewhere { vec![(cc, 0)] } else { vec![] }, "{case}");
            assert!(route.lock().with_ui.is_empty(), "{case}");
            assert!(tap_b(&control(b, cc, 0.0), now(), true));
            assert_eq!(sounding(&mut engine, &handle), 0, "{case}");
        }
        // the pedal comes up only where a pedal-up is on its way that was to lift it and is older
        let mapped = UiControls { learn: false, mapped: vec![UiControl { device: Some("A".into()), channel: None, cc: 64 }] };
        for (case, played) in [
            ("a mapping's pedal-up", &[127, 0, 127][..]),
            ("a mapping's pedal-up, of a pedal that is not down here", &[127, 127]),
            ("a pedal-up on another MIDI channel", &[127, 127]),
            ("another controller", &[127, 127]),
            ("a pedal-down", &[127, 127]),
            ("a pedal-up elsewhere, of a pedal that is not down here", &[127, 127]),
            ("a pedal-up elsewhere, and A has another pedal down here", &[1, 127]),
            ("a pedal-up played after the press", &[127, 127, 0]),
            ("a pedal-up that another replaced", &[127, 0, 127]),
            ("a pedal-up elsewhere, and B lifted it here", &[127, 0, 127]),
            ("a pedal-up elsewhere, and A pressed it here again", &[127, 0, 127, 127]),
            ("two presses after it", &[127, 0, 127, 127]),
            ("two devices' pedal-ups", &[127, 127, 0, 127]),
        ] {
            let (mut engine, mut handle, route, x, y) = rig2();
            handle.send(EngineCommand::SetRecording(true)).unwrap();
            handle.send(EngineCommand::Play).unwrap();
            render(&mut engine, 1);
            let c = EventSource::MidiDevice(2);
            let (mut tap_a, mut tap_b, mut tap_c) = (route.tap("A"), route.tap("B"), route.tap("C"));
            let (mut ui_a, mut ui_b, mut ui_c) = (SourceTiming::default(), SourceTiming::default(), SourceTiming::default());
            let (up, t) = (control(a, 64, 0.0), now());
            route.set_destination(Some(x), &none);
            let first = if case.contains("not down here") { &mut tap_c } else { &mut tap_a };
            let pedal = if case.contains("another pedal") { 66 } else { 64 };
            assert!(first(&control(if case.contains("not down here") { c } else { a }, pedal, 1.0), now(), true));
            let press = control(b, 64, 1.0);
            let mut pressed = false;
            route.set_destination(Some(x), &learning);
            match case {
                _ if case.starts_with("a mapping's") => {
                    route.set_destination(Some(x), &mapped);
                    assert!(!tap_a(&up, t, true));
                }
                "a pedal-up on another MIDI channel" => {
                    assert!(!tap_a(&TimedEvent { channel: 3, ..up }, t, true));
                }
                "another controller" => {
                    assert!(!tap_a(&control(a, 66, 0.0), t, true) && !tap_a(&control(a, 1, 0.0), t, true));
                }
                "a pedal-down" => {
                    assert!(!tap_a(&control(a, 64, 0.5), t, true));
                }
                "a pedal-up played after the press" => {
                    assert!(!tap_b(&press, t, true) && !tap_a(&up, t, true));
                    route.set_destination(Some(x), &none);
                    route.deliver_kept(&mut ui_b, &press, t);
                    pressed = true;
                }
                "a pedal-up that another replaced" => {
                    assert!(!tap_a(&up, t, true));
                    route.set_destination(Some(x), &none);
                    assert!(tap_b(&control(b, 64, 0.0), now(), true));
                }
                "two devices' pedal-ups" => {
                    route.set_destination(Some(x), &none);
                    assert!(tap_c(&control(c, 64, 1.0), now(), true));
                    route.set_destination(Some(x), &learning);
                    assert!(!tap_a(&up, t, true) && !tap_c(&control(c, 64, 0.0), t, true));
                }
                _ if case.contains("elsewhere") => {
                    route.set_destination(Some(y), &learning);
                    assert!(!tap_a(&up, t, true));
                    route.set_destination(Some(x), &none);
                    if case.contains("A pressed") {
                        assert!(tap_a(&control(a, 64, 1.0), now(), false));
                    }
                    if case.contains("B lifted") {
                        assert!(tap_b(&control(b, 64, 0.0), now(), true));
                    }
                }
                _ => assert!(!tap_a(&up, t, true)),
            }
            if !case.starts_with("a mapping's") {
                route.set_destination(Some(x), &none);
            }
            if !pressed {
                assert!(tap_b(&press, now(), true));
            }
            if case.starts_with("two presses") {
                assert!(tap_b(&press, now(), true));
            }
            // (what comes back is not looked at here, but for the one that is newer)
            if pressed {
                route.deliver_kept(&mut ui_a, &up, t);
            }
            if case.starts_with("two devices") {
                route.deliver_kept(&mut ui_c, &control(c, 64, 0.0), t);
                route.deliver_kept(&mut ui_a, &up, t);
            }
            render(&mut engine, 200);
            let controls: Vec<u8> = played_controls(&mut handle).into_iter().map(|(cc, value)| if cc == 64 { value } else { 1 }).collect();
            assert_eq!(controls, played, "{case}");
        }
    }

    #[test]
    fn a_pedal_comes_up_when_it_is_let_go_whatever_becomes_of_the_mapping_that_has_the_message() {
        use rawdawg_audio_engine::EngineCommand;
        // review of 2026-12-31 (6577347832): A's pedal-up was a mapping's when it was played, so B's press
        // did not look at it. The mapping was gone when the UI came to it, but B's press had taken its
        // place by then: the note A's pedal had held sounded on under B's
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let control = |source, cc, value| TimedEvent::new(0, source, 0, EventKind::Control { cc, value });
        let none = UiControls::default();
        let sounding = |engine: &mut Engine, handle: &rawdawg_audio_engine::EngineHandle| {
            render(engine, 4000);
            handle.status.active_voices.load(std::sync::atomic::Ordering::Relaxed)
        };
        // the mapping goes before B's press, after it (the route hears of it with the next frame), or not at
        // all; or the message has no way to the UI; or another rack channel is selected by then
        for cc in [64, 66, 69] {
            for way in ["gone before the press", "gone after the press", "stays", "no room", "another channel selected"] {
                let case = format!("CC {cc}, {way}");
                let mapped = UiControls { learn: false, mapped: vec![UiControl { device: Some("A".into()), channel: None, cc }] };
                let (mut engine, mut handle, route, x, y) = rig2();
                handle.send(EngineCommand::SetRecording(true)).unwrap();
                handle.send(EngineCommand::Play).unwrap();
                render(&mut engine, 1);
                let (mut tap_a, mut tap_b, mut ui_a) = (route.tap("A"), route.tap("B"), SourceTiming::default());
                // (our own instruments have the sustain pedal only; the others are for hosted ones)
                let holds = u64::from(cc == 64);
                route.set_destination(Some(x), &none);
                assert!(tap_a(&TimedEvent::note_on(0, a, 0, 1, 60, 0.9), now(), true));
                assert!(tap_a(&control(a, cc, 1.0), now(), true));
                assert!(tap_a(&TimedEvent::note_off(0, a, 0, 1, 60), now(), true));
                assert_eq!(sounding(&mut engine, &handle), holds, "{case}: A's pedal holds it");
                let elsewhere = way == "another channel selected";
                route.set_destination(Some(if elsewhere { y } else { x }), &mapped);
                let (up, lifted) = (control(a, cc, 0.0), now());
                let room = way != "no room";
                assert!(!tap_a(&up, lifted, room), "{case}: the mapping's");
                route.set_destination(Some(x), if way == "gone before the press" { &none } else { &mapped });
                assert!(tap_b(&control(b, cc, 1.0), now(), true));
                assert!(tap_b(&TimedEvent::note_on(0, b, 0, 1, 72, 0.9), now(), true));
                assert_eq!(sounding(&mut engine, &handle), 1, "{case}: the new one only");
                assert_eq!(played_controls(&mut handle), [(cc, 127), (cc, 0), (cc, 127)], "{case}");
                assert!(tap_b(&TimedEvent::note_off(0, b, 0, 1, 72), now(), true));
                if way == "stays" {
                    route.used_by_ui(&up, lifted);
                } else if room {
                    route.set_destination(Some(x), &none);
                    route.deliver_kept(&mut ui_a, &up, lifted);
                }
                assert_eq!(sounding(&mut engine, &handle), holds, "{case}: held by the new pedal");
                // (where it was played, on another channel, it plays now that no mapping has it)
                assert_eq!(played_controls(&mut handle), if elsewhere { vec![(cc, 0)] } else { vec![] }, "{case}");
                assert!(route.lock().with_ui.is_empty(), "{case}");
                assert!(tap_b(&control(b, cc, 0.0), now(), true));
                assert_eq!(sounding(&mut engine, &handle), 0, "{case}");
                assert!(route.lock().pedals.is_empty(), "{case}");
            }
        }
        // a reset that a mapping uses lets go of no pedal, nor does a pedal-down of one
        for (cc, value) in [(RESET_ALL_CONTROLLERS, 0.0), (64, 0.8)] {
            let (mut engine, mut handle, route, x) = rig();
            handle.send(EngineCommand::SetRecording(true)).unwrap();
            handle.send(EngineCommand::Play).unwrap();
            render(&mut engine, 1);
            let mut tap = route.tap("A");
            route.set_destination(Some(x), &none);
            assert!(tap(&control(a, 64, 1.0), now(), true));
            route.set_destination(Some(x), &UiControls { learn: false, mapped: vec![UiControl { device: None, channel: None, cc }] });
            assert!(!tap(&control(a, cc, value), now(), true));
            render(&mut engine, 200);
            assert_eq!(played_controls(&mut handle), [(64, 127)], "CC {cc}");
        }
    }

    #[test]
    fn a_pedal_up_that_a_mapping_had_lifts_the_pedal_once() {
        use rawdawg_audio_engine::EngineCommand;
        use rawdawg_project::{ControllerEvent, ControllerKind, Note};
        use rawdawg_types::units::Tick;
        // review of 2026-12-31 (6578706743): A's mapped pedal-up lifted the pedal when it was played, and
        // again when the UI came to it with the mapping gone. The song had put the pedal down in between,
        // and its note ended
        let a = EventSource::MidiDevice(0);
        let control = |value| TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value });
        let none = UiControls::default();
        let learning = UiControls { learn: true, mapped: Vec::new() };
        let mapped = UiControls { learn: false, mapped: vec![UiControl { device: Some("A".into()), channel: None, cc: 64 }] };
        // what plays when the UI comes to the pedal-up, and whether the song's note sounds on after it
        for (way, comes_back, song_holds) in [
            ("lifted when it was played", vec![], 1),
            // (nothing of it has gone out: it plays now, as the last one)
            ("nothing held", vec![(64, 0)], 0),
            ("no room in the queue", vec![(64, 0)], 0),
            // (an older press that the UI had goes down after the lift, and comes up)
            ("an older press comes back", vec![(64, 127), (64, 0)], 0),
        ] {
            // the song presses the pedal after 8 s, for a short note
            let (mut engine, mut handle, route, x) = rig_with(&|p| {
                let pattern = &mut p.patterns[0];
                pattern.length_ticks = Tick(960 * 128);
                let lane = &mut pattern.lanes[0];
                lane.controllers =
                    vec![ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(15_360), channel: 0, kind: ControllerKind::Cc { cc: 64, value: 1.0 } }];
                lane.notes = vec![Note {
                    id: rawdawg_types::NoteId::new(),
                    tick: Tick(15_400),
                    duration_ticks: Tick(200),
                    pitch: 72,
                    velocity: 0.9,
                    channel: 0,
                    choke: None,
                    order: None,
                    unlatch: None,
                    unlatch_keeps: false,
                    unlatch_spares_steps: false,
                }];
            });
            let sounding = |engine: &mut Engine, handle: &rawdawg_audio_engine::EngineHandle| {
                render(engine, 4000);
                handle.status.active_voices.load(std::sync::atomic::Ordering::Relaxed)
            };
            handle.send(EngineCommand::SetRecording(true)).unwrap();
            handle.send(EngineCommand::Play).unwrap();
            render(&mut engine, 1);
            let (mut tap, mut ui) = (route.tap("A"), SourceTiming::default());
            route.set_destination(Some(x), &none);
            let held = way != "nothing held";
            if held {
                assert!(tap(&TimedEvent::note_on(0, a, 0, 1, 60, 0.9), now(), true));
                assert!(tap(&control(1.0), now(), true));
                assert!(tap(&TimedEvent::note_off(0, a, 0, 1, 60), now(), true));
                render(&mut engine, 40);
            }
            let pressed = now();
            let older = way == "an older press comes back";
            if older {
                route.set_destination(Some(x), &learning);
                assert!(!tap(&control(1.0), pressed, true));
            }
            route.set_destination(Some(x), &mapped);
            if way == "no room in the queue" {
                stall(&route);
            }
            let lifted = now();
            assert!(!tap(&control(0.0), lifted, true), "{way}: the mapping's");
            assert_eq!(sounding(&mut engine, &handle), 0, "{way}: the note A's pedal held is over");
            // (without room its device was cancelled)
            let lift_went = held && way != "no room in the queue";
            assert_eq!(played_controls(&mut handle), [(64, 127), (64, 0)][..usize::from(held) + usize::from(lift_went)], "{way}");
            assert_eq!(sounding(&mut engine, &handle), 1, "{way}: the song's pedal holds its note");
            route.set_destination(Some(x), &none);
            if older {
                route.deliver_kept(&mut ui, &control(1.0), pressed);
            }
            route.deliver_kept(&mut ui, &control(0.0), lifted);
            assert_eq!(sounding(&mut engine, &handle), song_holds, "{way}");
            assert_eq!(played_controls(&mut handle), comes_back, "{way}");
            assert!(route.lock().with_ui.is_empty() && route.lock().pedals.is_empty(), "{way}");
        }
    }

    #[test]
    fn a_pedal_up_the_ui_has_is_over_once_a_press_lifted_the_pedal_for_it() {
        use rawdawg_audio_engine::EngineCommand;
        // B's press lifts the pedal for A's pedal-up, which the UI has, and finds no room itself: A's is not
        // played a second time
        let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let control = |source, value| TimedEvent::new(0, source, 0, EventKind::Control { cc: 64, value });
        let (mut engine, mut handle, route, x) = rig();
        handle.send(EngineCommand::SetRecording(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render(&mut engine, 1);
        let (mut tap_a, mut tap_b) = (route.tap("A"), route.tap("B"));
        route.set_destination(Some(x), &UiControls::default());
        assert!(tap_a(&control(a, 1.0), now(), true));
        route.set_destination(Some(x), &UiControls { learn: true, mapped: Vec::new() });
        let lifted = now();
        assert!(!tap_a(&control(a, 0.0), lifted, true));
        route.set_destination(Some(x), &UiControls::default());
        stall_but(&route, 1);
        let lost = handle.status.live_input_overflows.get();
        assert!(tap_b(&control(b, 1.0), now(), true));
        assert_eq!(handle.status.live_input_overflows.get(), lost + 1, "the press found no room");
        render(&mut engine, 200);
        assert_eq!(played_controls(&mut handle), [(64, 127), (64, 0)]);
        route.deliver_kept(&mut SourceTiming::default(), &control(a, 0.0), lifted);
        render(&mut engine, 200);
        assert_eq!(played_controls(&mut handle), []);
        assert!(route.lock().with_ui.is_empty() && route.lock().pedals.iter().all(|p| p.source != b));
    }

    #[test]
    fn a_pedal_up_comes_back_for_the_rack_channels_it_did_not_reach() {
        use rawdawg_audio_engine::EngineCommand;
        // review of 2027-01-01 (6580571299): a mapped pedal-up lifted the pedal on its own rack channel, and
        // the next one found no room. That lift was forgotten, and went out again with the mapping gone
        let a = EventSource::MidiDevice(0);
        let control = |value| TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value });
        let none = UiControls::default();
        let mapped = UiControls { learn: false, mapped: vec![UiControl { device: Some("A".into()), channel: None, cc: 64 }] };
        for x_first in [true, false] {
            for spare in 0..3 {
                let case = format!("X pressed first: {x_first}, room for {spare}");
                let (mut engine, mut handle, route, x, y) = rig2();
                handle.send(EngineCommand::SetRecording(true)).unwrap();
                handle.send(EngineCommand::Play).unwrap();
                render(&mut engine, 1);
                let mut tap = route.tap("A");
                let pressed = if x_first { [x, y] } else { [y, x] };
                for rack in pressed {
                    route.set_destination(Some(rack), &none);
                    assert!(tap(&control(1.0), now(), true));
                }
                render(&mut engine, 200);
                assert_eq!(played_controls(&mut handle), [(64, 127); 2], "{case}");
                route.set_destination(Some(x), &mapped);
                stall_but(&route, spare);
                let (lost, lifted) = (handle.status.live_input_overflows.get(), now());
                assert!(!tap(&control(0.0), lifted, true), "{case}: the mapping's");
                assert_eq!(handle.status.live_input_overflows.get() - lost, u64::from(spare < 2), "{case}");
                render(&mut engine, 200);
                assert_eq!(played_controls(&mut handle), [(64, 0); 2][..spare], "{case}");
                let missed: Vec<ChannelId> = route.lock().pedals.iter().map(|p| p.rack).collect();
                assert!(missed.len() == 2 - spare && missed.iter().all(|rack| pressed[spare..].contains(rack)), "{case}: where it is still down");
                route.set_destination(Some(x), &none);
                route.deliver_kept(&mut SourceTiming::default(), &control(0.0), lifted);
                render(&mut engine, 200);
                assert_eq!(played_controls(&mut handle), [(64, 0); 2][spare..], "{case}: once on each");
                assert!(route.lock().with_ui.is_empty() && route.lock().pedals.is_empty(), "{case}");
            }
        }
        // the same straight from the device: what did not reach its rack channel goes with the next one
        let (mut engine, mut handle, route, x, y) = rig2();
        handle.send(EngineCommand::SetRecording(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render(&mut engine, 1);
        let mut tap = route.tap("A");
        route.set_destination(Some(x), &none);
        assert!(tap(&control(1.0), now(), true));
        stall(&route);
        assert!(tap(&control(0.0), now(), true));
        render(&mut engine, 200);
        assert_eq!(played_controls(&mut handle), [(64, 127)]);
        route.set_destination(Some(y), &none);
        assert!(tap(&control(0.0), now(), true));
        render(&mut engine, 200);
        assert_eq!(played_controls(&mut handle), [(64, 0), (64, 0)], "on X and on Y");
        assert!(route.lock().pedals.is_empty());
    }

    #[test]
    fn a_press_that_finds_no_room_replaces_nothing() {
        use rawdawg_audio_engine::EngineCommand;
        // review of 2027-01-01 (6580571299): the UI has A's pedal-up and then C's press. B's newer press
        // lifts the pedal for A's and finds no room itself, and C's press was dropped as older than B's
        let [a, b, c] = [0, 1, 2].map(EventSource::MidiDevice);
        let control = |source, value| TimedEvent::new(0, source, 0, EventKind::Control { cc: 64, value });
        let (none, learning) = (UiControls::default(), UiControls { learn: true, mapped: Vec::new() });
        for (spare, a_elsewhere) in [(0, false), (1, false), (2, false), (0, true), (1, true), (2, true)] {
            let case = format!("room for {spare}, A's pedal-up played on Y: {a_elsewhere}");
            let (mut engine, mut handle, route, x, y) = rig2();
            handle.send(EngineCommand::SetRecording(true)).unwrap();
            handle.send(EngineCommand::Play).unwrap();
            render(&mut engine, 1);
            let (mut tap_a, mut tap_b, mut tap_c) = (route.tap("A"), route.tap("B"), route.tap("C"));
            route.set_destination(Some(x), &none);
            assert!(tap_a(&control(a, 1.0), now(), true));
            render(&mut engine, 200);
            let (lifted, pressed) = (now(), now());
            route.set_destination(Some(if a_elsewhere { y } else { x }), &learning);
            assert!(!tap_a(&control(a, 0.0), lifted, true));
            route.set_destination(Some(x), &learning);
            assert!(!tap_c(&control(c, 1.0), pressed, true));
            route.set_destination(Some(x), &none);
            stall_but(&route, spare);
            assert!(tap_b(&control(b, 1.0), now(), true));
            render(&mut engine, 200);
            assert_eq!(played_controls(&mut handle), [(64, 127), (64, 0), (64, 127)][..1 + spare], "{case}");
            // the UI's come back, in the order they were played
            route.deliver_kept(&mut SourceTiming::default(), &control(a, 0.0), lifted);
            route.deliver_kept(&mut SourceTiming::default(), &control(c, 1.0), pressed);
            render(&mut engine, 200);
            // (A's goes to X when nothing lifted the pedal there, and where it was played; C's if B's did not go)
            let mut back = vec![(64, 0); usize::from(spare == 0) + usize::from(a_elsewhere)];
            if spare < 2 {
                back.push((64, 127));
            }
            assert_eq!(played_controls(&mut handle), back, "{case}");
            assert!(pedal_is_down(&mut engine, &route, x, 0), "{case}: C's, or B's");
            assert!(route.lock().with_ui.is_empty(), "{case}");
            played_controls(&mut handle);
            // B lets go with another rack channel selected: on X only if its press went down there
            route.set_destination(Some(y), &none);
            assert!(tap_b(&control(b, 0.0), now(), true));
            render(&mut engine, 200);
            assert_eq!(played_controls(&mut handle), [(64, 0), (64, 0)][usize::from(spare < 2)..], "{case}");
            assert_eq!(pedal_is_down(&mut engine, &route, x, 0), spare < 2, "{case}: C still holds it");
        }
    }

    #[test]
    fn every_hold_pedal_comes_up_where_it_went_down() {
        use rawdawg_audio_engine::EngineCommand;
        // held on X, Y selected: the pedal-up goes to both, and so does a reset for those it resets (CC 69
        // is none of them), whether or not the UI has the pedal-up at first
        let src = EventSource::MidiDevice(0);
        let control = |cc, value| TimedEvent::new(0, src, 0, EventKind::Control { cc, value });
        let (none, learning) = (UiControls::default(), UiControls { learn: true, mapped: Vec::new() });
        for cc in [64, 66, 69] {
            for (lift, by_ui) in [(cc, false), (cc, true), (RESET_ALL_CONTROLLERS, false)] {
                let (mut engine, mut handle, route, x, y) = rig2();
                handle.send(EngineCommand::SetRecording(true)).unwrap();
                handle.send(EngineCommand::Play).unwrap();
                render(&mut engine, 1);
                let mut tap = route.tap("A");
                route.set_destination(Some(x), &none);
                assert!(tap(&control(cc, 1.0), now(), true));
                // (each pedal on its own)
                let other = if cc == 64 { 66 } else { 64 };
                assert!(tap(&control(other, 1.0), now(), true));
                route.set_destination(Some(y), if by_ui { &learning } else { &none });
                let (up, lifted) = (control(lift, 0.0), now());
                assert_eq!(tap(&up, lifted, true), !by_ui);
                if by_ui {
                    // the pedal goes down on Y, without room on its way to the UI: that one is up on X only
                    route.set_destination(Some(y), &none);
                    assert!(tap(&control(cc, 1.0), now(), false));
                    route.deliver_kept(&mut SourceTiming::default(), &up, lifted);
                }
                render(&mut engine, 200);
                let mut played = played_controls(&mut handle);
                played.sort_unstable();
                let mut expected = vec![(cc, 127), (other, 127)];
                match lift {
                    RESET_ALL_CONTROLLERS => expected.extend([(RESET_ALL_CONTROLLERS, 0), (other, 0)].into_iter().chain((cc != 69).then_some((cc, 0)))),
                    _ if by_ui => expected.extend([(cc, 0), (cc, 0), (cc, 127)]),
                    _ => expected.extend([(cc, 0), (cc, 0)]),
                }
                expected.sort_unstable();
                assert_eq!(played, expected, "CC {cc}, lifted by CC {lift}, through the UI: {by_ui}");
                let down: Vec<u8> = route.lock().pedals.iter().map(|p| p.cc).collect();
                assert_eq!(down.contains(&cc), by_ui || (cc == 69 && lift != cc), "CC {cc}, {lift}");
                assert_eq!(down.contains(&other), lift == cc);
            }
            // its pedal-up has no room on the way to the UI, which still has the press: that one comes back
            // for the channel it was played on, and does not go down there any more
            let (mut engine, mut handle, route, x, y) = rig2();
            handle.send(EngineCommand::SetRecording(true)).unwrap();
            handle.send(EngineCommand::Play).unwrap();
            render(&mut engine, 1);
            let mut tap = route.tap("A");
            route.set_destination(Some(x), &learning);
            let (down, pressed) = (control(cc, 1.0), now());
            assert!(!tap(&down, pressed, true));
            route.set_destination(Some(y), &none);
            assert!(tap(&control(cc, 0.0), now(), false));
            route.deliver_kept(&mut SourceTiming::default(), &down, pressed);
            render(&mut engine, 200);
            assert_eq!(played_controls(&mut handle), [(cc, 0)], "CC {cc}");
            assert!(route.lock().pedals.is_empty());
        }
    }

    #[test]
    fn a_controller_the_ui_has_no_room_for_is_sent_at_once_and_outdates_what_the_ui_has() {
        use rawdawg_audio_engine::EngineCommand;
        // review of 2026-12-27: the pedal-down took the last place on its way to the UI, and the
        // pedal-up behind it was lost: the down came back and held the notes for good
        let src = EventSource::MidiDevice(0);
        let control = |cc, value| TimedEvent::new(0, src, 0, EventKind::Control { cc, value });
        let learning = UiControls { learn: true, mapped: Vec::new() };
        let mapped = UiControls { learn: false, mapped: vec![UiControl { device: None, channel: None, cc: 64 }] };
        // MIDI learn still waits, or not any more
        for controls in [&learning, &UiControls::default()] {
            let (mut engine, mut handle, route, channel) = rig();
            handle.send(EngineCommand::SetRecording(true)).unwrap();
            handle.send(EngineCommand::Play).unwrap();
            render(&mut engine, 1);
            let mut tap = route.tap("microKEY2");
            let mut ui = SourceTiming::default();
            route.set_destination(Some(channel), &learning);
            let (down, up) = (control(64, 1.0), control(64, 0.0));
            let pressed = now();
            assert!(!tap(&down, pressed, true));
            assert!(!tap(&down, pressed, true), "sent twice by the keyboard");
            assert!(!tap(&control(1, 0.5), pressed, true));
            route.set_destination(Some(channel), controls);
            assert!(tap(&up, now(), false), "no room: the route's own");
            // there is room again: behind what the UI still has, and played
            let again = now();
            assert!(!tap(&down, again, true) && !tap(&up, again, true));
            route.deliver_kept(&mut ui, &down, pressed);
            route.deliver_kept(&mut ui, &down, pressed);
            assert!(route.lock().pedals.is_empty(), "both older than the pedal-up");
            route.deliver_kept(&mut ui, &control(1, 0.5), pressed);
            route.deliver_kept(&mut ui, &down, again);
            assert!(!route.lock().pedals.is_empty(), "newer");
            route.deliver_kept(&mut ui, &up, again);
            assert!(route.lock().with_ui.is_empty());
            render(&mut engine, 40);
            assert_eq!(played_controls(&mut handle), [(64, 0), (1, 64), (64, 127), (64, 0)]);
        }
        // a mapping's own message is a knob's: lost, and never played; what comes back of it when
        // the mapping is removed meanwhile is older still
        let (mut engine, _handle, route, channel) = rig();
        render(&mut engine, 1);
        let mut tap = route.tap("microKEY2");
        route.set_destination(Some(channel), &mapped);
        let pressed = now();
        assert!(!tap(&control(64, 1.0), pressed, true));
        let queued = route.queued();
        assert!(!tap(&control(64, 0.0), now(), false));
        route.deliver_kept(&mut SourceTiming::default(), &control(64, 1.0), pressed);
        assert_eq!(route.queued(), queued);
        assert!(route.lock().pedals.is_empty() && route.lock().with_ui.is_empty());
    }

    #[test]
    fn what_the_ui_placed_late_is_not_overtaken_by_the_devices_next_event() {
        use rawdawg_audio_engine::EngineCommand;
        // each thread has its own idea of how late the device's events are: the UI's, which gets
        // them a frame later, is larger, and put the pedal-down behind the pedal-up sent after it
        let (mut engine, mut handle, route, channel) = rig();
        handle.send(EngineCommand::SetRecording(true)).unwrap();
        handle.send(EngineCommand::Play).unwrap();
        render(&mut engine, 1);
        route.set_destination(Some(channel), &UiControls::default());
        let src = EventSource::MidiDevice(0);
        let control = |cc, value| TimedEvent::new(0, src, 0, EventKind::Control { cc, value });
        let mut tap = route.tap("microKEY2");
        let mut ui = SourceTiming::default();
        let ago = |ms: u64| {
            let t = now().arrival_us - ms * 1000;
            MidiTime { device_us: t, arrival_us: t }
        };
        route.deliver_kept(&mut ui, &control(1, 0.5), ago(60));
        route.deliver_kept(&mut ui, &control(64, 1.0), ago(0));
        assert!(tap(&control(64, 0.0), ago(0), true));
        render(&mut engine, 40);
        assert_eq!(played_controls(&mut handle), [(1, 64), (64, 127), (64, 0)]);
    }

    #[test]
    fn a_controller_message_lost_on_its_way_to_the_ui_is_not_waited_for() {
        let (mut engine, _handle, route, channel) = rig();
        render(&mut engine, 1);
        let mut tap = route.tap("microKEY2");
        let (src, other) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
        let at = |us| MidiTime { device_us: us, arrival_us: us };
        let pedal = |source, value| TimedEvent::new(0, source, 0, EventKind::Control { cc: 64, value });
        let note = TimedEvent::note_on(0, src, 0, 1, 60, 0.9);
        let now = now().arrival_us;
        let lose = |route: &LiveRoute, tap: &mut LiveTap| {
            route.set_destination(Some(channel), &UiControls { learn: true, mapped: Vec::new() });
            assert!(!tap(&pedal(src, 1.0), at(now), true));
            assert!(!tap(&pedal(other, 1.0), at(now), true));
            route.set_destination(Some(channel), &UiControls::default());
        };
        // an event of the same moment may be the one before it; a later one is not
        lose(&route, &mut tap);
        route.seen_by_ui(&note, at(now));
        assert_eq!(route.lock().with_ui.len(), 2);
        route.seen_by_ui(&note, at(now + 1));
        assert_eq!(route.lock().with_ui.iter().map(|w| w.source).collect::<Vec<_>>(), [other], "only that device's");
        assert!(tap(&pedal(src, 0.0), at(now + 2), true));
        // the same when the next thing the UI gets is a controller it was left, or used
        lose(&route, &mut tap);
        route.used_by_ui(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 7, value: 0.0 }), at(now + 1));
        assert_eq!(route.lock().with_ui.iter().map(|w| w.source).collect::<Vec<_>>(), [other]);
        // and when the device ended
        lose(&route, &mut tap);
        assert!(route.end_source(src, &[]));
        assert_eq!(route.lock().with_ui.iter().map(|w| w.source).collect::<Vec<_>>(), [other]);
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
        assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 }), now(), true));
        route.set_destination(Some(b), &none);
        assert!(tap(&TimedEvent::new(0, src, 0, EventKind::Control { cc: 121, value: 0.0 }), now(), true));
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
        assert!(tap(&TimedEvent::note_on(0, src, 1, 1, 60, 0.9), now(), true));
        assert!(tap(&TimedEvent::new(0, src, 1, Control { cc: 64, value: 1.0 }), now(), true), "the channel-1 pedal travels with the notes");
        assert!(tap(&TimedEvent::note_off(0, src, 1, 1, 60), now(), true));
        render(&mut engine, 4000);
        assert!(render(&mut engine, 20) > 1e-3, "sustained: the pedal came before the note-off");
        assert!(!tap(&TimedEvent::new(0, src, 2, Control { cc: 64, value: 1.0 }), now(), true), "the mapped channel-2 pedal stays with the UI");
        // the device a mapping names is told by the name its tap was made with
        let mut other = route.tap_factory()(1, "Other keyboard");
        assert!(!other(&TimedEvent::new(0, EventSource::MidiDevice(1), 1, Control { cc: 64, value: 1.0 }), now(), true), "the other keyboard's pedal is mapped");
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
        assert!(tap(&TimedEvent::note_on(0, src, 0, 1, 60, 0.9), now(), true));
        drop(tap);
        assert!(route.end_source(src, &[]));
        assert_eq!(render(&mut engine, 40), 0.0, "the note must not start after its device was ended");
        // without an engine the caller is told to cancel another way
        route.disconnect();
        assert!(!route.end_source(src, &[]));
    }
}
