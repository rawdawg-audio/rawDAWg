//! What Song playback and MIDI export both read of the arrangement (review 6426295402: each had
//! its own expansion, and a note playing on across a split ended at the split in a MIDI export
//! only): which clips play, which clip carries on where another stops (Split's right half), and
//! how far each clip's notes reach.

use crate::model::{ClipContent, ControllerEvent, ControllerKind, Lane, Project};

/// The clips of a project (by index) as the song plays them on across splits.
pub struct SplitLinks {
    /// It plays: not muted, nor on a muted track.
    pub plays: Vec<bool>,
    /// The clip that carries it on: Split's right half (`Clip::split_from`), while it still
    /// starts where this one stops, on its track and in its source, and both play. Only Split
    /// says so: two clips placed or trimmed to meet stay separate (review 6416545368: inferred
    /// from where clips lay, independent clips were joined and notes of existing projects ran on
    /// past their clip).
    pub next: Vec<Option<usize>>,
    /// A continuation at a Split seam, where the preceding clip carries its source on.
    pub continues: Vec<bool>,
    /// The ticks from each clip's start to the end of its source as the song plays it on: its
    /// own length, and that of each playing clip that carries it on. A note of the clip, and its
    /// choke, are cut there, not at a seam (review 6415184228: a split ended the left half's
    /// notes at the split, though the right half plays on).
    pub reach: Vec<i64>,
}

impl SplitLinks {
    /// One pass over the clips (and one sort).
    pub fn of(project: &Project) -> Self {
        let tracks: std::collections::HashMap<rawdawg_types::TrackId, bool> = project.tracks.iter().map(|t| (t.id, t.mute)).collect();
        let clips = &project.clips;
        let plays: Vec<bool> = clips.iter().map(|c| !c.muted && !tracks.get(&c.track_id).copied().unwrap_or(false)).collect();
        let place: std::collections::HashMap<rawdawg_types::ClipId, usize> = clips.iter().enumerate().map(|(i, c)| (c.id, i)).collect();
        let mut next: Vec<Option<usize>> = vec![None; clips.len()];
        for (j, right) in clips.iter().enumerate() {
            let Some(i) = right.split_from.and_then(|id| place.get(&id).copied()) else { continue };
            let left = &clips[i];
            let carries_on = match (&left.content, &right.content) {
                (ClipContent::Pattern { pattern_id: lp, source_offset_ticks: lo, looped: ll }, ClipContent::Pattern { pattern_id: rp, source_offset_ticks: ro, looped: rl }) => {
                    lp == rp && ll == rl && ro.0 == lo.0 + left.length_ticks.0
                }
                _ => false,
            };
            if i != j
                && carries_on
                && plays[i]
                && plays[j]
                && left.length_ticks.0 > 0
                && right.track_id == left.track_id
                && right.start_tick.0 == left.end_tick().0
                && next[i].is_none()
            {
                next[i] = Some(j);
            }
        }
        // from the latest start back: a continuation starts where its clip ends, later, so its
        // reach is known first
        let mut order: Vec<usize> = (0..clips.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(clips[i].start_tick.0));
        let mut reach = vec![0i64; clips.len()];
        for &i in &order {
            reach[i] = match next[i] {
                Some(j) => clips[j].start_tick.0 - clips[i].start_tick.0 + reach[j],
                None => clips[i].length_ticks.0,
            };
        }
        let mut continues = vec![false; clips.len()];
        for &right in next.iter().flatten() {
            continues[right] = true;
        }
        Self { plays, next, continues, reach }
    }
}

/// The controller state a pattern clip enters with, in playback order.
///
/// Continuous values keep their latest state, while pedal transitions and controller resets
/// retain their recorded ordering. A looped clip entered on a later pass uses the last pass'
/// values before events from the current pass.
pub fn entry_state(lane: &Lane, plen: i64, offset: i64, looped: bool) -> Vec<(u8, ControllerKind)> {
    let offset = offset.max(0);
    if offset == 0 {
        return Vec::new();
    }
    let plen = plen.max(1);
    let into = if looped { offset.rem_euclid(plen) } else { offset };
    let earlier_pass = looped && offset >= plen;
    type Rank = (bool, i64, usize);
    let mut before: Vec<(Rank, ControllerEvent)> = lane
        .controllers
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, c)| (0..plen).contains(&c.tick.0))
        .filter_map(|(index, c)| {
            let this_pass = c.tick.0 < into;
            let restorable = match c.kind {
                ControllerKind::Cc { cc, .. } => {
                    matches!(cc, 64..=69 | 121)
                        || !matches!(cc, 6 | 38 | 96..=101 | 120..=127)
                }
                ControllerKind::PitchBend { .. } | ControllerKind::ChannelPressure { .. } => true,
            };
            (restorable && (this_pass || earlier_pass)).then_some(((this_pass, c.tick.0, index), c))
        })
        .collect();
    before.sort_by_key(|(rank, _)| *rank);
    let mut state: std::collections::BTreeMap<(u8, u8), (Rank, (u8, ControllerKind))> =
        std::collections::BTreeMap::new();
    for (rank, c) in before {
        let key = |kind: ControllerKind| match kind {
            ControllerKind::Cc { cc, .. } => (c.channel, cc.min(127)),
            ControllerKind::PitchBend { .. } => (c.channel, 128),
            ControllerKind::ChannelPressure { .. } => (c.channel, 129),
        };
        if matches!(c.kind, ControllerKind::Cc { cc: 121, .. }) {
            for kind in [
                ControllerKind::PitchBend { value: 0.0 },
                ControllerKind::ChannelPressure { value: 0.0 },
                ControllerKind::Cc { cc: 1, value: 0.0 },
                ControllerKind::Cc { cc: 11, value: 1.0 },
                ControllerKind::Cc { cc: 64, value: 0.0 },
                ControllerKind::Cc { cc: 65, value: 0.0 },
                ControllerKind::Cc { cc: 66, value: 0.0 },
                ControllerKind::Cc { cc: 67, value: 0.0 },
            ] {
                state.insert(key(kind), (rank, (c.channel, kind)));
            }
        } else {
            state.insert(key(c.kind), (rank, (c.channel, c.kind)));
        }
    }
    let mut values: Vec<_> = state.into_values().collect();
    values.sort_by_key(|(rank, _)| *rank);
    values.into_iter().map(|(_, controller)| controller).collect()
}
