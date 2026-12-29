//! T-MIDI: SMF export/import round trip (note timing, tempo, meter, CC, pitch bend,
//! program), type 0 split, PPQ conversion, overlapping equal pitches, SMPTE rejection.

use rawdawg_project::smf::{SmfError, export_song, import};
use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, MeterPoint, Note, Pattern, Project, TempoPoint, Track};
use rawdawg_types::units::{PPQ, Tick, UsPerQuarter};
use rawdawg_types::{ClipId, ControllerEventId, NoteId, PatternId, TrackId};

fn song() -> Project {
    let mut p = Project::new_default("smf-song", serde_json::json!({}));
    let lane = &mut p.patterns[0].lanes[0];
    lane.notes.push(Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(480),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    });
    lane.notes.push(Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(960),
        duration_ticks: Tick(1920),
        pitch: 64,
        velocity: 0.5,
        channel: 0,
    });
    lane.notes.push(Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(960),
        duration_ticks: Tick(240),
        pitch: 64,
        velocity: 1.0,
        channel: 0,
    });
    lane.controllers.push(ControllerEvent { id: ControllerEventId::new(), tick: Tick(100), channel: 0, kind: ControllerKind::Cc { cc: 1, value: 64.0 / 127.0 } });
    lane.controllers.push(ControllerEvent { id: ControllerEventId::new(), tick: Tick(200), channel: 0, kind: ControllerKind::PitchBend { value: 0.5 } });
    p.tempo = vec![TempoPoint { tick: Tick::ZERO, us_per_quarter: UsPerQuarter(500_000) }, TempoPoint { tick: Tick(3840), us_per_quarter: UsPerQuarter(400_000) }];
    p.meter = vec![MeterPoint { tick: Tick::ZERO, numerator: 4, denominator: 4 }, MeterPoint { tick: Tick(3840), numerator: 3, denominator: 4 }];
    let tid = TrackId::new();
    p.tracks.push(Track { id: tid, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None });
    // the one-bar pattern looped over two bars
    p.clips.push(Clip {
        split_from: None,
        id: ClipId::new(),
        track_id: tid,
        start_tick: Tick(0),
        length_ticks: Tick(7680),
        muted: false,
        content: ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick::ZERO, looped: true },
    });
    p
}

#[test]
fn export_type1_then_import_preserves_timing_tempo_meter_and_controllers() {
    let p = song();
    let bytes = export_song(&p).unwrap();
    assert_eq!(&bytes[..4], b"MThd");
    let smf = midly::Smf::parse(&bytes).unwrap();
    assert_eq!(smf.header.format, midly::Format::Parallel);
    assert_eq!(smf.tracks.len(), 2, "conductor + one channel track");
    let imp = import(&bytes, "roundtrip").unwrap();
    assert_eq!(imp.tracks.len(), 1);
    let t = &imp.tracks[0];
    assert_eq!(t.name, p.channels[0].name);
    // 3 notes × 2 loop passes, ticks preserved at PPQ 960
    assert_eq!(t.notes.len(), 6, "{:?}", t.notes);
    let mut ticks: Vec<(i64, i64, u8)> = t.notes.iter().map(|n| (n.tick.0, n.duration_ticks.0, n.pitch)).collect();
    ticks.sort();
    assert_eq!(ticks[0], (0, 480, 60));
    assert!(ticks.contains(&(960, 1920, 64)) && ticks.contains(&(960, 240, 64)), "overlapping equal pitches both survive: {ticks:?}");
    assert!(ticks.contains(&(3840, 480, 60)) && ticks.contains(&(4800, 1920, 64)), "second loop pass: {ticks:?}");
    let v: Vec<f32> = t.notes.iter().filter(|n| n.pitch == 60).map(|n| n.velocity).collect();
    assert!(v.iter().all(|v| (v - 0.8).abs() < 1.0 / 127.0));
    assert_eq!(imp.tempo, p.tempo, "tempo map round-trips");
    assert_eq!(imp.meter, p.meter, "meter map round-trips");
    let cc: Vec<&ControllerEvent> = t.controllers.iter().filter(|c| matches!(c.kind, ControllerKind::Cc { cc: 1, .. })).collect();
    assert_eq!(cc.len(), 2);
    assert_eq!(cc[0].tick, Tick(100));
    let bend = t.controllers.iter().find(|c| matches!(c.kind, ControllerKind::PitchBend { .. })).unwrap();
    if let ControllerKind::PitchBend { value } = bend.kind {
        assert!((value - 0.5).abs() < 1.0 / 8192.0);
    }
    assert_eq!(imp.length_ticks, Tick(7680));
    assert!(imp.warnings.is_empty(), "{:?}", imp.warnings);
}

fn file(format: midly::Format, ppq: u16, tracks: Vec<Vec<(u32, midly::TrackEventKind<'static>)>>) -> Vec<u8> {
    use midly::num::u28;
    let mut smf = midly::Smf::new(midly::Header::new(format, midly::Timing::Metrical(midly::num::u15::new(ppq))));
    for t in tracks {
        let mut track: midly::Track = t.into_iter().map(|(d, kind)| midly::TrackEvent { delta: u28::new(d), kind }).collect();
        if track.last().is_none_or(|e| e.kind != END) {
            track.push(midly::TrackEvent { delta: u28::new(0), kind: END });
        }
        smf.tracks.push(track);
    }
    let mut out = Vec::new();
    smf.write_std(&mut out).unwrap();
    out
}

const END: midly::TrackEventKind<'static> = midly::TrackEventKind::Meta(midly::MetaMessage::EndOfTrack);

fn note_on(ch: u8, key: u8, vel: u8) -> midly::TrackEventKind<'static> {
    midly::TrackEventKind::Midi { channel: midly::num::u4::new(ch), message: midly::MidiMessage::NoteOn { key: midly::num::u7::new(key), vel: midly::num::u7::new(vel) } }
}
fn note_off(ch: u8, key: u8) -> midly::TrackEventKind<'static> {
    midly::TrackEventKind::Midi { channel: midly::num::u4::new(ch), message: midly::MidiMessage::NoteOff { key: midly::num::u7::new(key), vel: midly::num::u7::new(0) } }
}

#[test]
fn type0_splits_channels_scales_ppq_and_keeps_programs() {
    // PPQ 480: a quarter note is 480 ticks there, 960 here
    let bytes = file(
        midly::Format::SingleTrack,
        480,
        vec![vec![
            (0, midly::TrackEventKind::Meta(midly::MetaMessage::Tempo(midly::num::u24::new(600_000)))),
            (0, midly::TrackEventKind::Midi { channel: midly::num::u4::new(0), message: midly::MidiMessage::ProgramChange { program: midly::num::u7::new(33) } }),
            (0, note_on(0, 36, 100)),
            (0, note_on(9, 42, 90)),
            (240, note_off(9, 42)),
            (240, note_off(0, 36)),
            (480, note_on(0, 36, 100)),
            (480, note_on(0, 36, 0)),
        ]],
    );
    let imp = import(&bytes, "t0").unwrap();
    assert_eq!(imp.tracks.len(), 2, "one project track per MIDI channel");
    let bass = imp.tracks.iter().find(|t| t.midi_channel == Some(0)).unwrap();
    let drums = imp.tracks.iter().find(|t| t.midi_channel == Some(9)).unwrap();
    assert_eq!(bass.program, Some(33));
    assert_eq!(bass.notes[0].tick, Tick(0));
    assert_eq!(bass.notes[0].duration_ticks, Tick(960), "480 ticks at PPQ 480 = one quarter = 960 ticks");
    assert_eq!(bass.notes[1].tick, Tick(1920));
    assert_eq!(bass.notes[1].duration_ticks, Tick(960), "velocity-0 note-on ends the note");
    assert_eq!(drums.notes[0].duration_ticks, Tick(480));
    assert_eq!(imp.tempo[0].us_per_quarter, UsPerQuarter(600_000));
    assert_eq!(imp.length_ticks, Tick(PPQ * 4), "rounded up to a whole bar");
}

#[test]
fn notes_without_a_note_off_end_inside_the_imported_pattern() {
    // issue #112: they reached past the pattern's end, and the project could not be saved
    let ends = |bytes: &[u8]| {
        let imp = import(bytes, "open").unwrap();
        let mut p = Project::new_default("m", serde_json::json!({}));
        let lane = rawdawg_project::Lane { channel_id: p.channels[0].id, notes: imp.tracks[0].notes.clone(), controllers: vec![] };
        let pattern = Pattern { id: PatternId::new(), name: "midi".into(), color: None, length_ticks: imp.length_ticks, steps: 16, step_ticks: Tick(PPQ / 4), lanes: vec![lane] };
        p.patterns.push(pattern);
        rawdawg_project::validate(&p).unwrap();
        (imp.length_ticks.0, imp.tracks[0].notes.iter().map(|n| (n.pitch, n.tick.0, n.end_tick().0)).collect::<Vec<_>>())
    };
    // a drum track of note-ons only, three bars long: a hit lasts to the next one on its key
    let mut hits = vec![(0, note_on(9, 36, 100)), (0, note_on(9, 42, 100))];
    hits.extend((1..12).map(|_| (960, note_on(9, 36, 100))));
    let (length, notes) = ends(&file(midly::Format::Parallel, 960, vec![hits]));
    assert_eq!(length, 3 * 3840);
    assert_eq!(notes.len(), 13);
    assert_eq!(notes[..3], [(36, 0, 960), (42, 0, 10_560), (36, 960, 1920)]);
    assert_eq!(notes[12], (36, 10_560, 10_800));
    // the last note of a song lost its note-off just before the bar's end: it ends with the file
    let (length, notes) = ends(&file(midly::Format::Parallel, 960, vec![vec![(0, note_on(0, 60, 100)), (3788, note_on(0, 64, 100)), (52, note_off(0, 60))]]));
    assert_eq!((length, notes[1]), (3840, (64, 3788, 3840)));
    // the file goes on after its last note, to an End Of Track (one bar, PPQ 480), its own or that
    // of a longer track (three bars): that is where the note ends
    let one = || vec![(0, note_on(0, 60, 100)), (1920, END)];
    assert_eq!(ends(&file(midly::Format::Parallel, 480, vec![one()])), (3840, vec![(60, 0, 3840)]));
    assert_eq!(ends(&file(midly::Format::SingleTrack, 480, vec![one()])), (3840, vec![(60, 0, 3840)]));
    assert_eq!(ends(&file(midly::Format::Parallel, 480, vec![one(), vec![(5760, END)]])), (11_520, vec![(60, 0, 11_520)]));
    // struck together, they end together; one struck where the file ends is still heard
    let hits = vec![(0, note_on(0, 60, 100)), (0, note_on(0, 60, 90)), (960, note_on(0, 60, 80)), (0, note_on(0, 60, 70))];
    assert_eq!(ends(&file(midly::Format::Parallel, 960, vec![hits])).1, [(60, 0, 960), (60, 0, 960), (60, 960, 1200), (60, 960, 1200)]);
}

#[test]
fn a_file_longer_than_a_project_can_be_is_refused() {
    use rawdawg_project::smf::SmfError;
    use rawdawg_project::validate::MAX_TICK;
    // one quarter note a tick: each step is as long as the format allows
    const STEP: u32 = (1 << 28) - 1;
    let text = || midly::TrackEventKind::Meta(midly::MetaMessage::Marker(b"x"));
    let bend = || midly::TrackEventKind::Midi { channel: midly::num::u4::new(0), message: midly::MidiMessage::PitchBend { bend: midly::PitchBend::from_int(100) } };
    let tempo = || midly::TrackEventKind::Meta(midly::MetaMessage::Tempo(midly::num::u24::new(400_000)));
    let meter = || midly::TrackEventKind::Meta(midly::MetaMessage::TimeSignature(3, 2, 24, 8));
    let far = |last: midly::TrackEventKind<'static>, open: bool| {
        let mut track = vec![(0, note_on(0, 60, 100))];
        if !open {
            track.push((1, note_off(0, 60)));
        }
        track.extend((0..4).map(|_| (STEP, text())));
        track.push((STEP, last));
        import(&file(midly::Format::Parallel, 1, vec![track]), "far")
    };
    // an unfinished note would last to there; a tempo, a meter or a bend would lie there
    for (what, last, open) in [("a note", text(), true), ("a note-off", note_off(0, 60), true), ("a tempo", tempo(), false), ("a meter", meter(), false), ("a bend", bend(), false)]
    {
        assert!(matches!(far(last, open), Err(SmfError::TooLong)), "{what}");
    }
    // text alone puts nothing into the project
    assert_eq!(far(text(), false).unwrap().length_ticks, Tick(4 * PPQ));
    // the limit itself is in reach, in whole bars: the last bar that fits, and the one after it
    let bars = MAX_TICK / (4 * PPQ);
    for (bar, fits) in [(bars, true), (bars + 1, false)] {
        let mut left = u32::try_from(bar * 4).unwrap();
        let mut track = vec![(0, note_on(0, 60, 100))];
        while left > STEP {
            track.push((STEP, text()));
            left -= STEP;
        }
        track.push((left, note_off(0, 60)));
        let imp = import(&file(midly::Format::Parallel, 1, vec![track]), "limit");
        assert_eq!(imp.as_ref().map(|i| i.length_ticks.0 <= MAX_TICK).unwrap_or(false), fits, "{bar} bars: {imp:?}");
    }
}

#[test]
fn a_file_of_note_ons_on_one_tick_imports_in_one_pass() {
    // looking ahead for each of them would compare each with all that follow: 31 billion times
    const NOTES: usize = 250_000;
    let bytes = file(midly::Format::Parallel, 960, vec![vec![(0, note_on(0, 60, 100)); NOTES]]);
    let started = std::time::Instant::now();
    let imp = import(&bytes, "chord").unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(3), "{:?}", started.elapsed());
    assert_eq!((imp.tracks[0].notes.len(), imp.warnings.len()), (NOTES, 1), "one warning says how many");
}

#[test]
fn a_pattern_with_a_note_past_its_end_is_refused() {
    let mut p = Project::new_default("m", serde_json::json!({}));
    let bytes = file(midly::Format::Parallel, 960, vec![vec![(0, note_on(0, 60, 100)), (4000, note_off(0, 60))]]);
    let imp = import(&bytes, "x").unwrap();
    let lane = rawdawg_project::Lane { channel_id: p.channels[0].id, notes: imp.tracks[0].notes.clone(), controllers: vec![] };
    let pattern = Pattern { id: PatternId::new(), name: "x".into(), color: None, length_ticks: Tick(3840), steps: 16, step_ticks: Tick(PPQ / 4), lanes: vec![lane] };
    let before = p.clone();
    assert!(rawdawg_project::Command::AddPattern { pattern: pattern.clone() }.apply(&mut p).is_err());
    assert_eq!(p, before);
    rawdawg_project::Command::AddPattern { pattern: Pattern { length_ticks: Tick(7680), ..pattern } }.apply(&mut p).unwrap();
}

#[test]
fn smpte_timing_is_rejected_and_odd_meter_positions_are_snapped_with_warnings() {
    let mut smf = midly::Smf::new(midly::Header::new(midly::Format::SingleTrack, midly::Timing::Timecode(midly::Fps::Fps25, 40)));
    smf.tracks.push(vec![midly::TrackEvent { delta: midly::num::u28::new(0), kind: midly::TrackEventKind::Meta(midly::MetaMessage::EndOfTrack) }]);
    let mut out = Vec::new();
    smf.write_std(&mut out).unwrap();
    assert!(matches!(import(&out, "smpte"), Err(SmfError::SmpteTiming)));
    assert!(matches!(import(b"not midi", "x"), Err(SmfError::Parse(_))));
    // a 3/4 change mid-bar moves to the bar start, with a warning; a late first tempo gets a default at 0
    let bytes = file(
        midly::Format::Parallel,
        960,
        vec![
            vec![
                (1000, midly::TrackEventKind::Meta(midly::MetaMessage::Tempo(midly::num::u24::new(450_000)))),
                (3000, midly::TrackEventKind::Meta(midly::MetaMessage::TimeSignature(3, 2, 24, 8))),
            ],
            vec![(0, note_on(0, 60, 80)), (9600, note_off(0, 60))],
        ],
    );
    let imp = import(&bytes, "warn").unwrap();
    assert_eq!(imp.tempo[0], TempoPoint { tick: Tick::ZERO, us_per_quarter: UsPerQuarter::DEFAULT });
    assert_eq!(imp.tempo[1], TempoPoint { tick: Tick(1000), us_per_quarter: UsPerQuarter(450_000) });
    assert_eq!(imp.meter.len(), 2);
    assert_eq!(imp.meter[1], MeterPoint { tick: Tick(3840), numerator: 3, denominator: 4 }, "snapped to bar 2");
    assert!(imp.warnings.iter().any(|w| w.contains("moved to the bar start")));
    assert!(imp.warnings.iter().any(|w| w.contains("120 BPM assumed")));
    assert_eq!(imp.tracks[0].notes[0].duration_ticks, Tick(9600));
}

#[test]
fn a_pattern_exports_on_its_own_even_when_the_playlist_is_empty() {
    use rawdawg_project::smf::{export_pattern, pattern_note_count, song_note_count};
    let mut p = song();
    p.clips.clear();
    let pid = p.patterns[0].id;
    // nothing is arranged: the song has no notes, the pattern has three
    assert_eq!(song_note_count(&p), 0);
    assert_eq!(pattern_note_count(&p, pid), 3);
    let back = import(&export_pattern(&p, pid).unwrap(), "pat").unwrap();
    let notes: Vec<(i64, u8)> = back.tracks.iter().flat_map(|t| t.notes.iter().map(|n| (n.tick.0, n.pitch))).collect();
    assert_eq!(notes.len(), 3, "every note of the pattern: {notes:?}");
    assert!(notes.contains(&(0, 60)) && notes.contains(&(960, 64)));
    // the pattern plays at the song's starting tempo and meter (the later change is not part of it)
    assert_eq!(back.tempo.len(), 1);
    assert_eq!(back.tempo[0].us_per_quarter, UsPerQuarter(500_000));
    assert_eq!(back.meter.len(), 1);
    assert!(back.tracks.iter().flat_map(|t| &t.controllers).count() >= 2, "its controllers too");
}

#[test]
fn a_range_exports_only_what_starts_inside_it_from_tick_zero_at_the_tempo_in_force() {
    use rawdawg_project::smf::{range_view, song_notes};
    let p = song();
    // the second bar only (the loop repeats the pattern there): its notes from 0, 400 000 µs, 3/4
    let view = range_view(&p, 3840, 7680);
    let mut notes: Vec<(i64, u8)> = song_notes(&view).into_iter().map(|(_, n)| (n.tick.0, n.pitch)).collect();
    notes.sort();
    assert_eq!(notes, vec![(0, 60), (960, 64), (960, 64)], "the bar's notes, shifted to the start");
    assert_eq!(view.tempo.len(), 1);
    assert_eq!((view.tempo[0].tick.0, view.tempo[0].us_per_quarter.0), (0, 400_000));
    assert_eq!((view.meter[0].tick.0, view.meter[0].numerator), (0, 3));
    // a range starting mid-note leaves that note out; the rest of the bar is in
    let mid = range_view(&p, 480, 3840);
    let notes: Vec<i64> = song_notes(&mid).into_iter().map(|(_, n)| n.tick.0).collect();
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes.iter().all(|t| *t == 480), "{notes:?}");
    // it still exports as a file
    assert!(export_song(&view).is_ok());
}

#[test]
fn all_notes_off_in_a_file_ends_the_notes_of_its_channel() {
    // MIDI 1.0: All Notes Off (CC 123) is a note off for each note sounding on its channel.
    // Imported, the notes ran on to their own note-offs. Channel 0 and 1 hold a note each,
    // CC 123 on channel 0 a quarter later, both note-offs a quarter after that
    let cc123 = midly::TrackEventKind::Midi {
        channel: midly::num::u4::new(0),
        message: midly::MidiMessage::Controller { controller: midly::num::u7::new(123), value: midly::num::u7::new(0) },
    };
    let bytes = file(
        midly::Format::SingleTrack,
        960,
        vec![vec![(0, note_on(0, 60, 100)), (0, note_on(0, 62, 100)), (0, note_on(1, 64, 100)), (960, cc123), (960, note_off(0, 60)), (0, note_off(1, 64))]],
    );
    let imp = import(&bytes, "ano").unwrap();
    let ch0 = imp.tracks.iter().find(|t| t.midi_channel == Some(0)).unwrap();
    let ch1 = imp.tracks.iter().find(|t| t.midi_channel == Some(1)).unwrap();
    assert_eq!(
        ch0.notes.iter().map(|n| (n.pitch, n.duration_ticks)).collect::<Vec<_>>(),
        vec![(60, Tick(960)), (62, Tick(960))],
        "ended by CC 123, the late note-off finds nothing"
    );
    assert_eq!(ch1.notes.iter().map(|n| (n.pitch, n.duration_ticks)).collect::<Vec<_>>(), vec![(64, Tick(1920))], "another channel's note plays to its note-off");
    assert!(matches!(ch0.controllers[..], [ControllerEvent { kind: ControllerKind::Cc { cc: 123, .. }, .. }]), "the message is kept");
    assert!(imp.warnings.is_empty(), "{:?}", imp.warnings);
    // a note listed before a CC 123 on the same tick starts after it, as playback has it: the
    // CC 123 does not end it
    let bytes = file(midly::Format::SingleTrack, 960, vec![vec![(0, note_on(0, 60, 100)), (960, note_on(0, 62, 100)), (0, cc123), (960, note_off(0, 62)), (0, note_off(0, 60))]]);
    let imp = import(&bytes, "same tick").unwrap();
    let mut got: Vec<_> = imp.tracks[0].notes.iter().map(|n| (n.pitch, n.tick, n.duration_ticks)).collect();
    got.sort();
    assert_eq!(got, vec![(60, Tick(0), Tick(960)), (62, Tick(960), Tick(960))]);
}

#[test]
fn a_note_across_a_split_ends_in_the_midi_export_where_song_playback_ends_it() {
    // review 6426295402: a note from tick 0 to 960 in a clip over the bar, split at 480. Song
    // playback plays it to 960 (the right half carries it on); the song's MIDI export, and the
    // loop range's (0 to 1920), write one note to 960, no second attack. Two clips placed to
    // meet there (no split) end it at 480, as playback does
    use rawdawg_project::smf::range_view;
    let mut p = Project::new_default("split", serde_json::json!({}));
    p.patterns[0].lanes[0].notes = vec![Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(960),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    }];
    let track = Track { id: TrackId::new(), name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None };
    let content = |offset: i64| ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(offset), looped: false };
    let left = Clip { split_from: None, id: ClipId::new(), track_id: track.id, start_tick: Tick(0), length_ticks: Tick(480), muted: false, content: content(0) };
    let right = Clip { split_from: Some(left.id), id: ClipId::new(), start_tick: Tick(480), length_ticks: Tick(3360), content: content(480), ..left.clone() };
    p.tracks.push(track);
    p.clips = vec![left, right];
    rawdawg_project::validate(&p).unwrap();
    let notes = |bytes: Vec<u8>| -> Vec<(i64, i64)> { import(&bytes, "x").unwrap().tracks.iter().flat_map(|t| t.notes.iter().map(|n| (n.tick.0, n.duration_ticks.0))).collect() };
    assert_eq!(notes(export_song(&p).unwrap()), [(0, 960)], "the song");
    assert_eq!(notes(export_song(&range_view(&p, 0, 1920)).unwrap()), [(0, 960)], "the loop range");
    let mut placed = p.clone();
    placed.clips[1].split_from = None;
    assert_eq!(notes(export_song(&placed).unwrap()), [(0, 480)], "two clips placed to meet");
}


#[test]
fn midi_export_restores_controllers_at_a_clip_or_range_entry_but_not_a_split_seam() {
    use midly::{MidiMessage, TrackEventKind};
    use rawdawg_project::smf::{export_song, range_view};

    let mut p = song();
    let lane = &mut p.patterns[0].lanes[0];
    lane.notes = vec![Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: NoteId::new(),
        tick: Tick(960),
        duration_ticks: Tick(480),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    }];
    lane.controllers = vec![
        ControllerEvent { id: ControllerEventId::new(), tick: Tick(100), channel: 0, kind: ControllerKind::Cc { cc: 64, value: 1.0 } },
        ControllerEvent { id: ControllerEventId::new(), tick: Tick(200), channel: 0, kind: ControllerKind::PitchBend { value: 0.5 } },
        ControllerEvent { id: ControllerEventId::new(), tick: Tick(300), channel: 0, kind: ControllerKind::Cc { cc: 11, value: 0.75 } },
    ];

    let start_events = |bytes: &[u8]| {
        let smf = midly::Smf::parse(bytes).unwrap();
        let mut tick = 0u64;
        let mut messages = Vec::new();
        for event in &smf.tracks[1] {
            tick += u64::from(event.delta.as_int());
            if tick == 0 {
                if let TrackEventKind::Midi { message, .. } = &event.kind {
                    messages.push(message.clone());
                }
            }
        }
        messages
    };
    let assert_entry_state = |bytes: &[u8]| {
        let messages = start_events(bytes);
        let cc64 = messages.iter().position(|m| matches!(m, MidiMessage::Controller { controller, value } if controller.as_int() == 64 && value.as_int() == 127)).expect("held sustain at clip entry");
        let bend = messages.iter().position(|m| matches!(m, MidiMessage::PitchBend { .. })).expect("pitch bend at clip entry");
        let expression = messages.iter().position(|m| matches!(m, MidiMessage::Controller { controller, value } if controller.as_int() == 11 && value.as_int() == 95)).expect("expression at clip entry");
        let note = messages.iter().position(|m| matches!(m, MidiMessage::NoteOn { .. })).expect("note at clip entry");
        assert!(cc64 < note && bend < note && expression < note, "controller state must precede the first note: {messages:?}");
    };

    p.clips[0].length_ticks = Tick(2880);
    p.clips[0].content = ClipContent::Pattern { pattern_id: p.patterns[0].id, source_offset_ticks: Tick(960), looped: false };
    assert_entry_state(&export_song(&p).unwrap());

    let mut loop_song = p.clone();
    loop_song.clips[0].length_ticks = Tick(3840);
    loop_song.clips[0].content = ClipContent::Pattern { pattern_id: loop_song.patterns[0].id, source_offset_ticks: Tick::ZERO, looped: true };
    assert_entry_state(&export_song(&range_view(&loop_song, 960, 1920)).unwrap());

    let mut split_song = loop_song;
    let left = Clip { length_ticks: Tick(960), content: ClipContent::Pattern { pattern_id: split_song.patterns[0].id, source_offset_ticks: Tick::ZERO, looped: false }, ..split_song.clips[0].clone() };
    let right = Clip { id: ClipId::new(), split_from: Some(left.id), start_tick: Tick(960), length_ticks: Tick(2880), content: ClipContent::Pattern { pattern_id: split_song.patterns[0].id, source_offset_ticks: Tick(960), looped: false }, ..left.clone() };
    split_song.clips = vec![left, right];
    let split_bytes = export_song(&split_song).unwrap();
    let smf = midly::Smf::parse(&split_bytes).unwrap();
    let count = smf.tracks[1].iter().filter(|event| matches!(event.kind, TrackEventKind::Midi { message: MidiMessage::Controller { controller, .. }, .. } if controller.as_int() == 64)).count();
    assert_eq!(count, 1, "a split continuation must not replay the pre-seam controller state");
}
