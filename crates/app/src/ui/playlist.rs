//! Playlist / arrangement (CORE-04, CORE-01 maps): tracks with reusable pattern
//! clips, paint/move/copy/split/trim/resize/loop, snap shared with the piano
//! roll, time selection → loop range, tempo and time-signature markers, song
//! playhead and click-to-seek. Audio clips are shown but play back in M5.

use super::piano_roll::Snap;
use super::{App, PointerState, TransportMode};
use crate::theme;
use egui::{Color32, Pos2, Rect, Sense, Stroke, pos2, vec2};
use rawdawg_audio_engine::AssetResolver;
use rawdawg_project::{Clip, ClipContent, Command, LoopRange, MeterPoint, Pattern, TempoPoint, Track};
use rawdawg_types::units::{PPQ, Tick, UsPerQuarter};
use rawdawg_types::{AssetId, ClipId, PatternId, TrackId};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, mpsc};

const HEADER_W: f32 = 184.0;
const RULER_H: f32 = 22.0;
const MARKER_H: f32 = 18.0;
const TRACK_H: f32 = 56.0;

enum Gesture {
    Move { orig: Vec<Clip>, anchor_tick: i64, anchor_row: i32, moved: bool, copy: bool },
    ResizeEnd { orig: Vec<Clip>, anchor_tick: i64 },
    TrimStart { orig: Vec<Clip>, anchor_tick: i64 },
    Paint { track: TrackId, pattern: PatternId, last_tick: i64 },
    Erase,
    Box { start: Pos2 },
    LoopRange { start_tick: i64 },
}

/// Screen position of (tick, track row) inside the lanes for the current view (tests).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn lane_point(st: &PlaylistState, full: Rect, tick: i64, row: usize) -> Pos2 {
    pos2(full.min.x + HEADER_W + (tick as f32 - st.scroll_tick) * st.px_per_tick, full.min.y + RULER_H + MARKER_H + (row as f32 + 0.5) * TRACK_H)
}

pub(crate) struct PlaylistState {
    scroll_tick: f32,
    pub(crate) px_per_tick: f32,
    pub snap: Snap,
    pub selection: HashSet<ClipId>,
    gesture: Option<Gesture>,
    /// Marker editor: the marker's kind and tick, with its working values.
    marker_edit: Option<MarkerEdit>,
    /// Tick where the marker row was right-clicked: the menu's "At bar" and what it adds.
    pub marker_menu_tick: Option<i64>,
    /// The clip that was right-clicked and the tick of the click ("Split here"): its menu stays
    /// with that clip while the pointer moves over the menu.
    pub clip_menu: Option<(ClipId, i64)>,
    /// The track being renamed and the name typed so far.
    pub(crate) rename: Option<(TrackId, String)>,
    /// The rename field takes the keyboard once, as the rename starts (never again by itself:
    /// a file window holding the main window keeps it, `file_window::wait_box_takes_the_keyboard`).
    rename_focus: bool,
    pub hover: String,
    /// Audio asset armed in the browser: the next click in a lane places it as a clip.
    pub place_asset: Option<AssetId>,
    /// Where a file dragged over the lanes would land (track, tick), refreshed every frame.
    pub drop_target: Option<(TrackId, i64)>,
    /// Waveform thumbnails per asset: 512 (min, max) buckets over the whole asset, none for a file
    /// that could not be read.
    thumbs: HashMap<AssetId, Arc<Vec<(f32, f32)>>>,
    /// The file played from disk whose waveform is being read: one at a time.
    waveform_read: Option<WaveformRead>,
}

/// The waveform of a file read on a thread, which ends early once nobody waits for it.
struct WaveformRead {
    asset: AssetId,
    buckets: mpsc::Receiver<(f32, f32)>,
    read: Vec<(f32, f32)>,
}

#[derive(Clone)]
struct MarkerEdit {
    tempo: bool,
    /// Where the marker is: its place in the list changes with undo and with other markers.
    tick: i64,
    bpm: f64,
    numerator: u8,
    denominator: u8,
}

impl Default for PlaylistState {
    fn default() -> Self {
        Self {
            scroll_tick: 0.0,
            px_per_tick: 40.0 / PPQ as f32,
            snap: Snap::Beat,
            selection: HashSet::new(),
            gesture: None,
            marker_edit: None,
            marker_menu_tick: None,
            clip_menu: None,
            rename: None,
            rename_focus: false,
            hover: String::new(),
            place_asset: None,
            drop_target: None,
            thumbs: HashMap::new(),
            waveform_read: None,
        }
    }
}

impl PlaylistState {
    pub fn gesture_active(&self) -> bool {
        self.gesture.is_some()
    }
}

fn snap_tick(tick: i64, grid: Option<i64>) -> i64 {
    match grid {
        Some(g) if g > 0 => tick.div_euclid(g) * g,
        _ => tick,
    }
}
fn snap_round(tick: i64, grid: Option<i64>) -> i64 {
    match grid {
        Some(g) if g > 0 => ((tick as f64 / g as f64).round() as i64) * g,
        _ => tick,
    }
}

/// The playlist's clip drags own the history's gesture under this name.
const OWNER: rawdawg_project::GestureOwner = super::gesture_owner::PLAYLIST;

fn track_color(t: &Track, i: usize) -> Color32 {
    match t.color {
        Some([r, g, b]) => Color32::from_rgb(r, g, b),
        None => {
            let palette =
                [theme::ACCENT, Color32::from_rgb(0x7F, 0xA8, 0xE6), Color32::from_rgb(0xE6, 0xC9, 0x6E), Color32::from_rgb(0xD9, 0x8A, 0xE0), Color32::from_rgb(0xE6, 0x9A, 0x7D)];
            palette[i % palette.len()]
        }
    }
}

pub(crate) fn cancel_gesture(app: &mut App) {
    if app.playlist.gesture.take().is_some() && app.history.owns_gesture(OWNER) {
        let _ = app.history.cancel_gesture(OWNER, &mut app.project);
        app.recompile();
    }
}

/// Source frames per output frame of an audio clip (its asset's rate against the project's).
/// The rate is the decoded file's, as the engine plays it (the project's asset entry does not
/// always carry it); the project rate only when the file cannot be read.
fn audio_rate(app: &App, asset_id: &AssetId, playback_rate: f64) -> f64 {
    use rawdawg_audio_engine::AssetResolver;
    let asset_rate = app
        .assets
        .sample(asset_id)
        .filter(|s| s.sample_rate > 0)
        .map(|s| s.sample_rate)
        .or_else(|| app.assets.stream_info(asset_id).map(|i| i.sample_rate).filter(|r| *r > 0))
        .or_else(|| app.project.assets.iter().find(|a| &a.id == asset_id).and_then(|a| a.original_rate_hz))
        .unwrap_or(app.project.sample_rate_hz.0);
    (playback_rate * f64::from(asset_rate) / app.project.sample_rate_hz.as_f64()).max(1e-6)
}

/// Frames of a project asset: from its metadata, else from the decoded sample, else from the file
/// (one too long for memory is played from disk, issue #178).
fn asset_frames(app: &App, asset_id: &AssetId) -> Option<u64> {
    use rawdawg_audio_engine::AssetResolver;
    let described = app.project.assets.iter().find(|a| &a.id == asset_id).and_then(|a| a.frames);
    described
        .filter(|f| *f > 0)
        .or_else(|| app.assets.sample(asset_id).map(|s| s.frames() as u64))
        .or_else(|| app.assets.stream_info(asset_id).map(|i| i.frames).filter(|f| *f > 0))
}

/// Ticks covered by `out_frames` project frames starting at `start_tick` under the tempo map.
fn frames_to_ticks(app: &App, start_tick: i64, out_frames: f64) -> i64 {
    let rate = app.project.sample_rate_hz;
    let Ok(tempo) = app.project.tempo_map() else { return (out_frames / rate.as_f64() * 2.0 * PPQ as f64) as i64 };
    let start = tempo.tick_to_frame(Tick(start_tick), rate);
    let end = tempo.frame_to_tick_f64(start + out_frames.round() as i64, rate);
    ((end - start_tick as f64).round() as i64).max(1)
}

/// Project frames covered by `ticks` ticks starting at `start_tick`.
fn ticks_to_frames(app: &App, start_tick: i64, ticks: i64) -> f64 {
    let rate = app.project.sample_rate_hz;
    let Ok(tempo) = app.project.tempo_map() else { return ticks as f64 / (2.0 * PPQ as f64) * rate.as_f64() };
    (tempo.tick_to_frame(Tick(start_tick + ticks), rate) - tempo.tick_to_frame(Tick(start_tick), rate)) as f64
}

/// The project's clips as they play: an audio clip as long as its piece of the recording lasts at
/// the tempo there ([`rawdawg_audio_engine::plan::played_length`]; the length it was stored with is
/// that of an earlier tempo). What is drawn, hit and edited is this.
pub(crate) fn clips_as_played(app: &App) -> Vec<Clip> {
    let mut clips = app.project.clips.clone();
    if let Ok(tempo) = app.project.tempo_map() {
        for c in &mut clips {
            c.length_ticks = rawdawg_audio_engine::plan::played_length(&app.project, &tempo, app.project.sample_rate_hz, &app.assets, c);
        }
    }
    clips
}

/// Build an audio clip of a whole asset starting at `tick` on `track`; `None` when the
/// asset cannot be measured.
pub(crate) fn audio_clip_for(app: &App, asset_id: &AssetId, track: TrackId, tick: i64) -> Option<Clip> {
    let frames = asset_frames(app, asset_id)?;
    let rate = audio_rate(app, asset_id, 1.0);
    let out_frames = frames as f64 / rate;
    Some(Clip {
        split_from: None,
        id: ClipId::new(),
        track_id: track,
        start_tick: Tick(tick),
        length_ticks: Tick(frames_to_ticks(app, tick, out_frames)),
        muted: false,
        content: ClipContent::Audio {
            asset_id: asset_id.clone(),
            source_offset_frames: 0,
            source_length_frames: frames,
            gain_db: rawdawg_types::units::Db::UNITY,
            fade_in_frames: 0,
            fade_out_frames: 0,
            playback_rate: 1.0,
            fade_in_offset_frames: 0,
            fade_out_offset_frames: 0,
        },
    })
}

/// The tick `out_frames` project frames before `tick` under the tempo map (not before 0).
fn tick_before(app: &App, tick: i64, out_frames: f64) -> i64 {
    let rate = app.project.sample_rate_hz;
    let Ok(tempo) = app.project.tempo_map() else { return (tick as f64 - out_frames / rate.as_f64() * 2.0 * PPQ as f64).round().max(0.0) as i64 };
    let at = tempo.tick_to_frame(Tick(tick), rate) - out_frames.round() as i64;
    tempo.frame_to_tick_f64(at.max(0), rate).round().max(0.0) as i64
}

/// Place an asset as an audio clip (one undo step) and select it.
pub(crate) fn place_audio_clip(app: &mut App, asset_id: &AssetId, track: TrackId, tick: i64) -> Option<ClipId> {
    let clip = audio_clip_for(app, asset_id, track, tick)?;
    let id = clip.id;
    app.apply(Command::AddClip { clip });
    app.playlist.selection.clear();
    app.playlist.selection.insert(id);
    Some(id)
}

/// Source frames per project frame of an audio clip (its asset's rate over the project's, times its playback rate).
fn audio_rate_of(app: &App, c: &Clip) -> f64 {
    match &c.content {
        ClipContent::Audio { asset_id, playback_rate, .. } => audio_rate(app, asset_id, *playback_rate),
        _ => 1.0,
    }
}

/// Re-derive an audio clip's source bounds from its (edited) tick bounds: the end edge sets
/// the source length, the start edge shifts the source offset (and stops at the file's first
/// frame: dragged further the audio would slide). Pattern/automation clips are returned unchanged.
fn audio_bounds_from_ticks(app: &App, orig: &Clip, edited: Clip) -> Clip {
    let ClipContent::Audio {
        asset_id,
        source_offset_frames,
        source_length_frames,
        gain_db,
        fade_in_frames,
        fade_out_frames,
        playback_rate,
        fade_in_offset_frames,
        fade_out_offset_frames,
    } = &orig.content
    else {
        return edited;
    };
    let mut edited = edited;
    let rate = audio_rate(app, asset_id, *playback_rate);
    let total = asset_frames(app, asset_id).unwrap_or(*source_offset_frames + *source_length_frames);
    let mut shift_src = (ticks_to_frames(app, orig.start_tick.0, edited.start_tick.0 - orig.start_tick.0) * rate).round();
    if edited.start_tick < orig.start_tick && *source_offset_frames as f64 + shift_src < 0.0 {
        let end = edited.end_tick().0;
        let earliest = tick_before(app, orig.start_tick.0, *source_offset_frames as f64 / rate).min(orig.start_tick.0);
        edited.start_tick = Tick(earliest);
        edited.length_ticks = Tick(end - earliest);
        shift_src = -(*source_offset_frames as f64);
    }
    let offset = ((*source_offset_frames as f64 + shift_src).max(0.0) as u64).min(total.saturating_sub(1));
    let len_src = (ticks_to_frames(app, edited.start_tick.0, edited.length_ticks.0) * rate).round().max(1.0) as u64;
    let length = len_src.min(total - offset).max(1);
    // the displayed length follows the source bounds exactly
    let length_ticks = frames_to_ticks(app, edited.start_tick.0, length as f64 / rate);
    Clip {
        length_ticks: Tick(length_ticks),
        content: ClipContent::Audio {
            asset_id: asset_id.clone(),
            source_offset_frames: offset,
            source_length_frames: length,
            gain_db: *gain_db,
            // a split half's ramp may be longer than the half itself (it continues the ramp)
            fade_in_frames: (*fade_in_frames).min(length + *fade_in_offset_frames),
            fade_out_frames: (*fade_out_frames).min(length + *fade_out_offset_frames),
            playback_rate: *playback_rate,
            fade_in_offset_frames: *fade_in_offset_frames,
            fade_out_offset_frames: *fade_out_offset_frames,
        },
        ..edited
    }
}

impl PlaylistState {
    /// The file of an asset was restored: its waveform is drawn from the new one.
    pub(crate) fn forget_waveform(&mut self, asset: &AssetId) {
        self.thumbs.remove(asset);
        self.waveform_read.take_if(|w| w.asset == *asset);
    }

    /// Take what the thread reading a waveform has; once it ended, the waveform is kept.
    fn poll_waveform(&mut self) {
        let Some(w) = &mut self.waveform_read else { return };
        loop {
            match w.buckets.try_recv() {
                Ok(peaks) => w.read.push(peaks),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        if let Some(mut w) = self.waveform_read.take() {
            if !w.read.is_empty() {
                // (damaged further on: no sound is played from there)
                w.read.resize(WAVEFORM_BUCKETS, (0.0, 0.0));
            }
            self.thumbs.insert(w.asset, Arc::new(w.read));
        }
    }
}

const WAVEFORM_BUCKETS: usize = 512;

/// The frames of bucket `b` in an asset of `n` (at least one each, also of a shorter asset).
fn bucket_frames(b: usize, n: u64) -> std::ops::Range<u64> {
    let (b, buckets) = (b as u64, WAVEFORM_BUCKETS as u64);
    let from = b * n / buckets;
    from..((b + 1) * n / buckets).max(from + 1).min(n)
}

fn widen((lo, hi): (f32, f32), samples: &[f32]) -> (f32, f32) {
    samples.iter().fold((lo, hi), |(lo, hi), v| (lo.min(*v), hi.max(*v)))
}

/// Waveform thumbnail of an asset (cached; decodes on first use). A file too long for memory is
/// played from disk: its waveform is read from there on a thread, and is `None` until it is whole.
pub(crate) fn thumbnail(app: &mut App, asset_id: &AssetId) -> Option<Arc<Vec<(f32, f32)>>> {
    app.playlist.poll_waveform();
    if let Some(t) = app.playlist.thumbs.get(asset_id) {
        return (!t.is_empty()).then(|| t.clone());
    }
    let Some(sample) = app.assets.sample(asset_id) else {
        if app.playlist.waveform_read.is_none() {
            app.playlist.waveform_read = app.assets.stream_info(asset_id).and_then(|file| read_waveform(asset_id, file));
        }
        return None;
    };
    let n = sample.frames();
    if n == 0 {
        return None;
    }
    let bucket = |b: usize| {
        let frames = bucket_frames(b, n as u64);
        sample.channels.iter().fold((0.0, 0.0), |peaks, ch| widen(peaks, &ch[frames.start as usize..frames.end as usize]))
    };
    let t = Arc::new((0..WAVEFORM_BUCKETS).map(bucket).collect::<Vec<_>>());
    app.playlist.thumbs.insert(asset_id.clone(), t.clone());
    Some(t)
}

fn read_waveform(asset: &AssetId, file: rawdawg_sampler::stream::StreamInfo) -> Option<WaveformRead> {
    if file.frames == 0 {
        return None;
    }
    let (tx, buckets) = mpsc::channel();
    let started = std::thread::Builder::new().name("rawdawg-waveform".into()).spawn(move || send_waveform(&file, &tx));
    if let Err(e) = started {
        log::warn!("could not start the waveform reader: {e}");
        return None;
    }
    Some(WaveformRead { asset: asset.clone(), buckets, read: Vec::new() })
}

fn send_waveform(file: &rawdawg_sampler::stream::StreamInfo, tx: &mpsc::Sender<(f32, f32)>) {
    let mut reader = match rawdawg_sampler::stream::StreamReader::open(&file.path) {
        Ok(r) => r,
        Err(e) => return log::warn!("no waveform of {}: {e}", file.path.display()),
    };
    let (mut l, mut r) = (vec![0.0f32; 8192], vec![0.0f32; 8192]);
    let mut peaks = (0.0, 0.0);
    for b in 0..WAVEFORM_BUCKETS {
        let end = bucket_frames(b, file.frames).end;
        if reader.cursor() < end {
            peaks = (0.0, 0.0);
        }
        while reader.cursor() < end {
            let want = (end - reader.cursor()).min(l.len() as u64) as usize;
            let got = reader.read_into(&mut l[..want], &mut r[..want]).unwrap_or(0);
            if got == 0 {
                let _ = tx.send(peaks);
                return;
            }
            peaks = widen(widen(peaks, &l[..got]), &r[..got]);
        }
        if tx.send(peaks).is_err() {
            return;
        }
    }
}

fn preview_clips(app: &mut App, clips: Vec<Clip>) {
    if !app.history.owns_gesture(OWNER) {
        let _ = app.history.begin_gesture(OWNER);
    }
    for c in clips {
        if let Err(e) = app.history.preview(OWNER, &mut app.project, Command::UpdateClip { clip: c }) {
            app.status_line = format!("Edit rejected: {e}");
        }
    }
}

fn commit(app: &mut App) {
    if app.history.owns_gesture(OWNER) {
        let _ = app.history.commit_gesture(OWNER);
        app.recompile();
    }
}

/// Clone a pattern under new ids (Make unique).
fn clone_pattern(p: &Pattern, n: usize) -> Pattern {
    p.duplicate(format!("{} copy {n}", p.name))
}

pub(crate) fn show(app: &mut App, ui: &mut egui::Ui) {
    let mut cmds: Vec<Command> = Vec::new();
    ui.horizontal_wrapped(|ui| {
        ui.heading("Playlist");
        if ui.button("+ Track").clicked() {
            let n = app.project.tracks.len() + 1;
            cmds.push(Command::AddTrack {
                track: Track { id: TrackId::new(), name: format!("Track {n}"), color: None, mute: false, solo: false, height: None, mixer_id: None },
                index: None,
            });
        }
        ui.separator();
        ui.label("Snap");
        egui::ComboBox::from_id_salt("pl-snap").selected_text(app.playlist.snap.label()).show_ui(ui, |ui| {
            for s in Snap::ALL {
                ui.selectable_value(&mut app.playlist.snap, s, s.label());
            }
        });
        ui.separator();
        let sel = app.playlist.selection.len();
        if ui.add_enabled(sel > 0, egui::Button::new("Split at playhead")).on_hover_text("S (when typing keys are off)").clicked() {
            split_selected(app, &mut cmds);
        }
        if ui.add_enabled(sel > 0, egui::Button::new("Make unique")).on_hover_text("Clone the pattern of the selected clip(s) so edits no longer affect other clips").clicked() {
            make_unique(app, &mut cmds);
        }
        if ui.add_enabled(sel > 0, egui::Button::new("Delete")).clicked() {
            for id in app.playlist.selection.drain() {
                cmds.push(Command::RemoveClip { id });
            }
        }
        ui.separator();
        let lp = app.project.r#loop;
        match lp {
            Some(l) => {
                ui.label(
                    egui::RichText::new(format!(
                        "Loop {}–{}{}",
                        fmt_bar(l.start_tick.0, bar_ticks(app)),
                        fmt_bar(l.end_tick.0, bar_ticks(app)),
                        if l.enabled { "" } else { " (off)" }
                    ))
                    .color(theme::TEXT_SECONDARY),
                );
                if ui.small_button("clear").clicked() {
                    cmds.push(Command::SetLoop { range: None });
                }
            }
            None => {
                ui.label(egui::RichText::new("Drag on the ruler to set a loop / export range").color(theme::TEXT_SECONDARY));
            }
        }
        ui.label(
            egui::RichText::new(
                "Click in a track: paint the selected pattern · drag clips to move (Ctrl copies) · edges trim/resize · right-click: delete · double-click track name: rename",
            )
            .color(theme::TEXT_SECONDARY)
            .small(),
        );
    });
    let grid = app.playlist.snap.ticks(bar_ticks(app), PPQ);
    let avail = ui.available_size();
    let tracks = app.project.tracks.clone();
    let total_h = (RULER_H + MARKER_H + TRACK_H * tracks.len().max(1) as f32 + 8.0).max(avail.y.min(600.0)).max(160.0);
    let (full, _) = ui.allocate_exact_size(vec2(avail.x.max(300.0), total_h), Sense::hover());
    let resp = ui.interact(full, egui::Id::unique("playlist-surface"), Sense::click_and_drag());
    let painter = ui.painter_at(full);
    painter.rect_filled(full, 3.0, theme::BACKGROUND);
    let lanes_rect = Rect::from_min_max(pos2(full.min.x + HEADER_W, full.min.y + RULER_H + MARKER_H), full.max);
    let ruler_rect = Rect::from_min_max(pos2(lanes_rect.min.x, full.min.y), pos2(full.max.x, full.min.y + RULER_H));
    let marker_rect = Rect::from_min_max(pos2(lanes_rect.min.x, ruler_rect.max.y), pos2(full.max.x, lanes_rect.min.y));

    // scroll / zoom
    if ui.rect_contains_pointer(full) {
        let (scroll, zoom, mods, ptr) = ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta(), i.modifiers, i.pointer.hover_pos()));
        let st = &mut app.playlist;
        if zoom != 1.0 {
            if let Some(p) = ptr {
                let tick_at = st.scroll_tick + (p.x - lanes_rect.min.x) / st.px_per_tick;
                st.px_per_tick = (st.px_per_tick * zoom).clamp(2.0 / PPQ as f32, 400.0 / PPQ as f32);
                st.scroll_tick = (tick_at - (p.x - lanes_rect.min.x) / st.px_per_tick).max(0.0);
            }
        } else if scroll != egui::Vec2::ZERO && !mods.command {
            let dx = if mods.shift { scroll.y } else { scroll.x + if scroll.x == 0.0 { scroll.y } else { 0.0 } };
            st.scroll_tick = (st.scroll_tick - dx / st.px_per_tick).max(0.0);
        }
    }
    let (scroll_tick, ppt) = (app.playlist.scroll_tick, app.playlist.px_per_tick);
    let x_of = |tick: i64| lanes_rect.min.x + (tick as f32 - scroll_tick) * ppt;
    let tick_at = |x: f32| (scroll_tick + (x - lanes_rect.min.x) / ppt).floor() as i64;
    let row_of = |y: f32| ((y - lanes_rect.min.y) / TRACK_H).floor() as i32;
    let row_rect =
        |i: usize| Rect::from_min_max(pos2(lanes_rect.min.x, lanes_rect.min.y + i as f32 * TRACK_H), pos2(lanes_rect.max.x, lanes_rect.min.y + (i + 1) as f32 * TRACK_H));
    let clip_rect = |c: &Clip| {
        let row = tracks.iter().position(|t| t.id == c.track_id).unwrap_or(0);
        let r = row_rect(row);
        Rect::from_min_max(pos2(x_of(c.start_tick.0), r.min.y + 3.0), pos2(x_of(c.end_tick().0).max(x_of(c.start_tick.0) + 4.0), r.max.y - 3.0))
    };
    let bar_t = bar_ticks(app);
    let last_tick = tick_at(full.max.x) + 1;

    // ruler with bars
    painter.rect_filled(ruler_rect, 0.0, theme::PANEL);
    let mut bar = (scroll_tick as i64) / bar_t;
    let label_every = ((40.0 / (bar_t as f32 * ppt)).ceil() as i64).max(1);
    while bar * bar_t <= last_tick {
        let x = x_of(bar * bar_t);
        painter.line_segment([pos2(x, ruler_rect.min.y + 12.0), pos2(x, ruler_rect.max.y)], Stroke::new(1.0, theme::BORDER));
        if bar % label_every == 0 {
            painter.text(pos2(x + 3.0, ruler_rect.min.y + 2.0), egui::Align2::LEFT_TOP, format!("{}", bar + 1), egui::FontId::proportional(11.0), theme::TEXT);
        }
        bar += 1;
    }
    // loop range
    if let Some(l) = app.project.r#loop {
        let r = Rect::from_min_max(pos2(x_of(l.start_tick.0), ruler_rect.min.y), pos2(x_of(l.end_tick.0), ruler_rect.max.y)).intersect(ruler_rect);
        painter.rect_filled(r, 0.0, if l.enabled { theme::ACCENT.linear_multiply(0.35) } else { theme::TEXT_SECONDARY.linear_multiply(0.2) });
    }
    // marker row: tempo (top half) and meter markers. The row's own interaction (right-click to
    // add) is registered first so the markers drawn on it sit on top and get their clicks.
    let marker_resp = ui.interact(marker_rect, ui.scope_id().with("marker-row"), Sense::click());
    painter.rect_filled(marker_rect, 0.0, theme::PANEL.linear_multiply(0.8));
    let mut marker_hit: Option<(bool, usize)> = None;
    for (i, t) in app.project.tempo.iter().enumerate() {
        let x = x_of(t.tick.0);
        if x < marker_rect.min.x - 60.0 || x > marker_rect.max.x {
            continue;
        }
        let label = format!("{:.1} BPM", t.us_per_quarter.bpm().0);
        let w = label.len() as f32 * 6.0 + 8.0;
        let r = Rect::from_min_size(pos2(x, marker_rect.min.y + 1.0), vec2(w, MARKER_H - 2.0));
        let mr = ui.interact(r, marker_id(true, i), Sense::click());
        painter.rect(r, 2.0, theme::WARNING.linear_multiply(if mr.hovered() { 0.5 } else { 0.3 }), Stroke::new(1.0, theme::WARNING), egui::StrokeKind::Inside);
        painter.text(r.left_center() + vec2(4.0, 0.0), egui::Align2::LEFT_CENTER, label, egui::FontId::proportional(10.0), theme::TEXT);
        if mr.clicked() {
            marker_hit = Some((true, i));
        }
        mr.on_hover_text("Tempo change: click to edit");
    }
    for (i, m) in app.project.meter.iter().enumerate() {
        let x = x_of(m.tick.0);
        if x < marker_rect.min.x - 60.0 || x > marker_rect.max.x {
            continue;
        }
        let label = format!("{}/{}", m.numerator, m.denominator);
        let r = Rect::from_min_size(pos2(x + 2.0, marker_rect.min.y + 1.0), vec2(30.0, MARKER_H - 2.0));
        // put meter markers after any tempo label at the same tick
        let shift = app.project.tempo.iter().any(|t| t.tick == m.tick) as i32 as f32 * 70.0;
        let r = r.translate(vec2(shift, 0.0));
        let mr = ui.interact(r, marker_id(false, i), Sense::click());
        painter.rect(
            r,
            2.0,
            Color32::from_rgb(0x7F, 0xA8, 0xE6).linear_multiply(if mr.hovered() { 0.5 } else { 0.3 }),
            Stroke::new(1.0, Color32::from_rgb(0x7F, 0xA8, 0xE6)),
            egui::StrokeKind::Inside,
        );
        painter.text(r.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::proportional(10.0), theme::TEXT);
        if mr.clicked() {
            marker_hit = Some((false, i));
        }
        mr.on_hover_text("Time signature: click to edit");
    }
    if let Some((tempo, index)) = marker_hit {
        let (bpm, numerator, denominator, tick) = if tempo {
            let t = &app.project.tempo[index];
            (t.us_per_quarter.bpm().0, 4, 4, t.tick.0)
        } else {
            let m = &app.project.meter[index];
            (120.0, m.numerator, m.denominator, m.tick.0)
        };
        app.playlist.marker_edit = Some(MarkerEdit { tempo, tick, bpm, numerator, denominator });
    }
    // marker row right-click: add markers where the right-click happened (not where the
    // pointer is when an entry is clicked, which is to the right of it)
    if marker_resp.secondary_clicked()
        && let Some(p) = marker_resp.interact_pointer_pos()
    {
        app.playlist.marker_menu_tick = Some(snap_round(tick_at(p.x), Some(bar_t)).max(0));
    }
    let menu_tick = app.playlist.marker_menu_tick;
    marker_resp.context_menu(|ui| {
        let at = menu_tick.unwrap_or(0);
        ui.label(format!("At bar {}", at / bar_t + 1));
        if ui.button("Add tempo change here").clicked() {
            let mut tempo = app.project.tempo.clone();
            let current = app.project.tempo_map().map(|m| m.tempo_at(Tick(at))).unwrap_or(UsPerQuarter(500_000));
            tempo.retain(|t| t.tick.0 != at);
            tempo.push(TempoPoint { tick: Tick(at), us_per_quarter: current });
            tempo.sort_by_key(|t| t.tick.0);
            cmds.push(Command::SetTempoMap { tempo });
            ui.close();
        }
        if ui.button("Add time signature here").clicked() {
            let mut meter = app.project.meter.clone();
            let cur = app.project.meter.iter().rev().find(|m| m.tick.0 <= at).map(|m| (m.numerator, m.denominator)).unwrap_or((4, 4));
            meter.retain(|m| m.tick.0 != at);
            meter.push(MeterPoint { tick: Tick(at), numerator: cur.0, denominator: cur.1 });
            meter.sort_by_key(|m| m.tick.0);
            cmds.push(Command::SetMeterMap { meter });
            ui.close();
        }
    });
    marker_resp.on_hover_text("Tempo / time signature markers (right-click to add)");

    // track headers + lanes
    let mut rename_commit: Option<(TrackId, String)> = None;
    for (i, t) in tracks.iter().enumerate() {
        let r = row_rect(i);
        if r.min.y > full.max.y {
            break;
        }
        let header = Rect::from_min_max(pos2(full.min.x, r.min.y), pos2(lanes_rect.min.x - 2.0, r.max.y));
        painter.rect_filled(header, 0.0, theme::PANEL);
        painter.rect_filled(r, 0.0, if i % 2 == 0 { theme::BACKGROUND } else { theme::PANEL.linear_multiply(0.5) });
        painter.line_segment([r.left_bottom(), r.right_bottom()], Stroke::new(1.0, theme::BORDER));
        painter.rect_filled(Rect::from_min_size(header.min, vec2(4.0, header.height())), 0.0, track_color(t, i));
        // name (double-click renames)
        let name_rect = Rect::from_min_max(pos2(header.min.x + 8.0, header.min.y + 4.0), pos2(header.max.x - 4.0, header.min.y + 22.0));
        let editing = app.playlist.rename.as_ref().is_some_and(|(id, _)| *id == t.id);
        if editing {
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(name_rect));
            // (left by the user, not by a file window holding the main window: the name waits)
            let takes_keys = app.main_window_takes_keys(ui.ctx());
            if let Some((_, name)) = app.playlist.rename.as_mut() {
                let te = child.add(egui::TextEdit::singleline(name).desired_width(name_rect.width()));
                if std::mem::take(&mut app.playlist.rename_focus) {
                    te.request_focus();
                }
                if app.suspended_fields.left_by_the_user(takes_keys, &te) {
                    let n = name.trim().to_owned();
                    if !n.is_empty() && n != t.name {
                        rename_commit = Some((t.id, n));
                    }
                    app.playlist.rename = None;
                }
            }
        } else {
            painter.text(name_rect.left_center(), egui::Align2::LEFT_CENTER, &t.name, egui::FontId::proportional(12.0), theme::TEXT);
            let nr = ui.interact(name_rect, ui.scope_id().with(("track-name", t.id)), Sense::click());
            if nr.double_clicked() {
                app.playlist.rename = Some((t.id, t.name.clone()));
                app.playlist.rename_focus = true;
            }
            nr.on_hover_text("Double-click to rename");
        }
        // mute / solo / delete
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(Rect::from_min_max(pos2(header.min.x + 8.0, header.min.y + 26.0), pos2(header.max.x - 4.0, header.max.y - 2.0)))
                .layout(egui::Layout::left_to_right(egui::Align::Min)),
        );
        child.spacing_mut().item_spacing = vec2(3.0, 0.0);
        let mut mute = t.mute;
        if child.toggle_value(&mut mute, "M").on_hover_text("Mute track").changed() {
            cmds.push(Command::SetTrackMute { id: t.id, mute });
        }
        let mut solo = t.solo;
        if child.toggle_value(&mut solo, "S").on_hover_text("Solo track: only soloed tracks play (automation clips keep playing)").changed() {
            cmds.push(Command::SetTrackSolo { id: t.id, solo });
        }
        let mut armed = app.record.armed_track == Some(t.id);
        if child.toggle_value(&mut armed, "R").on_hover_text("Arm for audio recording: with Rec on and an input device open, Play records the input onto this track").changed() {
            app.record.armed_track = armed.then_some(t.id);
        }
        if armed && app.input_open() {
            super::recording::input_meter(app, &mut child, 40.0);
        }
        if child.small_button("×").on_hover_text("Delete track and its clips (undoable)").clicked() {
            let clips: Vec<Command> = app.project.clips.iter().filter(|c| c.track_id == t.id).map(|c| Command::RemoveClip { id: c.id }).collect();
            let mut all = clips;
            all.push(Command::RemoveTrack { id: t.id });
            cmds.push(Command::Batch { commands: all });
        }
        {
            let mixers = app.project.mixer.channels.clone();
            let master = app.project.mixer.master_id;
            let current = t.mixer_id.unwrap_or(master);
            let cur_name = mixers.iter().find(|m| m.id == current).map(|m| m.name.clone()).unwrap_or_else(|| "Master".into());
            let short: String = cur_name.chars().take(6).collect();
            egui::ComboBox::from_id_salt(("track-mixer", t.id)).selected_text(short).width(52.0).show_ui(&mut child, |ui| {
                for m in &mixers {
                    if ui.selectable_label(m.id == current, &m.name).on_hover_text("Audio clips on this track play into this mixer channel").clicked() {
                        cmds.push(Command::SetTrackMixer { id: t.id, mixer_id: if m.id == master { None } else { Some(m.id) } });
                    }
                }
            });
        }
        // grid lines
        let mut b = (scroll_tick as i64) / bar_t;
        while b * bar_t <= last_tick {
            let x = x_of(b * bar_t);
            painter.line_segment([pos2(x, r.min.y), pos2(x, r.max.y)], Stroke::new(1.0, theme::BORDER.linear_multiply(0.6)));
            if bar_t as f32 * ppt > 60.0 {
                for q in 1..(bar_t / PPQ).max(1) {
                    let qx = x_of(b * bar_t + q * PPQ);
                    painter.line_segment([pos2(qx, r.min.y), pos2(qx, r.max.y)], Stroke::new(1.0, theme::BORDER.linear_multiply(0.25)));
                }
            }
            b += 1;
        }
    }
    if let Some((id, name)) = rename_commit {
        cmds.push(Command::RenameTrack { id, name });
    }
    if tracks.is_empty() {
        painter.text(
            lanes_rect.min + vec2(12.0, 12.0),
            egui::Align2::LEFT_TOP,
            "No tracks yet — press + Track, then click in the lane to place the selected pattern.",
            egui::FontId::proportional(13.0),
            theme::TEXT_SECONDARY,
        );
    }
    // clips
    let clips = clips_as_played(app);
    let selection = app.playlist.selection.clone();
    for c in &clips {
        let Some(row) = tracks.iter().position(|t| t.id == c.track_id) else { continue };
        let cr = clip_rect(c);
        if !cr.intersects(lanes_rect) {
            continue;
        }
        let col = track_color(&tracks[row], row);
        let cr_vis = cr.intersect(lanes_rect);
        let muted = c.muted;
        painter.rect_filled(cr_vis, 3.0, if muted { col.linear_multiply(0.25) } else { col.linear_multiply(0.55) });
        painter.rect_stroke(
            cr_vis,
            3.0,
            Stroke::new(if selection.contains(&c.id) { 2.0 } else { 1.0 }, if selection.contains(&c.id) { theme::TEXT } else { col }),
            egui::StrokeKind::Inside,
        );
        let th = if let ClipContent::Audio { asset_id, .. } = &c.content { thumbnail(app, asset_id) } else { None };
        if app.playlist.waveform_read.is_some() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(30));
        }
        let (name, mini): (String, Option<&Pattern>) = match &c.content {
            ClipContent::Pattern { pattern_id, looped, .. } => {
                let p = app.project.pattern(*pattern_id);
                (format!("{}{}", p.map(|p| p.name.clone()).unwrap_or_else(|| "?".into()), if *looped { " (loop)" } else { "" }), p)
            }
            ClipContent::Audio { asset_id, .. } => {
                (app.project.assets.iter().find(|a| &a.id == asset_id).map(|a| a.source_name.clone()).unwrap_or_else(|| "audio (missing asset)".into()), None)
            }
            ClipContent::Automation { curve_id, .. } => {
                (app.project.automation.iter().find(|a| a.id == *curve_id).map(|a| format!("~ {}", a.name)).unwrap_or_else(|| "automation".into()), None)
            }
        };
        painter.text(cr_vis.left_top() + vec2(4.0, 2.0), egui::Align2::LEFT_TOP, name, egui::FontId::proportional(10.0), theme::TEXT);
        // waveform thumbnail (source frames mapped onto the clip's ticks)
        if let ClipContent::Audio { asset_id, source_offset_frames, source_length_frames, playback_rate, gain_db, .. } = &c.content
            && let Some(th) = th
        {
            let total = asset_frames(app, asset_id).unwrap_or(*source_offset_frames + *source_length_frames).max(1) as f32;
            let area = Rect::from_min_max(pos2(cr_vis.min.x, cr.min.y + 14.0), pos2(cr_vis.max.x, cr.max.y - 2.0));
            let mid = area.center().y;
            let half = area.height() * 0.5;
            let rate = audio_rate(app, asset_id, *playback_rate) as f32;
            let out_frames = *source_length_frames as f32 / rate;
            let g = gain_db.to_linear() as f32;
            let mut x = area.min.x;
            while x < area.max.x {
                let t0 = (tick_at(x) - c.start_tick.0) as f32 / c.length_ticks.0.max(1) as f32;
                let t1 = (tick_at(x + 2.0) - c.start_tick.0) as f32 / c.length_ticks.0.max(1) as f32;
                let s0 = (*source_offset_frames as f32 + t0.clamp(0.0, 1.0) * out_frames * rate) / total;
                let s1 = (*source_offset_frames as f32 + t1.clamp(0.0, 1.0) * out_frames * rate) / total;
                let (b0, b1) = ((s0 * th.len() as f32) as usize, ((s1 * th.len() as f32) as usize).max((s0 * th.len() as f32) as usize + 1));
                let (mut lo, mut hi) = (0.0f32, 0.0f32);
                for b in b0.min(th.len() - 1)..b1.min(th.len()) {
                    lo = lo.min(th[b].0);
                    hi = hi.max(th[b].1);
                }
                let (lo, hi) = ((lo * g).clamp(-1.0, 1.0), (hi * g).clamp(-1.0, 1.0));
                painter.line_segment([pos2(x, mid - hi * half), pos2(x, mid - lo * half)], Stroke::new(2.0, theme::TEXT.linear_multiply(0.75)));
                x += 2.0;
            }
        }
        // automation curve preview
        if let ClipContent::Automation { curve_id, source_offset_ticks, .. } = &c.content
            && let Some(curve) = app.project.automation.iter().find(|a| a.id == *curve_id)
        {
            let area = Rect::from_min_max(pos2(cr_vis.min.x, cr.min.y + 14.0), pos2(cr_vis.max.x, cr.max.y - 2.0));
            let mut poly = Vec::new();
            let mut x = area.min.x;
            while x <= area.max.x {
                let t = tick_at(x) - c.start_tick.0 + source_offset_ticks.0;
                if let Some(v) = rawdawg_audio_engine::schedule::Schedule::curve_value(curve, t) {
                    poly.push(pos2(x, area.max.y - v * area.height()));
                }
                x += 3.0;
            }
            if poly.len() > 1 {
                painter.add(egui::Shape::line(poly, Stroke::new(1.5, theme::TEXT.linear_multiply(0.9))));
            }
        }
        // note miniatures
        if let (Some(p), ClipContent::Pattern { source_offset_ticks, looped, .. }) = (mini, &c.content) {
            let area = Rect::from_min_max(pos2(cr.min.x, cr.min.y + 14.0), pos2(cr.max.x, cr.max.y - 2.0));
            let notes: Vec<(i64, i64, u8)> = p.lanes.iter().flat_map(|l| l.notes.iter().map(|n| (n.tick.0, n.duration_ticks.0, n.pitch))).collect();
            if !notes.is_empty() {
                let (lo, hi) = notes.iter().fold((127u8, 0u8), |(lo, hi), n| (lo.min(n.2), hi.max(n.2)));
                let span = (hi - lo).max(4) as f32;
                let plen = p.length_ticks.0.max(1);
                let reps = if *looped { (c.length_ticks.0 + source_offset_ticks.0 + plen - 1) / plen } else { 1 };
                for rep in 0..reps.min(64) {
                    for (tick, dur, pitch) in &notes {
                        let t0 = tick + rep * plen - source_offset_ticks.0;
                        if t0 < 0 || t0 >= c.length_ticks.0 {
                            continue;
                        }
                        let t1 = (t0 + dur).min(c.length_ticks.0);
                        let y = area.max.y - (*pitch as f32 - lo as f32) / span * area.height();
                        let nr = Rect::from_min_max(pos2(x_of(c.start_tick.0 + t0), y - 1.5), pos2(x_of(c.start_tick.0 + t1).max(x_of(c.start_tick.0 + t0) + 1.0), y + 1.5))
                            .intersect(cr_vis);
                        if nr.is_positive() {
                            painter.rect_filled(nr, 0.0, theme::TEXT.linear_multiply(0.8));
                        }
                    }
                }
                if *looped && reps > 1 {
                    for rep in 1..reps.min(64) {
                        let x = x_of(c.start_tick.0 + rep * plen - source_offset_ticks.0);
                        if x > cr_vis.min.x && x < cr_vis.max.x {
                            painter.line_segment([pos2(x, area.min.y), pos2(x, area.max.y)], Stroke::new(1.0, theme::BACKGROUND));
                        }
                    }
                }
            }
        }
    }
    // playhead
    if let Some(tick) = app.playhead_tick()
        && app.transport_mode == TransportMode::Song
    {
        let x = x_of(tick);
        if x >= lanes_rect.min.x && x <= full.max.x {
            painter.line_segment([pos2(x, full.min.y), pos2(x, full.max.y)], Stroke::new(1.5, theme::WARNING));
        }
    }

    // --- interaction ---
    let mods = ui.input(|i| i.modifiers);
    let ptr = PointerState::read(ui);
    let over = resp.contains_pointer();
    let pointer = ptr.pos;
    let egrid = if mods.alt { None } else { grid };
    let hit = |p: Pos2| clips.iter().rev().find(|c| clip_rect(c).contains(p)).cloned();
    // a file dragged over a lane lands as an audio clip there (see App::step)
    app.playlist.drop_target = None;
    let dragging_files = ui.input(|i| !i.raw.hovered_files.is_empty());
    if dragging_files
        && let Some(p) = ui.input(|i| i.pointer.hover_pos())
        && lanes_rect.contains(p)
        && let Some(track) = tracks.get(row_of(p.y).max(0) as usize)
    {
        app.playlist.drop_target = Some((track.id, snap_tick(tick_at(p.x), egrid).max(0)));
        let r = row_rect(row_of(p.y).max(0) as usize);
        painter.rect_stroke(r, 0.0, Stroke::new(2.0, theme::ACCENT), egui::StrokeKind::Inside);
        let x = x_of(snap_tick(tick_at(p.x), egrid).max(0));
        painter.line_segment([pos2(x, r.min.y), pos2(x, r.max.y)], Stroke::new(2.0, theme::ACCENT));
    }
    if let Some(asset) = app.playlist.place_asset.clone() {
        let name = app.project.assets.iter().find(|a| a.id == asset).map(|a| a.source_name.clone()).unwrap_or_default();
        app.playlist.hover = format!("Click in a track to place “{name}” as an audio clip (Esc cancels)");
    }
    let selected_pattern = app.project.selected_pattern.or_else(|| app.project.patterns.first().map(|p| p.id));
    app.playlist.hover = String::new();
    if let Some(p) = resp.hover_pos()
        && lanes_rect.contains(p)
        && let Some(c) = hit(p)
    {
        app.playlist.hover = format!("{} → {} ({} bars)", fmt_bar(c.start_tick.0, bar_t), fmt_bar(c.end_tick().0, bar_t), c.length_ticks.0 as f32 / bar_t as f32);
    }

    // ruler: click seeks, drag sets the loop range
    if ptr.primary_pressed
        && over
        && let Some(p) = pointer
        && ruler_rect.contains(p)
    {
        let t = snap_tick(tick_at(p.x), egrid).max(0);
        app.playlist.gesture = Some(Gesture::LoopRange { start_tick: t });
    }
    // double-click an automation clip: open its curve
    if resp.double_clicked()
        && let Some(p) = pointer
        && let Some(c) = hit(p)
        && let ClipContent::Automation { curve_id, .. } = &c.content
    {
        app.automation.curve = Some(*curve_id);
        app.editor_view = super::EditorView::Automation;
    }
    // lanes: primary press
    if ptr.primary_pressed
        && over
        && let Some(p) = pointer
        && lanes_rect.contains(p)
    {
        app.key_target = super::KeyTarget::Playlist;
        let st = &mut app.playlist;
        let armed = st.place_asset.clone();
        match hit(p) {
            Some(c) => {
                if mods.shift {
                    if !st.selection.remove(&c.id) {
                        st.selection.insert(c.id);
                    }
                } else if !st.selection.contains(&c.id) {
                    st.selection.clear();
                    st.selection.insert(c.id);
                }
                let sel: Vec<Clip> = clips.iter().filter(|x| st.selection.contains(&x.id)).cloned().collect();
                let cr = clip_rect(&c);
                let t = tick_at(p.x);
                st.gesture = Some(if p.x > cr.max.x - 8.0 && cr.width() > 16.0 {
                    Gesture::ResizeEnd { orig: sel, anchor_tick: t }
                } else if p.x < cr.min.x + 8.0 && cr.width() > 16.0 {
                    Gesture::TrimStart { orig: sel, anchor_tick: t }
                } else {
                    Gesture::Move { orig: sel, anchor_tick: t, anchor_row: row_of(p.y), moved: false, copy: mods.command }
                });
            }
            None => {
                let row = row_of(p.y);
                if mods.command || tracks.is_empty() {
                    st.gesture = Some(Gesture::Box { start: p });
                } else if let (Some(track), Some(asset)) = (tracks.get(row.max(0) as usize), armed) {
                    // place the armed audio asset as a clip
                    let t = snap_tick(tick_at(p.x), egrid).max(0);
                    let track_id = track.id;
                    if place_audio_clip(app, &asset, track_id, t).is_none() {
                        app.status_line = "That sample cannot be read; re-import it".into();
                    }
                } else if let (Some(track), Some(pid)) = (tracks.get(row.max(0) as usize), selected_pattern) {
                    // paint the selected pattern as a clip
                    let plen = app.project.pattern(pid).map(|p| p.length_ticks.0).unwrap_or(PPQ * 4).max(1);
                    let t = snap_tick(tick_at(p.x), egrid).max(0);
                    let clip = Clip {
                        split_from: None,
                        id: ClipId::new(),
                        track_id: track.id,
                        start_tick: Tick(t),
                        length_ticks: Tick(plen),
                        muted: false,
                        content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick::ZERO, looped: false },
                    };
                    st.selection.clear();
                    st.selection.insert(clip.id);
                    st.gesture = Some(Gesture::Paint { track: track.id, pattern: pid, last_tick: t });
                    cmds.push(Command::AddClip { clip });
                }
            }
        }
    }
    // secondary press on empty lane: erase gesture (right-click on a clip opens its menu)
    if ptr.secondary_pressed
        && over
        && let Some(p) = pointer
        && lanes_rect.contains(p)
        && hit(p).is_none()
    {
        app.playlist.gesture = Some(Gesture::Erase);
    }
    // drag updates (while a button is held)
    if ptr.any_down()
        && !ptr.primary_pressed
        && !ptr.secondary_pressed
        && app.playlist.gesture.is_some()
        && let Some(p) = pointer
    {
        match app.playlist.gesture.as_mut() {
            Some(Gesture::Move { orig, anchor_tick, anchor_row, moved, copy }) => {
                let dt_raw = tick_at(p.x) - *anchor_tick;
                let drow = row_of(p.y) - *anchor_row;
                if dt_raw != 0 || drow != 0 {
                    *moved = true;
                }
                if *moved {
                    let first = orig.iter().map(|c| c.start_tick.0).min().unwrap_or(0);
                    let dt = snap_tick(first + dt_raw, egrid) - first;
                    let copy = *copy;
                    let updated: Vec<Clip> = orig
                        .iter()
                        .map(|c| {
                            let row = tracks.iter().position(|t| t.id == c.track_id).unwrap_or(0) as i32 + drow;
                            let track_id = tracks.get(row.clamp(0, tracks.len() as i32 - 1) as usize).map(|t| t.id).unwrap_or(c.track_id);
                            Clip { start_tick: Tick((c.start_tick.0 + dt).max(0)), track_id, ..c.clone() }
                        })
                        .collect();
                    if copy {
                        // copies are created on release; show the originals moving as a preview
                        preview_clips(app, updated);
                    } else {
                        preview_clips(app, updated);
                    }
                }
            }
            Some(Gesture::ResizeEnd { orig, anchor_tick }) => {
                let (orig, anchor_tick) = (orig.clone(), *anchor_tick);
                let dt = tick_at(p.x) - anchor_tick;
                let updated: Vec<Clip> = orig
                    .iter()
                    .map(|c| {
                        let end = snap_round(c.end_tick().0 + dt, egrid).max(c.start_tick.0 + egrid.unwrap_or(PPQ / 4).max(1));
                        audio_bounds_from_ticks(app, c, Clip { length_ticks: Tick(end - c.start_tick.0), ..c.clone() })
                    })
                    .collect();
                preview_clips(app, updated);
            }
            Some(Gesture::TrimStart { orig, anchor_tick }) => {
                let (orig, anchor_tick) = (orig.clone(), *anchor_tick);
                let dt = tick_at(p.x) - anchor_tick;
                let updated: Vec<Clip> = orig
                    .iter()
                    .map(|c| {
                        // a clip shorter than a grid step has no room for one: its start may stay
                        let last = (c.end_tick().0 - egrid.unwrap_or(PPQ / 4).max(1)).max(c.start_tick.0);
                        let start = snap_round(c.start_tick.0 + dt, egrid).clamp(0, last);
                        let shift = start - c.start_tick.0;
                        let content = match &c.content {
                            ClipContent::Pattern { pattern_id, source_offset_ticks, looped } => {
                                ClipContent::Pattern { pattern_id: *pattern_id, source_offset_ticks: Tick((source_offset_ticks.0 + shift).max(0)), looped: *looped }
                            }
                            // an automation clip's curve stays where it was in time, as a pattern's notes do
                            ClipContent::Automation { curve_id, source_offset_ticks, looped } => {
                                ClipContent::Automation { curve_id: *curve_id, source_offset_ticks: Tick((source_offset_ticks.0 + shift).max(0)), looped: *looped }
                            }
                            other => other.clone(),
                        };
                        audio_bounds_from_ticks(app, c, Clip { start_tick: Tick(start), length_ticks: Tick(c.end_tick().0 - start), content, ..c.clone() })
                    })
                    .collect();
                preview_clips(app, updated);
            }
            Some(Gesture::Paint { track, pattern, last_tick }) => {
                let plen = app.project.pattern(*pattern).map(|p| p.length_ticks.0).unwrap_or(PPQ * 4).max(1);
                let t = snap_tick(tick_at(p.x), egrid).max(0);
                // brush: fill every pattern-length slot between the last painted tick and the pointer
                let (track, pattern, lt) = (*track, *pattern, *last_tick);
                let mut cursor = lt + plen;
                let mut new_last = lt;
                while cursor <= t {
                    if !clips.iter().any(|c| c.track_id == track && c.start_tick.0 < cursor + plen && c.end_tick().0 > cursor) {
                        let clip = Clip {
                            split_from: None,
                            id: ClipId::new(),
                            track_id: track,
                            start_tick: Tick(cursor),
                            length_ticks: Tick(plen),
                            muted: false,
                            content: ClipContent::Pattern { pattern_id: pattern, source_offset_ticks: Tick::ZERO, looped: false },
                        };
                        app.playlist.selection.insert(clip.id);
                        cmds.push(Command::AddClip { clip });
                    }
                    new_last = cursor;
                    cursor += plen;
                }
                if let Some(Gesture::Paint { last_tick, .. }) = app.playlist.gesture.as_mut() {
                    *last_tick = new_last;
                }
            }
            Some(Gesture::Erase) => {
                if lanes_rect.contains(p)
                    && let Some(c) = hit(p)
                {
                    app.playlist.selection.remove(&c.id);
                    cmds.push(Command::RemoveClip { id: c.id });
                }
            }
            Some(Gesture::Box { start }) => {
                let r = Rect::from_two_pos(*start, p);
                painter.rect(r, 0.0, theme::ACCENT.linear_multiply(0.15), Stroke::new(1.0, theme::ACCENT), egui::StrokeKind::Inside);
            }
            Some(Gesture::LoopRange { start_tick }) => {
                let t = snap_round(tick_at(p.x), egrid).max(0);
                let (a, b) = (*start_tick, t);
                let r = Rect::from_min_max(pos2(x_of(a.min(b)), ruler_rect.min.y), pos2(x_of(a.max(b)), ruler_rect.max.y));
                painter.rect_filled(r, 0.0, theme::ACCENT.linear_multiply(0.5));
            }
            None => {}
        }
    }
    // release
    if app.playlist.gesture.is_some() && (ptr.any_released() || !ptr.any_down()) {
        match app.playlist.gesture.take() {
            Some(Gesture::Box { start }) => {
                if let Some(p) = pointer {
                    let r = Rect::from_two_pos(start, p);
                    if !mods.shift {
                        app.playlist.selection.clear();
                    }
                    for c in &clips {
                        if clip_rect(c).intersects(r) {
                            app.playlist.selection.insert(c.id);
                        }
                    }
                }
            }
            Some(Gesture::LoopRange { start_tick }) => {
                if let Some(p) = pointer {
                    let t = snap_round(tick_at(p.x), egrid).max(0);
                    if t == start_tick {
                        // plain click: seek
                        app.seek(start_tick);
                    } else {
                        cmds.push(Command::SetLoop { range: Some(LoopRange { start_tick: Tick(start_tick.min(t)), end_tick: Tick(start_tick.max(t)), enabled: true }) });
                    }
                }
            }
            Some(Gesture::Move { moved: false, .. }) => {
                if app.history.owns_gesture(OWNER) {
                    let _ = app.history.cancel_gesture(OWNER, &mut app.project);
                }
            }
            Some(Gesture::Move { orig, copy: true, .. }) => {
                // Ctrl-drag copy: restore the originals and add the moved copies
                let moved: Vec<Clip> = app.project.clips.iter().filter(|c| orig.iter().any(|o| o.id == c.id)).cloned().collect();
                if app.history.owns_gesture(OWNER) {
                    let _ = app.history.cancel_gesture(OWNER, &mut app.project);
                }
                let copies = copy_clips(moved.into_iter().map(|c| (c, None)));
                app.playlist.selection = copies.iter().map(|c| c.id).collect();
                cmds.push(Command::Batch { commands: copies.into_iter().map(|clip| Command::AddClip { clip }).collect() });
            }
            Some(Gesture::Paint { .. }) | Some(Gesture::Erase) => {}
            Some(_) => commit(app),
            None => {}
        }
    }
    // clip context menu (right-click without drag): mute / loop / make unique / split / delete
    // any right-click on the surface decides the clip menu: a clip under it, or none (the ruler,
    // the header, an empty lane), so a menu never opens for an earlier clip
    if resp.secondary_clicked() {
        app.playlist.clip_menu = resp.interact_pointer_pos().filter(|p| lanes_rect.contains(*p)).and_then(|p| hit(p).map(|c| (c.id, snap_round(tick_at(p.x), egrid).max(0))));
    }
    let clip_menu_tick = app.playlist.clip_menu.map(|(_, t)| t);
    if let Some(c) = app.playlist.clip_menu.and_then(|(id, _)| clips.iter().find(|c| c.id == id).cloned()) {
        resp.clone().context_menu(|ui| {
            ui.label(egui::RichText::new("Clip").strong());
            let mut muted = c.muted;
            if ui.checkbox(&mut muted, "Muted").changed() {
                cmds.push(Command::UpdateClip { clip: Clip { muted, ..c.clone() } });
                ui.close();
            }
            if let ClipContent::Pattern { pattern_id, source_offset_ticks, looped } = &c.content {
                let mut lp = *looped;
                if ui.checkbox(&mut lp, "Loop pattern inside the clip").changed() {
                    cmds.push(Command::UpdateClip {
                        clip: Clip { content: ClipContent::Pattern { pattern_id: *pattern_id, source_offset_ticks: *source_offset_ticks, looped: lp }, ..c.clone() },
                    });
                    ui.close();
                }
                if ui.button("Make unique (clone pattern)").clicked() {
                    app.playlist.selection.clear();
                    app.playlist.selection.insert(c.id);
                    make_unique(app, &mut cmds);
                    ui.close();
                }
                if ui.button("Edit pattern in piano roll").clicked() {
                    cmds.push(Command::SelectPattern { id: Some(*pattern_id) });
                    app.editor_view = super::EditorView::PianoRoll;
                    ui.close();
                }
            }
            if let ClipContent::Audio {
                asset_id,
                source_offset_frames,
                source_length_frames,
                gain_db,
                fade_in_frames,
                fade_out_frames,
                playback_rate,
                fade_in_offset_frames,
                fade_out_offset_frames,
            } = &c.content
            {
                let rate = audio_rate(app, asset_id, *playback_rate);
                // what this clip plays of its fades (a split half plays part of a longer ramp)
                let ms = |frames: u64| frames as f64 / rate / app.project.sample_rate_hz.as_f64() * 1000.0;
                let (mut gain, mut fi, mut fo) =
                    (gain_db.0, ms(fade_in_frames.saturating_sub(*fade_in_offset_frames)), ms(fade_out_frames.saturating_sub(*fade_out_offset_frames)));
                let (fi0, fo0) = (fi, fo);
                let mut changed = false;
                ui.horizontal(|ui| {
                    ui.label("Gain");
                    changed |= ui.add(egui::DragValue::new(&mut gain).range(-48.0..=24.0).speed(0.5).suffix(" dB")).changed();
                });
                ui.horizontal(|ui| {
                    ui.label("Fade in");
                    changed |= ui.add(egui::DragValue::new(&mut fi).range(0.0..=5000.0).speed(5.0).suffix(" ms")).changed();
                    ui.label("out");
                    changed |= ui.add(egui::DragValue::new(&mut fo).range(0.0..=5000.0).speed(5.0).suffix(" ms")).changed();
                });
                if changed {
                    let to_src = |ms: f64| ((ms / 1000.0 * app.project.sample_rate_hz.as_f64() * rate).round() as u64).min(*source_length_frames);
                    // an edited fade is this clip's own, whole fade; an untouched one stays as it was
                    let (fade_in, in_off) = if fi != fi0 { (to_src(fi), 0) } else { (*fade_in_frames, *fade_in_offset_frames) };
                    let (fade_out, out_off) = if fo != fo0 { (to_src(fo), 0) } else { (*fade_out_frames, *fade_out_offset_frames) };
                    cmds.push(Command::UpdateClip {
                        clip: Clip {
                            content: ClipContent::Audio {
                                asset_id: asset_id.clone(),
                                source_offset_frames: *source_offset_frames,
                                source_length_frames: *source_length_frames,
                                gain_db: rawdawg_types::units::Db(gain),
                                fade_in_frames: fade_in,
                                fade_out_frames: fade_out,
                                playback_rate: *playback_rate,
                                fade_in_offset_frames: in_off,
                                fade_out_offset_frames: out_off,
                            },
                            ..c.clone()
                        },
                    });
                }
            }
            if let Some(at) = clip_menu_tick.filter(|t| *t > c.start_tick.0 && *t < c.end_tick().0)
                && ui.button(format!("Split here (bar {})", fmt_bar(at, bar_ticks(app)))).on_hover_text("Split this clip where you right-clicked").clicked()
            {
                split_clips_at(app, &mut cmds, std::slice::from_ref(&c), at);
                ui.close();
            }
            if ui.button("Split at playhead").clicked() {
                app.playlist.selection.clear();
                app.playlist.selection.insert(c.id);
                split_selected(app, &mut cmds);
                ui.close();
            }
            if matches!(c.content, ClipContent::Audio { .. })
                && ui
                    .button("Measure recording latency")
                    .on_hover_text("For a take of the metronome recorded through a loopback cable: where its clicks land, and the recording offset that puts them on the beat")
                    .clicked()
            {
                app.measure_take_latency(c.id);
                ui.close();
            }
            if ui.button("Delete").clicked() {
                cmds.push(Command::RemoveClip { id: c.id });
                ui.close();
            }
        });
    }
    // keys
    let text_focused = ui.memory(|m| m.focused().is_some());
    // (none while a file window holds the main window: `main_window_takes_keys`)
    if (ui.rect_contains_pointer(full) || app.key_target == super::KeyTarget::Playlist) && !text_focused && app.main_window_takes_keys(ui.ctx()) {
        // with typing keys on, S is a note (C#): it must not split clips as well
        let typing = app.typing_enabled && app.selected_channel.is_some();
        let (del, split, dup, all, esc) = ui.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::Delete),
                !typing && i.consume_key(egui::Modifiers::NONE, egui::Key::S),
                i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::CTRL, egui::Key::D)),
                i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::CTRL, egui::Key::A)),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
            )
        });
        if esc {
            cancel_gesture(app);
            app.playlist.selection.clear();
            app.playlist.place_asset = None;
        }
        if all {
            app.playlist.selection = clips.iter().map(|c| c.id).collect();
        }
        if del {
            for id in app.playlist.selection.drain() {
                cmds.push(Command::RemoveClip { id });
            }
        }
        if split {
            split_selected(app, &mut cmds);
        }
        if dup {
            let sel: Vec<Clip> = clips.iter().filter(|c| app.playlist.selection.contains(&c.id)).cloned().collect();
            if !sel.is_empty() {
                let first = sel.iter().map(|c| c.start_tick.0).min().unwrap_or(0);
                let last = sel.iter().map(|c| c.end_tick().0).max().unwrap_or(0);
                let span = match grid {
                    Some(g) => ((last - first + g - 1) / g).max(1) * g,
                    None => last - first,
                };
                let copies = copy_clips(sel.iter().map(|c| (c.clone(), Some(Tick(c.start_tick.0 + span)))));
                app.playlist.selection = copies.iter().map(|c| c.id).collect();
                cmds.push(Command::Batch { commands: copies.into_iter().map(|clip| Command::AddClip { clip }).collect() });
            }
        }
    }
    if !app.playlist.hover.is_empty() {
        resp.on_hover_text_at_pointer(app.playlist.hover.clone());
    }
    for c in cmds {
        app.apply(c);
    }
    marker_dialog(app, ui);
}

fn bar_ticks(app: &App) -> i64 {
    app.project.meter_map().ok().map(|m| m.bar_start_tick(1).0).filter(|t| *t > 0).unwrap_or(PPQ * 4)
}

fn fmt_bar(tick: i64, bar_ticks: i64) -> String {
    let bar = tick.div_euclid(bar_ticks) + 1;
    let rem = tick.rem_euclid(bar_ticks);
    if rem == 0 { format!("{bar}") } else { format!("{bar}.{}", rem / PPQ + 1) }
}

/// Split selected clips at the playhead (song position); pattern clips keep their source offset.
fn split_selected(app: &mut App, cmds: &mut Vec<Command>) {
    let Some(at) = app.playhead_tick() else { return };
    let sel: Vec<Clip> = clips_as_played(app).into_iter().filter(|c| app.playlist.selection.contains(&c.id)).collect();
    if sel.is_empty() {
        app.status_line = "Select a clip to split (click it), or right-click it and choose Split here".into();
        return;
    }
    if !sel.iter().any(|c| at > c.start_tick.0 && at < c.end_tick().0) {
        app.status_line = "Put the playhead inside the clip (click the ruler there) to split it".into();
        return;
    }
    split_clips_at(app, cmds, &sel, at);
}

/// Copies of `clips` with new ids (each at its new start, if given). A copy is a split's right
/// half only when its left half is copied with it: the copies keep that link between them, and
/// no other (a copy of a right half alone is a clip of its own).
pub(crate) fn copy_clips(clips: impl Iterator<Item = (Clip, Option<Tick>)>) -> Vec<Clip> {
    let clips: Vec<(Clip, Option<Tick>)> = clips.collect();
    let new_ids: std::collections::HashMap<ClipId, ClipId> = clips.iter().map(|(c, _)| (c.id, ClipId::new())).collect();
    clips
        .into_iter()
        .map(|(c, start)| Clip { id: new_ids[&c.id], start_tick: start.unwrap_or(c.start_tick), split_from: c.split_from.and_then(|l| new_ids.get(&l).copied()), ..c })
        .collect()
}

/// Split `clips` at tick `at` (clips that do not span it are left alone; one undo step).
pub(crate) fn split_clips_at(app: &mut App, cmds: &mut Vec<Command>, clips: &[Clip], at: i64) {
    let mut batch = Vec::new();
    let mut halves = Vec::new();
    for c in clips.iter().cloned() {
        if at <= c.start_tick.0 || at >= c.end_tick().0 {
            continue;
        }
        let shift = at - c.start_tick.0;
        // the right half continues where the left half stops: its source starts `shift` later
        let content = match &c.content {
            ClipContent::Pattern { pattern_id, source_offset_ticks, looped } => {
                ClipContent::Pattern { pattern_id: *pattern_id, source_offset_ticks: Tick(source_offset_ticks.0 + shift), looped: *looped }
            }
            ClipContent::Automation { curve_id, source_offset_ticks, looped } => {
                ClipContent::Automation { curve_id: *curve_id, source_offset_ticks: Tick(source_offset_ticks.0 + shift), looped: *looped }
            }
            other => other.clone(),
        };
        let left = Clip { length_ticks: Tick(shift), ..c.clone() };
        // (the right half records that it is one: a note of the left plays on into it, as before
        // the split, review 6416545368)
        let right = Clip { id: ClipId::new(), start_tick: Tick(at), length_ticks: Tick(c.end_tick().0 - at), content, split_from: Some(c.id), ..c.clone() };
        // an audio clip plays its source range: the two halves divide that range at the split
        // (in source frames, through the tempo and the playback rate); each half plays its part
        // of the fades: the left the rest of its fade-out ramp lying right of the cut, the right
        // its fade-in ramp from where the cut fell (no new fade at the cut)
        let (left, right) = match &c.content {
            ClipContent::Audio {
                asset_id,
                source_offset_frames,
                source_length_frames,
                gain_db,
                fade_in_frames,
                fade_out_frames,
                playback_rate,
                fade_in_offset_frames,
                fade_out_offset_frames,
            } => {
                let cut = (ticks_to_frames(app, c.start_tick.0, shift) * audio_rate_of(app, &c)).round().max(0.0) as u64;
                if cut >= *source_length_frames {
                    // the sample ends before the split: nothing to its right but silence
                    batch.push(Command::UpdateClip { clip: left });
                    continue;
                }
                // a ramp a half no longer reaches is no fade there
                let ramp = |frames: u64, offset: u64| if offset >= frames { (0, 0) } else { (frames, offset) };
                let audio = |offset: u64, length: u64, fade_in: (u64, u64), fade_out: (u64, u64)| ClipContent::Audio {
                    asset_id: asset_id.clone(),
                    source_offset_frames: offset,
                    source_length_frames: length,
                    gain_db: *gain_db,
                    fade_in_frames: fade_in.0,
                    fade_out_frames: fade_out.0,
                    playback_rate: *playback_rate,
                    fade_in_offset_frames: fade_in.1,
                    fade_out_offset_frames: fade_out.1,
                };
                let rest = source_length_frames - cut;
                (
                    Clip {
                        content: audio(*source_offset_frames, cut, ramp(*fade_in_frames, *fade_in_offset_frames), ramp(*fade_out_frames, fade_out_offset_frames + rest)),
                        ..left
                    },
                    Clip {
                        content: audio(source_offset_frames + cut, rest, ramp(*fade_in_frames, fade_in_offset_frames + cut), ramp(*fade_out_frames, *fade_out_offset_frames)),
                        ..right
                    },
                )
            }
            _ => (left, right),
        };
        app.playlist.selection.insert(right.id);
        // the right half goes just after the left in the clip list, where the clip was: on its
        // track the later clip's controller value plays at a shared moment, so a split keeps that
        let at_index = app.project.clips.iter().position(|x| x.id == left.id).map_or(usize::MAX, |i| i + 1);
        halves.push((at_index, left, right));
    }
    // a clip that carried on a clip split here carries on its new right half now, which ends
    // where it starts (review 6416545368's adversarial pass: it still named the left half, and
    // a second split cut its notes at the first), in the same undo step
    let renamed: std::collections::HashMap<ClipId, ClipId> = halves.iter().map(|(_, left, right): &(usize, Clip, Clip)| (left.id, right.id)).collect();
    let follow = |from: Option<ClipId>| from.map(|id| renamed.get(&id).copied().unwrap_or(id));
    for (_, left, _) in halves.iter_mut() {
        left.split_from = follow(left.split_from);
    }
    for x in app.project.clips.iter().filter(|x| !renamed.contains_key(&x.id) && x.split_from.is_some_and(|id| renamed.contains_key(&id))) {
        batch.push(Command::UpdateClip { clip: Clip { split_from: follow(x.split_from), ..x.clone() } });
    }
    // inserted from the last place back, so each index is still the one computed above
    halves.sort_by_key(|(i, _, _)| std::cmp::Reverse(*i));
    for (index, left, right) in halves {
        batch.push(Command::UpdateClip { clip: left });
        batch.push(Command::InsertClip { clip: right, index });
    }
    if batch.is_empty() {
        app.status_line = "The playhead is not inside a selected clip".into();
    } else {
        cmds.push(Command::Batch { commands: batch });
    }
}

/// Clone the pattern of every selected clip and point the clip at the clone.
pub(crate) fn make_unique(app: &mut App, cmds: &mut Vec<Command>) {
    let sel: Vec<Clip> = app.project.clips.iter().filter(|c| app.playlist.selection.contains(&c.id)).cloned().collect();
    let mut batch = Vec::new();
    let mut n = app.project.patterns.len();
    for c in sel {
        if let ClipContent::Pattern { pattern_id, source_offset_ticks, looped } = &c.content
            && let Some(p) = app.project.pattern(*pattern_id)
        {
            n += 1;
            let clone = clone_pattern(p, n);
            let new_id = clone.id;
            batch.push(Command::AddPattern { pattern: clone });
            // the pattern's own automation comes along (new ids), so the copy sounds the same
            for curve in app.project.automation.iter().filter(|c| c.pattern_id == Some(*pattern_id)) {
                let points = curve.points.iter().map(|pt| rawdawg_project::AutomationPoint { id: rawdawg_types::PointId::new(), ..*pt }).collect();
                batch.push(Command::AddAutomationCurve {
                    curve: rawdawg_project::AutomationCurve { id: rawdawg_types::CurveId::new(), pattern_id: Some(new_id), points, ..curve.clone() },
                });
            }
            batch.push(Command::UpdateClip {
                clip: Clip { content: ClipContent::Pattern { pattern_id: new_id, source_offset_ticks: *source_offset_ticks, looped: *looped }, ..c.clone() },
            });
        }
    }
    if !batch.is_empty() {
        cmds.push(Command::Batch { commands: batch });
    }
}

fn marker_dialog(app: &mut App, ui: &mut egui::Ui) {
    let Some(mut m) = app.playlist.marker_edit.take() else { return };
    // undone, or removed another way: the window goes with its marker
    let at = if m.tempo { app.project.tempo.iter().position(|t| t.tick.0 == m.tick) } else { app.project.meter.iter().position(|x| x.tick.0 == m.tick) };
    let Some(index) = at else { return };
    let mut open = true;
    let mut apply = false;
    let mut remove = false;
    let title = if m.tempo { "Tempo change" } else { "Time signature" };
    egui::Window::new(title).collapsible(false).resizable(false).open(&mut open).show(ui.ctx(), |ui| {
        ui.label(format!("At bar {}", fmt_bar(m.tick, bar_ticks(app))));
        if m.tempo {
            ui.add(egui::DragValue::new(&mut m.bpm).range(20.0..=400.0).speed(0.1).suffix(" BPM"));
        } else {
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut m.numerator).range(1..=32));
                ui.label("/");
                let mut d = m.denominator as usize;
                egui::ComboBox::from_id_salt("meter-den").selected_text(format!("{}", m.denominator)).show_ui(ui, |ui| {
                    for v in [1usize, 2, 4, 8, 16, 32] {
                        ui.selectable_value(&mut d, v, format!("{v}"));
                    }
                });
                m.denominator = d as u8;
            });
        }
        ui.horizontal(|ui| {
            if ui.button("Apply").clicked() {
                apply = true;
            }
            if index > 0 && ui.button("Remove").clicked() {
                remove = true;
            }
        });
    });
    if apply || remove {
        if m.tempo {
            let mut tempo = app.project.tempo.clone();
            if remove {
                tempo.remove(index);
            } else if let Some(t) = tempo.get_mut(index) {
                match UsPerQuarter::from_bpm(m.bpm) {
                    Ok(v) => t.us_per_quarter = v,
                    Err(e) => app.status_line = format!("Tempo rejected: {e}"),
                }
            }
            app.apply(Command::SetTempoMap { tempo });
        } else {
            let mut meter = app.project.meter.clone();
            if remove {
                meter.remove(index);
            } else if let Some(x) = meter.get_mut(index) {
                x.numerator = m.numerator;
                x.denominator = m.denominator;
            }
            app.apply(Command::SetMeterMap { meter });
        }
    } else if open {
        app.playlist.marker_edit = Some(m);
    }
}

/// Widget id of tempo marker `index` (`tempo`) or time-signature marker `index`.
pub(crate) fn marker_id(tempo: bool, index: usize) -> egui::Id {
    egui::Id::unique(("playlist-marker", tempo, index))
}
