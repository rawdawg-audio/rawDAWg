//! Offline rendering: a separate engine instance driven block by block, no
//! audio hardware. Uses exactly the same `Engine::render_block` as playback.

use crate::commands::{EngineCommand, TransportMode};
use crate::engine::Engine;
use crate::externals::{ExternalPlugins, NoExternals};
use crate::plan::{CompileError, compile_with};
use crate::publish_lock::HeldFolders;
use rawdawg_project::Project;
use rawdawg_project::place::Place;
use rawdawg_types::limits::EngineLimits;
use rawdawg_types::units::{SampleRate, Tick};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct OfflineOptions {
    pub mode: TransportMode,
    /// Start/end in ticks; `None` end = schedule end (pattern length or song end).
    pub start_tick: Tick,
    pub end_tick: Option<Tick>,
    /// Extra tail rendered after the end (seconds).
    pub tail_seconds: f64,
    pub block_frames: usize,
    /// Override the project sample rate.
    pub sample_rate: Option<SampleRate>,
    /// Bypass master protection (unprotected float export, explicit choice).
    pub unprotected: bool,
    pub metronome: bool,
    /// Project folder for resolving assets (samples, SoundFonts); `None` = no assets.
    pub project_dir: Option<std::path::PathBuf>,
}

impl OfflineOptions {
    /// The sample rate and the block size a render of `project` runs at.
    fn rate_and_block(&self, project: &Project) -> (SampleRate, usize) {
        (self.sample_rate.unwrap_or(project.sample_rate_hz), self.block_frames.clamp(1, EngineLimits::DEFAULT.max_block_frames as usize))
    }

    /// What a render of `project` prepares its processors for. The audio half of a hosted plugin
    /// that is made before the render ([`crate::externals::PreparedExternals`]) is activated for
    /// this: the render refuses one made for another rate or a smaller block.
    pub fn prepare_spec(&self, project: &Project) -> rawdawg_dsp::processor::PrepareSpec {
        let (rate, block) = self.rate_and_block(project);
        crate::plan::prepare_spec(rate, block, &EngineLimits::DEFAULT)
    }
}

impl Default for OfflineOptions {
    fn default() -> Self {
        Self {
            mode: TransportMode::Pattern,
            start_tick: Tick::ZERO,
            end_tick: None,
            tail_seconds: 1.0,
            block_frames: 256,
            sample_rate: None,
            unprotected: false,
            metronome: false,
            project_dir: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderStats {
    pub frames: usize,
    pub sample_rate: u32,
    pub peak: f32,
    pub clipped_samples: u64,
    pub nonfinite_blocks: u64,
    pub dropped_events: u64,
    /// Streamed-clip frames that were still missing after waiting (should be 0 offline).
    pub stream_dropouts: u64,
    /// What the file lacks, a line each: plugins the render had to do without, media files
    /// that could not be loaded. Only of what it was to play: what no note or clip of the chosen
    /// pattern, song or range reaches, or mute and solo keep out, is not missing from it.
    pub left_out: Vec<String>,
    /// The third-party plugins that played in it: those the render was given a processor for and
    /// that the chosen pattern, song or range plays (as `left_out` counts it). What one of them
    /// failed at is missing from the file; what another failed at is not.
    pub plugins_played: Vec<rawdawg_types::InstanceId>,
    /// Files of an earlier export that this one was to replace and that could not be removed
    /// (another program has them open): what was exported is complete, but they lie beside it.
    pub still_there: Vec<PathBuf>,
    pub render_seconds: f64,
    pub realtime_factor: f64,
}

impl RenderStats {
    /// What the user has to know about the file, a line each; none when it holds everything.
    pub fn warnings(&self) -> Vec<String> {
        let mut w = self.left_out.clone();
        if self.stream_dropouts > 0 {
            w.push(format!("{} frames of streamed audio files could not be read and are silent", self.stream_dropouts));
        }
        if self.nonfinite_blocks > 0 {
            w.push(format!("{} blocks had invalid samples and were silenced", self.nonfinite_blocks));
        }
        if self.dropped_events > 0 {
            w.push(format!("{} notes or controllers were dropped", self.dropped_events));
        }
        w
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error(transparent)]
    Compile(#[from] CompileError),
    #[error("nothing to render: empty range")]
    EmptyRange,
    #[error("render too long ({seconds:.0} s, limit {limit:.0} s)")]
    TooLong { seconds: f64, limit: f64 },
    #[error("could not write {path}: {source}")]
    Write { path: String, source: hound::Error },
    #[error("could not write {path}: {reason}")]
    WriteOther { path: String, reason: String },
    #[error("export cancelled")]
    Cancelled,
}

/// Audio export formats (IO-06). MP3 is import-only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Wav(WavFormat),
    Flac16,
    Flac24,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Wav(_) => "wav",
            ExportFormat::Flac16 | ExportFormat::Flac24 => "flac",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            ExportFormat::Wav(WavFormat::Pcm16) => "WAV 16-bit PCM",
            ExportFormat::Wav(WavFormat::Pcm24) => "WAV 24-bit PCM",
            ExportFormat::Wav(WavFormat::Float32) => "WAV 32-bit float",
            ExportFormat::Flac16 => "FLAC 16-bit",
            ExportFormat::Flac24 => "FLAC 24-bit",
        }
    }
    pub const ALL: [ExportFormat; 5] =
        [ExportFormat::Wav(WavFormat::Float32), ExportFormat::Wav(WavFormat::Pcm24), ExportFormat::Wav(WavFormat::Pcm16), ExportFormat::Flac24, ExportFormat::Flac16];
}

/// Where an export is. Its caller answers `false` to cancel it ([`RenderError::Cancelled`]):
/// nothing that was there has changed then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportStep {
    /// Frames rendered, of so many.
    Rendering(usize, usize),
    /// Files written, of so many, beside the ones they replace. With all of them written, it is
    /// asked again and again while another export gives its files their names in the same folders.
    Writing(usize, usize),
    /// All are written and get their names next. The last question: after it, the export goes
    /// through or fails.
    Publishing,
}

/// What an export tells its caller, and is told.
pub type OnStep<'a> = &'a mut dyn FnMut(ExportStep) -> bool;

/// Per-channel stem buffers: (mixer channel, left, right) in plan order.
pub type StemBuffers = Vec<(rawdawg_types::MixerChannelId, Vec<f32>, Vec<f32>)>;

/// One exported stem file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StemFile {
    pub name: String,
    pub path: std::path::PathBuf,
    pub mixer_id: rawdawg_types::MixerChannelId,
}

/// Maximum offline duration (24 h) to guard against runaway ranges.
const MAX_SECONDS: f64 = 24.0 * 3600.0;

/// Render to planar stereo buffers. Deterministic for the same inputs.
pub fn render_project(project: &Project, opts: &OfflineOptions) -> Result<(Vec<f32>, Vec<f32>, RenderStats), RenderError> {
    render_project_with(project, opts, &mut |_, _| true, None)
}

/// Render with progress (`done_frames, total_frames` after every block; return `false`
/// to cancel → `RenderError::Cancelled`) and optional per-channel stems: when `stems` is
/// given it receives, in plan order, the post-fader signal of every mixer channel (master
/// included) with exactly the main render's length.
pub fn render_project_with(
    project: &Project,
    opts: &OfflineOptions,
    progress: &mut dyn FnMut(usize, usize) -> bool,
    stems: Option<&mut StemBuffers>,
) -> Result<(Vec<f32>, Vec<f32>, RenderStats), RenderError> {
    Export::of(project, opts, &mut NoExternals, &mut |_| true).render(progress, stems)
}

/// One export of a project: what it plays its third-party plugins with, and whom it asks.
///
/// The engine loads no plugin itself ([`crate::externals`]). The functions of this module that
/// take only a project ([`render_project`], [`export_project`], …) play none: a hosted
/// instrument is silent, a hosted effect passes its input on, and both are named in
/// [`RenderStats::left_out`]. The program that hosts the plugins exports through this (ADR 0025).
pub struct Export<'a> {
    pub project: &'a Project,
    pub opts: &'a OfflineOptions,
    /// The third-party plugins the render plays: it asks for each one's processor once, while
    /// it compiles its plan. Those it is not given are left out of the file and named, with the
    /// reason the provider has ([`ExternalPlugins::why_not`]).
    pub plugins: &'a mut dyn ExternalPlugins,
    /// Asked once, after the plan is compiled and before a frame is rendered, when the file will
    /// lack something of what it is to play: the lines of [`RenderStats::left_out`]. `false`
    /// cancels the export ([`RenderError::Cancelled`]); nothing has been written then.
    pub incomplete: &'a mut dyn FnMut(&[String]) -> bool,
}

impl<'a> Export<'a> {
    pub fn of(project: &'a Project, opts: &'a OfflineOptions, plugins: &'a mut dyn ExternalPlugins, incomplete: &'a mut dyn FnMut(&[String]) -> bool) -> Self {
        Self { project, opts, plugins, incomplete }
    }

    /// Render to planar stereo buffers, as [`render_project_with`] does.
    pub fn render(self, progress: &mut dyn FnMut(usize, usize) -> bool, mut stems: Option<&mut StemBuffers>) -> Result<(Vec<f32>, Vec<f32>, RenderStats), RenderError> {
        let Export { project, opts, plugins, incomplete } = self;
        let started = std::time::Instant::now();
        let mut project = project.clone();
        let (rate, block) = opts.rate_and_block(&project);
        project.sample_rate_hz = rate;
        let limits = EngineLimits::DEFAULT;
        let mut cache = crate::assets::ProjectAssetCache::new(opts.project_dir.clone());
        cache.sync(opts.project_dir.clone(), &project);
        let compiled = compile_with(&project, 1, block, &limits, &std::collections::HashMap::new(), &cache, &mut *plugins)?;
        let _stream_worker = compiled.stream_worker;
        let mut plan = compiled.plan;
        let sched = match opts.mode {
            TransportMode::Pattern => &plan.pattern_schedule,
            TransportMode::Song => &plan.song_schedule,
        };
        let tempo = plan.tempo_for(opts.mode);
        let start_frame = tempo.tick_to_frame(opts.start_tick, rate);
        let end_frame = match opts.end_tick {
            Some(t) => tempo.tick_to_frame(t, rate),
            None => sched.end_frame,
        };
        if end_frame <= start_frame {
            return Err(RenderError::EmptyRange);
        }
        let tail_frames = (opts.tail_seconds.max(0.0) * rate.as_f64()).round() as i64;
        let total = (end_frame - start_frame + tail_frames) as usize;
        let seconds = total as f64 / rate.as_f64();
        if seconds > MAX_SECONDS {
            return Err(RenderError::TooLong { seconds, limit: MAX_SECONDS });
        }
        let crate::left_out::LeftOut { lines: left_out, played: plugins_played } =
            crate::left_out::of(&project, &mut plan, &cache, &crate::left_out::Range { mode: opts.mode, start_frame, end_frame, stems: stems.is_some() }, &|instance| {
                plugins.why_not(instance)
            });
        // asked before a render that may take minutes, and before a plugin plays a note
        if !left_out.is_empty() && !incomplete(&left_out) {
            return Err(RenderError::Cancelled);
        }
        // the file starts with the song, not with the latency of its effects: what each output is
        // late by is rendered on top and dropped from its front
        let late = (plan.output_latency + if opts.unprotected { 0 } else { plan.master_limiter.latency_frames() }) as usize;
        let stems_late: Vec<usize> = if stems.is_some() { plan.mixer.iter().map(|m| m.latency_out as usize).collect() } else { Vec::new() };
        let lead = stems_late.iter().copied().fold(late, usize::max);
        let (mut engine, mut handle) = Engine::new(rate, block, &limits);
        let old = engine.install_plan(plan);
        drop(old);
        if let Some(stems) = stems.as_deref_mut() {
            engine.enable_stems();
            stems.clear();
            for id in engine.mixer_ids() {
                stems.push((id, vec![0.0f32; total], vec![0.0f32; total]));
            }
        }
        handle.send(EngineCommand::SetMode(opts.mode)).ok();
        handle.send(EngineCommand::SetLoopEnabled(false)).ok();
        handle.send(EngineCommand::SetMasterProtection(!opts.unprotected)).ok();
        handle.send(EngineCommand::SetMetronome(opts.metronome)).ok();
        handle.send(EngineCommand::SeekTick(opts.start_tick.0)).ok();
        handle.send(EngineCommand::Play).ok();
        let mut left = vec![0.0f32; total];
        let mut right = vec![0.0f32; total];
        // frames `pos..` of an output into its buffer, without the `late` ones at its front
        let keep = |out: &mut [f32], rendered: &[f32], pos: usize, late: usize| {
            let from = late.saturating_sub(pos).min(rendered.len());
            let at = (pos + from).saturating_sub(late).min(total);
            let n = (rendered.len() - from).min(total - at);
            out[at..at + n].copy_from_slice(&rendered[from..from + n]);
        };
        let (mut block_l, mut block_r) = (vec![0.0f32; block], vec![0.0f32; block]);
        let mut pos = 0usize;
        let mut stopped = false;
        // (the musical range, in frames: the transport plays from `start_frame`, never looping)
        let range = (end_frame - start_frame) as usize;
        while pos < total + lead {
            // the last musical block ends at the range's end: nothing of the transport (an
            // arpeggiator's next step) plays past it, whatever the block size (review 6426295402)
            let n = if stopped || pos >= range { block.min(total + lead - pos) } else { block.min(range - pos) };
            // stop the transport (release notes) once the musical range is done; the tail continues
            if !stopped && (pos >= range || engine.position_frame() >= end_frame) {
                handle.send(EngineCommand::Pause).ok();
                stopped = true;
            }
            // streamed clips: wait (outside the audio path) until their data is in
            let waited = std::time::Instant::now();
            while !engine.streams_ready(n) && waited.elapsed() < std::time::Duration::from_secs(10) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            engine.render_block(&mut block_l[..n], &mut block_r[..n]);
            keep(&mut left, &block_l[..n], pos, late);
            keep(&mut right, &block_r[..n], pos, late);
            if let Some(stems) = stems.as_deref_mut() {
                for (i, (_, sl, sr)) in stems.iter_mut().enumerate() {
                    if let Some((bl, br)) = engine.stem(i, n) {
                        keep(sl, bl, pos, stems_late[i]);
                        keep(sr, br, pos, stems_late[i]);
                    }
                }
            }
            pos += n;
            if !progress(pos.saturating_sub(lead), total) {
                return Err(RenderError::Cancelled);
            }
        }
        let st = engine.status();
        let peak = rawdawg_dsp::math::peak(&left).max(rawdawg_dsp::math::peak(&right));
        let clipped = left.iter().chain(right.iter()).filter(|s| s.abs() >= 1.0).count() as u64;
        let elapsed = started.elapsed().as_secs_f64();
        let stats = RenderStats {
            frames: total,
            sample_rate: rate.0,
            peak,
            clipped_samples: clipped,
            nonfinite_blocks: st.nonfinite_blocks.get(),
            dropped_events: st.dropped_events.get(),
            stream_dropouts: st.stream_dropouts.get(),
            left_out,
            plugins_played,
            still_there: Vec::new(),
            render_seconds: elapsed,
            realtime_factor: if elapsed > 0.0 { seconds / elapsed } else { f64::INFINITY },
        };
        Ok((left, right, stats))
    }

    /// Render and write an audio file, as [`export_project`] does.
    pub fn to_file(self, format: ExportFormat, path: &Path, on_step: OnStep<'_>) -> Result<RenderStats, RenderError> {
        let (l, r, mut stats) = self.render(&mut |d, t| on_step(ExportStep::Rendering(d, t)), None)?;
        stats.still_there = write_together(&[(path, &l, &r)], None, &[], stats.sample_rate, format, on_step)?;
        Ok(stats)
    }

    /// Render once and write the mix and its stems, as [`export_with_stems`] does.
    pub fn with_stems(self, format: ExportFormat, path: &Path, dir: &Path, superseded: &[PathBuf], on_step: OnStep<'_>) -> Result<(Vec<StemFile>, RenderStats), RenderError> {
        let mut stems: StemBuffers = Vec::new();
        let files = stem_files(self.project, format, dir);
        // (asked before a render that may take minutes, and again once the folder is there)
        each_its_own_file(std::iter::once(path).chain(files.iter().map(|f| f.path.as_path())), &place_of)?;
        let (l, r, mut stats) = self.render(&mut |d, t| on_step(ExportStep::Rendering(d, t)), Some(&mut stems))?;
        let mut outputs: Vec<Output<'_>> = vec![(path, &l, &r)];
        outputs.extend(stem_outputs(&files, &stems));
        stats.still_there = write_together(&outputs, Some(dir), superseded, stats.sample_rate, format, on_step)?;
        Ok((files, stats))
    }
}

/// WAV output format for the headless renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WavFormat {
    Pcm16,
    Pcm24,
    Float32,
}

/// Render and write a WAV (no normalization, no hidden processing).
pub fn render_project_to_wav(project: &Project, opts: &OfflineOptions, format: WavFormat, path: &Path) -> Result<RenderStats, RenderError> {
    let (l, r, stats) = render_project(project, opts)?;
    write_wav(&l, &r, stats.sample_rate, format, path).map_err(|e| RenderError::Write { path: path.display().to_string(), source: e })?;
    Ok(stats)
}

/// Render and write an audio file in `format` (WAV or FLAC). An earlier file at `path` stays as it
/// was unless the export goes through.
pub fn export_project(project: &Project, opts: &OfflineOptions, format: ExportFormat, path: &Path, on_step: OnStep<'_>) -> Result<RenderStats, RenderError> {
    Export::of(project, opts, &mut NoExternals, &mut |_| true).to_file(format, path, on_step)
}

/// Render once and write one file per mixer channel (post-fader, before its output; the
/// master's own stem is the mix) into `dir`, named `<index>-<channel name>.<ext>` with
/// sanitized unique names. Every stem has the main render's exact length. Stems of
/// channels that share sends or sidechains need not sum to the master (documented).
pub fn export_stems(project: &Project, opts: &OfflineOptions, format: ExportFormat, dir: &Path, on_step: OnStep<'_>) -> Result<(Vec<StemFile>, RenderStats), RenderError> {
    let mut stems: StemBuffers = Vec::new();
    let files = stem_files(project, format, dir);
    let (_, _, mut stats) = render_project_with(project, opts, &mut |d, t| on_step(ExportStep::Rendering(d, t)), Some(&mut stems))?;
    let outputs = stem_outputs(&files, &stems);
    stats.still_there = write_together(&outputs, Some(dir), &[], stats.sample_rate, format, on_step)?;
    Ok((files, stats))
}

/// Render once and write the mix to `path` and its stems into `dir` (as [`export_stems`] does).
/// `superseded` are the files of an earlier export that this one replaces; those that could not be
/// removed are named in the statistics ([`RenderStats::still_there`]). An export that is
/// cancelled or fails, at whatever step, leaves them all as they were.
pub fn export_with_stems(
    project: &Project,
    opts: &OfflineOptions,
    format: ExportFormat,
    path: &Path,
    dir: &Path,
    superseded: &[PathBuf],
    on_step: OnStep<'_>,
) -> Result<(Vec<StemFile>, RenderStats), RenderError> {
    Export::of(project, opts, &mut NoExternals, &mut |_| true).with_stems(format, path, dir, superseded, on_step)
}

/// A file to write: its path, and what is in it.
type Output<'a> = (&'a Path, &'a [f32], &'a [f32]);

/// The files with their stems.
fn stem_outputs<'a>(files: &'a [StemFile], stems: &'a StemBuffers) -> Vec<Output<'a>> {
    files.iter().filter_map(|f| stems.iter().find(|(id, ..)| *id == f.mixer_id).map(|(_, l, r)| (f.path.as_path(), l.as_slice(), r.as_slice()))).collect()
}

/// What the name of the stem of mixer channel `number` (from 1) begins with. The number has two digits,
/// or three from channel 100 on. [`is_stem_file`] knows a stem by it.
fn stem_prefix(number: usize) -> String {
    format!("{number:02}-")
}

/// Whether `path` is named like a stem that an export writes ([`stem_prefix`]), in any format, for any of
/// the channels a mixer can have.
pub fn is_stem_file(path: &Path) -> bool {
    let is_audio = path.extension().is_some_and(|e| ExportFormat::ALL.iter().any(|f| e.eq_ignore_ascii_case(f.extension())));
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let number = name.split_once('-').and_then(|(digits, _)| digits.parse().ok());
    is_audio && number.is_some_and(|n| (1..=EngineLimits::DEFAULT.max_mixer_channels as usize).contains(&n) && name.starts_with(&stem_prefix(n)))
}

/// The files the stems go to, in the mixer's order.
fn stem_files(project: &Project, format: ExportFormat, dir: &Path) -> Vec<StemFile> {
    let mut used = std::collections::HashSet::new();
    let mut files = Vec::with_capacity(project.mixer.channels.len());
    for (i, channel) in project.mixer.channels.iter().enumerate() {
        let mut base: String = channel.name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' { c } else { '_' }).collect::<String>().trim().to_owned();
        if base.is_empty() {
            base = "channel".into();
        }
        let prefix = stem_prefix(i + 1);
        let mut name = format!("{prefix}{base}");
        let mut k = 2;
        while !used.insert(name.to_lowercase()) {
            name = format!("{prefix}{base}-{k}");
            k += 1;
        }
        let path = dir.join(format!("{name}.{}", format.extension()));
        files.push(StemFile { name, path, mixer_id: channel.id });
    }
    files
}

/// Where an output goes: a link keeps pointing at the file it names, and that file is written.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Destination {
    /// The file that is written, by the real path of its folder. It may not be there: also one that a
    /// link names, which another export may just have set aside.
    file: PathBuf,
    /// The links on the way to it, by the real paths of their folders.
    links: Vec<PathBuf>,
}

impl Destination {
    fn of(path: &Path) -> Result<Self, RenderError> {
        let in_real_folder = |file: PathBuf| file.file_name().map(|name| folder_of(&file).join(name)).unwrap_or(file);
        let (mut file, mut links) = (in_real_folder(path.to_path_buf()), Vec::new());
        // (as many links in a row as Linux follows)
        for _ in 0..40 {
            if !std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_symlink()) {
                // (a name can have another form, on Windows)
                return Ok(Self { file: std::fs::canonicalize(&file).unwrap_or(file), links });
            }
            // (one that has just been replaced is looked at again)
            let Ok(to) = std::fs::read_link(&file) else { continue };
            let folder = folder_of(&file);
            links.push(as_listed(&folder, &file));
            file = in_real_folder(folder.join(to));
        }
        Err(not_written(path, &"the link there leads to no file"))
    }
}

/// `file`, which is in `folder`, by the name the folder lists it with: that can differ in case on a file
/// system that ignores it.
fn as_listed(folder: &Path, file: &Path) -> PathBuf {
    let Some(name) = file.file_name() else { return file.to_path_buf() };
    let listed: Vec<_> = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.file_name()).collect();
    let lower = |name: &std::ffi::OsStr| name.to_string_lossy().to_lowercase();
    let other = if listed.iter().any(|n| n == name) { None } else { listed.iter().find(|n| lower(n) == lower(name)) };
    folder.join(other.map_or(name, |n| n.as_os_str()))
}

/// Where a file is: its folder and its name there. Two paths to one file are equal, also where the
/// folder has two names that no link explains (a bind mount), and while the folder is still to be made.
struct Spot {
    /// The folder by its identity, as the export's lock knows it (`None`: it cannot be told).
    place: Option<Place>,
    /// The folder by its path.
    folder: PathBuf,
    name: std::ffi::OsString,
}

impl Spot {
    /// Of a [`Destination::file`], or of a file by the name its folder lists.
    fn of(file: &Path, place_of: &dyn Fn(&Path) -> Option<Place>) -> Self {
        let folder = folder_of(file);
        Self { place: place_of(&folder), folder, name: file.file_name().unwrap_or_default().to_owned() }
    }

    fn same_folder(&self, other: &Self) -> bool {
        self.folder == other.folder || (self.place.is_some() && self.place == other.place)
    }

    fn same_file(&self, other: &Self) -> bool {
        self.name == other.name && self.same_folder(other)
    }
}

fn place_of(folder: &Path) -> Option<Place> {
    Place::of(folder).ok()
}

/// Two outputs that are one file would replace each other, and only the last would be left. Names
/// that differ in case only are one file on Windows (and on its disks elsewhere), so they are
/// taken for one everywhere.
fn each_its_own_file<'a>(paths: impl Iterator<Item = &'a Path>, place_of: &dyn Fn(&Path) -> Option<Place>) -> Result<(), RenderError> {
    let mut taken: std::collections::HashMap<String, Vec<Spot>> = std::collections::HashMap::new();
    for path in paths {
        let spot = Spot::of(&Destination::of(path)?.file, place_of);
        let same_name = taken.entry(spot.name.to_string_lossy().to_lowercase()).or_default();
        if same_name.iter().any(|other| other.same_folder(&spot)) {
            return Err(not_written(path, &"two files of this export would have that name; choose another name or folder"));
        }
        same_name.push(spot);
    }
    Ok(())
}

/// Write every output under a temporary name, then give them all their names in place of what they
/// supersede ([`Publication`]). Until all of them are written, nothing that was there is touched:
/// each temporary file is a new one ([`new_file_beside`]), and only those are removed again.
/// `dir`, the stems' folder, is made when it is not there. The answer: the earlier files that could
/// not be removed.
fn write_together(
    outputs: &[Output<'_>],
    dir: Option<&Path>,
    superseded: &[PathBuf],
    sample_rate: u32,
    format: ExportFormat,
    on_step: OnStep<'_>,
) -> Result<Vec<PathBuf>, RenderError> {
    let new_dir = dir.filter(|d| !d.exists());
    if let Some(d) = new_dir {
        std::fs::create_dir_all(d).map_err(|e| not_written(d, &e))?;
    }
    let mut parts: Vec<PathBuf> = Vec::with_capacity(outputs.len());
    let mut all = || -> Result<Vec<PathBuf>, RenderError> {
        each_its_own_file(outputs.iter().map(|(path, ..)| *path), &place_of)?;
        for (i, (path, l, r)) in outputs.iter().enumerate() {
            if !on_step(ExportStep::Writing(i, outputs.len())) {
                return Err(RenderError::Cancelled);
            }
            let part = new_file_beside(path, "part").map_err(|e| not_written(path, &e))?;
            parts.push(part.clone());
            write_audio(l, r, sample_rate, format, &part)?;
        }
        // from here no other export changes these folders, until this one is in place or undone
        let (destinations, _held) = loop {
            let destinations = destinations_of(outputs)?;
            if let Some(held) = HeldFolders::try_all(&folders_of(&destinations, superseded))
                // (a link may lead elsewhere since)
                && destinations_of(outputs)? == destinations
            {
                break (destinations, held);
            }
            if !on_step(ExportStep::Writing(outputs.len(), outputs.len())) {
                return Err(RenderError::Cancelled);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        each_its_own_file(outputs.iter().map(|(path, ..)| *path), &place_of)?;
        if !on_step(ExportStep::Publishing) {
            return Err(RenderError::Cancelled);
        }
        let mut publication = Publication::default();
        let files = parts.iter().zip(outputs).zip(&destinations).map(|((part, (path, ..)), to)| (part.as_path(), *path, to.file.as_path()));
        match publication.publish(files, &leftovers(superseded, &destinations, &place_of)) {
            Ok(()) => Ok(publication.finish()),
            Err(e) => Err(publication.undo(e)),
        }
    };
    let all = all();
    if all.is_err() {
        for part in &parts {
            let _ = std::fs::remove_file(part);
        }
        if let Some(d) = new_dir {
            // (only when it is empty)
            let _ = std::fs::remove_dir(d);
        }
    }
    all
}

/// Where each of `outputs` goes.
fn destinations_of(outputs: &[Output<'_>]) -> Result<Vec<Destination>, RenderError> {
    outputs.iter().map(|(path, ..)| Destination::of(path)).collect()
}

/// Those of `superseded` that no new file is written through. A link on the way to one stays, and the
/// file it leads to is set aside (review 6574466776: the link was, and went with the leftovers). Which
/// file is that link is told as everywhere here, by the identity of its folder (review 6575195531).
fn leftovers(superseded: &[PathBuf], destinations: &[Destination], place_of: &dyn Fn(&Path) -> Option<Place>) -> Vec<PathBuf> {
    let links: Vec<Spot> = destinations.iter().flat_map(|to| &to.links).map(|link| Spot::of(link, place_of)).collect();
    let written_through = |old: &Path| {
        let old = Spot::of(old, place_of);
        links.iter().any(|link| link.same_file(&old))
    };
    superseded.iter().filter(|old| !written_through(old)).cloned().collect()
}

/// The folders to hold while an export is published, each once: those in which files change, and those
/// of the links that lead there. (An earlier file goes where it is.)
fn folders_of(destinations: &[Destination], superseded: &[PathBuf]) -> Vec<PathBuf> {
    let written = destinations.iter().flat_map(|to| to.links.iter().chain([&to.file]).map(|file| folder_of(file)));
    let mut folders: Vec<PathBuf> = written.chain(superseded.iter().map(|old| folder_of(old))).collect();
    folders.sort();
    folders.dedup();
    folders
}

/// The folder a file is in, by its one real path.
fn folder_of(file: &Path) -> PathBuf {
    let folder = file.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf())
}

fn not_written(path: &Path, why: &dyn std::fmt::Display) -> RenderError {
    RenderError::WriteOther { path: path.display().to_string(), reason: why.to_string() }
}

/// A new, empty file in the folder of `path`: `rawdawg-<process>-<n>.<ending>`, with the first `n`
/// that no file has. It is made here, so it is ours to write over and to remove. Its name does not
/// hold that of `path`, which may be as long as the file system allows already.
fn new_file_beside(path: &Path, ending: &str) -> std::io::Result<PathBuf> {
    let mut n = 0u32;
    loop {
        let new = path.with_file_name(format!("rawdawg-{}-{n}.{ending}", std::process::id()));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&new) {
            Ok(_) => return Ok(new),
            // (Windows answers "access denied" for a name that a folder has)
            Err(e) if n < 1000 && (e.kind() == std::io::ErrorKind::AlreadyExists || std::fs::symlink_metadata(&new).is_ok()) => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// The step from written files to the export: each earlier file is set aside under another name
/// until every new one has its place, so a failure on the way gives them all back. (If rawDAWg is
/// killed in the middle, the earlier files are still there, as `rawdawg-<process>-<n>.old`.)
#[derive(Default)]
struct Publication {
    /// The earlier files: where they were, and where they are.
    aside: Vec<(PathBuf, PathBuf)>,
    /// Where new files were put, or were about to be.
    placed: Vec<PathBuf>,
    /// The superseded files that could not be set aside.
    stuck: Vec<PathBuf>,
}

impl Publication {
    /// `files`: each written file, the path it was asked for at, and where that leads ([`Destination`]).
    fn publish<'a>(&mut self, files: impl Iterator<Item = (&'a Path, &'a Path, &'a Path)>, superseded: &[PathBuf]) -> Result<(), RenderError> {
        // the superseded go before the new ones get their names: on a file system that ignores
        // case, one of them may be the same file under another spelling. One that cannot be moved
        // stays (another program has it open) and is named ([`Self::finish`]), unless a new file
        // needs its name. A folder is no earlier file, whatever its name, and neither is a link to one,
        // which a new file's own link may lead through (review 6577347888)
        for old in superseded {
            if std::fs::symlink_metadata(old).is_ok() && !old.is_dir() {
                let moved = new_file_beside(old, "old").and_then(|to| {
                    std::fs::rename(old, &to).inspect_err(|_| {
                        let _ = std::fs::remove_file(&to);
                    })?;
                    Ok(to)
                });
                match moved {
                    Ok(to) => self.aside.push((old.clone(), to)),
                    Err(_) => self.stuck.push(old.clone()),
                }
            }
        }
        for (part, path, target) in files {
            if target.is_dir() {
                return Err(not_written(path, &"a folder has that name"));
            }
            if std::fs::symlink_metadata(target).is_ok() {
                // (moved, or copied where only the file itself may be written)
                let moved = new_file_beside(target, "old").ok().filter(|to| {
                    let moved = std::fs::rename(target, to).is_ok();
                    if !moved {
                        let _ = std::fs::remove_file(to);
                    }
                    moved
                });
                let to = match moved {
                    Some(to) => to,
                    None => {
                        let to = new_file_beside(path, "old").map_err(|e| not_written(path, &e))?;
                        if let Err(e) = std::fs::copy(target, &to) {
                            let _ = std::fs::remove_file(&to);
                            return Err(not_written(path, &e));
                        }
                        to
                    }
                };
                self.aside.push((target.to_path_buf(), to));
            }
            self.placed.push(target.to_path_buf());
            move_file(part, target).map_err(|e| not_written(path, &e))?;
        }
        Ok(())
    }

    /// Every new file is in its place: the earlier ones go. Those that do not are the answer (not one
    /// whose name a new file has now: that is the new file).
    fn finish(self) -> Vec<PathBuf> {
        let new: Vec<Spot> = if self.stuck.is_empty() { Vec::new() } else { self.placed.iter().map(|p| Spot::of(p, &place_of)).collect() };
        let stuck = self.stuck.into_iter().filter(|old| {
            let old = Spot::of(&std::fs::canonicalize(old).unwrap_or_else(|_| old.clone()), &place_of);
            !new.iter().any(|new| new.same_file(&old))
        });
        let aside = self.aside.into_iter().map(|(_, aside)| aside).filter(|aside| std::fs::remove_file(aside).is_err());
        stuck.chain(aside).filter(|left| std::fs::symlink_metadata(left).is_ok()).collect()
    }

    /// `why` it failed: the earlier files get their places back. One that cannot is named.
    fn undo(self, why: RenderError) -> RenderError {
        for p in &self.placed {
            let _ = std::fs::remove_file(p);
        }
        let mut lost = Vec::new();
        for (was, aside) in self.aside.iter().rev() {
            if move_file(aside, was).is_err() {
                lost.push(format!("{} is kept as {}", was.display(), aside.display()));
            }
        }
        match why {
            RenderError::WriteOther { path, reason } if !lost.is_empty() => RenderError::WriteOther { path, reason: format!("{reason}. The earlier {}", lost.join(", ")) },
            why => why,
        }
    }
}

/// Rename, or copy where a rename does not reach (a link to another disk).
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to).or_else(|_| {
        std::fs::copy(from, to)?;
        // (it has arrived: what stays behind is no failure)
        let _ = std::fs::remove_file(from);
        Ok(())
    })
}

/// Write planar stereo in any export format.
pub fn write_audio(l: &[f32], r: &[f32], sample_rate: u32, format: ExportFormat, path: &Path) -> Result<(), RenderError> {
    match format {
        ExportFormat::Wav(f) => write_wav(l, r, sample_rate, f, path).map_err(|e| RenderError::Write { path: path.display().to_string(), source: e }),
        ExportFormat::Flac16 => write_flac(l, r, sample_rate, 16, path),
        ExportFormat::Flac24 => write_flac(l, r, sample_rate, 24, path),
    }
}

/// Write planar stereo to FLAC (16-bit with TPDF dither, 24-bit rounded), lossless after
/// quantisation, no normalization.
pub fn write_flac(l: &[f32], r: &[f32], sample_rate: u32, bits: usize, path: &Path) -> Result<(), RenderError> {
    use flacenc::component::BitRepr;
    use flacenc::error::Verify;
    let n = l.len().min(r.len());
    let full = ((1i64 << (bits - 1)) - 1) as f64;
    let mut rng = rawdawg_dsp::rng::DeterministicRng::new(0x5EED_D17E, bits as u64);
    let mut interleaved = Vec::with_capacity(n * 2);
    for i in 0..n {
        for s in [l[i], r[i]] {
            let v = if bits == 16 {
                let dither = (rng.unit_f32() + rng.unit_f32() - 1.0) / 32768.0;
                ((f64::from((s + dither).clamp(-1.0, 1.0))) * full).round()
            } else {
                (f64::from(s.clamp(-1.0, 1.0)) * full).round()
            };
            interleaved.push(v.clamp(-full - 1.0, full) as i32);
        }
    }
    let err = |reason: String| RenderError::WriteOther { path: path.display().to_string(), reason };
    let config = flacenc::config::Encoder::default().into_verified().map_err(|e| err(format!("{e:?}")))?;
    let source = flacenc::source::MemSource::from_samples(&interleaved, 2, bits, sample_rate as usize);
    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size).map_err(|e| err(format!("{e:?}")))?;
    let mut sink = flacenc::bitsink::ByteSink::new();
    stream.write(&mut sink).map_err(|e| err(format!("{e:?}")))?;
    let mut bytes = sink.into_inner();
    // flacenc 0.5 records the (shorter) last block as STREAMINFO min_block_size although it
    // numbers frames by index, which the FLAC spec reserves for fixed-blocksize streams
    // (min == max); decoders such as symphonia reject every frame of such a file. Mark the
    // stream fixed-size: bytes 8..10 (min) := bytes 10..12 (max) of the STREAMINFO block.
    if bytes.len() > 12 && &bytes[..4] == b"fLaC" && bytes[4] & 0x7f == 0 {
        let (min, max) = ((u16::from(bytes[8]) << 8) | u16::from(bytes[9]), (u16::from(bytes[10]) << 8) | u16::from(bytes[11]));
        if min != max {
            bytes[8] = bytes[10];
            bytes[9] = bytes[11];
        }
    }
    std::fs::write(path, &bytes).map_err(|e| err(e.to_string()))
}

/// Write planar stereo to WAV. Float is written as-is; PCM uses TPDF dither for 16-bit
/// and rounding with saturation.
pub fn write_wav(l: &[f32], r: &[f32], sample_rate: u32, format: WavFormat, path: &Path) -> Result<(), hound::Error> {
    let spec = match format {
        WavFormat::Pcm16 => hound::WavSpec { channels: 2, sample_rate, bits_per_sample: 16, sample_format: hound::SampleFormat::Int },
        WavFormat::Pcm24 => hound::WavSpec { channels: 2, sample_rate, bits_per_sample: 24, sample_format: hound::SampleFormat::Int },
        WavFormat::Float32 => hound::WavSpec { channels: 2, sample_rate, bits_per_sample: 32, sample_format: hound::SampleFormat::Float },
    };
    let mut w = hound::WavWriter::create(path, spec)?;
    let n = l.len().min(r.len());
    // deterministic TPDF dither for 16-bit
    let mut rng = rawdawg_dsp::rng::DeterministicRng::new(0x5EED_D17E, 16);
    for i in 0..n {
        for s in [l[i], r[i]] {
            match format {
                WavFormat::Float32 => w.write_sample(s)?,
                WavFormat::Pcm24 => {
                    let v = (f64::from(s.clamp(-1.0, 1.0)) * 8_388_607.0).round() as i32;
                    w.write_sample(v)?;
                }
                WavFormat::Pcm16 => {
                    let dither = (rng.unit_f32() + rng.unit_f32() - 1.0) / 32768.0;
                    let v = ((s + dither).clamp(-1.0, 1.0) * 32767.0).round() as i32;
                    w.write_sample(v.clamp(-32768, 32767) as i16)?;
                }
            }
        }
    }
    w.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review of 2026-12-31 (6572903255): the folders were compared by their paths, and a bind mount
    /// has one of its own. (With a real one: `rawdawg`'s `headless_render.rs`.)
    #[test]
    fn a_stem_is_known_by_its_name() {
        for name in ["06-Bass.wav", "/x/12-Lead-2.FLAC", "99-a.wav", "100-Bass.wav", "128--.flac"] {
            assert!(is_stem_file(Path::new(name)), "{name}");
        }
        for name in [
            "notes.txt",
            "6-Bass.wav",
            "006-Bass.wav",
            "00-Bass.wav",
            "129-Bass.wav",
            "2024-Mix.wav",
            "+6-Bass.wav",
            "Bass-06.wav",
            "06 Bass.wav",
            "06-Bass.mp3",
            "06-Bass",
            "-.wav",
        ] {
            assert!(!is_stem_file(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn two_paths_to_one_folder_that_no_link_explains_are_one_folder() {
        let root = std::env::temp_dir().join(format!("rawdawg-spots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let [there, mounted, other] = ["there", "mounted", "other"].map(|n| root.join(n));
        [&there, &mounted, &other].iter().for_each(|d| std::fs::create_dir_all(d).unwrap());
        // `mounted` shows the folder `there`
        let real = |folder: &Path| std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
        // (a folder that is still to be made comes with the path it was given, one that is there with
        // its resolved path, which on Windows is written in another way)
        let (from, to) = ([mounted.clone(), real(&mounted)], real(&there));
        let as_mounted = move |folder: &Path| place_of(&from.iter().find_map(|from| folder.strip_prefix(from).ok()).map_or_else(|| folder.to_path_buf(), |rest| to.join(rest)));
        let one_each = |a: PathBuf, b: PathBuf| each_its_own_file([a.as_path(), b.as_path()].into_iter(), &as_mounted).is_ok();
        assert!(!one_each(there.join("01-Kick.wav"), mounted.join("01-Kick.wav")));
        assert!(!one_each(mounted.join("01-kick.wav"), there.join("01-Kick.wav")), "names by case");
        assert!(one_each(there.join("01-Kick.wav"), mounted.join("mix.wav")));
        assert!(one_each(there.join("01-Kick.wav"), other.join("01-Kick.wav")));
        // a folder in it that the export is to make
        assert!(!one_each(there.join("new/stems/01-Kick.wav"), mounted.join("new/stems/01-Kick.wav")));
        assert!(one_each(there.join("new/stems/01-Kick.wav"), mounted.join("new/01-Kick.wav")));
        // where the place cannot be told, the paths still count
        let paths_only = |a: PathBuf, b: PathBuf| each_its_own_file([a.as_path(), b.as_path()].into_iter(), &|_| None).is_ok();
        assert!(!paths_only(there.join("a.wav"), there.join("a.wav")) && paths_only(there.join("a.wav"), other.join("a.wav")));
        // a link on the way to a new stem that goes by the other path is that link, and no leftover
        // (review 6575195531: it went, and the stem led to no file)
        let olds = ["there", "mounted", "other"].map(|folder| root.join(folder).join("66-Way.wav"));
        let left = |link: &Path, place_of: &dyn Fn(&Path) -> Option<Place>| {
            let to = Destination { file: other.join("kick.wav"), links: vec![there.join("01-Kick.wav"), link.to_path_buf()] };
            leftovers(&olds, &[to], place_of).iter().map(|old| olds.iter().position(|o| o == old).unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(left(&olds[0], &as_mounted), [2]);
        assert_eq!(left(&olds[1], &as_mounted), [2]);
        assert_eq!(left(&olds[2], &as_mounted), [0, 1]);
        assert_eq!(left(&there.join("66-Gone.wav"), &as_mounted), [0, 1, 2]);
        assert_eq!(left(&olds[1], &|_| None), [0, 2], "by the paths, where the place cannot be told");
        assert_eq!(leftovers(&olds, &[], &as_mounted), olds);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_file_goes_by_the_name_its_folder_lists() {
        let dir = std::env::temp_dir().join(format!("rawdawg-listed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("01-Kick.wav"), b"").unwrap();
        let listed = |name: &str| as_listed(&dir, &dir.join(name)).file_name().unwrap().to_string_lossy().into_owned();
        // (asked for only when there is such a file: on a file system that ignores case)
        assert_eq!([listed("01-Kick.wav"), listed("01-KICK.wav"), listed("02-Kick.wav")], ["01-Kick.wav", "01-Kick.wav", "02-Kick.wav"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Review of 2026-12-31 (6574113011): while an export had the file of a link set aside, the link led
    /// nowhere, and a second one held the link's folder, not the file's, and put its file in the link's place.
    #[cfg(unix)]
    #[test]
    fn an_export_to_a_link_waits_for_the_one_that_has_its_file_set_aside() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("rawdawg-link-aside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let [a, b, c] = ["a", "b", "c"].map(|n| root.join(n));
        [&a, &b, &c].iter().for_each(|d| std::fs::create_dir_all(d).unwrap());
        let file = b.join("mix.wav");
        symlink(&file, a.join("mix.wav")).unwrap();
        // the same file by a link to that link, relative
        symlink("../a/mix.wav", c.join("song.wav")).unwrap();
        let sound = [0.5f32; 8];
        let export = |path: &Path, on_step: OnStep<'_>| write_together(&[(path, &sound, &sound)], None, &[], 48_000, ExportFormat::Wav(WavFormat::Pcm16), on_step);
        let names = |folder: &Path| std::fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
        // whichever path each of them has; the first gives up, or goes through
        let paths = [a.join("mix.wav"), c.join("song.wav"), file.clone()];
        for (first, second) in paths.iter().flat_map(|f| paths.iter().map(move |s| (f, s))) {
            for goes_through in [false, true] {
                let case = format!("{} then {}, {goes_through}", first.display(), second.display());
                std::fs::write(&file, b"earlier").unwrap();
                let to = Destination::of(first).unwrap();
                let held = HeldFolders::try_all(&folders_of(std::slice::from_ref(&to), &[])).expect("free");
                // stopped once the earlier file is set aside: what it was to put there is missing
                let mut publication = Publication::default();
                let stopped = publication.publish([(root.join("missing").as_path(), first.as_path(), to.file.as_path())].into_iter(), &[]).unwrap_err();
                assert!(!file.exists() && names(&b).iter().any(|n| n.ends_with(".old")), "{case}");
                let (waits, waiting) = std::sync::mpsc::channel();
                std::thread::scope(|s| {
                    let second_one = s.spawn(move || {
                        let mut published = false;
                        export(second, &mut |step| {
                            published |= step == ExportStep::Publishing;
                            if step == ExportStep::Writing(1, 1) || published {
                                let _ = waits.send(published);
                            }
                            true
                        })
                    });
                    for _ in 0..3 {
                        assert!(!waiting.recv().unwrap(), "{case}: it waits");
                    }
                    if goes_through {
                        std::fs::write(&file, b"the first one").unwrap();
                        assert!(publication.finish().is_empty());
                    } else {
                        publication.undo(stopped);
                        assert_eq!(std::fs::read(&file).unwrap(), b"earlier", "{case}");
                    }
                    drop(held);
                    assert!(second_one.join().unwrap().unwrap().is_empty());
                });
                assert!(a.join("mix.wav").is_symlink() && c.join("song.wav").is_symlink(), "{case}: the links stay");
                assert!(!file.is_symlink() && std::fs::read(&file).unwrap().starts_with(b"RIFF"), "{case}: the last one is there");
                assert_eq!([names(&a), names(&b), names(&c)].concat(), ["mix.wav", "mix.wav", "song.wav"], "{case}: nothing else is left");
            }
        }
        // the folders of all three are held for it, whether the file is there or not
        for there in [true, false] {
            let to = Destination::of(&c.join("song.wav")).unwrap();
            let folders = folders_of(std::slice::from_ref(&to), &[]);
            assert_eq!(folders, [&a, &b, &c].map(|d| std::fs::canonicalize(d).unwrap()), "there: {there}");
            let _ = std::fs::remove_file(&file);
        }
        // a link to a file that is gone gets it back, and two of them are one file
        assert!(each_its_own_file([a.join("mix.wav"), c.join("song.wav")].iter().map(PathBuf::as_path), &place_of).is_err());
        export(&c.join("song.wav"), &mut |_| true).unwrap();
        assert!(c.join("song.wav").is_symlink() && a.join("mix.wav").is_symlink() && file.is_file());
        // links in a circle, and one into a folder that is not there: said, and nothing is changed
        for (name, to) in [("circle.wav", "circle.wav"), ("lost.wav", "../gone/mix.wav")] {
            symlink(to, a.join(name)).unwrap();
            assert!(export(&a.join(name), &mut |_| true).unwrap_err().to_string().contains(name));
            assert!(a.join(name).is_symlink());
            std::fs::remove_file(a.join(name)).unwrap();
        }
        assert_eq!(names(&a), ["mix.wav"]);
        let _ = std::fs::remove_dir_all(root);
    }
}
