//! CORE-09 (ADR 0018), T-ARP A17: a channel's arpeggiator in the project. It is stored only
//! when it exists, reopens with its settings, is refused when invalid, is created and removed
//! in one undo step, and takes its automation and MIDI mappings along when removed.

use rawdawg_project::persist::{load_project_dir, parse_project, project_to_json, save_project_dir};
use rawdawg_project::{AutomationCurve, AutomationMode, AutomationPoint, AutomationTarget, Command, History, Instance, Interpolation, MidiMapping, PluginFormat, Project};
use rawdawg_types::arp::{self, ArpSettings, Mode, Rate};
use rawdawg_types::units::Tick;
use rawdawg_types::{CurveId, InstanceId, MappingId, PointId};

fn arp_instance(s: ArpSettings) -> Instance {
    Instance::native(arp::TYPE_ID, serde_json::to_value(s).unwrap())
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("rawdawg-arp-{tag}-{}-{:?}", std::process::id(), std::thread::current().id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn a_channel_without_an_arpeggiator_is_stored_as_before() {
    let p = Project::new_default("plain", serde_json::json!({}));
    let json = String::from_utf8(project_to_json(&p)).unwrap();
    assert!(!json.contains("arpeggiator"), "no field for a channel without one");
    // a file written before the field existed reads back as no arpeggiator, and saves the same
    let back = parse_project(json.as_bytes()).unwrap();
    assert!(back.channels[0].arpeggiator.is_none());
    assert_eq!(project_to_json(&back), json.as_bytes(), "byte-identical");
}

#[test]
fn an_arpeggiator_reopens_with_its_settings() {
    let mut p = Project::new_default("arp", serde_json::json!({}));
    let s = ArpSettings { on: true, mode: Mode::AsPlayed, rate: Rate::EighthTriplet, octaves: 3, gate: 0.35, latch: true };
    p.channels[0].arpeggiator = Some(Box::new(arp_instance(s)));
    rawdawg_project::validate(&p).unwrap();
    let json = String::from_utf8(project_to_json(&p)).unwrap();
    assert!(json.contains(r#""mode": "as_played""#) && json.contains(r#""rate": "1/8T""#), "modes and rates are stored as words: {json}");
    let dir = temp_dir("reopen");
    save_project_dir(&dir, &p).unwrap();
    let back = load_project_dir(&dir).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(back.channels[0].arpeggiator, p.channels[0].arpeggiator);
    let read: ArpSettings = serde_json::from_value(back.channels[0].arpeggiator.as_ref().unwrap().state.clone()).unwrap();
    assert_eq!(read, s);
}

#[test]
fn an_invalid_arpeggiator_is_refused_with_the_channels_name() {
    let base = Project::new_default("bad", serde_json::json!({}));
    let state = |v: serde_json::Value| {
        let mut i = Instance::native(arp::TYPE_ID, v);
        i.display_name = "Arp".into();
        i
    };
    let mut other_type = state(serde_json::json!({}));
    other_type.type_id = rawdawg_types::TypeId::new("native.synth");
    let mut hosted = state(serde_json::json!({}));
    hosted.format = PluginFormat::Clap;
    let mut newer = state(serde_json::json!({}));
    newer.state_version = arp::STATE_VERSION + 1;
    let cases = [
        ("octaves 0", state(serde_json::json!({ "octaves": 0 }))),
        ("octaves 5", state(serde_json::json!({ "octaves": 5 }))),
        ("gate too short", state(serde_json::json!({ "gate": 0.01 }))),
        ("gate over 100 %", state(serde_json::json!({ "gate": 1.5 }))),
        ("unknown mode", state(serde_json::json!({ "mode": "sideways" }))),
        ("unknown rate", state(serde_json::json!({ "rate": "1/64" }))),
        ("not an object", state(serde_json::json!([1, 2]))),
        ("another type", other_type),
        ("hosted", hosted),
        ("a newer state", newer),
    ];
    for (what, inst) in cases {
        let mut p = base.clone();
        p.channels[0].name = "Lead".into();
        p.channels[0].arpeggiator = Some(Box::new(inst.clone()));
        let err = rawdawg_project::validate(&p).expect_err(what).to_string();
        assert!(err.contains("arpeggiator of channel Lead"), "{what}: {err}");
        // nor can a command put it there
        let mut q = base.clone();
        let ch = q.channels[0].id;
        assert!(History::new().apply(&mut q, Command::SetChannelArpeggiator { channel_id: ch, arpeggiator: Some(inst) }).is_err(), "{what}");
        assert!(q.channels[0].arpeggiator.is_none());
    }
    // an empty state is the defaults
    let mut p = base.clone();
    p.channels[0].arpeggiator = Some(Box::new(state(serde_json::Value::Null)));
    rawdawg_project::validate(&p).unwrap();
    // its id is one of the project's instance ids
    let mut p = base.clone();
    let mut dup = state(serde_json::json!({}));
    dup.id = p.channels[0].instrument.id;
    p.channels[0].arpeggiator = Some(Box::new(dup));
    assert!(rawdawg_project::validate(&p).is_err(), "an id another instance has");
}

#[test]
fn creating_an_arpeggiator_is_one_undo_step_and_removing_it_takes_its_automation_along() {
    let mut p = Project::new_default("undo", serde_json::json!({}));
    let ch = p.channels[0].id;
    let mut h = History::new();
    let inst = arp_instance(ArpSettings { on: true, ..ArpSettings::default() });
    let id = inst.id;
    h.apply(&mut p, Command::SetChannelArpeggiator { channel_id: ch, arpeggiator: Some(inst) }).unwrap();
    assert_eq!(p.instance(id).map(|i| i.type_id.as_str()), Some(arp::TYPE_ID), "an instance like any other: automation and MIDI learn find it");
    // its settings change through the instance state, refused when invalid
    let rate = serde_json::to_value(ArpSettings { on: true, rate: Rate::Eighth, ..ArpSettings::default() }).unwrap();
    h.apply(&mut p, Command::SetInstanceState { instance_id: id, state_version: 1, state: rate.clone() }).unwrap();
    assert_eq!(p.instance(id).unwrap().state, rate);
    assert!(h.apply(&mut p, Command::SetInstanceState { instance_id: id, state_version: 1, state: serde_json::json!({ "octaves": 9 }) }).is_err());
    assert_eq!(p.instance(id).unwrap().state, rate, "unchanged by the refused edit");
    // a curve and a mapping on it
    let target = AutomationTarget { instance_id: id, param_id: arp::P_RATE };
    let curve = AutomationCurve {
        id: CurveId::new(),
        name: "Rate".into(),
        target,
        points: vec![AutomationPoint { id: PointId::new(), tick: Tick(0), value: 0.5, interpolation: Interpolation::Step }],
        mode: AutomationMode::Read,
        disabled: false,
        pattern_id: None,
    };
    h.apply(&mut p, Command::AddAutomationCurve { curve: curve.clone() }).unwrap();
    let mapping = MidiMapping {
        id: MappingId::new(),
        device: None,
        channel: None,
        cc: 20,
        target: AutomationTarget { instance_id: id, param_id: arp::P_ON },
        min: 0.0,
        max: 1.0,
        invert: false,
    };
    h.apply(&mut p, Command::SetMidiMappings { mappings: vec![mapping.clone()] }).unwrap();
    rawdawg_project::validate(&p).unwrap();
    // removed: the curve is orphaned, the mapping dropped; one undo brings all back
    let before = p.clone();
    h.apply(&mut p, Command::SetChannelArpeggiator { channel_id: ch, arpeggiator: None }).unwrap();
    assert!(p.channels[0].arpeggiator.is_none());
    assert!(p.automation[0].disabled, "its curve is an orphan");
    assert!(p.midi_mappings.is_empty(), "its mapping goes");
    rawdawg_project::validate(&p).unwrap();
    h.undo(&mut p).unwrap();
    assert_eq!(p, before, "one undo step restores it with its curve and mapping");
    // deleting the channel orphans them too, and undo restores the channel with its arpeggiator
    h.apply(&mut p, Command::RemoveChannel { id: ch }).unwrap();
    assert!(p.automation[0].disabled && p.midi_mappings.is_empty());
    h.undo(&mut p).unwrap();
    assert_eq!(p, before);
    // a second arpeggiator cannot take an id the project has
    let mut taken = arp_instance(ArpSettings::default());
    taken.id = p.channels[0].instrument.id;
    assert!(h.apply(&mut p, Command::SetChannelArpeggiator { channel_id: ch, arpeggiator: Some(taken) }).is_err());
    // undo of the creation removes it
    while h.undo(&mut p).is_ok() {}
    assert!(p.channels[0].arpeggiator.is_none());
    assert!(p.instance(id).is_none());
    let _ = InstanceId::new();
}

#[test]
fn undoing_a_channel_deletion_brings_back_the_mappings_of_its_instrument_and_its_arpeggiator() {
    let mut p = Project::new_default("both", serde_json::json!({}));
    let ch = p.channels[0].id;
    let synth = p.channels[0].instrument.id;
    let mut h = History::new();
    let arp = arp_instance(ArpSettings::default());
    let arp_id = arp.id;
    h.apply(&mut p, Command::SetChannelArpeggiator { channel_id: ch, arpeggiator: Some(arp) }).unwrap();
    let map = |cc: u8, instance_id: InstanceId, param_id: u32| MidiMapping {
        id: MappingId::new(),
        device: None,
        channel: None,
        cc,
        target: AutomationTarget { instance_id, param_id },
        min: 0.0,
        max: 1.0,
        invert: false,
    };
    h.apply(&mut p, Command::SetMidiMappings { mappings: vec![map(74, synth, 7), map(20, arp_id, arp::P_ON)] }).unwrap();
    let before = p.clone();
    h.apply(&mut p, Command::RemoveChannel { id: ch }).unwrap();
    assert!(p.midi_mappings.is_empty());
    h.undo(&mut p).unwrap();
    assert_eq!(p.midi_mappings, before.midi_mappings, "both mappings come back");
    assert_eq!(p, before);
}

#[test]
fn a_written_out_step_keeps_its_mark_and_other_notes_save_as_before() {
    use rawdawg_project::Note;
    use rawdawg_types::NoteId;
    let mut p = Project::new_default("written", serde_json::json!({}));
    let plain = Note { id: NoteId::new(), tick: Tick(0), duration_ticks: Tick(120), pitch: 60, velocity: 0.8, channel: 0, arpeggiated: false };
    p.patterns[0].lanes[0].notes.push(plain);
    let json = String::from_utf8(project_to_json(&p)).unwrap();
    assert!(!json.contains("arpeggiated"), "a note as before: no field");
    p.patterns[0].lanes[0].notes.push(Note { id: NoteId::new(), tick: Tick(240), arpeggiated: true, ..plain });
    rawdawg_project::validate(&p).unwrap();
    let back = parse_project(&project_to_json(&p)).unwrap();
    assert_eq!(back.patterns[0].lanes[0].notes, p.patterns[0].lanes[0].notes, "the mark reopens");
    assert_eq!(back.patterns[0].lanes[0].notes.iter().filter(|n| n.arpeggiated).count(), 1);
}
