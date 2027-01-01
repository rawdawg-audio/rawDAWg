//! midir-backed input manager. Each device's callback thread parses its messages and offers
//! every event to a [`LiveTap`] (the direct route to the audio engine), then queues it for the
//! coordinator thread, which shows it, maps controllers and plays whatever the tap did not.
//!
//! Notes therefore do not wait for the coordinator (the UI frame) to reach the engine.

use crate::parser::MidiParser;
use crate::velocity::{VelocityAdjust, VelocityCell};
use crate::velocity_book::{KeptId, SavedVelocity, VelocityBook};
use midir::{Ignore, MidiInput as MidirInput, MidiInputConnection, MidiInputPort};
use rawdawg_rt::queue::{ControlQueue, QueueConsumer, QueueProducer};
use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// One parsed MIDI event as queued by a device thread for the coordinator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MidiEvent {
    pub event: TimedEvent,
    pub time: MidiTime,
    /// The device thread's [`LiveTap`] dealt with this event (delivered it, or found nothing
    /// that could play it): show it, do not play it.
    pub routed: bool,
}

/// Called on a device's thread for every event it receives, before the coordinator sees it.
/// Returns whether it delivered the event (the coordinator then only displays it). It may
/// lock and allocate (a device thread is not the audio thread) but should be quick.
/// The last argument says whether the coordinator can get the event at all: `false` when its queue
/// is full, and an event left to it is lost.
pub type LiveTap = Box<dyn FnMut(&TimedEvent, MidiTime, bool) -> bool + Send>;

/// Makes the tap of a device from its source index (`EventSource::MidiDevice(index)`) and its
/// name (the port name, as in [`MidiDeviceInfo::name`]).
pub type TapFactory = std::sync::Arc<dyn Fn(u16, &str) -> LiveTap + Send + Sync>;

/// What a device's callback thread owns.
struct DeviceThread {
    producer: QueueProducer<MidiEvent>,
    parser: MidiParser,
    source: EventSource,
    /// The device's velocity setting, shared with the manager.
    velocity: Arc<VelocityCell>,
    tap: Option<LiveTap>,
    /// Set by the manager once it knows which device it has subscribed to
    /// ([`MidiInputManager::open_port`]). What comes before is dropped, as if the port had been
    /// opened a moment later.
    let_in: Arc<AtomicBool>,
}

impl DeviceThread {
    /// One message from the device: parse, adjust a note-on's velocity (here and nowhere else,
    /// so the engine, a take and the display all get the same note, adjusted once), offer each
    /// event to the tap, queue it.
    fn receive(&mut self, timestamp_us: u64, bytes: &[u8]) {
        if !self.let_in.load(Ordering::Acquire) {
            return;
        }
        let time = MidiTime { device_us: timestamp_us, arrival_us: rawdawg_rt::clock::now_us() };
        for (channel, mut kind) in self.parser.feed(bytes) {
            if let EventKind::NoteOn { velocity, .. } = &mut kind {
                *velocity = self.velocity.adjust(*velocity);
            }
            let event = TimedEvent::new(0, self.source, channel, kind);
            // (only this thread fills the queue: room there is now is there for the push)
            let room = self.producer.free_slots() > 0;
            let routed = self.tap.as_mut().is_some_and(|tap| tap(&event, time, room));
            let _ = self.producer.push(MidiEvent { event, time, routed });
        }
    }
}

/// When a MIDI message happened: the device's timestamp and its arrival on the process clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct MidiTime {
    pub device_us: u64,
    pub arrival_us: u64,
}

impl MidiTime {
    /// Events rawDAWg makes itself (the releases after a disconnect): play them at once.
    pub const UNTIMED: MidiTime = MidiTime { device_us: 0, arrival_us: 0 };

    pub fn is_untimed(&self) -> bool {
        *self == Self::UNTIMED
    }
}

/// Maps one device's timestamps onto the process clock. Delivery only ever delays a message,
/// so the smallest `arrival − stamp` seen is the clocks' offset (plus the fastest delivery);
/// it may relax by 100 µs per second to follow drift, and a jump of more than a second (the
/// device clock restarted) starts the estimate again.
#[derive(Clone, Copy, Debug, Default)]
pub struct MidiClock {
    offset: Option<i64>,
    last_arrival_us: u64,
}

impl MidiClock {
    /// Process-clock time at which the message stamped `t.device_us` was sent (never later
    /// than its arrival).
    pub fn wall_time(&mut self, t: MidiTime) -> u64 {
        let observed = t.arrival_us as i64 - t.device_us as i64;
        let offset = match self.offset {
            Some(o) if (observed - o).abs() <= 1_000_000 => {
                let relaxed = o + (t.arrival_us.saturating_sub(self.last_arrival_us) / 10_000) as i64;
                relaxed.min(observed)
            }
            _ => observed,
        };
        self.offset = Some(offset);
        self.last_arrival_us = t.arrival_us;
        ((t.device_us as i64 + offset).max(0) as u64).min(t.arrival_us)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MidiDeviceInfo {
    /// Opaque stable id from midir.
    pub id: String,
    pub name: String,
    pub connected: bool,
    pub enabled: bool,
    /// Small index used as `EventSource::MidiDevice(index)`.
    pub source_index: u16,
    pub messages: u64,
    pub dropped: u64,
}

/// Notes a device holds, as the coordinator has seen them: (channel, pitch, note id).
#[derive(Default)]
struct HeldNotes(Vec<(u8, u8, u32)>);

impl HeldNotes {
    fn track(&mut self, event: &TimedEvent) {
        match event.kind {
            EventKind::NoteOn { note_id, pitch, .. } if self.0.len() < 1024 => self.0.push((event.channel, pitch, note_id)),
            EventKind::NoteOff { note_id, .. } => self.0.retain(|h| h.2 != note_id),
            _ => {}
        }
    }

    /// Note-offs for everything still held (which is then held no more).
    fn release_all(&mut self, source: EventSource) -> Vec<TimedEvent> {
        std::mem::take(&mut self.0).into_iter().map(|(ch, pitch, note_id)| TimedEvent::new(0, source, ch, EventKind::NoteOff { note_id, pitch })).collect()
    }
}

struct Connection {
    /// The open port; `None` while the device is unplugged (its thread stopped).
    conn: Option<MidiInputConnection<DeviceThread>>,
    consumer: QueueConsumer<MidiEvent>,
    held: HeldNotes,
    info: MidiDeviceInfo,
    /// Unplugged and stopped, its end not reported yet (by the next `poll`).
    ended: bool,
}

/// A port just opened: its connection (none for a test device), its queue and its name.
type OpenPort = (Option<MidiInputConnection<DeviceThread>>, QueueConsumer<MidiEvent>, String);

/// A port found by its id, not opened: what can still tell the name of the device there.
enum FoundPort {
    /// The last is the name of the port of our own that is to be subscribed to it, which no
    /// other one has.
    Midir(MidirInput, MidiInputPort, String),
    #[cfg(any(test, feature = "test-util"))]
    Test(String),
}

/// Whether the device `name` is the one that is there `now` (`None`: nothing is).
fn same_device(name: &str, now: Option<&str>) -> Result<(), String> {
    match now {
        Some(now) if now == name => Ok(()),
        Some(now) => Err(format!("{name} is not connected any more; {now} is in its place")),
        None => Err(format!("{name} is not connected any more")),
    }
}

/// Owns midir connections. All methods run on the coordinator/UI thread.
pub struct MidiInputManager {
    connections: HashMap<String, Connection>,
    /// Devices present at the last scan.
    present: Vec<(String, String)>,
    next_source: u16,
    source_by_id: HashMap<String, u16>,
    available: bool,
    last_error: Option<String>,
    queue_capacity: usize,
    tap_factory: Option<TapFactory>,
    /// The velocity setting and monitor of each port, and the settings kept for devices that are
    /// disabled, unplugged or not seen yet.
    velocities: VelocityBook,
    /// Devices of the tests ([`Self::add_test_device`]), present at every scan.
    #[cfg(any(test, feature = "test-util"))]
    test_devices: Vec<(String, String)>,
    /// The device threads of the test devices opened since [`Self::opened_test_device`].
    #[cfg(any(test, feature = "test-util"))]
    opened_test_devices: HashMap<String, TestDevice>,
    /// Who takes a test device's address when it is subscribed to.
    #[cfg(any(test, feature = "test-util"))]
    newcomer: Option<Newcomer>,
    /// The device a [`Newcomer`] that does not stay put out, and the looks left until it is back.
    #[cfg(any(test, feature = "test-util"))]
    put_out: Option<(String, String, usize)>,
    /// Whether the last subscription to a test device still is one (it ends with its port).
    #[cfg(any(test, feature = "test-util"))]
    test_subscribed: bool,
}

/// Tests only: a device that takes the port `id` after it was looked up, just before it is
/// subscribed to.
#[cfg(any(test, feature = "test-util"))]
struct Newcomer {
    id: String,
    name: String,
    /// What it sends at once.
    bytes: Vec<u8>,
    /// It goes after so many further looks at the port, the one before it is back at the address,
    /// and what it sent is still to be read by the input thread. `None`: it stays, and what it
    /// sent is read at once.
    leaves_after: Option<usize>,
}

impl Default for MidiInputManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MidiInputManager {
    pub fn new() -> Self {
        // the clock the arrival stamps use, fixed before any device thread runs
        rawdawg_rt::clock::init();
        let mut m = Self {
            connections: HashMap::new(),
            present: Vec::new(),
            next_source: 0,
            source_by_id: HashMap::new(),
            available: false,
            last_error: None,
            queue_capacity: 1024,
            tap_factory: None,
            velocities: VelocityBook::default(),
            #[cfg(any(test, feature = "test-util"))]
            test_devices: Vec::new(),
            #[cfg(any(test, feature = "test-util"))]
            opened_test_devices: HashMap::new(),
            #[cfg(any(test, feature = "test-util"))]
            newcomer: None,
            #[cfg(any(test, feature = "test-util"))]
            put_out: None,
            #[cfg(any(test, feature = "test-util"))]
            test_subscribed: false,
        };
        m.rescan();
        m
    }

    /// A manager whose devices offer every event to a tap on their own thread (the direct
    /// route to the audio engine). Applies to devices enabled afterwards.
    pub fn with_tap(factory: TapFactory) -> Self {
        let mut m = Self::new();
        m.tap_factory = Some(factory);
        m
    }

    fn client() -> Result<MidirInput, String> {
        let mut input = MidirInput::new("rawDAWg").map_err(|e| e.to_string())?;
        input.ignore(Ignore::ActiveSense | Ignore::Time);
        Ok(input)
    }

    /// Whether a MIDI backend could be initialized at all (false on headless systems).
    pub fn is_available(&self) -> bool {
        self.available
    }
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Enumerate ports. An enabled device that is gone is stopped (its connection closed, so
    /// nothing of it can follow) and its end is reported by the next [`Self::poll`]; one that
    /// is back is connected again. Another device at the same port id is both: the one before
    /// ends now, and the new one is connected by the first scan after that end was reported, so
    /// the cancellation of the source they share comes before the new one's notes.
    pub fn rescan(&mut self) {
        match Self::client() {
            Ok(input) => {
                self.available = true;
                self.last_error = None;
                self.present = input.ports().iter().filter_map(|p| Some((p.id(), input.port_name(p).ok()?))).collect();
            }
            Err(e) => {
                self.available = false;
                self.last_error = Some(e);
                self.present.clear();
            }
        }
        #[cfg(any(test, feature = "test-util"))]
        self.present.extend(self.test_devices.iter().cloned());
        let present = self.present.clone();
        let back = self.apply_presence(&present);
        // what went is stopped and what is back not open yet: no note meets another's setting
        self.velocities.set_present(&self.present);
        for id in back {
            if let Ok((conn, consumer, name)) = self.open_port(&id, None)
                && let Some(c) = self.connections.get_mut(&id)
            {
                c.conn = conn;
                c.consumer = consumer;
                if c.info.name != name {
                    (c.info.messages, c.info.dropped) = (0, 0); // the counts of another device
                }
                c.info.name = name;
                c.info.connected = true;
            }
        }
    }

    /// The connection-lifetime transitions for the ports present now: an enabled device that
    /// went away is stopped and marked ended (the same end as disabling it, whether or not
    /// keys are down: a note held by the sustain pedal has no key down). One whose port id now
    /// has another name went away too: ALSA gives a freed address to the next device, and the
    /// connection to the old port is dead. Returns the ids of the enabled devices that are back
    /// (or another in their place) and can be connected again.
    fn apply_presence(&mut self, present: &[(String, String)]) -> Vec<String> {
        let mut back = Vec::new();
        for (id, c) in self.connections.iter_mut() {
            let now = present.iter().find(|(p, _)| p == id).map(|(_, name)| name);
            if c.info.connected && now != Some(&c.info.name) {
                if let Some(conn) = c.conn.take() {
                    let _ = conn.close();
                }
                c.info.connected = false;
                c.ended = true;
            } else if !c.info.connected && now.is_some() && !c.ended {
                back.push(id.clone());
            }
        }
        back
    }

    fn source_for(&mut self, id: &str) -> u16 {
        if let Some(s) = self.source_by_id.get(id) {
            return *s;
        }
        let s = self.next_source;
        self.next_source = self.next_source.wrapping_add(1);
        self.source_by_id.insert(id.to_owned(), s);
        s
    }

    /// Devices known (present now or previously connected).
    pub fn devices(&self) -> Vec<MidiDeviceInfo> {
        let mut out: Vec<MidiDeviceInfo> = Vec::new();
        for (id, name) in &self.present {
            if let Some(c) = self.connections.get(id) {
                out.push(c.info.clone());
            } else {
                out.push(MidiDeviceInfo {
                    id: id.clone(),
                    name: name.clone(),
                    connected: true,
                    enabled: false,
                    source_index: *self.source_by_id.get(id).unwrap_or(&u16::MAX),
                    messages: 0,
                    dropped: 0,
                });
            }
        }
        for (id, c) in &self.connections {
            if !self.present.iter().any(|(pid, _)| pid == id) {
                out.push(c.info.clone());
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// The velocity settings kept from the last session, before any device is enabled.
    pub fn load_velocities(&mut self, saved: Vec<SavedVelocity>) {
        self.velocities.load(saved);
    }

    /// The velocity settings to keep for the next session.
    pub fn saved_velocities(&self) -> Vec<SavedVelocity> {
        self.velocities.saved()
    }

    /// How the note-on velocities of the port `id` are adjusted, from its next note on. The
    /// device need not be enabled, but present.
    pub fn set_velocity(&mut self, id: &str, adjust: VelocityAdjust) {
        self.velocities.set(id, adjust);
    }

    pub fn velocity(&self, id: &str) -> VelocityAdjust {
        self.velocities.get(id)
    }

    /// The velocity of the port's last note-on, as received and as adjusted (1–127).
    pub fn last_velocity(&self, id: &str) -> Option<(u8, u8)> {
        self.velocities.last(id)
    }

    /// The kept settings that could be this port's when it cannot be told which is (several units
    /// of one name): it plays unadjusted until [`Self::choose_velocity`]. Empty otherwise.
    pub fn velocity_choices(&self, id: &str) -> Vec<VelocityAdjust> {
        self.velocities.choices(id)
    }

    /// The port `id` is the unit with this setting, one of [`Self::velocity_choices`].
    pub fn choose_velocity(&mut self, id: &str, adjust: VelocityAdjust) {
        self.velocities.choose(id, adjust);
    }

    /// The kept settings no present device has.
    pub fn unused_velocities(&self) -> Vec<(KeptId, SavedVelocity)> {
        self.velocities.unused()
    }

    /// Drop one of [`Self::unused_velocities`], if no device has come to use it since.
    pub fn forget_velocity(&mut self, id: KeptId) {
        self.velocities.forget(id);
    }

    /// The kept setting the device at port `id` was given by its name alone, once its own was
    /// changed: whether it is that device is the user's to say, by [`Self::forget_velocity`] (it
    /// is) or [`Self::keep_both_velocities`]. The kept one is safe until then.
    pub fn velocity_in_doubt(&self, id: &str) -> Option<(KeptId, SavedVelocity)> {
        self.velocities.in_doubt(id)
    }

    /// The device at port `id` is not the one of [`Self::velocity_in_doubt`].
    pub fn keep_both_velocities(&mut self, id: &str) {
        self.velocities.keep_both(id);
    }

    /// Which device is at the port `id` now: another number for each one that comes to it, so a
    /// control can be tied to the device and not to the port. `None` when there is none.
    pub fn arrival(&self, id: &str) -> Option<u64> {
        self.velocities.arrival(id)
    }

    /// What a device's callback thread owns, and the queue it fills.
    fn device_thread(&mut self, id: &str, name: &str) -> (DeviceThread, QueueConsumer<MidiEvent>) {
        let (producer, consumer) = ControlQueue::create::<MidiEvent>(self.queue_capacity);
        let source_index = self.source_for(id);
        self.velocities.arrived(id, name);
        let thread = DeviceThread {
            producer,
            parser: MidiParser::new(),
            source: EventSource::MidiDevice(source_index),
            velocity: self.velocities.cell(id).clone(),
            tap: self.tap_factory.as_ref().map(|make| make(source_index, name)),
            let_in: Arc::default(),
        };
        (thread, consumer)
    }

    /// Open a port with a fresh device thread (and tap) and its queue.
    ///
    /// With `expected`, only if the device there now has that name: the id is all that
    /// addresses a port, and since the last scan another device may have got it. Nothing of the
    /// other one is touched then.
    ///
    /// midir's ALSA backend looks the address up again to subscribe to it, so yet another device
    /// can be the one subscribed to, even if the expected one is back at the address right after.
    /// Until it is known which one it is, nothing is let in. The order is the proof: the name is
    /// read after subscribing, and after that the subscription is still there. It ends with its
    /// port and never comes back, so the port it was made to had the address all along, and the
    /// name is that port's. What waits in the input queue is then from that port too.
    fn open_port(&mut self, id: &str, expected: Option<&str>) -> Result<OpenPort, String> {
        let port = self.find_port(id)?;
        let name = self.name_at(&port).ok_or_else(|| format!("MIDI device {id} is not connected"))?;
        same_device(expected.unwrap_or(&name), Some(&name))?;
        let (thread, consumer) = self.device_thread(id, &name);
        let let_in = thread.let_in.clone();
        let conn = self.subscribe(&port, thread)?;
        let known = same_device(&name, self.name_at(&port).as_deref()).and_then(|()| {
            let subscribed = self.is_subscribed(&port);
            subscribed.then_some(()).ok_or_else(|| format!("{name} was unplugged while it was being opened"))
        });
        let_in.store(known.is_ok(), Ordering::Release);
        #[cfg(any(test, feature = "test-util"))]
        self.end_of_test_open(id);
        if let Err(e) = known {
            if let Some(conn) = conn {
                let _ = conn.close();
            }
            #[cfg(any(test, feature = "test-util"))]
            self.opened_test_devices.remove(id);
            return Err(e);
        }
        Ok((conn, consumer, name))
    }

    fn find_port(&self, id: &str) -> Result<FoundPort, String> {
        #[cfg(any(test, feature = "test-util"))]
        if self.test_devices.iter().any(|(d, _)| d == id) {
            return Ok(FoundPort::Test(id.to_owned()));
        }
        let input = Self::client()?;
        let port = input.ports().into_iter().find(|p| p.id() == id).ok_or_else(|| format!("MIDI device {id} is not connected"))?;
        static OPENED: AtomicU64 = AtomicU64::new(0);
        let ours = format!("rawDAWg input {}-{}", std::process::id(), OPENED.fetch_add(1, Ordering::Relaxed));
        Ok(FoundPort::Midir(input, port, ours))
    }

    /// The name of the device that is at the port at this moment.
    fn name_at(&mut self, port: &FoundPort) -> Option<String> {
        #[cfg(any(test, feature = "test-util"))]
        self.look_at_test_port();
        match port {
            FoundPort::Midir(input, port, _) => input.port_name(port).ok(),
            #[cfg(any(test, feature = "test-util"))]
            FoundPort::Test(id) => self.test_devices.iter().find(|(d, _)| d == id).map(|(_, name)| name.clone()),
        }
    }

    /// Start `thread` on the port, whichever device is there by now.
    fn subscribe(&mut self, port: &FoundPort, thread: DeviceThread) -> Result<Option<MidiInputConnection<DeviceThread>>, String> {
        match port {
            // Device thread: long messages (SysEx) are skipped by the parser.
            FoundPort::Midir(_, port, ours) => Self::client()?
                .connect(port, ours, move |timestamp_us, bytes, thread: &mut DeviceThread| thread.receive(timestamp_us, bytes), thread)
                .map(Some)
                .map_err(|e| e.to_string()),
            #[cfg(any(test, feature = "test-util"))]
            FoundPort::Test(id) => {
                let mut device = TestDevice { thread, unread: Vec::new() };
                self.test_subscribed = true;
                if let Some(new) = self.newcomer.take_if(|n| n.id == *id) {
                    let before = self.name_test_device(id, new.name);
                    device.unread = new.bytes;
                    match new.leaves_after {
                        Some(looks) => self.put_out = Some((id.clone(), before, looks)),
                        None => device.read(),
                    }
                }
                self.opened_test_devices.insert(id.clone(), device);
                Ok(None)
            }
        }
    }

    /// Whether what [`Self::subscribe`] connected is still connected to the port.
    fn is_subscribed(&mut self, port: &FoundPort) -> bool {
        #[cfg(any(test, feature = "test-util"))]
        self.look_at_test_port();
        match port {
            #[cfg(target_os = "linux")]
            FoundPort::Midir(_, port, ours) => crate::alsa_port::sends_to(&port.id(), ours).unwrap_or_else(|e| {
                log::warn!("MIDI: cannot read the subscriptions of {}: {e}", port.id());
                false
            }),
            // Windows: the id is the device's own, never another's, and its driver tells nothing
            // more (ADR 0023, accepted limitations)
            #[cfg(not(target_os = "linux"))]
            FoundPort::Midir(..) => true,
            #[cfg(any(test, feature = "test-util"))]
            FoundPort::Test(_) => self.test_subscribed,
        }
    }

    /// Tests only: another device is at the port `id` from now on. Returns the one before.
    #[cfg(any(test, feature = "test-util"))]
    fn name_test_device(&mut self, id: &str, name: String) -> String {
        let port = self.test_devices.iter_mut().find(|(d, _)| d == id).expect("a test device");
        std::mem::replace(&mut port.1, name)
    }

    /// Tests only: time passes before each look at a port: a [`Newcomer`] may go.
    #[cfg(any(test, feature = "test-util"))]
    fn look_at_test_port(&mut self) {
        match self.put_out.take() {
            Some((id, before, 0)) => {
                self.name_test_device(&id, before);
                self.test_subscribed = false;
            }
            Some((id, before, looks)) => self.put_out = Some((id, before, looks - 1)),
            None => {}
        }
    }

    /// Tests only: a [`Newcomer`] that does not stay is gone at the latest when its port was
    /// opened or not, and then the input thread reads what it had sent.
    #[cfg(any(test, feature = "test-util"))]
    fn end_of_test_open(&mut self, id: &str) {
        while self.put_out.is_some() {
            self.look_at_test_port();
        }
        if let Some(device) = self.opened_test_devices.get_mut(id) {
            device.read();
        }
    }

    /// Enable (connect) whichever device is at the port `id`, as kept in the preferences.
    pub fn enable(&mut self, id: &str) -> Result<(), String> {
        self.enable_if(id, None)
    }

    /// Enable (connect) the device `name` at the port `id`, as listed by [`Self::devices`]: an
    /// error, and nothing enabled, when another one has taken its place since the last scan, or
    /// is the one enabled there. (One that is enabled already stays so: scans follow it.)
    pub fn enable_named(&mut self, id: &str, name: &str) -> Result<(), String> {
        self.enable_if(id, Some(name))
    }

    fn enable_if(&mut self, id: &str, expected: Option<&str>) -> Result<(), String> {
        if let Some(c) = self.connections.get(id) {
            return same_device(expected.unwrap_or(&c.info.name), Some(&c.info.name));
        }
        let (conn, consumer, name) = self.open_port(id, expected)?;
        let source_index = self.source_for(id);
        let info = MidiDeviceInfo { id: id.to_owned(), name, connected: true, enabled: true, source_index, messages: 0, dropped: 0 };
        self.connections.insert(id.to_owned(), Connection { conn, consumer, held: HeldNotes::default(), info, ended: false });
        Ok(())
    }

    /// Tests only: a device without a MIDI backend, connected and enabled. Everything after
    /// midir's callback is the real path (parser, velocity, tap, queue).
    #[cfg(any(test, feature = "test-util"))]
    pub fn add_test_device(&mut self, id: &str, name: &str) -> TestDevice {
        let port = (id.to_owned(), name.to_owned());
        if !self.test_devices.contains(&port) {
            self.test_devices.push(port.clone());
            self.present.push(port);
        }
        self.connections.remove(id);
        self.enable(id).expect("a test device opens");
        self.opened_test_device(id).expect("just opened")
    }

    /// Tests only: the test device whose port was opened last at `id` (by [`Self::enable`], or by
    /// a scan that found it back), if it was opened since the last call.
    #[cfg(any(test, feature = "test-util"))]
    pub fn opened_test_device(&mut self, id: &str) -> Option<TestDevice> {
        self.opened_test_devices.remove(id)
    }

    /// Tests only: test devices to be found at the next scan, not enabled.
    #[cfg(any(test, feature = "test-util"))]
    pub fn plug_test_devices(&mut self, ports: &[(&str, &str)]) {
        self.test_devices.extend(ports.iter().map(|(id, name)| ((*id).to_owned(), (*name).to_owned())));
    }

    /// Tests only: a test device is gone from the next scan on.
    #[cfg(any(test, feature = "test-util"))]
    pub fn unplug_test_device(&mut self, id: &str) {
        self.test_devices.retain(|(d, _)| d != id);
    }

    /// Tests only: when the port `id` is opened next, `name` takes it after it was looked up and
    /// before it is subscribed to, and sends `bytes` at once.
    #[cfg(any(test, feature = "test-util"))]
    pub fn swap_test_device_at_subscription(&mut self, id: &str, name: &str, bytes: &[u8]) {
        self.newcomer = Some(Newcomer { id: id.to_owned(), name: name.to_owned(), bytes: bytes.to_vec(), leaves_after: None });
    }

    /// Tests only: as [`Self::swap_test_device_at_subscription`], but `name` goes again after the
    /// port was looked at `looks` times more, and the device before it is back at the address.
    /// The input thread reads what `name` sent only after that.
    #[cfg(any(test, feature = "test-util"))]
    pub fn visit_test_device_at_subscription(&mut self, id: &str, name: &str, bytes: &[u8], looks: usize) {
        self.newcomer = Some(Newcomer { id: id.to_owned(), name: name.to_owned(), bytes: bytes.to_vec(), leaves_after: Some(looks) });
    }

    /// Tests only: whether port ids name the unit (as on Windows) or are addresses in plug order
    /// (as on Linux), whatever system the test runs on.
    #[cfg(any(test, feature = "test-util"))]
    pub fn set_stable_port_ids(&mut self, stable: bool) {
        self.velocities.set_stable_ids(stable);
    }

    /// Disable a device. Its thread is stopped first (midir's `close` returns only once no
    /// callback can run any more), so nothing of it can reach the engine afterwards: the caller
    /// then cancels the returned source wherever its events went (the direct route queues the
    /// cancellation after all of them). Also returns note-offs for the notes it still held, for
    /// the display. `None` for a device that was not enabled.
    pub fn disable(&mut self, id: &str) -> Option<(EventSource, Vec<TimedEvent>)> {
        let Connection { conn, mut consumer, mut held, info, .. } = self.connections.remove(id)?;
        if let Some(conn) = conn {
            let _ = conn.close();
        }
        // what its thread queued before it stopped still counts as held
        while let Some(m) = consumer.pop() {
            held.track(&m.event);
        }
        let source = EventSource::MidiDevice(info.source_index);
        Some((source, held.release_all(source)))
    }

    /// Drain all queues and return the events in the order they arrived, whichever device each is
    /// from, with their source and their time: the device's own timestamp and the arrival on the
    /// process clock. (Between two calls the order may differ: a device can send while the queues are
    /// drained.) An event marked `routed` already
    /// reached the engine from the device's thread. A device that was unplugged ends here, once,
    /// after the last of its events: note-offs for the keys it held (for the display) and an
    /// all-notes-off of its source, untimed and never routed (the coordinator cancels the
    /// source in the engine, as for a disabled device).
    pub fn poll(&mut self) -> Vec<MidiEvent> {
        // each with its place: its arrival, and for what ends a device, after the last of its events
        let mut out: Vec<(u64, MidiEvent)> = Vec::new();
        for c in self.connections.values_mut() {
            let mut at = 0;
            while let Some(m) = c.consumer.pop() {
                c.info.messages += 1;
                c.held.track(&m.event);
                at = at.max(m.time.arrival_us);
                out.push((at, m));
            }
            c.info.dropped = c.consumer.stats().overflowed();
            if c.ended {
                c.ended = false;
                let src = EventSource::MidiDevice(c.info.source_index);
                out.extend(c.held.release_all(src).into_iter().map(|event| (at, MidiEvent { event, time: MidiTime::UNTIMED, routed: false })));
                out.push((at, MidiEvent { event: TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) }), time: MidiTime::UNTIMED, routed: false }));
            }
        }
        // (a stable sort: each device's stay as they are)
        out.sort_by_key(|(at, _)| *at);
        out.into_iter().map(|(_, m)| m).collect()
    }

    /// Ids of enabled devices (for preferences).
    pub fn enabled_ids(&self) -> Vec<String> {
        self.connections.keys().cloned().collect()
    }
}

/// Tests only: plays the part of midir's callback for [`MidiInputManager::add_test_device`].
#[cfg(any(test, feature = "test-util"))]
pub struct TestDevice {
    thread: DeviceThread,
    /// Sent, and not read by the input thread yet.
    unread: Vec<u8>,
}

#[cfg(any(test, feature = "test-util"))]
impl TestDevice {
    /// The device sends `bytes`, stamped `timestamp_us` on its own clock.
    pub fn send(&mut self, timestamp_us: u64, bytes: &[u8]) {
        self.thread.receive(timestamp_us, bytes);
    }

    fn read(&mut self) {
        let bytes = std::mem::take(&mut self.unread);
        self.thread.receive(1, &bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_degrades_gracefully_without_midi_backend() {
        // On machines without a sequencer, `MidiInput::new` fails or lists no ports;
        // either way the manager must not panic and must report state honestly.
        let mut m = MidiInputManager::new();
        let devices = m.devices();
        if m.is_available() {
            for d in &devices {
                assert!(!d.id.is_empty());
            }
        } else {
            assert!(m.last_error().is_some());
            assert!(devices.is_empty());
        }
        assert!(m.enable("no-such-device").is_err());
        assert!(m.poll().is_empty());
        assert!(m.disable("no-such-device").is_none());
    }

    #[test]
    fn the_device_thread_offers_every_event_to_the_tap_and_marks_what_it_took() {
        use std::sync::Mutex;
        let seen: Arc<Mutex<Vec<TimedEvent>>> = Arc::default();
        let log = seen.clone();
        // a tap that takes notes and leaves controllers to the coordinator
        let tap: LiveTap = Box::new(move |event, time, _| {
            assert!(time.arrival_us > 0 || time.device_us > 0, "events carry their time");
            log.lock().unwrap().push(*event);
            !matches!(event.kind, EventKind::Control { .. })
        });
        let (producer, mut consumer) = ControlQueue::create::<MidiEvent>(16);
        let mut thread =
            DeviceThread { producer, parser: MidiParser::new(), source: EventSource::MidiDevice(3), velocity: Arc::default(), tap: Some(tap), let_in: Arc::new(true.into()) };
        thread.receive(1_000, &[0x90, 60, 100]); // note on
        thread.receive(2_000, &[0xB0, 64, 127]); // sustain pedal
        thread.receive(3_000, &[0x80, 60, 0]); // note off
        let queued: Vec<MidiEvent> = std::iter::from_fn(|| consumer.pop()).collect();
        assert_eq!(queued.len(), 3);
        assert_eq!(seen.lock().unwrap().len(), 3, "the tap sees every event, in order");
        assert!(matches!(queued[0].event.kind, EventKind::NoteOn { pitch: 60, .. }) && queued[0].routed);
        assert!(matches!(queued[1].event.kind, EventKind::Control { cc: 64, .. }) && !queued[1].routed, "left to the coordinator");
        assert!(matches!(queued[2].event.kind, EventKind::NoteOff { pitch: 60, .. }) && queued[2].routed);
        // one parser on one thread: the release carries the id of its note-on
        let (EventKind::NoteOn { note_id: on, .. }, EventKind::NoteOff { note_id: off, .. }) = (queued[0].event.kind, queued[2].event.kind) else { panic!() };
        assert_eq!(on, off);
        assert!(queued.iter().all(|m| m.event.source == EventSource::MidiDevice(3) && m.time.device_us > 0));
        // without a tap nothing is routed: the coordinator plays everything, as before
        let (producer, mut consumer) = ControlQueue::create::<MidiEvent>(16);
        let mut plain =
            DeviceThread { producer, parser: MidiParser::new(), source: EventSource::MidiDevice(0), velocity: Arc::default(), tap: None, let_in: Arc::new(true.into()) };
        plain.receive(1_000, &[0x90, 60, 100]);
        assert!(!consumer.pop().unwrap().routed);
    }

    #[test]
    fn the_tap_is_told_when_the_coordinator_cannot_get_the_event() {
        use std::sync::Mutex;
        let told: Arc<Mutex<Vec<bool>>> = Arc::default();
        let log = told.clone();
        let tap: LiveTap = Box::new(move |_, _, room| {
            log.lock().unwrap().push(room);
            false
        });
        let (producer, mut consumer) = ControlQueue::create::<MidiEvent>(2);
        let mut thread =
            DeviceThread { producer, parser: MidiParser::new(), source: EventSource::MidiDevice(0), velocity: Arc::default(), tap: Some(tap), let_in: Arc::new(true.into()) };
        // (three in one message, and one after a place is free)
        thread.receive(1_000, &[0xB0, 64, 127, 0xB0, 64, 0, 0xB0, 64, 127]);
        assert!(consumer.pop().is_some());
        thread.receive(2_000, &[0xB0, 64, 0]);
        assert_eq!(*told.lock().unwrap(), [true, true, false, true]);
        assert_eq!(std::iter::from_fn(|| consumer.pop()).count(), 2, "what it was told is what happened");
    }

    /// The events a device's messages become in the coordinator's queue.
    fn events(m: &mut MidiInputManager) -> Vec<TimedEvent> {
        m.poll().into_iter().map(|e| e.event).collect()
    }

    fn velocities(events: &[TimedEvent]) -> Vec<f32> {
        events.iter().filter_map(|e| if let EventKind::NoteOn { velocity, .. } = e.kind { Some(velocity) } else { None }).collect()
    }

    #[test]
    fn at_the_default_every_event_is_bit_identical() {
        let mut m = MidiInputManager::new();
        let mut device = m.add_test_device("a", "Keys");
        let bytes: Vec<u8> = (1..=127).flat_map(|v| [0x90, 60, v, 0x80, 60, 0]).collect();
        device.send(1_000, &bytes);
        let got: Vec<EventKind> = events(&mut m).iter().map(|e| e.kind).collect();
        let parsed: Vec<EventKind> = MidiParser::new().feed(&bytes).into_iter().map(|(_, kind)| kind).collect();
        assert_eq!(got.len(), 254);
        assert_eq!(got, parsed);
    }

    #[test]
    fn a_note_on_is_adjusted_once_before_the_tap_and_the_queue() {
        use std::sync::Mutex;
        let seen: Arc<Mutex<Vec<TimedEvent>>> = Arc::default();
        let log = seen.clone();
        let mut m = MidiInputManager::with_tap(Arc::new(move |_, _| {
            let log = log.clone();
            Box::new(move |event, _, _| {
                log.lock().unwrap().push(*event);
                true
            })
        }));
        let mut device = m.add_test_device("a", "Keys");
        m.set_velocity("a", VelocityAdjust::new(2.0, None));
        device.send(1_000, &[0x90, 60, 40]);
        let queued = events(&mut m);
        assert_eq!(velocities(&queued), [80.0 / 127.0]);
        assert_eq!(*seen.lock().unwrap(), queued, "the engine's route and the display get one note");
        assert_eq!(m.last_velocity("a"), Some((40, 80)));
    }

    #[test]
    fn releases_and_other_messages_pass_a_velocity_setting_unchanged() {
        // a release by velocity 0, one by note-off, and every other channel message
        let messages: &[u8] = &[0x90, 60, 40, 0xA0, 60, 30, 0x90, 60, 0, 0x90, 62, 40, 0x80, 62, 64, 0xB0, 64, 40, 0xB0, 1, 1, 0xE0, 0, 0x50, 0xD0, 20, 0x90, 60, 0];
        let play = |adjust: VelocityAdjust| {
            let mut m = MidiInputManager::new();
            let mut device = m.add_test_device("a", "Keys");
            m.set_velocity("a", adjust);
            device.send(1_000, messages);
            events(&mut m)
        };
        let plain = play(VelocityAdjust::default());
        assert_eq!(plain.iter().filter(|e| e.kind.is_note_off()).count(), 2);
        for (adjust, want) in [(VelocityAdjust::new(4.0, None), 1.0), (VelocityAdjust::new(1.0, Some(100)), 100.0 / 127.0)] {
            let got = play(adjust);
            assert_eq!(velocities(&got), [want, want]);
            // apart from the note-on velocities, the same events in the same order
            let mut expected = plain.clone();
            for e in &mut expected {
                if let EventKind::NoteOn { velocity, .. } = &mut e.kind {
                    *velocity = want;
                }
            }
            assert_eq!(got, expected);
        }
    }

    #[test]
    fn a_setting_changed_while_the_device_runs_applies_to_its_next_note() {
        let mut m = MidiInputManager::new();
        let mut device = m.add_test_device("a", "Keys");
        device.send(1_000, &[0x90, 60, 40]);
        m.set_velocity("a", VelocityAdjust::new(2.0, None));
        device.send(2_000, &[0x80, 60, 0, 0x90, 60, 40]);
        m.set_velocity("a", VelocityAdjust::new(2.0, Some(7)));
        device.send(3_000, &[0x80, 60, 0, 0x90, 60, 40]);
        assert_eq!(velocities(&events(&mut m)), [40.0, 80.0, 7.0].map(|v| v / 127.0));
    }

    #[test]
    fn each_device_keeps_its_own_setting_and_a_returning_device_finds_it() {
        let mut m = MidiInputManager::new();
        m.set_stable_port_ids(false);
        // kept from before the device was seen, as at startup
        m.load_velocities(vec![SavedVelocity { name: "Soft".into(), port: None, adjust: VelocityAdjust::new(2.0, None) }]);
        let mut soft = m.add_test_device("20:0", "Soft 20:0");
        let mut hard = m.add_test_device("24:0", "Hard 24:0");
        hard.send(1_000, &[0x90, 60, 40]);
        assert_eq!(velocities(&events(&mut m)), [40.0 / 127.0], "the other device's setting is its own");
        soft.send(1_000, &[0x90, 60, 40]);
        assert_eq!(velocities(&events(&mut m)), [80.0 / 127.0]);
        // unplugged and back, its port opened again (at another address): the same setting
        m.unplug_test_device("20:0");
        m.rescan();
        let mut back = m.add_test_device("28:0", "Soft 28:0");
        back.send(2_000, &[0x90, 60, 30]);
        assert_eq!(velocities(&events(&mut m)), [60.0 / 127.0]);
        assert!(m.velocity("24:0").is_default());
    }

    #[test]
    fn two_connected_devices_of_one_name_play_and_show_their_own_velocity() {
        // review 6471695056 of PR #99: two units of a model shared one setting and one monitor
        for stable in [false, true] {
            let mut m = MidiInputManager::new();
            m.set_stable_port_ids(stable);
            let mut first = m.add_test_device("24:0", "Keys:Keys MIDI 1 24:0");
            let mut second = m.add_test_device("28:0", "Keys:Keys MIDI 1 28:0");
            m.set_velocity("24:0", VelocityAdjust::new(2.0, None));
            second.send(1_000, &[0x90, 60, 40]);
            assert_eq!(velocities(&events(&mut m)), [40.0 / 127.0]);
            assert_eq!((m.last_velocity("24:0"), m.last_velocity("28:0")), (None, Some((40, 40))));
            first.send(1_000, &[0x90, 60, 40]);
            assert_eq!(velocities(&events(&mut m)), [80.0 / 127.0]);
            assert_eq!((m.last_velocity("24:0"), m.last_velocity("28:0")), (Some((40, 80)), Some((40, 40))));
        }
    }

    #[test]
    fn another_device_at_a_reused_address_replaces_the_connection_its_source_and_its_setting() {
        // review 6475065674 of PR #99: only the velocity setting noticed; the old connection,
        // dead since its port went, stayed "connected" under the old name
        let mut m = MidiInputManager::new();
        m.set_stable_port_ids(false);
        let mut keys = m.add_test_device("24:0", "Keys 24:0");
        m.set_velocity("24:0", VelocityAdjust::new(2.0, None));
        keys.send(1_000, &[0x90, 60, 40]);
        assert_eq!(m.poll().len(), 1);
        keys.send(2_000, &[0x90, 64, 40]);
        m.unplug_test_device("24:0");
        m.plug_test_devices(&[("24:0", "Other 24:0")]);
        m.rescan();
        // the old one ended, and nothing of the new one is there before that is reported
        assert!(m.opened_test_device("24:0").is_none());
        assert!(!m.devices()[0].connected);
        m.rescan();
        assert!(m.opened_test_device("24:0").is_none(), "however many scans come first");
        let end = events(&mut m);
        let src = EventSource::MidiDevice(0);
        assert!(matches!(end[0].kind, EventKind::NoteOn { pitch: 64, .. }), "its last note: {end:?}");
        assert_eq!(end.iter().filter(|e| e.kind.is_note_off()).count(), 2, "both held keys: {end:?}");
        assert_eq!(end.last().unwrap().kind, EventKind::AllNotesOff { source: Some(src) });
        assert!(events(&mut m).is_empty(), "once");
        // then the new one, as itself
        m.rescan();
        let mut other = m.opened_test_device("24:0").expect("connected");
        let d = &m.devices()[0];
        assert_eq!((d.name.as_str(), d.connected, d.messages), ("Other 24:0", true, 0));
        assert_eq!((m.velocity("24:0"), m.last_velocity("24:0")), (VelocityAdjust::default(), None));
        other.send(1_000, &[0x90, 60, 30]);
        assert_eq!(velocities(&events(&mut m)), [30.0 / 127.0]);
        assert_eq!(m.last_velocity("24:0"), Some((30, 30)));
        // and a scan that finds nothing new leaves it alone
        m.rescan();
        assert!(m.opened_test_device("24:0").is_none() && events(&mut m).is_empty());
        assert_eq!(m.unused_velocities().len(), 1, "the first one's setting waits for it");
    }

    #[test]
    fn a_device_is_enabled_only_as_the_one_it_was_listed_as() {
        let mut m = MidiInputManager::new();
        m.set_stable_port_ids(false);
        m.plug_test_devices(&[("24:0", "Keys 24:0")]);
        m.rescan();
        m.unplug_test_device("24:0");
        m.plug_test_devices(&[("24:0", "Other 24:0")]);
        // no scan in between: the port is still listed as the old one's
        let arrival = m.arrival("24:0");
        assert!(m.enable_named("24:0", "Keys 24:0").is_err_and(|e| e.contains("Other 24:0")));
        assert!(m.opened_test_device("24:0").is_none() && m.enabled_ids().is_empty());
        assert_eq!(m.arrival("24:0"), arrival, "nothing of the other one is touched");
        // as itself it can be, and the address alone still does for the preferences
        m.rescan();
        m.enable_named("24:0", "Other 24:0").unwrap();
        assert!(m.opened_test_device("24:0").is_some());
        m.disable("24:0");
        m.enable("24:0").unwrap();
        assert!(m.opened_test_device("24:0").is_some());
    }

    #[test]
    fn a_device_enabled_already_is_not_taken_for_another_one() {
        // review 6476643712 of PR #99: success for whichever device was connected at the address
        let mut m = MidiInputManager::new();
        m.set_stable_port_ids(false);
        m.add_test_device("24:0", "Keys 24:0");
        m.enable_named("24:0", "Keys 24:0").expect("enabled already");
        m.unplug_test_device("24:0");
        m.plug_test_devices(&[("24:0", "Other 24:0")]);
        m.rescan();
        m.poll();
        m.rescan();
        assert!(m.opened_test_device("24:0").is_some(), "the other one is connected");
        assert!(m.enable_named("24:0", "Keys 24:0").is_err_and(|e| e.contains("Other 24:0")));
        m.enable_named("24:0", "Other 24:0").unwrap();
        let d = &m.devices()[0];
        assert_eq!((d.name.as_str(), d.connected), ("Other 24:0", true), "and stays so");
    }

    #[test]
    fn a_device_that_takes_the_address_while_it_is_subscribed_to_is_not_let_in() {
        // review 6476643712 of PR #99: midir's ALSA backend looks the address up once more when
        // it subscribes, after our name check
        use std::sync::Mutex;
        type Enable = fn(&mut MidiInputManager) -> Result<(), String>;
        let ways: [Enable; 3] = [
            |m| m.enable_named("24:0", "Keys 24:0"),
            |m| m.enable("24:0"),
            // a scan that finds the enabled device back
            |m| {
                m.rescan();
                m.devices()[0].connected.then_some(()).ok_or_else(|| "Other 24:0".into())
            },
        ];
        for (way, enable) in ways.into_iter().enumerate() {
            let heard: Arc<Mutex<Vec<TimedEvent>>> = Arc::default();
            let log = heard.clone();
            let mut m = MidiInputManager::with_tap(Arc::new(move |_, _| {
                let log = log.clone();
                Box::new(move |event, _, _| {
                    log.lock().unwrap().push(*event);
                    true
                })
            }));
            m.set_stable_port_ids(false);
            m.add_test_device("24:0", "Keys 24:0");
            m.set_velocity("24:0", VelocityAdjust::new(2.0, None));
            if way == 2 {
                m.unplug_test_device("24:0");
                m.rescan();
                m.poll();
                m.plug_test_devices(&[("24:0", "Keys 24:0")]);
            } else {
                m.disable("24:0");
            }
            m.swap_test_device_at_subscription("24:0", "Other 24:0", &[0x90, 60, 40]);
            assert!(enable(&mut m).is_err_and(|e| e.contains("Other 24:0")), "way {way}");
            assert!(heard.lock().unwrap().is_empty(), "way {way}: nothing of it reaches the engine");
            assert!(m.poll().is_empty() && m.last_velocity("24:0").is_none(), "way {way}: nor the display");
            assert!(m.opened_test_device("24:0").is_none(), "way {way}: closed again");
            // the next scan lists it, and connects it only where the port was enabled
            m.rescan();
            assert_eq!((m.devices()[0].name.as_str(), m.devices()[0].enabled), ("Other 24:0", way == 2));
            assert!(m.velocity("24:0").is_default());
            if way != 2 {
                m.enable_named("24:0", "Other 24:0").unwrap();
            }
            m.opened_test_device("24:0").expect("as itself").send(2, &[0x90, 60, 40]);
            assert_eq!(velocities(&heard.lock().unwrap()), [40.0 / 127.0], "way {way}");
        }
    }

    #[test]
    fn a_device_that_had_the_address_only_while_it_was_subscribed_to_is_not_let_in() {
        // review 6477385209 of PR #99: the name was right again by the second look, and the
        // subscription made to the other device was let in, with the note it had left behind
        use std::sync::Mutex;
        for (way, looks) in (0..3).flat_map(|way| (0..3).map(move |looks| (way, looks))) {
            let heard: Arc<Mutex<Vec<TimedEvent>>> = Arc::default();
            let log = heard.clone();
            let mut m = MidiInputManager::with_tap(Arc::new(move |_, _| {
                let log = log.clone();
                Box::new(move |event, _, _| {
                    log.lock().unwrap().push(*event);
                    true
                })
            }));
            m.set_stable_port_ids(false);
            m.add_test_device("24:0", "Keys 24:0");
            if way == 2 {
                m.unplug_test_device("24:0");
                m.rescan();
                m.poll();
                m.plug_test_devices(&[("24:0", "Keys 24:0")]);
            } else {
                m.disable("24:0");
            }
            m.visit_test_device_at_subscription("24:0", "Other 24:0", &[0x90, 60, 40], looks);
            let opened = match way {
                0 => m.enable_named("24:0", "Keys 24:0").is_ok(),
                1 => m.enable("24:0").is_ok(),
                // a scan that finds the enabled device back
                _ => {
                    m.rescan();
                    m.devices()[0].connected
                }
            };
            let case = format!("way {way}, gone after {looks} looks");
            assert!(heard.lock().unwrap().is_empty(), "{case}: nothing of it reaches the engine");
            assert!(m.poll().is_empty() && m.last_velocity("24:0").is_none(), "{case}: nor the display");
            assert!(!opened && m.opened_test_device("24:0").is_none(), "{case}: nothing is subscribed to");
            // the device is there, and can be opened
            m.rescan();
            if way != 2 {
                m.enable_named("24:0", "Keys 24:0").unwrap();
            }
            assert!(m.devices()[0].enabled && m.devices()[0].connected, "{case}");
            m.opened_test_device("24:0").expect("as itself").send(2, &[0x90, 60, 40]);
            assert_eq!(heard.lock().unwrap().len(), 1, "{case}");
        }
    }

    /// The velocities heard within two seconds, once there are `count`.
    #[cfg(target_os = "linux")]
    fn wait_for_velocities(m: &mut MidiInputManager, count: usize) -> Vec<f32> {
        let mut heard = Vec::new();
        for _ in 0..200 {
            heard.extend(velocities(&events(m)));
            if heard.len() >= count {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        heard
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs the ALSA sequencer; run by `cargo xtask verify` (MIDI-02)"]
    fn alsa_sequencer_a_device_is_enabled_heard_and_replaced() {
        use crate::alsa_port::test_source::Source;
        let keys = Source::new("rawDAWg test keys");
        let id = keys.id();
        let mut m = MidiInputManager::new();
        let listed = |m: &MidiInputManager| m.devices().into_iter().find(|d| d.id == id).expect("listed");
        let name = listed(&m).name;
        assert!(name.starts_with("rawDAWg test keys:"), "{name}");
        m.enable_named(&id, &name).unwrap();
        m.set_velocity(&id, VelocityAdjust::new(2.0, None));
        keys.note_on(60, 40);
        assert_eq!(wait_for_velocities(&mut m, 1), [80.0 / 127.0]);
        // another program's port takes the address: the old one ends, then the new one is heard
        drop(keys);
        let other = Source::at(&id, "rawDAWg test other");
        assert!(m.enable_named(&id, "rawDAWg test other").is_err(), "not enabled by that name yet");
        m.rescan();
        assert!(!listed(&m).connected);
        m.poll();
        m.rescan();
        assert!(listed(&m).connected && listed(&m).name.starts_with("rawDAWg test other:"));
        other.note_on(60, 40);
        assert_eq!(wait_for_velocities(&mut m, 1), [40.0 / 127.0]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs the ALSA sequencer; run by `cargo xtask verify` (MIDI-02)"]
    fn alsa_sequencer_a_subscription_ends_with_its_port_and_does_not_come_back() {
        // review 6477385209 of PR #99, on the sequencer itself, step by step as `open_port` does
        use crate::alsa_port::test_source::Source;
        let keys = Source::new("rawDAWg test keys");
        let id = keys.id();
        let mut m = MidiInputManager::new();
        let port = m.find_port(&id).unwrap();
        let name = m.name_at(&port).unwrap();
        drop(keys);
        let visitor = Source::at(&id, "rawDAWg test visitor");
        let (thread, _consumer) = m.device_thread(&id, &name);
        let conn = m.subscribe(&port, thread).unwrap();
        assert!(m.is_subscribed(&port), "to the visitor");
        assert_ne!(m.name_at(&port).as_ref(), Some(&name));
        visitor.note_on(60, 40);
        drop(visitor);
        assert!(!m.is_subscribed(&port), "to nobody");
        let _keys = Source::at(&id, "rawDAWg test keys");
        assert_eq!(m.name_at(&port).as_ref(), Some(&name), "the name alone looks right");
        assert!(!m.is_subscribed(&port), "but nothing is subscribed to it");
        drop(conn);
        // opened again it is the one
        assert!(m.open_port(&id, Some(&name)).is_ok());
    }

    #[test]
    fn a_device_is_heard_from_when_it_is_known_to_be_the_one() {
        let mut m = MidiInputManager::new();
        m.plug_test_devices(&[("24:0", "Keys 24:0")]);
        m.rescan();
        // (it stays the same one, and plays while it is being opened)
        m.swap_test_device_at_subscription("24:0", "Keys 24:0", &[0x90, 60, 40]);
        m.enable_named("24:0", "Keys 24:0").unwrap();
        assert!(m.poll().is_empty() && m.last_velocity("24:0").is_none(), "as if opened a moment later");
        m.opened_test_device("24:0").unwrap().send(2, &[0x80, 60, 0, 0x90, 62, 50]);
        assert_eq!(velocities(&events(&mut m)), [50.0 / 127.0]);
    }

    #[test]
    fn a_choice_reaches_the_running_device() {
        let mut m = MidiInputManager::new();
        m.set_stable_port_ids(false);
        let soft = VelocityAdjust::new(2.0, None);
        m.load_velocities([soft, VelocityAdjust::default()].map(|adjust| SavedVelocity { name: "Keys".into(), port: None, adjust }).into());
        let mut keys = m.add_test_device("24:0", "Keys 24:0");
        keys.send(1_000, &[0x90, 60, 40]);
        assert_eq!(velocities(&events(&mut m)), [40.0 / 127.0], "unadjusted until it is known");
        m.choose_velocity("24:0", soft);
        keys.send(2_000, &[0x90, 60, 40]);
        assert_eq!(velocities(&events(&mut m)), [80.0 / 127.0], "without opening it again");
        // a scan changes nothing of it
        m.rescan();
        keys.send(3_000, &[0x90, 60, 40]);
        assert_eq!(velocities(&events(&mut m)), [80.0 / 127.0]);
    }

    #[test]
    fn an_unplugged_device_ends_once_even_with_no_key_down() {
        let mut m = MidiInputManager { available: true, ..MidiInputManager::new() };
        // an enabled device, as `enable` leaves it, without a MIDI backend: no open port
        let (mut producer, consumer) = ControlQueue::create::<MidiEvent>(16);
        let src = EventSource::MidiDevice(4);
        let info = MidiDeviceInfo { id: "keys".into(), name: "keys".into(), connected: true, enabled: true, source_index: 4, messages: 0, dropped: 0 };
        m.connections.insert("keys".into(), Connection { conn: None, consumer, held: HeldNotes::default(), info, ended: false });
        // a note played and its key released while the pedal holds it: no key is down
        let t = MidiTime { device_us: 1, arrival_us: 1 };
        for event in [TimedEvent::note_on(0, src, 0, 1, 60, 0.8), TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 }), TimedEvent::note_off(0, src, 0, 1, 60)] {
            producer.push(MidiEvent { event, time: t, routed: true }).unwrap();
        }
        assert_eq!(m.poll().len(), 3);
        // unplugged: stopped, and its end reported once, after its last events, held keys or not
        assert!(m.apply_presence(&[]).is_empty());
        assert!(!m.devices().iter().any(|d| d.connected), "shown as disconnected");
        let end = m.poll();
        assert_eq!(end.len(), 1, "{end:?}");
        assert_eq!(end[0].event.kind, EventKind::AllNotesOff { source: Some(src) });
        assert!(end[0].time.is_untimed() && !end[0].routed);
        assert!(m.poll().is_empty(), "once");
        // back: reported for reconnection (the port is opened by `rescan`)
        assert_eq!(m.apply_presence(&[("keys".to_owned(), "keys".to_owned())]), vec!["keys".to_owned()]);
    }

    #[test]
    fn the_events_of_several_devices_come_in_the_order_they_were_played() {
        // review of 2026-12-31 (6571584108): one device after the other, in no order
        let ids = ["20:0", "24:0", "28:0"];
        for first in 0..ids.len() {
            let mut m = MidiInputManager { available: true, ..MidiInputManager::new() };
            let mut devices = ids.map(|id| m.add_test_device(id, &format!("Keys {id}")));
            // (a note that stays down, then controllers in turn)
            devices[first].send(1, &[0x90, 60, 100]);
            let turns: Vec<usize> = [0, 1, 2, 2, 0, 1, 1].iter().map(|i| (first + i) % ids.len()).collect();
            for (n, &d) in turns.iter().enumerate() {
                std::thread::sleep(std::time::Duration::from_millis(1));
                // (each device has a clock of its own, which says nothing about the others)
                devices[d].send(1_000_000 - 1_000 * d as u64 + n as u64, &[0xB0, 1, n as u8]);
            }
            // the first one is unplugged: its end comes after its last event
            m.unplug_test_device(ids[first]);
            m.rescan();
            let (source, events) = (EventSource::MidiDevice(m.source_for(ids[first])), m.poll());
            let played: Vec<u8> =
                events.iter().filter_map(|e| if let EventKind::Control { value, .. } = e.event.kind { Some((value * 127.0).round() as u8) } else { None }).collect();
            assert_eq!(played, (0..turns.len() as u8).collect::<Vec<_>>());
            let own: Vec<_> = events.iter().filter(|e| e.event.source == source).map(|e| e.event.kind).collect();
            assert!(
                matches!(own[..], [EventKind::NoteOn { .. }, EventKind::Control { .. }, EventKind::Control { .. }, EventKind::NoteOff { .. }, EventKind::AllNotesOff { .. }]),
                "{own:?}"
            );
        }
    }

    #[test]
    fn held_notes_are_tracked_from_the_queue_and_released_once() {
        let mut held = HeldNotes::default();
        let src = EventSource::MidiDevice(3);
        held.track(&TimedEvent::note_on(0, src, 0, 7, 60, 0.8));
        held.track(&TimedEvent::note_on(0, src, 1, 8, 64, 0.8));
        held.track(&TimedEvent::note_off(0, src, 0, 7, 60));
        let released = held.release_all(src);
        assert_eq!(released, vec![TimedEvent::note_off(0, src, 1, 8, 64)]);
        assert!(held.release_all(src).is_empty(), "released once");
    }
}

#[cfg(test)]
mod clock_tests {
    use super::{MidiClock, MidiTime};

    /// A device whose clock is `offset` µs ahead of the process clock (`ppm` fast), sending a
    /// message every 10 ms that arrives 0.4–6 ms later (delivery jitter, like a USB driver and
    /// a polling thread).
    fn run(offset: i64, ppm: f64, seconds: u64) -> Vec<(u64, u64)> {
        let mut clock = MidiClock::default();
        let mut out = Vec::new();
        let mut jitter: u64 = 12345;
        for k in 0..seconds * 100 {
            let sent = 5_000_000 + k * 10_000;
            jitter = jitter.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let delay = 400 + (jitter >> 33) % 5600;
            let device = ((sent as f64) * (1.0 + ppm * 1e-6)) as i64 + offset;
            let t = MidiTime { device_us: device.max(0) as u64, arrival_us: sent + delay };
            out.push((sent, clock.wall_time(t)));
        }
        out
    }

    #[test]
    fn device_timestamps_recover_the_send_times_despite_delivery_jitter() {
        let res = run(3_000_000_000, 0.0, 20);
        // after a short warm-up the estimate is within the fastest delivery (≈ 0.4 ms) plus a
        // little relaxation, while the delivery itself jittered by up to 6 ms
        for (sent, wall) in &res[100..] {
            let err = *wall as i64 - *sent as i64;
            assert!((0..=1_000).contains(&err), "sent {sent} placed at {wall} (error {err} µs)");
        }
        let spread = |r: &[(u64, u64)]| {
            let e: Vec<i64> = r.iter().map(|(s, w)| *w as i64 - *s as i64).collect();
            e.iter().max().unwrap() - e.iter().min().unwrap()
        };
        assert!(spread(&res[100..]) < 800, "timing jitter removed: {} µs", spread(&res[100..]));
    }

    #[test]
    fn the_estimate_follows_clock_drift_and_a_device_restart() {
        // 50 ppm: the device clock gains 3 ms a minute
        let res = run(-2_000_000, 50.0, 60);
        for (sent, wall) in &res[200..] {
            let err = *wall as i64 - *sent as i64;
            assert!(err.abs() <= 1_500, "drift followed: error {err} µs at {sent}");
        }
        // a restarted device clock (stamps back near zero) is picked up at once
        let mut clock = MidiClock::default();
        let a = clock.wall_time(MidiTime { device_us: 900_000_000, arrival_us: 10_000_000 });
        let b = clock.wall_time(MidiTime { device_us: 1_000, arrival_us: 10_010_500 });
        assert_eq!(a, 10_000_000);
        assert_eq!(b, 10_010_500, "the first message after a restart is placed at its arrival");
        // and a stamp can never be placed after its own arrival
        let c = clock.wall_time(MidiTime { device_us: 50_000, arrival_us: 10_020_000 });
        assert!(c <= 10_020_000);
    }
}
