//! What an offline render had to do without, of what it was asked to render.
//!
//! A plan is compiled for the whole project: both schedules, every clip, every strip. A sound the
//! chosen pattern, song or range never plays is missing from the project, not from the file. So this
//! follows the signal as the engine does: from the notes and clips of the range, through what mute
//! and solo let pass, to the mix (and to the stems, when they are wanted).

use crate::assets::ProjectAssetCache;
use crate::commands::TransportMode;
use crate::plan::{InsertNode, MISSING_EFFECT, MISSING_INSTRUMENT, Plan, plugin_label};
use crate::schedule::Schedule;
use rawdawg_dsp::processor::Processor;
use rawdawg_project::{ClipContent, Instance, Project};
use rawdawg_types::{AssetId, InstanceId};

/// What of a plan a render plays.
pub(crate) struct Range {
    pub mode: TransportMode,
    /// The frames the transport runs over: `start_frame` up to, not including, `end_frame`.
    pub start_frame: i64,
    pub end_frame: i64,
    /// Every strip's own signal is written too, not only the mix.
    pub stems: bool,
}

/// What a render plays of what is not its own.
pub(crate) struct LeftOut {
    /// The plugins, then the media files, that the render had to leave out: a line each.
    pub lines: Vec<String>,
    /// The third-party plugins that are there and that it plays.
    pub played: Vec<InstanceId>,
}

/// What the render had to leave out, and the third-party plugins it plays. `why` gives the reason
/// a plugin is not there, where the render was told one.
pub(crate) fn of(project: &Project, plan: &mut Plan, cache: &ProjectAssetCache, range: &Range, why: &dyn Fn(&Instance) -> Option<String>) -> LeftOut {
    let foreign = |instance: &Instance| instance.format != rawdawg_project::PluginFormat::Native;
    let named = |instance: &Instance, owner: &str| match why(instance) {
        Some(reason) => format!("{} — {reason}", plugin_label(instance, owner)),
        None => plugin_label(instance, owner),
    };
    let (start, end) = (range.start_frame, range.end_frame);
    let schedule = if range.mode == TransportMode::Pattern { &plan.pattern_schedule } else { &plan.song_schedule };
    let mut plays = vec![false; plan.channels.len()];
    // (a note that starts before the range is not played from its middle)
    for n in schedule.notes.iter().filter(|n| (start..end).contains(&n.on_frame)) {
        if let Some(p) = plays.get_mut(usize::from(n.channel_index)) {
            *p = true;
        }
    }
    let runs: Vec<bool> = (0..plan.mixer.len()).map(|mi| !plan.any_solo || plan.solo_mixer[mi] || plan.solo_feed[mi]).collect();
    let feeds: Vec<Feeds> = (0..plan.mixer.len()).map(|mi| feeds(plan, mi)).collect();
    // forwards: the strips something plays into. What comes in by a sidechain is no sound there
    let mut fed = vec![false; plan.mixer.len()];
    for (ch, plays) in plan.channels.iter().zip(&mut plays) {
        *plays &= !ch.mute && runs[ch.mixer_index];
        fed[ch.mixer_index] |= *plays;
    }
    let mut clips = Vec::new();
    for clip in project.clips.iter().filter(|c| range.mode == TransportMode::Song && !c.muted) {
        let ClipContent::Audio { asset_id, .. } = &clip.content else { continue };
        let Some(track) = project.tracks.iter().find(|t| t.id == clip.track_id && !t.mute) else { continue };
        let strip = track.mixer_id.and_then(|m| plan.mixer.iter().position(|s| s.id == m)).unwrap_or(plan.master_index);
        let node = plan.audio_clips.iter().find(|n| n.clip_id == clip.id);
        let (from, to) = node.map_or_else(|| span(project, plan, clip), |n| (n.start_frame, n.start_frame + n.len_frames));
        if from >= end || to <= start || !runs[strip] {
            continue;
        }
        fed[strip] = true;
        if node.is_none() && !cache.is_empty(asset_id) {
            clips.push((strip, asset_id));
        }
    }
    for &mi in &plan.mixer_order {
        if fed[mi] {
            feeds[mi].input.iter().for_each(|&to| fed[to] = true);
        }
    }
    // backwards: where a strip's signal ends up in a file. By a sidechain, only where an effect
    // listens to it, and has something to work on
    // (a third-party plugin that plays may use its sidechain input: the engine cannot know, and
    // takes it to listen, so what keys it and is missing is named)
    let listens: Vec<bool> = plan
        .mixer
        .iter()
        .enumerate()
        .map(|(mi, strip)| {
            strip.inserts.iter().enumerate().any(|(ii, i)| {
                let hosted = !i.bypass && Processor::type_id(&*i.processor) != MISSING_EFFECT && project.mixer.channels[mi].inserts.get(ii).is_some_and(foreign);
                hosted || listens(i, schedule, start, end)
            })
        })
        .collect();
    let mut heard = vec![false; plan.mixer.len()];
    for &mi in plan.mixer_order.iter().rev() {
        let written = (mi == plan.master_index || range.stems) && runs[mi] && !plan.mixer[mi].mute;
        heard[mi] = written || feeds[mi].input.iter().any(|&to| heard[to]) || feeds[mi].sidechain.iter().any(|&to| heard[to] && fed[to] && listens[to]);
    }
    let mut files: Vec<String> = clips
        .into_iter()
        .filter(|(strip, _)| heard[*strip])
        .map(|(_, id)| cache.why_silent(id, "sample").unwrap_or_else(|| format!("audio file {} could not be played", cache.name_of(id))))
        .collect();
    let mut plugins = Vec::new();
    let mut played = Vec::new();
    for (mi, strip) in plan.mixer.iter_mut().enumerate().filter(|(mi, _)| fed[*mi] && heard[*mi]) {
        for (ii, insert) in strip.inserts.iter_mut().enumerate().filter(|(_, i)| !i.bypass) {
            if Processor::type_id(&*insert.processor) == MISSING_EFFECT {
                let instance = &project.mixer.channels[mi].inserts[ii];
                plugins.push(named(instance, &format!("{} / {}", strip.name, instance.display_name)));
            } else if project.mixer.channels[mi].inserts.get(ii).is_some_and(foreign) {
                played.push(insert.instance_id);
            } else if let Some(c) = insert.processor.as_any_mut().downcast_mut::<rawdawg_effects::convolution::Convolution>() {
                files.extend(c.ir_asset_id().and_then(AssetId::from_hex).and_then(|id| lacks_sample(cache, &id, "an impulse response")));
            }
        }
    }
    for (ci, ch) in plan.channels.iter_mut().enumerate().filter(|(ci, ch)| plays[*ci] && heard[ch.mixer_index]) {
        if Processor::type_id(&*ch.processor) == MISSING_INSTRUMENT {
            plugins.push(named(&project.channels[ci].instrument, &ch.name));
            continue;
        }
        if foreign(&project.channels[ci].instrument) {
            played.push(project.channels[ci].instrument.id);
            continue;
        }
        let instrument = ch.processor.as_any_mut();
        if let Some(s) = instrument.downcast_mut::<rawdawg_sampler::Sampler>() {
            files.extend(s.patch().asset_id.as_ref().and_then(|id| lacks_sample(cache, id, "a sampler")));
        } else if let Some(s) = instrument.downcast_mut::<rawdawg_sampler::Sf2Player>() {
            files.extend(s.patch().asset_id.as_ref().filter(|_| s.font().is_none()).and_then(|id| cache.why_silent(id, "SoundFont")));
        }
    }
    let mut lines: Vec<String> = Vec::new();
    for line in plugins.into_iter().map(|p| format!("plugin {p}")).chain(files) {
        if !lines.contains(&line) {
            lines.push(line);
        }
    }
    LeftOut { lines, played }
}

/// Why sample `id`, which `holder` needs in memory as a whole, is not there; `None` when it is.
fn lacks_sample(cache: &ProjectAssetCache, id: &AssetId, holder: &str) -> Option<String> {
    use crate::assets::AssetResolver;
    if cache.sample(id).is_some() {
        return None;
    }
    Some(cache.why_silent(id, "sample").or_else(|| cache.too_big_for(id, holder)).unwrap_or_else(|| format!("sample {} could not be loaded", cache.name_of(id))))
}

/// The strips that a strip plays into.
struct Feeds {
    /// By its output and its sends: it is heard there.
    input: Vec<usize>,
    /// By its sidechain sends: only an effect that listens there makes anything of it.
    sidechain: Vec<usize>,
}

/// Where strip `mi` plays, as far as mute and solo let it (`Engine::render_block`, `run_sends`).
fn feeds(plan: &Plan, mi: usize) -> Feeds {
    let strip = &plan.mixer[mi];
    let audible = !plan.any_solo || plan.solo_mixer[mi];
    let feeding = |to: usize| plan.solo_feed[mi] && plan.solo_feed[to];
    let sends = |sidechain: bool| strip.sends.iter().filter(move |s| s.sidechain == sidechain && s.target_index != mi && (!strip.mute || s.pre_fader)).map(|s| s.target_index);
    let output = strip.output_index.filter(|&to| to != mi && !strip.mute);
    Feeds {
        input: sends(false).chain(output).filter(|&to| audible || feeding(to)).collect(),
        sidechain: sends(true).filter(|&to| audible || feeding(to) || (plan.solo_feed[mi] && plan.solo_mixer[to])).collect(),
    }
}

/// Whether an insert listens to its strip's sidechain at some time of the render: by its switch, or by
/// the automation of that. (A missing plugin listens to nothing.)
fn listens(insert: &InsertNode, schedule: &Schedule, start: i64, end: i64) -> bool {
    let Some(switch) = rawdawg_effects::sidechain_switch(Processor::type_id(&*insert.processor)).filter(|_| !insert.bypass) else { return false };
    let mut on = insert.processor.param(switch).is_some_and(|v| v >= 0.5);
    for p in schedule.params.iter().filter(|p| usize::from(p.slot) == insert.slot && p.id == switch) {
        // (the last value before the render is what it starts with)
        if p.frame > start && (on || p.frame >= end) {
            break;
        }
        on = p.value >= 0.5;
    }
    on
}

/// The frames an audio clip that is not in the plan would have played: by what the project knows of
/// its file, else by its length on the playlist.
fn span(project: &Project, plan: &Plan, clip: &rawdawg_project::Clip) -> (i64, i64) {
    let rate = plan.sample_rate;
    let from = plan.tempo.tick_to_frame(clip.start_tick, rate);
    let ClipContent::Audio { asset_id, source_offset_frames, source_length_frames, playback_rate, .. } = &clip.content else { return (from, from) };
    let file = project.assets.iter().find(|a| a.id == *asset_id).and_then(|a| Some((a.original_rate_hz?, a.frames?)));
    match file {
        Some((file_rate, frames)) => {
            let step = (playback_rate * f64::from(file_rate) / rate.as_f64()).max(1e-6);
            let length = (*source_length_frames).min(frames.saturating_sub(*source_offset_frames)) as f64;
            (from, from + (length / step).ceil().max(1.0) as i64)
        }
        None => (from, plan.tempo.tick_to_frame(clip.end_tick(), rate)),
    }
}
