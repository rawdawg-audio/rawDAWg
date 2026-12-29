//! Standard MIDI File import (type 0/1) and export (type 1) — IO-05/IO-06.
//!
//! Import keeps tempo, meter, channel/program and supported controller data (CC, pitch
//! bend, channel pressure); PPQ is converted to the project's 960; SMPTE timing is
//! rejected with an actionable error; overlapping equal pitches pair first-on/first-off.
//! Export writes the song arrangement (pattern clips expanded, looped clips unrolled) as
//! one conductor track plus one track per channel at PPQ 960.

use crate::model::*;
use crate::arrangement::{entry_state, SplitLinks};
use midly::num::{u4, u7, u15, u24, u28};
use midly::{Format, Header, MetaMessage, MidiMessage, Smf, Timing, TrackEvent, TrackEventKind};
use rawdawg_types::units::{PPQ, Tick, UsPerQuarter};
use rawdawg_types::{ControllerEventId, NoteId};
use std::collections::VecDeque;

#[derive(Debug, thiserror::Error)]
pub enum SmfError {
    #[error("not a Standard MIDI File: {0}")]
    Parse(String),
    #[error("SMPTE (timecode) timing is not supported; re-export the file with metrical (PPQ) timing")]
    SmpteTiming,
    #[error("the file has no note events")]
    Empty,
    #[error("the file is too long: its events reach past what a project can hold (about 18 years at 120 BPM)")]
    TooLong,
    #[error("could not write MIDI: {0}")]
    Write(String),
}

/// One imported track: notes and controllers in project ticks (PPQ 960).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImportedTrack {
    pub name: String,
    pub midi_channel: Option<u8>,
    pub program: Option<u8>,
    pub notes: Vec<Note>,
    pub controllers: Vec<ControllerEvent>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MidiImport {
    pub name: String,
    pub tempo: Vec<TempoPoint>,
    pub meter: Vec<MeterPoint>,
    pub tracks: Vec<ImportedTrack>,
    /// Whole bars covering every event.
    pub length_ticks: Tick,
    pub warnings: Vec<String>,
}

fn scale_tick(t: u64, ppq: u64) -> i64 {
    ((t as i128 * PPQ as i128 + (ppq as i128 / 2)) / ppq as i128) as i64
}

/// Parse an SMF. Type 0 files are split into one track per MIDI channel.
pub fn import(bytes: &[u8], name: &str) -> Result<MidiImport, SmfError> {
    // SMPTE timing is unsupported; reject it before the parser sees the division word
    // (midly 0.5.3 negates the frame-rate byte and overflows on 0x80 — found by fuzzing).
    if bytes.len() >= 14 && bytes.starts_with(b"MThd") && bytes[12] & 0x80 != 0 {
        return Err(SmfError::SmpteTiming);
    }
    // the parser is third-party code on untrusted input: contain any other panic as an error
    let smf = match std::panic::catch_unwind(|| Smf::parse(bytes)) {
        Ok(r) => r.map_err(|e| SmfError::Parse(e.to_string()))?,
        Err(_) => return Err(SmfError::Parse("the MIDI parser failed on malformed data".into())),
    };
    let ppq = match smf.header.timing {
        Timing::Metrical(p) => u64::from(p.as_int()).max(1),
        Timing::Timecode(..) => return Err(SmfError::SmpteTiming),
    };
    let mut warnings = Vec::new();
    let mut tempo: Vec<TempoPoint> = Vec::new();
    let mut meter_raw: Vec<(i64, u8, u8)> = Vec::new();
    // per source track: absolute-tick events
    struct Raw {
        name: String,
        events: Vec<(i64, u8, MidiMessage)>,
        program: Option<u8>,
    }
    let mut raws: Vec<Raw> = Vec::new();
    let mut sysex = 0usize;
    // where the file ends: its last event of any kind, the End Of Track of its longest track included
    let mut file_end = 0i64;
    for (ti, track) in smf.tracks.iter().enumerate() {
        let mut abs = 0u64;
        let mut raw = Raw { name: String::new(), events: Vec::new(), program: None };
        for ev in track {
            abs += u64::from(ev.delta.as_int());
            let tick = scale_tick(abs, ppq);
            file_end = file_end.max(tick);
            match &ev.kind {
                TrackEventKind::Midi { channel, message } => {
                    if let MidiMessage::ProgramChange { program } = message
                        && raw.program.is_none()
                    {
                        raw.program = Some(program.as_int());
                    }
                    raw.events.push((tick, channel.as_int(), *message));
                }
                TrackEventKind::Meta(MetaMessage::Tempo(us)) => {
                    let us = us.as_int().max(1);
                    if let Some(last) = tempo.last_mut()
                        && last.tick.0 == tick
                    {
                        last.us_per_quarter = UsPerQuarter(us);
                    } else {
                        tempo.push(TempoPoint { tick: Tick(tick), us_per_quarter: UsPerQuarter(us) });
                    }
                }
                TrackEventKind::Meta(MetaMessage::TimeSignature(n, d, _, _)) => meter_raw.push((tick, (*n).max(1), 1u8 << (*d).min(5))),
                TrackEventKind::Meta(MetaMessage::TrackName(b)) => raw.name = String::from_utf8_lossy(b).trim().to_owned(),
                TrackEventKind::SysEx(_) | TrackEventKind::Escape(_) => sysex += 1,
                _ => {}
            }
        }
        if raw.name.is_empty() {
            raw.name = format!("Track {}", ti + 1);
        }
        raws.push(raw);
    }
    if sysex > 0 {
        warnings.push(format!("{sysex} SysEx/escape events ignored"));
    }
    // tempo map: a point at tick 0 is required (default 120 BPM when the file starts later)
    tempo.sort_by_key(|t| t.tick.0);
    if tempo.first().is_none_or(|t| t.tick.0 != 0) {
        tempo.insert(0, TempoPoint { tick: Tick::ZERO, us_per_quarter: UsPerQuarter::DEFAULT });
        if tempo.len() > 1 {
            warnings.push("no tempo at the start: 120 BPM assumed until the first tempo change".into());
        }
    }
    tempo.dedup_by_key(|t| t.tick.0);
    // meter map: changes land on bar boundaries (snapped back with a warning otherwise)
    meter_raw.sort_by_key(|m| m.0);
    let mut meter: Vec<MeterPoint> = vec![MeterPoint { tick: Tick::ZERO, numerator: 4, denominator: 4 }];
    for (tick, n, d) in meter_raw {
        if tick == 0 {
            meter[0] = MeterPoint { tick: Tick::ZERO, numerator: n, denominator: d };
            continue;
        }
        let last = *meter.last().unwrap();
        let bar = i64::from(last.numerator) * (4 * PPQ / i64::from(last.denominator));
        let bars = (tick - last.tick.0) / bar.max(1);
        let snapped = last.tick.0 + bars * bar;
        if snapped != tick {
            warnings.push(format!("time signature {n}/{d} at tick {tick} moved to the bar start at {snapped}"));
        }
        if snapped <= last.tick.0 {
            *meter.last_mut().unwrap() = MeterPoint { tick: last.tick, numerator: n, denominator: d };
        } else {
            meter.push(MeterPoint { tick: Tick(snapped), numerator: n, denominator: d });
        }
    }
    // type 0: split by MIDI channel; otherwise one project track per SMF track
    let mut split: Vec<Raw> = Vec::new();
    if smf.header.format == Format::SingleTrack {
        for raw in raws {
            let mut by_ch: Vec<Option<Raw>> = (0..16).map(|_| None).collect();
            for (tick, ch, msg) in raw.events {
                let slot = by_ch[ch as usize].get_or_insert_with(|| Raw { name: format!("{} ch {}", raw.name, ch + 1), events: Vec::new(), program: None });
                if let MidiMessage::ProgramChange { program } = msg
                    && slot.program.is_none()
                {
                    slot.program = Some(program.as_int());
                }
                slot.events.push((tick, ch, msg));
            }
            split.extend(by_ch.into_iter().flatten());
        }
    } else {
        split = raws;
    }
    let mut tracks = Vec::new();
    let mut end_tick = 0i64;
    let mut unfinished = 0usize;
    for raw in split {
        let mut notes: Vec<Note> = Vec::new();
        let mut controllers = Vec::new();
        // first-on / first-off pairing per (channel, key)
        let mut open: Vec<VecDeque<(i64, f32)>> = (0..16 * 128).map(|_| VecDeque::new()).collect();
        let mut midi_channel = None;
        for (tick, ch, msg) in &raw.events {
            midi_channel.get_or_insert(*ch);
            match msg {
                MidiMessage::NoteOn { key, vel } if vel.as_int() > 0 => open[*ch as usize * 128 + key.as_int() as usize].push_back((*tick, f32::from(vel.as_int()) / 127.0)),
                MidiMessage::NoteOn { key, .. } | MidiMessage::NoteOff { key, .. } => {
                    if let Some((on, vel)) = open[*ch as usize * 128 + key.as_int() as usize].pop_front() {
                        let dur = (*tick - on).max(1);
                        notes.push(Note {
                            unlatch_keeps: false,
                            unlatch_spares_steps: false,
                            unlatch: None,
                            order: None,
                            choke: None,
                            id: NoteId::new(),
                            tick: Tick(on),
                            duration_ticks: Tick(dur),
                            pitch: key.as_int(),
                            velocity: vel.max(1.0 / 127.0),
                            channel: *ch,
                        });
                        end_tick = end_tick.max(on + dur);
                    }
                }
                MidiMessage::Controller { controller, value } => {
                    // All Notes Off (CC 123) is a note off for each note sounding on its channel
                    // (MIDI 1.0): they end here (a pedal in the file still holds them in playback).
                    // A note starting on its tick is not one of them: playback sends a tick's
                    // controllers before its note-ons, whatever order the file lists them in
                    if controller.as_int() == 123 {
                        for (key, q) in open[*ch as usize * 128..][..128].iter_mut().enumerate() {
                            while q.front().is_some_and(|(on, _)| on < tick) {
                                let (on, vel) = q.pop_front().expect("just checked");
                                let dur = *tick - on;
                                notes.push(Note {
                                    unlatch_keeps: false,
                                    unlatch_spares_steps: false,
                                    unlatch: None,
                                    order: None,
                                    choke: None,
                                    id: NoteId::new(),
                                    tick: Tick(on),
                                    duration_ticks: Tick(dur),
                                    pitch: key as u8,
                                    velocity: vel.max(1.0 / 127.0),
                                    channel: *ch,
                                });
                                end_tick = end_tick.max(on + dur);
                            }
                        }
                    }
                    controllers.push(ControllerEvent {
                        id: ControllerEventId::new(),
                        tick: Tick(*tick),
                        channel: *ch,
                        kind: ControllerKind::Cc { cc: controller.as_int(), value: f32::from(value.as_int()) / 127.0 },
                    });
                    end_tick = end_tick.max(*tick);
                }
                MidiMessage::PitchBend { bend } => {
                    let v = (f32::from(bend.0.as_int()) - 8192.0) / 8192.0;
                    controllers.push(ControllerEvent {
                        id: ControllerEventId::new(),
                        tick: Tick(*tick),
                        channel: *ch,
                        kind: ControllerKind::PitchBend { value: v.clamp(-1.0, 1.0) },
                    });
                }
                MidiMessage::ChannelAftertouch { vel } => {
                    controllers.push(ControllerEvent {
                        id: ControllerEventId::new(),
                        tick: Tick(*tick),
                        channel: *ch,
                        kind: ControllerKind::ChannelPressure { value: f32::from(vel.as_int()) / 127.0 },
                    });
                }
                _ => {}
            }
        }
        // notes never let go end where their key is struck again, or where the file ends. Those
        // struck on one tick end together: one look ahead for all of them
        for (slot, q) in open.iter_mut().enumerate() {
            let mut hits = q.make_contiguous().chunk_by(|a, b| a.0 == b.0).peekable();
            while let Some(together) = hits.next() {
                let on = together[0].0;
                let end = hits.peek().map_or(file_end, |next| next[0].0);
                let dur = if end > on { end - on } else { PPQ / 4 };
                end_tick = end_tick.max(on + dur);
                unfinished += together.len();
                for (_, vel) in together {
                    notes.push(Note {
                        unlatch_keeps: false,
                        unlatch_spares_steps: false,
                        unlatch: None,
                        order: None,
                        choke: None,
                        id: NoteId::new(),
                        tick: Tick(on),
                        duration_ticks: Tick(dur),
                        pitch: (slot % 128) as u8,
                        velocity: *vel,
                        channel: (slot / 128) as u8,
                    });
                }
            }
        }
        if notes.is_empty() && controllers.is_empty() {
            continue;
        }
        notes.sort_by_key(|n| (n.tick.0, n.pitch));
        tracks.push(ImportedTrack { name: raw.name, midi_channel, program: raw.program, notes, controllers });
    }
    if unfinished > 0 {
        warnings.push(format!("{unfinished} note(s) without a note-off end at the next hit of their key, or where the file ends"));
    }
    if tracks.iter().all(|t| t.notes.is_empty()) {
        return Err(SmfError::Empty);
    }
    let bar0 = i64::from(meter[0].numerator) * (4 * PPQ / i64::from(meter[0].denominator));
    let length = ((end_tick.max(1) + bar0 - 1) / bar0 * bar0).max(bar0);
    // everything the import puts into the project lies within what a project can hold, or none of it
    // goes in: a project past that is one that no save accepts. (Every note ends inside the length;
    // a bend or a pressure may lie past it.)
    let last = [Some(length), tempo.last().map(|t| t.tick.0), meter.last().map(|m| m.tick.0)].into_iter().flatten();
    if last.chain(tracks.iter().flat_map(|t| t.controllers.last()).map(|c| c.tick.0)).any(|t| t > crate::validate::MAX_TICK) {
        return Err(SmfError::TooLong);
    }
    Ok(MidiImport { name: name.to_owned(), tempo, meter, tracks, length_ticks: Tick(length), warnings })
}

/// Notes of the song arrangement in absolute ticks per channel: pattern clips expanded
/// (loops unrolled, offsets applied, muted clips/tracks skipped), each note ending where Song
/// playback ends it ([`crate::arrangement::SplitLinks`]).
pub fn song_notes(project: &Project) -> Vec<(rawdawg_types::ChannelId, Note)> {
    let mut out = Vec::new();
    // which clips play, and how far their notes reach across a split: as Song playback has it
    // (review 6426295402: a note playing on into a split's right half ended at the split here)
    let links = crate::arrangement::SplitLinks::of(project);
    for (i, clip) in project.clips.iter().enumerate() {
        if !links.plays[i] {
            continue;
        }
        let ClipContent::Pattern { pattern_id, source_offset_ticks, looped } = &clip.content else { continue };
        let Some(pat) = project.pattern(*pattern_id) else { continue };
        let plen = pat.length_ticks.0.max(1);
        let reps = if *looped { ((clip.length_ticks.0 + source_offset_ticks.0 + plen - 1) / plen).max(1) } else { 1 };
        for lane in &pat.lanes {
            for rep in 0..reps {
                for n in &lane.notes {
                    let local_on = n.tick.0 + rep * plen - source_offset_ticks.0;
                    if local_on < 0 || local_on >= clip.length_ticks.0 {
                        continue;
                    }
                    // (cut where the song stops playing its source on: the clip's end, or that of
                    // the clips that carry it on; the right half of a split, starting past the
                    // note's start, does not start it again)
                    let local_off = (n.end_tick().0 + rep * plen - source_offset_ticks.0).min(links.reach[i]);
                    out.push((lane.channel_id, Note { tick: Tick(clip.start_tick.0 + local_on), duration_ticks: Tick((local_off - local_on).max(1)), ..*n }));
                }
            }
        }
    }
    out
}

/// One pattern as the arrangement: the pattern from tick 0 for its length, at the song's
/// starting tempo and meter (pattern mode plays it so).
pub fn pattern_project(project: &Project, pattern_id: rawdawg_types::PatternId) -> Option<Project> {
    let pat = project.pattern(pattern_id)?;
    let mut view = project.clone();
    view.tempo.truncate(1);
    view.meter.truncate(1);
    let track = crate::model::Track { id: rawdawg_types::TrackId::new(), name: pat.name.clone(), color: None, mute: false, solo: false, height: None, mixer_id: None };
    view.clips = vec![crate::model::Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track.id,
        start_tick: Tick::ZERO,
        length_ticks: pat.length_ticks,
        muted: false,
        content: ClipContent::Pattern { pattern_id, source_offset_ticks: Tick::ZERO, looped: false },
    }];
    view.tracks = vec![track];
    Some(view)
}

/// The arrangement between `start` and `end` (ticks) as its own song from tick 0: clips cut to
/// the range (their sources offset accordingly), the tempo and meter in force at `start` moved
/// to tick 0. Notes that start before the range are left out.
pub fn range_view(project: &Project, start: i64, end: i64) -> Project {
    let (start, end) = (start.max(0), end.max(start.max(0) + 1));
    let mut view = project.clone();
    view.clips = project
        .clips
        .iter()
        .filter_map(|c| {
            let (s, e) = (c.start_tick.0.max(start), c.end_tick().0.min(end));
            if e <= s {
                return None;
            }
            let cut = s - c.start_tick.0;
            let content = match &c.content {
                ClipContent::Pattern { pattern_id, source_offset_ticks, looped } => {
                    ClipContent::Pattern { pattern_id: *pattern_id, source_offset_ticks: Tick(source_offset_ticks.0 + cut), looped: *looped }
                }
                other => other.clone(),
            };
            Some(crate::model::Clip { start_tick: Tick(s - start), length_ticks: Tick(e - s), content, ..c.clone() })
        })
        .collect();
    // the tempo and meter in force at the start, then the changes inside the range
    let mut tempo: Vec<_> = Vec::new();
    if let Some(at) = project.tempo.iter().rfind(|t| t.tick.0 <= start) {
        tempo.push(crate::model::TempoPoint { tick: Tick::ZERO, ..*at });
    }
    tempo.extend(project.tempo.iter().filter(|t| t.tick.0 > start && t.tick.0 < end).map(|t| crate::model::TempoPoint { tick: Tick(t.tick.0 - start), ..*t }));
    if !tempo.is_empty() {
        view.tempo = tempo;
    }
    let mut meter: Vec<_> = Vec::new();
    if let Some(at) = project.meter.iter().rfind(|m| m.tick.0 <= start) {
        meter.push(crate::model::MeterPoint { tick: Tick::ZERO, ..*at });
    }
    meter.extend(project.meter.iter().filter(|m| m.tick.0 > start && m.tick.0 < end).map(|m| crate::model::MeterPoint { tick: Tick(m.tick.0 - start), ..*m }));
    if !meter.is_empty() {
        view.meter = meter;
    }
    view
}

/// Notes the song export would write (muted clips and tracks are skipped).
pub fn song_note_count(project: &Project) -> usize {
    song_notes(project).len()
}

/// Notes a pattern export would write.
pub fn pattern_note_count(project: &Project, pattern_id: rawdawg_types::PatternId) -> usize {
    pattern_project(project, pattern_id).map_or(0, |v| song_notes(&v).len())
}

/// Export one pattern as SMF type 1, as pattern mode plays it.
pub fn export_pattern(project: &Project, pattern_id: rawdawg_types::PatternId) -> Result<Vec<u8>, SmfError> {
    let view = pattern_project(project, pattern_id).ok_or(SmfError::Empty)?;
    // the view lives only for this call: write from it, then hand back owned bytes
    export_song(&view)
}

/// Export the song as SMF type 1 (conductor track + one track per channel, PPQ 960).
pub fn export_song<'a>(project: &'a Project) -> Result<Vec<u8>, SmfError> {
    let mut smf = Smf::new(Header::new(Format::Parallel, Timing::Metrical(u15::new(PPQ as u16))));
    let split_links = SplitLinks::of(project);
    // conductor
    let mut cond: Vec<(i64, u8, TrackEventKind<'a>)> = Vec::new();
    cond.push((0, 0, TrackEventKind::Meta(MetaMessage::TrackName(project.name.as_bytes()))));
    for t in &project.tempo {
        cond.push((t.tick.0, 1, TrackEventKind::Meta(MetaMessage::Tempo(u24::new(t.us_per_quarter.0.min(0xFF_FFFF))))));
    }
    for m in &project.meter {
        let d_pow = m.denominator.max(1).trailing_zeros() as u8;
        cond.push((m.tick.0, 1, TrackEventKind::Meta(MetaMessage::TimeSignature(m.numerator, d_pow, 24, 8))));
    }
    smf.tracks.push(to_track(cond));
    let notes = song_notes(project);
    for ch in &project.channels {
        let mut evs: Vec<(i64, u8, TrackEventKind<'a>)> = vec![(0, 0, TrackEventKind::Meta(MetaMessage::TrackName(ch.name.as_bytes())))];
        for (cid, n) in notes.iter().filter(|(c, _)| *c == ch.id) {
            let _ = cid;
            let key = u7::new(n.pitch.min(127));
            let vel = u7::new(((n.velocity.clamp(0.0, 1.0) * 127.0).round() as u8).max(1));
            let channel = u4::new(n.channel.min(15));
            evs.push((n.tick.0, 3, TrackEventKind::Midi { channel, message: MidiMessage::NoteOn { key, vel } }));
            evs.push((n.end_tick().0, 2, TrackEventKind::Midi { channel, message: MidiMessage::NoteOff { key, vel: u7::new(0) } }));
        }
        // controllers from every clip of this channel's patterns (same expansion as notes)
        for (clip_index, clip) in project.clips.iter().enumerate().filter(|(_, c)| !c.muted) {
            let ClipContent::Pattern { pattern_id, source_offset_ticks, looped } = &clip.content else { continue };
            let Some(pat) = project.pattern(*pattern_id) else { continue };
            let plen = pat.length_ticks.0.max(1);
            let reps = if *looped { ((clip.length_ticks.0 + source_offset_ticks.0 + plen - 1) / plen).max(1) } else { 1 };
            for lane in pat.lanes.iter().filter(|l| l.channel_id == ch.id) {
                if !split_links.continues[clip_index] {
                    for (midi_channel, kind) in entry_state(lane, plen, source_offset_ticks.0, *looped) {
                        evs.push((clip.start_tick.0, 1, TrackEventKind::Midi { channel: u4::new(midi_channel.min(15)), message: controller_message(kind) }));
                    }
                }
                for rep in 0..reps {
                    for c in &lane.controllers {
                        let local = c.tick.0 + rep * plen - source_offset_ticks.0;
                        if local < 0 || local >= clip.length_ticks.0 {
                            continue;
                        }
                        let channel = u4::new(c.channel.min(15));
                        evs.push((clip.start_tick.0 + local, 1, TrackEventKind::Midi { channel, message: controller_message(c.kind) }));
                    }
                }
            }
        }
        smf.tracks.push(to_track(evs));
    }
    let mut out = Vec::new();
    smf.write_std(&mut out).map_err(|e| SmfError::Write(e.to_string()))?;
    Ok(out)
}

fn controller_message(kind: ControllerKind) -> MidiMessage {
    match kind {
        ControllerKind::Cc { cc, value } => MidiMessage::Controller { controller: u7::new(cc.min(127)), value: u7::new((value.clamp(0.0, 1.0) * 127.0).round() as u8) },
        ControllerKind::PitchBend { value } => MidiMessage::PitchBend { bend: midly::PitchBend(midly::num::u14::new(rawdawg_types::events::bend_to_midi(value))) },
        ControllerKind::ChannelPressure { value } => MidiMessage::ChannelAftertouch { vel: u7::new((value.clamp(0.0, 1.0) * 127.0).round() as u8) },
    }
}

/// Sort by (tick, priority: meta 0/1, note-off 2, note-on 3) and delta-encode, ending with EndOfTrack.
fn to_track<'a>(mut evs: Vec<(i64, u8, TrackEventKind<'a>)>) -> midly::Track<'a> {
    evs.sort_by_key(|(t, pri, _)| (*t, *pri));
    let mut track = Vec::with_capacity(evs.len() + 1);
    let mut last = 0i64;
    for (tick, _, kind) in evs {
        let tick = tick.max(last);
        track.push(TrackEvent { delta: u28::new((tick - last).clamp(0, 0x0FFF_FFFF) as u32), kind });
        last = tick;
    }
    track.push(TrackEvent { delta: u28::new(0), kind: TrackEventKind::Meta(MetaMessage::EndOfTrack) });
    track
}
