//! Settings window: Audio (device/rate/buffer, requested vs actual), MIDI devices,
//! typing keyboard map. Dark, non-modal; nothing changes until Apply.

use super::{App, AudioState};
use crate::theme;
use rawdawg_audio_io::stream::{ActualConfig, StreamConfigRequest};
use rawdawg_audio_io::{AudioBackend, BufferRange, DeviceInfo, DeviceSnapshot, StreamStatus};
use rawdawg_midi::{KeptId, VelocityAdjust};
use rawdawg_types::SampleRate;

#[derive(Default)]
pub(crate) struct SettingsState {
    pub device_id: Option<String>,
    pub sample_rate: Option<u32>,
    pub buffer: Option<u32>,
    pub plugin_path_input: String,
}

impl SettingsState {
    pub fn from_request(req: &StreamConfigRequest) -> Self {
        Self { device_id: req.device_id.clone(), sample_rate: req.sample_rate_hz, buffer: req.buffer_frames, plugin_path_input: String::new() }
    }
    pub fn request(&self) -> StreamConfigRequest {
        StreamConfigRequest { device_id: self.device_id.clone(), sample_rate_hz: self.sample_rate, buffer_frames: self.buffer }
    }

    /// The audio system the chosen device belongs to: the one its id names (also when the
    /// device is gone or its system is not part of this build), else the system's default.
    pub fn backend(&self, devices: &DeviceSnapshot) -> Option<AudioBackend> {
        match &self.device_id {
            Some(id) => devices.find(id).map(|d| d.backend).or_else(|| AudioBackend::of_device_id(id)),
            None => devices.default_backend,
        }
    }

    /// The device the settings would open, when it is known.
    pub fn device<'a>(&self, devices: &'a DeviceSnapshot) -> Option<&'a DeviceInfo> {
        match &self.device_id {
            Some(id) => devices.find(id),
            None => devices.default_output(),
        }
    }

    /// Choose a device. A sample rate or buffer size the new device does not offer goes back
    /// to "Device default" here, where it is seen, instead of being refused on Apply.
    pub fn choose_device(&mut self, devices: &DeviceSnapshot, id: Option<String>) {
        self.device_id = id;
        let Some(d) = self.device(devices) else { return };
        if self.sample_rate.is_some_and(|r| !d.supported_project_rates().contains(&r)) {
            self.sample_rate = None;
        }
        let range = d.output_buffer_range(self.sample_rate);
        if self.buffer.is_some_and(|b| !range.contains(b)) {
            self.buffer = None;
        }
    }

    /// Choose an audio system: its default output (the system default device for the
    /// system's own default backend).
    pub fn choose_backend(&mut self, devices: &DeviceSnapshot, backend: AudioBackend) {
        let id = if devices.default_backend == Some(backend) { None } else { devices.first_output_of(backend).map(|d| d.id.clone()) };
        self.choose_device(devices, id);
    }
}

/// What a device id shows when the device itself is not in the list: the driver's name for
/// ASIO (its id is the name), otherwise that a saved device is meant.
fn missing_device_label(id: &str) -> String {
    match (AudioBackend::of_device_id(id), id.split_once(':')) {
        (Some(AudioBackend::Asio), Some((_, name))) => format!("{name} (not found)"),
        _ => "Saved device (not found)".to_owned(),
    }
}

fn frames_ms(frames: u64, sample_rate: u32) -> String {
    format!("{frames} frames ({:.1} ms)", frames as f64 / f64::from(sample_rate.max(1)) * 1000.0)
}

/// What the buffer control can say about the chosen device before anything is opened.
pub(crate) fn buffer_hint(backend: Option<AudioBackend>, range: BufferRange, sample_rate: Option<u32>) -> Option<String> {
    let ms = |f: u32| sample_rate.map_or(String::new(), |r| format!(" ({:.1} ms)", rawdawg_audio_io::buffer::frames_to_ms(f, r)));
    match (range.only(), backend) {
        (Some(only), Some(AudioBackend::Wasapi)) => {
            Some(format!("Windows runs this device at {only} frames{} in shared mode, whatever is asked. For a smaller buffer choose the interface's ASIO driver.", ms(only)))
        }
        (Some(only), Some(b)) if b.owns_buffer_size() => {
            Some(format!("The {} driver is set to {only} frames{}. Change it in the driver's own control panel.", b.label(), ms(only)))
        }
        (Some(only), _) => Some(format!("This device runs at {only} frames{} only.", ms(only))),
        (None, Some(b)) if b.owns_buffer_size() => Some(format!("\"Device default\" uses the size set in the {} driver's own control panel.", b.label())),
        _ => None,
    }
}

/// The audio diagnostics as label/value rows. Three things are kept apart: the buffer (how
/// much audio one callback carries), the callback time (how long rendering it took, and the
/// load that is of its deadline) and the output latency (what the driver reports between the
/// callback and the converter). Anything the backend does not report says so.
pub(crate) fn diagnostics(c: &ActualConfig, st: &StreamStatus) -> Vec<(&'static str, String)> {
    use std::sync::atomic::Ordering::Relaxed;
    let sr = c.sample_rate_hz;
    let size = |f: Option<u32>, none: &str| f.map_or_else(|| none.to_owned(), |f| frames_ms(u64::from(f), sr));
    let observed = match st.callback_frames_range() {
        None => "no callback yet".to_owned(),
        Some((lo, hi)) if lo == hi => frames_ms(lo, sr),
        Some((lo, hi)) => format!(
            "{lo}–{hi} frames ({:.1}–{:.1} ms), varies; last {}",
            lo as f64 / f64::from(sr.max(1)) * 1000.0,
            hi as f64 / f64::from(sr.max(1)) * 1000.0,
            st.last_callback_frames.load(Relaxed)
        ),
    };
    let latency = match st.output_latency_ms() {
        Some(ms) => format!("{ms:.1} ms, as reported by the {}", if c.backend == AudioBackend::Asio { "driver" } else { "audio system" }),
        None => "not reported by this audio system".to_owned(),
    };
    let errors = match (st.errors.get(), st.error_message()) {
        (0, _) => "0".to_owned(),
        (n, Some(m)) => format!("{n} ({m})"),
        (n, None) => format!("{n}"),
    };
    let mut rows = vec![
        ("Audio system", c.backend.label().to_owned()),
        ("Device", c.device_name.clone()),
        ("Sample rate", format!("{sr} Hz")),
        ("Sample format", c.sample_format.clone()),
        ("Channels", c.channels.to_string()),
        ("Buffer requested", size(c.buffer.requested_frames, "device default")),
        ("Buffer negotiated", size(c.buffer.negotiated_frames, "not reported by this audio system")),
        ("Callback size", observed),
        ("Output latency", latency),
        ("Callback time", format!("last {:.2} ms · max {:.2} ms", st.last_callback_ns.load(Relaxed) as f64 / 1e6, st.max_callback_ns.load(Relaxed) as f64 / 1e6)),
        ("Load", format!("{:.0}% of the callback's deadline · peak {:.0}%", st.last_load.load() * 100.0, st.max_load.load() * 100.0)),
        ("Xruns", format!("{} reported by the audio system · {} late callbacks", st.xruns.get(), st.late_callbacks.get())),
        ("Stream errors", errors),
    ];
    if st.realtime_denied.load(Relaxed) {
        rows.push(("Scheduling", "real-time priority was refused for the audio thread (audio plays; glitches are more likely under load)".to_owned()));
    }
    if st.device_changes.get() > 0 {
        rows.push(("Device changes", format!("the system moved this stream to another default device {} time(s)", st.device_changes.get())));
    }
    rows
}

/// The one-line summary of the running stream.
pub(crate) fn running_summary(c: &ActualConfig, st: &StreamStatus) -> String {
    let frames = st.last_callback_frames.load(std::sync::atomic::Ordering::Relaxed);
    let buffer = if frames > 0 { frames_ms(frames, c.sample_rate_hz) } else { "starting".to_owned() };
    let latency = st.output_latency_ms().map_or_else(|| "latency not reported".to_owned(), |ms| format!("output latency {ms:.1} ms"));
    format!("Running: {} · {} · {} Hz · {buffer} · {latency}", c.backend.label(), c.device_name, c.sample_rate_hz)
}

/// A velocity setting in words, all of it: under a fixed velocity there is still a multiplier,
/// which counts again once **Fixed** is off.
fn velocity_text(a: VelocityAdjust) -> String {
    let multiplier = format!("{:.2}×", a.multiplier());
    a.fixed().map_or(multiplier.clone(), |v| format!("Fixed {v} ({multiplier})"))
}

fn last_note(app: &App, ui: &mut egui::Ui, d: &rawdawg_midi::MidiDeviceInfo) {
    let last = app.midi.last_velocity(&d.id).map_or_else(|| "—".to_owned(), |(raw, adjusted)| format!("{raw} → {adjusted}"));
    ui.label(egui::RichText::new(format!("Last note {last}")).color(theme::TEXT_SECONDARY)).on_hover_text("The velocity (1–127) the device sent and the one played and recorded");
}

/// In place of [`velocity_row`] while it cannot be told which of several kept settings is this
/// device's (two units of one name): the user says, and it is not asked again while it stays
/// connected. The last note shows which of them is being played.
fn velocity_choice_row(app: &mut App, ui: &mut egui::Ui, d: &rawdawg_midi::MidiDeviceInfo, choices: &[VelocityAdjust]) {
    let mut chosen = None;
    ui.push_id("velocity-choice", |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.add_space(ui.spacing().indent);
            ui.label(egui::RichText::new("Velocity: which setting is this device's?").color(theme::WARNING))
                .on_hover_text("rawDAWg keeps several velocity settings for devices of this name and cannot tell which one this is. Until you choose, it plays as it is (1.00×)");
            for &a in choices {
                let text = velocity_text(a);
                tied_to(ui, ("velocity-choice", &d.id, app.midi.arrival(&d.id), a), |ui| {
                    let r = ui.button(&text);
                    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Velocity setting {text}, {}", d.name)));
                    if r.clicked() {
                        chosen = Some(a);
                    }
                });
            }
            last_note(app, ui, d);
        });
    });
    if let Some(a) = chosen {
        app.midi.choose_velocity(&d.id, a);
        app.midi_devices_changed();
    }
}

/// Below [`velocity_row`] once the setting of a device that was matched by its name alone was
/// changed: is it the device that name's setting was kept for? Both are kept until the user says.
/// Returns the setting asked about.
fn velocity_doubt_row(app: &mut App, ui: &mut egui::Ui, d: &rawdawg_midi::MidiDeviceInfo) -> Option<KeptId> {
    let (id, saved) = app.midi.velocity_in_doubt(&d.id)?;
    let text = velocity_text(saved.adjust);
    ui.push_id(("velocity-doubt", id), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.add_space(ui.spacing().indent);
            ui.label(egui::RichText::new(format!("{text} was kept for a device of this name. Is this the same one?")).color(theme::WARNING))
                .on_hover_text("rawDAWg cannot tell two keyboards of one model apart here. Until you say, it keeps both settings, and asks which is which the next time");
            let r = ui.button("Yes, replace it").on_hover_text("Keep only the new setting");
            r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Same device as {text}, {}", d.name)));
            if r.clicked() {
                app.midi.forget_velocity(id);
                app.midi_devices_changed();
            }
            let r = ui.button("No, keep both").on_hover_text("This is another keyboard: each has its own setting");
            r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Another device than {text}, {}", d.name)));
            if r.clicked() {
                app.midi.keep_both_velocities(&d.id);
            }
        });
    });
    Some(id)
}

/// The velocity settings kept for devices that are not here, each with a way to drop it.
/// `asked`: those a device's row already asks about.
fn unused_velocities(app: &mut App, ui: &mut egui::Ui, asked: &[KeptId]) {
    let mut forget = None;
    for (id, saved) in app.midi.unused_velocities() {
        if asked.contains(&id) {
            continue;
        }
        tied_to(ui, ("velocity-unused", id), |ui| {
            ui.horizontal_wrapped(|ui| {
                let text = velocity_text(saved.adjust);
                let label = ui.label(egui::RichText::new(format!("Velocity kept for {}, not in use: {text}", saved.name)).color(theme::TEXT_SECONDARY));
                if let Some(port) = &saved.port {
                    label.on_hover_text(format!("Last connected at {port}"));
                }
                let r = ui.button("Forget").on_hover_text("For a device you no longer have");
                r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Forget velocity {text}, {}", saved.name)));
                if r.clicked() {
                    forget = Some(id);
                }
            });
        });
    }
    if let Some(id) = forget {
        app.midi.forget_velocity(id);
        app.midi_devices_changed();
    }
}

/// An enabled MIDI device's velocity setting and its last note (ADR 0023). A change applies from
/// the device's next note; the preferences are saved once the pointer is released
/// (`App::velocity_unsaved`), not on every frame of a drag, and also when the device went meanwhile.
fn velocity_row(app: &mut App, ui: &mut egui::Ui, d: &rawdawg_midi::MidiDeviceInfo) {
    /// The fixed velocity **Fixed** starts at.
    const FIXED_START: u8 = 100;
    let before = app.midi.velocity(&d.id);
    let mut after = before;
    ui.push_id("velocity", |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.add_space(ui.spacing().indent);
            ui.label("Velocity");
            let mut multiplier = before.multiplier();
            let slider = rawdawg_ui::params::slider(ui, &mut multiplier, VelocityAdjust::MIN_MULTIPLIER..=VelocityAdjust::MAX_MULTIPLIER);
            let r = ui
                .add_enabled(before.fixed().is_none(), slider.logarithmic(true).fixed_decimals(2).suffix("×"))
                .on_hover_text("Multiplies the velocity of every note this device plays (1.00× leaves it as it is): turn it up for a keyboard that plays too quietly")
                .on_disabled_hover_text("The fixed velocity replaces it");
            r.widget_info(|| egui::WidgetInfo::slider(before.fixed().is_none(), f64::from(before.multiplier()), format!("Velocity multiplier, {}", d.name)));
            if r.changed() {
                after = VelocityAdjust::new(multiplier, before.fixed());
            }
            let mut on = before.fixed().is_some();
            let r = ui.checkbox(&mut on, "Fixed").on_hover_text("Every note this device plays gets this velocity, however hard the key is pressed");
            r.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, format!("Fixed velocity, {}", d.name)));
            if r.changed() {
                after = VelocityAdjust::new(before.multiplier(), on.then_some(FIXED_START));
            }
            let mut fixed = before.fixed().unwrap_or(FIXED_START);
            let r = ui.add_enabled(before.fixed().is_some(), egui::DragValue::new(&mut fixed).range(1..=127));
            r.widget_info(|| egui::WidgetInfo {
                label: Some(format!("Fixed velocity value, {}", d.name)),
                ..egui::WidgetInfo::drag_value(before.fixed().is_some(), f64::from(fixed))
            });
            if r.changed() {
                after = VelocityAdjust::new(before.multiplier(), Some(fixed));
            }
            last_note(app, ui, d);
            let r = ui.add_enabled(!before.is_default(), egui::Button::new("Reset")).on_hover_text("Back to 1.00×, no fixed velocity");
            r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, !before.is_default(), format!("Reset velocity, {}", d.name)));
            if r.clicked() {
                after = VelocityAdjust::default();
            }
        });
    });
    if after != before {
        app.midi.set_velocity(&d.id, after);
        app.velocity_unsaved |= app.keep_midi_velocities();
    }
}

/// Widgets whose ids come from `what` they act on and not from their place, which `push_id` mixes
/// in: a press on one goes on with it wherever the list moves it, and with nothing once it is gone.
fn tied_to(ui: &mut egui::Ui, what: impl std::hash::Hash + std::fmt::Debug, add: impl FnOnce(&mut egui::Ui)) {
    ui.scope_builder(egui::UiBuilder::new().scope_id(egui::Id::unique(("settings", what))), add);
}

/// The MIDI input devices, each with a tick and its velocity setting, and the kept settings not in
/// use. The list changes under the pointer when a device comes or goes, and egui gives a click to
/// the widget that has the pressed one's id: whatever belongs to a device or a kept setting is
/// tied to that device's arrival or that setting. The scope around the list keeps the ids of what
/// follows it the same however long it is.
fn midi_devices(app: &mut App, ui: &mut egui::Ui) {
    ui.push_id("midi-devices", |ui| {
        let devices = app.midi.devices();
        if devices.is_empty() {
            ui.label(egui::RichText::new("No MIDI input devices found").color(theme::TEXT_SECONDARY));
        }
        let mut toggles: Vec<(&rawdawg_midi::MidiDeviceInfo, bool)> = Vec::new();
        let mut asked: Vec<KeptId> = Vec::new();
        for d in &devices {
            tied_to(ui, ("midi-device", &d.id, &d.name, app.midi.arrival(&d.id)), |ui| {
                ui.horizontal(|ui| {
                    let mut enabled = d.enabled;
                    if ui.checkbox(&mut enabled, &d.name).changed() {
                        toggles.push((d, enabled));
                    }
                    let state = if d.connected { "connected" } else { "disconnected" };
                    let color = if d.connected { theme::ACCENT } else { theme::WARNING };
                    ui.label(egui::RichText::new(state).color(color));
                    if d.enabled {
                        ui.label(
                            egui::RichText::new(format!("{} msgs{}", d.messages, if d.dropped > 0 { format!(", {} dropped", d.dropped) } else { String::new() }))
                                .color(theme::TEXT_SECONDARY),
                        );
                    }
                });
                // (one that is unplugged has its setting with those not in use, below)
                if d.enabled && d.connected {
                    let choices = app.midi.velocity_choices(&d.id);
                    if choices.is_empty() {
                        velocity_row(app, ui, d);
                        asked.extend(velocity_doubt_row(app, ui, d));
                    } else {
                        velocity_choice_row(app, ui, d, &choices);
                    }
                }
            });
        }
        unused_velocities(app, ui, &asked);
        if ui.button("Rescan MIDI").clicked() {
            app.midi.rescan();
            app.midi_devices_changed();
        }
        for (d, enabled) in toggles {
            let id = d.id.clone();
            if enabled {
                // (the device that was ticked, not whichever has its address by now)
                match app.midi.enable_named(&id, &d.name) {
                    Ok(()) => {
                        if !app.prefs.midi_enabled.contains(&id) {
                            app.prefs.midi_enabled.push(id);
                        }
                    }
                    Err(e) => {
                        app.status_line = format!("MIDI: {e}");
                        app.midi.rescan(); // list what is there now
                    }
                }
            } else {
                if let Some((source, releases)) = app.midi.disable(&id) {
                    app.end_midi_source(source, &releases);
                }
                app.prefs.midi_enabled.retain(|x| x != &id);
            }
            app.save_prefs();
            app.midi_devices_changed();
        }
    });
}

pub(crate) fn show(app: &mut App, ctx: &egui::Context) {
    let mut open = app.show_settings;
    egui::Window::new("Settings").id(egui::Id::unique("Settings")).open(&mut open).default_size([640.0, 840.0]).vscroll(true).resizable(true).collapsible(false).show(ctx, |ui| {
        ui.heading("Audio");
        let mut apply = false;
        let mut rescan = false;
        // ---- input (recording)
        egui::CollapsingHeader::new("Input (recording)").default_open(true).show(ui, |ui| {
            let mut changed = false;
            changed |= ui.checkbox(&mut app.prefs.input_enabled, "Open an input device").on_hover_text("Off by default; the input is opened at the output's sample rate").changed();
            ui.horizontal(|ui| {
                ui.label("Input device");
                let current = app.prefs.input_device_id.as_ref().and_then(|id| app.devices.find(id)).map(|d| d.name.clone()).unwrap_or_else(|| "System default".to_owned());
                egui::ComboBox::from_id_salt("input-device").selected_text(current).width(300.0).show_ui(ui, |ui| {
                    if ui.selectable_label(app.prefs.input_device_id.is_none(), "System default").clicked() {
                        app.prefs.input_device_id = None;
                        changed = true;
                    }
                    for d in app.devices.devices.iter().filter(|d| d.supports_input()) {
                        if ui.selectable_label(app.prefs.input_device_id.as_deref() == Some(d.id.as_str()), format!("{} [{}]", d.name, d.backend.label())).clicked() {
                            app.prefs.input_device_id = Some(d.id.clone());
                            changed = true;
                        }
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.label("Channels");
                use rawdawg_audio_io::capture::InputChannels;
                let max_ch = app
                    .prefs
                    .input_device_id
                    .as_ref()
                    .and_then(|id| app.devices.find(id))
                    .or_else(|| app.devices.default_input())
                    .and_then(|d| d.default_input_channels)
                    .unwrap_or(2)
                    .max(1);
                let label = match app.prefs.input_channels {
                    InputChannels::Mono(c) => format!("Mono: input {}", c + 1),
                    InputChannels::Stereo(l, r) => format!("Stereo: inputs {} + {}", l + 1, r + 1),
                };
                egui::ComboBox::from_id_salt("input-channels").selected_text(label).show_ui(ui, |ui| {
                    for c in 0..max_ch {
                        if ui.selectable_label(app.prefs.input_channels == InputChannels::Mono(c), format!("Mono: input {}", c + 1)).clicked() {
                            app.prefs.input_channels = InputChannels::Mono(c);
                            changed = true;
                        }
                    }
                    for c in (0..max_ch.saturating_sub(1)).step_by(2) {
                        if ui.selectable_label(app.prefs.input_channels == InputChannels::Stereo(c, c + 1), format!("Stereo: inputs {} + {}", c + 1, c + 2)).clicked() {
                            app.prefs.input_channels = InputChannels::Stereo(c, c + 1);
                            changed = true;
                        }
                    }
                });
            });
            ui.horizontal(|ui| {
                if ui
                    .checkbox(&mut app.prefs.monitor_input, "Monitor the input through the master")
                    .on_hover_text("Off by default. Do not combine with your interface's direct monitoring (doubling) and keep speakers away from the microphone (feedback)")
                    .changed()
                {
                    let target = app.prefs.monitor_input.then_some(app.project.mixer.channels.iter().position(|m| m.id == app.project.mixer.master_id).unwrap_or(0));
                    app.send(super::EngineCommand::SetMonitor(target));
                    app.save_prefs();
                }
                ui.label("Recording offset");
                if ui
                    .add(egui::DragValue::new(&mut app.prefs.record_offset_ms).range(-100.0..=100.0).speed(0.5).suffix(" ms"))
                    .on_hover_text("Positive moves recordings earlier; calibrate with a loopback (record the metronome and read the offset)")
                    .changed()
                {
                    app.save_prefs();
                }
                let take = app
                    .project
                    .clips
                    .iter()
                    .filter(|c| matches!(c.content, rawdawg_project::ClipContent::Audio { .. }))
                    .find(|c| app.playlist.selection.contains(&c.id))
                    .map(|c| c.id);
                if ui
                    .add_enabled(take.is_some(), egui::Button::new("Measure from the selected take"))
                    .on_hover_text("Record a few bars of the metronome through a loopback cable, select that take in the playlist, and measure where its clicks land")
                    .clicked()
                    && let Some(id) = take
                {
                    app.measure_take_latency(id);
                }
            });
            match &app.audio {
                super::AudioState::Running(s) => match (&s.input, &s.input_error) {
                    (Some(i), _) => {
                        let st = &i.stream.status;
                        let [l, r] = app.record.input_meter;
                        ui.label(
                            egui::RichText::new(format!(
                                "Input open: {} ({} ch) at {} Hz — level L {:.0} dB R {:.0} dB, reported latency {:.1} ms, dropped blocks {}",
                                i.stream.device_name,
                                i.stream.device_channels,
                                i.stream.sample_rate_hz,
                                20.0 * l.max(1e-5).log10(),
                                20.0 * r.max(1e-5).log10(),
                                st.input_latency_s.load() * 1000.0,
                                st.dropped_blocks.get()
                            ))
                            .color(theme::TEXT_SECONDARY),
                        );
                    }
                    (None, Some(e)) => {
                        ui.colored_label(theme::ERROR, e);
                    }
                    (None, None) => {
                        ui.label(egui::RichText::new("No input open (enable above, then Apply)").color(theme::TEXT_SECONDARY));
                    }
                },
                _ => {
                    ui.label(egui::RichText::new("Audio is off").color(theme::TEXT_SECONDARY));
                }
            }
            // remembered at once, opened by Apply: only Apply changes the running stream (an
            // input control used to reopen it with the output's unapplied draft, and save that)
            if changed {
                app.save_prefs();
            }
        });
        ui.separator();
        output_section(app, ui, &mut apply, &mut rescan);
        ui.separator();
        ui.heading("MIDI input");
        if !app.midi.is_available() {
            ui.label(egui::RichText::new(format!("MIDI backend unavailable: {}", app.midi.last_error().unwrap_or("unknown"))).color(theme::WARNING));
        }
        midi_devices(app, ui);
        ui.separator();
        ui.heading("Plugins");
        plugins_section(app, ui);
        ui.separator();
        ui.heading("Typing keyboard");
        ui.label("Lower row plays notes; the octave and velocity controls are in the toolbar.");
        ui.monospace(" S D   G H J   L ;      black keys");
        ui.monospace("Z X C V B N M , . /     white keys C D E F G A B C D E");
        ui.label(egui::RichText::new("Keys are ignored while a text field is focused or Ctrl/Alt is held; focus loss releases held notes.").color(theme::TEXT_SECONDARY));
        if rescan {
            app.rescan_audio_devices();
        }
        if apply {
            let req = app.settings.request();
            app.restart_audio(&req);
        }
    });
    app.show_settings = open;
}

/// Choose an audio system in Settings. One whose devices were not asked for at startup (ASIO:
/// listing loads every installed driver) is scanned now; if it has no device, nothing changes
/// and the status line says what to do.
fn choose_backend(app: &mut App, backend: AudioBackend) {
    if app.devices.unscanned.contains(&backend) {
        // a single-driver audio system cannot list its drivers while one of them is open (an
        // input on it, opened by its saved id without a scan): listing would find none, or
        // only the open one
        if app.single_driver_backends_in_use().contains(&backend) {
            app.status_line =
                format!("{0} drivers cannot be listed while a {0} device is open. Stop audio or switch the {0} input off, Apply, then choose {0} again.", backend.label());
            return;
        }
        app.devices = app.devices.with_scanned(backend);
    }
    if app.devices.first_output_of(backend).is_none() && app.devices.default_backend != Some(backend) {
        app.status_line = format!("No {0} driver found. Install your audio interface's own {0} driver, connect the interface, and choose {0} again.", backend.label());
        return;
    }
    app.settings.choose_backend(&app.devices, backend);
}

/// The output: audio system, device, sample rate and buffer; then what is actually running.
fn output_section(app: &mut App, ui: &mut egui::Ui, apply: &mut bool, rescan: &mut bool) {
    let backend = app.settings.backend(&app.devices);
    let backends = app.devices.selectable_backends();
    ui.horizontal(|ui| {
        ui.label("Audio system");
        // a saved device of an audio system that has no device here and is not part of this build
        let label = |b: AudioBackend| {
            if backends.contains(&b) || rawdawg_audio_io::compiled_backends().contains(&b) { b.label().to_owned() } else { format!("{} (not in this build)", b.label()) }
        };
        let text = backend.map_or_else(|| "None".to_owned(), label);
        if backends.len() > 1 || backend.is_some_and(|b| !backends.contains(&b)) {
            // the same interface appears once per audio system: choosing the system first keeps
            // its ASIO driver and its Windows device apart
            egui::ComboBox::from_id_salt("audio-backend").selected_text(text).show_ui(ui, |ui| {
                for b in &backends {
                    if ui.selectable_label(backend == Some(*b), b.label()).on_hover_text(b.hint()).clicked() && backend != Some(*b) {
                        choose_backend(app, *b);
                    }
                }
            });
        } else {
            ui.label(egui::RichText::new(text).color(theme::TEXT_SECONDARY));
        }
        if let Some(b) = backend {
            ui.add(egui::Label::new(egui::RichText::new(b.hint()).color(theme::TEXT_SECONDARY).small()).truncate()).on_hover_text(b.hint());
        }
    });
    ui.horizontal(|ui| {
        ui.label("Output device");
        let default_here = backend == app.devices.default_backend;
        let current_name = match &app.settings.device_id {
            Some(id) => app.devices.find(id).map_or_else(|| missing_device_label(id), |d| d.name.clone()),
            None => "System default".to_owned(),
        };
        egui::ComboBox::from_id_salt("audio-device").selected_text(current_name).width(300.0).show_ui(ui, |ui| {
            if default_here && ui.selectable_label(app.settings.device_id.is_none(), "System default").clicked() {
                app.settings.choose_device(&app.devices, None);
            }
            let ids: Vec<(String, String)> =
                app.devices.devices.iter().filter(|d| d.supports_output() && Some(d.backend) == backend).map(|d| (d.id.clone(), d.name.clone())).collect();
            for (id, name) in ids {
                if ui.selectable_label(app.settings.device_id.as_deref() == Some(id.as_str()), name).clicked() {
                    app.settings.choose_device(&app.devices, Some(id));
                }
            }
        });
        if ui.button("Rescan").on_hover_text("Look for audio devices again (ASIO drivers are listed again once audio is stopped)").clicked() {
            *rescan = true;
        }
    });
    let device = app.settings.device(&app.devices);
    let supported_rates: Vec<u32> = device.map(|d| d.supported_project_rates()).unwrap_or_else(|| SampleRate::SUPPORTED.to_vec());
    let range = device.map_or(BufferRange::Unknown, |d| d.output_buffer_range(app.settings.sample_rate));
    // the rate "Device default" opens at (a driver may report none while idle): unknown is
    // shown without milliseconds, never as 0.0 ms
    let rate_for_ms = app.settings.sample_rate.or(device.and_then(|d| d.default_output_rate()));
    ui.horizontal(|ui| {
        ui.label("Sample rate");
        let text = app.settings.sample_rate.map(|r| SampleRate(r).to_string()).unwrap_or_else(|| "Device default".to_owned());
        egui::ComboBox::from_id_salt("audio-rate").selected_text(text).show_ui(ui, |ui| {
            if ui.selectable_label(app.settings.sample_rate.is_none(), "Device default").clicked() {
                app.settings.sample_rate = None;
            }
            for r in SampleRate::SUPPORTED {
                let ok = supported_rates.contains(&r);
                let label = if ok { SampleRate(r).to_string() } else { format!("{} (not offered by device)", SampleRate(r)) };
                if ui.add_enabled(ok, egui::Button::selectable(app.settings.sample_rate == Some(r), label)).clicked() {
                    app.settings.sample_rate = Some(r);
                }
            }
        });
    });
    ui.horizontal(|ui| {
        ui.label("Buffer");
        let with_ms = |b: u32| match rate_for_ms {
            Some(r) => format!("{b} frames ({:.1} ms)", rawdawg_audio_io::buffer::frames_to_ms(b, r)),
            None => format!("{b} frames"),
        };
        // a size saved earlier that this device does not offer stays visible, marked, until changed
        let text = match app.settings.buffer {
            Some(b) if range.contains(b) => with_ms(b),
            Some(b) => format!("{b} frames (not offered by device)"),
            None => "Device default".to_owned(),
        };
        egui::ComboBox::from_id_salt("audio-buffer").selected_text(text).show_ui(ui, |ui| {
            if ui.selectable_label(app.settings.buffer.is_none(), "Device default").clicked() {
                app.settings.buffer = None;
            }
            // only sizes the chosen device offers
            for b in rawdawg_audio_io::buffer_choices(range, &rawdawg_types::limits::EngineLimits::PREFERRED_BLOCK_SIZES) {
                if ui.selectable_label(app.settings.buffer == Some(b), with_ms(b)).clicked() {
                    app.settings.buffer = Some(b);
                }
            }
        });
        if let BufferRange::Range { min, max } = range
            && min != max
        {
            ui.label(egui::RichText::new(format!("device offers {min}–{max} frames")).color(theme::TEXT_SECONDARY).small());
        }
    });
    if let Some(hint) = buffer_hint(backend, range, rate_for_ms) {
        ui.label(egui::RichText::new(hint).color(theme::TEXT_SECONDARY).small());
    }
    ui.horizontal(|ui| {
        if ui.button("Apply").on_hover_text("Reopen the audio device with these settings").clicked() {
            *apply = true;
        }
        match &app.audio {
            AudioState::Running(sys) => {
                let text = running_summary(&sys.stream.config, &sys.stream.status);
                ui.add(egui::Label::new(egui::RichText::new(&text).color(theme::TEXT_SECONDARY)).truncate()).on_hover_text(text);
            }
            AudioState::Failed(e) => {
                ui.label(egui::RichText::new(format!("Not running: {e}")).color(theme::ERROR));
            }
            AudioState::Disabled => {
                ui.label(egui::RichText::new("Audio off").color(theme::WARNING));
            }
        }
    });
    if let AudioState::Running(sys) = &app.audio {
        // a buffer that is not the requested one always says why, outside the details
        if let Some(note) = sys.note() {
            ui.label(egui::RichText::new(note).color(theme::WARNING));
        }
        let (config, status) = (&sys.stream.config, &sys.stream.status);
        egui::CollapsingHeader::new("Audio diagnostics").id_salt("audio-diagnostics").default_open(false).show(ui, |ui| {
            egui::Grid::new("audio-diagnostics-grid").num_columns(2).spacing([16.0, 2.0]).show(ui, |ui| {
                for (label, value) in diagnostics(config, status) {
                    ui.label(egui::RichText::new(label).color(theme::TEXT_SECONDARY));
                    ui.add(egui::Label::new(&value).truncate()).on_hover_text(&value);
                    ui.end_row();
                }
            });
            ui.horizontal(|ui| {
                if ui.small_button("Reset peaks").on_hover_text("Forget the longest callback, the peak load and the callback size range").clicked() {
                    status.reset_peaks();
                }
                ui.label(
                    egui::RichText::new("Buffer = audio per callback · callback time = how long rendering it took · output latency = from the callback to the converter")
                        .color(theme::TEXT_SECONDARY)
                        .small(),
                );
            });
        });
    }
}

/// Third-party plugin catalog: scan, search roots, timeout, quarantine, crash notice.
fn plugins_section(app: &mut App, ui: &mut egui::Ui) {
    let host = &mut app.plugin_host;
    if host.safe_mode {
        ui.label(egui::RichText::new("Safe mode: third-party plugins are listed but never loaded in this session (start without --safe-mode to use them).").color(theme::WARNING));
    }
    if let Some(prev) = host.previous_crash.clone() {
        ui.label(egui::RichText::new(format!("The previous session ended without a clean shutdown while these plugins were loaded: {}", prev.join(", "))).color(theme::WARNING));
        ui.label(
            egui::RichText::new("If rawDAWg crashed, a plugin is the likely cause: restart with --safe-mode to open the project without loading them.")
                .color(theme::TEXT_SECONDARY),
        );
        if ui.button("Dismiss").clicked() {
            host.acknowledge_previous_crash();
        }
    }
    ui.label(egui::RichText::new("Each module is examined in a separate process with a timeout; crashes and hangs are quarantined, not loaded. Plugins then run inside rawDAWg as native code (crash containment, not a sandbox).").color(theme::TEXT_SECONDARY).small());
    ui.horizontal(|ui| {
        let scanning = host.scanning();
        if ui
            .add_enabled(!scanning && !host.safe_mode, egui::Button::new("Scan plugin folders"))
            .on_hover_text("Standard CLAP locations, CLAP_PATH and the folders below")
            .clicked()
        {
            host.start_scan();
        }
        if let Some(job) = &host.scan {
            ui.spinner();
            ui.label(format!("scanning {}", job.current));
        } else if let Some(r) = &host.last_report {
            ui.label(
                egui::RichText::new(format!("last scan: {} candidates, {} scanned, {} quarantined, {} unchanged", r.candidates, r.scanned, r.quarantined, r.unchanged))
                    .color(theme::TEXT_SECONDARY),
            );
        }
        ui.label(format!("{} plugins in {} modules", host.catalog.plugins().count(), host.catalog.libraries.len()));
    });
    if let Some(e) = &host.last_error {
        ui.colored_label(theme::ERROR, e);
    }
    ui.horizontal(|ui| {
        ui.label("Per-plugin scan timeout (s)");
        let mut t = host.catalog.timeout_secs;
        if ui.add(egui::DragValue::new(&mut t).range(1..=120)).changed() {
            host.catalog.timeout_secs = t;
            host.save();
        }
    });
    ui.label("Extra plugin folders");
    let mut remove: Option<usize> = None;
    for (i, p) in host.catalog.user_paths.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.monospace(p.display().to_string());
            if ui.small_button("remove").clicked() {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        host.catalog.user_paths.remove(i);
        host.save();
    }
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(&mut app.settings.plugin_path_input).hint_text("/path/to/plugins").desired_width(320.0));
        if ui.button("Add folder").clicked() {
            let p = std::path::PathBuf::from(app.settings.plugin_path_input.trim());
            if p.is_dir() {
                if !host.catalog.user_paths.contains(&p) {
                    host.catalog.user_paths.push(p);
                    host.save();
                }
                app.settings.plugin_path_input.clear();
            } else {
                host.last_error = Some(format!("{} is not a folder", p.display()));
            }
        }
    });
    if !host.catalog.quarantine.is_empty() {
        ui.label(egui::RichText::new("Quarantined modules").strong());
        let mut retry: Option<std::path::PathBuf> = None;
        let mut forget: Option<std::path::PathBuf> = None;
        for q in &host.catalog.quarantine {
            ui.horizontal(|ui| {
                ui.monospace(q.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()).on_hover_text(q.path.display().to_string());
                if ui.small_button("retry").on_hover_text("Scan this module again on the next scan").clicked() {
                    retry = Some(q.path.clone());
                }
                if ui.small_button("remove").on_hover_text("Forget this module (it is scanned again only if you rescan after it changed)").clicked() {
                    forget = Some(q.path.clone());
                }
                let reason = q.reason.summary();
                ui.add(egui::Label::new(egui::RichText::new(&reason).color(theme::WARNING)).truncate()).on_hover_text(reason);
            });
        }
        if let Some(p) = retry {
            host.catalog.clear_quarantine(&p);
            host.save();
        }
        if let Some(p) = forget {
            host.catalog.remove(&p);
            host.save();
        }
    }
    let problems: Vec<(String, u32)> = app
        .other_mirrors
        .values_mut()
        .filter_map(|m| rawdawg_plugin_host::hosted_mut(m.as_mut()))
        .filter(|l| l.problem_count() > 0)
        .map(|l| (l.display_name().to_owned(), l.problem_count()))
        .collect();
    for (name, n) in problems {
        ui.colored_label(theme::WARNING, format!("{name}: {n} block(s) with processing errors or non-finite output were muted"));
    }
}
