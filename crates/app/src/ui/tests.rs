//! Headless UI input tests: a real egui context drives the actual window layout
//! with synthesized pointer/keyboard events; assertions read the project model.

use super::*;
use rawdawg_types::units::Tick;

/// The owner of a gesture a test opens itself, for another edit's drag holding the history.
const ANOTHER_EDIT: rawdawg_project::GestureOwner = rawdawg_project::GestureOwner(99);

struct Harness {
    ctx: egui::Context,
    app: App,
    pointer: egui::Pos2,
    parts: u8,
    /// Window size in points (W × H unless a test resizes it).
    size: egui::Vec2,
    /// The app's other OS windows (Save As): the harness plays their backend.
    windows: std::rc::Rc<std::cell::RefCell<Windows>>,
    /// The trash this app uses (a folder of the test's own, never the user's).
    trash: std::sync::Arc<TestTrash>,
    /// The engine the app plays through, rendered here as a device would ([`Harness::with_engine`]).
    engine: Option<rawdawg_audio_engine::engine::Engine>,
    /// The device stopped calling back (UI frames go on): nothing reaches or leaves the engine.
    audio_held: bool,
}

/// Frames per audio callback of the test engine, and callbacks per UI frame (about 60 fps).
const BLOCK: usize = 256;
const BLOCKS_PER_FRAME: usize = 3;

/// A trash folder of the test's own, or one that refuses, or holds a call until let go.
struct TestTrash {
    bin: PathBuf,
    refuse: std::sync::atomic::AtomicBool,
    /// Moves the folder into the bin but reports the move as not confirmed on disk.
    unconfirmed: std::sync::atomic::AtomicBool,
    hold: std::sync::atomic::AtomicBool,
    /// Calls answered so far.
    calls: std::sync::atomic::AtomicUsize,
    /// A call is being held (`hold`).
    waiting: std::sync::atomic::AtomicBool,
}

impl rawdawg_project::replace::Trash for TestTrash {
    fn trash(&self, path: &std::path::Path) -> Result<(), rawdawg_project::replace::TrashFailure> {
        while self.hold.load(std::sync::atomic::Ordering::SeqCst) {
            self.waiting.store(true, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        self.waiting.store(false, std::sync::atomic::Ordering::SeqCst);
        let _counted = Counted(&self.calls);
        if self.refuse.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("this test's trash refuses".into());
        }
        std::fs::create_dir_all(&self.bin).map_err(|e| e.to_string())?;
        let to = self.bin.join(path.file_name().unwrap());
        std::fs::rename(path, &to).map_err(|e| e.to_string())?;
        if self.unconfirmed.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(rawdawg_project::replace::TrashFailure { why: "this test's trash could not confirm the move".into(), moved_to: Some(to) });
        }
        Ok(())
    }
}

/// Counts a trash call as answered when it returns.
struct Counted<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl TestTrash {
    fn contents(&self) -> Vec<PathBuf> {
        std::fs::read_dir(&self.bin).into_iter().flatten().flatten().map(|e| e.path()).collect()
    }
}

/// What the harness knows of the app's other OS windows (egui immediate viewports). Each one
/// runs with its own input, as a real window does, whenever the main window draws it.
#[derive(Default)]
struct Windows {
    /// Events waiting for a window's next frame.
    pending: std::collections::HashMap<egui::ViewportId, Vec<egui::Event>>,
    /// Its close button was pressed.
    close: std::collections::HashSet<egui::ViewportId>,
    /// The window with the keyboard (None: the main window).
    focus: Option<egui::ViewportId>,
    /// The windows the last main-window frame drew, with how they were built.
    shown: std::collections::HashMap<egui::ViewportId, (egui::ViewportBuilder, egui::ViewportClass)>,
    /// Their last accessibility trees.
    nodes: std::collections::HashMap<egui::ViewportId, Vec<egui::accesskit::Node>>,
    /// The accessibility id of each of those nodes (same order), and the node that has the keyboard.
    node_ids: std::collections::HashMap<egui::ViewportId, Vec<egui::accesskit::NodeId>>,
    a11y_focus: std::collections::HashMap<egui::ViewportId, egui::accesskit::NodeId>,
    /// Commands the app sent to each window, oldest first.
    commands: std::collections::HashMap<egui::ViewportId, Vec<egui::ViewportCommand>>,
    /// Each window's clock (seconds; a frame is 1/60 s, a pause between clicks longer).
    time: std::collections::HashMap<egui::ViewportId, f64>,
}

/// Where the main window is on the screen in tests (the Save As window centres on it).
const MAIN_WINDOW_AT: egui::Pos2 = egui::pos2(100.0, 50.0);

const W: f32 = 1400.0;
const H: f32 = 900.0;

impl Harness {
    fn new(project_dir: Option<&str>) -> Self {
        Self::with_preset(project_dir, None)
    }

    /// The committed sampler demo, with its generated (git-ignored) assets created if missing.
    fn sampler_demo() -> Self {
        rawdawg_fixtures::ensure_signals(&rawdawg_fixtures::fixtures_dir()).expect("generate fixtures");
        Self::new(Some("../../fixtures/demo-sampler.rawdawg"))
    }

    fn with_preset(project_dir: Option<&str>, ui_preset: Option<&str>) -> Self {
        // each test app keeps its never-saved projects in a folder of its own (never the user's)
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let recovery = std::env::temp_dir().join(format!("rawdawg-test-unsaved-{}-{n}", std::process::id()));
        Self::with_recovery_dir(project_dir, ui_preset, recovery)
    }

    /// A test app whose never-saved projects live in `recovery` (a crash test starts two apps on
    /// the same folder).
    fn with_recovery_dir(project_dir: Option<&str>, ui_preset: Option<&str>, recovery: PathBuf) -> Self {
        // and a user preset folder of its own (created on the first save), never the user's
        static NEXT_PRESETS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT_PRESETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let presets = std::env::temp_dir().join(format!("rawdawg-test-presets-{}-{n}", std::process::id()));
        let ctx = egui::Context::default();
        let opts = GuiOptions {
            open: project_dir.map(PathBuf::from),
            safe_mode: false,
            device: None,
            buffer: None,
            no_audio: true,
            screenshot: None,
            ui_preset: ui_preset.map(str::to_owned),
            catalog: None,
            recovery_dir: Some(recovery.clone()),
            presets_dir: Some(presets),
        };
        let app = App::build(&ctx, opts, Preferences::default(), false);
        // a backend with OS windows: the harness renders them (Harness::render_window)
        ctx.set_embed_viewports(false);
        let trash = std::sync::Arc::new(TestTrash {
            bin: PathBuf::from(format!("{}-trash", recovery.display())),
            refuse: Default::default(),
            unconfirmed: Default::default(),
            hold: Default::default(),
            calls: Default::default(),
            waiting: Default::default(),
        });
        let mut h = Self {
            ctx,
            app,
            pointer: egui::pos2(0.0, 0.0),
            parts: u8::MAX,
            size: egui::vec2(W, H),
            windows: Default::default(),
            trash: trash.clone(),
            engine: None,
            audio_held: false,
        };
        h.app.files.trash = super::project_files::TrashHandle(trash);
        // fixed randomize seeds, so a test that randomizes can be reproduced (the app draws
        // them from launch entropy; `randomize_starts_from_a_different_seed_every_launch` checks that)
        h.app.synth_panel.evolve.seed_counter = 0x5EED_1234;
        h.app.mixer.seed = 0x5EED_5678;
        // two warm-up frames so panels and scroll areas settle
        h.frame(vec![]);
        h.frame(vec![]);
        h
    }

    /// One main-window frame (input to the main window gives it the keyboard back).
    fn run(&mut self, input: egui::RawInput) -> egui::FullOutput {
        self.run_split(input, |_| {})
    }

    /// One main-window frame as eframe runs it (`logic`, then the UI), with `between` run after
    /// the logic and before the UI (something that happens while the frame is under way).
    fn run_split(&mut self, mut input: egui::RawInput, between: impl FnOnce(&mut App)) -> egui::FullOutput {
        if !input.events.is_empty() && input.focused {
            let mut w = self.windows.borrow_mut();
            if let Some(other) = w.focus.take() {
                w.pending.entry(other).or_default().push(egui::Event::WindowFocused(false));
                input.events.insert(0, egui::Event::WindowFocused(true));
            }
        }
        input.focused &= self.windows.borrow().focus.is_none();
        input.viewports.entry(egui::ViewportId::ROOT).or_default().outer_rect = Some(egui::Rect::from_min_size(MAIN_WINDOW_AT, self.size));
        input.viewports.entry(egui::ViewportId::ROOT).or_default().focused = Some(input.focused);
        self.windows.borrow_mut().shown.clear();
        let windows = self.windows.clone();
        egui::Context::set_immediate_viewport_renderer(move |ctx, vp| Self::render_window(&windows, ctx, vp));
        let app = &mut self.app;
        let parts = self.parts;
        let mut between = Some(between);
        let mut out = self.ctx.run_ui(input, |ui| {
            app.logic_pass(ui.ctx());
            if let Some(f) = between.take() {
                f(app);
            }
            app.draw_parts(ui, parts);
        });
        // no renderer here: acknowledge the font texture deltas explicitly
        out.textures_delta.clear();
        let mut w = self.windows.borrow_mut();
        for (id, vo) in &out.viewport_output {
            w.commands.entry(*id).or_default().extend(vo.commands.iter().cloned());
        }
        drop(w);
        self.play_frame();
        out
    }

    /// The backend side of an OS window: one frame with its own input.
    fn render_window(windows: &std::rc::Rc<std::cell::RefCell<Windows>>, ctx: &egui::Context, vp: egui::ImmediateViewport<'_>) {
        let id = vp.ids.this;
        let (events, close, focused, time) = {
            let mut w = windows.borrow_mut();
            w.shown.insert(id, (vp.builder.clone(), egui::ViewportClass::Immediate));
            let time = w.time.entry(id).or_default();
            *time += 1.0 / 60.0;
            let time = *time;
            (w.pending.remove(&id).unwrap_or_default(), w.close.remove(&id), w.focus == Some(id), time)
        };
        let size = vp.builder.inner_size.unwrap_or(egui::vec2(800.0, 600.0));
        let mut info = egui::ViewportInfo { focused: Some(focused), ..Default::default() };
        if close {
            info.events.push(egui::ViewportEvent::Close);
        }
        let input = egui::RawInput {
            viewport_id: id,
            viewports: std::iter::once((id, info)).collect(),
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            focused,
            time: Some(time),
            ..Default::default()
        };
        let mut ui_cb = vp.viewport_ui_cb;
        let mut out = ctx.run_ui(input, |ui| ui_cb(ui));
        out.textures_delta.clear();
        if let Some(u) = out.platform_output.accesskit_update {
            let mut w = windows.borrow_mut();
            w.a11y_focus.insert(id, u.focus);
            let (ids, nodes) = u.nodes.into_iter().unzip();
            w.node_ids.insert(id, ids);
            w.nodes.insert(id, nodes);
        }
    }

    fn frame(&mut self, events: Vec<egui::Event>) {
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)), events, ..Default::default() };
        self.run(input);
    }

    /// Exactly one frame in which the window system asks the main window to close (its close
    /// button), with nothing after it (`close_main_window` adds a frame).
    fn request_close(&mut self) {
        let mut input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)), ..Default::default() };
        input.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
        self.run(input);
    }

    /// Commands the app sent to the main window since `take_commands` last took them, kept.
    fn root_commands(&self) -> Vec<egui::ViewportCommand> {
        self.windows.borrow().commands.get(&egui::ViewportId::ROOT).cloned().unwrap_or_default()
    }

    /// A test app playing through the real engine, with no device: every UI frame is followed by
    /// the audio callbacks a device would make meanwhile, and [`Self::listen_loop`] records them.
    fn with_engine() -> Self {
        Self::with_engine_limits(|_| {})
    }

    /// [`Self::with_engine`] with the app's limits, which the engine is built with, changed by `limits`.
    fn with_engine_limits(limits: impl FnOnce(&mut rawdawg_types::limits::EngineLimits)) -> Self {
        let mut h = Self::new(None);
        limits(&mut h.app.limits);
        let (sys, engine) = crate::audio::AudioSystem::without_device(rawdawg_types::units::SampleRate(48_000), &h.app.limits);
        h.app.audio = AudioState::Running(Box::new(sys));
        h.engine = Some(engine);
        h.app.recompile();
        assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
        h.frame(vec![]);
        h
    }

    /// Replace the engine as an audio restart does (a device or buffer change): a new deviceless
    /// engine takes the old one's place and the app sets it up ([`App::engine_started`]).
    fn restart_engine(&mut self) {
        let (sys, engine) = crate::audio::AudioSystem::without_device(rawdawg_types::units::SampleRate(48_000), &self.app.limits);
        self.app.audio = AudioState::Running(Box::new(sys));
        self.engine = Some(engine);
        self.app.engine_started();
    }

    /// Render `blocks` audio callbacks (left then right per block); nothing without an engine.
    fn play_blocks(&mut self, blocks: usize) -> Vec<f32> {
        let Some(engine) = self.engine.as_mut() else { return Vec::new() };
        let mut out = Vec::with_capacity(blocks * 2 * BLOCK);
        let (mut l, mut r) = ([0.0f32; BLOCK], [0.0f32; BLOCK]);
        for _ in 0..blocks {
            l.fill(0.0);
            r.fill(0.0);
            engine.render_block(&mut l, &mut r);
            out.extend_from_slice(&l);
            out.extend_from_slice(&r);
        }
        out
    }

    /// The audio callbacks that pass during one UI frame.
    fn play_frame(&mut self) {
        if !self.audio_held {
            self.play_blocks(BLOCKS_PER_FRAME);
        }
    }

    /// Play on to the next start of the pattern loop, then return one whole loop (left then
    /// right per block), so every edit made before has settled.
    fn listen_loop(&mut self) -> Vec<f32> {
        assert!(self.app.is_playing(), "the transport plays");
        let pattern = self.app.project.selected_pattern.and_then(|id| self.app.project.pattern(id)).expect("a pattern");
        let tempo = self.app.project.tempo_map().unwrap();
        let loop_frames = tempo.tick_to_frame(pattern.length_ticks, rawdawg_types::units::SampleRate(48_000)) as usize;
        assert_eq!(loop_frames % BLOCK, 0, "loops start on a callback");
        let position = |h: &Harness| h.engine.as_ref().unwrap().position_frame();
        while position(self) != 0 {
            self.play_blocks(1);
        }
        self.play_blocks(loop_frames / BLOCK)
    }

    /// The shapes one frame paints.
    fn shapes(&mut self) -> Vec<egui::epaint::ClippedShape> {
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)), ..Default::default() };
        self.run(input).shapes
    }

    /// Events for an OS window (it takes the keyboard), then a main-window frame that draws it.
    fn in_window(&mut self, id: egui::ViewportId, events: Vec<egui::Event>) {
        // a person acts after what they see has settled (the window's checks run on threads)
        if !events.is_empty() {
            self.settle_workers();
        }
        {
            let mut w = self.windows.borrow_mut();
            if w.focus != Some(id) {
                w.focus = Some(id);
                w.pending.entry(id).or_default().push(egui::Event::WindowFocused(true));
            }
            w.pending.entry(id).or_default().extend(events);
        }
        self.frame(vec![]);
    }

    /// Events for an OS window at once, without waiting for its checks (a fast hand).
    fn in_window_now(&mut self, id: egui::ViewportId, events: Vec<egui::Event>) {
        self.windows.borrow_mut().pending.entry(id).or_default().extend(events);
        self.frame(vec![]);
    }

    /// Whether the last frame drew this OS window, and how it was built.
    fn window(&self, id: egui::ViewportId) -> Option<(egui::ViewportBuilder, egui::ViewportClass)> {
        self.windows.borrow().shown.get(&id).cloned()
    }

    /// Text and bounds (in the window) of every labelled widget an OS window draws.
    fn window_nodes(&mut self, id: egui::ViewportId) -> Vec<(String, egui::Rect)> {
        self.ctx.enable_accesskit();
        self.settle_workers();
        self.frame(vec![]);
        let nodes = self.windows.borrow().nodes.get(&id).cloned().unwrap_or_default();
        nodes
            .iter()
            .flat_map(|n| {
                let r = Self::node_rect(n);
                n.label().into_iter().chain(n.value()).map(move |t| (t.to_owned(), r))
            })
            .collect()
    }

    fn window_texts(&mut self, id: egui::ViewportId) -> Vec<String> {
        self.window_nodes(id).into_iter().map(|(t, _)| t).collect()
    }

    fn window_node(&mut self, id: egui::ViewportId, text: &str) -> Option<egui::Rect> {
        self.window_nodes(id).into_iter().filter(|(t, _)| t == text).map(|(_, r)| r).min_by(|a, b| a.top().total_cmp(&b.top()))
    }

    /// The accessibility id of the widget with this text in an OS window, as a screen reader or
    /// a switch control addresses it.
    fn window_node_id(&mut self, id: egui::ViewportId, text: &str) -> Option<egui::accesskit::NodeId> {
        self.ctx.enable_accesskit();
        self.settle_workers();
        self.frame(vec![]);
        let w = self.windows.borrow();
        let (nodes, ids) = (w.nodes.get(&id)?, w.node_ids.get(&id)?);
        nodes.iter().zip(ids).find(|(n, _)| n.label() == Some(text)).map(|(_, i)| *i)
    }

    /// The text of the widget that has the keyboard in an OS window.
    fn window_focus(&mut self, id: egui::ViewportId) -> Option<String> {
        self.ctx.enable_accesskit();
        self.frame(vec![]);
        let w = self.windows.borrow();
        let at = w.node_ids.get(&id)?.iter().position(|i| Some(i) == w.a11y_focus.get(&id))?;
        w.nodes.get(&id)?[at].label().map(str::to_owned)
    }

    fn window_click_at(&mut self, id: egui::ViewportId, pos: egui::Pos2, clicks: usize) {
        // a separate click, as a person makes it (not part of the previous one's double click)
        *self.windows.borrow_mut().time.entry(id).or_default() += 1.0;
        self.in_window(id, vec![egui::Event::PointerMoved(pos)]);
        for _ in 0..clicks {
            let b = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
            self.in_window(id, vec![b(true)]);
            self.in_window(id, vec![b(false)]);
        }
        self.in_window(id, vec![]);
        // and what the click started (checks on worker threads) has answered
        self.settle_workers();
    }

    /// Click the widget with this text in an OS window, without waiting for what it starts (a
    /// save held by the test).
    fn window_click_no_wait(&mut self, id: egui::ViewportId, label: &str) {
        let r = self.window_node(id, label).unwrap_or_else(|| panic!("{label:?} not drawn in {id:?}: {:?}", self.window_texts(id)));
        *self.windows.borrow_mut().time.entry(id).or_default() += 1.0;
        self.in_window(id, vec![egui::Event::PointerMoved(r.center())]);
        let b = |pressed| egui::Event::PointerButton { pos: r.center(), button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        self.in_window(id, vec![b(true)]);
        self.in_window(id, vec![b(false)]);
        self.in_window(id, vec![]);
    }

    /// Click the widget with this text in an OS window.
    fn window_click(&mut self, id: egui::ViewportId, label: &str) {
        let r = self.window_node(id, label).unwrap_or_else(|| panic!("{label:?} not drawn in {id:?}: {:?}", self.window_texts(id)));
        self.window_click_at(id, r.center(), 1);
    }

    fn window_double_click(&mut self, id: egui::ViewportId, label: &str) {
        let r = self.window_node(id, label).unwrap_or_else(|| panic!("{label:?} not drawn in {id:?}: {:?}", self.window_texts(id)));
        self.window_click_at(id, r.center(), 2);
    }

    fn window_key(&mut self, id: egui::ViewportId, key: egui::Key, modifiers: egui::Modifiers) {
        self.in_window(id, vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }]);
        self.in_window(id, vec![egui::Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers }]);
        self.in_window(id, vec![]);
        self.settle_workers();
    }

    fn window_type(&mut self, id: egui::ViewportId, text: &str) {
        self.in_window(id, vec![egui::Event::Text(text.to_owned())]);
    }

    /// Another application takes the keyboard (neither of rawDAWg's windows has it).
    fn other_app_takes_focus(&mut self) {
        {
            let mut w = self.windows.borrow_mut();
            if let Some(other) = w.focus.take() {
                w.pending.entry(other).or_default().push(egui::Event::WindowFocused(false));
            }
        }
        self.frame_unfocused();
        self.frame_unfocused();
    }

    /// The main window's close button.
    fn close_main_window(&mut self) {
        let mut input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)), ..Default::default() };
        input.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
        self.run(input);
        self.frame(vec![]);
    }

    /// Commands the app sent to a window since the last call.
    fn take_commands(&mut self, id: egui::ViewportId) -> Vec<egui::ViewportCommand> {
        self.windows.borrow_mut().commands.remove(&id).unwrap_or_default()
    }

    /// The window's own close button (the system's title bar).
    fn window_close(&mut self, id: egui::ViewportId) {
        self.windows.borrow_mut().close.insert(id);
        self.in_window(id, vec![]);
    }

    /// Frames until a running Save As (its trash step included) answered.
    fn settle_trash(&mut self) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < until {
            self.frame(vec![]);
            if self.app.files.save_job.is_none() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("the save never answered");
    }

    /// Frames until the Save As window's worker threads answered (a few milliseconds).
    fn settle_workers(&mut self) {
        // one frame first: a change made outside the window (a test setting the name) starts its
        // check only when the window draws
        self.frame(vec![]);
        // (by time, not by frames: under a full parallel test run a save can take seconds)
        let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < until {
            if !self.app.files.save_as.busy() && !self.app.files.open.busy() && self.app.files.save_job.is_none() {
                return;
            }
            self.frame(vec![]);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("the Save As window's checks never answered ({}; save running {})", self.app.files.save_as.busy_with(), self.app.files.save_job.is_some());
    }

    /// Frames until the Open window read its folder and the sidebar, and looked up what was asked.
    fn settle_open(&mut self) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < until {
            self.frame(vec![]);
            if !self.app.files.open.busy() {
                self.frame(vec![]);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("the Open window never settled in {}: {}", self.app.files.open.browser.dir.display(), self.app.files.open.busy_with());
    }

    /// Frames until the Save As window read its folder and the sidebar.
    fn settle_save_as(&mut self) {
        for _ in 0..1000 {
            self.frame(vec![]);
            if !self.app.files.save_as.busy() {
                self.frame(vec![]);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("the Save As window never finished reading {}", self.app.files.save_as.browser.dir.display());
    }

    /// The topmost drawn widget with exactly this text.
    fn node(&mut self, text: &str) -> Option<egui::Rect> {
        self.drawn_nodes().into_iter().filter(|(t, _)| t == text).map(|(_, r)| r).min_by(|a, b| a.top().total_cmp(&b.top()))
    }

    /// Scroll the editor panel (under the playlist) until `find` sees the widget inside its
    /// visible part (laid-out widgets scrolled away are clipped and take no input).
    fn scroll_into_view(&mut self, what: &str, find: impl Fn(&mut Harness) -> Option<egui::Rect>) -> egui::Rect {
        for _ in 0..80 {
            let clip = self.app.editor_clip;
            let at = clip.center();
            match find(self) {
                Some(r) if r.top() >= clip.top() + 2.0 && r.bottom() <= clip.bottom() - 2.0 => return r,
                Some(r) if r.top() < clip.top() + 2.0 => self.scroll(at, 90.0),
                _ => self.scroll(at, -90.0),
            }
        }
        panic!("{what} never came into view")
    }

    /// Every label and value drawn in one frame, read from egui's accessibility tree.
    fn drawn_texts(&mut self) -> Vec<String> {
        self.drawn_nodes().into_iter().map(|(t, _)| t).collect()
    }

    /// Every label and value drawn in the frame that carries `events` (that frame's own
    /// accessibility tree, not the next one's).
    fn drawn_texts_in(&mut self, events: Vec<egui::Event>) -> Vec<String> {
        self.ctx.enable_accesskit();
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)), events, ..Default::default() };
        let update = self.run(input).platform_output.accesskit_update.expect("accessibility tree");
        update.nodes.into_iter().flat_map(|(_, n)| n.label().into_iter().chain(n.value()).map(str::to_owned).collect::<Vec<_>>()).collect()
    }

    /// Text and on-screen bounds of every labelled widget drawn in one frame.
    fn drawn_nodes(&mut self) -> Vec<(String, egui::Rect)> {
        self.accessibility_nodes()
            .iter()
            .flat_map(|n| {
                let r = Self::node_rect(n);
                n.label().into_iter().chain(n.value()).map(move |t| (t.to_owned(), r))
            })
            .collect()
    }

    fn node_rect(node: &egui::accesskit::Node) -> egui::Rect {
        node.bounds().map(|b| egui::Rect::from_min_max(egui::pos2(b.x0 as f32, b.y0 as f32), egui::pos2(b.x1 as f32, b.y1 as f32))).unwrap_or(egui::Rect::NOTHING)
    }

    /// The label of the main window's widget that has the keyboard, as a screen reader reads it.
    fn main_focus(&mut self) -> Option<String> {
        self.ctx.enable_accesskit();
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)), ..Default::default() };
        let update = self.run(input).platform_output.accesskit_update.expect("accessibility tree");
        update.nodes.into_iter().find(|(id, _)| *id == update.focus).and_then(|(_, n)| n.label().map(str::to_owned))
    }

    /// The main window's accessibility nodes labelled `label`, as a screen reader finds them.
    fn main_node_ids(&mut self, label: &str) -> Vec<egui::accesskit::NodeId> {
        self.main_node_ids_where(|l| l == label)
    }

    /// The main window's accessibility node whose value (a text field's text) is `value`.
    fn main_node_with_value(&mut self, value: &str) -> Option<egui::accesskit::NodeId> {
        self.ctx.enable_accesskit();
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)), ..Default::default() };
        let update = self.run(input).platform_output.accesskit_update.expect("accessibility tree");
        update.nodes.into_iter().find(|(_, n)| n.value() == Some(value)).map(|(id, _)| id)
    }

    /// The main window's first accessibility node (in tree order) that `wanted` accepts.
    fn main_node_where(&mut self, wanted: impl Fn(&egui::accesskit::Node) -> bool) -> Option<egui::accesskit::NodeId> {
        self.ctx.enable_accesskit();
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)), ..Default::default() };
        let update = self.run(input).platform_output.accesskit_update.expect("accessibility tree");
        update.nodes.into_iter().find(|(_, n)| wanted(n)).map(|(id, _)| id)
    }

    /// The main window's accessibility nodes whose label `wanted` accepts.
    fn main_node_ids_where(&mut self, wanted: impl Fn(&str) -> bool) -> Vec<egui::accesskit::NodeId> {
        self.ctx.enable_accesskit();
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)), ..Default::default() };
        let update = self.run(input).platform_output.accesskit_update.expect("accessibility tree");
        update.nodes.into_iter().filter(|(_, n)| n.label().is_some_and(&wanted)).map(|(id, _)| id).collect()
    }

    fn accessibility_nodes(&mut self) -> Vec<egui::accesskit::Node> {
        self.ctx.enable_accesskit();
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)), ..Default::default() };
        self.run(input).platform_output.accesskit_update.expect("accessibility tree").nodes.into_iter().map(|(_, node)| node).collect()
    }

    fn rect(&self, id: egui::Id) -> egui::Rect {
        self.ctx.read_response(id).unwrap_or_else(|| panic!("no widget with id {id:?} was drawn")).rect
    }

    fn move_to(&mut self, pos: egui::Pos2) {
        self.pointer = pos;
        self.frame(vec![egui::Event::PointerMoved(pos)]);
    }

    fn click_at(&mut self, pos: egui::Pos2, button: egui::PointerButton) {
        self.move_to(pos);
        self.frame(vec![egui::Event::PointerButton { pos, button, pressed: true, modifiers: egui::Modifiers::NONE }]);
        self.frame(vec![egui::Event::PointerButton { pos, button, pressed: false, modifiers: egui::Modifiers::NONE }]);
        self.frame(vec![]);
    }

    fn drag(&mut self, from: egui::Pos2, to: egui::Pos2, button: egui::PointerButton) {
        self.move_to(from);
        self.frame(vec![egui::Event::PointerButton { pos: from, button, pressed: true, modifiers: egui::Modifiers::NONE }]);
        let steps = 6;
        for i in 1..=steps {
            let p = from + (to - from) * (i as f32 / steps as f32);
            self.frame(vec![egui::Event::PointerMoved(p)]);
        }
        self.frame(vec![egui::Event::PointerButton { pos: to, button, pressed: false, modifiers: egui::Modifiers::NONE }]);
        self.frame(vec![]);
    }

    /// Two-finger trackpad scroll at `at` (negative `dy` reveals content further down).
    fn scroll(&mut self, at: egui::Pos2, dy: f32) {
        let wheel = |phase| egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, dy),
            phase,
            source: egui::MouseWheelSource::Trackpad,
            modifiers: egui::Modifiers::NONE,
        };
        self.move_to(at);
        self.frame(vec![wheel(egui::TouchPhase::Start), wheel(egui::TouchPhase::Move)]);
        self.frame(vec![wheel(egui::TouchPhase::End)]);
        self.frame(vec![]);
    }

    /// Run frames until the widget `id` stops moving (scroll animations finished).
    fn settle(&mut self, id: egui::Id) {
        let mut last = self.rect(id);
        for _ in 0..600 {
            self.frame(vec![]);
            let now = self.rect(id);
            if now == last {
                return;
            }
            last = now;
        }
        panic!("{id:?} kept moving");
    }

    /// One frame with the window out of focus (another application took it).
    fn frame_unfocused(&mut self) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            focused: false,
            events: vec![egui::Event::WindowFocused(false)],
            ..Default::default()
        };
        self.run(input);
    }

    /// A key event as the OS sends it (`repeat`: auto-repeat while held).
    fn key_event(&mut self, key: egui::Key, pressed: bool, repeat: bool, modifiers: egui::Modifiers) {
        // the platform reports a change of held modifiers before the key, as egui expects
        self.frame(vec![egui::Event::ModifiersChanged(modifiers), egui::Event::Key { key, physical_key: None, pressed, repeat, modifiers }]);
    }

    /// One frame with `events`; the texts the app put on the system clipboard in it.
    fn frame_copied(&mut self, events: Vec<egui::Event>) -> Vec<String> {
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)), events, ..Default::default() };
        self.run(input)
            .platform_output
            .commands
            .into_iter()
            .filter_map(|c| match c {
                egui::OutputCommand::CopyText(t) => Some(t),
                _ => None,
            })
            .collect()
    }

    fn key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        self.frame(vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }]);
        self.frame(vec![egui::Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers }]);
        self.frame(vec![]);
    }

    fn lane_notes(&self) -> Vec<rawdawg_project::Note> {
        let pid = self.app.project.selected_pattern.unwrap();
        let cid = self.app.selected_channel.unwrap();
        self.app.project.pattern(pid).unwrap().lanes.iter().find(|l| l.channel_id == cid).map(|l| l.notes.clone()).unwrap_or_default()
    }
}

#[test]
fn rack_steps_toggle_notes_and_undo_restores() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Rack;
    h.frame(vec![]);
    let cid = h.app.selected_channel.unwrap();
    assert!(h.lane_notes().is_empty());
    let step3 = h.rect(egui::Id::unique(("step", cid, 2usize)));
    h.click_at(step3.center(), egui::PointerButton::Primary);
    let notes = h.lane_notes();
    assert_eq!(notes.len(), 1, "clicking a step adds one note");
    assert_eq!(notes[0].tick, Tick(480), "step 3 of a 1/16 grid");
    assert_eq!(notes[0].duration_ticks, Tick(240));
    // click again: removed
    h.click_at(step3.center(), egui::PointerButton::Primary);
    assert!(h.lane_notes().is_empty());
    // undo brings it back, redo removes it
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.lane_notes().len(), 1);
    h.key(egui::Key::Z, egui::Modifiers::CTRL | egui::Modifiers::SHIFT);
    assert!(h.lane_notes().is_empty());
    // paint across steps 5..8 by dragging
    let s5 = h.rect(egui::Id::unique(("step", cid, 4usize)));
    let s8 = h.rect(egui::Id::unique(("step", cid, 7usize)));
    h.drag(s5.center(), s8.center(), egui::PointerButton::Primary);
    let ticks: Vec<i64> = h.lane_notes().iter().map(|n| n.tick.0).collect();
    assert_eq!(ticks.len(), 4, "drag paints every step it crosses: {ticks:?}");
    assert!(ticks.contains(&960) && ticks.contains(&1680));
}

#[test]
fn piano_roll_draws_moves_and_deletes_notes_with_the_mouse() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::PianoRoll;
    h.frame(vec![]);
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    // click at beat 2, pitch E4 (64)
    let p = super::piano_roll::grid_point(&h.app.piano_roll, surface, 960 + 100, 64.5);
    h.click_at(p, egui::PointerButton::Primary);
    let notes = h.lane_notes();
    assert_eq!(notes.len(), 1, "click in empty grid draws a note");
    assert_eq!(notes[0].pitch, 64);
    assert_eq!(notes[0].tick, Tick(960), "snapped to the 1/16 grid");
    assert_eq!(notes[0].duration_ticks, Tick(240), "default length one grid step");
    // drag the note body one beat right and two semitones up
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    let from = super::piano_roll::grid_point(&h.app.piano_roll, surface, 960 + 60, 64.5);
    let to = super::piano_roll::grid_point(&h.app.piano_roll, surface, 1920 + 60, 66.5);
    h.drag(from, to, egui::PointerButton::Primary);
    let notes = h.lane_notes();
    assert_eq!(notes.len(), 1, "{:?}", notes.iter().map(|n| (n.tick.0, n.pitch, n.duration_ticks.0)).collect::<Vec<_>>());
    assert_eq!((notes[0].tick, notes[0].pitch), (Tick(1920), 66), "moved by a beat and two semitones (one undo entry)");
    assert!(h.app.history.can_undo());
    // right-click deletes
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    let on_note = super::piano_roll::grid_point(&h.app.piano_roll, surface, 1920 + 60, 66.5);
    h.click_at(on_note, egui::PointerButton::Secondary);
    assert!(h.lane_notes().is_empty(), "right-click removes the note");
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.lane_notes().len(), 1, "undo restores the deleted note");
    // chord insertion: select Major, click at C4
    h.app.piano_roll.chord = super::piano_roll::Chord::Major;
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    let p = super::piano_roll::grid_point(&h.app.piano_roll, surface, 2880 + 30, 60.5);
    h.click_at(p, egui::PointerButton::Primary);
    let mut pitches: Vec<u8> = h.lane_notes().iter().filter(|n| n.tick == Tick(2880)).map(|n| n.pitch).collect();
    pitches.sort_unstable();
    assert_eq!(pitches, vec![60, 64, 67], "major chord at the pointer");
}

/// A C major chord drawn at the pattern's start in the piano roll (selected, the roll the key
/// target), and the lane's notes.
fn roll_with_a_chord() -> (Harness, Vec<rawdawg_project::Note>) {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::PianoRoll;
    h.frame(vec![]);
    h.app.piano_roll.chord = super::piano_roll::Chord::Major;
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    h.click_at(super::piano_roll::grid_point(&h.app.piano_roll, surface, 30, 60.5), egui::PointerButton::Primary);
    h.app.piano_roll.chord = super::piano_roll::Chord::None;
    let notes = h.lane_notes();
    assert_eq!(notes.iter().map(|n| (n.tick.0, n.pitch)).collect::<Vec<_>>(), vec![(0, 60), (0, 64), (0, 67)]);
    assert_eq!(h.app.piano_roll.selection, notes.iter().map(|n| n.id).collect(), "the drawn chord is selected");
    assert_eq!(h.app.key_target, super::KeyTarget::PianoRoll);
    (h, notes)
}

#[test]
fn piano_roll_copies_and_pastes_through_the_clipboard_events_the_window_sends() {
    // Ctrl+C and Ctrl+V reach the app as Event::Copy and Event::Paste, never as keys (egui-winit)
    let (mut h, notes) = roll_with_a_chord();
    let revision = h.app.history.revision();
    let copied = h.frame_copied(vec![egui::Event::Copy]);
    assert_eq!(copied, vec![super::piano_roll::clipboard_text(3)], "a description on the system clipboard, so the next Ctrl+V arrives");
    assert_eq!(h.app.status_line, "3 notes copied");
    assert_eq!((h.lane_notes(), h.app.history.revision()), (notes.clone(), revision), "copy changes nothing");
    // pasted at the playhead (in view), whatever text the system clipboard holds now
    h.app.seek(1920);
    h.frame(vec![egui::Event::Paste("text copied in another program".into())]);
    let lane = h.lane_notes();
    assert_eq!(lane.len(), 6, "{lane:?}");
    let pasted: Vec<_> = lane.iter().filter(|n| notes.iter().all(|o| o.id != n.id)).copied().collect();
    assert_eq!(pasted.iter().map(|n| (n.tick.0, n.pitch, n.duration_ticks.0)).collect::<Vec<_>>(), vec![(1920, 60, 240), (1920, 64, 240), (1920, 67, 240)]);
    assert!(notes.iter().all(|o| lane.contains(o)), "the copied notes are untouched");
    assert_eq!(h.app.piano_roll.selection, pasted.iter().map(|n| n.id).collect(), "the pasted notes, and only they, are selected");
    assert_eq!(h.app.status_line, "Pasted 3 notes");
    // one undo step
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.lane_notes(), notes, "one undo takes the whole paste back");
    // an image on the system clipboard is a paste too (egui-winit sends PasteImage then)
    h.frame(vec![egui::Event::PasteImage(std::sync::Arc::new(egui::ColorImage::filled([1, 1], egui::Color32::BLACK)))]);
    assert_eq!(h.lane_notes().len(), 6, "pasted again");
}

#[test]
fn piano_roll_cuts_through_the_clipboard_event_in_one_undo_step() {
    let (mut h, notes) = roll_with_a_chord();
    let copied = h.frame_copied(vec![egui::Event::Cut]);
    assert_eq!(copied, vec![super::piano_roll::clipboard_text(3)]);
    assert!(h.lane_notes().is_empty(), "cut removes the selected notes");
    assert!(h.app.piano_roll.selection.is_empty());
    assert_eq!(h.app.status_line, "3 notes cut");
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.lane_notes(), notes, "one undo brings all three back");
    h.key(egui::Key::Z, egui::Modifiers { ctrl: true, shift: true, ..Default::default() });
    assert!(h.lane_notes().is_empty(), "redone");
    // and the cut notes paste back where the playhead is
    h.app.seek(960);
    h.frame(vec![egui::Event::Paste("x".into())]);
    assert_eq!(h.lane_notes().iter().map(|n| (n.tick.0, n.pitch)).collect::<Vec<_>>(), vec![(960, 60), (960, 64), (960, 67)]);
    // with nothing selected, cut and copy change nothing and keep the clipboard
    h.app.piano_roll.selection.clear();
    let (lane, revision) = (h.lane_notes(), h.app.history.revision());
    assert!(h.frame_copied(vec![egui::Event::Cut]).is_empty(), "nothing put on the system clipboard");
    assert!(h.frame_copied(vec![egui::Event::Copy]).is_empty());
    assert_eq!((h.lane_notes(), h.app.history.revision()), (lane, revision));
    assert_eq!(h.app.piano_roll.clipboard.len(), 3, "the clipboard keeps the cut notes");
}

#[test]
fn a_focused_text_field_keeps_its_clipboard_events_from_the_piano_roll() {
    let (mut h, notes) = roll_with_a_chord();
    h.frame_copied(vec![egui::Event::Copy]);
    // the browser's search field takes the focus; the roll is still the key target
    let browser = h.node("Browser").expect("the browser's heading");
    let field = h
        .accessibility_nodes()
        .iter()
        .filter(|n| n.role() == egui::Role::TextInput)
        .map(Harness::node_rect)
        .filter(|r| r.min.y >= browser.max.y && r.center().x < browser.max.x + 200.0)
        .min_by(|a, b| a.min.y.total_cmp(&b.min.y))
        .expect("the browser's search field, below its heading");
    h.click_at(field.center(), egui::PointerButton::Primary);
    assert!(h.ctx.memory(|m| m.focused().is_some()), "the field has the focus");
    assert_eq!(h.app.key_target, super::KeyTarget::PianoRoll);
    let revision = h.app.history.revision();
    h.frame(vec![egui::Event::Paste("pad".into())]);
    assert_eq!(h.app.browser_search, "pad", "the field received the pasted text");
    assert!(h.frame_copied(vec![egui::Event::Cut]).iter().all(|t| *t != super::piano_roll::clipboard_text(3)));
    assert_eq!((h.lane_notes(), h.app.history.revision()), (notes, revision), "nothing pasted into or cut from the lane");
}

#[test]
fn playlist_paints_clips_and_shortcuts_switch_views() {
    let mut h = Harness::new(Some("../../fixtures/demo-song.rawdawg"));
    assert_eq!(h.app.project.name, "rawDAWg Song Demo");
    let before = h.app.project.clips.len();
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    // paint the selected pattern at bar 6 on the first track
    let p = super::playlist::lane_point(&h.app.playlist, surface, 3840 * 5 + 200, 0);
    h.click_at(p, egui::PointerButton::Primary);
    assert_eq!(h.app.project.clips.len(), before + 1, "click in a lane places the selected pattern");
    let clip = h.app.project.clips.last().unwrap().clone();
    assert_eq!(clip.start_tick, Tick(3840 * 5), "snapped to the beat grid");
    assert_eq!(clip.length_ticks, Tick(3840), "one pattern length");
    // select it and press Delete
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    let on_clip = super::playlist::lane_point(&h.app.playlist, surface, 3840 * 5 + 1000, 0);
    h.click_at(on_clip, egui::PointerButton::Primary);
    assert!(h.app.playlist.selection.contains(&clip.id), "click selects the clip");
    h.move_to(on_clip);
    h.key(egui::Key::Delete, egui::Modifiers::NONE);
    assert_eq!(h.app.project.clips.len(), before, "Delete removes the selected clip");
    // view shortcuts
    h.key(egui::Key::F7, egui::Modifiers::NONE);
    assert_eq!(h.app.editor_view, EditorView::PianoRoll);
    h.key(egui::Key::F6, egui::Modifiers::NONE);
    assert_eq!(h.app.editor_view, EditorView::Rack);
    h.key(egui::Key::F8, egui::Modifiers::NONE);
    assert_eq!(h.app.editor_view, EditorView::Synth);
}

#[test]
fn window_is_dark_only_and_draws_every_view_without_panicking() {
    let mut h = Harness::new(Some("../../fixtures/demo-graph.rawdawg"));
    h.app.synth_panel.advanced = true;
    for view in [EditorView::Rack, EditorView::PianoRoll, EditorView::Automation, EditorView::Synth] {
        h.app.editor_view = view;
        h.frame(vec![]);
        h.frame(vec![]);
    }
    let visuals = h.ctx.global_style().visuals.clone();
    assert!(visuals.dark_mode, "the owned UI is dark only");
    assert_eq!(visuals.panel_fill, theme::PANEL);
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
}

#[test]
fn multiband_canvas_paints_one_band_per_gesture_and_undo_restores_it() {
    use rawdawg_effects::distortion::multiband::{Multiband, TYPE_ID};
    let mut h = Harness::with_preset(Some("../../fixtures/demo-song.rawdawg"), Some(&format!("effect:{TYPE_ID}")));
    let iid = h.app.effect_editor.expect("the preset opened a fresh insert");
    assert_eq!(h.app.editor_view, EditorView::Effect);
    let bands = |h: &mut Harness| h.app.other_mirrors.get_mut(&iid).unwrap().as_any_mut().downcast_mut::<Multiband>().unwrap().bands();
    assert_eq!(bands(&mut h)[1].0, 0.0, "fresh insert: no drive");
    let canvas = h.rect(egui::Id::unique("multiband-canvas"));
    let rows = (canvas.height() - 14.0) / 3.0;
    let col = canvas.width() / 4.0;
    // drag upward in the Drive row of the second band: drive rises with the pointer
    let x = canvas.min.x + col * 1.5;
    h.drag(egui::pos2(x, canvas.min.y + rows - 6.0), egui::pos2(x, canvas.min.y + 8.0), egui::PointerButton::Primary);
    let painted = bands(&mut h);
    assert!(painted[1].0 > 30.0, "band 1 drive painted high: {}", painted[1].0);
    assert_eq!(painted[0].0, 0.0, "neighbouring band untouched");
    assert_eq!(painted[1].1, 100.0, "mix row untouched");
    // the whole stroke is one undo entry; undo restores the unpainted band
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(bands(&mut h)[1].0, 0.0, "undo restores the band in one step");
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
}

#[test]
fn rack_randomize_morph_pad_and_parallel_branch_are_single_undo_steps() {
    use rawdawg_effects::reverb;
    let mut h = Harness::with_preset(Some("../../fixtures/demo-song.rawdawg"), Some(&format!("effect:{}", reverb::TYPE_ID)));
    let iid = h.app.effect_editor.expect("the preset opened a fresh insert");
    let mixer_id = h.app.project.mixer.channels.first().unwrap().id;
    h.app.editor_view = EditorView::Mixer;
    h.app.mixer.selected = Some(mixer_id);
    h.frame(vec![]);
    h.frame(vec![]);
    // mirrors are rebuilt lazily after undo: always go through the effect panel's ensure
    let param = |h: &mut Harness, id: u32| {
        super::effect_panel::ensure_mirror(&mut h.app, iid).unwrap();
        h.app.other_mirrors[&iid].param(rawdawg_types::ParamId(id)).unwrap()
    };
    let before_decay = param(&mut h, reverb::P_DECAY);
    let before_mix = param(&mut h, reverb::P_MIX);
    let undo_depth = |h: &Harness| h.app.history.undo_len();
    let depth0 = undo_depth(&h);
    // randomize at full chaos: something moves, mix stays (locked by default), one undo step restores
    h.app.mixer.chaos = 100.0;
    let changed = super::mixer::randomize_rack(&mut h.app, mixer_id);
    assert_eq!(changed, 1, "the one insert changed");
    let snap: Vec<f32> = reverb::DESCRIPTORS.iter().map(|d| param(&mut h, d.id.0)).collect();
    let base: Vec<f32> = reverb::DESCRIPTORS.iter().map(|d| d.default_normalized).collect();
    assert_ne!(snap, base, "randomize changed parameters");
    assert_eq!(param(&mut h, reverb::P_MIX), before_mix, "mix is locked by default");
    assert_eq!(undo_depth(&h), depth0 + 1, "one undo entry");
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    h.frame(vec![]);
    assert_eq!(param(&mut h, reverb::P_DECAY), before_decay, "undo restores the rack");
    // morph: store A..D with different decays, drag on the pad, release → one undo entry
    let set_decay = |h: &mut Harness, v: f32| {
        super::effect_panel::ensure_mirror(&mut h.app, iid).unwrap();
        super::mixer::apply_rack_values(&mut h.app, &[(iid, vec![(rawdawg_types::ParamId(reverb::P_DECAY), v)])], None, false);
    };
    for (i, v) in [0.1f32, 0.9, 0.1, 0.9].iter().enumerate() {
        set_decay(&mut h, *v);
        let m = h.app.project.mixer_channel(mixer_id).cloned().unwrap();
        let snap = super::mixer::rack_snapshot(&h.app, &m);
        h.app.mixer.morph_slots.entry(mixer_id).or_default()[i] = Some(snap);
    }
    set_decay(&mut h, 0.5);
    h.frame(vec![]);
    let depth1 = undo_depth(&h);
    let pad = h.rect(egui::Id::unique(("morph-pad", mixer_id)));
    // drag from the left edge (A/C: decay 0.1) to the right edge (B/D: decay 0.9)
    h.drag(egui::pos2(pad.min.x + 2.0, pad.center().y), egui::pos2(pad.max.x - 2.0, pad.center().y), egui::PointerButton::Primary);
    let decay = param(&mut h, reverb::P_DECAY);
    assert!(decay > 0.85, "morph moved the decay toward the right corners: {decay}");
    assert_eq!(undo_depth(&h), depth1 + 1, "the whole morph drag is one undo entry");
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    h.frame(vec![]);
    assert!((param(&mut h, reverb::P_DECAY) - 0.5).abs() < 1e-6, "undo restores the pre-drag rack");
    // parallel branch: a new bus fed by a 0 dB post-fader send, routed like the channel
    let m = h.app.project.mixer_channel(mixer_id).cloned().unwrap();
    let mut cmds = Vec::new();
    let bus = super::mixer::add_parallel_branch(&m, &mut cmds);
    for c in cmds {
        h.app.apply(c);
    }
    let src = h.app.project.mixer_channel(mixer_id).unwrap();
    assert!(src.sends.iter().any(|s| s.target_id == bus && s.level_db.0 == 0.0 && s.tap == rawdawg_project::SendTap::PostFader));
    let b = h.app.project.mixer_channel(bus).unwrap();
    assert_eq!(b.output_id, src.output_id);
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert!(h.app.project.mixer_channel(bus).is_none(), "one undo removes the branch and its send");
    assert!(!h.app.project.mixer_channel(mixer_id).unwrap().sends.iter().any(|s| s.target_id == bus));
}

#[test]
fn midi_learn_maps_a_cc_to_an_effect_parameter_and_lfo_clips_modulate_it() {
    use rawdawg_effects::reverb;
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    let mut h = Harness::with_preset(Some("../../fixtures/demo-song.rawdawg"), Some(&format!("effect:{}", reverb::TYPE_ID)));
    let iid = h.app.effect_editor.expect("the preset opened a fresh insert");
    super::effect_panel::ensure_mirror(&mut h.app, iid).unwrap();
    // learn: arm, then the next controller event binds CC 74 to the decay
    h.app.arm_midi_learn(iid, reverb::P_DECAY);
    let cc = |value: f32| TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Control { cc: 74, value });
    assert!(h.app.handle_midi_control(&cc(0.3)), "the learning event is consumed");
    let mapping = h.app.midi_mapping_for(iid, reverb::P_DECAY).cloned().expect("mapping stored in the project");
    assert_eq!(mapping.cc, 74);
    assert!(h.app.handle_midi_control(&cc(0.9)), "mapped events are consumed");
    super::effect_panel::ensure_mirror(&mut h.app, iid).unwrap();
    let decay = h.app.other_mirrors[&iid].param(rawdawg_types::ParamId(reverb::P_DECAY)).unwrap();
    assert!((decay - 0.9).abs() < 1e-6, "the controller moves the parameter: {decay}");
    assert!(!h.app.handle_midi_control(&TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Control { cc: 1, value: 0.5 })), "unmapped CCs pass through");
    // LFO clip: a sine, one cycle per bar over four bars, ±0.25 around the current value (0.5)
    assert!(h.app.handle_midi_control(&cc(0.5)));
    let curves = h.app.project.automation.len();
    let clips = h.app.project.clips.len();
    super::automation::create_lfo_for(&mut h.app, iid, reverb::P_DECAY, 0, 1.0, 0.25);
    assert_eq!(h.app.project.automation.len(), curves + 1);
    assert_eq!(h.app.project.clips.len(), clips + 1);
    let curve = h.app.project.automation.last().unwrap();
    assert_eq!(curve.target.instance_id, iid);
    assert_eq!(curve.target.param_id, reverb::P_DECAY);
    assert_eq!(curve.points.len(), 65, "16 points per cycle × 4 cycles + end point");
    let (lo, hi) = curve.points.iter().fold((1.0f32, 0.0f32), |(a, b), p| (a.min(p.value), b.max(p.value)));
    assert!((hi - lo - 0.5).abs() < 0.02, "swing ±0.25: {lo}..{hi}");
    assert!(curve.points.windows(2).all(|w| w[1].tick >= w[0].tick), "ticks are monotonic");
    assert_eq!(h.app.editor_view, EditorView::Automation);
    // square shape uses step interpolation; undo removes clip and curve together
    super::automation::create_lfo_for(&mut h.app, iid, reverb::P_DECAY, 2, 4.0, 0.1);
    assert!(h.app.project.automation.last().unwrap().points.iter().all(|p| p.interpolation == rawdawg_project::Interpolation::Step));
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.app.project.automation.len(), curves);
    assert_eq!(h.app.project.clips.len(), clips);
}

#[test]
fn armed_sample_places_an_audio_clip_and_edge_drags_trim_its_source_frames() {
    use rawdawg_project::{ClipContent, Command, Track};
    let mut h = Harness::sampler_demo();
    let asset = h.app.project.assets.iter().find(|a| a.kind == rawdawg_project::AssetKind::Audio).cloned().expect("the sampler demo has a WAV asset");
    // import records no frame count; the playlist measures the decoded sample instead
    let frames = {
        use rawdawg_audio_engine::AssetResolver;
        h.app.assets.sample(&asset.id).expect("decodes").frames()
    };
    assert_eq!(frames, 96_000, "2 s at 48 kHz");
    let tid = rawdawg_types::TrackId::new();
    h.app.apply(Command::AddTrack { track: Track { id: tid, name: "Audio".into(), color: None, mute: false, solo: false, height: None, mixer_id: None }, index: None });
    h.app.playlist.place_asset = Some(asset.id.clone());
    h.app.editor_view = EditorView::Rack;
    h.frame(vec![]);
    let before = h.app.project.clips.len();
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    let p = super::playlist::lane_point(&h.app.playlist, surface, 3840 + 100, 0);
    h.click_at(p, egui::PointerButton::Primary);
    assert_eq!(h.app.project.clips.len(), before + 1, "click places the armed sample");
    let clip = h.app.project.clips.last().unwrap().clone();
    assert_eq!(clip.track_id, tid);
    assert_eq!(clip.start_tick, Tick(3840), "snapped to the beat grid at bar 2");
    assert_eq!(clip.length_ticks, Tick(3840), "2 s at 120 BPM = one bar");
    let ClipContent::Audio { source_length_frames, source_offset_frames, playback_rate, .. } = &clip.content else { panic!("audio clip") };
    assert_eq!((*source_length_frames, *source_offset_frames, *playback_rate), (96_000, 0, 1.0));
    // drag the right edge back half a bar: the source is trimmed to one second
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    let edge = super::playlist::lane_point(&h.app.playlist, surface, clip.end_tick().0, 0) - egui::vec2(3.0, 0.0);
    let target = super::playlist::lane_point(&h.app.playlist, surface, clip.end_tick().0 - 1920, 0);
    h.drag(edge, target, egui::PointerButton::Primary);
    let trimmed = h.app.project.clips.iter().find(|c| c.id == clip.id).unwrap().clone();
    assert_eq!(trimmed.length_ticks, Tick(1920), "half a bar long now");
    let ClipContent::Audio { source_length_frames, .. } = &trimmed.content else { panic!("audio clip") };
    assert!((*source_length_frames as i64 - 48_000).abs() <= 2, "source trimmed to 1 s: {source_length_frames}");
    // trim the start by a beat: the source offset moves with it
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    let edge = super::playlist::lane_point(&h.app.playlist, surface, trimmed.start_tick.0, 0) + egui::vec2(3.0, 0.0);
    let target = super::playlist::lane_point(&h.app.playlist, surface, trimmed.start_tick.0 + 960, 0);
    h.drag(edge, target, egui::PointerButton::Primary);
    let t2 = h.app.project.clips.iter().find(|c| c.id == clip.id).unwrap().clone();
    assert_eq!(t2.start_tick, Tick(3840 + 960));
    let ClipContent::Audio { source_length_frames, source_offset_frames, .. } = &t2.content else { panic!("audio clip") };
    assert!((*source_offset_frames as i64 - 24_000).abs() <= 2, "offset follows the trimmed start: {source_offset_frames}");
    assert!((*source_length_frames as i64 - 24_000).abs() <= 2, "length shrinks accordingly: {source_length_frames}");
    // routing: the track can be sent to a bus and back, one undo each
    let bus = h.app.project.mixer.channels.iter().find(|m| m.id != h.app.project.mixer.master_id).map(|m| m.id).unwrap();
    h.app.apply(Command::SetTrackMixer { id: tid, mixer_id: Some(bus) });
    assert_eq!(h.app.project.tracks.iter().find(|t| t.id == tid).unwrap().mixer_id, Some(bus));
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.app.project.tracks.iter().find(|t| t.id == tid).unwrap().mixer_id, None);
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
}

#[test]
fn export_dialog_renders_on_a_worker_with_progress_and_midi_import_round_trips() {
    use rawdawg_audio_engine::offline::{ExportFormat, WavFormat};
    let root = std::env::temp_dir().join(format!("rawdawg-ui-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut h = Harness::new(Some("../../fixtures/demo-song.rawdawg"));
    h.app.export.open = true;
    h.app.export.song = true;
    h.app.export.format = ExportFormat::Wav(WavFormat::Pcm16);
    h.app.export.stems = true;
    h.app.export.tail_seconds = 0.1;
    h.app.export.path = root.join("mix.wav").display().to_string();
    h.frame(vec![]);
    super::export::start(&mut h.app);
    assert!(h.app.export.running(), "export runs on a worker");
    let started = std::time::Instant::now();
    while h.app.export.running() && started.elapsed().as_secs() < 60 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        h.frame(vec![]);
    }
    let result = h.app.export.last_result.clone().expect("a result message");
    assert!(result.starts_with("Exported"), "{result}");
    let mix = rawdawg_sampler::decode::decode_file(&root.join("mix.wav")).unwrap();
    assert_eq!(mix.channels.len(), 2);
    assert!(mix.frames() > 369_000, "whole song plus tail: {}", mix.frames());
    let stems: Vec<_> = std::fs::read_dir(root.join("mix-stems")).unwrap().flatten().collect();
    assert_eq!(stems.len(), h.app.project.mixer.channels.len(), "one stem per mixer channel");
    for s in &stems {
        assert_eq!(rawdawg_sampler::decode::decode_file(&s.path()).unwrap().frames(), mix.frames(), "stems share the render length");
    }
    // FLAC through the same path
    h.app.export.format = ExportFormat::Flac24;
    h.app.export.stems = false;
    h.app.export.path = root.join("mix.flac").display().to_string();
    super::export::start(&mut h.app);
    let started = std::time::Instant::now();
    while h.app.export.running() && started.elapsed().as_secs() < 60 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        h.frame(vec![]);
    }
    assert_eq!(rawdawg_sampler::decode::decode_file(&root.join("mix.flac")).unwrap().frames(), mix.frames());
    // MIDI: export the arrangement, import it back as new channels/pattern/track in one undo step
    let bytes = rawdawg_project::smf::export_song(&h.app.project).unwrap();
    let mid = root.join("song.mid");
    std::fs::write(&mid, bytes).unwrap();
    let (channels, patterns, tracks, clips) = (h.app.project.channels.len(), h.app.project.patterns.len(), h.app.project.tracks.len(), h.app.project.clips.len());
    h.app.import_midi_file(&mid);
    assert!(h.app.status_line.starts_with("Imported"), "{}", h.app.status_line);
    assert_eq!(h.app.project.channels.len(), channels + 1, "one channel per MIDI track with notes");
    assert_eq!(h.app.project.patterns.len(), patterns + 1);
    assert_eq!(h.app.project.tracks.len(), tracks + 1);
    assert_eq!(h.app.project.clips.len(), clips + 1);
    let pat = h.app.project.patterns.last().unwrap();
    let imported_notes: usize = pat.lanes.iter().map(|l| l.notes.len()).sum();
    let arranged = rawdawg_project::smf::song_notes(&h.app.project).iter().filter(|(c, _)| h.app.project.channels[..channels].iter().any(|ch| ch.id == *c)).count();
    assert_eq!(imported_notes, arranged, "every arranged note came back");
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(
        (h.app.project.channels.len(), h.app.project.patterns.len(), h.app.project.tracks.len(), h.app.project.clips.len()),
        (channels, patterns, tracks, clips),
        "one undo removes the import"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn audio_takes_are_aligned_placed_as_clips_and_recovered_after_a_crash() {
    use rawdawg_audio_io::capture::{CaptureProducer, InputChannels};
    use rawdawg_audio_io::capture_writer::CaptureWriter;
    use rawdawg_project::{ClipContent, Track};
    // alignment: transport at 96 000, 512 frames output latency, 240 input, +10 ms offset → 94 768
    assert_eq!(super::recording::aligned_start_frame(96_000, 512, 240, 10.0, 48_000), 96_000 - 512 - 240 - 480);
    assert_eq!(super::recording::aligned_start_frame(100, 512, 0, 0.0, 48_000), 0, "never negative");
    let root = std::env::temp_dir().join(format!("rawdawg-ui-take-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("T.rawdawg");
    let mut h = Harness::new(None);
    rawdawg_project::save_project_dir(&dir, &h.app.project).unwrap();
    h.app.project_path = Some(dir.clone());
    let tid = rawdawg_types::TrackId::new();
    h.app.apply(rawdawg_project::Command::AddTrack {
        track: Track { id: tid, name: "Vocal".into(), color: None, mute: false, solo: false, height: None, mixer_id: None },
        index: None,
    });
    // a finished take: 1.5 s of a mock stereo input, started at project frame 96 000 (bar 2)
    let (mut producer, queues) = CaptureProducer::new(2, InputChannels::Stereo(0, 1)).unwrap();
    let writer = CaptureWriter::start(&dir, queues.writer, 48_000, 96_000).unwrap();
    let data: Vec<f32> = (0..72_000)
        .flat_map(|i| {
            let v = ((i as f32) * 0.01).sin() * 0.5;
            [v, -v]
        })
        .collect();
    producer.push_interleaved(&data);
    producer.flush_partial();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let (wav, journal) = (writer.wav_path.clone(), writer.journal_path.clone());
    let (j, _queue) = writer.stop().unwrap();
    assert_eq!(j.frames_written, 72_000);
    let clips = h.app.project.clips.len();
    h.app.place_take(&wav, &journal, tid, j.start_project_frame, j.frames_written, j.lost_frames, 48_000);
    assert_eq!(h.app.project.clips.len(), clips + 1);
    let clip = h.app.project.clips.last().unwrap().clone();
    assert_eq!(clip.track_id, tid);
    assert_eq!(clip.start_tick, Tick(3840), "96 000 frames at 120 BPM = bar 2");
    assert_eq!(clip.length_ticks, Tick(2880), "1.5 s = three beats");
    let ClipContent::Audio { source_length_frames, asset_id, .. } = &clip.content else { panic!("audio clip") };
    assert_eq!(*source_length_frames, 72_000);
    assert!(h.app.project.assets.iter().any(|a| &a.id == asset_id), "take imported as a project asset");
    assert!(!wav.exists() && !journal.exists(), "imported take files are removed from recovery");
    assert!(h.app.status_line.starts_with("Recorded 1.50 s"), "{}", h.app.status_line);
    // one undo removes clip and asset together
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.app.project.clips.len(), clips);
    // a crashed take: journal unfinished, header never finalized → recovered on open
    let (mut producer, queues) = CaptureProducer::new(1, InputChannels::Mono(0)).unwrap();
    let writer = CaptureWriter::start(&dir, queues.writer, 48_000, 48_000).unwrap();
    producer.push_interleaved(&vec![0.3f32; 24_000]);
    producer.flush_partial();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::mem::forget(writer);
    rawdawg_project::save_project_dir(&dir, &h.app.project).unwrap();
    // opened while another rawDAWg holds the project (it may be recording into it): read-only,
    // and its takes are left alone
    // (this window's own autosave of the session it leaves goes, as on every project switch)
    let files_in = |d: &std::path::Path| -> Vec<PathBuf> {
        let mut v = walk(&d.join("recovery/takes"));
        v.sort();
        v
    };
    let takes = files_in(&dir);
    assert_eq!(takes.len(), 2, "the crashed take's journal and audio: {takes:?}");
    foreign_lock(&dir);
    assert!(h.app.open_project_checked(dir.clone()));
    assert!(h.app.files.read_only.is_some());
    assert!(!h.app.status_line.starts_with("Recovered"), "{}", h.app.status_line);
    assert_eq!(files_in(&dir), takes, "another rawDAWg's takes are not touched");
    std::fs::remove_file(lock_file(&dir)).unwrap();
    assert!(h.app.open_project_checked(dir.clone()));
    assert!(h.app.status_line.starts_with("Recovered 1 unfinished"), "{}", h.app.status_line);
    let rec = h.app.project.tracks.iter().find(|t| t.name == "Recovered").expect("recovered track");
    let c = h.app.project.clips.iter().find(|c| c.track_id == rec.id).expect("recovered clip");
    assert_eq!(c.start_tick, Tick(1920), "48 000 frames = beat 3 of bar 1");
    let ClipContent::Audio { source_length_frames, .. } = &c.content else { panic!("audio clip") };
    assert!(*source_length_frames >= 768 && *source_length_frames <= 24_000, "{source_length_frames}");
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn browser_search_filters_and_favorites_sort_first_and_effects_add_to_the_selected_channel() {
    assert!(super::browser_matches("", &["anything"]));
    assert!(super::browser_matches("rev", &["Reverb", "Reverb family"]));
    assert!(!super::browser_matches("delay", &["Reverb"]));
    let mut h = Harness::sampler_demo();
    let asset = h.app.project.assets.iter().find(|a| a.kind == rawdawg_project::AssetKind::Audio).map(|a| a.id.to_string()).unwrap();
    h.app.toggle_favorite(&asset);
    assert!(h.app.prefs.favorites.contains(&asset));
    h.app.toggle_favorite(&asset);
    assert!(!h.app.prefs.favorites.contains(&asset));
    // the browser draws with a search term without panicking and the effect list adds inserts
    h.app.browser_search = "verb".into();
    h.frame(vec![]);
    let master = h.app.project.mixer.master_id;
    let before = h.app.project.mixer_channel(master).unwrap().inserts.len();
    let mut inst = rawdawg_project::Instance::native(rawdawg_effects::reverb::TYPE_ID, serde_json::Value::Null);
    inst.display_name = "Reverb".into();
    h.app.apply(rawdawg_project::Command::AddInsert { mixer_id: master, instance: inst, index: None });
    assert_eq!(h.app.project.mixer_channel(master).unwrap().inserts.len(), before + 1);
    // preview without audio: a clear status, nothing held
    let id = h.app.project.assets.iter().find(|a| a.kind == rawdawg_project::AssetKind::Audio).map(|a| a.id.clone()).unwrap();
    h.app.preview_asset(&id);
    assert!(h.app.plan_error.is_none());
}

#[test]
fn projects_save_as_autosave_recover_lock_and_relink() {
    use rawdawg_project::{Command, Note};
    use rawdawg_types::NoteId;
    let root = std::env::temp_dir().join(format!("rawdawg-ui-files-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // new project → Save As creates the folder, locks it and clears the dirty flag
    let mut h = Harness::new(None);
    h.app.new_project();
    assert!(h.app.project_path.is_none());
    let dir = root.join("Song.rawdawg");
    h.app.save_project_as(dir.clone());
    assert_eq!(h.app.project_path.as_deref(), Some(dir.as_path()));
    assert!(dir.join("project.json").is_file() && dir.join("recovery/lock.json").is_file());
    assert!(!h.app.history.is_dirty());
    assert!(h.app.files.error.is_none(), "{:?}", h.app.files.error);
    // an edit makes it dirty; an autosave records it without touching project.json
    let pid = h.app.project.patterns[0].id;
    let cid = h.app.project.channels[0].id;
    h.app.apply(Command::AddNotes {
        pattern_id: pid,
        channel_id: cid,
        notes: vec![Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: NoteId::new(),
            tick: Tick(0),
            duration_ticks: Tick(480),
            pitch: 64,
            velocity: 0.7,
            channel: 0,
        }],
    });
    assert!(h.app.history.is_dirty());
    h.app.autosave_now(&dir);
    assert!(h.app.files.last_autosave_note.as_ref().is_some_and(|n| n.is_ok()), "{:?}", h.app.files.last_autosave_note);
    assert_eq!(rawdawg_project::load_project_dir(&dir).unwrap().patterns[0].lanes[0].notes.len(), 0, "saved manifest unchanged by the autosave");
    // "crash": a second app opens the folder → the lock from the first instance is ours (same pid → not live), recovery offered
    drop(h);
    let mut h2 = Harness::new(None);
    h2.app.open_project_checked(dir.clone());
    assert!(h2.app.files.read_only.is_none(), "{:?}", h2.app.files.read_only);
    assert_eq!(h2.app.files.recovery.len(), 1, "one newer autosave");
    let cand = h2.app.files.recovery[0].clone();
    h2.app.recover_from(&cand);
    assert_eq!(h2.app.project.patterns[0].lanes[0].notes.len(), 1, "recovered the unsaved note");
    assert!(h2.app.history.is_dirty(), "recovered state must be saved explicitly");
    h2.app.save_project_checked();
    assert!(!h2.app.history.is_dirty());
    assert!(rawdawg_project::recovery_candidates(&dir).is_empty(), "autosaves cleared after a save");
    assert_eq!(rawdawg_project::load_project_dir(&dir).unwrap().revision, h2.app.history.revision());
    // a foreign live lock makes the project read-only; taking over enables saving
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let foreign = rawdawg_project::lock::LockInfo { pid: 1, host: "elsewhere".into(), acquired_unix_ms: now };
    drop(h2);
    std::fs::write(dir.join("recovery/lock.json"), serde_json::to_vec(&foreign).unwrap()).unwrap();
    let mut h3 = Harness::new(None);
    h3.app.open_project_checked(dir.clone());
    assert!(h3.app.files.read_only.is_some());
    h3.app.apply(Command::RenameProject { name: "renamed".into() });
    h3.app.save_project_checked();
    assert!(h3.app.status_line.starts_with("Read-only"), "{}", h3.app.status_line);
    assert_eq!(rawdawg_project::load_project_dir(&dir).unwrap().name, "Song", "not written while read-only (named after its folder at Save As)");
    h3.app.take_over_lock();
    assert!(h3.app.files.read_only.is_none());
    h3.app.save_project_checked();
    assert_eq!(rawdawg_project::load_project_dir(&dir).unwrap().name, "renamed");
    // relink: import a sample, delete its file → missing; relinking the same file restores it
    let wav = root.join("tone.wav");
    let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(&wav, spec).unwrap();
    for i in 0..4800 {
        w.write_sample(((i % 100) as i16) * 100).unwrap();
    }
    w.finalize().unwrap();
    let id = h3.app.import_asset_only(&wav).unwrap();
    let asset = h3.app.project.assets.iter().find(|a| a.id.to_string() == id).cloned().unwrap();
    assert!(!h3.app.asset_is_missing(&asset));
    std::fs::remove_file(dir.join(&asset.path)).unwrap();
    assert!(h3.app.asset_is_missing(&asset));
    h3.app.relink_asset(&asset.id, &wav);
    assert!(!h3.app.asset_is_missing(&asset), "same content restored the file");
    assert!(h3.app.status_line.contains("same content"), "{}", h3.app.status_line);
    // relinking with different content replaces the asset (undoable)
    let other = root.join("other.wav");
    let mut w = hound::WavWriter::create(&other, spec).unwrap();
    for i in 0..4800 {
        w.write_sample(((i % 50) as i16) * 100).unwrap();
    }
    w.finalize().unwrap();
    h3.app.relink_asset(&asset.id, &other);
    assert!(h3.app.project.assets.iter().all(|a| a.id != asset.id), "old id replaced");
    assert!(h3.app.status_line.contains("Replaced"), "{}", h3.app.status_line);
    h3.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert!(h3.app.project.assets.iter().any(|a| a.id == asset.id), "undo restores the original asset entry");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn missing_plugins_are_reported_without_blocking_and_the_help_window_draws() {
    use rawdawg_project::{Command, Instance, PluginFormat};
    let mut h = Harness::new(None);
    let mut ext = Instance::native("com.example.fx", serde_json::json!({ "opaque": true }));
    ext.format = PluginFormat::Clap;
    ext.display_name = "Example FX".into();
    let master = h.app.project.mixer.master_id;
    h.app.apply(Command::AddInsert { mixer_id: master, instance: ext, index: None });
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
    assert!(h.app.status_line.contains("not available") && h.app.status_line.contains("Example FX"), "{}", h.app.status_line);
    h.app.editor_view = EditorView::Mixer;
    h.app.mixer.selected = Some(master);
    h.frame(vec![]);
    h.app.show_help = true;
    h.frame(vec![]);
    h.frame(vec![]);
    assert!(h.app.show_help);
    // undo removes the stand-in insert again
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert!(h.app.project.mixer_channel(master).unwrap().inserts.is_empty());
}

/// Build (cached) and describe rawDAWg's own CLAP module so tests have a real catalog entry.
fn hosted_catalog() -> rawdawg_plugin_host::ScannedLibrary {
    let status = std::process::Command::new(env!("CARGO")).args(["build", "-q", "-p", "rawdawg-plugin-clap"]).status().expect("cargo build");
    assert!(status.success());
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    let name = if cfg!(target_os = "windows") { "rawdawg_clap.dll" } else { "librawdawg_clap.so" };
    // SAFETY: our own freshly built module.
    unsafe { rawdawg_plugin_host::describe::describe_clap_library(&dir.join(name)) }.expect("describe")
}

#[test]
fn hosted_plugins_are_added_from_the_catalog_edited_through_mirrors_and_shown_in_settings() {
    use rawdawg_plugin_host::catalog::{Fingerprint, QuarantineReason, QuarantineRecord, now_unix};
    let mut h = Harness::new(None);
    assert!(h.app.plugin_host.catalog_path.is_none(), "headless tests never touch the user's catalog");
    let lib = hosted_catalog();
    let module_path = lib.path.clone();
    h.app.plugin_host.catalog.insert_library(lib);
    assert_eq!(h.app.plugin_host.catalog.plugins().count(), 17);

    // browser lists catalog plugins and the search filters them
    h.app.browser_search = "rawdawg.fx.rev".into();
    h.frame(vec![]);
    // an effect from the catalog becomes an external insert on the master
    let master = h.app.project.mixer.master_id;
    let (reverb, _) = h.app.plugin_host.catalog.find(rawdawg_plugin_host::Format::Clap, "rawdawg.fx.reverb", None).map(|(l, p)| (p.clone(), l.path.clone())).unwrap();
    h.app.add_catalog_plugin(&reverb, &module_path, master);
    let inserts = h.app.project.mixer_channel(master).unwrap().inserts.clone();
    assert_eq!(inserts.len(), 1);
    let ext = &inserts[0];
    assert_eq!(ext.format, rawdawg_project::PluginFormat::Clap);
    assert_eq!(ext.type_id.as_str(), "rawdawg.fx.reverb");
    assert_eq!(ext.display_name, "rawDAWg Reverb");
    assert_eq!(ext.path_hint.as_deref(), Some(module_path.display().to_string().as_str()));
    assert!(!h.app.status_line.contains("not available"), "{}", h.app.status_line);
    assert_eq!(h.app.editor_view, EditorView::Effect);
    assert_eq!(h.app.effect_editor, Some(ext.id));
    // the effect panel creates the live main-thread instance as the mirror and draws its parameters
    h.frame(vec![]);
    let mirror = h.app.other_mirrors.get_mut(&ext.id).expect("hosted mirror");
    assert_eq!(rawdawg_dsp::processor::Processor::type_id(mirror.as_ref()), "clap:rawdawg.fx.reverb");
    let descs = mirror.descriptors();
    assert!(descs.len() > 5, "{}", descs.len());
    let bypass = descs.iter().find(|d| d.flags.is_bypass).expect("wrapper bypass exposed");
    let first = descs.iter().find(|d| !d.flags.is_bypass && !d.flags.stepped).expect("a continuous parameter");
    // committing a state from the mirror stores the base64 envelope in the project
    assert!(mirror.set_param(first.id, 0.33));
    let state: serde_json::Value = serde_json::from_slice(&mirror.save_state()).unwrap();
    assert_eq!(state["format"], "clap");
    assert!(state[rawdawg_plugin_host::clap::STATE_KEY].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(mirror.param(bypass.id), Some(0.0));
    h.app.apply(rawdawg_project::Command::SetInstanceState { instance_id: ext.id, state_version: 1, state: state.clone() });
    assert_eq!(h.app.project.instance(ext.id).unwrap().state, state);
    // the mirror survives model edits (it is the live plugin instance)
    h.app.rebuild_mirrors();
    assert!(h.app.other_mirrors.contains_key(&ext.id));

    // an instrument from the catalog replaces the selected channel's instrument, with undo
    let channel = h.app.project.channels[0].id;
    let old_instrument = h.app.project.channels[0].instrument.clone();
    h.app.selected_channel = Some(channel);
    let synth = h.app.plugin_host.catalog.find(rawdawg_plugin_host::Format::Clap, "rawdawg.synth", None).map(|(_, p)| p.clone()).unwrap();
    h.app.add_catalog_plugin(&synth, &module_path, master);
    let now = h.app.project.channels[0].instrument.clone();
    assert_eq!(now.format, rawdawg_project::PluginFormat::Clap);
    assert_eq!(now.type_id.as_str(), "rawdawg.synth");
    h.frame(vec![]); // instrument panel draws the hosted instrument
    assert!(h.app.other_mirrors.get(&now.id).is_some_and(|m| rawdawg_dsp::processor::Processor::type_id(m.as_ref()) == "clap:rawdawg.synth"));
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.app.project.channels[0].instrument, old_instrument, "undo restores the native instrument");

    // settings: quarantine entries are listed and retry clears the record; the window draws
    h.app.plugin_host.catalog.insert_quarantine(QuarantineRecord {
        path: PathBuf::from("/tmp/broken.clap"),
        fingerprint: Some(Fingerprint { size: 1, mtime_unix: 1 }),
        reason: QuarantineReason::Timeout { secs: 15 },
        at_unix: now_unix(),
    });
    h.app.show_settings = true;
    h.frame(vec![]);
    h.frame(vec![]);
    assert!(h.app.plugin_host.catalog.clear_quarantine(std::path::Path::new("/tmp/broken.clap")));
    assert!(h.app.plugin_host.catalog.quarantine.is_empty());

    // a catalog plugin that is not hostable (unknown id) stays a stand-in with a reason
    let mut unknown = rawdawg_project::Instance::external(rawdawg_project::PluginFormat::Clap, "com.example.missing", "Missing FX", "Nobody", "1.0", None);
    unknown.state = serde_json::json!({ "format": "clap", "plugin_id": "com.example.missing", "clap_state_b64": "AAAA" });
    let saved_state = unknown.state.clone();
    let uid = unknown.id;
    h.app.apply(rawdawg_project::Command::AddInsert { mixer_id: master, instance: unknown, index: None });
    assert!(h.app.status_line.contains("not available") && h.app.status_line.contains("catalog"), "{}", h.app.status_line);
    assert_eq!(h.app.project.instance(uid).unwrap().state, saved_state, "opaque state untouched");
    h.app.effect_editor = Some(uid);
    h.frame(vec![]);
    assert!(!h.app.other_mirrors.contains_key(&uid), "no mirror for an unavailable plugin");

    // the same flow for a VST3 bundle: described, listed, inserted and mirrored through the VST3 bridge
    let bundle = {
        let exe = std::env::current_exe().unwrap();
        let target = exe.parent().unwrap().parent().unwrap();
        let status = std::process::Command::new(env!("CARGO")).args(["build", "-q", "-p", "rawdawg-plugin-vst3"]).status().expect("cargo build");
        assert!(status.success());
        let base = std::env::temp_dir().join(format!("rawdawg-ui-vst3-{}", std::process::id()));
        let arch = if cfg!(target_os = "windows") { "x86_64-win" } else { "x86_64-linux" };
        let inner = base.join("rawDAWg.vst3").join("Contents").join(arch);
        std::fs::create_dir_all(&inner).unwrap();
        let name = if cfg!(target_os = "windows") { "rawdawg_vst3.dll" } else { "librawdawg_vst3.so" };
        std::fs::copy(target.join(name), inner.join(if cfg!(target_os = "windows") { "rawDAWg.vst3" } else { "rawDAWg.so" })).unwrap();
        base.join("rawDAWg.vst3")
    };
    // SAFETY: our own freshly built module.
    let vst3_lib = unsafe { rawdawg_plugin_host::vst3::describe_vst3_module(&bundle) }.expect("describe vst3");
    h.app.plugin_host.catalog.insert_library(vst3_lib);
    assert_eq!(h.app.plugin_host.catalog.plugins().count(), 34);
    let (vreverb, vpath) = h
        .app
        .plugin_host
        .catalog
        .plugins()
        .find(|(_, p)| p.format == rawdawg_plugin_host::Format::Vst3 && p.name == "rawDAWg Reverb")
        .map(|(l, p)| (p.clone(), l.path.clone()))
        .unwrap();
    h.app.add_catalog_plugin(&vreverb, &vpath, master);
    let vinst = h.app.project.mixer_channel(master).unwrap().inserts.iter().find(|i| i.format == rawdawg_project::PluginFormat::Vst3).cloned().expect("VST3 insert");
    assert_eq!(vinst.type_id.as_str(), vreverb.plugin_id);
    h.frame(vec![]);
    let vm = h.app.other_mirrors.get_mut(&vinst.id).expect("hosted VST3 mirror");
    assert!(rawdawg_dsp::processor::Processor::type_id(vm.as_ref()).starts_with("vst3:"));
    assert!(vm.descriptors().iter().any(|d| d.flags.is_bypass));
    let vstate: serde_json::Value = serde_json::from_slice(&vm.save_state()).unwrap();
    assert_eq!(vstate["format"], "vst3");
    let _ = std::fs::remove_dir_all(bundle.parent().unwrap());

    // safe mode: catalog plugins are never loaded
    h.app.plugin_host.safe_mode = true;
    h.app.other_mirrors.clear();
    h.app.effect_editor = Some(ext.id);
    h.frame(vec![]);
    assert!(!h.app.other_mirrors.contains_key(&ext.id));
    assert!(h.app.plugin_host.unavailable_reason(h.app.project.instance(ext.id).unwrap()).is_some_and(|r| r.contains("safe mode")));
}

#[test]
fn open_accepts_preset_files_and_the_project_marker() {
    let dir = std::env::temp_dir().join(format!("rawdawg-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // synth preset: loads onto the synth channel of a fresh project
    let mut patch = rawdawg_synthesizer::presets::factory_presets()[3].patch.clone();
    patch.name = "Opened Sound".into();
    let synth_file = dir.join("Opened Sound.rawdawgpreset");
    rawdawg_project::preset::write_preset(&synth_file, &rawdawg_project::preset::PresetManifest::new_synth(&patch.name, &patch, &[]), &[]).unwrap();
    let h = Harness::new(Some(synth_file.to_str().unwrap()));
    assert!(h.app.status_line.contains("Opened Sound"), "{}", h.app.status_line);
    assert!(h.app.project_path.is_none(), "a preset opens into a new, unsaved project");
    assert_eq!(h.app.project.channels[0].instrument.state["name"], "Opened Sound");
    // effect preset: becomes an insert on the master, undoable
    let reverb_state = rawdawg_effects::preset_state(rawdawg_effects::reverb::TYPE_ID, &rawdawg_effects::presets(rawdawg_effects::reverb::TYPE_ID)[0]).unwrap();
    let state: serde_json::Value = serde_json::from_slice(&reverb_state).unwrap();
    let fx_file = dir.join("Hall.rawdawgpreset");
    rawdawg_project::preset::write_preset(&fx_file, &rawdawg_project::preset::PresetManifest::new_effect("Hall", rawdawg_effects::reverb::TYPE_ID, state.clone()), &[]).unwrap();
    let mut h = Harness::new(Some(fx_file.to_str().unwrap()));
    let master = h.app.project.mixer.master_id;
    let inserts = h.app.project.mixer_channel(master).unwrap().inserts.clone();
    assert_eq!(inserts.len(), 1, "{}", h.app.status_line);
    assert_eq!(inserts[0].type_id.as_str(), rawdawg_effects::reverb::TYPE_ID);
    assert_eq!(inserts[0].state, state);
    assert_eq!(h.app.editor_view, EditorView::Effect);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert!(h.app.project.mixer_channel(master).unwrap().inserts.is_empty());
    // a broken preset reports and leaves the default project untouched
    let bad = dir.join("Broken.rawdawgpreset");
    std::fs::write(&bad, b"not a zip").unwrap();
    let h = Harness::new(Some(bad.to_str().unwrap()));
    assert!(h.app.status_line.contains("Could not open preset"), "{}", h.app.status_line);
    // the project marker opens the folder it sits in
    let proj = dir.join("Song.rawdawg");
    let p = rawdawg_project::Project::new_default("Marker Song", serde_json::json!({}));
    rawdawg_project::persist::save_project_dir(&proj, &p).unwrap();
    let marker = proj.join(rawdawg_project::persist::PROJECT_MARKER);
    let h = Harness::new(Some(marker.to_str().unwrap()));
    assert_eq!(h.app.project.project_id, p.project_id, "{}", h.app.status_line);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The test app's user preset folder.
fn user_preset_dir(h: &Harness) -> PathBuf {
    h.app.synth_panel.presets.dir.clone().expect("test apps have a preset folder")
}

/// Every preset file in the user preset folder, sorted (not the folder's lock file).
fn user_preset_files(h: &Harness) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(user_preset_dir(h))
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "rawdawgpreset")).collect())
        .unwrap_or_default();
    files.sort();
    files
}

/// Put a synth preset named `name` into the user preset folder as `file`, the way a copied-in
/// file (or one saved before names had to be unique) arrives.
fn put_user_preset(h: &Harness, file: &str, name: &str) -> PathBuf {
    let dir = user_preset_dir(h);
    std::fs::create_dir_all(&dir).unwrap();
    let patch = rawdawg_synthesizer::presets::factory_presets()[3].patch.clone();
    let path = dir.join(file);
    rawdawg_project::preset::write_preset(&path, &rawdawg_project::preset::PresetManifest::new_synth(name, &patch, &["bass".to_owned()]), &[]).unwrap();
    path
}

/// In the synth panel: open the save row (unless open), type `name` over the field's text,
/// press the row's Save button and wait for the answer.
fn save_preset_as(h: &mut Harness, name: &str) {
    press_preset_save(h, name);
    settle_presets(h);
}

/// `save_preset_as` without waiting for the answer.
fn press_preset_save(h: &mut Harness, name: &str) {
    if !h.app.synth_panel.presets.show_save {
        let open = h.scroll_into_view("Save as preset…", |h| h.node("Save as preset…"));
        h.click_at(open.center(), egui::PointerButton::Primary);
    }
    let field = h.scroll_into_view("the preset name field", |h| {
        h.frame(vec![]);
        h.ctx.read_response(super::presets::save_name_id()).map(|r| r.rect)
    });
    h.click_at(field.center(), egui::PointerButton::Primary);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text(name.into())]);
    let save = preset_save_button(h);
    h.click_at(save.center(), egui::PointerButton::Primary);
}

/// Where a save wrote, or what it answered instead.
fn saved_path(outcome: super::presets::SaveOutcome) -> Result<PathBuf, Box<super::presets::SaveOutcome>> {
    match outcome {
        super::presets::SaveOutcome::Saved(saved) => Ok(saved.path),
        other => Err(Box::new(other)),
    }
}

/// Run frames until the preset library thread has answered (a library read or a save).
fn settle_presets(h: &mut Harness) {
    for _ in 0..2000 {
        h.frame(vec![]);
        let st = &h.app.synth_panel.presets;
        if st.scan_rx.is_none() && st.save.is_none() {
            h.frame(vec![]);
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the preset library thread never answered");
}

/// Every user preset button in the browser, with the file badge drawn right after it (if any).
fn user_preset_entries(h: &mut Harness) -> Vec<(String, Option<String>)> {
    let nodes = h.drawn_nodes();
    let mut entries: Vec<(String, Option<String>)> = nodes
        .iter()
        .filter(|(t, _)| t.starts_with("👤 "))
        .map(|(t, r)| {
            let badge = nodes
                .iter()
                .find(|(b, br)| b.ends_with(".rawdawgpreset") && (br.center().y - r.center().y).abs() < 4.0 && br.left() >= r.right() - 1.0 && br.left() < r.right() + 16.0);
            (t.clone(), badge.map(|(b, _)| b.clone()))
        })
        .collect();
    entries.sort();
    entries
}

/// Whether the refusal is shown right under the preset name field (the status bar repeats it).
fn save_row_says_taken(h: &mut Harness) -> bool {
    let field = h.rect(super::presets::save_name_id());
    h.drawn_nodes().into_iter().any(|(t, r)| t == super::presets::DUPLICATE_NAME && r.top() >= field.bottom() - 1.0 && r.top() < field.bottom() + 40.0)
}

/// The save row's Save button (not the project's Save).
fn preset_save_button(h: &mut Harness) -> egui::Rect {
    let field = h.rect(super::presets::save_name_id());
    h.drawn_nodes().into_iter().find(|(t, r)| t == "Save" && r.center().y > field.top() && r.center().y < field.bottom()).map(|(_, r)| r).expect("the save row has a Save button")
}

#[test]
fn saving_a_preset_under_a_taken_name_is_refused_with_the_row_left_open() {
    use super::presets::DUPLICATE_NAME;
    let mut h = Harness::new(None);
    h.app.typing_enabled = true;
    let instance = h.app.project.channels[0].instrument.id;
    save_preset_as(&mut h, "My Bass");
    assert!(h.app.status_line.starts_with("Saved preset"), "{}", h.app.status_line);
    assert!(!h.app.synth_panel.presets.show_save, "a successful save closes the row");
    let files = user_preset_files(&h);
    assert_eq!(files.len(), 1, "{files:?}");
    let saved = std::fs::read(&files[0]).unwrap();
    assert!(h.drawn_texts().iter().any(|t| t == "👤 My Bass"), "the new preset is listed");

    // a different sound under the same name: nothing is written, the row stays open with the reason
    let mut louder = h.app.synth_mirrors[&instance].patch().clone();
    louder.master_db -= 3.0;
    super::synth_panel::commit_patch(&mut h.app, instance, louder);
    save_preset_as(&mut h, "My Bass");
    assert!(save_row_says_taken(&mut h), "the reason is shown in the save row");
    assert_eq!(h.app.status_line, DUPLICATE_NAME);
    assert!(h.app.synth_panel.presets.show_save, "the row stays open for another name");
    assert_eq!(user_preset_files(&h), files, "no second file");
    assert_eq!(std::fs::read(&files[0]).unwrap(), saved, "the existing preset is unchanged");
    let texts = h.drawn_texts();
    assert_eq!(texts.iter().filter(|t| t.starts_with("👤 My Bass")).count(), 1, "one preset of that name in the browser: {texts:?}");

    // letter case and extra spaces do not make it another name, and factory names are taken too
    let factory = rawdawg_synthesizer::presets::factory_presets()[0].name;
    for taken in [" my  BASS ", factory] {
        // typing the name clears the earlier reason in the row; clear the status bar's copy too
        h.app.status_line.clear();
        save_preset_as(&mut h, taken);
        assert!(save_row_says_taken(&mut h) && h.app.status_line == DUPLICATE_NAME, "{taken:?} is refused");
        assert_eq!(user_preset_files(&h), files, "{taken:?} wrote no file");
    }

    // the keyboard is back in the name: typing replaces it (and plays no notes), the reason goes
    assert!(h.ctx.memory(|m| m.has_focus(super::presets::save_name_id())), "the name field has the keyboard after a refusal");
    h.app.live_log.clear();
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![
        egui::Event::Key { key: egui::Key::B, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE },
        egui::Event::Text("Deep Bass".into()),
    ]);
    h.frame(vec![egui::Event::Key { key: egui::Key::B, physical_key: None, pressed: false, repeat: false, modifiers: egui::Modifiers::NONE }]);
    assert!(h.app.live_log.is_empty(), "keys typed into the name do not play notes");
    assert!(!save_row_says_taken(&mut h), "editing the name clears the reason");
    let save = preset_save_button(&mut h);
    h.click_at(save.center(), egui::PointerButton::Primary);
    settle_presets(&mut h);
    assert!(h.app.status_line.starts_with("Saved preset"), "{}", h.app.status_line);
    assert!(!h.app.synth_panel.presets.show_save);
    assert_eq!(user_preset_files(&h).len(), 2);
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "👤 My Bass") && texts.iter().any(|t| t == "👤 Deep Bass"), "{texts:?}");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn names_that_differ_only_in_case_outside_ascii_are_the_same_preset_name() {
    use super::presets::DUPLICATE_NAME;
    let mut h = Harness::new(None);
    // Greek capital sigma and final sigma, and German sharp s and its capitals, differ only in
    // case (Unicode case folding), though lowercasing keeps each pair apart
    for (first, then) in [("Σ", "ς"), ("Maße", "MASSE")] {
        let before = user_preset_files(&h).len();
        h.app.status_line.clear();
        save_preset_as(&mut h, first);
        assert!(h.app.status_line.starts_with("Saved preset"), "{first:?}: {}", h.app.status_line);
        assert_eq!(user_preset_files(&h).len(), before + 1);
        h.app.status_line.clear();
        save_preset_as(&mut h, then);
        assert!(save_row_says_taken(&mut h) && h.app.status_line == DUPLICATE_NAME, "{then:?} after {first:?} is refused: {}", h.app.status_line);
        assert_eq!(user_preset_files(&h).len(), before + 1, "{then:?} wrote no file");
    }
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// Click `menu`, then the menu's `item` (the popup is drawn last, so its button is the last of
/// that label).
fn click_menu_item(h: &mut Harness, menu: &str, item: &str) {
    let open = h.scroll_into_view(menu, |h| h.node(menu));
    h.click_at(open.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    let at = h.drawn_nodes().into_iter().filter(|(t, _)| t == item).map(|(_, r)| r).next_back().unwrap_or_else(|| panic!("{item:?} not in {menu:?}"));
    h.click_at(at.center(), egui::PointerButton::Primary);
}

#[test]
fn preset_files_saved_elsewhere_never_write_into_the_preset_library() {
    // only Save as preset writes into the library (under its lock, never over a file): Export,
    // rack presets and effect presets refuse it, by any spelling of the folder, also where the
    // folder or a folder on the way is still to be created
    let mut h = Harness::new(None);
    let library = user_preset_dir(&h);
    let open = h.scroll_into_view("Save as preset…", |h| h.node("Save as preset…"));
    h.click_at(open.center(), egui::PointerButton::Primary);
    // a fresh profile: the library does not exist yet, and Export would create it
    assert!(!library.exists());
    h.app.synth_panel.presets.export_path = library.join("Copy.rawdawgpreset").display().to_string();
    click(&mut h, "Export");
    assert!(h.app.status_line.starts_with("Not exported"), "{}", h.app.status_line);
    assert!(!library.exists(), "the library was not created by Export");
    let existing = put_user_preset(&h, "Shared Pad.rawdawgpreset", "Shared Pad");
    let bytes = std::fs::read(&existing).unwrap();
    // (`sub/..` is the library itself, though not the same path as written; `new/..` would be
    // too, once Export had created `new`)
    std::fs::create_dir_all(library.join("sub")).unwrap();
    let targets = [
        library.join("Copy.rawdawgpreset"),
        existing.clone(),
        library.join("sub").join("..").join("Copy.rawdawgpreset"),
        library.join("new").join("..").join("Shared Pad.rawdawgpreset"),
    ];
    for target in &targets {
        h.app.synth_panel.presets.export_path = target.display().to_string();
        click(&mut h, "Export");
        assert!(h.app.status_line.starts_with("Not exported"), "{}: {}", target.display(), h.app.status_line);
        assert_eq!(user_preset_files(&h), vec![existing.clone()], "nothing added");
        assert_eq!(std::fs::read(&existing).unwrap(), bytes, "nothing replaced");
        assert!(!library.join("new").exists(), "no folder created on the way");
    }
    // anywhere else, Export writes as before
    let elsewhere = std::env::temp_dir().join(format!("rawdawg-test-export-{}", std::process::id()));
    std::fs::create_dir_all(&elsewhere).unwrap();
    h.app.synth_panel.presets.export_path = elsewhere.join("Copy.rawdawgpreset").display().to_string();
    click(&mut h, "Export");
    assert!(h.app.status_line.starts_with("Exported"), "{}", h.app.status_line);
    assert!(elsewhere.join("Copy.rawdawgpreset").exists());
    let _ = std::fs::remove_dir_all(&elsewhere);
    let _ = std::fs::remove_dir_all(&library);

    // a channel's rack preset
    let mut h = Harness::with_preset(Some("../../fixtures/demo-song.rawdawg"), Some("mixer"));
    let existing = put_user_preset(&h, "Shared Pad.rawdawgpreset", "Shared Pad");
    let bytes = std::fs::read(&existing).unwrap();
    let library = user_preset_dir(&h);
    for target in [library.join("Rack.rawdawgpreset"), existing.clone()] {
        h.app.mixer.rack_preset_path = target.display().to_string();
        click_menu_item(&mut h, "Rack preset…", "Save");
        assert!(h.app.status_line.starts_with("Not saved"), "{}: {}", target.display(), h.app.status_line);
        assert_eq!(user_preset_files(&h), vec![existing.clone()], "nothing added");
        assert_eq!(std::fs::read(&existing).unwrap(), bytes, "nothing replaced");
    }
    let _ = std::fs::remove_dir_all(&library);

    // an effect's preset file
    let mut h = Harness::with_preset(Some("../../fixtures/demo-song.rawdawg"), Some(&format!("effect:{}", rawdawg_effects::reverb::TYPE_ID)));
    let existing = put_user_preset(&h, "Shared Pad.rawdawgpreset", "Shared Pad");
    let bytes = std::fs::read(&existing).unwrap();
    let library = user_preset_dir(&h);
    for target in [library.join("Verb"), library.join("Shared Pad")] {
        h.app.effect_panel.preset_path = target.display().to_string();
        click_menu_item(&mut h, "Preset file…", "Save");
        assert!(h.app.status_line.starts_with("Not saved"), "{}: {}", target.display(), h.app.status_line);
        assert_eq!(user_preset_files(&h), vec![existing.clone()], "nothing added");
        assert_eq!(std::fs::read(&existing).unwrap(), bytes, "nothing replaced");
    }
    let _ = std::fs::remove_dir_all(&library);
}

#[test]
fn a_preset_whose_sound_cannot_be_read_is_reported_and_keeps_its_name() {
    use super::presets::DUPLICATE_NAME;
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    // a sound archive that is whole (Import's archive checks pass) but whose synth state does
    // not decode: Import refuses it, so the browser must not offer it either
    let file = put_user_preset(&h, "Empty State.rawdawgpreset", "Empty Pad");
    let mut m = rawdawg_project::preset::read_preset_manifest(&file).unwrap();
    m.state = serde_json::json!({});
    rawdawg_project::preset::write_preset(&file, &m, &[]).unwrap();
    let archive = rawdawg_project::preset::read_preset(&file).expect("the archive itself is valid");
    assert!(rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&archive.manifest.state).unwrap()).is_err(), "its sound is not");
    let rescan = h.scroll_into_view("Rescan", |h| h.node("Rescan"));
    h.click_at(rescan.center(), egui::PointerButton::Primary);
    settle_presets(&mut h);
    assert!(h.app.synth_panel.presets.user.is_empty(), "not offered");
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t.contains("Could not read Empty State.rawdawgpreset")), "named as unreadable: {texts:?}");
    // its name can still be read: that name is taken, any other is free
    h.app.status_line.clear();
    save_preset_as(&mut h, "Empty Pad");
    assert!(save_row_says_taken(&mut h) && h.app.status_line == DUPLICATE_NAME, "{}", h.app.status_line);
    h.app.status_line.clear();
    save_preset_as(&mut h, "Other Pad");
    assert!(h.app.status_line.starts_with("Saved preset"), "{}", h.app.status_line);
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn rescans_while_the_library_is_read_add_one_follow_up_read() {
    use std::sync::atomic::Ordering::SeqCst;
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    // every read is held after reading, until the test lets it answer
    let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Arc::new(std::sync::Mutex::new(gate));
    let (r, g) = (reads.clone(), gate.clone());
    h.app.synth_panel.presets.reader = super::presets::LibraryReader(std::sync::Arc::new(move |dir: &std::path::Path| {
        let found = super::presets::read_library(dir);
        r.fetch_add(1, SeqCst);
        let _ = g.lock().unwrap().recv();
        found
    }));
    let rescan = |h: &mut Harness| {
        let at = h.scroll_into_view("Rescan", |h| h.node("Rescan"));
        h.click_at(at.center(), egui::PointerButton::Primary);
    };
    let wait_for_reads = |h: &mut Harness, n: usize| {
        for _ in 0..2000 {
            if reads.load(SeqCst) >= n {
                return;
            }
            h.frame(vec![]);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("read {n} never ran");
    };
    rescan(&mut h);
    wait_for_reads(&mut h, 1);
    // a preset published while that read runs, and Rescan clicked again and again
    put_user_preset(&h, "Late.rawdawgpreset", "Late Pad");
    for _ in 0..3 {
        rescan(&mut h);
    }
    for _ in 0..10 {
        h.frame(vec![]);
    }
    assert_eq!(reads.load(SeqCst), 1, "no read started beside the running one");
    // the running read answers (without the late preset); one more read follows, and only one
    release.send(()).unwrap();
    wait_for_reads(&mut h, 2);
    for _ in 0..10 {
        h.frame(vec![]);
    }
    assert_eq!(reads.load(SeqCst), 2, "one follow-up read for all the clicks");
    drop(release);
    settle_presets(&mut h);
    assert_eq!(reads.load(SeqCst), 2);
    assert!(h.app.synth_panel.presets.user.iter().any(|p| p.name == "Late Pad"), "the follow-up lists what changed meanwhile");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_preset_added_to_the_folder_after_the_scan_still_takes_its_name() {
    let mut h = Harness::new(None);
    // the browser has scanned the (empty) folder; another window saves "Shared Pad" meanwhile
    settle_presets(&mut h);
    assert!(h.app.synth_panel.presets.scanned && h.app.synth_panel.presets.user.is_empty());
    let other = put_user_preset(&h, "From elsewhere.rawdawgpreset", "Shared Pad");
    // with an embedded asset that does not match its manifest: the name check reads manifests
    // only, so it still sees the name (an import would refuse this file)
    let mut m = rawdawg_project::preset::read_preset_manifest(&other).unwrap();
    m.assets.push(rawdawg_project::preset::PresetAssetRef { name: "a.bin".into(), sha256: "0".repeat(64), bytes: 1 });
    rawdawg_project::preset::write_preset(&other, &m, &[("a.bin".to_owned(), b"not this".to_vec())]).unwrap();
    assert!(rawdawg_project::preset::read_preset(&other).is_err());
    save_preset_as(&mut h, "Shared Pad");
    assert!(save_row_says_taken(&mut h), "refused: {}", h.app.status_line);
    assert_eq!(user_preset_files(&h), vec![other.clone()], "nothing else was written");
    // and the browser accepts only what Import accepts: after a Rescan the file is reported as
    // unreadable, with no button to preview or load it
    let rescan = h.scroll_into_view("Rescan", |h| h.node("Rescan"));
    h.click_at(rescan.center(), egui::PointerButton::Primary);
    settle_presets(&mut h);
    assert!(h.app.synth_panel.presets.user.is_empty(), "not listed: {:?}", h.app.synth_panel.presets.user.iter().map(|p| &p.name).collect::<Vec<_>>());
    let texts = h.drawn_texts();
    assert!(!texts.iter().any(|t| t.starts_with("👤 Shared Pad")), "no button for it: {texts:?}");
    assert!(texts.iter().any(|t| t.contains("Could not read From elsewhere.rawdawgpreset")), "{texts:?}");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn different_names_with_the_same_file_name_both_save() {
    let mut h = Harness::new(None);
    save_preset_as(&mut h, "A/B");
    save_preset_as(&mut h, "A_B");
    let dir = user_preset_dir(&h);
    assert_eq!(user_preset_files(&h), vec![dir.join("A_B 2.rawdawgpreset"), dir.join("A_B.rawdawgpreset")]);
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "👤 A/B") && texts.iter().any(|t| t == "👤 A_B"), "{texts:?}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn same_named_presets_already_in_the_folder_are_told_apart_by_file_name() {
    let mut h = Harness::new(None);
    put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    put_user_preset(&h, "My Bass 2.rawdawgpreset", "My Bass");
    put_user_preset(&h, "other.rawdawgpreset", "my bass");
    put_user_preset(&h, "Lead.rawdawgpreset", "Lead");
    let rescan = h.scroll_into_view("Rescan", |h| h.node("Rescan"));
    h.click_at(rescan.center(), egui::PointerButton::Primary);
    settle_presets(&mut h);
    let badge = |f: &str| Some(f.to_owned());
    assert_eq!(
        user_preset_entries(&mut h),
        vec![
            ("👤 Lead".to_owned(), None),
            ("👤 My Bass".to_owned(), badge("My Bass 2.rawdawgpreset")),
            ("👤 My Bass".to_owned(), badge("My Bass.rawdawgpreset")),
            ("👤 my bass".to_owned(), badge("other.rawdawgpreset")),
        ],
        "each same-named preset carries its file name beside it"
    );
    // the file name is a badge of its own, not part of the name: a preset literally named like
    // a name with its file name in brackets is another name and still looks different
    save_preset_as(&mut h, "My Bass (My Bass 2)");
    assert!(h.app.status_line.starts_with("Saved preset"), "{}", h.app.status_line);
    let entries = user_preset_entries(&mut h);
    assert!(entries.contains(&("👤 My Bass (My Bass 2)".to_owned(), None)), "{entries:?}");
    let distinct: std::collections::HashSet<_> = entries.iter().collect();
    assert_eq!((entries.len(), distinct.len()), (5, 5), "no two entries look alike: {entries:?}");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_preset_save_waits_off_the_ui_thread_with_the_row_held() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    // another window holds the preset folder (it is saving): this save has to wait
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press_preset_save(&mut h, "Held Pad");
    for _ in 0..10 {
        h.frame(vec![]);
    }
    assert!(h.app.synth_panel.presets.save.is_some(), "the UI keeps drawing while the save waits");
    assert!(h.app.status_line.starts_with("Saving preset"), "{}", h.app.status_line);
    // the row is held: the name cannot change under the save
    let field = h.rect(super::presets::save_name_id());
    h.click_at(field.center(), egui::PointerButton::Primary);
    h.frame(vec![egui::Event::Text("x".into())]);
    assert_eq!(h.app.synth_panel.presets.save_name, "Held Pad");
    assert!(user_preset_files(&h).is_empty());
    drop(other_window);
    settle_presets(&mut h);
    assert!(h.app.status_line.starts_with("Saved preset"), "{}", h.app.status_line);
    assert_eq!(user_preset_files(&h), vec![user_preset_dir(&h).join("Held Pad.rawdawgpreset")]);
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_save_refuses_when_the_folder_cannot_show_the_name_is_free() {
    use super::presets::{SaveOutcome, SaveTicket, save_unique};
    let dir = std::env::temp_dir().join(format!("rawdawg-test-preset-unreadable-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let patch = rawdawg_synthesizer::Patch::default();
    let save = |name: &str| save_unique(&dir, &patch, name, "bass", &SaveTicket::default(), || {});
    let presets = || {
        std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".rawdawgpreset"))
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(saved_path(save("Review Bass")), Ok(dir.join("Review Bass.rawdawgpreset")));
    // a preset file that cannot be read could carry the name: refused, naming the file (a
    // readable preset with the name still settles that it is taken)
    std::fs::write(dir.join("Broken.rawdawgpreset"), b"not a zip").unwrap();
    assert_eq!(save("Review Bass"), SaveOutcome::Taken);
    match save("Another Bass") {
        SaveOutcome::Failed(e) => assert!(e.contains("Broken.rawdawgpreset"), "{e}"),
        other => panic!("{other:?}"),
    }
    std::fs::remove_file(dir.join("Broken.rawdawgpreset")).unwrap();
    // a folder that cannot be listed (write and search allowed, read not): refused too
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        let listable = std::fs::read_dir(&dir).is_ok(); // root reads anyway
        let outcome = save("Review Bass");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !listable {
            match outcome {
                SaveOutcome::Failed(e) => assert!(e.contains("cannot list"), "{e}"),
                other => panic!("an unlistable folder must not count as empty: {other:?}"),
            }
        }
    }
    assert_eq!(presets(), ["Review Bass.rawdawgpreset".to_owned()].into(), "only the first save wrote a preset");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unreadable_preset_is_reported_in_the_browser_and_blocks_the_save() {
    let mut h = Harness::new(None);
    put_user_preset(&h, "Good.rawdawgpreset", "Good");
    std::fs::write(user_preset_dir(&h).join("Broken.rawdawgpreset"), b"not a zip").unwrap();
    let rescan = h.scroll_into_view("Rescan", |h| h.node("Rescan"));
    h.click_at(rescan.center(), egui::PointerButton::Primary);
    settle_presets(&mut h);
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "👤 Good"), "what can be read is listed: {texts:?}");
    assert!(texts.iter().any(|t| t == "Could not read Broken.rawdawgpreset (Rescan to try again)"), "{texts:?}");
    save_preset_as(&mut h, "New Sound");
    assert!(h.app.synth_panel.presets.show_save, "the row stays open");
    let field = h.rect(super::presets::save_name_id());
    let reason = h
        .drawn_nodes()
        .into_iter()
        .find(|(t, r)| t.starts_with("Not saved: could not check that the name is free") && r.top() >= field.bottom() - 1.0 && r.top() < field.bottom() + 40.0);
    assert!(reason.is_some_and(|(t, _)| t.contains("Broken.rawdawgpreset")), "the reason under the name names the file");
    assert!(!user_preset_dir(&h).join("New Sound.rawdawgpreset").exists());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// A named pipe in the preset folder, under a preset's name (Linux: opening it for reading
/// would wait for a writer for ever).
#[cfg(target_os = "linux")]
#[test]
fn a_named_pipe_in_the_preset_folder_is_reported_and_holds_neither_the_browser_nor_a_save() {
    let mut h = Harness::new(None);
    put_user_preset(&h, "Good.rawdawgpreset", "Good");
    let dir = user_preset_dir(&h);
    assert!(std::process::Command::new("mkfifo").arg(dir.join("Pipe.rawdawgpreset")).status().unwrap().success());
    // the library read answers (settle_presets gives up after about ten seconds)
    let rescan = h.scroll_into_view("Rescan", |h| h.node("Rescan"));
    h.click_at(rescan.center(), egui::PointerButton::Primary);
    settle_presets(&mut h);
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "👤 Good"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "Could not read Pipe.rawdawgpreset (Rescan to try again)"), "{texts:?}");
    // the save answers too, saying why, and lets go of the library's lock
    save_preset_as(&mut h, "New Sound");
    assert!(h.app.synth_panel.presets.show_save, "the row stays open");
    assert!(h.app.synth_panel.presets.save_error.as_deref().is_some_and(|e| e.contains("Pipe.rawdawgpreset")), "{:?}", h.app.synth_panel.presets.save_error);
    let (tx, rx) = std::sync::mpsc::channel();
    let d = dir.clone();
    std::thread::spawn(move || {
        let _ = tx.send(rawdawg_project::preset::lock_preset_dir(&d).is_ok());
    });
    assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)), Ok(true), "another window can take the library's lock");
    assert!(!dir.join("New Sound.rawdawgpreset").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn closing_waits_for_a_preset_save_still_running() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press_preset_save(&mut h, "Kept Pad");
    // another editor in front: the save is followed all the same
    h.app.editor_view = EditorView::Mixer;
    h.frame(vec![]);
    h.take_commands(egui::ViewportId::ROOT);
    h.request_close();
    h.frame(vec![]);
    assert!(h.root_commands().contains(&egui::ViewportCommand::CancelClose), "{:?}", h.root_commands());
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "{:?}", h.root_commands());
    assert!(h.drawn_texts().iter().any(|t| t == "rawDAWg closes as soon as the preset “Kept Pad” is saved."));
    assert!(!user_preset_dir(&h).join("Kept Pad.rawdawgpreset").exists());
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Kept Pad.rawdawgpreset").exists(), "the preset was written");
    let held = h.root_commands().iter().position(|c| *c == egui::ViewportCommand::CancelClose).unwrap();
    assert!(h.root_commands()[held..].contains(&egui::ViewportCommand::Close), "then the window closes: {:?}", h.root_commands());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn closing_without_a_waiting_preset_save_cancels_it_before_it_writes() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press_preset_save(&mut h, "Dropped Pad");
    let ticket = h.app.synth_panel.presets.save.as_ref().unwrap().ticket.clone();
    // "Don't close" keeps the window and the save
    h.request_close();
    let stay = h.node("Don't close").expect("the wait window offers to stay");
    h.click_at(stay.center(), egui::PointerButton::Primary);
    assert!(!h.app.synth_panel.presets.close_after_save && h.app.synth_panel.presets.save.is_some());
    // "Close without saving the preset" cancels it while it waits, and closes
    h.take_commands(egui::ViewportId::ROOT);
    h.request_close();
    let close = h.node("Close without saving the preset").expect("the wait window offers to close");
    h.click_at(close.center(), egui::PointerButton::Primary);
    assert!(h.root_commands().contains(&egui::ViewportCommand::Close), "{:?}", h.root_commands());
    assert!(ticket.is_cancelled() && h.app.synth_panel.presets.save.is_none());
    drop(other_window);
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// Open the save row (unless open) and type `name`, without pressing Save.
fn type_preset_name(h: &mut Harness, name: &str) {
    if !h.app.synth_panel.presets.show_save {
        let open = h.scroll_into_view("Save as preset…", |h| h.node("Save as preset…"));
        h.click_at(open.center(), egui::PointerButton::Primary);
    }
    let field = h.scroll_into_view("the preset name field", |h| {
        h.frame(vec![]);
        h.ctx.read_response(super::presets::save_name_id()).map(|r| r.rect)
    });
    h.click_at(field.center(), egui::PointerButton::Primary);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text(name.into())]);
}

/// Press the save row's Save button and release it in the frame in which the window system
/// asks the window to close.
fn release_save_with_close_request(h: &mut Harness) {
    let at = preset_save_button(h).center();
    h.move_to(at);
    h.frame(vec![egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
    h.take_commands(egui::ViewportId::ROOT);
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, h.size)),
        events: vec![egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }],
        ..Default::default()
    };
    input.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
    h.run(input);
}

#[test]
fn a_save_pressed_in_the_frame_of_a_close_request_still_holds_the_close() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    assert!(!h.app.history.is_dirty(), "a clean project: nothing else holds the close");
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    type_preset_name(&mut h, "Same Frame Pad");
    release_save_with_close_request(&mut h);
    assert!(h.app.synth_panel.presets.save.is_some(), "the save started in that frame");
    assert!(h.root_commands().contains(&egui::ViewportCommand::CancelClose), "the close is held for it: {:?}", h.root_commands());
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close));
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Same Frame Pad.rawdawgpreset").exists(), "the preset was written");
    let held = h.root_commands().iter().position(|c| *c == egui::ViewportCommand::CancelClose).unwrap();
    assert!(h.root_commands()[held..].contains(&egui::ViewportCommand::Close), "then the window closes: {:?}", h.root_commands());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn with_unsaved_changes_the_project_question_still_decides_the_close() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    make_project_dirty(&mut h);
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    type_preset_name(&mut h, "Dirty Pad");
    release_save_with_close_request(&mut h);
    assert!(h.app.files.close_prompt, "the unsaved-project question is asked");
    assert!(h.root_commands().contains(&egui::ViewportCommand::CancelClose) && !h.root_commands().contains(&egui::ViewportCommand::Close), "{:?}", h.root_commands());
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Dirty Pad.rawdawgpreset").exists(), "the preset was written");
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "the preset save does not answer the project question: {:?}", h.root_commands());
    assert!(h.app.files.close_prompt && h.app.history.is_dirty(), "the question is still open, the changes kept");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// One close request from the window system: whether eframe would close the window (nothing in
/// that frame cancelled it).
fn close_request_closes(h: &mut Harness) -> bool {
    h.take_commands(egui::ViewportId::ROOT);
    h.request_close();
    !h.root_commands().contains(&egui::ViewportCommand::CancelClose)
}

/// Make a change to the project, so closing asks about it.
fn make_project_dirty(h: &mut Harness) {
    let instance = h.app.project.channels[0].instrument.id;
    let mut louder = h.app.synth_mirrors[&instance].patch().clone();
    louder.master_db -= 3.0;
    super::synth_panel::commit_patch(&mut h.app, instance, louder);
    assert!(h.app.history.is_dirty());
}

#[test]
fn every_close_request_waits_while_a_preset_save_runs() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    assert!(!h.app.history.is_dirty(), "a clean project: only the preset save holds the close");
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press_preset_save(&mut h, "Twice Closed Pad");
    for request in 1..=3 {
        assert!(!close_request_closes(&mut h), "close request {request} is held");
        h.frame(vec![]);
        assert!(!user_preset_dir(&h).join("Twice Closed Pad.rawdawgpreset").exists());
    }
    h.take_commands(egui::ViewportId::ROOT);
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Twice Closed Pad.rawdawgpreset").exists(), "the preset was written");
    assert_eq!(h.root_commands().iter().filter(|c| **c == egui::ViewportCommand::Close).count(), 1, "then the window closes, once: {:?}", h.root_commands());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn every_close_request_waits_while_the_project_question_is_open() {
    let mut h = Harness::new(None);
    make_project_dirty(&mut h);
    assert!(!close_request_closes(&mut h), "the first request asks");
    assert!(h.app.files.close_prompt);
    h.frame(vec![]);
    assert!(!close_request_closes(&mut h), "a second click on the close button does not lose the changes");
    assert!(h.app.files.close_prompt && h.app.history.is_dirty());
}

#[test]
fn cancelling_the_project_question_also_cancels_the_close_after_a_preset_save() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    make_project_dirty(&mut h);
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    type_preset_name(&mut h, "Kept Open Pad");
    release_save_with_close_request(&mut h);
    assert!(h.app.files.close_prompt && h.app.synth_panel.presets.save.is_some(), "both hold the close");
    let cancel = h.node("Cancel").expect("the unsaved-changes question offers Cancel");
    h.click_at(cancel.center(), egui::PointerButton::Primary);
    assert!(!h.app.files.close_prompt);
    assert!(h.node("Don't close").is_none(), "the close is taken back: nothing waits to close");
    h.take_commands(egui::ViewportId::ROOT);
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Kept Open Pad.rawdawgpreset").exists(), "the preset was written");
    for _ in 0..3 {
        h.frame(vec![]);
    }
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "the cancelled close does not start again: {:?}", h.root_commands());
    assert!(!h.app.files.close_prompt && h.app.history.is_dirty(), "rawDAWg stays open with the changes");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn escape_on_the_project_question_also_cancels_the_close_after_a_preset_save() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    make_project_dirty(&mut h);
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    type_preset_name(&mut h, "Escaped Pad");
    release_save_with_close_request(&mut h);
    assert!(h.app.files.close_prompt && h.app.synth_panel.presets.save.is_some(), "both hold the close");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.files.close_prompt && !h.app.synth_panel.presets.close_after_save);
    h.take_commands(egui::ViewportId::ROOT);
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Escaped Pad.rawdawgpreset").exists(), "the preset was written");
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "{:?}", h.root_commands());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn cancelling_the_save_as_of_save_and_close_also_cancels_the_close_after_a_preset_save() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    h.app.new_project();
    make_project_dirty(&mut h);
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    type_preset_name(&mut h, "Never Saved Pad");
    release_save_with_close_request(&mut h);
    assert!(h.app.files.close_prompt && h.app.synth_panel.presets.save.is_some(), "both hold the close");
    // a never-saved project: "Save and close" opens Save As; its Cancel keeps rawDAWg open
    let save_and_close = h.node("Save and close").expect("the unsaved-changes question");
    h.click_at(save_and_close.center(), egui::PointerButton::Primary);
    assert!(h.app.files.close_after_save && h.app.files.dialog == Some(super::project_files::FileDialog::SaveAs));
    assert!(h.node("Don't close").is_none(), "the Save As decides first, not the preset wait");
    h.window_click(super::save_as::viewport_id(), "Cancel");
    assert!(h.app.files.dialog.is_none() && !h.app.synth_panel.presets.close_after_save, "the close is taken back");
    h.take_commands(egui::ViewportId::ROOT);
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Never Saved Pad.rawdawgpreset").exists(), "the preset was written");
    for _ in 0..3 {
        h.frame(vec![]);
    }
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "{:?}", h.root_commands());
    assert!(!h.app.files.close_prompt && h.app.history.is_dirty(), "rawDAWg stays open with the changes");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_preset_save_finishing_under_the_save_as_of_save_and_close_leaves_the_close_to_it() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    h.app.new_project();
    make_project_dirty(&mut h);
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    type_preset_name(&mut h, "Under Save As Pad");
    release_save_with_close_request(&mut h);
    let save_and_close = h.node("Save and close").expect("the unsaved-changes question");
    h.click_at(save_and_close.center(), egui::PointerButton::Primary);
    assert!(h.app.files.close_after_save, "Save As is open for the close");
    h.take_commands(egui::ViewportId::ROOT);
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Under Save As Pad.rawdawgpreset").exists(), "the preset was written");
    h.frame(vec![]);
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "the project is not saved yet: {:?}", h.root_commands());
    assert!(h.app.files.dialog == Some(super::project_files::FileDialog::SaveAs) && !h.app.files.close_prompt, "the Save As stays in front, not asked again");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// Let the save run and write for real, but hand its answer to the app only when the test says
/// so: returns the sender the app now listens to and the real writer's receiver.
fn hold_save_answer(h: &mut Harness) -> (std::sync::mpsc::Sender<super::presets::SaveOutcome>, std::sync::mpsc::Receiver<super::presets::SaveOutcome>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let pending = h.app.synth_panel.presets.save.as_mut().expect("a save is running");
    (tx, std::mem::replace(&mut pending.rx, rx))
}

/// A clean project, the preset folder held by "another window", Save pressed for `name` and the
/// window's close button clicked: the save waits, and so does the close.
fn close_waiting_for_a_save(h: &mut Harness, name: &str) -> std::fs::File {
    settle_presets(h);
    assert!(!h.app.history.is_dirty());
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(h)).unwrap();
    press_preset_save(h, name);
    assert!(!close_request_closes(h));
    h.frame(vec![]);
    other_window
}

/// The real writer's answer, once it has written.
fn written_answer(real: &std::sync::mpsc::Receiver<super::presets::SaveOutcome>) -> super::presets::SaveOutcome {
    let answer = real.recv_timeout(std::time::Duration::from_secs(10)).expect("the writer answers");
    assert!(matches!(answer, super::presets::SaveOutcome::Saved(_)), "{answer:?}");
    answer
}

fn pointer_button(at: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }
}

#[test]
fn dont_close_released_as_the_save_answer_arrives_keeps_the_window() {
    let mut h = Harness::new(None);
    let other_window = close_waiting_for_a_save(&mut h, "Stay Pad");
    let stay = h.node("Don't close").expect("the wait window offers to stay").center();
    let (tx, real) = hold_save_answer(&mut h);
    drop(other_window);
    let answer = written_answer(&real);
    h.move_to(stay);
    h.frame(vec![pointer_button(stay, true)]);
    h.take_commands(egui::ViewportId::ROOT);
    // the answer is there when the frame of the release starts
    tx.send(answer).unwrap();
    h.frame(vec![pointer_button(stay, false)]);
    for _ in 0..3 {
        h.frame(vec![]);
    }
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "Don't close was clicked: {:?}", h.root_commands());
    assert!(h.app.synth_panel.presets.save.is_none() && !h.app.synth_panel.presets.close_after_save);
    assert!(user_preset_dir(&h).join("Stay Pad.rawdawgpreset").exists(), "the preset was written");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn dont_close_released_while_the_save_answer_arrives_mid_frame_keeps_the_window() {
    let mut h = Harness::new(None);
    let other_window = close_waiting_for_a_save(&mut h, "Mid Frame Pad");
    let stay = h.node("Don't close").expect("the wait window offers to stay").center();
    let (tx, real) = hold_save_answer(&mut h);
    drop(other_window);
    let answer = written_answer(&real);
    h.move_to(stay);
    h.frame(vec![pointer_button(stay, true)]);
    h.take_commands(egui::ViewportId::ROOT);
    // the answer arrives after the frame's logic, before its UI
    let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, h.size)), events: vec![pointer_button(stay, false)], ..Default::default() };
    h.run_split(input, move |_| tx.send(answer).unwrap());
    for _ in 0..3 {
        h.frame(vec![]);
    }
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "Don't close was clicked: {:?}", h.root_commands());
    assert!(h.app.synth_panel.presets.save.is_none() && !h.app.synth_panel.presets.close_after_save);
    assert!(user_preset_dir(&h).join("Mid Frame Pad.rawdawgpreset").exists(), "the preset was written");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn escape_pressed_as_the_save_answer_arrives_keeps_the_window() {
    let mut h = Harness::new(None);
    let other_window = close_waiting_for_a_save(&mut h, "Escape Pad");
    let (tx, real) = hold_save_answer(&mut h);
    drop(other_window);
    let answer = written_answer(&real);
    h.take_commands(egui::ViewportId::ROOT);
    tx.send(answer).unwrap();
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "Escape took the close back: {:?}", h.root_commands());
    assert!(h.app.synth_panel.presets.save.is_none() && !h.app.synth_panel.presets.close_after_save);
    assert!(user_preset_dir(&h).join("Escape Pad.rawdawgpreset").exists(), "the preset was written");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_hidden_window_still_closes_once_its_waiting_save_is_written() {
    let mut h = Harness::new(None);
    let other_window = close_waiting_for_a_save(&mut h, "Hidden Pad");
    assert!(h.app.synth_panel.presets.close_after_save);
    h.take_commands(egui::ViewportId::ROOT);
    drop(other_window);
    // minimized: eframe runs only the logic, no UI, until the window is shown again
    let mut commands = Vec::new();
    for _ in 0..2000 {
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, h.size)), ..Default::default() };
        let app = &mut h.app;
        let out = h.ctx.run_logic(&input, |ctx| app.logic_pass(ctx));
        commands.extend(out.viewport_commands.into_values().flatten());
        if commands.contains(&egui::ViewportCommand::Close) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(commands.contains(&egui::ViewportCommand::Close), "the close goes ahead without a UI frame: {commands:?}");
    assert!(user_preset_dir(&h).join("Hidden Pad.rawdawgpreset").exists(), "the preset was written");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn dont_close_released_in_the_first_frame_after_a_hidden_one_keeps_the_window() {
    let mut h = Harness::new(None);
    let other_window = close_waiting_for_a_save(&mut h, "Shown Again Pad");
    let stay = h.node("Don't close").expect("the wait window offers to stay").center();
    let (tx, real) = hold_save_answer(&mut h);
    h.move_to(stay);
    h.frame(vec![pointer_button(stay, true)]);
    h.take_commands(egui::ViewportId::ROOT);
    // hidden for a moment: eframe runs only the logic, the save still writing
    let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, h.size)), ..Default::default() };
    let app = &mut h.app;
    let out = h.ctx.run_logic(&input, |ctx| app.logic_pass(ctx));
    assert!(!out.viewport_commands.into_values().flatten().any(|c| c == egui::ViewportCommand::Close));
    assert!(h.app.synth_panel.presets.save.is_some(), "still writing");
    // shown again: the real answer and the release on Don't close come in the same, first full frame
    drop(other_window);
    tx.send(written_answer(&real)).unwrap();
    h.frame(vec![pointer_button(stay, false)]);
    for _ in 0..3 {
        h.frame(vec![]);
    }
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "Don't close was clicked: {:?}", h.root_commands());
    assert!(h.app.synth_panel.presets.save.is_none() && !h.app.synth_panel.presets.close_after_save);
    assert!(user_preset_dir(&h).join("Shown Again Pad.rawdawgpreset").exists(), "the preset was written");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// One frame carrying `events` in which the window system also asks the window to close again.
fn frame_with_close_request(h: &mut Harness, events: Vec<egui::Event>) {
    let mut input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, h.size)), events, ..Default::default() };
    input.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
    h.run(input);
}

#[test]
fn dont_close_released_with_another_close_request_keeps_the_window() {
    let mut h = Harness::new(None);
    let other_window = close_waiting_for_a_save(&mut h, "Repeat Close Pad");
    let stay = h.node("Don't close").expect("the wait window offers to stay").center();
    h.move_to(stay);
    h.frame(vec![pointer_button(stay, true)]);
    h.take_commands(egui::ViewportId::ROOT);
    // the close button clicked again in the frame that releases Don't close
    frame_with_close_request(&mut h, vec![pointer_button(stay, false)]);
    assert!(h.root_commands().contains(&egui::ViewportCommand::CancelClose), "that request is cancelled too: {:?}", h.root_commands());
    assert!(!h.app.synth_panel.presets.close_after_save, "Don't close stands");
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Repeat Close Pad.rawdawgpreset").exists(), "the preset was written");
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "the window stays: {:?}", h.root_commands());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn cancel_on_the_project_question_with_another_close_request_keeps_the_window() {
    let mut h = Harness::new(None);
    make_project_dirty(&mut h);
    assert!(!close_request_closes(&mut h));
    h.frame(vec![]);
    let cancel = h.node("Cancel").expect("the unsaved-changes question offers Cancel").center();
    h.move_to(cancel);
    h.frame(vec![pointer_button(cancel, true)]);
    h.take_commands(egui::ViewportId::ROOT);
    frame_with_close_request(&mut h, vec![pointer_button(cancel, false)]);
    assert!(h.root_commands().contains(&egui::ViewportCommand::CancelClose), "{:?}", h.root_commands());
    assert!(!h.app.files.close_prompt, "Cancel stands: the question is not asked again");
    h.frame(vec![]);
    assert!(h.node("Save and close").is_none() && h.app.history.is_dirty());
}

#[test]
fn a_save_as_that_keeps_copies_also_gives_up_a_close_waiting_for_a_preset_save() {
    let music = save_as_fixture("kept-preset-close");
    let id = super::save_as::viewport_id();
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    h.app.prefs.last_save_folder = Some(music.clone());
    add_note(&mut h, 0);
    h.trash.refuse.store(true, std::sync::atomic::Ordering::Relaxed);
    // a never-saved project with changes, a preset save waiting for the folder, and a close
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    type_preset_name(&mut h, "Kept Copies Pad");
    release_save_with_close_request(&mut h);
    assert!(h.app.files.close_prompt && h.app.synth_panel.presets.close_after_save, "both hold the close");
    // Save and close onto Old.rawdawg; the trash refuses the old project: copies are kept
    click(&mut h, "Save and close");
    h.settle_save_as();
    h.window_click(id, "Old.rawdawg");
    h.window_click(id, "Save");
    h.window_click(id, "Replace");
    h.settle_trash();
    h.frame(vec![]);
    assert!(!h.app.history.is_dirty() && music.join("Old (replaced).rawdawg").is_dir(), "saved, the old project kept beside it");
    assert!(!h.app.synth_panel.presets.close_after_save, "rawDAWg stays to say where the copies are");
    h.take_commands(egui::ViewportId::ROOT);
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Kept Copies Pad.rawdawgpreset").exists(), "the preset was written");
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close) && !h.app.files.closing, "not closed: {:?}", h.root_commands());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_readable_preset_settles_a_taken_name_despite_an_unreadable_one() {
    use super::presets::{SaveOutcome, SaveTicket, save_unique};
    let dir = std::env::temp_dir().join(format!("rawdawg-test-preset-mixed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // listed first, cannot be read
    std::fs::write(dir.join("A Broken.rawdawgpreset"), b"not a zip").unwrap();
    let patch = rawdawg_synthesizer::Patch::default();
    rawdawg_project::preset::write_preset(&dir.join("Z Recognized.rawdawgpreset"), &rawdawg_project::preset::PresetManifest::new_synth("Known Taken", &patch, &[]), &[]).unwrap();
    let save = |name: &str| save_unique(&dir, &patch, name, "bass", &SaveTicket::default(), || {});
    assert_eq!(save("known  taken"), SaveOutcome::Taken, "the readable preset shows the name is taken");
    match save("Something Else") {
        SaveOutcome::Failed(e) => assert!(e.contains("A Broken.rawdawgpreset"), "{e}"),
        other => panic!("without a match the unreadable file still refuses the save: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- Save preset: saving changes into a loaded user preset (issue #67, ADR 0016) ----

/// The link the first channel's instrument has.
fn current_link(h: &Harness) -> Option<rawdawg_project::PresetRef> {
    h.app.project.channels[0].instrument.preset.clone()
}

/// Whether the widget labelled `text` is drawn disabled (`None`: not drawn).
fn drawn_disabled(h: &mut Harness, text: &str) -> Option<bool> {
    h.accessibility_nodes().iter().find(|n| n.label() == Some(text)).map(|n| n.is_disabled())
}

/// Let more than egui's double-click time pass, so the next click is a single one.
fn pause(h: &mut Harness) {
    for _ in 0..30 {
        h.frame(vec![]);
    }
}

/// Click the widget labelled `text` (scrolled into view first).
fn press(h: &mut Harness, text: &str) {
    let r = h.scroll_into_view(text, |h| h.node(text));
    h.click_at(r.center(), egui::PointerButton::Primary);
}

/// Read the user preset folder again (Rescan) and wait for the list.
fn rescan_presets(h: &mut Harness) {
    settle_presets(h);
    press(h, "Rescan");
    settle_presets(h);
}

/// Double-click the 👤 entry named `name` (the one with the file badge `file`, when several share
/// the name): it loads, as one undo step.
fn load_user_preset(h: &mut Harness, name: &str, file: Option<&str>) {
    let label = format!("👤 {name}");
    let find = |h: &mut Harness| -> Option<egui::Rect> {
        let nodes = h.drawn_nodes();
        nodes
            .iter()
            .filter(|(t, _)| *t == label)
            .find(|(_, r)| {
                file.is_none_or(|f| {
                    nodes.iter().any(|(b, br)| b == f && (br.center().y - r.center().y).abs() < 4.0 && br.left() >= r.right() - 1.0 && br.left() < r.right() + 16.0)
                })
            })
            .map(|(_, r)| *r)
    };
    pause(h);
    let at = h.scroll_into_view(&label, find).center();
    h.click_at(at, egui::PointerButton::Primary);
    h.click_at(at, egui::PointerButton::Primary);
    h.frame(vec![]);
}

/// Make the first channel's sound quieter (a sound edit, one undo step); the new sound.
fn change_sound(h: &mut Harness) -> rawdawg_synthesizer::Patch {
    let instance = h.app.project.channels[0].instrument.id;
    let mut quieter = h.app.synth_mirrors[&instance].patch().clone();
    quieter.master_db -= 3.0;
    super::synth_panel::commit_patch(&mut h.app, instance, quieter.clone());
    h.frame(vec![]);
    quieter
}

/// The sound saved in a preset file.
fn preset_sound(path: &std::path::Path) -> rawdawg_synthesizer::Patch {
    let m = rawdawg_project::preset::read_preset(path).unwrap().manifest;
    rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&m.state).unwrap()).unwrap()
}

/// What another rawDAWg window does when it saves into the preset at `path`: the same preset
/// with another sound (output gain `db`). The file's bytes afterwards.
fn another_window_saves_into(path: &std::path::Path, db: f32) -> Vec<u8> {
    let file = rawdawg_project::preset::read_preset(path).unwrap();
    let mut theirs = preset_sound(path);
    theirs.master_db = db;
    rawdawg_project::preset::write_preset(path, &file.manifest.with_synth_state(&theirs), &file.assets).unwrap();
    std::fs::read(path).unwrap()
}

/// Save preset, then Replace, and wait for the answer.
fn save_into_loaded_preset(h: &mut Harness) {
    press(h, "Save preset");
    press(h, "Replace");
    settle_presets(h);
}

fn says(h: &mut Harness, start: &str) -> bool {
    h.drawn_texts().iter().any(|t| t.starts_with(start))
}

#[test]
fn save_preset_writes_the_changed_sound_into_the_loaded_user_preset() {
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    let before = rawdawg_project::preset::read_preset(&path).unwrap();
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    let link = current_link(&h).expect("the load links the preset");
    assert_eq!((link.preset_id, link.name.as_str(), link.file.as_str()), (before.manifest.preset_id, "My Bass", "My Bass.rawdawgpreset"));
    assert_eq!(h.app.history.undo_label(), Some("Load preset"), "one undo step");
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true), "nothing changed yet");
    assert!(h.drawn_texts().iter().any(|t| t == "Current: 👤 My Bass"));
    let quieter = change_sound(&mut h);
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(false));
    assert!(h.drawn_texts().iter().any(|t| t == "Current: 👤 My Bass • changed"));
    let undo_steps = h.app.history.undo_len();
    save_into_loaded_preset(&mut h);
    assert_eq!(h.app.status_line, "Saved your changes into 👤 My Bass");
    assert_eq!(user_preset_files(&h), vec![path.clone()], "the same file, and no other");
    let after = rawdawg_project::preset::read_preset(&path).unwrap();
    assert!(super::presets::same_sound(&preset_sound(&path), &quieter), "the changed sound is saved");
    let kept = |m: &rawdawg_project::preset::PresetManifest| (m.preset_id, m.name.clone(), m.tags.clone(), m.author.clone(), m.description.clone());
    assert_eq!(kept(&after.manifest), kept(&before.manifest), "the preset keeps its id, name and character");
    assert_eq!(h.app.history.undo_len(), undo_steps, "writing the file is no project edit");
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true), "saved: nothing left to save");
    assert_eq!(user_preset_entries(&mut h), vec![("👤 My Bass".to_owned(), None)], "still one preset");
    // the save moved the link to the revision written: undoing the edit and saving the sound
    // from before it is this window's own change, not one made elsewhere, and asks nothing more
    assert_eq!(current_link(&h).map(|l| l.revision), Some(after.revision.clone()));
    assert!(h.app.history.is_dirty(), "the project's record of the link changed");
    h.app.undo();
    h.frame(vec![]);
    save_into_loaded_preset(&mut h);
    assert_eq!(h.app.status_line, "Saved your changes into 👤 My Bass");
    assert!(super::presets::same_sound(&preset_sound(&path), &before_sound(&before)), "the sound from before the edit is saved");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// The sound saved in a preset as read.
fn before_sound(file: &rawdawg_project::preset::PresetFile) -> rawdawg_synthesizer::Patch {
    rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&file.manifest.state).unwrap()).unwrap()
}

#[test]
fn save_preset_waits_for_replace_and_cancel_writes_nothing() {
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    change_sound(&mut h);
    let bytes = std::fs::read(&path).unwrap();
    press(&mut h, "Save preset");
    settle_presets(&mut h);
    assert!(h.drawn_texts().iter().any(|t| t == "Replace the sound saved in 👤 My Bass with this one? This can't be undone."));
    assert_eq!(std::fs::read(&path).unwrap(), bytes, "nothing is written before Replace");
    press(&mut h, "Cancel");
    settle_presets(&mut h);
    assert!(!says(&mut h, "Replace the sound saved in"), "the question is gone");
    assert_eq!(std::fs::read(&path).unwrap(), bytes, "Cancel writes nothing");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn save_preset_is_not_offered_for_factory_presets_previews_or_unchanged_sounds() {
    let mut h = Harness::new(None);
    let instance = h.app.project.channels[0].instrument.id;
    put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    let reason = |h: &mut Harness| super::presets::save_into_target(&mut h.app, instance).err();
    // nothing of yours loaded
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true));
    let r = reason(&mut h);
    assert!(r.as_deref().is_some_and(|r| r.starts_with("Load one of your presets (👤)")), "{r:?}");
    // one of yours, unchanged, then changed
    load_user_preset(&mut h, "My Bass", None);
    assert_eq!(reason(&mut h).as_deref(), Some("No changes since 👤 My Bass was loaded or saved"));
    change_sound(&mut h);
    assert_eq!(reason(&mut h), None);
    // previewing another sound: what plays is not the instrument's sound
    let factory = rawdawg_synthesizer::presets::factory_presets()[0].name;
    pause(&mut h);
    let at = h.scroll_into_view(factory, |h| h.node(factory)).center();
    h.click_at(at, egui::PointerButton::Primary);
    assert_eq!(reason(&mut h).as_deref(), Some("Load or cancel the preview first"));
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true));
    press(&mut h, "Cancel");
    assert_eq!(reason(&mut h), None, "back to the changed sound");
    // a factory preset is read-only: loading one clears the link
    pause(&mut h);
    h.click_at(at, egui::PointerButton::Primary);
    h.click_at(at, egui::PointerButton::Primary);
    h.frame(vec![]);
    assert_eq!(current_link(&h), None);
    let r = reason(&mut h);
    assert!(r.as_deref().is_some_and(|r| r.starts_with("Load one of your presets (👤)")), "{r:?}");
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true));
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn previewing_does_not_link_but_the_preview_bars_load_does() {
    let mut h = Harness::new(None);
    put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    // a single click previews: that is not a load
    pause(&mut h);
    let at = h.scroll_into_view("👤 My Bass", |h| h.node("👤 My Bass")).center();
    h.click_at(at, egui::PointerButton::Primary);
    assert!(h.app.synth_panel.audition.is_some(), "previewing");
    assert_eq!(current_link(&h), None, "a preview links nothing");
    // the preview bar's Load keeps the previewed preset, link included
    press(&mut h, "Load");
    assert!(h.app.synth_panel.audition.is_none());
    assert_eq!(current_link(&h).map(|l| (l.name, l.file)), Some(("My Bass".to_owned(), "My Bass.rawdawgpreset".to_owned())));
    assert_eq!(h.app.history.undo_label(), Some("Load preset"));
    // a factory preset loaded the same way clears it
    let factory = rawdawg_synthesizer::presets::factory_presets()[0].name;
    pause(&mut h);
    let at = h.scroll_into_view(factory, |h| h.node(factory)).center();
    h.click_at(at, egui::PointerButton::Primary);
    press(&mut h, "Load");
    assert_eq!(current_link(&h), None);
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_question_about_one_preset_never_saves_into_another() {
    let mut h = Harness::new(None);
    let bass = put_user_preset(&h, "Bass.rawdawgpreset", "Bass");
    let pad = put_user_preset(&h, "Pad.rawdawgpreset", "Pad");
    rescan_presets(&mut h);
    let files = |b: &std::path::Path, p: &std::path::Path| (std::fs::read(b).unwrap(), std::fs::read(p).unwrap());
    // loading another preset takes the question away
    load_user_preset(&mut h, "Bass", None);
    change_sound(&mut h);
    press(&mut h, "Save preset");
    assert!(says(&mut h, "Replace the sound saved in 👤 Bass"));
    load_user_preset(&mut h, "Pad", None);
    assert!(!says(&mut h, "Replace the sound saved in"), "the question about Bass is gone");
    // so does an undo back to another preset: the instrument is Bass again, with its changed
    // sound, while the question named Pad
    change_sound(&mut h);
    press(&mut h, "Save preset");
    assert!(says(&mut h, "Replace the sound saved in 👤 Pad"));
    let before = files(&bass, &pad);
    h.app.undo();
    h.app.undo();
    h.frame(vec![]);
    assert_eq!(current_link(&h).map(|l| l.name), Some("Bass".to_owned()));
    assert!(!says(&mut h, "Replace the sound saved in"), "the question about Pad is gone");
    assert_eq!(files(&bass, &pad), before, "nothing is written");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_preview_on_another_channel_blocks_save_preset_and_links_nothing_there() {
    let mut h = Harness::new(None);
    put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    put_user_preset(&h, "Pad.rawdawgpreset", "Pad");
    rescan_presets(&mut h);
    let a = h.app.project.channels[0].id;
    h.app.selected_channel = Some(a);
    load_user_preset(&mut h, "My Bass", None);
    change_sound(&mut h);
    // a copy of the channel: linked to My Bass too, with the changed sound
    let (duplicate, b) = super::channels::duplicate_channel(&h.app.project, a, false).unwrap();
    h.app.apply(duplicate);
    let b_instance = h.app.project.channel(b).unwrap().instrument.id;
    h.app.selected_channel = Some(a);
    h.frame(vec![]);
    assert_eq!(super::presets::save_into_target(&mut h.app, b_instance).err(), None, "the copy can save");
    // a 👤 preset previewed on the first channel
    pause(&mut h);
    let at = h.scroll_into_view("👤 Pad", |h| h.node("👤 Pad")).center();
    h.click_at(at, egui::PointerButton::Primary);
    assert!(h.app.synth_panel.audition.is_some());
    assert_eq!(super::presets::save_into_target(&mut h.app, b_instance).err().as_deref(), Some("Load or cancel the preview first"), "any preview holds Save preset");
    // the preview bar's Load on the copy's panel does not link the copy to the previewed preset
    h.app.selected_channel = Some(b);
    h.frame(vec![]);
    press(&mut h, "Load");
    let b_link = h.app.project.channel(b).unwrap().instrument.preset.clone();
    assert_ne!(b_link.map(|l| l.name), Some("Pad".to_owned()), "Pad's sound was never loaded there");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_save_as_that_waited_does_not_relink_a_sound_loaded_meanwhile() {
    let mut h = Harness::new(None);
    put_user_preset(&h, "Pad.rawdawgpreset", "Pad");
    rescan_presets(&mut h);
    // the Save as waits for another window that holds the folder; meanwhile Pad is loaded
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press_preset_save(&mut h, "Lead");
    load_user_preset(&mut h, "Pad", None);
    assert_eq!(current_link(&h).map(|l| l.name), Some("Pad".to_owned()));
    drop(other_window);
    settle_presets(&mut h);
    h.frame(vec![]);
    assert!(user_preset_dir(&h).join("Lead.rawdawgpreset").exists(), "Lead is saved");
    assert_eq!(current_link(&h).map(|l| l.name), Some("Pad".to_owned()), "the instrument keeps the preset loaded last");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// Double-click the factory preset named `name` in the browser: it loads (clearing the link).
fn load_factory_preset(h: &mut Harness, name: &str) {
    pause(h);
    let at = h.scroll_into_view(name, |h| h.node(name)).center();
    h.click_at(at, egui::PointerButton::Primary);
    h.click_at(at, egui::PointerButton::Primary);
    h.frame(vec![]);
}

#[test]
fn a_save_that_waited_links_nothing_after_any_load_even_one_that_leaves_the_link_as_it_was() {
    let mut h = Harness::new(None);
    let instance = h.app.project.channels[0].instrument.id;
    put_user_preset(&h, "Pad.rawdawgpreset", "Pad");
    rescan_presets(&mut h);
    let factory = rawdawg_synthesizer::presets::factory_presets();
    let state = |h: &Harness| rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap()).unwrap();
    // an unlinked synth: Save as waits for another window; meanwhile a factory preset is loaded
    // (the link stays None, the sound is replaced)
    assert_eq!(current_link(&h), None);
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press_preset_save(&mut h, "Lead");
    load_factory_preset(&mut h, factory[5].name);
    assert!(super::presets::same_sound(&state(&h), &factory[5].patch), "the factory sound is loaded");
    assert_eq!(current_link(&h), None);
    drop(other_window);
    settle_presets(&mut h);
    h.frame(vec![]);
    assert!(user_preset_dir(&h).join("Lead.rawdawgpreset").exists(), "Lead is saved");
    assert_eq!(current_link(&h), None, "the factory sound is not linked to Lead, which holds another sound");
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true), "nothing to save into");
    // a sound edit while it waits still links (the edit reads as a change to the new preset)
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press_preset_save(&mut h, "Keys");
    change_sound(&mut h);
    drop(other_window);
    settle_presets(&mut h);
    h.frame(vec![]);
    assert_eq!(current_link(&h).map(|l| l.name).as_deref(), Some("Keys"));
    // Save preset: the same preset reloaded while it waits keeps the revision it was loaded at
    change_sound(&mut h);
    let reloaded_from = current_link(&h).unwrap().revision;
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press(&mut h, "Save preset");
    press(&mut h, "Replace");
    load_user_preset(&mut h, "Keys", None);
    assert_eq!(current_link(&h).map(|l| l.revision), Some(reloaded_from.clone()), "the same link, reloaded");
    drop(other_window);
    settle_presets(&mut h);
    h.frame(vec![]);
    assert_eq!(current_link(&h).map(|l| l.revision), Some(reloaded_from), "the reloaded sound still comes from the revision it was loaded at");
    assert!(h.app.history.preset_link_sets(instance) > 0);
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn without_a_preset_folder_save_preset_says_so() {
    let mut h = Harness::new(None);
    let instance = h.app.project.channels[0].instrument.id;
    h.app.synth_panel.presets.dir = None;
    h.app.project.channels[0].instrument.preset =
        Some(rawdawg_project::PresetRef { preset_id: rawdawg_types::PresetId::new(), name: "Old".into(), file: "Old.rawdawgpreset".into(), revision: String::new() });
    h.frame(vec![]);
    assert_eq!(super::presets::save_into_target(&mut h.app, instance).err().as_deref(), Some("This system has no user data folder for your presets"));
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true));
}

#[test]
fn undoing_a_load_takes_the_preset_link_back() {
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    let link = current_link(&h);
    assert!(link.is_some());
    change_sound(&mut h);
    // the question is open while the load is undone: it goes, and nothing is written
    press(&mut h, "Save preset");
    let bytes = std::fs::read(&path).unwrap();
    h.app.undo();
    h.app.undo();
    h.frame(vec![]);
    assert_eq!(current_link(&h), None, "undoing the load takes the link back");
    assert!(!says(&mut h, "Replace the sound saved in"), "no question about a preset the sound no longer comes from");
    settle_presets(&mut h);
    assert_eq!(std::fs::read(&path).unwrap(), bytes, "nothing is written into the preset");
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true));
    // redo brings the link back with the sounds
    h.app.redo();
    assert_eq!(current_link(&h), link);
    h.app.redo();
    h.frame(vec![]);
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(false), "the change is back too");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_preset_changed_by_another_window_is_not_overwritten_without_asking() {
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    let ours = change_sound(&mut h);
    let theirs = another_window_saves_into(&path, -20.0);
    save_into_loaded_preset(&mut h);
    assert!(says(&mut h, "👤 My Bass was changed elsewhere since you loaded it"), "{:?}", h.drawn_texts());
    assert_eq!(std::fs::read(&path).unwrap(), theirs, "nothing was written");
    // keep both: this sound becomes a new preset, which the instrument then saves into
    press(&mut h, "Save as new preset…");
    assert!(h.app.synth_panel.presets.show_save, "the Save as row opens");
    save_preset_as(&mut h, "My Bass Two");
    assert!(h.app.status_line.starts_with("Saved preset"), "{}", h.app.status_line);
    assert_eq!(std::fs::read(&path).unwrap(), theirs, "the other window's version stays");
    let two = user_preset_dir(&h).join("My Bass Two.rawdawgpreset");
    assert!(super::presets::same_sound(&preset_sound(&two), &ours));
    h.frame(vec![]);
    assert_eq!(current_link(&h).map(|l| l.name), Some("My Bass Two".to_owned()));
    // that one is changed elsewhere too: Replace it anyway puts this sound over it
    let ours = change_sound(&mut h);
    another_window_saves_into(&two, -30.0);
    save_into_loaded_preset(&mut h);
    assert!(says(&mut h, "👤 My Bass Two was changed elsewhere since you loaded it"));
    press(&mut h, "Replace it anyway");
    settle_presets(&mut h);
    assert_eq!(h.app.status_line, "Saved your changes into 👤 My Bass Two");
    assert!(super::presets::same_sound(&preset_sound(&two), &ours));
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn two_saves_into_one_preset_ask_the_second() {
    use super::presets::{SaveOutcome, SaveTicket, save_into};
    let dir = std::env::temp_dir().join(format!("rawdawg-test-preset-into-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("Pad.rawdawgpreset");
    let base = rawdawg_synthesizer::presets::factory_presets()[3].patch.clone();
    let manifest = rawdawg_project::preset::PresetManifest::new_synth("Pad", &base, &["pad".to_owned()]);
    rawdawg_project::preset::write_preset(&path, &manifest, &[]).unwrap();
    let link = rawdawg_project::PresetRef { preset_id: manifest.preset_id, name: "Pad".into(), file: "Pad.rawdawgpreset".into(), revision: String::new() };
    let loaded = rawdawg_project::preset::manifest_revision(&manifest).unwrap();
    let (mut first_sound, mut second_sound) = (base.clone(), base.clone());
    first_sound.master_db = -6.0;
    second_sound.master_db = -12.0;
    let (tx, rx) = std::sync::mpsc::channel();
    let mut early = None;
    // the first save has checked the revision but not written yet: a second window's save into
    // the same preset, from the same revision, runs now and gets time to finish
    let first = save_into(&dir, &link, &loaded, &first_sound, &SaveTicket::default(), || {
        let (dir, link, loaded) = (dir.clone(), link.clone(), loaded.clone());
        std::thread::spawn(move || tx.send(save_into(&dir, &link, &loaded, &second_sound, &SaveTicket::default(), || {})).unwrap());
        early = rx.recv_timeout(std::time::Duration::from_millis(300)).ok();
    });
    assert_eq!(early, None, "the second save waited for the first");
    let second = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the second save answers");
    let SaveOutcome::Saved(saved) = first else { panic!("{first:?}") };
    assert_eq!(second, SaveOutcome::Changed { revision: saved.revision }, "the second window is asked, not obeyed");
    assert_eq!(preset_sound(&path).master_db, -6.0, "the first save's sound stays");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_preset_removed_from_the_folder_is_not_recreated() {
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    change_sound(&mut h);
    std::fs::remove_file(&path).unwrap();
    // the list still shows it; the save looks again
    save_into_loaded_preset(&mut h);
    assert!(says(&mut h, "👤 My Bass is no longer in your preset folder"), "{:?}", h.drawn_texts());
    assert!(user_preset_files(&h).is_empty(), "nothing is recreated");
    assert!(current_link(&h).is_some(), "the link stays: a file put back is saved into again");
    rescan_presets(&mut h);
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true));
    assert!(h.drawn_texts().iter().any(|t| t == "Current: 👤 My Bass (not found)"));
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_preset_renamed_outside_rawdawg_is_not_saved_into() {
    // a rename and a copy whose original was deleted look alike: neither is taken for the file
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    change_sound(&mut h);
    let renamed = user_preset_dir(&h).join("Renamed.rawdawgpreset");
    std::fs::rename(&path, &renamed).unwrap();
    let bytes = std::fs::read(&renamed).unwrap();
    save_into_loaded_preset(&mut h);
    assert!(says(&mut h, "👤 My Bass is no longer in your preset folder"), "{:?}", h.drawn_texts());
    assert_eq!(user_preset_files(&h), vec![renamed.clone()], "nothing is created");
    assert_eq!(std::fs::read(&renamed).unwrap(), bytes, "the renamed file is untouched");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn copies_of_a_preset_save_into_the_one_that_was_loaded() {
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    // a copy made in a file manager: the same preset id and name
    let copy = user_preset_dir(&h).join("Copy.rawdawgpreset");
    std::fs::copy(&path, &copy).unwrap();
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", Some("Copy.rawdawgpreset"));
    assert_eq!(current_link(&h).map(|l| l.file), Some("Copy.rawdawgpreset".to_owned()));
    let original = std::fs::read(&path).unwrap();
    let ours = change_sound(&mut h);
    save_into_loaded_preset(&mut h);
    assert!(super::presets::same_sound(&preset_sound(&copy), &ours), "the loaded copy is saved into");
    assert_eq!(std::fs::read(&path).unwrap(), original, "the other copy is untouched");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn deleting_the_loaded_file_never_saves_into_an_identical_copy() {
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "Bass.rawdawgpreset", "Bass");
    // a byte-identical copy: the same id and the same revision
    let copy = user_preset_dir(&h).join("Copy.rawdawgpreset");
    std::fs::copy(&path, &copy).unwrap();
    let copied = std::fs::read(&copy).unwrap();
    rescan_presets(&mut h);
    load_user_preset(&mut h, "Bass", Some("Bass.rawdawgpreset"));
    change_sound(&mut h);
    std::fs::remove_file(&path).unwrap();
    save_into_loaded_preset(&mut h);
    assert!(says(&mut h, "👤 Bass is no longer in your preset folder"), "{:?}", h.drawn_texts());
    assert_eq!(std::fs::read(&copy).unwrap(), copied, "the surviving copy is untouched");
    assert_eq!(user_preset_files(&h), vec![copy.clone()], "nothing is created");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// File names a lossy conversion makes equal ("Bass\u{FFFD}.rawdawgpreset" for both) are told
/// apart, and a name that is not Unicode cannot be linked at all. (Linux: names are bytes.)
#[cfg(target_os = "linux")]
#[test]
fn file_names_that_a_lossy_conversion_makes_equal_are_never_confused() {
    use super::presets::{SaveOutcome, SaveTicket, save_into};
    use std::os::unix::ffi::OsStrExt;
    let dir = std::env::temp_dir().join(format!("rawdawg-test-preset-lossy-names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let patch = rawdawg_synthesizer::presets::factory_presets()[3].patch.clone();
    let m = rawdawg_project::preset::PresetManifest::new_synth("Bass", &patch, &[]);
    let (a, b) = (dir.join(std::ffi::OsStr::from_bytes(b"Bass\xff.rawdawgpreset")), dir.join(std::ffi::OsStr::from_bytes(b"Bass\xfe.rawdawgpreset")));
    for p in [&a, &b] {
        rawdawg_project::preset::write_preset(p, &m, &[]).unwrap();
    }
    let before = (std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
    let revision = rawdawg_project::preset::manifest_revision(&m).unwrap();
    // a link naming the lossy form of either name names neither file
    let lossy = a.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(lossy, b.file_name().unwrap().to_string_lossy());
    let link = rawdawg_project::PresetRef { preset_id: m.preset_id, name: "Bass".into(), file: lossy, revision: revision.clone() };
    let mut louder = patch.clone();
    louder.master_db = 0.0;
    assert_eq!(save_into(&dir, &link, &revision, &louder, &SaveTicket::default(), || {}), SaveOutcome::Gone);
    assert_eq!((std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap()), before, "neither file is written");
    // the browser lists both, and links neither
    let (listed, _) = super::presets::read_library(&dir);
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|p| p.link().is_none()), "a name that is not Unicode cannot be named exactly");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn undo_brings_back_the_revision_the_sound_came_from() {
    let mut h = Harness::new(None);
    let bass = put_user_preset(&h, "Bass.rawdawgpreset", "Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "Bass", None);
    // another window saves into Bass; its version is also copied as Copy, which is then loaded
    let theirs = another_window_saves_into(&bass, -20.0);
    std::fs::copy(&bass, user_preset_dir(&h).join("Copy.rawdawgpreset")).unwrap();
    rescan_presets(&mut h);
    load_user_preset(&mut h, "Bass", Some("Copy.rawdawgpreset"));
    // undo: Bass's first sound and link again, so a save into Bass is from its first revision
    h.app.undo();
    h.frame(vec![]);
    assert_eq!(current_link(&h).map(|l| l.file), Some("Bass.rawdawgpreset".to_owned()));
    change_sound(&mut h);
    save_into_loaded_preset(&mut h);
    assert!(says(&mut h, "👤 Bass was changed elsewhere since you loaded it"), "{:?}", h.drawn_texts());
    assert_eq!(std::fs::read(&bass).unwrap(), theirs, "the other window's version survives");
    press(&mut h, "Cancel");
    // the same file loaded again at its newer revision, then undone: the same question
    load_user_preset(&mut h, "Bass", Some("Bass.rawdawgpreset"));
    h.app.undo();
    h.frame(vec![]);
    save_into_loaded_preset(&mut h);
    assert!(says(&mut h, "👤 Bass was changed elsewhere since you loaded it"), "{:?}", h.drawn_texts());
    assert_eq!(std::fs::read(&bass).unwrap(), theirs, "still the other window's version");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn cancelling_an_evolve_preview_after_a_preset_load_changes_nothing() {
    let mut h = Harness::new(None);
    let instance = h.app.project.channels[0].instrument.id;
    put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    let first = h.app.synth_mirrors[&instance].patch().clone();
    let state = |h: &Harness| rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap()).unwrap();
    // an Evolve variation auditioned, then a user preset previewed and kept with the bar's Load
    let mut variation = first.clone();
    variation.master_db -= 9.0;
    super::evolve::preview(&mut h.app, instance, &variation);
    pause(&mut h);
    let at = h.scroll_into_view("👤 My Bass", |h| h.node("👤 My Bass")).center();
    h.click_at(at, egui::PointerButton::Primary);
    press(&mut h, "Load");
    let loaded = h.app.synth_mirrors[&instance].patch().clone();
    assert!(current_link(&h).is_some());
    // Evolve's Cancel preview has nothing left to restore
    super::evolve::cancel_preview(&mut h.app);
    h.frame(vec![]);
    assert!(super::presets::same_sound(h.app.synth_mirrors[&instance].patch(), &loaded), "the loaded sound plays");
    assert!(super::presets::same_sound(&state(&h), &loaded), "and is the project's");
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true), "nothing changed");
    // undo goes back to the sound from before both auditions
    h.app.undo();
    h.frame(vec![]);
    assert_eq!(current_link(&h), None);
    assert!(super::presets::same_sound(&state(&h), &first), "the sound before the auditions");
    // the other way round: a preset previewed, then an Evolve variation, kept with Use sound
    pause(&mut h);
    let at = h.scroll_into_view("👤 My Bass", |h| h.node("👤 My Bass")).center();
    h.click_at(at, egui::PointerButton::Primary);
    super::evolve::preview(&mut h.app, instance, &variation);
    h.frame(vec![]);
    assert!(!h.drawn_texts().iter().any(|t| t == "Previewing a preset"), "one audition: the preset preview handed over");
    super::evolve::use_sound(&mut h.app, instance, &variation);
    h.frame(vec![]);
    h.app.undo();
    assert!(super::presets::same_sound(&state(&h), &first), "undo goes back to the sound from before both auditions");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn committing_a_sound_ends_the_preview_playing_on_its_instrument() {
    let mut h = Harness::new(None);
    let instance = h.app.project.channels[0].instrument.id;
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    let first = h.app.synth_mirrors[&instance].patch().clone();
    let state = |h: &Harness| rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap()).unwrap();
    let mut variation = first.clone();
    variation.master_db -= 9.0;
    // the Import row (under the save row) open, an Evolve variation auditioned, then a preset
    // file imported with the panel's Import (an explicit commit)
    press(&mut h, "Save as preset…");
    super::evolve::preview(&mut h.app, instance, &variation);
    h.frame(vec![]);
    h.app.synth_panel.presets.import_path = path.display().to_string();
    h.frame(vec![]);
    // its button is right of its label
    let button = h.drawn_nodes().into_iter().filter(|(t, _)| t == "Import").map(|(_, r)| r).max_by(|a, b| a.left().total_cmp(&b.left())).expect("Import");
    h.click_at(button.center(), egui::PointerButton::Primary);
    let imported = preset_sound(&path);
    assert!(super::presets::same_sound(h.app.synth_mirrors[&instance].patch(), &imported), "the import plays");
    assert!(h.app.synth_panel.audition.is_none(), "the variation's preview ended with the import");
    // Cancel preview has nothing to put back over the import
    super::evolve::cancel_preview(&mut h.app);
    h.frame(vec![]);
    assert!(super::presets::same_sound(&state(&h), &imported), "the import stays");
    // undo goes back to the sound from before the audition, not to the variation
    h.app.undo();
    h.frame(vec![]);
    assert!(super::presets::same_sound(&state(&h), &first), "the sound before the audition");
    // the other way round: an Evolve card selected (auditioned), then a preset previewed
    super::evolve::preview(&mut h.app, instance, &variation);
    h.app.synth_panel.evolve.selected = Some(0);
    pause(&mut h);
    let at = h.scroll_into_view("👤 My Bass", |h| h.node("👤 My Bass")).center();
    h.click_at(at, egui::PointerButton::Primary);
    assert_eq!(h.app.synth_panel.evolve.selected, None, "the card is no longer what plays: Use sound has nothing to keep");
    // a variation kept all the same (the morph pad's Freeze, say) ends the preset preview
    super::evolve::use_sound(&mut h.app, instance, &variation);
    h.frame(vec![]);
    assert!(h.app.synth_panel.audition.is_none(), "the preset preview ended");
    assert!(!h.drawn_texts().iter().any(|t| t == "Previewing a preset"));
    assert!(super::presets::same_sound(&state(&h), &variation), "the variation is kept");
    h.app.undo();
    h.frame(vec![]);
    assert!(super::presets::same_sound(&state(&h), &first), "undo goes back to the sound from before both auditions");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn undo_during_a_preview_steps_through_the_committed_sounds() {
    let mut h = Harness::new(None);
    let instance = h.app.project.channels[0].instrument.id;
    // three presets with sounds of their own
    let sound_of = |h: &Harness, name: &str, db: f32| {
        let path = put_user_preset(h, &format!("{name}.rawdawgpreset"), name);
        another_window_saves_into(&path, db);
        preset_sound(&path)
    };
    let (a, b, c) = (sound_of(&h, "Preset A", -1.0), sound_of(&h, "Preset B", -2.0), sound_of(&h, "Preset C", -3.0));
    rescan_presets(&mut h);
    let state = |h: &Harness| rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap()).unwrap();
    let linked = |h: &Harness| current_link(h).map(|l| l.name);
    load_user_preset(&mut h, "Preset A", None);
    load_user_preset(&mut h, "Preset B", None);
    // Preset C auditioned (one click), then Undo
    pause(&mut h);
    let at = h.scroll_into_view("👤 Preset C", |h| h.node("👤 Preset C")).center();
    h.click_at(at, egui::PointerButton::Primary);
    assert!(super::presets::same_sound(h.app.synth_mirrors[&instance].patch(), &c), "C plays");
    h.app.undo();
    h.frame(vec![]);
    assert!(h.app.synth_panel.audition.is_none(), "the preview ended: no Cancel can put B back later");
    assert!(!h.drawn_texts().iter().any(|t| t == "Previewing a preset"));
    assert_eq!(linked(&h).as_deref(), Some("Preset A"));
    assert!(super::presets::same_sound(&state(&h), &a) && super::presets::same_sound(h.app.synth_mirrors[&instance].patch(), &a), "A's sound with A's link");
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true), "nothing to save into A");
    // C auditioned again, then Redo: it brings back B (the sound the Load committed)
    pause(&mut h);
    let at = h.scroll_into_view("👤 Preset C", |h| h.node("👤 Preset C")).center();
    h.click_at(at, egui::PointerButton::Primary);
    h.app.redo();
    h.frame(vec![]);
    assert!(h.app.synth_panel.audition.is_none(), "the preview ended");
    assert_eq!(linked(&h).as_deref(), Some("Preset B"));
    assert!(super::presets::same_sound(&state(&h), &b), "B's sound with B's link");
    // an Evolve variation auditioned, then Undo: the same
    let mut variation = b.clone();
    variation.master_db -= 9.0;
    super::evolve::preview(&mut h.app, instance, &variation);
    h.app.synth_panel.evolve.selected = Some(0);
    h.app.undo();
    h.frame(vec![]);
    assert!(h.app.synth_panel.audition.is_none() && h.app.synth_panel.evolve.selected.is_none(), "the variation's preview ended");
    assert_eq!(linked(&h).as_deref(), Some("Preset A"));
    assert!(super::presets::same_sound(&state(&h), &a));
    super::evolve::cancel_preview(&mut h.app);
    h.frame(vec![]);
    assert!(super::presets::same_sound(&state(&h), &a), "Cancel has nothing to put back");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// Two user presets, `Preset A` and `Preset B`, with sounds of their own (output gains -1 and
/// -2 dB), listed; their sounds.
fn two_presets(h: &mut Harness) -> (rawdawg_synthesizer::Patch, rawdawg_synthesizer::Patch) {
    let sound_of = |h: &Harness, name: &str, db: f32| {
        let path = put_user_preset(h, &format!("{name}.rawdawgpreset"), name);
        another_window_saves_into(&path, db);
        preset_sound(&path)
    };
    let sounds = (sound_of(h, "Preset A", -1.0), sound_of(h, "Preset B", -2.0));
    rescan_presets(h);
    sounds
}

/// Click a 👤 preset once: it is auditioned.
fn audition_user_preset(h: &mut Harness, name: &str) {
    pause(h);
    let label = format!("👤 {name}");
    let at = h.scroll_into_view(&label, |h| h.node(&label)).center();
    h.click_at(at, egui::PointerButton::Primary);
}

#[test]
fn an_audition_is_never_saved_with_the_project() {
    let music = save_as_fixture("audition-not-saved");
    let mut h = Harness::new(None);
    let instance = h.app.project.channels[0].instrument.id;
    let (a, b) = two_presets(&mut h);
    load_user_preset(&mut h, "Preset A", None);
    h.app.save_project_as(music.join("Song"));
    // Preset B auditioned, then the project saved (Ctrl+S), saved as a copy, and autosaved
    audition_user_preset(&mut h, "Preset B");
    assert!(super::presets::same_sound(h.app.synth_mirrors[&instance].patch(), &b), "B plays and shows");
    let engine = h.app.engine_project();
    assert!(
        super::presets::same_sound(&rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&engine.channels[0].instrument.state).unwrap()).unwrap(), &b),
        "the engine plays B"
    );
    h.key(egui::Key::S, egui::Modifiers::CTRL);
    h.app.save_project_as(music.join("Copy"));
    let saved = |dir: &std::path::Path| {
        let p = rawdawg_project::persist::load_project_dir(dir).unwrap();
        let i = &p.channels[0].instrument;
        (rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&i.state).unwrap()).unwrap(), i.preset.as_ref().map(|l| l.name.clone()))
    };
    for dir in [music.join("Song.rawdawg"), music.join("Copy.rawdawg")] {
        let (sound, link) = saved(&dir);
        assert!(super::presets::same_sound(&sound, &a), "A's sound is saved, never the audition ({})", dir.display());
        assert_eq!(link.as_deref(), Some("Preset A"));
    }
    assert!(
        super::presets::same_sound(&rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap()).unwrap(), &a),
        "the document holds A"
    );
    // reopened: A with A's link, nothing to save into A
    discard_and_open(&mut h, &music.join("Copy.rawdawg"));
    assert!(h.app.synth_panel.audition.is_none(), "an audition belongs to the project it was started in");
    assert!(super::presets::same_sound(h.app.synth_mirrors[&instance].patch(), &a));
    assert_eq!(current_link(&h).map(|l| l.name).as_deref(), Some("Preset A"));
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true), "unchanged");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn an_auditioned_synth_cannot_be_edited_until_it_is_kept_or_cancelled() {
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    let mut h = Harness::new(None);
    let instance = h.app.project.channels[0].instrument.id;
    let (a, b) = two_presets(&mut h);
    load_user_preset(&mut h, "Preset A", None);
    // a controller mapped to the synth's cutoff
    let cutoff = rawdawg_synthesizer::params::FILTER_CUTOFF;
    h.app.arm_midi_learn(instance, cutoff);
    let cc = |value: f32| TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Control { cc: 74, value });
    assert!(h.app.handle_midi_control(&cc(0.3)), "learned");
    pause(&mut h);
    let at = h.scroll_into_view("👤 Preset B", |h| h.node("👤 Preset B")).center();
    assert!(h.app.handle_midi_control(&cc(0.4)), "moved");
    let before = h.app.synth_mirrors[&instance].param(rawdawg_types::ParamId(cutoff)).unwrap();
    assert!((before - 0.4).abs() < 1e-6);
    // the controller's change is not committed yet when Preset B is auditioned
    assert!(h.app.midi_dirty.contains_key(&instance));
    h.click_at(at, egui::PointerButton::Primary);
    h.frame(vec![]);
    let undo_steps = h.app.history.undo_len();
    // what a save meanwhile commits (controllers' changes) is never the audition
    h.app.commit_deferred_edits();
    let state = |h: &Harness| rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap()).unwrap();
    assert!(!super::presets::same_sound(&state(&h), &b), "the project never takes the audition");
    assert_eq!(rawdawg_synthesizer::Synth::new(state(&h)).param(rawdawg_types::ParamId(cutoff)), Some(before), "it has the controller's change");
    // its sound controls are held, the browser is not
    assert!(says(&mut h, super::synth_panel::HELD));
    for control in ["Reset to Init", "Randomize sound", "Save as preset…"] {
        assert_eq!(drawn_disabled(&mut h, control), Some(true), "{control} is held");
    }
    assert_eq!(drawn_disabled(&mut h, "Rescan"), Some(false));
    let heard = h.app.synth_mirrors[&instance].param(rawdawg_types::ParamId(cutoff)).unwrap();
    // the controller is ignored, not kept for later
    assert!(h.app.handle_midi_control(&cc(0.9)), "consumed");
    assert_eq!(h.app.synth_mirrors[&instance].param(rawdawg_types::ParamId(cutoff)), Some(heard), "the audition does not move");
    assert!(!h.app.midi_dirty.contains_key(&instance), "nothing waits to be committed");
    // Cancel: A as it was kept, and nothing is replayed onto it
    press(&mut h, "Cancel");
    h.app.commit_deferred_edits();
    h.frame(vec![]);
    assert!(h.app.synth_panel.audition.is_none());
    let kept = rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap()).unwrap();
    assert!(super::presets::same_sound(h.app.synth_mirrors[&instance].patch(), &kept), "the controls show the kept sound");
    assert!(!super::presets::same_sound(&kept, &b), "never B");
    assert_eq!(h.app.synth_mirrors[&instance].param(rawdawg_types::ParamId(cutoff)), Some(before), "A's cutoff, untouched");
    assert_eq!(h.app.history.undo_len(), undo_steps, "no step was made");
    assert_eq!(drawn_disabled(&mut h, "Reset to Init"), Some(false), "editable again");
    let _ = a;
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn an_audition_does_not_start_over_an_edit_waiting_to_be_kept() {
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    use rawdawg_ui::envelope::{Adsr, AdsrPoint, curve_rect, point_pos};
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let (_, b) = two_presets(&mut h);
    load_user_preset(&mut h, "Preset A", None);
    let link = current_link(&h);
    let state = |h: &Harness| rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap()).unwrap();
    let cutoff = rawdawg_types::ParamId(rawdawg_synthesizer::params::FILTER_CUTOFF);
    h.app.arm_midi_learn(instance, cutoff.0);
    let cc = |value: f32| TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Control { cc: 74, value });
    assert!(h.app.handle_midi_control(&cc(0.3)), "learned");
    pause(&mut h);
    let at = h.scroll_into_view("👤 Preset B", |h| h.node("👤 Preset B")).center();
    // another edit's drag holds the history (a clip dragged in the playlist): the controller's
    // change cannot be kept yet when Preset B is clicked
    h.app.history.begin_gesture(ANOTHER_EDIT).unwrap();
    assert!(h.app.handle_midi_control(&cc(0.4)), "moved");
    h.click_at(at, egui::PointerButton::Primary);
    assert!(h.app.synth_panel.audition.is_none(), "not previewed");
    assert!(h.app.status_line.starts_with("Not previewed: finish the edit first"), "{}", h.app.status_line);
    assert!(!super::presets::same_sound(h.app.synth_mirrors[&instance].patch(), &b), "the controls keep the instrument's sound");
    // the drag ends: the controller's change is kept, on A
    h.app.history.commit_gesture(ANOTHER_EDIT).unwrap();
    h.app.commit_deferred_edits();
    assert!(!super::presets::same_sound(&state(&h), &b), "the project never takes B");
    assert_eq!(rawdawg_synthesizer::Synth::new(state(&h)).param(cutoff), Some(0.4));
    assert_eq!(current_link(&h), link);
    // the synth's own drag (its envelope held) holds an audition of it too
    let rect = h.scroll_into_view("the envelope", |h| {
        h.frame(vec![]);
        h.ctx.read_response(super::synth_panel::envelope_id(instance)).map(|r| r.rect)
    });
    let env = state(&h).amp_env;
    let from = point_pos(curve_rect(rect), &Adsr { attack_s: env.attack_s, decay_s: env.decay_s, sustain: env.sustain, release_s: env.release_s }, AdsrPoint::Release);
    h.move_to(from);
    h.frame(vec![egui::Event::PointerButton { pos: from, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![egui::Event::PointerMoved(from + egui::vec2(40.0, 0.0))]);
    assert!(super::synth_panel::edit_in_progress(&h.app), "dragging");
    // (Preset B activated meanwhile, as an accessibility action can)
    super::presets::preview(&mut h.app, instance, &b, None);
    assert!(h.app.synth_panel.audition.is_none(), "not previewed during the drag");
    h.frame(vec![egui::Event::PointerButton { pos: from + egui::vec2(40.0, 0.0), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![]);
    assert!(!super::presets::same_sound(&state(&h), &b), "the drag kept A's sound, changed");
    assert!(state(&h).amp_env.release_s > env.release_s);
    // with nothing waiting, it starts
    audition_user_preset(&mut h, "Preset B");
    assert!(h.app.synth_panel.audition.is_some());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn the_morph_pad_installs_the_whole_morphed_sound_when_it_takes_over() {
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    // four compatible corners with the instrument's structure, and an Evolve card with a layer more
    let corners: [rawdawg_synthesizer::Patch; 4] = std::array::from_fn(|i| {
        let mut c = base.clone();
        c.master_db = -1.0 - i as f32;
        c
    });
    let mut card = base.clone();
    card.layers.push(rawdawg_synthesizer::patch::Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw));
    h.app.synth_panel.evolve.morph_corners = corners.map(Some);
    h.app.synth_panel.evolve.show_morph = true;
    h.app.synth_panel.evolve.match_levels = false;
    // what the engine's running processor holds
    let running = |h: &Harness| {
        let (p, _) = h.engine.as_ref().unwrap().plan().processor_of(instance).expect("the synth runs");
        rawdawg_synthesizer::Patch::from_json(&p.save_state()).unwrap()
    };
    assert!(super::evolve::preview(&mut h.app, instance, &card));
    h.frame(vec![]);
    h.frame(vec![]);
    assert_eq!(running(&h).layers.len(), card.layers.len(), "the card plays");
    // the pad is moved: the morph takes over from the card
    let freeze = h.scroll_into_view("Freeze as current sound", |h| h.node("Freeze as current sound"));
    let pad = egui::pos2(freeze.left() + 110.0, freeze.top() - 120.0);
    pause(&mut h);
    h.click_at(pad, egui::PointerButton::Primary);
    h.frame(vec![]);
    h.frame(vec![]);
    let m = h.app.synth_panel.evolve.morph_last.clone().expect("the pad played a morph");
    assert_eq!(m.layers.len(), base.layers.len());
    assert!(super::presets::same_sound(&running(&h), &m), "the engine runs the morphed sound, not the card's");
    // a further move reaches the running processor live
    h.click_at(pad + egui::vec2(60.0, 40.0), egui::PointerButton::Primary);
    h.frame(vec![]);
    h.frame(vec![]);
    let m2 = h.app.synth_panel.evolve.morph_last.clone().unwrap();
    assert!(!super::presets::same_sound(&m, &m2), "it moved");
    assert!((running(&h).master_db - m2.master_db).abs() < 1e-4, "live: {} vs {}", running(&h).master_db, m2.master_db);
    // Freeze keeps what was heard
    press(&mut h, "Freeze as current sound");
    h.frame(vec![]);
    let kept = rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap()).unwrap();
    assert!(super::presets::same_sound(&kept, &m2), "the morph heard is kept");
    assert!(h.app.synth_panel.audition.is_none());
}

#[test]
fn a_live_morph_plays_every_wavetable_frame_freeze_keeps() {
    use rawdawg_dsp::math::rms;
    use rawdawg_synthesizer::patch::Generator;
    let mut h = Harness::with_engine();
    let instance = h.app.project.channels[0].instrument.id;
    let pid = h.app.project.selected_pattern.unwrap();
    let ch = h.app.project.channels[0].id;
    let note = rawdawg_project::Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(3360),
        pitch: 48,
        velocity: 0.9,
        channel: 0,
    };
    h.app.apply(rawdawg_project::Command::AddNotes { pattern_id: pid, channel_id: ch, notes: vec![note] });
    h.app.editor_view = EditorView::Synth;
    // corners of two wavetable frames, played at Motion 100% (the second frame): silent in A, B and
    // C, a full sine in D (bottom-right). The first frames are all the same
    let sine: Vec<f32> = (0..rawdawg_dsp::wavetable::CYCLE_LEN).map(|i| (i as f32 / rawdawg_dsp::wavetable::CYCLE_LEN as f32 * std::f32::consts::TAU).sin()).collect();
    let base = h.app.synth_mirrors[&instance].patch().clone();
    let corner = |second: Vec<f32>| {
        let mut p = base.clone();
        p.layers.truncate(1);
        p.layers[0].generator = Generator::Wavetable { cycle: sine.clone(), remove_dc: true, frames: vec![sine.clone(), second], position: 1.0 };
        p
    };
    let silent = vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN];
    h.app.synth_panel.evolve.morph_corners = [Some(corner(silent.clone())), Some(corner(silent.clone())), Some(corner(silent)), Some(corner(sine.clone()))];
    h.app.synth_panel.evolve.show_morph = true;
    h.key(egui::Key::Space, egui::Modifiers::NONE);
    let freeze = h.scroll_into_view("Freeze as current sound", |h| h.node("Freeze as current sound"));
    let (top_left, bottom_right) = (egui::pos2(freeze.left() + 8.0, freeze.top() - 215.0), egui::pos2(freeze.left() + 212.0, freeze.top() - 14.0));
    // the first move (next to A) installs the morph: its second frame is all but silent
    pause(&mut h);
    h.click_at(top_left, egui::PointerButton::Primary);
    let near_a = rms(&h.listen_loop());
    // the next move (next to D) reaches the running synth live: the second frame turns into D's sine
    pause(&mut h);
    h.click_at(bottom_right, egui::PointerButton::Primary);
    let m = h.app.synth_panel.evolve.morph_last.clone().expect("the pad played a morph");
    assert!(matches!(&m.layers[0].generator, Generator::Wavetable { frames, .. } if frames.len() == 2));
    let live = rms(&h.listen_loop());
    assert!(live > near_a * 4.0 && live > 0.01, "the live move is heard: {near_a} → {live}");
    // Freeze keeps that sound: it plays as loud as it did live
    press(&mut h, "Freeze as current sound");
    h.frame(vec![]);
    let kept = rawdawg_synthesizer::Patch::from_json(&serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap()).unwrap();
    assert!(super::presets::same_sound(&kept, &m), "the morph heard is kept");
    let frozen = rms(&h.listen_loop());
    assert_level("the live morph against the frozen one", live, frozen);
    // additive corners (silent in A, B and C, a fundamental in D): partials cannot go live, so a
    // move publishes the whole morph
    let corner = |level: f32| {
        let mut p = base.clone();
        p.layers.truncate(1);
        let mut amplitudes = vec![0.0; 16];
        amplitudes[0] = level;
        p.layers[0].generator = Generator::Additive(rawdawg_synthesizer::patch::AdditiveSettings { amplitudes, ..Default::default() });
        p
    };
    h.app.synth_panel.evolve.morph_corners = [Some(corner(0.0)), Some(corner(0.0)), Some(corner(0.0)), Some(corner(1.0))];
    // (Freeze may have scrolled the panel: the pad is found again)
    let freeze = h.scroll_into_view("Freeze as current sound", |h| h.node("Freeze as current sound"));
    let (top_left, bottom_right) = (egui::pos2(freeze.left() + 8.0, freeze.top() - 215.0), egui::pos2(freeze.left() + 212.0, freeze.top() - 14.0));
    pause(&mut h);
    h.click_at(top_left, egui::PointerButton::Primary);
    let near_a = rms(&h.listen_loop());
    pause(&mut h);
    h.click_at(bottom_right, egui::PointerButton::Primary);
    let live = rms(&h.listen_loop());
    assert!(live > near_a * 4.0 && live > 0.01, "the move is heard: {near_a} → {live}");
    press(&mut h, "Freeze as current sound");
    h.frame(vec![]);
    assert_level("the additive morph against the frozen one", live, rms(&h.listen_loop()));
}

#[test]
fn a_live_morph_reaches_the_running_synth_and_cancel_rebuilds_it() {
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    // corners: A, and a gain-only edit of it (-12 dB) in B, C and D
    let a = h.app.synth_mirrors[&instance].patch().clone();
    let mut b = a.clone();
    b.master_db = a.master_db - 12.0;
    let corners = [a.clone(), b.clone(), b.clone(), b];
    let refs: [&rawdawg_synthesizer::Patch; 4] = std::array::from_fn(|i| &corners[i]);
    // the sound kept is exactly the morph at A's corner, so the pad's first audition there has
    // the kept sound's fingerprint
    let at_a = rawdawg_synthesizer::morph::morph(&refs, 0.0, 0.0).unwrap();
    super::synth_panel::commit_patch(&mut h.app, instance, at_a.clone());
    h.app.synth_panel.evolve.morph_corners = corners.map(Some);
    h.app.synth_panel.evolve.show_morph = true;
    h.frame(vec![]);
    let running = |h: &Harness| {
        let (p, _) = h.engine.as_ref().unwrap().plan().processor_of(instance).expect("the synth runs");
        rawdawg_synthesizer::Patch::from_json(&p.save_state()).unwrap()
    };
    let freeze = h.scroll_into_view("Freeze as current sound", |h| h.node("Freeze as current sound"));
    let (near_a, toward_d) = (egui::pos2(freeze.left() + 8.0, freeze.top() - 215.0), egui::pos2(freeze.left() + 200.0, freeze.top() - 30.0));
    // the pad dragged past A's corner: the first audition is exactly A's morph
    pause(&mut h);
    h.move_to(near_a);
    h.frame(vec![egui::Event::PointerButton { pos: near_a, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![egui::Event::PointerMoved(near_a - egui::vec2(60.0, 60.0))]);
    h.frame(vec![egui::Event::PointerButton { pos: near_a - egui::vec2(60.0, 60.0), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![]);
    assert_eq!(h.app.synth_panel.evolve.morph_xy, (0.0, 0.0));
    let kept = h.app.project.channels[0].instrument.state.clone();
    assert_eq!(
        h.app.live_fingerprints.get(&instance),
        Some(&rawdawg_audio_engine::fingerprint_state(rawdawg_synthesizer::TYPE_ID, &kept)),
        "the audition has the kept sound's fingerprint (what makes a carry-over possible)"
    );
    // a live move toward D turns the running synth down
    pause(&mut h);
    h.click_at(toward_d, egui::PointerButton::Primary);
    h.frame(vec![]);
    h.frame(vec![]);
    let moved = h.app.synth_panel.evolve.morph_last.clone().unwrap();
    assert!(moved.master_db < a.master_db - 6.0);
    assert!((running(&h).master_db - moved.master_db).abs() < 1e-3, "live: {} vs {}", running(&h).master_db, moved.master_db);
    // Cancel: the synth plays the kept sound again, not the morphed one carried over
    super::evolve::cancel_preview(&mut h.app);
    h.frame(vec![]);
    h.frame(vec![]);
    assert!((running(&h).master_db - at_a.master_db).abs() < 1e-3, "after Cancel: {} vs kept {}", running(&h).master_db, at_a.master_db);
    // a live move while the engine's command queue is full: its change is sent again until the
    // synth has it
    pause(&mut h);
    h.click_at(near_a, egui::PointerButton::Primary);
    h.frame(vec![]);
    h.frame(vec![]);
    h.audio_held = true;
    if let AudioState::Running(sys) = &mut h.app.audio {
        while sys.handle.send(rawdawg_audio_engine::EngineCommand::SeekTick(0)).is_ok() {}
    }
    pause(&mut h);
    h.click_at(toward_d, egui::PointerButton::Primary);
    h.frame(vec![]);
    let target = h.app.synth_panel.evolve.morph_last.clone().unwrap().master_db;
    assert!((running(&h).master_db - target).abs() > 1.0, "not delivered yet");
    h.audio_held = false;
    for _ in 0..30 {
        h.frame(vec![]);
    }
    assert!((running(&h).master_db - target).abs() < 1e-3, "delivered once the engine took commands again: {} vs {target}", running(&h).master_db);
}

/// The engine plays the first channel's pattern with one held note (the pattern loops).
fn play_a_held_note(h: &mut Harness) {
    let pid = h.app.project.selected_pattern.unwrap();
    let ch = h.app.project.channels[0].id;
    let note = rawdawg_project::Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(3360),
        pitch: 48,
        velocity: 0.9,
        channel: 0,
    };
    h.app.apply(rawdawg_project::Command::AddNotes { pattern_id: pid, channel_id: ch, notes: vec![note] });
    h.key(egui::Key::Space, egui::Modifiers::NONE);
}

/// A sine cycle, and the synth `base` with one layer: a wavetable of `frames` at Motion `position`.
fn sine_cycle() -> Vec<f32> {
    let n = rawdawg_dsp::wavetable::CYCLE_LEN;
    (0..n).map(|i| (i as f32 / n as f32 * std::f32::consts::TAU).sin()).collect()
}

fn wavetable_sound(base: &rawdawg_synthesizer::Patch, frames: Vec<Vec<f32>>, position: f32) -> rawdawg_synthesizer::Patch {
    let mut p = base.clone();
    p.layers.truncate(1);
    let cycle = frames.first().cloned().unwrap_or_default();
    let frames = if frames.len() > 1 { frames } else { vec![] };
    p.layers[0].generator = rawdawg_synthesizer::patch::Generator::Wavetable { cycle, remove_dc: true, frames, position };
    p
}

#[test]
fn a_table_left_waiting_never_reaches_an_audition() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    let silent = vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN];
    // the kept sound: a one-frame wavetable; a user preset whose wavetable is silent
    super::synth_panel::commit_patch(&mut h.app, instance, wavetable_sound(&base, vec![sine_cycle()], 0.0));
    let dir = user_preset_dir(&h);
    std::fs::create_dir_all(&dir).unwrap();
    let quiet = wavetable_sound(&base, vec![silent], 0.0);
    rawdawg_project::preset::write_preset(&dir.join("Quiet.rawdawgpreset"), &rawdawg_project::preset::PresetManifest::new_synth("Quiet", &quiet, &["pad".to_owned()]), &[])
        .unwrap();
    rescan_presets(&mut h);
    play_a_held_note(&mut h);
    assert!(rms(&h.listen_loop()) > 0.01, "the kept sound plays");
    // the audio thread falls behind: the synth's table queue fills, and a brush's table waits
    h.audio_held = true;
    let table = h.app.synth_panel.waveform_builder().build(&sine_cycle(), true);
    while h.app.table_senders.get_mut(&instance).unwrap().send(0, 0, Box::new(table.clone())).is_ok() {}
    let square: Vec<f32> = sine_cycle().iter().map(|s| s.signum()).collect();
    super::waveform::apply_cycle_live(&mut h.app, instance, 0, &square);
    // Quiet is auditioned before that table could be sent
    audition_user_preset(&mut h, "Quiet");
    assert!(h.app.synth_panel.audition.is_some());
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    let heard = rms(&h.listen_loop());
    assert!(heard < 1e-3, "the audition is Quiet's silent wavetable, not the waiting brush table: {heard}");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_waveform_edit_left_waiting_plays_once_an_audition_of_the_same_sound_starts() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    // the kept sound: a silent one-frame wavetable
    super::synth_panel::commit_patch(&mut h.app, instance, wavetable_sound(&base, vec![vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN]], 0.0));
    play_a_held_note(&mut h);
    assert!(rms(&h.listen_loop()) < 1e-3, "silent");
    // a brush stroke turns it into a sine while the synth's table queue is full: committed (the
    // commit records that the synth holds it), its table still waiting
    h.audio_held = true;
    // (filled with silent tables: only the stroke's own table carries the sine)
    let table = h.app.synth_panel.waveform_builder().build(&vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN], true);
    while h.app.table_senders.get_mut(&instance).unwrap().send(0, 0, Box::new(table.clone())).is_ok() {}
    let before = h.app.synth_mirrors[&instance].save_state();
    super::waveform::apply_cycle_live(&mut h.app, instance, 0, &sine_cycle());
    super::waveform::commit_stroke(&mut h.app, instance, &before);
    let edited = h.app.synth_mirrors[&instance].patch().clone();
    let kept = h.app.project.channels[0].instrument.state.clone();
    let committed = rawdawg_audio_engine::fingerprint_state(rawdawg_synthesizer::TYPE_ID, &kept);
    assert_eq!(h.app.live_fingerprints.get(&instance), Some(&committed), "recorded as held by the synth (which never got it)");
    // an audition of that very sound. (A stroke's commit writes its state as the synth saves it,
    // an audition as the patch serializes: their numbers print differently, so the two never share
    // a fingerprint by themselves. The case where they do, which a carry-over needs, is set up
    // here: the synth recorded as holding exactly what the audition plays.)
    let overlay = rawdawg_audio_engine::fingerprint_state(rawdawg_synthesizer::TYPE_ID, &serde_json::to_value(&edited).unwrap());
    h.app.live_fingerprints.insert(instance, overlay);
    assert!(super::synth_panel::start_audition(&mut h.app, instance, edited, super::synth_panel::AuditionSource::Evolve));
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    assert!(rms(&h.listen_loop()) > 0.01, "the audition plays the edited sine, not the synth that missed it");
    super::evolve::cancel_preview(&mut h.app);
    h.frame(vec![]);
    assert!(rms(&h.listen_loop()) > 0.01, "and so does the kept sound after Cancel");
}

#[test]
fn the_morph_pad_installs_its_sound_whole_on_a_synth_that_missed_an_edit() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    super::synth_panel::commit_patch(&mut h.app, instance, wavetable_sound(&base, vec![vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN]], 0.0));
    play_a_held_note(&mut h);
    assert!(rms(&h.listen_loop()) < 1e-3, "silent");
    // a stroke turns the wave into a sine while the table queue is full (filled with silence)
    h.audio_held = true;
    let table = h.app.synth_panel.waveform_builder().build(&vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN], true);
    while h.app.table_senders.get_mut(&instance).unwrap().send(0, 0, Box::new(table.clone())).is_ok() {}
    let before = h.app.synth_mirrors[&instance].save_state();
    super::waveform::apply_cycle_live(&mut h.app, instance, 0, &sine_cycle());
    super::waveform::commit_stroke(&mut h.app, instance, &before);
    // morph corners with that very wave: the pad's first move changes no frame of it
    let edited = h.app.synth_mirrors[&instance].patch().clone();
    h.app.synth_panel.evolve.morph_corners = [Some(edited.clone()), Some(edited.clone()), Some(edited.clone()), Some(edited)];
    h.app.synth_panel.evolve.show_morph = true;
    let freeze = h.scroll_into_view("Freeze as current sound", |h| h.node("Freeze as current sound"));
    // dragged past A's corner: exactly A's wave (a blend inside the pad differs in the last bits)
    let near_a = egui::pos2(freeze.left() + 8.0, freeze.top() - 215.0);
    pause(&mut h);
    h.move_to(near_a);
    h.frame(vec![egui::Event::PointerButton { pos: near_a, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![egui::Event::PointerMoved(near_a - egui::vec2(60.0, 60.0))]);
    h.frame(vec![egui::Event::PointerButton { pos: near_a - egui::vec2(60.0, 60.0), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
    assert_eq!(h.app.synth_panel.evolve.morph_xy, (0.0, 0.0));
    assert!(h.app.synth_panel.audition.is_some(), "the pad plays");
    // the brush's waiting table was dropped as the audition started: the synth, which never got
    // it, is built anew with the morph (nothing to send live would have left it silent)
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    assert!(rms(&h.listen_loop()) > 0.01, "the morph (the sine) is heard");
}

#[test]
fn a_held_note_sounds_on_through_a_morph_move_of_several_frames() {
    use rawdawg_types::events::{EventSource, TimedEvent};
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let channel = h.app.project.channels[0].id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    // two frames at Motion 100%: a sine in A's second frame, a square in the other corners'
    let square: Vec<f32> = sine_cycle().iter().map(|s| s.signum() * 0.7).collect();
    let corner = |second: Vec<f32>| Some(wavetable_sound(&base, vec![sine_cycle(), second], 1.0));
    h.app.synth_panel.evolve.morph_corners = [corner(sine_cycle()), corner(square.clone()), corner(square.clone()), corner(square)];
    h.app.synth_panel.evolve.show_morph = true;
    // the kept sound has the corners' structure (it is A's)
    super::synth_panel::commit_patch(&mut h.app, instance, wavetable_sound(&base, vec![sine_cycle(), sine_cycle()], 1.0));
    h.frame(vec![]);
    let freeze = h.scroll_into_view("Freeze as current sound", |h| h.node("Freeze as current sound"));
    let (near_a, near_d) = (egui::pos2(freeze.left() + 8.0, freeze.top() - 215.0), egui::pos2(freeze.left() + 212.0, freeze.top() - 14.0));
    // a key held on the on-screen keyboard
    h.app.send(rawdawg_audio_engine::EngineCommand::Live { channel, event: TimedEvent::note_on(0, EventSource::Mouse, 0, 1, 60, 0.9) });
    let block_rms = |audio: &[f32]| audio.chunks(2 * BLOCK).map(rawdawg_dsp::math::rms).collect::<Vec<f32>>();
    let held = block_rms(&h.play_blocks(80));
    let level = held[40..].iter().copied().fold(f32::MAX, f32::min);
    assert!(level > 0.01, "the note sounds: {level}");
    // the pad's first move (it starts the audition), then a move toward D that changes the
    // second frame, then Freeze: the note sounds on through each, without a new Note On
    for (what, click) in [("the first move", Some(near_a)), ("a move toward D", Some(near_d)), ("Freeze", None)] {
        pause(&mut h);
        h.audio_held = true;
        match click {
            Some(at) => h.click_at(at, egui::PointerButton::Primary),
            None => press(&mut h, "Freeze as current sound"),
        }
        h.audio_held = false;
        let through = block_rms(&h.play_blocks(80));
        let quietest = through.iter().copied().fold(f32::MAX, f32::min);
        assert!(quietest > level * 0.3, "the note sounds on through {what}: quietest block {quietest} (held at {level})");
    }
    assert!(h.app.synth_panel.audition.is_none(), "kept by Freeze");
}

#[test]
fn a_morph_move_on_a_frame_motion_is_not_on_stays_silent() {
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    let silent = vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN];
    // two frames at Motion 0%: the first silent in every corner, the second a sine in A only
    let corner = |second: Vec<f32>| Some(wavetable_sound(&base, vec![silent.clone(), second], 0.0));
    h.app.synth_panel.evolve.morph_corners = [corner(sine_cycle()), corner(silent.clone()), corner(silent.clone()), corner(silent.clone())];
    h.app.synth_panel.evolve.show_morph = true;
    play_a_held_note(&mut h);
    let freeze = h.scroll_into_view("Freeze as current sound", |h| h.node("Freeze as current sound"));
    let (near_a, near_d) = (egui::pos2(freeze.left() + 8.0, freeze.top() - 215.0), egui::pos2(freeze.left() + 212.0, freeze.top() - 14.0));
    pause(&mut h);
    h.click_at(near_a, egui::PointerButton::Primary);
    let _ = h.listen_loop();
    // a move that changes only the second frame: Motion plays the first, silent, before and after
    h.audio_held = true;
    pause(&mut h);
    h.click_at(near_d, egui::PointerButton::Primary);
    h.audio_held = false;
    let during = h.play_blocks(60);
    let peak = during.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!(peak < 1e-3, "silent through the change itself: peak {peak}");
}

#[test]
fn a_save_as_and_a_preset_question_answered_in_one_frame_do_not_close_the_window() {
    let music = save_as_fixture("same-frame-close");
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    h.app.save_project_as(music.join("Current"));
    change_sound(&mut h);
    // another window changes the preset: this save will end in a question
    another_window_saves_into(&path, -20.0);
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press(&mut h, "Save preset");
    press(&mut h, "Replace");
    open_save_as_from_the_menu(&mut h);
    let release = gated_saves(&mut h);
    start_saving(&mut h, "Song");
    h.take_commands(egui::ViewportId::ROOT);
    h.request_close();
    assert!(h.app.files.close_after_save && h.app.synth_panel.presets.close_after_save, "both saves hold the close");
    // both saves finish between two frames: the preset's answer is in its channel and the Save
    // As worker is done before the next frame starts
    drop(other_window);
    release.send(()).unwrap();
    let pending = h.app.synth_panel.presets.save.as_mut().unwrap();
    let answer = pending.rx.recv().unwrap();
    assert!(matches!(answer, super::presets::SaveOutcome::Changed { .. }));
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(answer).unwrap();
    pending.rx = rx;
    let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !h.app.files.save_job.as_ref().is_some_and(|j| j.worker_ended()) {
        assert!(std::time::Instant::now() < until, "the Save As never finished");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    // one frame takes both answers: no Close goes out, the question stays
    h.frame(vec![]);
    assert!(h.app.files.save_job.is_none() && h.app.synth_panel.presets.save.is_none(), "both answered in that frame");
    for _ in 0..5 {
        h.frame(vec![]);
    }
    assert!(music.join("Song.rawdawg/project.json").is_file());
    assert!(!h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::Close), "not closed");
    assert!(!h.app.files.closing);
    assert!(says(&mut h, "👤 My Bass was changed elsewhere since you loaded it"), "the question is there to answer");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_preset_question_takes_back_a_close_that_also_waited_for_a_project_save_as() {
    let music = save_as_fixture("preset-question-close");
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    h.app.save_project_as(music.join("Current"));
    change_sound(&mut h);
    // another window changes the preset: this save will end in a question
    another_window_saves_into(&path, -20.0);
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press(&mut h, "Save preset");
    press(&mut h, "Replace");
    open_save_as_from_the_menu(&mut h);
    let release = gated_saves(&mut h);
    start_saving(&mut h, "Song");
    // closing waits for both saves
    h.take_commands(egui::ViewportId::ROOT);
    h.request_close();
    assert!(h.app.files.close_after_save && h.app.synth_panel.presets.close_after_save, "both saves hold the close");
    // the preset answers first, with a question
    drop(other_window);
    settle_presets(&mut h);
    assert!(h.app.status_line.starts_with("Not closed: the preset was not saved"), "{}", h.app.status_line);
    assert!(!h.app.files.close_after_save, "the Save As no longer closes the window");
    // the Save As finishes last: the window stays, with the question
    release.send(()).unwrap();
    h.settle_workers();
    h.frame(vec![]);
    assert!(music.join("Song.rawdawg/project.json").is_file());
    assert!(!h.app.files.closing && !h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::Close), "not closed");
    assert!(says(&mut h, "👤 My Bass was changed elsewhere since you loaded it"), "the question is still there");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// A project saved as `Original`, then saved again as `Copy` (open now): the same instrument, with
/// the same link to `My Bass`, in both. The copy's sound changed; the preset file, and its folder
/// held by "another window" (dropping the guard lets the copy's save through).
fn a_copy_of_a_project_with_a_loaded_preset(h: &mut Harness, music: &std::path::Path) -> (PathBuf, std::fs::File) {
    let path = put_user_preset(h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(h);
    load_user_preset(h, "My Bass", None);
    h.app.save_project_as(music.join("Original"));
    h.app.save_project_as(music.join("Copy"));
    assert_eq!(h.app.project_path.as_deref(), Some(music.join("Copy.rawdawg").as_path()));
    change_sound(h);
    (path, rawdawg_project::preset::lock_preset_dir(&user_preset_dir(h)).unwrap())
}

/// Give up the open project's changes and open `dir` (as Discard, then File › Open, do).
fn discard_and_open(h: &mut Harness, dir: &std::path::Path) {
    h.app.history.mark_saved();
    assert!(h.app.open_project_checked(dir.to_path_buf()));
    h.frame(vec![]);
}

#[test]
fn a_preset_save_from_another_project_leaves_the_project_open_now_alone() {
    let music = save_as_fixture("preset-save-other-session");
    let mut h = Harness::new(None);
    let (path, other_window) = a_copy_of_a_project_with_a_loaded_preset(&mut h, &music);
    let ours = h.app.synth_mirrors[&h.app.project.channels[0].instrument.id].patch().clone();
    let link = current_link(&h).unwrap();
    press(&mut h, "Save preset");
    press(&mut h, "Replace");
    assert!(h.app.synth_panel.presets.save.is_some(), "waiting for the folder");
    // the original is opened meanwhile: the same instrument, with the same link
    discard_and_open(&mut h, &music.join("Original.rawdawg"));
    assert_eq!(current_link(&h), Some(link.clone()));
    drop(other_window);
    settle_presets(&mut h);
    assert!(super::presets::same_sound(&preset_sound(&path), &ours), "the copy's sound is written all the same");
    assert!(h.app.status_line.starts_with("Saved your changes into 👤 My Bass (another project is open now"), "{}", h.app.status_line);
    // the original's sound still comes from the revision it was loaded from
    h.frame(vec![]);
    assert_eq!(current_link(&h), Some(link), "the link is the original's own");
    assert!(!h.app.history.is_dirty(), "the original is unchanged");
    // so its next Save preset asks before replacing what the copy wrote
    change_sound(&mut h);
    save_into_loaded_preset(&mut h);
    assert!(h.app.status_line.contains("was changed elsewhere since you loaded it"), "{}", h.app.status_line);
    assert!(super::presets::same_sound(&preset_sound(&path), &ours), "nothing was written over it");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_save_as_preset_from_another_project_links_nothing_in_the_project_open_now() {
    let music = save_as_fixture("preset-save-as-other-session");
    let mut h = Harness::new(None);
    let (_, other_window) = a_copy_of_a_project_with_a_loaded_preset(&mut h, &music);
    let link = current_link(&h).unwrap();
    press_preset_save(&mut h, "Copy Pad");
    assert!(h.app.synth_panel.presets.save.is_some(), "waiting for the folder");
    discard_and_open(&mut h, &music.join("Original.rawdawg"));
    drop(other_window);
    settle_presets(&mut h);
    h.frame(vec![]);
    assert!(user_preset_dir(&h).join("Copy Pad.rawdawgpreset").exists(), "the new preset is written");
    assert_eq!(current_link(&h), Some(link), "the original keeps its link");
    assert!(!h.app.history.is_dirty() && !h.app.history.can_undo(), "and has no new step");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_question_row_from_another_project_is_not_shown() {
    let music = save_as_fixture("preset-row-other-session");
    let mut h = Harness::new(None);
    let (_, other_window) = a_copy_of_a_project_with_a_loaded_preset(&mut h, &music);
    drop(other_window);
    press(&mut h, "Save preset");
    assert!(says(&mut h, "Replace the sound saved in 👤 My Bass"));
    discard_and_open(&mut h, &music.join("Original.rawdawg"));
    assert!(!says(&mut h, "Replace the sound saved in"), "the copy's question is not the original's");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_preset_save_that_finishes_during_a_project_save_as_leaves_the_project_unsaved() {
    let music = save_as_fixture("preset-save-during-save-as");
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    // saved once, so Save As starts in its folder
    h.app.save_project_as(music.join("Current"));
    change_sound(&mut h);
    let loaded = current_link(&h).unwrap().revision;
    // the preset save waits on the folder, the project Save As on its gate
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press(&mut h, "Save preset");
    press(&mut h, "Replace");
    open_save_as_from_the_menu(&mut h);
    let release = gated_saves(&mut h);
    start_saving(&mut h, "Song");
    assert!(h.app.files.save_job.is_some() && h.app.history.is_held(), "the project is held as Save As found it");
    // the preset is written first: the project, held, keeps its link meanwhile
    drop(other_window);
    settle_presets(&mut h);
    let written = rawdawg_project::preset::read_preset(&path).unwrap().revision;
    assert_ne!(written, loaded);
    assert_eq!(current_link(&h).map(|l| l.revision), Some(loaded.clone()), "nothing changes in a held project");
    // rawDAWg is asked to close: it waits for the Save As
    h.request_close();
    assert!(h.app.files.close_after_save);
    // the Save As then writes the project as it was held (with the old revision)
    release.send(()).unwrap();
    h.settle_workers();
    let song = music.join("Song.rawdawg");
    let on_disk = |song: &std::path::Path| rawdawg_project::persist::load_project_dir(song).unwrap().channels[0].instrument.preset.clone().map(|l| l.revision);
    assert_eq!(on_disk(&song), Some(loaded), "the copy saved has the link as it was held");
    assert_eq!(current_link(&h).map(|l| l.revision), Some(written.clone()), "the link moves on once the project is let go");
    assert!(h.app.history.is_dirty(), "which the saved project does not have yet: unsaved");
    // so the close that waited asks about it instead of closing
    assert!(!h.app.files.closing && h.app.files.close_prompt, "asked, not closed");
    assert!(says(&mut h, "Changes came in while saving"));
    h.app.keep_open();
    h.app.save_project_checked();
    assert!(!h.app.history.is_dirty());
    assert_eq!(on_disk(&song), Some(written), "saved now");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_close_that_waited_for_save_preset_asks_about_the_project_it_left_unsaved() {
    let music = save_as_fixture("preset-save-close");
    let mut h = Harness::new(None);
    put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    change_sound(&mut h);
    h.app.save_project_as(music.join("Song"));
    assert!(!h.app.history.is_dirty(), "the project is saved");
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press(&mut h, "Save preset");
    press(&mut h, "Replace");
    h.take_commands(egui::ViewportId::ROOT);
    h.request_close();
    assert!(h.app.synth_panel.presets.close_after_save, "the close waits for the preset");
    drop(other_window);
    settle_presets(&mut h);
    // the preset is written and the link advanced: the project has a change to save
    assert!(h.app.history.is_dirty());
    assert!(h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::Close), "the close goes on");
    // the window system brings the close back: it asks about the project first
    h.request_close();
    assert!(h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose), "not closed");
    assert!(h.app.files.close_prompt, "the unsaved-changes question");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn the_sound_cache_keeps_a_print_per_revision_not_the_sound() {
    let mut h = Harness::new(None);
    let instance = h.app.project.channels[0].instrument.id;
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    for _ in 0..3 {
        change_sound(&mut h);
        save_into_loaded_preset(&mut h);
    }
    let st = &h.app.synth_panel.presets;
    let revision = rawdawg_project::preset::read_preset(&path).unwrap().revision;
    assert_eq!(st.prints.len(), 4, "the loaded revision and three saved ones");
    let print: &super::presets::SoundPrint = &st.prints[&revision];
    assert_eq!(Some(*print), super::presets::sound_print(h.app.synth_mirrors[&instance].patch()), "the saved sound's print");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn rescanning_after_another_window_saved_keeps_an_untouched_sound_clean() {
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true));
    let theirs = another_window_saves_into(&path, -20.0);
    rescan_presets(&mut h);
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true), "no change was made here");
    assert!(h.drawn_texts().iter().any(|t| t == "Current: 👤 My Bass"), "{:?}", h.drawn_texts());
    // an edit is a change, and the save asks about the other window's version
    change_sound(&mut h);
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(false));
    save_into_loaded_preset(&mut h);
    assert!(says(&mut h, "👤 My Bass was changed elsewhere since you loaded it"));
    assert_eq!(std::fs::read(&path).unwrap(), theirs);
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_hostile_preset_link_never_reaches_outside_the_library() {
    use super::presets::{SaveOutcome, SaveTicket, save_into};
    let root = std::env::temp_dir().join(format!("rawdawg-test-preset-hostile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (library, outside) = (root.join("presets"), root.join("outside"));
    std::fs::create_dir_all(&library).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    // a preset outside the library carries the id a project's link names
    let patch = rawdawg_synthesizer::presets::factory_presets()[3].patch.clone();
    let m = rawdawg_project::preset::PresetManifest::new_synth("Target", &patch, &[]);
    let target = outside.join("Target.rawdawgpreset");
    rawdawg_project::preset::write_preset(&target, &m, &[]).unwrap();
    let bytes = std::fs::read(&target).unwrap();
    let revision = rawdawg_project::preset::manifest_revision(&m).unwrap();
    let mut louder = patch.clone();
    louder.master_db = 0.0;
    let absolute = target.display().to_string();
    for file in ["../outside/Target.rawdawgpreset", "Target.rawdawgpreset", absolute.as_str()] {
        let link = rawdawg_project::PresetRef { preset_id: m.preset_id, name: "Target".into(), file: file.into(), revision: String::new() };
        assert_eq!(save_into(&library, &link, &revision, &louder, &SaveTicket::default(), || {}), SaveOutcome::Gone, "{file}");
    }
    assert_eq!(std::fs::read(&target).unwrap(), bytes, "the file outside is untouched");
    let created = std::fs::read_dir(&library).unwrap().filter_map(|e| e.ok()).filter(|e| e.path().extension().is_some_and(|x| x == "rawdawgpreset")).count();
    assert_eq!(created, 0, "nothing is created");
    // in the window: such a link is not offered for saving
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    h.app.project.channels[0].instrument.preset =
        Some(rawdawg_project::PresetRef { preset_id: m.preset_id, name: "Target".into(), file: "../outside/Target.rawdawgpreset".into(), revision: String::new() });
    h.frame(vec![]);
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn save_preset_keeps_the_presets_embedded_assets() {
    use super::presets::{SaveOutcome, SaveTicket, save_into};
    use rawdawg_project::preset::{PresetAssetRef, sha256_hex};
    let dir = std::env::temp_dir().join(format!("rawdawg-test-preset-into-assets-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let patch = rawdawg_synthesizer::presets::factory_presets()[3].patch.clone();
    let data = b"a single cycle".to_vec();
    let asset = format!("{}.bin", sha256_hex(&data));
    let mut m = rawdawg_project::preset::PresetManifest::new_synth("Pad", &patch, &["pad".to_owned(), "warm".to_owned()]);
    m.author = "Me".into();
    m.description = "Slow and round".into();
    m.assets.push(PresetAssetRef { name: asset.clone(), sha256: sha256_hex(&data), bytes: data.len() as u64 });
    let path = dir.join("Pad.rawdawgpreset");
    rawdawg_project::preset::write_preset(&path, &m, &[(asset.clone(), data.clone())]).unwrap();
    let link = rawdawg_project::PresetRef { preset_id: m.preset_id, name: "Pad".into(), file: "Pad.rawdawgpreset".into(), revision: String::new() };
    let mut louder = patch.clone();
    louder.master_db = -1.0;
    let revision = rawdawg_project::preset::manifest_revision(&m).unwrap();
    let SaveOutcome::Saved(saved) = save_into(&dir, &link, &revision, &louder, &SaveTicket::default(), || {}) else { panic!("not saved") };
    let back = rawdawg_project::preset::read_preset(&path).unwrap();
    assert_eq!(back.assets, vec![(asset, data)], "the embedded asset is carried over");
    let kept = |m: &rawdawg_project::preset::PresetManifest| (m.preset_id, m.name.clone(), m.tags.clone(), m.author.clone(), m.description.clone(), m.assets.clone());
    assert_eq!(kept(&back.manifest), kept(&m));
    assert_eq!(back.revision, saved.revision);
    assert_eq!(preset_sound(&path).master_db, -1.0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn closing_waits_for_a_save_into_a_preset() {
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    let ours = change_sound(&mut h);
    h.app.history.mark_saved();
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press(&mut h, "Save preset");
    press(&mut h, "Replace");
    h.take_commands(egui::ViewportId::ROOT);
    h.request_close();
    h.frame(vec![]);
    assert!(h.root_commands().contains(&egui::ViewportCommand::CancelClose), "{:?}", h.root_commands());
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "{:?}", h.root_commands());
    assert!(h.drawn_texts().iter().any(|t| t == "rawDAWg closes as soon as the preset “My Bass” is saved."));
    drop(other_window);
    settle_presets(&mut h);
    assert!(super::presets::same_sound(&preset_sound(&path), &ours), "the preset was written");
    let held = h.root_commands().iter().position(|c| *c == egui::ViewportCommand::CancelClose).unwrap();
    assert!(h.root_commands()[held..].contains(&egui::ViewportCommand::Close), "then the window closes: {:?}", h.root_commands());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_save_into_a_preset_that_ends_in_a_question_keeps_the_window() {
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    change_sound(&mut h);
    h.app.history.mark_saved();
    // another window holds the folder while it saves into the same preset
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    let theirs = another_window_saves_into(&path, -20.0);
    press(&mut h, "Save preset");
    press(&mut h, "Replace");
    h.take_commands(egui::ViewportId::ROOT);
    h.request_close();
    h.frame(vec![]);
    drop(other_window);
    settle_presets(&mut h);
    assert!(!h.root_commands().contains(&egui::ViewportCommand::Close), "the window stays for the question: {:?}", h.root_commands());
    assert!(h.app.status_line.starts_with("Not closed: the preset was not saved (👤 My Bass was changed elsewhere"), "{}", h.app.status_line);
    assert!(says(&mut h, "👤 My Bass was changed elsewhere since you loaded it"));
    assert_eq!(std::fs::read(&path).unwrap(), theirs);
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn save_as_preset_links_the_new_preset_and_undo_takes_it_back() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    save_preset_as(&mut h, "Fresh Pad");
    h.frame(vec![]);
    let file = user_preset_dir(&h).join("Fresh Pad.rawdawgpreset");
    let written = rawdawg_project::preset::read_preset(&file).unwrap();
    assert_eq!(
        current_link(&h),
        Some(rawdawg_project::PresetRef { preset_id: written.manifest.preset_id, name: "Fresh Pad".into(), file: "Fresh Pad.rawdawgpreset".into(), revision: written.revision })
    );
    assert_eq!(h.app.history.undo_label(), Some("Current preset"));
    // the instrument's sound keeps its own name: only the name differs from the file's sound
    assert_eq!(drawn_disabled(&mut h, "Save preset"), Some(true), "just saved: no changes");
    let ours = change_sound(&mut h);
    save_into_loaded_preset(&mut h);
    assert_eq!(h.app.status_line, "Saved your changes into 👤 Fresh Pad");
    assert!(super::presets::same_sound(&preset_sound(&file), &ours));
    // undo the edit, then the link: the file stays
    h.app.undo();
    h.app.undo();
    assert_eq!(current_link(&h), None);
    assert!(file.exists());
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_save_as_answer_during_a_slider_drag_links_after_the_drag() {
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    // the save waits on the folder (held by "another window") until the drag has begun
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    press_preset_save(&mut h, "Dragged Pad");
    // a slider is being dragged as the answer arrives: the project takes no edit meanwhile
    h.app.history.begin_gesture(ANOTHER_EDIT).unwrap();
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Dragged Pad.rawdawgpreset").exists());
    assert_eq!(current_link(&h), None, "not while the drag goes on");
    h.app.history.commit_gesture(ANOTHER_EDIT).unwrap();
    h.frame(vec![]);
    assert_eq!(current_link(&h).map(|l| l.name), Some("Dragged Pad".to_owned()), "linked right after it");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_reopened_project_still_offers_save_preset() {
    let mut h = Harness::new(None);
    let path = put_user_preset(&h, "My Bass.rawdawgpreset", "My Bass");
    rescan_presets(&mut h);
    load_user_preset(&mut h, "My Bass", None);
    let root = std::env::temp_dir().join(format!("rawdawg-test-preset-link-reopen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let song = root.join("Song.rawdawg");
    rawdawg_project::save_project_dir(&song, &h.app.project).unwrap();
    // another session opens the project, with the same preset folder
    let mut later = Harness::new(Some(song.to_str().unwrap()));
    later.app.synth_panel.presets.dir = Some(user_preset_dir(&h));
    rescan_presets(&mut later);
    assert_eq!(current_link(&later), current_link(&h), "the link was saved with the project");
    assert_eq!(drawn_disabled(&mut later, "Save preset"), Some(true), "unchanged");
    let ours = change_sound(&mut later);
    save_into_loaded_preset(&mut later);
    assert_eq!(later.app.status_line, "Saved your changes into 👤 My Bass");
    assert!(super::presets::same_sound(&preset_sound(&path), &ours));
    drop(later);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn the_preset_header_fits_at_1024_by_720() {
    let mut h = Harness::new(None);
    h.size = egui::vec2(1024.0, 720.0);
    // a name wider than the room the header has left for it (names have no length limit)
    let long = "A Very Long Preset Name That Keeps Going Well Beyond Its Room";
    put_user_preset(&h, "Long.rawdawgpreset", long);
    rescan_presets(&mut h);
    // at this width the list shows the factory presets first: search for it, as one would
    h.app.synth_panel.presets.search = "very long".into();
    load_user_preset(&mut h, long, None);
    assert!(current_link(&h).is_some(), "loaded");
    change_sound(&mut h);
    assert!(says(&mut h, "Current: 👤 A Very Long"), "the header names the preset");
    for label in ["Save preset", "Save as preset…", "Rescan"] {
        let r = h.scroll_into_view(label, |h| h.node(label));
        let clip = h.app.editor_clip;
        assert!(r.left() >= clip.left() - 0.5 && r.right() <= clip.right() + 0.5, "{label} at {r:?} is outside the panel {clip:?}");
    }
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_cancelled_save_waiting_for_the_folder_writes_nothing() {
    use super::presets::{SaveOutcome, SaveTicket, save_unique};
    let dir = std::env::temp_dir().join(format!("rawdawg-test-preset-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let lock = rawdawg_project::preset::lock_preset_dir(&dir).unwrap();
    let ticket = SaveTicket::default();
    let save = std::thread::spawn({
        let (dir, ticket) = (dir.clone(), ticket.clone());
        move || save_unique(&dir, &rawdawg_synthesizer::Patch::default(), "Late Pad", "pad", &ticket, || {})
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(ticket.cancel(), "a waiting save can be cancelled");
    drop(lock);
    assert_eq!(save.join().unwrap(), SaveOutcome::Cancelled);
    assert!(!dir.join("Late Pad.rawdawgpreset").exists(), "nothing was written");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn two_saves_of_one_name_cannot_both_publish_it() {
    use super::presets::{SaveOutcome, SaveTicket, save_unique};
    let dir = std::env::temp_dir().join(format!("rawdawg-test-preset-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let patch = rawdawg_synthesizer::Patch::default();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut early = None;
    // the first save has found the name free but not published it yet: a second save of the
    // same name (another window) runs now and gets time to finish
    let first = save_unique(&dir, &patch, "Review Bass", "bass", &SaveTicket::default(), || {
        let (dir, patch) = (dir.clone(), patch.clone());
        std::thread::spawn(move || tx.send(save_unique(&dir, &patch, "Review Bass", "bass", &SaveTicket::default(), || {})).unwrap());
        early = rx.recv_timeout(std::time::Duration::from_millis(300)).ok();
    });
    assert_eq!(early, None, "the second save waited for the first instead of checking the name meanwhile");
    let second = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("the second save finishes");
    assert_eq!(saved_path(first), Ok(dir.join("Review Bass.rawdawgpreset")));
    assert_eq!(second, SaveOutcome::Taken, "the second save sees the published name");
    let presets: Vec<_> =
        std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".rawdawgpreset")).collect();
    assert_eq!(presets, vec!["Review Bass.rawdawgpreset".to_owned()], "one preset of that name");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hosted_effect_panel_shows_the_plugins_value_text_and_named_choices() {
    let mut h = Harness::new(None);
    let lib = hosted_catalog();
    let module_path = lib.path.clone();
    h.app.plugin_host.catalog.insert_library(lib);
    let master = h.app.project.mixer.master_id;
    let delay = h.app.plugin_host.catalog.find(rawdawg_plugin_host::Format::Clap, "rawdawg.fx.delay", None).map(|(_, p)| p.clone()).unwrap();
    h.app.add_catalog_plugin(&delay, &module_path, master);
    let ext = h.app.project.mixer_channel(master).unwrap().inserts[0].clone();
    assert_eq!(h.app.effect_editor, Some(ext.id));
    h.frame(vec![]);
    let native = rawdawg_effects::make_effect("native.fx.delay", None).unwrap();
    let mirror = h.app.other_mirrors.get(&ext.id).expect("hosted mirror");
    let hosted: Vec<rawdawg_types::ParamDescriptor> = mirror.descriptors().to_vec();
    let find = |key: &str| {
        let nd = *native.descriptors().iter().find(|d| d.key == key).unwrap();
        (nd, *hosted.iter().find(|d| d.id == nd.id).unwrap())
    };
    // hosted descriptors carry no labels; the step names come from the plugin itself
    let (sync_native, sync) = find("sync");
    assert!(sync.labels.is_none());
    let names = super::effect_panel::step_labels(&**mirror, &sync).expect("the plugin names every step");
    let expected: Vec<String> = sync_native.labels.unwrap().iter().map(|l| (*l).to_owned()).collect();
    assert_eq!(names, expected);
    // readouts in the drawn panel are the plugin's text, not a bare 0..1 number
    let (time_native, time) = find("time");
    let time_value = mirror.param(time.id).unwrap();
    let time_text = rawdawg_dsp::processor::display_value(&**mirror, &time, time_value);
    assert_eq!(time_text, time_native.format(time_value));
    assert_ne!(time_text, time.format(time_value), "the descriptor alone would show {}", time.format(time_value));
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t.contains(&time_text)), "{time_text:?} not drawn in {texts:?}");
    let sync_now = names[sync.to_physical(h.app.other_mirrors[&ext.id].param(sync.id).unwrap()) as usize].clone();
    assert!(texts.iter().any(|t| t == &sync_now), "the choice list shows {sync_now:?}");
    // choosing another step reaches the plugin and the list follows
    let third = sync.to_normalized(3.0);
    assert!(h.app.other_mirrors.get_mut(&ext.id).unwrap().set_param(sync.id, third));
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == &names[3]), "{:?} not drawn after the change", names[3]);
    // automation readouts use the same text
    let target = rawdawg_project::AutomationTarget { instance_id: ext.id, param_id: time.id.0 };
    assert_eq!(super::automation::value_text(&h.app, &target, Some(&time), 0.5), time_native.format(0.5));
}

#[test]
fn large_hosted_plugin_state_is_saved_beside_the_manifest_and_a_missing_file_keeps_a_stand_in() {
    use rawdawg_project::plugin_state::{FILE_REF_KEY, SPILL_ABOVE_BYTES};
    let root = std::env::temp_dir().join(format!("rawdawg-ui-pstate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("Big.rawdawg");
    rawdawg_project::save_project_dir(&dir, &rawdawg_project::Project::new_default("Big", serde_json::json!({}))).unwrap();
    let dir_s = dir.to_str().unwrap().to_owned();
    let open = |with_catalog: bool| {
        let mut h = Harness::new(Some(&dir_s));
        if with_catalog {
            h.app.plugin_host.catalog.insert_library(hosted_catalog());
            h.app.rebuild_mirrors();
            h.app.recompile();
            h.frame(vec![]);
        }
        h
    };

    // the hosted rawDAWg Synth (CLAP) replaces channel 1's instrument; one parameter is edited
    let mut h = open(true);
    let lib_path = hosted_catalog().path;
    let synth = h.app.plugin_host.catalog.find(rawdawg_plugin_host::Format::Clap, "rawdawg.synth", None).map(|(_, p)| p.clone()).unwrap();
    h.app.selected_channel = Some(h.app.project.channels[0].id);
    let master = h.app.project.mixer.master_id;
    h.app.add_catalog_plugin(&synth, &lib_path, master);
    h.frame(vec![]);
    let id = h.app.project.channels[0].instrument.id;
    let mirror = h.app.other_mirrors.get_mut(&id).expect("hosted synth");
    let cutoff = *mirror.descriptors().iter().find(|d| d.name.contains("Cutoff")).expect("a cutoff parameter");
    assert!(mirror.set_param(cutoff.id, 0.37));
    let state: serde_json::Value = serde_json::from_slice(&mirror.save_state()).unwrap();
    h.app.apply(rawdawg_project::Command::SetInstanceState { instance_id: id, state_version: 1, state: state.clone() });
    let raw = rawdawg_plugin_host::b64::decode(state[rawdawg_plugin_host::clap::STATE_KEY].as_str().unwrap()).unwrap();
    assert!(raw.len() > SPILL_ABOVE_BYTES, "the synth's own state is {} bytes", raw.len());
    h.app.save_project_checked();
    assert!(h.app.status_line.starts_with("Saved"), "{}", h.app.status_line);
    drop(h);

    // on disk: the manifest names the blob, the blob holds the plugin's bytes
    let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("project.json")).unwrap()).unwrap();
    let field = &manifest["channels"][0]["instrument"]["state"][rawdawg_plugin_host::clap::STATE_KEY];
    let rel = field[FILE_REF_KEY].as_str().expect("a plugin-state reference").to_owned();
    assert_eq!(field["bytes"], raw.len());
    assert_eq!(std::fs::read(dir.join(&rel)).unwrap(), raw);
    assert!(std::fs::metadata(dir.join("project.json")).unwrap().len() < raw.len() as u64, "the manifest no longer carries the blob");

    // reopening restores the edited value in the live plugin
    let h = open(true);
    let live = h.app.other_mirrors.get(&id).expect("hosted again after reopening");
    assert!(rawdawg_plugin_host::is_hosted(live.as_ref()));
    assert!((live.param(cutoff.id).unwrap() - 0.37).abs() < 1e-4);
    assert_eq!(h.app.project.channels[0].instrument.state, state, "the loaded model carries the state inline");
    drop(h);

    // without the file the instrument stays a stand-in and saving keeps the reference
    let blob = dir.join(&rel);
    let kept = root.join("blob.bin");
    std::fs::rename(&blob, &kept).unwrap();
    let mut h = open(true);
    assert!(h.app.other_mirrors.get(&id).is_none_or(|m| !rawdawg_plugin_host::is_hosted(m.as_ref())), "not hosted with a default state");
    let notes = missing_plugin_notes(&h.app.project, &h.app.plugin_host).join("; ");
    assert!(notes.contains("missing or damaged") && notes.contains(&rel), "{notes}");
    h.app.save_project_checked();
    let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("project.json")).unwrap()).unwrap();
    assert_eq!(manifest["channels"][0]["instrument"]["state"][rawdawg_plugin_host::clap::STATE_KEY][FILE_REF_KEY], rel.as_str(), "reference saved unchanged");
    drop(h);

    // once the file is back, the plugin and its state are back
    std::fs::rename(&kept, &blob).unwrap();
    let h = open(true);
    let live = h.app.other_mirrors.get(&id).expect("hosted once the file is back");
    assert!((live.param(cutoff.id).unwrap() - 0.37).abs() < 1e-4);

    // a saved state the plugin cannot restore also keeps a stand-in (never a default-state plugin)
    let mut damaged = h.app.project.channels[0].instrument.clone();
    damaged.id = rawdawg_types::InstanceId::new();
    damaged.state[rawdawg_plugin_host::clap::STATE_KEY] = serde_json::json!("@@@@");
    let mut mirrors = std::collections::HashMap::new();
    let mut h = h;
    let err = crate::plugins::ensure_external_mirror(&mut h.app.plugin_host, &mut mirrors, &damaged).expect_err("refused");
    assert!(err.contains("could not be restored") && err.contains("keeps the state"), "{err}");
    assert!(mirrors.is_empty());
    drop(h);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn insert_drop_slot_is_the_gap_nearest_the_pointer() {
    use super::mixer::insert_drop_index;
    let rows: Vec<egui::Rect> = (0..3).map(|i| egui::Rect::from_min_size(egui::pos2(0.0, 20.0 * i as f32), egui::vec2(100.0, 20.0))).collect();
    assert_eq!(insert_drop_index(&rows, 0, 70.0), Some(2), "below the last row: to the end");
    assert_eq!(insert_drop_index(&rows, 0, 5.0), None, "its own place");
    assert_eq!(insert_drop_index(&rows, 0, 25.0), None, "the gap right after itself is its own place");
    assert_eq!(insert_drop_index(&rows, 0, 35.0), Some(1));
    assert_eq!(insert_drop_index(&rows, 2, -10.0), Some(0), "above the first row: to the start");
    assert_eq!(insert_drop_index(&rows, 1, 45.0), None);
    assert_eq!(insert_drop_index(&rows, 1, 55.0), Some(2));
    assert_eq!(insert_drop_index(&rows, 5, 55.0), None, "unknown source row");
}

#[test]
fn inserts_are_reordered_by_dragging_their_handle_in_one_undo_step() {
    let mut h = Harness::new(None);
    let master = h.app.project.mixer.master_id;
    for fx in rawdawg_effects::CATALOG.iter().filter(|f| f.listed).take(3) {
        let mut inst = rawdawg_project::Instance::native(fx.type_id, serde_json::Value::Null);
        inst.display_name = fx.name.to_owned();
        h.app.apply(Command::AddInsert { mixer_id: master, instance: inst, index: None });
    }
    let order = |h: &Harness| h.app.project.mixer_channel(master).unwrap().inserts.iter().map(|i| i.id).collect::<Vec<_>>();
    h.app.editor_view = EditorView::Mixer;
    h.app.mixer.selected = Some(master);
    h.frame(vec![]);
    h.frame(vec![]);
    // the insert list sits below the strips: scroll the editor down to it, as a user would
    h.scroll(egui::pos2(W / 2.0, H - 120.0), -600.0);
    let o = order(&h);
    h.settle(super::mixer::insert_handle_id(o[0]));
    assert_eq!(o.len(), 3);
    let depth = h.app.history.undo_len();
    // first insert dragged below the last one
    let first = h.rect(super::mixer::insert_handle_id(o[0]));
    let last = h.rect(super::mixer::insert_handle_id(o[2]));
    h.drag(first.center(), egui::pos2(last.center().x, last.bottom() + 6.0), egui::PointerButton::Primary);
    assert_eq!(order(&h), vec![o[1], o[2], o[0]]);
    assert_eq!(h.app.history.undo_len(), depth + 1, "one undo step");
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(order(&h), o, "undo restores the chain");
    // last insert dragged above the first one
    let first = h.rect(super::mixer::insert_handle_id(o[0]));
    let last = h.rect(super::mixer::insert_handle_id(o[2]));
    h.drag(last.center(), egui::pos2(first.center().x, first.top() - 4.0), egui::PointerButton::Primary);
    assert_eq!(order(&h), vec![o[2], o[0], o[1]]);
    // a drag that ends in its own place changes nothing
    let depth = h.app.history.undo_len();
    let middle = h.rect(super::mixer::insert_handle_id(o[0]));
    h.drag(middle.center(), middle.center() + egui::vec2(30.0, 3.0), egui::PointerButton::Primary);
    assert_eq!(order(&h), vec![o[2], o[0], o[1]]);
    assert_eq!(h.app.history.undo_len(), depth);
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
}

#[test]
fn a_long_status_message_or_project_path_never_overlaps_the_rest_of_the_status_bar() {
    let mut h = Harness::new(None);
    h.app.status_line = format!("Opened /{}", "a-rather-long-folder-name/".repeat(30));
    h.app.project_path = Some(PathBuf::from(format!("/{}/Song.rawdawg", "deep/".repeat(60))));
    let nodes = h.drawn_nodes();
    // only widgets in the status bar (the bottom row); the toolbar has its own "Audio off"
    let find = |pred: &dyn Fn(&str) -> bool, what: &str| {
        nodes.iter().find(|(t, r)| r.center().y > H - 40.0 && pred(t)).map(|(_, r)| *r).unwrap_or_else(|| panic!("{what} not drawn in the status bar"))
    };
    let status = find(&|t| t.starts_with("Opened /a-rather-long"), "status message");
    let audio = find(&|t| t.starts_with("Audio off —"), "audio status");
    let project = find(&|t| t == "Song.rawdawg", "project folder name");
    let brand = find(&|t| t.contains("Less thinking. More noise."), "version and tagline");
    assert!(status.right() <= audio.left(), "message {status:?} runs into the audio status {audio:?}");
    assert!(audio.right() <= project.left(), "audio status {audio:?} / project {project:?}");
    assert!(project.right() <= brand.left(), "project {project:?} / brand {brand:?}");
    for (what, r) in [("message", status), ("audio status", audio), ("project", project), ("brand", brand)] {
        assert!(r.left() >= 0.0 && r.right() <= W + 0.5, "{what} {r:?} leaves the window");
    }
    assert!(status.width() > 100.0, "the message keeps a useful width");
}

/// A hosted rawDAWg reverb (CLAP) as an insert on the master, its panel shown.
fn hosted_reverb_on_master(h: &mut Harness) -> rawdawg_types::InstanceId {
    let lib = hosted_catalog();
    let module_path = lib.path.clone();
    h.app.plugin_host.catalog.insert_library(lib);
    let master = h.app.project.mixer.master_id;
    let reverb = h.app.plugin_host.catalog.find(rawdawg_plugin_host::Format::Clap, "rawdawg.fx.reverb", None).map(|(_, p)| p.clone()).unwrap();
    h.app.add_catalog_plugin(&reverb, &module_path, master);
    h.frame(vec![]);
    h.app.project.mixer_channel(master).unwrap().inserts[0].id
}

#[test]
fn edits_in_a_plugin_window_are_committed_once_editing_pauses_as_one_undo_step() {
    let mut h = Harness::new(None);
    let id = hosted_reverb_on_master(&mut h);
    let stored = h.app.project.instance(id).unwrap().state.clone();
    let depth = h.app.history.undo_len();
    // the plugin's own state changes (as its editor would change it)
    let first = *h.app.other_mirrors[&id].descriptors().iter().find(|d| !d.flags.is_bypass).unwrap();
    assert!(h.app.other_mirrors.get_mut(&id).unwrap().set_param(first.id, 0.123));
    // a recent edit is not committed yet ...
    h.app.plugin_editor_edits.insert(id, std::time::Instant::now());
    h.frame(vec![]);
    assert_eq!(h.app.project.instance(id).unwrap().state, stored, "still editing");
    // ... once editing paused, the state is stored as one undo step
    h.app.plugin_editor_edits.insert(id, std::time::Instant::now() - crate::plugins::EDITOR_COMMIT_AFTER);
    h.frame(vec![]);
    assert_ne!(h.app.project.instance(id).unwrap().state, stored);
    assert_eq!(h.app.history.undo_len(), depth + 1);
    assert!(h.app.status_line.contains("plugin window edit"), "{}", h.app.status_line);
    assert!(h.app.plugin_editor_edits.is_empty());
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.app.project.instance(id).unwrap().state, stored, "undo restores the stored state");
}

#[test]
#[ignore = "needs a display server; run by `cargo xtask verify` (GUI-02)"]
fn the_effect_panel_opens_and_closes_a_hosted_plugins_own_window() {
    let mut h = Harness::new(None);
    let id = hosted_reverb_on_master(&mut h);
    let click_text = |h: &mut Harness, text: &str| {
        let r = h.drawn_nodes().into_iter().find(|(t, _)| t == text).map(|(_, r)| r).unwrap_or_else(|| panic!("{text:?} not drawn"));
        h.click_at(r.center(), egui::PointerButton::Primary);
    };
    let is_open = |h: &mut Harness| h.app.other_mirrors.get_mut(&id).and_then(|m| rawdawg_plugin_host::hosted_mut(m.as_mut())).is_some_and(|x| x.editor_is_open());
    click_text(&mut h, "Open plugin window");
    assert!(is_open(&mut h), "{}", h.app.status_line);
    for _ in 0..20 {
        h.frame(vec![]);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(is_open(&mut h));
    click_text(&mut h, "Close plugin window");
    assert!(!is_open(&mut h));
    click_text(&mut h, "Open plugin window");
    assert!(is_open(&mut h), "reopens");
}

/// Open the "…" menu of rack row `index` (right-click) and click the entry `item`.
fn rack_menu(h: &mut Harness, index: usize, item: &str) {
    open_rack_menu(h, index, egui::PointerButton::Secondary);
    let entry = h.drawn_nodes().into_iter().find(|(t, _)| t == item).map(|(_, r)| r).unwrap_or_else(|| panic!("menu entry {item:?} not drawn"));
    h.click_at(entry.center(), egui::PointerButton::Primary);
}

/// Click the "…" button of rack row `index` with `button`.
fn open_rack_menu(h: &mut Harness, index: usize, button: egui::PointerButton) {
    h.frame(vec![]);
    let grip = h.rect(super::rack_grip_id(h.app.project.channels[index].id));
    let r = h
        .drawn_nodes()
        .into_iter()
        .find(|(t, r)| t == "…" && r.center().y > grip.top() && r.center().y < grip.bottom() && r.left() > grip.right())
        .map(|(_, r)| r)
        .unwrap_or_else(|| panic!("rack row {index} has no … button"));
    h.click_at(r.center(), button);
    // a popup's first frame is an invisible sizing pass; let it take its place
    h.frame(vec![]);
}

#[test]
fn rack_channels_are_duplicated_from_their_menu_and_reordered_by_dragging() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Rack;
    h.frame(vec![]);
    let first = h.app.project.channels[0].clone();
    // put two notes on the first channel through its step row
    for step in [0usize, 4] {
        let r = h.rect(egui::Id::unique(("step", first.id, step)));
        h.click_at(r.center(), egui::PointerButton::Primary);
    }
    assert_eq!(h.lane_notes().len(), 2);
    let names = |h: &Harness| h.app.project.channels.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
    let lane_len = |h: &Harness, id| h.app.project.patterns[0].lanes.iter().find(|l| l.channel_id == id).map_or(0, |l| l.notes.len());

    // Duplicate: the sound and settings below the original, selected, no notes
    let depth = h.app.history.undo_len();
    rack_menu(&mut h, 0, "Duplicate");
    assert_eq!(names(&h), vec![first.name.clone(), format!("{} 2", first.name)]);
    let copy = h.app.project.channels[1].clone();
    assert_eq!(copy.instrument.state, first.instrument.state);
    assert_ne!(copy.instrument.id, first.instrument.id);
    assert_eq!(h.app.selected_channel, Some(copy.id), "the copy is selected");
    assert_eq!(lane_len(&h, copy.id), 0);
    assert_eq!(h.app.history.undo_len(), depth + 1);

    // Duplicate with notes (from the original): a third channel right below it, with notes
    rack_menu(&mut h, 0, "Duplicate with notes");
    assert_eq!(names(&h), vec![first.name.clone(), format!("{} 3", first.name), format!("{} 2", first.name)]);
    let with_notes = h.app.project.channels[1].id;
    assert_eq!(lane_len(&h, with_notes), 2, "the notes came along");
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.app.project.channels.len(), 2, "one undo removes the copy and its notes");
    assert_eq!(lane_len(&h, first.id), 2, "the original keeps its notes");

    // drag the first row's grip below the last row: it moves to the end (one undo step)
    let order = |h: &Harness| h.app.project.channels.iter().map(|c| c.id).collect::<Vec<_>>();
    h.frame(vec![]);
    let o = order(&h);
    let top = h.rect(super::rack_grip_id(o[0]));
    let bottom = h.rect(super::rack_grip_id(o[1]));
    let depth = h.app.history.undo_len();
    h.drag(top.center(), egui::pos2(bottom.center().x, bottom.bottom() + 8.0), egui::PointerButton::Primary);
    assert_eq!(order(&h), vec![o[1], o[0]]);
    assert_eq!(h.app.history.undo_len(), depth + 1);
    // and back up with "Move up" from its menu
    rack_menu(&mut h, 1, "Move up");
    assert_eq!(order(&h), o);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(order(&h), vec![o[1], o[0]], "undo reverts the move");

    // a left click opens the same menu, and it stays open while typing a new name
    open_rack_menu(&mut h, 0, egui::PointerButton::Primary);
    let field = h.rect(super::rack_rename_id(h.app.project.channels[0].id));
    h.click_at(field.center(), egui::PointerButton::Primary);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Bassline".into())]);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(h.app.project.channels[0].name, "Bassline", "renamed from the menu");
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
}

#[test]
fn evolve_previews_are_level_matched_for_listening_only() {
    use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
    use rawdawg_dsp::math::rms;
    let mut h = Harness::new(None);
    let ch = h.app.project.channels[0].clone();
    let instance = ch.instrument.id;
    // a note to listen to
    let pid = h.app.project.selected_pattern.unwrap();
    let note = rawdawg_project::Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: rawdawg_types::units::Tick(0),
        duration_ticks: rawdawg_types::units::Tick(960),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    };
    h.app.apply(rawdawg_project::Command::AddNotes { pattern_id: pid, channel_id: ch.id, notes: vec![note] });
    let loudness = |p: &rawdawg_project::Project| {
        let opts = OfflineOptions { tail_seconds: 0.0, ..OfflineOptions::default() };
        let (l, _, _) = render_project(p, &opts).expect("render");
        20.0 * rms(&l).log10()
    };
    let original = loudness(&h.app.engine_project());
    // a variation 9 dB louder than the sound it came from
    let mut loud = h.app.synth_mirrors[&instance].patch().clone();
    loud.master_db += 9.0;
    super::evolve::preview(&mut h.app, instance, &loud);
    let trim = h.app.synth_panel.evolve.preview_trim_db.expect("level matched");
    assert!((trim + 9.0).abs() < 0.3, "the preview is turned down by about 9 dB: {trim}");
    // listening only: the document keeps the channel's own gain
    assert_eq!(h.app.project.channels[0].gain_db, ch.gain_db);
    let heard = loudness(&h.app.engine_project());
    assert!((heard - original).abs() < 0.5, "the preview plays as loud as the original: {heard:.2} vs {original:.2} dBFS");
    let trim_now = h.app.synth_panel.evolve.preview_trim_db.take();
    let unmatched = loudness(&h.app.engine_project());
    h.app.synth_panel.evolve.preview_trim_db = trim_now;
    assert!((unmatched - original - 9.0).abs() < 0.5, "without the match it is 9 dB louder: {unmatched:.2}");
    // an audition: the document keeps its own sound
    assert!((loudness(&h.app.project) - original).abs() < 0.5, "the document still sounds as before");
    // bounded: a 40 dB drop is lifted by at most 12 dB
    let mut quiet = h.app.synth_mirrors[&instance].patch().clone();
    quiet.master_db -= 40.0;
    super::evolve::preview(&mut h.app, instance, &quiet);
    assert_eq!(h.app.synth_panel.evolve.preview_trim_db, Some(super::evolve::MAX_PREVIEW_TRIM_DB), "quiet variations are lifted by 12 dB at most");
    // switched off: the raw level
    h.app.synth_panel.evolve.match_levels = false;
    super::evolve::preview(&mut h.app, instance, &loud);
    assert_eq!(h.app.synth_panel.evolve.preview_trim_db, None);
    h.app.synth_panel.evolve.match_levels = true;
    super::evolve::preview(&mut h.app, instance, &loud);
    assert!(h.app.synth_panel.evolve.preview_trim_db.is_some());
    // Cancel ends it, and so does Use sound (the kept sound plays at its own level)
    super::evolve::cancel_preview(&mut h.app);
    assert_eq!(h.app.synth_panel.evolve.preview_trim_db, None);
    assert!((loudness(&h.app.engine_project()) - original).abs() < 0.01, "cancel restores the original");
    super::evolve::preview(&mut h.app, instance, &loud);
    super::evolve::use_sound(&mut h.app, instance, &loud);
    assert_eq!(h.app.synth_panel.evolve.preview_trim_db, None);
    assert!((loudness(&h.app.engine_project()) - original - 9.0).abs() < 0.5, "the kept sound is the real, louder one");
    assert_eq!(super::evolve::match_gain_db(0.0, 0.5), 0.0, "silence is never boosted");
    assert_eq!(super::evolve::match_gain_db(0.1, 0.1), 0.0);
}

#[test]
fn incompatible_corners_become_a_morph_rack_whose_pad_and_xy_automation_work() {
    use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
    use rawdawg_synthesizer::morph_rack::{MorphRackState, PARAM_X};
    use rawdawg_synthesizer::patch::{Generator, Layer, Patch, PluckSettings};
    let mut h = Harness::new(None);
    let ch = h.app.project.channels[0].clone();
    let instance = ch.instrument.id;
    let pid = h.app.project.selected_pattern.unwrap();
    let note = rawdawg_project::Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: rawdawg_types::units::Tick(0),
        duration_ticks: rawdawg_types::units::Tick(960),
        pitch: 57,
        velocity: 0.8,
        channel: 0,
    };
    h.app.apply(rawdawg_project::Command::AddNotes { pattern_id: pid, channel_id: ch.id, notes: vec![note] });
    let a = h.app.synth_mirrors[&instance].patch().clone();
    let b = Patch {
        layers: vec![
            Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw),
            Layer { generator: Generator::Pluck(PluckSettings::default()), ..Layer::basic(rawdawg_dsp::oscillator::BasicWave::Saw) },
        ],
        ..a.clone()
    };
    assert!(!rawdawg_synthesizer::morph::compatible(&[&a, &b, &a, &b]));
    // too heavy: refused with a message, nothing changes
    let mut heavy = b.clone();
    heavy.max_voices = 64;
    for l in &mut heavy.layers {
        l.unison = 8;
    }
    let mut heavier = heavy.clone();
    heavier.layers[0].coarse_semitones = 7;
    let depth = h.app.history.undo_len();
    super::evolve::make_morph_rack(&mut h.app, instance, [&heavy, &heavier, &a, &b]);
    assert!(h.app.status_line.contains("oscillator voices"), "{}", h.app.status_line);
    assert_eq!(h.app.history.undo_len(), depth);
    // the morph rack replaces the synth in one undo step
    h.app.synth_panel.evolve.morph_xy = (0.5, 0.5);
    super::evolve::make_morph_rack(&mut h.app, instance, [&a, &b, &a, &b]);
    let rack = h.app.project.channels[0].instrument.clone();
    assert_eq!(rack.type_id.as_str(), rawdawg_types::ids::native_types::MORPH);
    assert_eq!(h.app.history.undo_len(), depth + 1);
    // its panel: drag the pad to the top-right corner (B): one gesture, one undo step
    h.app.selected_channel = Some(ch.id);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    h.frame(vec![]);
    let pad = h.rect(super::instrument_panel::morph_rack_pad_id(rack.id));
    // past the edge: the position clamps to the corner itself
    h.drag(pad.center(), pad.right_top() + egui::vec2(30.0, -30.0), egui::PointerButton::Primary);
    let state: MorphRackState = serde_json::from_value(h.app.project.channels[0].instrument.state.clone()).unwrap();
    assert_eq!((state.x, state.y), (1.0, 0.0), "pad moved to B");
    assert_eq!(h.app.history.undo_len(), depth + 2, "the drag is one undo step");
    // what the engine plays at B is corner B itself
    let render = |p: &rawdawg_project::Project| render_project(p, &OfflineOptions { tail_seconds: 0.0, ..OfflineOptions::default() }).expect("render").0;
    let mut as_b = h.app.project.clone();
    as_b.channels[0].instrument = rawdawg_project::Instance::native(rawdawg_types::ids::native_types::SYNTH, serde_json::to_value(&b).unwrap());
    let (got, want) = (render(&h.app.project), render(&as_b));
    let diff = got.iter().zip(&want).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
    // the pad glides over 20 ms from the centre, so compare after the start
    let tail_diff = got[4800..].iter().zip(&want[4800..]).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
    assert!(rawdawg_dsp::math::rms(&want) > 0.01 && tail_diff < 1e-5, "rack at B = corner B ({tail_diff}, whole {diff})");
    // X takes automation like any parameter
    super::automation::create_clip_for(&mut h.app, rack.id, PARAM_X);
    assert!(h.app.project.automation.iter().any(|c| c.target.instance_id == rack.id && c.target.param_id == PARAM_X), "an X curve exists");
    // undo twice: pad back, then the synth again
    for _ in 0..3 {
        h.key(egui::Key::Z, egui::Modifiers::CTRL);
    }
    assert_eq!(h.app.project.channels[0].instrument.type_id.as_str(), rawdawg_types::ids::native_types::SYNTH);
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
}

#[test]
fn pattern_automation_is_created_captured_in_both_modes_and_learns_from_midi_controllers() {
    use rawdawg_project::{AutomationMode, Clip, ClipContent, Command, MidiMapping, Track};
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    use rawdawg_types::{ClipId, MappingId, TrackId};
    let mut h = Harness::new(None);
    let instance = h.app.project.channels[0].instrument.id;
    let param = rawdawg_synthesizer::params::MASTER_GAIN;
    let pid = h.app.project.selected_pattern.unwrap();
    let plen = h.app.project.pattern(pid).unwrap().length_ticks.0;
    super::automation::create_pattern_curve_for(&mut h.app, instance, param);
    let curve = h.app.project.automation.last().unwrap().clone();
    assert_eq!(curve.pattern_id, Some(pid), "the curve belongs to the selected pattern");
    assert_eq!(curve.points.iter().map(|p| p.tick.0).collect::<Vec<_>>(), vec![0, plen], "it spans the pattern");
    assert!(h.app.project.clips.is_empty(), "no automation clip is needed");
    assert_eq!(h.app.editor_view, EditorView::Automation);
    let curve_now = |h: &Harness| h.app.project.automation.iter().find(|c| c.id == curve.id).unwrap().clone();
    h.app.apply(Command::UpdateAutomationCurve { curve: rawdawg_project::AutomationCurve { mode: AutomationMode::Touch, ..curve.clone() } });

    // pattern mode, playing: a touch gesture writes into the pattern's own timeline
    h.app.transport_mode = TransportMode::Pattern;
    h.app.automation.test_transport = Some((true, plen / 4));
    super::automation::capture_edit(&mut h.app, instance, param, 0.9, true, false);
    h.app.automation.test_transport = Some((true, plen / 2));
    super::automation::capture_edit(&mut h.app, instance, param, 0.4, false, true);
    let c = curve_now(&h);
    let written: Vec<(i64, f32)> = c.points.iter().map(|p| (p.tick.0, p.value)).filter(|(t, _)| *t > 0 && *t < plen).collect();
    assert_eq!(written, vec![(plen / 4, 0.9), (plen / 2, 0.4)], "written at pattern-relative ticks");

    // song mode: the pattern's clip at bar 3 decides where the pattern is
    h.app.transport_mode = TransportMode::Song;
    let tid = TrackId::new();
    h.app.apply(Command::AddTrack { track: Track { id: tid, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None }, index: None });
    let clip = Clip {
        split_from: None,
        id: ClipId::new(),
        track_id: tid,
        start_tick: rawdawg_types::units::Tick(plen * 2),
        length_ticks: rawdawg_types::units::Tick(plen),
        muted: false,
        content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: rawdawg_types::units::Tick::ZERO, looped: false },
    };
    h.app.apply(Command::AddClip { clip: clip.clone() });
    h.app.automation.test_transport = Some((true, plen * 2 + plen * 3 / 4));
    super::automation::capture_edit(&mut h.app, instance, param, 0.1, true, true);
    assert!(curve_now(&h).points.iter().any(|p| p.tick.0 == plen * 3 / 4 && p.value == 0.1), "song tick → pattern tick inside the clip");
    // outside any clip of the pattern: nothing is written, and the reason is shown
    let before = curve_now(&h).points.len();
    h.app.automation.test_transport = Some((true, plen * 5));
    super::automation::capture_edit(&mut h.app, instance, param, 0.7, true, true);
    assert_eq!(curve_now(&h).points.len(), before);
    assert!(h.app.status_line.contains("not playing"), "{}", h.app.status_line);

    // a MIDI-learned controller writes into the armed curve, and resting ends the touch
    h.app.transport_mode = TransportMode::Pattern;
    let mapping = MidiMapping {
        id: MappingId::new(),
        device: None,
        channel: None,
        cc: 20,
        target: rawdawg_project::AutomationTarget { instance_id: instance, param_id: param },
        min: 0.0,
        max: 1.0,
        invert: false,
    };
    h.app.apply(Command::SetMidiMappings { mappings: vec![mapping] });
    let cc = |v: f32| TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Control { cc: 20, value: v });
    h.app.automation.test_transport = Some((true, plen / 8));
    assert!(h.app.handle_midi_control(&cc(0.25)));
    h.app.automation.test_transport = Some((true, plen / 8 + rawdawg_types::units::PPQ));
    assert!(h.app.handle_midi_control(&cc(0.75)));
    // the controller rests (the quiet period has passed)
    h.app.midi_dirty.insert(instance, std::time::Instant::now() - std::time::Duration::from_secs(10));
    h.app.commit_quiet_midi_changes();
    let pts: Vec<(i64, f32)> = curve_now(&h).points.iter().map(|p| (p.tick.0, p.value)).collect();
    assert!(pts.contains(&(plen / 8, 0.25)) && pts.contains(&(plen / 8 + rawdawg_types::units::PPQ, 0.75)), "CC moves recorded: {pts:?}");

    // Make unique copies the pattern's automation with new ids
    h.app.playlist.selection.insert(clip.id);
    let mut cmds = Vec::new();
    super::playlist::make_unique(&mut h.app, &mut cmds);
    for c in cmds {
        h.app.apply(c);
    }
    let new_pid = match &h.app.project.clips.iter().find(|c| c.id == clip.id).unwrap().content {
        ClipContent::Pattern { pattern_id, .. } => *pattern_id,
        _ => unreachable!(),
    };
    assert_ne!(new_pid, pid);
    let copy = h.app.project.automation.iter().find(|c| c.pattern_id == Some(new_pid)).expect("the clone has the curve");
    assert_ne!(copy.id, curve.id);
    assert_eq!(copy.points.iter().map(|p| (p.tick, p.value)).collect::<Vec<_>>(), curve_now(&h).points.iter().map(|p| (p.tick, p.value)).collect::<Vec<_>>());
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
}

#[test]
fn a_loopback_take_of_the_metronome_measures_the_recording_latency() {
    use rawdawg_audio_io::capture::{CaptureProducer, InputChannels};
    use rawdawg_audio_io::capture_writer::CaptureWriter;
    use rawdawg_project::{ClipContent, Track};
    let root = std::env::temp_dir().join(format!("rawdawg-ui-loopback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = root.join("L.rawdawg");
    let mut h = Harness::new(None);
    rawdawg_project::save_project_dir(&dir, &h.app.project).unwrap();
    h.app.project_path = Some(dir.clone());
    let tid = rawdawg_types::TrackId::new();
    h.app.apply(rawdawg_project::Command::AddTrack {
        track: Track { id: tid, name: "Loopback".into(), color: None, mute: false, solo: false, height: None, mixer_id: None },
        index: None,
    });
    // a take placed at bar 2 whose metronome clicks arrive 12 ms after their beats
    let late = 576usize; // 12 ms at 48 kHz
    let frames = 8 * 24_000;
    let mut mono = vec![0.0f32; frames];
    for beat in 0..8 {
        for k in 0..1200 {
            let i = beat * 24_000 + late + k;
            if i < frames {
                mono[i] = 0.4 * (-(k as f32) / 240.0).exp() * (std::f32::consts::TAU * 1500.0 * k as f32 / 48_000.0 + 0.4).sin();
            }
        }
    }
    let (mut producer, queues) = CaptureProducer::new(2, InputChannels::Stereo(0, 1)).unwrap();
    let writer = CaptureWriter::start(&dir, queues.writer, 48_000, 96_000).unwrap();
    // fed in blocks, as an input stream would (the queue is bounded), never faster than the
    // writer drains it: an input stream delivers in real time, and the take is longer than the
    // queue (192 000 frames, 131 072 queued at most), so a writer thread slowed by a loaded
    // machine (Windows CI, run 47160621712) must not make the test lose frames
    let mut pushed = 0u64;
    for chunk in mono.chunks(4800) {
        let data: Vec<f32> = chunk.iter().flat_map(|v| [*v, *v]).collect();
        producer.push_interleaved(&data);
        pushed += chunk.len() as u64;
        let waited = std::time::Instant::now();
        while writer.frames_written() + 64 * (rawdawg_audio_io::capture::BLOCK_FRAMES as u64) < pushed {
            assert!(waited.elapsed() < std::time::Duration::from_secs(10), "the writer stopped draining");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    producer.flush_partial();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let (wav, journal) = (writer.wav_path.clone(), writer.journal_path.clone());
    let (j, _queue) = writer.stop().unwrap();
    assert_eq!((j.frames_written, j.lost_frames), (frames as u64, 0), "the whole take was captured");
    h.app.place_take(&wav, &journal, tid, j.start_project_frame, j.frames_written, j.lost_frames, 48_000);
    let clip = h.app.project.clips.last().unwrap().clone();
    // measure: 12 ms late, eight clicks, tight
    h.app.prefs.record_offset_ms = 3.0;
    h.app.measure_take_latency(clip.id);
    let m = h.app.record.latency_check.as_ref().unwrap().1.clone().expect("measured");
    assert!((m.late_ms - 12.0).abs() < 0.1, "{m:?}");
    assert_eq!(m.clicks, 8);
    assert!(m.spread_ms < 0.1);
    // the window says so, and Apply adds it to the recording offset (a new window's first
    // frame is an invisible sizing pass)
    h.frame(vec![]);
    h.frame(vec![]);
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t.contains("12.0 ms late")), "{:?}", texts.iter().filter(|t| t.contains("ms")).collect::<Vec<_>>());
    let apply = h.drawn_nodes().into_iter().find(|(t, _)| t == "Apply to new recordings").map(|(_, r)| r).expect("Apply button");
    h.click_at(apply.center(), egui::PointerButton::Primary);
    assert!((h.app.prefs.record_offset_ms - 15.0).abs() < 0.1, "3 ms + 12 ms: {}", h.app.prefs.record_offset_ms);
    assert!(h.app.record.latency_check.is_none(), "the window closes");
    // a clip that is not a loopback of the metronome says why
    let other = h.app.project.clips.iter().find(|c| c.id != clip.id && matches!(c.content, ClipContent::Pattern { .. })).map(|c| c.id);
    if let Some(id) = other {
        h.app.measure_take_latency(id);
        assert!(h.app.record.latency_check.as_ref().unwrap().1.is_err());
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_input_meter_holds_peaks_falls_back_and_lights_on_full_scale() {
    use super::recording::update_input_meter;
    let (mut m, mut clipped) = ([0.0f32; 2], false);
    update_input_meter(&mut m, &mut clipped, Some([0.5, 0.1]));
    assert_eq!(m, [0.5, 0.1]);
    update_input_meter(&mut m, &mut clipped, Some([0.0, 0.2]));
    assert!((m[0] - 0.425).abs() < 1e-6 && m[1] == 0.2, "falls back, rises at once: {m:?}");
    assert!(!clipped);
    update_input_meter(&mut m, &mut clipped, Some([1.0, f32::NAN]));
    assert!(clipped, "full scale lights the clip light");
    assert!((m[1] - 0.17).abs() < 1e-6, "NaN reads as silence");
    update_input_meter(&mut m, &mut clipped, None);
    assert_eq!(m, [0.0; 2], "no input, no level");
}

#[test]
fn the_recovery_offer_compares_the_autosave_and_plays_either_version_before_choosing() {
    use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
    use rawdawg_project::{Command, Note};
    use rawdawg_types::NoteId;
    let root = std::env::temp_dir().join(format!("rawdawg-ui-compare-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let dir = root.join("C.rawdawg");
    let mut h = Harness::new(None);
    h.app.new_project();
    h.app.save_project_as(dir.clone());
    // unsaved work: a note and a renamed channel, autosaved, then a "crash"
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    h.app.apply(Command::AddNotes {
        pattern_id: pid,
        channel_id: cid,
        notes: vec![Note {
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
        }],
    });
    h.app.apply(Command::RenameChannel { id: cid, name: "Lead".into() });
    // a sample imported after the save (only the autosave knows it)
    let wav = root.join("late.wav");
    {
        let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        for i in 0..4800 {
            w.write_sample(((i as f32 * 0.05).sin() * 8000.0) as i16).unwrap();
        }
        w.finalize().unwrap();
    }
    let late_asset = rawdawg_types::AssetId::from_hex(&h.app.import_asset_only(&wav).unwrap()).unwrap();
    h.app.autosave_now(&dir);
    drop(h);
    let mut h = Harness::new(None);
    h.app.open_project_checked(dir.clone());
    assert_eq!(h.app.files.recovery.len(), 1);
    let click = |h: &mut Harness, label: &str| {
        h.frame(vec![]);
        h.frame(vec![]);
        let r = h.drawn_nodes().into_iter().find(|(t, _)| t == label).map(|(_, r)| r).unwrap_or_else(|| panic!("{label:?} not drawn"));
        h.click_at(r.center(), egui::PointerButton::Primary);
    };
    click(&mut h, "Compare");
    let changes = h.app.files.compare.as_ref().expect("comparing").changes.clone();
    assert!(changes.iter().any(|l| l.contains("0 → 1 notes")), "{changes:?}");
    assert!(changes.iter().any(|l| l.contains("Lead")), "{changes:?}");
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t.contains("0 → 1 notes")), "the summary is shown");
    // listen to the autosave: the engine plays it (with the sample imported after the save),
    // the document stays the saved version
    click(&mut h, "Autosave");
    {
        use rawdawg_audio_engine::AssetResolver;
        assert!(h.app.assets.sample(&late_asset).is_some(), "the autosave's own sample resolves while listening to it");
    }
    let notes = |p: &rawdawg_project::Project| p.patterns[0].lanes.iter().map(|l| l.notes.len()).sum::<usize>();
    assert_eq!(notes(&h.app.engine_project()), 1, "the engine plays the autosave");
    assert_eq!(notes(&h.app.project), 0, "nothing is changed until you choose");
    let loud = |p: &rawdawg_project::Project| {
        rawdawg_dsp::math::rms(&render_project(p, &OfflineOptions { tail_seconds: 0.0, end_tick: Some(Tick(1920)), ..OfflineOptions::default() }).unwrap().0)
    };
    assert!(loud(&h.app.engine_project()) > 0.01, "the autosave's note sounds");
    click(&mut h, "Saved");
    assert_eq!(notes(&h.app.engine_project()), 0, "back to the saved version");
    // recover: the autosave becomes the (unsaved) document and the compare view ends
    click(&mut h, "Autosave");
    click(&mut h, "Recover");
    assert!(h.app.files.compare.is_none() && h.app.files.recovery.is_empty());
    assert_eq!(notes(&h.app.project), 1);
    assert_eq!(h.app.project.channels[0].name, "Lead");
    assert!(h.app.history.is_dirty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_typing_keyboard_ignores_key_repeat_releases_on_focus_loss_and_keeps_note_identity() {
    use rawdawg_types::events::EventKind;
    let mut h = Harness::new(None);
    h.app.typing_enabled = true;
    h.app.prefs.typing_octave = 0;
    let none = egui::Modifiers::NONE;
    let log = |h: &mut Harness| std::mem::take(&mut h.app.live_log).into_iter().map(|e| e.kind).collect::<Vec<_>>();
    // press Z: one note-on at C4; the OS repeats the key while held: no more notes
    h.key_event(egui::Key::Z, true, false, none);
    for _ in 0..5 {
        h.key_event(egui::Key::Z, true, true, none);
    }
    let on = log(&mut h);
    assert_eq!(on.len(), 1, "{on:?}");
    let EventKind::NoteOn { note_id, pitch: 60, .. } = on[0] else { panic!("{on:?}") };
    // change the octave while holding, then release: the note-off has the original id and pitch
    h.app.prefs.typing_octave = 1;
    h.key_event(egui::Key::Z, false, false, none);
    assert_eq!(log(&mut h), vec![EventKind::NoteOff { note_id, pitch: 60 }], "released with the pitch it started with");
    // the next press plays in the new octave, under a new id
    h.key_event(egui::Key::Z, true, false, none);
    let on2 = log(&mut h);
    let EventKind::NoteOn { note_id: id2, pitch: 72, .. } = on2[0] else { panic!("{on2:?}") };
    assert_ne!(id2, note_id);
    // focus goes to another window while two keys are held: both are released at once
    h.key_event(egui::Key::C, true, false, none);
    log(&mut h);
    h.frame_unfocused();
    let mut released: Vec<(u32, u8)> = log(&mut h)
        .into_iter()
        .map(|k| match k {
            EventKind::NoteOff { note_id, pitch } => (note_id, pitch),
            other => panic!("only releases on focus loss: {other:?}"),
        })
        .collect();
    released.sort_unstable();
    assert_eq!(released.len(), 2, "{released:?}");
    assert!(released.iter().any(|(id, p)| *id == id2 && *p == 72));
    // a key-up arriving after the focus came back releases nothing twice
    h.frame(vec![egui::Event::WindowFocused(true)]);
    h.key_event(egui::Key::Z, false, false, none);
    assert!(log(&mut h).is_empty(), "no stuck or doubled notes");
    // with Ctrl held, keys are shortcuts, not notes
    h.key_event(egui::Key::X, true, false, egui::Modifiers::CTRL);
    h.key_event(egui::Key::X, false, false, egui::Modifiers::CTRL);
    assert!(log(&mut h).is_empty(), "Ctrl+key plays nothing");
}

#[test]
fn timestamped_midi_lands_at_a_constant_latency_whatever_the_delivery_jitter() {
    use rawdawg_audio_engine::timing::{JitterBuffer, place_event};
    use rawdawg_midi::{MidiClock, MidiTime};
    // a device with a far-off clock sends every 2.5 ms; messages arrive 0.3–9 ms late and the
    // UI polls every 16.7 ms; the audio stream runs 1024-frame blocks (an ALSA/Pulse default)
    let (sr, block) = (48_000u32, 1024u32);
    let block_us = f64::from(block) / f64::from(sr) * 1e6;
    let device_ahead = 7_000_000_000u64;
    let (mut clock, mut jb) = (MidiClock::default(), JitterBuffer::default());
    let mut rng = 99u64;
    let mut msgs: Vec<(u64, u64)> = (0..2_000u64)
        .map(|k| {
            let sent = 1_000_000 + k * 2_500;
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (sent, sent + 300 + (rng >> 33) % 8_700)
        })
        .collect();
    msgs.sort_by_key(|m| m.1);
    let (mut out, mut i, mut poll) = (Vec::new(), 0usize, 1_000_000u64);
    while i < msgs.len() {
        poll += 16_667;
        let b = ((poll - 1_000_000) as f64 / block_us).floor() as u64;
        let (bstart, bwall) = (b * u64::from(block), 1_000_000 + (b as f64 * block_us) as u64);
        let next_block = ((poll - 1_000_000) as f64 / block_us).ceil() as u64 * u64::from(block);
        while i < msgs.len() && msgs[i].1 <= poll {
            let (sent, arrival) = msgs[i];
            let wall = clock.wall_time(MidiTime { device_us: sent + device_ahead, arrival_us: arrival });
            let target = place_event(&mut jb, bstart, bwall, block, sr, wall, poll);
            let true_frame = ((sent - 1_000_000) as f64 * f64::from(sr) / 1e6).round() as i64;
            out.push((target as i64 - true_frame, target >= next_block));
            i += 1;
        }
    }
    // after a second every note is on time (none late); against the true send times the latency
    // holds within 3.5 ms (the buffer's slow fall-back plus the device clock estimate), where
    // polling alone would scatter notes over 16 ms and more
    let steady = &out[400..];
    assert!(steady.iter().all(|(_, on_time)| *on_time), "{} late", steady.iter().filter(|o| !o.1).count());
    let (lo, hi) = steady.iter().fold((i64::MAX, i64::MIN), |(lo, hi), (l, _)| (lo.min(*l), hi.max(*l)));
    assert!(hi - lo <= 168, "latency varies by {} frames", hi - lo);
    assert!(hi < 2 * 1024 + 48 * 40, "latency {hi} frames stays below two blocks + 40 ms");
}

#[test]
fn an_evolve_level_match_never_applies_to_another_sound() {
    let mut h = Harness::new(None);
    let ch = h.app.project.channels[0].clone();
    let instance = ch.instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    let mut loud = base.clone();
    loud.master_db += 9.0;
    let gain = |h: &Harness| h.app.engine_project().channels[0].gain_db.0;
    // previewing the card: matched
    super::evolve::preview(&mut h.app, instance, &loud);
    assert!(gain(&h) < ch.gain_db.0 - 8.0);
    // a knob tweak on the card keeps the match (no jump while auditioning)
    h.app.synth_mirrors.get_mut(&instance).unwrap().set_param(rawdawg_types::ParamId(rawdawg_synthesizer::params::AMP_ATTACK), 0.3);
    assert!(gain(&h) < ch.gain_db.0 - 8.0);
    // a preset from the preset browser is a different sound: its own level
    let mut preset = base.clone();
    preset.master_db -= 3.0;
    super::presets::preview(&mut h.app, instance, &preset, None);
    assert_eq!(gain(&h), ch.gain_db.0, "the preset plays at its own level");
    // committing another sound or undoing ends it too
    super::evolve::cancel_preview(&mut h.app);
    super::evolve::preview(&mut h.app, instance, &loud);
    assert!(h.app.synth_panel.evolve.preview_trim_db.is_some());
    super::synth_panel::commit_patch(&mut h.app, instance, preset.clone());
    assert_eq!(gain(&h), ch.gain_db.0, "a committed sound plays at its own level");
    super::evolve::preview(&mut h.app, instance, &loud);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(gain(&h), h.app.project.channels[0].gain_db.0, "undo ends the match");
}

#[test]
fn tempo_is_edited_in_the_toolbar_and_through_its_markers() {
    let mut h = Harness::new(None);
    let bpm = |h: &Harness| h.app.project.tempo[0].us_per_quarter.bpm().0;
    let node = |h: &mut Harness, text: &str| h.drawn_nodes().into_iter().find(|(t, _)| t == text).map(|(_, r)| r).unwrap_or_else(|| panic!("{text:?} not drawn"));
    // the toolbar tempo: click, type 140, Enter (stored as whole µs per quarter: ±0.001 BPM)
    let field = node(&mut h, "120.00 BPM");
    let depth = h.app.history.undo_len();
    h.click_at(field.center(), egui::PointerButton::Primary);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("140".into())]);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert!((bpm(&h) - 140.0).abs() < 1e-3, "typed tempo: {}", bpm(&h));
    assert_eq!(h.app.history.undo_len(), depth + 1);
    // dragging it is one undo step too
    let field = node(&mut h, "140.00 BPM");
    h.drag(field.center(), field.center() + egui::vec2(60.0, 0.0), egui::PointerButton::Primary);
    assert!(bpm(&h) > 140.5, "dragged faster: {}", bpm(&h));
    assert_eq!(h.app.history.undo_len(), depth + 2, "one undo step per drag");
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert!((bpm(&h) - 140.0).abs() < 1e-3);
    // the tempo marker above the playlist opens its editor (the marker row no longer takes the click)
    h.frame(vec![]);
    let marker = h.rect(super::playlist::marker_id(true, 0));
    h.click_at(marker.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t == "Tempo change"), "the Tempo change window opens");
    // the window's field (one decimal; the toolbar's has two)
    let field = node(&mut h, "140.0 BPM");
    h.click_at(field.center(), egui::PointerButton::Primary);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("96".into())]);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    let apply = node(&mut h, "Apply");
    h.click_at(apply.center(), egui::PointerButton::Primary);
    assert!((bpm(&h) - 96.0).abs() < 1e-3, "set through the marker: {}", bpm(&h));
    // the time-signature marker opens its editor as well
    h.frame(vec![]);
    let meter = h.rect(super::playlist::marker_id(false, 0));
    h.click_at(meter.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t == "Time signature"), "the Time signature window opens");
}

#[test]
fn right_clicking_a_slider_opens_its_menu_and_keeps_the_value() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let instance = h.app.project.channels[0].instrument.id;
    let cutoff = rawdawg_types::ParamId(rawdawg_synthesizer::params::FILTER_CUTOFF);
    let value = |h: &Harness| h.app.synth_mirrors[&instance].param(cutoff).unwrap();
    // bring the basic controls into view
    let label = |h: &mut Harness| h.drawn_nodes().into_iter().filter(|(t, _)| t == "Cutoff").map(|(_, r)| r).min_by(|a, b| a.top().total_cmp(&b.top()));
    let into_view = |h: &mut Harness| {
        for _ in 0..40 {
            match label(h) {
                Some(r) if r.bottom() < H - 80.0 && r.top() > 120.0 => return r,
                _ => h.scroll(egui::pos2(W * 0.5, H * 0.6), -120.0),
            }
        }
        panic!("Cutoff never came into view")
    };
    let l = into_view(&mut h);
    // the slider sits between its label and its readout in the grid row
    let readout = |h: &mut Harness, l: egui::Rect| {
        h.drawn_nodes()
            .into_iter()
            .filter(|(t, r)| t != "Cutoff" && (r.center().y - l.center().y).abs() < 4.0 && r.left() > l.right())
            .map(|(_, r)| r)
            .min_by(|a, b| a.left().total_cmp(&b.left()))
            .expect("the readout")
    };
    let rd = readout(&mut h, l);
    let on_slider = egui::pos2((l.right() + rd.left()) * 0.5, l.center().y);
    // (sanity: a left click there does move it, so the right-click below hits the slider)
    let original = value(&h);
    h.click_at(on_slider, egui::PointerButton::Primary);
    assert_ne!(value(&h), original, "the point is on the Cutoff slider");
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(value(&h), original);
    let before = value(&h);
    let depth = h.app.history.undo_len();
    h.click_at(on_slider, egui::PointerButton::Secondary);
    h.frame(vec![]);
    assert_eq!(value(&h), before, "a right-click does not move the slider");
    assert_eq!(h.app.history.undo_len(), depth, "and adds no undo step");
    let texts = h.drawn_texts();
    for entry in ["Create automation clip", "MIDI learn (then move a controller)", "Reset to default"] {
        assert!(texts.iter().any(|t| t == entry), "the menu offers {entry:?}");
    }
    // the menu works: an automation clip for Cutoff
    let create = h.drawn_nodes().into_iter().find(|(t, _)| t == "Create automation clip").map(|(_, r)| r).unwrap();
    h.click_at(create.center(), egui::PointerButton::Primary);
    assert!(h.app.project.automation.iter().any(|c| c.target.instance_id == instance && c.target.param_id == cutoff.0), "Cutoff curve created");
    // a left drag still moves it
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let l = into_view(&mut h);
    let rd = readout(&mut h, l);
    let start = egui::pos2((l.right() + rd.left()) * 0.5, l.center().y);
    let v0 = value(&h);
    h.drag(start, start + egui::vec2(-30.0, 0.0), egui::PointerButton::Primary);
    assert!(value(&h) < v0, "the primary button still drags it");
}

#[test]
fn effect_sliders_and_dropdowns_open_their_menu_on_right_click_without_changing() {
    let mut h = Harness::new(None);
    let master = h.app.project.mixer.master_id;
    let mut inst = rawdawg_project::Instance::native("native.fx.delay", serde_json::Value::Null);
    inst.display_name = "Delay".into();
    let id = inst.id;
    h.app.apply(rawdawg_project::Command::AddInsert { mixer_id: master, instance: inst, index: None });
    h.app.editor_view = EditorView::Effect;
    h.app.effect_editor = Some(id);
    h.frame(vec![]);
    h.frame(vec![]);
    let state = |h: &Harness| h.app.project.mixer_channel(master).unwrap().inserts[0].state.clone();
    let node = |h: &mut Harness, text: &str| h.drawn_nodes().into_iter().filter(|(t, _)| t == text).map(|(_, r)| r).min_by(|a, b| a.top().total_cmp(&b.top()));
    let into_view = |h: &mut Harness, text: &str| {
        for _ in 0..40 {
            match node(h, text) {
                Some(r) if r.bottom() < H - 80.0 && r.top() > 120.0 => return r,
                _ => h.scroll(egui::pos2(W * 0.5, H * 0.6), -120.0),
            }
        }
        panic!("{text} never came into view")
    };
    // Feedback: the slider between its label and its readout
    let l = into_view(&mut h, "Feedback");
    let rd = h
        .drawn_nodes()
        .into_iter()
        .filter(|(t, r)| t != "Feedback" && (r.center().y - l.center().y).abs() < 4.0 && r.left() > l.right() + 30.0)
        .map(|(_, r)| r)
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .expect("readout");
    let on_slider = egui::pos2((l.right() + rd.left()) * 0.5, l.center().y);
    let before = state(&h);
    let depth = h.app.history.undo_len();
    h.click_at(on_slider, egui::PointerButton::Secondary);
    h.frame(vec![]);
    assert_eq!(state(&h), before, "Feedback keeps its value");
    assert_eq!(h.app.history.undo_len(), depth);
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "Create automation clip") && texts.iter().any(|t| t == "Modulate with an LFO clip"), "the menu is open");
    // close it (Escape), then the Mode dropdown: its menu, not its list
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    let mode = into_view(&mut h, "Mode");
    let combo = h
        .drawn_nodes()
        .into_iter()
        .filter(|(t, r)| t != "Mode" && (r.center().y - mode.center().y).abs() < 6.0 && r.left() > mode.right())
        .map(|(_, r)| r)
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .expect("the Mode dropdown");
    h.click_at(combo.center(), egui::PointerButton::Secondary);
    h.frame(vec![]);
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "Create automation clip"), "the dropdown's menu opens");
    let choices = ["Stereo", "Ping-pong", "Tape", "Multitap", "Reverse"];
    let listed = choices.iter().filter(|c| texts.iter().any(|t| t == **c)).count();
    assert!(listed <= 1, "its list of choices does not open as well ({listed} choices drawn)");
    assert_eq!(state(&h), before);
}

#[test]
fn a_synth_channel_can_be_added_from_the_rack_and_the_browser_even_after_deleting_the_last() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Rack;
    h.frame(vec![]);
    let node = |h: &mut Harness, text: &str| h.drawn_nodes().into_iter().find(|(t, _)| t == text).map(|(_, r)| r).unwrap_or_else(|| panic!("{text:?} not drawn"));
    // delete the only synth: the rack is empty and says how to add one
    rack_menu(&mut h, 0, "Delete channel (undoable)");
    assert!(h.app.project.channels.is_empty());
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t.starts_with("No channels yet")), "the empty rack says what to do");
    // + Synth brings one back, selected and playable
    let plus = node(&mut h, "+ Synth");
    h.click_at(plus.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.channels.len(), 1);
    let ch = h.app.project.channels[0].clone();
    assert_eq!(ch.instrument.type_id.as_str(), rawdawg_types::ids::native_types::SYNTH);
    assert_eq!(h.app.selected_channel, Some(ch.id), "the new channel is selected");
    h.app.typing_enabled = true;
    h.key_event(egui::Key::Z, true, false, egui::Modifiers::NONE);
    h.key_event(egui::Key::Z, false, false, egui::Modifiers::NONE);
    assert!(!h.app.live_log.is_empty(), "the keys play it");
    // its Synth view opens (a mirror exists for the new instrument)
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t == &format!("rawDAWg Synth — {}", ch.name)), "the synth panel shows the new channel");
    // the browser entry adds another one, below the selected channel
    let entry = node(&mut h, "rawDAWg Synth");
    h.click_at(entry.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.channels.len(), 2);
    assert_eq!(h.app.project.channels[1].name, "Synth 2");
    assert_eq!(h.app.selected_channel, Some(h.app.project.channels[1].id));
    // each add is one undo step
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.app.project.channels.len(), 1);
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
}

#[test]
fn after_randomize_the_controls_show_the_new_sound_and_a_tweak_keeps_the_rest() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let instance = h.app.project.channels[0].instrument.id;
    let saved = |h: &Harness| -> rawdawg_synthesizer::Patch { serde_json::from_value(h.app.project.channels[0].instrument.state.clone()).unwrap() };
    let before = saved(&h);
    // Randomize sound, as a user clicks it
    let randomize = h.scroll_into_view("Randomize sound", |h| h.node("Randomize sound"));
    h.click_at(randomize.center(), egui::PointerButton::Primary);
    let randomized = saved(&h);
    assert_ne!(randomized, before, "Randomize changed the sound");
    // the panel shows the new sound: its mirror is the saved patch
    assert_eq!(h.app.synth_mirrors[&instance].patch(), &randomized, "the controls show the randomized values");
    // touch only Attack (its slider under its name in the envelope section)
    let attack_slider = |h: &mut Harness| {
        let l = h.node("Attack")?;
        h.drawn_nodes().into_iter().filter(|(t, r)| t == "Attack" && r.top() > l.bottom() - 1.0).map(|(_, r)| r).next()
    };
    h.scroll_into_view("the Attack slider", attack_slider);
    let l = h.node("Attack").unwrap();
    let slider = h
        .drawn_nodes()
        .into_iter()
        .filter(|(t, r)| t == "Attack" && r.top() > l.bottom() - 1.0 && r.top() < l.bottom() + 30.0)
        .map(|(_, r)| r)
        .min_by(|a, b| a.top().total_cmp(&b.top()))
        .expect("the Attack slider under its name");
    let p = slider.center();
    h.drag(p, p + egui::vec2(15.0, 0.0), egui::PointerButton::Primary);
    let after = saved(&h);
    assert_ne!(after.amp_env.attack_s, randomized.amp_env.attack_s, "Attack changed");
    let mut expected = randomized.clone();
    expected.amp_env.attack_s = after.amp_env.attack_s;
    assert_eq!(after, expected, "nothing but Attack changed; resonance stays {}", randomized.filter.resonance);
}

#[test]
fn drawing_past_the_end_grows_the_pattern_and_its_menu_opens_on_a_left_click() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::PianoRoll;
    h.frame(vec![]);
    let pid = h.app.project.selected_pattern.unwrap();
    let len = |h: &Harness| h.app.project.pattern(pid).unwrap().length_ticks.0;
    assert_eq!(len(&h), 3840, "a new pattern is one bar");
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    // a click in bar 3: a note there, and the pattern grows to three bars (one undo step)
    let depth = h.app.history.undo_len();
    let p = super::piano_roll::grid_point(&h.app.piano_roll, surface, 2 * 3840 + 60, 60.5);
    h.click_at(p, egui::PointerButton::Primary);
    assert_eq!(len(&h), 3 * 3840, "grew to 3 bars");
    assert!(h.lane_notes().iter().any(|n| n.tick.0 >= 2 * 3840 && n.pitch == 60), "the note is in bar 3");
    assert!(h.app.status_line.contains("3 bars"), "{}", h.app.status_line);
    assert_eq!(h.app.history.undo_len(), depth + 1);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(len(&h), 3840, "undo takes note and length back together");
    assert!(h.lane_notes().is_empty());
    // stretching a note across the end grows it too, instead of clipping the note
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    let start = super::piano_roll::grid_point(&h.app.piano_roll, surface, 3840 - 480 + 30, 62.5);
    let end = super::piano_roll::grid_point(&h.app.piano_roll, surface, 3840 + 960, 62.5);
    h.drag(start, end, egui::PointerButton::Primary);
    let n = h.lane_notes();
    assert_eq!(n.len(), 1);
    assert!(n[0].end_tick().0 > 3840, "the note crosses the old end: {:?}", n[0]);
    assert_eq!(len(&h), 2 * 3840, "and the pattern grew to hold it");
    // the pattern's … menu opens on a left click and sets the length
    let dots = h.drawn_nodes().into_iter().filter(|(t, _)| t == "…").map(|(_, r)| r).min_by(|a, b| a.top().total_cmp(&b.top())).expect("the pattern … button");
    h.click_at(dots.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t == "Length: 2.00 bars"), "the menu opens on a left click");
    let four = h.drawn_nodes().into_iter().find(|(t, _)| t == "4").map(|(_, r)| r).expect("the 4 bars choice");
    h.click_at(four.center(), egui::PointerButton::Primary);
    assert_eq!(len(&h), 4 * 3840, "set to 4 bars");
}

#[test]
fn midi_export_follows_the_scope_and_refuses_an_empty_file() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-midi-scope-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut h = Harness::new(None);
    // three notes in the pattern, nothing on the playlist
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    let notes = [60u8, 64, 67]
        .iter()
        .enumerate()
        .map(|(i, p)| rawdawg_project::Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: rawdawg_types::NoteId::new(),
            tick: Tick(i as i64 * 480),
            duration_ticks: Tick(240),
            pitch: *p,
            velocity: 0.8,
            channel: 0,
        })
        .collect();
    h.app.apply(rawdawg_project::Command::AddNotes { pattern_id: pid, channel_id: cid, notes });
    assert!(h.app.project.clips.is_empty());
    h.app.export.open = true;
    // a typed .mid name is kept as typed; the audio and MIDI files are derived from it
    h.app.export.path = root.join("rec.mid").display().to_string();
    h.frame(vec![]);
    h.frame(vec![]);
    assert!(h.app.export.path.ends_with("rec.mid"), "the field is not rewritten while typing: {}", h.app.export.path);
    assert_eq!(super::export::midi_path(&h.app).unwrap(), root.join("rec.mid"));
    assert_eq!(super::export::audio_path(&h.app).unwrap(), root.join("rec.wav"));
    let click = |h: &mut Harness, text: &str| {
        let r = h.drawn_nodes().into_iter().find(|(t, _)| t == text).map(|(_, r)| r).unwrap_or_else(|| panic!("{text:?} not drawn"));
        h.click_at(r.center(), egui::PointerButton::Primary);
    };
    // Song scope: the playlist is empty, so nothing is written and the dialog says why
    click(&mut h, "Song");
    click(&mut h, "Export MIDI (type 1)");
    assert!(h.app.export.last_result.as_deref().is_some_and(|r| r.starts_with("Nothing to export")), "{:?}", h.app.export.last_result);
    assert!(!root.join("rec.mid").exists(), "no empty file");
    // Pattern scope: the selected pattern's notes
    click(&mut h, "Pattern");
    click(&mut h, "Export MIDI (type 1)");
    let bytes = std::fs::read(root.join("rec.mid")).expect("written");
    let back = rawdawg_project::smf::import(&bytes, "rec").unwrap();
    let pitches: Vec<u8> = back.tracks.iter().flat_map(|t| t.notes.iter().map(|n| n.pitch)).collect();
    assert_eq!(pitches.len(), 3, "the three notes: {pitches:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn export_asks_before_replacing_and_its_path_belongs_to_the_project() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-export-overwrite-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut h = Harness::new(None);
    h.app.new_project();
    h.app.save_project_as(root.join("A.rawdawg"));
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    h.app.apply(rawdawg_project::Command::AddNotes {
        pattern_id: pid,
        channel_id: cid,
        notes: vec![rawdawg_project::Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: rawdawg_types::NoteId::new(),
            tick: Tick(0),
            duration_ticks: Tick(240),
            pitch: 60,
            velocity: 0.8,
            channel: 0,
        }],
    });
    h.app.export.open = true;
    h.app.export.song = false;
    h.frame(vec![]);
    let shared = root.join("mix");
    h.app.export.path = shared.display().to_string();
    h.frame(vec![]);
    let click = |h: &mut Harness, text: &str| {
        let r = h.drawn_nodes().into_iter().find(|(t, _)| t == text).map(|(_, r)| r).unwrap_or_else(|| panic!("{text:?} not drawn"));
        h.click_at(r.center(), egui::PointerButton::Primary);
    };
    click(&mut h, "Export MIDI (type 1)");
    let first = std::fs::read(root.join("mix.mid")).expect("written");
    // another project: the dialog proposes that project's own file, not project A's
    h.app.save_project_checked();
    h.app.new_project();
    h.app.save_project_as(root.join("B.rawdawg"));
    h.frame(vec![]);
    assert!(h.app.export.path.contains("B.rawdawg"), "the path follows the open project: {}", h.app.export.path);
    // point it at A's file on purpose: replacing it needs a confirmation
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    h.app.apply(rawdawg_project::Command::AddNotes {
        pattern_id: pid,
        channel_id: cid,
        notes: vec![rawdawg_project::Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: rawdawg_types::NoteId::new(),
            tick: Tick(480),
            duration_ticks: Tick(960),
            pitch: 72,
            velocity: 0.5,
            channel: 0,
        }],
    });
    h.app.export.path = shared.display().to_string();
    h.frame(vec![]);
    click(&mut h, "Export MIDI (type 1)");
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t.contains("already exists. Replace?")), "it asks");
    assert_eq!(std::fs::read(root.join("mix.mid")).unwrap(), first, "nothing replaced yet");
    click(&mut h, "Keep the existing file");
    assert_eq!(std::fs::read(root.join("mix.mid")).unwrap(), first, "kept");
    click(&mut h, "Export MIDI (type 1)");
    click(&mut h, "Replace");
    assert_ne!(std::fs::read(root.join("mix.mid")).unwrap(), first, "replaced after confirming");
    // audio export asks the same way
    std::fs::write(root.join("mix.wav"), b"old").unwrap();
    // the button (the window title says "Export" too)
    let button = h.drawn_nodes().into_iter().filter(|(t, _)| t == "Export").map(|(_, r)| r).max_by(|a, b| a.top().total_cmp(&b.top())).unwrap();
    h.click_at(button.center(), egui::PointerButton::Primary);
    assert!(!h.app.export.running(), "waits for the answer");
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t.contains("mix.wav already exists")));
    click(&mut h, "Keep the existing file");
    assert_eq!(std::fs::read(root.join("mix.wav")).unwrap(), b"old");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ctrl_shift_z_redoes_and_ctrl_z_undoes() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Rack;
    h.frame(vec![]);
    let cid = h.app.selected_channel.unwrap();
    // two separate edits: a sequence where undo and redo give different results
    for step in [0usize, 4] {
        let r = h.rect(egui::Id::unique(("step", cid, step)));
        h.click_at(r.center(), egui::PointerButton::Primary);
    }
    assert_eq!(h.lane_notes().len(), 2);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.lane_notes().len(), 1, "Ctrl+Z undoes the second note");
    h.key(egui::Key::Z, egui::Modifiers::CTRL | egui::Modifiers::SHIFT);
    assert_eq!(h.lane_notes().len(), 2, "Ctrl+Shift+Z redoes it (undoing again would leave none)");
    assert!(h.app.status_line.starts_with("Redid"), "{}", h.app.status_line);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    h.key(egui::Key::Y, egui::Modifiers::CTRL);
    assert_eq!(h.lane_notes().len(), 2, "Ctrl+Y redoes too");
}

#[test]
fn projects_saved_under_a_relative_name_are_remembered_by_their_absolute_path() {
    // the tests run in crates/app: a relative name lands in the workspace's target folder
    let rel_dir = PathBuf::from(format!("../../target/rawdawg-relative-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&rel_dir);
    std::fs::create_dir_all(&rel_dir).unwrap();
    let mut h = Harness::new(None);
    h.app.new_project();
    h.app.save_project_as(rel_dir.join("MySong"));
    let remembered = h.app.prefs.recent_projects[0].clone();
    assert!(remembered.is_absolute(), "{}", remembered.display());
    assert!(!remembered.components().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir)), "one spelling: {}", remembered.display());
    assert!(remembered.join("project.json").is_file(), "it points at the saved project");
    assert!(h.app.project_path.as_ref().is_some_and(|p| p.is_absolute()));
    // the same project opened again through a relative path is one entry, not two
    h.app.open_project(rel_dir.join("MySong.rawdawg"));
    assert_eq!(h.app.prefs.recent_projects.iter().filter(|p| **p == remembered).count(), 1);
    assert_eq!(h.app.prefs.recent_projects[0], remembered);
    // old relative entries: kept (made absolute) when they still resolve, dropped otherwise
    let mut prefs = crate::prefs::Preferences { recent_projects: vec![rel_dir.join("MySong.rawdawg"), PathBuf::from("Nowhere.rawdawg"), remembered.clone()], ..Default::default() };
    prefs.normalize_recent();
    assert_eq!(prefs.recent_projects, vec![remembered.clone()]);
    let _ = std::fs::remove_dir_all(&rel_dir);
}

#[test]
fn a_tempo_change_lands_in_the_bar_that_was_right_clicked() {
    let mut h = Harness::new(None);
    h.frame(vec![]);
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    let marker = h.rect(super::playlist::marker_id(true, 0));
    // just right of the bar 4 line (tick 3 × 3840), on the marker row
    let x = super::playlist::lane_point(&h.app.playlist, surface, 3 * 3840 + 120, 0).x;
    let at = egui::pos2(x, marker.center().y);
    h.click_at(at, egui::PointerButton::Secondary);
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t == "At bar 4"), "the menu names bar 4");
    // the entry sits to the right; moving there must not change the bar
    let entry = h.drawn_nodes().into_iter().find(|(t, _)| t == "Add tempo change here").map(|(_, r)| r).unwrap();
    h.move_to(egui::pos2(entry.center().x + 80.0, entry.center().y));
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t == "At bar 4"), "the heading stays at bar 4 while the pointer moves");
    h.click_at(entry.center(), egui::PointerButton::Primary);
    let ticks: Vec<i64> = h.app.project.tempo.iter().map(|t| t.tick.0).collect();
    assert_eq!(ticks, vec![0, 3 * 3840], "the new marker is at bar 4");
}

#[test]
fn randomize_starts_from_a_different_seed_every_launch() {
    // two launches: the first Randomize seeds differ (they were equal on every launch)
    let firsts: Vec<u64> = (0..2).map(|_| super::evolve::next_seed(&mut super::evolve::EvolveState::new())).collect();
    assert_ne!(firsts[0], firsts[1], "a new launch is a new sequence");
    // within one launch the sequence still moves on
    let mut st = super::evolve::EvolveState::new();
    let (a, b) = (super::evolve::next_seed(&mut st), super::evolve::next_seed(&mut st));
    assert_ne!(a, b);
    // the rack randomizer too: the same project, reopened in two launches, randomizes differently
    let mut project = Harness::new(None).app.project.clone();
    let master = project.mixer.master_id;
    let inst = rawdawg_project::Instance::native("native.fx.delay", serde_json::Value::Null);
    project.mixer.channels.iter_mut().find(|m| m.id == master).unwrap().inserts.push(inst);
    let rack_after = || {
        let mut h = Harness::new(None);
        // as the app starts: no seed yet, drawn from launch entropy on first use
        h.app.mixer.seed = 0;
        h.app.project = project.clone();
        h.app.rebuild_mirrors();
        super::mixer::randomize_rack(&mut h.app, master);
        h.app.project.mixer_channel(master).unwrap().inserts[0].state.clone()
    };
    assert_ne!(rack_after(), rack_after(), "Randomize rack differs between launches");
}

#[test]
fn drawing_one_note_is_one_undo_step() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::PianoRoll;
    h.frame(vec![]);
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    let depth = h.app.history.undo_len();
    // press and drag right four sixteenths
    let from = super::piano_roll::grid_point(&h.app.piano_roll, surface, 30, 60.5);
    let to = super::piano_roll::grid_point(&h.app.piano_roll, surface, 4 * 240 + 30, 60.5);
    h.drag(from, to, egui::PointerButton::Primary);
    let n = h.lane_notes();
    assert_eq!(n.len(), 1);
    assert!(n[0].duration_ticks.0 >= 3 * 240, "the drag set its length: {:?}", n[0]);
    assert_eq!(h.app.history.undo_len(), depth + 1, "one undo step for the note");
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert!(h.lane_notes().is_empty(), "one Ctrl+Z removes it (it used to shrink it first)");
    // a plain click draws one note, one step too
    let p = super::piano_roll::grid_point(&h.app.piano_roll, surface, 960 + 30, 62.5);
    h.click_at(p, egui::PointerButton::Primary);
    assert_eq!(h.lane_notes().len(), 1);
    assert_eq!(h.app.history.undo_len(), depth + 1);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert!(h.lane_notes().is_empty());
}

#[test]
fn save_and_close_on_a_new_project_closes_after_the_save_as() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-save-close-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut h = Harness::new(None);
    h.app.new_project();
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    h.app.apply(rawdawg_project::Command::AddNotes {
        pattern_id: pid,
        channel_id: cid,
        notes: vec![rawdawg_project::Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: rawdawg_types::NoteId::new(),
            tick: Tick(0),
            duration_ticks: Tick(240),
            pitch: 60,
            velocity: 0.8,
            channel: 0,
        }],
    });
    let click = |h: &mut Harness, text: &str| {
        h.frame(vec![]);
        h.frame(vec![]);
        let r = h.drawn_nodes().into_iter().find(|(t, _)| t == text).map(|(_, r)| r).unwrap_or_else(|| panic!("{text:?} not drawn"));
        h.click_at(r.center(), egui::PointerButton::Primary);
    };
    // the close request found unsaved changes: Save and close → Save As (cancelled first)
    h.app.files.close_prompt = true;
    click(&mut h, "Save and close");
    assert!(!h.app.files.closing, "not yet: there is no folder to save to");
    let save_as = super::save_as::viewport_id();
    h.window_click(save_as, "Cancel");
    assert!(!h.app.files.closing && !h.app.files.close_after_save, "cancelled: rawDAWg stays open");
    // again, and this time save
    h.app.files.close_prompt = true;
    click(&mut h, "Save and close");
    h.settle_save_as();
    h.app.files.save_as.name = root.join("closetest").display().to_string();
    h.window_click(save_as, "Save");
    assert!(!h.app.history.is_dirty(), "saved");
    assert!(root.join("closetest.rawdawg/project.json").is_file());
    // (once the save's tidy-up reported: a replaced project would go to the trash first)
    h.settle_trash();
    assert!(h.app.files.closing, "and rawDAWg closes, as asked");
    let closes = |h: &Harness, id| h.windows.borrow().commands.get(&id).is_some_and(|c| c.iter().any(|c| matches!(c, egui::ViewportCommand::Close)));
    assert!(closes(&h, egui::ViewportId::ROOT), "the main window is the one asked to close");
    assert!(!closes(&h, save_as));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn with_audio_off_the_ruler_seeks_and_clips_split_at_the_playhead_or_where_right_clicked() {
    let mut h = Harness::new(Some("../../fixtures/demo-song.rawdawg"));
    assert!(!matches!(h.app.audio, super::AudioState::Running(_)), "no engine in this test (like --no-audio)");
    h.frame(vec![]);
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    // the first clip of the first track
    let track = h.app.project.tracks[0].id;
    let clip = h.app.project.clips.iter().filter(|c| c.track_id == track).min_by_key(|c| c.start_tick.0).unwrap().clone();
    let inside = clip.start_tick.0 + clip.length_ticks.0 / 2;
    // click the ruler above it: the playhead moves there
    let x = super::playlist::lane_point(&h.app.playlist, surface, inside, 0).x;
    h.click_at(egui::pos2(x, surface.min.y + 6.0), egui::PointerButton::Primary);
    let at = h.app.playhead_tick().unwrap();
    assert!((at - inside).abs() <= 240, "seeked without audio: {at} vs {inside}");
    // select the clip and split it at the playhead
    h.app.playlist.selection.clear();
    h.app.playlist.selection.insert(clip.id);
    let clips = h.app.project.clips.len();
    let split = h.drawn_nodes().into_iter().find(|(t, _)| t == "Split at playhead").map(|(_, r)| r).expect("the toolbar button");
    h.click_at(split.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.clips.len(), clips + 1, "split: {}", h.app.status_line);
    let left = h.app.project.clips.iter().find(|c| c.id == clip.id).unwrap();
    assert_eq!(left.end_tick().0, at, "at the playhead");
    // right-click the right half: "Split here" splits where the right-click was
    let right = h.app.project.clips.iter().find(|c| c.track_id == track && c.start_tick.0 == at).unwrap().clone();
    let here = right.start_tick.0 + right.length_ticks.0 / 2;
    let p = super::playlist::lane_point(&h.app.playlist, surface, here, 0);
    h.click_at(p, egui::PointerButton::Secondary);
    h.frame(vec![]);
    let entry = h.drawn_nodes().into_iter().find(|(t, _)| t.starts_with("Split here")).map(|(_, r)| r).expect("Split here is offered");
    h.click_at(entry.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.clips.len(), clips + 2, "split again: {}", h.app.status_line);
    let ends: Vec<i64> = h.app.project.clips.iter().filter(|c| c.track_id == track).map(|c| c.end_tick().0).collect();
    assert!(ends.iter().any(|e| (e - here).abs() <= 240), "split where right-clicked: {ends:?} vs {here}");
}

fn open_mixer_rename_dialog(h: &mut Harness, channel_name: &str, double_click: bool) -> egui::Rect {
    h.app.editor_view = EditorView::Mixer;
    h.frame(vec![]);
    let strip = h.drawn_nodes().into_iter().filter(|(t, _)| t == channel_name).map(|(_, r)| r).max_by(|a, b| a.top().total_cmp(&b.top())).unwrap();
    if double_click {
        h.click_at(strip.center(), egui::PointerButton::Primary);
        h.click_at(strip.center(), egui::PointerButton::Primary);
    } else {
        h.click_at(strip.center(), egui::PointerButton::Secondary);
        let rename = h.node("Rename").expect("strip context menu");
        h.click_at(rename.center(), egui::PointerButton::Primary);
    }
    // Let the newly opened window finish its initial sizing frame.
    h.frame(vec![]);
    strip
}

#[test]
fn mixer_rename_dialog_commits_on_enter_and_button_and_undoes_cleanly() {
    let mut h = Harness::new(None);
    h.app.typing_enabled = true;
    h.app.live_log.clear();

    // 1. Context menu → type → Enter commits in one undo step without triggering typing notes.
    let strip = open_mixer_rename_dialog(&mut h, "Insert 1", false);
    let title = h.node("Rename channel").expect("dialog is open");
    assert!((title.center().x - W * 0.5).abs() < 120.0 && (title.center().y - H * 0.5).abs() < 120.0, "dialog appears centered in the window, not top-left: {title:?}");
    let depth = h.app.history.undo_len();
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Key { key: egui::Key::Z, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }, egui::Event::Text("Drums".into())]);
    assert!(h.app.live_log.is_empty(), "keys typed in the dialog do not trigger typing notes");
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(h.app.project.mixer.channels[1].name, "Drums");
    assert_eq!(h.app.history.undo_len(), depth + 1);
    assert!(h.node("Rename channel").is_none(), "dialog closed after Enter");
    // The strip stays a normal control and undo restores the old name.
    h.click_at(strip.center(), egui::PointerButton::Secondary);
    assert!(h.node("Rename").is_some());
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    h.app.undo();
    assert_eq!(h.app.project.mixer.channels[1].name, "Insert 1");

    // 2. Double-click → type → Rename button commits in one undo step.
    let mut h = Harness::new(None);
    open_mixer_rename_dialog(&mut h, "Insert 1", true);
    assert!(h.node("Rename channel").is_some(), "double-click opened the rename dialog");
    let depth = h.app.history.undo_len();
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Vocals".into())]);
    let btn = h.node("Rename").expect("Rename confirm button");
    h.click_at(btn.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.mixer.channels[1].name, "Vocals");
    assert_eq!(h.app.history.undo_len(), depth + 1);
    assert!(h.node("Rename channel").is_none(), "dialog closed after clicking Rename");
}

#[test]
fn mixer_rename_dialog_cancels_on_escape_and_cancel_and_rejects_empty_names() {
    let mut h = Harness::new(None);
    h.app.held_notes.track(&TimedEvent::note_on(0, rawdawg_types::events::EventSource::Mouse, 0, 1, 60, 0.8));

    // 1. Escape cancels the dialog without committing or triggering panic.
    open_mixer_rename_dialog(&mut h, "Insert 1", false);
    let depth = h.app.history.undo_len();
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Draft".into())]);
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.node("Rename channel").is_none(), "Escape closed the dialog");
    assert_eq!(h.app.project.mixer.channels[1].name, "Insert 1");
    assert_eq!(h.app.history.undo_len(), depth);
    assert!(h.app.held_notes.contains(60), "Escape closed the dialog instead of triggering panic");

    // 2. Cancel button discards edits.
    open_mixer_rename_dialog(&mut h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Draft".into())]);
    let cancel = h.node("Cancel").expect("Cancel button");
    h.click_at(cancel.center(), egui::PointerButton::Primary);
    assert!(h.node("Rename channel").is_none());
    assert_eq!(h.app.project.mixer.channels[1].name, "Insert 1");

    // 3. Whitespace-only name cannot be confirmed by Enter.
    open_mixer_rename_dialog(&mut h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("   ".into())]);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert!(h.node("Rename channel").is_some(), "empty name keeps the dialog open");
    assert_eq!(h.app.project.mixer.channels[1].name, "Insert 1");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.node("Rename channel").is_none());
}

#[test]
fn mixer_rename_dialog_survives_fader_drag_and_editor_switch_with_separate_undo() {
    let mut h = Harness::new(None);
    let strip = open_mixer_rename_dialog(&mut h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Vocals".into())]);

    // Dragging the channel's fader keeps the dialog open and records its own undo step.
    let fader = h
        .accessibility_nodes()
        .iter()
        .filter(|n| n.role() == egui::Role::Slider && n.min_numeric_value() == Some(-60.0) && n.max_numeric_value() == Some(12.0))
        .map(Harness::node_rect)
        .find(|r| strip.x_range().contains(r.center().x))
        .expect("the channel's fader");
    let gain = h.app.project.mixer.channels[1].gain_db;
    let depth = h.app.history.undo_len();
    h.drag(fader.center(), egui::pos2(fader.center().x, fader.bottom() - 10.0), egui::PointerButton::Primary);
    assert_ne!(h.app.project.mixer.channels[1].gain_db, gain);
    assert_eq!(h.app.project.mixer.channels[1].name, "Insert 1", "not committed yet");
    assert!(h.node("Rename channel").is_some(), "dialog survives dragging the fader");

    // Switching to another editor keeps the dialog open; confirming commits as a second undo step.
    let rack = h.node("Rack").unwrap().center();
    h.click_at(rack, egui::PointerButton::Primary);
    assert!(h.app.editor_view == EditorView::Rack);
    assert!(h.node("Rename channel").is_some(), "dialog survives leaving the mixer");
    let btn = h.node("Rename").expect("Rename confirm button");
    h.click_at(btn.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.mixer.channels[1].name, "Vocals");
    assert_eq!(h.app.history.undo_len(), depth + 2);
    h.app.undo();
    assert_eq!(h.app.project.mixer.channels[1].name, "Insert 1");
    assert_ne!(h.app.project.mixer.channels[1].gain_db, gain);
    h.app.undo();
    assert_eq!(h.app.project.mixer.channels[1].gain_db, gain);
}

#[test]
fn mixer_rename_dialog_handles_ime_composition_and_closes_when_channel_is_deleted() {
    let mut h = Harness::new(None);
    open_mixer_rename_dialog(&mut h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Ime(egui::ImeEvent::Preedit { text: "ka".into(), active_range_chars: None })]);
    assert!(h.ctx.memory(|m| m.focused().is_some()), "IME preedit keeps focus in the dialog");
    h.frame(vec![egui::Event::Ime(egui::ImeEvent::Preedit { text: String::new(), active_range_chars: None }), egui::Event::Ime(egui::ImeEvent::Commit("Song".into()))]);
    assert!(h.ctx.memory(|m| m.focused().is_some()));
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(h.app.project.mixer.channels[1].name, "Song");

    // If the target channel disappears while the dialog is open, the dialog closes cleanly.
    let plus = h.drawn_nodes().into_iter().find(|(t, _)| t == "+ Bus").unwrap().1;
    h.click_at(plus.center(), egui::PointerButton::Primary);
    open_mixer_rename_dialog(&mut h, "Bus 2", false);
    assert!(h.node("Rename channel").is_some());
    h.app.undo();
    h.frame(vec![]);
    assert!(h.node("Rename channel").is_none(), "dialog closed after its channel was removed");
}

#[test]
fn mixer_rename_dialog_closes_on_project_switch_and_survives_failed_open() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-mixer-rename-project-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let source = root.join("Source.rawdawg");
    let copy = root.join("Copy.rawdawg");

    let mut h = Harness::new(None);
    h.app.new_project();
    h.app.save_project_as(source.clone());
    h.app.save_project_as(copy.clone());
    assert!(h.app.open_project_checked(source.clone()));

    open_mixer_rename_dialog(&mut h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Source draft".into())]);
    assert!(h.node("Rename channel").is_some());

    // A failed open preserves the current project and its rename draft.
    assert!(!h.app.open_project_checked(root.join("Missing.rawdawg")));
    h.frame(vec![]);
    assert!(h.node("Rename channel").is_some(), "failed open keeps the dialog open");
    assert!(h.drawn_texts().iter().any(|t| t == "Source draft"), "draft preserved after failed open");

    // Opening Copy (which shares the same channel IDs from Save As) clears Source's rename dialog.
    assert!(h.app.open_project_checked(copy.clone()));
    h.frame(vec![]);
    assert!(h.node("Rename channel").is_none(), "switching projects closes the old rename dialog");
    assert_eq!(h.app.project.mixer.channels[1].name, "Insert 1");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn mixer_rename_dialog_drops_provisional_ime_preedit_and_keeps_draft_on_rejected_edit() {
    let mut h = Harness::new(None);

    // 1. Clicking Rename while IME preedit is active commits confirmed text only, never preedit.
    open_mixer_rename_dialog(&mut h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Vocals".into())]);
    h.frame(vec![egui::Event::Ime(egui::ImeEvent::Preedit { text: "ka".into(), active_range_chars: None })]);
    let btn = h.node("Rename").expect("Rename confirm button");
    h.click_at(btn.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.mixer.channels[1].name, "Vocals");
    assert!(h.node("Rename channel").is_none());

    // 2. If a command is rejected (e.g. an active history gesture), the dialog keeps its draft open.
    open_mixer_rename_dialog(&mut h, "Vocals", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Lead".into())]);
    h.app.history.begin_gesture(ANOTHER_EDIT).unwrap();
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(h.app.project.mixer.channels[1].name, "Vocals");
    assert!(h.app.status_line.contains("Edit rejected"), "{}", h.app.status_line);
    assert!(h.node("Rename channel").is_some(), "rejected rename keeps the dialog open");
    assert!(h.drawn_texts().iter().any(|t| t == "Lead"), "draft preserved after rejection");
    // Once the gesture ends, clicking Rename commits the preserved draft.
    h.app.history.commit_gesture(ANOTHER_EDIT).unwrap();
    let btn = h.node("Rename").expect("Rename confirm button");
    h.click_at(btn.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.mixer.channels[1].name, "Lead");
    assert!(h.node("Rename channel").is_none());
}

#[test]
fn mixer_rename_dialog_escape_closes_focused_save_as_before_background_rename() {
    let mut h = Harness::new(None);
    open_mixer_rename_dialog(&mut h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Draft".into())]);

    // Ctrl+S on a never-saved project opens and focuses Save As on top of Rename channel.
    h.key_event(egui::Key::S, true, false, egui::Modifiers { ctrl: true, command: true, ..Default::default() });
    h.key_event(egui::Key::S, false, false, egui::Modifiers::NONE);
    h.frame(vec![]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    // the Save As window has the keyboard: typing goes into its name field, not the rename
    let save_as = super::save_as::viewport_id();
    h.window_key(save_as, egui::Key::A, egui::Modifiers::COMMAND);
    h.window_type(save_as, "MySong");
    assert_eq!(h.app.files.save_as.name, "MySong");

    // Escape closes the focused Save As window and preserves the background Rename channel draft.
    h.window_key(save_as, egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "Escape dismissed Save As");
    assert!(h.node("Rename channel").is_some(), "background Rename channel dialog stayed open");
    assert!(h.drawn_texts().iter().any(|t| t == "Draft"), "Rename channel draft survived Escape");
    let btn = h.node("Rename").expect("Rename confirm button");
    h.click_at(btn.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.mixer.channels[1].name, "Draft");
}

#[test]
fn mixer_rename_dialog_enter_and_ctrl_s_order_controls_what_is_saved() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-mixer-rename-save-order-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let project_dir = root.join("RenameDialogSave.rawdawg");

    let mut h = Harness::new(None);
    h.app.new_project();
    h.app.save_project_as(project_dir.clone());

    // 1. Text + Enter followed by Ctrl+S in one frame commits first, then saves "Vocals".
    open_mixer_rename_dialog(&mut h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Vocal".into())]);
    h.frame(vec![
        egui::Event::Text("s".into()),
        egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE },
        egui::Event::Key { key: egui::Key::S, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL },
    ]);
    assert_eq!(h.app.project.mixer.channels[1].name, "Vocals");
    assert!(!h.app.history.is_dirty());
    assert_eq!(rawdawg_project::load_project_dir(&project_dir).unwrap().mixer.channels[1].name, "Vocals");

    // 2. Shift+Enter followed by Ctrl+S commits and saves "Drums".
    open_mixer_rename_dialog(&mut h, "Vocals", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Drums".into())]);
    h.frame(vec![
        egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::SHIFT },
        egui::Event::Key { key: egui::Key::S, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL },
    ]);
    assert_eq!(h.app.project.mixer.channels[1].name, "Drums");
    assert!(!h.app.history.is_dirty());
    assert_eq!(rawdawg_project::load_project_dir(&project_dir).unwrap().mixer.channels[1].name, "Drums");

    // 3. Ctrl+S followed by Enter saves the old name first and leaves the committed rename dirty.
    open_mixer_rename_dialog(&mut h, "Drums", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Lead".into())]);
    h.frame(vec![
        egui::Event::Key { key: egui::Key::S, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL },
        egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE },
    ]);
    assert_eq!(h.app.project.mixer.channels[1].name, "Lead");
    assert!(h.app.history.is_dirty());
    assert_eq!(rawdawg_project::load_project_dir(&project_dir).unwrap().mixer.channels[1].name, "Drums");

    // 4. Ctrl+S on both sides of Enter saves the old revision first and the new name second.
    open_mixer_rename_dialog(&mut h, "Lead", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Bass".into())]);
    h.frame(vec![
        egui::Event::Key { key: egui::Key::S, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL },
        egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE },
        egui::Event::Key { key: egui::Key::S, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL },
    ]);
    assert_eq!(h.app.project.mixer.channels[1].name, "Bass");
    assert!(!h.app.history.is_dirty());
    assert_eq!(rawdawg_project::load_project_dir(&project_dir).unwrap().mixer.channels[1].name, "Bass");

    // 5. The first frame in which the Open window (its own window) holds the main window: an
    // accessibility tool's focus on the rename field and Ctrl+S, Enter, Ctrl+S save nothing (the
    // project file and the autosaves as they were) and rename nothing
    open_mixer_rename_dialog(&mut h, "Bass", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Keys".into())]);
    add_note(&mut h, 0);
    h.app.autosave_now(&project_dir);
    let (manifest, autosaves) = (std::fs::read(project_dir.join("project.json")).unwrap(), autosave_count(&project_dir));
    assert!(autosaves > 0 && h.app.history.is_dirty());
    open_window_from_the_menu(&mut h);
    let field = super::mixer::rename_field_id(h.app.project.mixer.channels[1].id).accesskit_id();
    let ctrl_s = egui::Event::Key { key: egui::Key::S, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL };
    h.frame(vec![
        egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Focus,
            target_node: field,
            target_tree: egui::accesskit::TreeId::ROOT,
            data: None,
        }),
        ctrl_s.clone(),
        egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE },
        ctrl_s,
    ]);
    h.frame(vec![]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open), "Open still holds the main window");
    assert_eq!(std::fs::read(project_dir.join("project.json")).unwrap(), manifest, "nothing saved");
    assert_eq!(autosave_count(&project_dir), autosaves, "its autosaves kept");
    assert!(h.app.history.is_dirty());
    assert_eq!(h.app.project.mixer.channels[1].name, "Bass", "nothing renamed");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none());
    // (and the rename dialog, still open, is closed: it gives the field the keyboard when it opens)
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.node("Rename channel").is_none());

    // 6. The same keys with the field still holding the keyboard when Open opens (opened
    // without a click elsewhere, as Ctrl+S in the field opens Save As): the field gives it up
    open_mixer_rename_dialog(&mut h, "Bass", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Keys".into())]);
    assert!(h.ctx.memory(|m| m.has_focus(super::mixer::rename_field_id(h.app.project.mixer.channels[1].id))), "the field has the keyboard");
    h.app.show_open_window();
    h.frame(vec![
        egui::Event::Key { key: egui::Key::S, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL },
        egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE },
        egui::Event::Key { key: egui::Key::S, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL },
    ]);
    h.frame(vec![]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open));
    assert_eq!(std::fs::read(project_dir.join("project.json")).unwrap(), manifest, "nothing saved");
    assert_eq!(autosave_count(&project_dir), autosaves, "its autosaves kept");
    assert_eq!(h.app.project.mixer.channels[1].name, "Bass", "nothing renamed by an Enter behind the wait box");

    let _ = std::fs::remove_dir_all(&root);
}

/// A draft in the main window is not committed by what happens as a file window takes it: an
/// Enter in the frame Ctrl+S opens Save As (a rename), or the keyboard lost to Escape while Save
/// As holds the main window, which egui still reports in the free frames after it (the mixer's
/// and the project's rename with an Enter then, a Math expression). Each draft is kept and
/// commits on a fresh interaction. The song tempo's typed number is egui's: a loss of the
/// keyboard the file window caused (Escape, a click on the waiting main window) never applies it.
#[test]
fn drafts_in_the_main_window_wait_while_a_file_window_holds_it() {
    let mut h = Harness::new(None);
    assert!(h.app.is_never_saved());
    let key = |key, pressed, modifiers| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
    // a channel's name typed in the rename dialog, then Ctrl+S and Enter in one frame
    open_mixer_rename_dialog(&mut h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Keys".into())]);
    let revision = h.app.history.revision();
    h.frame(vec![key(egui::Key::S, true, egui::Modifiers::CTRL), key(egui::Key::Enter, true, egui::Modifiers::NONE)]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Ctrl+S opened Save As");
    assert_eq!((h.app.project.mixer.channels[1].name.as_str(), h.app.history.revision()), ("Insert 1", revision), "that frame's Enter renamed nothing");
    h.frame(vec![key(egui::Key::Enter, false, egui::Modifiers::NONE)]);
    h.settle_save_as();
    h.window_click(super::save_as::viewport_id(), "Cancel");
    assert!(h.app.files.dialog.is_none());
    let rename = h.node("Rename").expect("the rename dialog, still open");
    h.click_at(rename.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.mixer.channels[1].name, "Keys", "the draft was kept, and commits now");

    // a name typed in the rename dialog, Save As over the main window, and Escape there in the
    // first frame Save As holds it: the field lost the keyboard to the file window, and egui still
    // reports that loss two frames on, so an Enter in the free frame after it renames nothing
    open_mixer_rename_dialog(&mut h, "Keys", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Pads".into())]);
    let revision = h.app.history.revision();
    h.app.open_save_as();
    h.frame(vec![key(egui::Key::Escape, true, egui::Modifiers::NONE)]);
    assert!(h.app.files.dialog.is_none(), "Escape in the first held frame gave Save As up");
    h.frame(vec![key(egui::Key::Escape, false, egui::Modifiers::NONE), key(egui::Key::Enter, true, egui::Modifiers::NONE)]);
    h.frame(vec![key(egui::Key::Enter, false, egui::Modifiers::NONE)]);
    assert!(h.node("Rename channel").is_some(), "the rename dialog stays");
    assert_eq!((h.app.project.mixer.channels[1].name.as_str(), h.app.history.revision()), ("Keys", revision), "an Enter outside the field renamed nothing");
    let rename = h.node("Rename").expect("the rename dialog, still open");
    h.click_at(rename.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.mixer.channels[1].name, "Pads", "the draft was kept, and commits now");

    // a Math node's expression typed and not committed, then Save As over the main window and
    // Escape there: Save As goes, the expression waits
    let mut h = Harness::new(Some("../../fixtures/demo-graph.rawdawg"));
    h.app.synth_panel.advanced = true;
    h.app.editor_view = EditorView::Synth;
    for _ in 0..3 {
        h.frame(vec![]);
    }
    let original = "tanh(x * (1 + ctrl1 * 6)) * 0.7";
    let field = h.main_node_with_value(original).expect("the Math node's expression field");
    let focus = |node| {
        egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Focus,
            target_node: node,
            target_tree: egui::accesskit::TreeId::ROOT,
            data: None,
        })
    };
    h.frame(vec![focus(field)]);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("x * 0.5".into())]);
    assert_eq!(h.app.synth_panel.graph.expr_draft(), Some("x * 0.5"), "typed, not committed");
    let (revision, state) = (h.app.history.revision(), serde_json::to_string(&h.app.project).unwrap());
    // (Escape in the first frame Save As holds the main window: egui still reports the field's
    // lost keyboard in the two free frames after it, which must not commit the draft either)
    h.app.open_save_as();
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "Escape in the main window gave Save As up");
    for _ in 0..3 {
        h.frame(vec![]);
        assert_eq!((h.app.history.revision(), serde_json::to_string(&h.app.project).unwrap()), (revision, state.clone()), "the patch and the history as they were");
    }
    assert_eq!(h.app.synth_panel.graph.expr_draft(), Some("x * 0.5"), "the draft kept");
    assert!(!h.app.suspended_fields.is_empty(), "the field waits for the user");
    // editing resumes: back in the field, Enter commits it
    let field = h.main_node_with_value("x * 0.5").expect("the field shows the draft");
    h.frame(vec![focus(field)]);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert!(serde_json::to_string(&h.app.project).unwrap().contains("x * 0.5"), "committed once the main window takes its keys again");
    assert_ne!(h.app.history.revision(), revision);
    assert!(h.app.suspended_fields.is_empty(), "taken up again, the field no longer waits");

    // File › Rename project: a name typed, Ctrl+S on the project never saved opens Save As,
    // Escape in the first frame Save As holds the main window and Enter in the next one: the
    // project's name and the history stay, the draft too, until the user confirms it
    let mut h = Harness::new(None);
    assert!(h.app.is_never_saved());
    h.app.files.rename = Some(h.app.project.name.clone());
    h.app.files.focus_rename = true;
    h.frame(vec![]);
    h.frame(vec![]);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Night drive".into())]);
    let (name, revision) = (h.app.project.name.clone(), h.app.history.revision());
    h.frame(vec![key(egui::Key::S, true, egui::Modifiers::CTRL)]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Ctrl+S opened Save As");
    h.frame(vec![key(egui::Key::S, false, egui::Modifiers::CTRL), key(egui::Key::Escape, true, egui::Modifiers::NONE)]);
    assert!(h.app.files.dialog.is_none(), "Escape in the first held frame gave Save As up");
    h.frame(vec![key(egui::Key::Escape, false, egui::Modifiers::NONE), key(egui::Key::Enter, true, egui::Modifiers::NONE)]);
    h.frame(vec![key(egui::Key::Enter, false, egui::Modifiers::NONE)]);
    h.frame(vec![]);
    assert_eq!((h.app.project.name.clone(), h.app.history.revision()), (name, revision), "an Enter outside the field renamed nothing");
    assert_eq!(h.app.files.rename.as_deref(), Some("Night drive"), "the draft kept");
    let rename = h.node("Rename").expect("the Rename project window, still open");
    h.click_at(rename.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.name, "Night drive", "confirmed, it commits");

    // the song tempo typed and not confirmed: egui applies a typed number when its field loses
    // the keyboard, which Escape in the first held frame (applied in the free frames after it)
    // and a click on the waiting main window (it brings Save As forward) both cause
    let mut h = Harness::new(None);
    let bpm = |h: &Harness| h.app.project.tempo[0].us_per_quarter.bpm().0;
    let tempo_field = |h: &mut Harness| h.drawn_nodes().into_iter().find(|(t, _)| t.ends_with(" BPM")).map(|(_, r)| r).expect("the toolbar tempo");
    let field = tempo_field(&mut h);
    h.click_at(field.center(), egui::PointerButton::Primary);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("140".into())]);
    let revision = h.app.history.revision();
    h.frame(vec![key(egui::Key::S, true, egui::Modifiers::CTRL)]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Ctrl+S opened Save As");
    h.frame(vec![key(egui::Key::S, false, egui::Modifiers::CTRL), key(egui::Key::Escape, true, egui::Modifiers::NONE)]);
    assert!(h.app.files.dialog.is_none(), "Escape in the first held frame gave Save As up");
    for _ in 0..3 {
        h.frame(vec![key(egui::Key::Escape, false, egui::Modifiers::NONE)]);
        assert_eq!((bpm(&h), h.app.history.revision()), (120.0, revision), "the tempo and the history as they were");
    }
    let field = tempo_field(&mut h);
    h.click_at(field.center(), egui::PointerButton::Primary);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("150".into())]);
    h.app.open_save_as();
    h.frame(vec![]);
    h.click_at(field.center(), egui::PointerButton::Primary);
    for _ in 0..3 {
        h.frame(vec![]);
    }
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Save As still open");
    assert_eq!((bpm(&h), h.app.history.revision()), (120.0, revision), "a click on the waiting main window applied no tempo");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none());
    for _ in 0..3 {
        h.frame(vec![]);
    }
    assert_eq!((bpm(&h), h.app.history.revision()), (120.0, revision), "nor once Save As was given up");
}

/// A file window opens only from a main window at rest: Ctrl+S on a project never saved while
/// the toolbar tempo is pressed (not moved yet) or dragged opens nothing and says why; the drag
/// goes on in the main window, its release is one undo step, and Ctrl+S then opens Save As,
/// behind which further pointer moves change nothing.
#[test]
fn a_file_window_does_not_open_in_the_middle_of_a_drag() {
    let mut h = Harness::new(None);
    assert!(h.app.is_never_saved());
    let key = |key, pressed, modifiers| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
    let button = |pressed, pos| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    let bpm = |h: &Harness| h.app.project.tempo[0].us_per_quarter.bpm().0;
    let field = h.drawn_nodes().into_iter().find(|(t, _)| t.ends_with(" BPM")).map(|(_, r)| r).expect("the toolbar tempo");
    let depth = h.app.history.undo_len();
    let at = field.center();
    // pressed on the tempo, not moved yet (egui may still make it a click or a drag)
    h.move_to(at);
    h.frame(vec![button(true, at)]);
    h.frame(vec![key(egui::Key::S, true, egui::Modifiers::CTRL)]);
    h.frame(vec![key(egui::Key::S, false, egui::Modifiers::CTRL)]);
    assert!(h.app.files.dialog.is_none(), "no Save As while the mouse is held on the main window");
    assert!(h.app.status_line.starts_with("Let go first"), "and the status line says why: {}", h.app.status_line);
    // dragged: the same
    h.frame(vec![egui::Event::PointerMoved(at + egui::vec2(30.0, 0.0))]);
    let dragged = bpm(&h);
    assert!(dragged > 120.0, "the drag changes the tempo: {dragged}");
    h.frame(vec![key(egui::Key::S, true, egui::Modifiers::CTRL)]);
    h.frame(vec![key(egui::Key::S, false, egui::Modifiers::CTRL)]);
    assert!(h.app.files.dialog.is_none(), "no Save As in the middle of a drag");
    h.app.show_open_window();
    h.frame(vec![]);
    assert!(h.app.files.dialog.is_none(), "nor the Open window");
    // the drag is the user's to finish: it goes on, and its release is one undo step
    h.frame(vec![egui::Event::PointerMoved(at + egui::vec2(60.0, 0.0))]);
    assert!(bpm(&h) > dragged, "the drag goes on in the main window");
    h.frame(vec![button(false, at + egui::vec2(60.0, 0.0))]);
    h.frame(vec![]);
    assert!(!h.app.history.gesture_active());
    assert_eq!(h.app.history.undo_len(), depth + 1, "one undo step for the drag");
    // at rest, Ctrl+S opens Save As; the pointer behind it changes nothing
    let (tempo, revision) = (bpm(&h), h.app.history.revision());
    h.key(egui::Key::S, egui::Modifiers::CTRL);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Ctrl+S at rest opens Save As");
    h.frame(vec![button(true, at)]);
    h.frame(vec![egui::Event::PointerMoved(at + egui::vec2(60.0, 0.0))]);
    h.frame(vec![button(false, at + egui::vec2(60.0, 0.0))]);
    h.frame(vec![]);
    assert_eq!((bpm(&h), h.app.history.revision()), (tempo, revision), "nothing behind the wait box was dragged");
}

/// A drag whose editor is hidden before its release (F6 to F9 with the button still down) ends
/// once the button is up, as its release would have: no gesture outlives it, so Save As and the
/// Open window open from the new view. The piano roll's drawn note is one undo step and its
/// auditioned note stops; a dragged automation point is kept; a rack fader's undo gesture is
/// committed. The quantize preview's undo gesture (no drag) stays, also when a drag of its
/// Strength ends, for its dialog to apply or cancel.
#[test]
fn a_drag_whose_editor_is_hidden_before_its_release_ends_and_lets_the_file_windows_open() {
    fn both_open(h: &mut Harness, after: &str) {
        h.key(egui::Key::S, egui::Modifiers::CTRL);
        assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Save As opens after {after}: {}", h.app.status_line);
        h.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(h.app.files.dialog.is_none());
        h.app.show_open_window();
        h.frame(vec![]);
        assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open), "the Open window opens after {after}: {}", h.app.status_line);
        h.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(h.app.files.dialog.is_none());
    }
    let key = |key, pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
    let button = |pressed, pos| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    let mut h = Harness::new(None);
    assert!(h.app.is_never_saved());

    // the piano roll: a note drawn (pressed on the grid, dragged longer), F6 before the release
    h.app.editor_view = EditorView::PianoRoll;
    h.frame(vec![]);
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    let (notes, depth) = (h.lane_notes().len(), h.app.history.undo_len());
    let at = super::piano_roll::grid_point(&h.app.piano_roll, surface, 960 + 100, 64.5);
    h.move_to(at);
    h.frame(vec![button(true, at)]);
    h.frame(vec![egui::Event::PointerMoved(at + egui::vec2(40.0, 0.0))]);
    assert!(h.app.piano_roll.gesture_active() && h.app.piano_roll.auditioning(), "drawing a note, heard");
    h.frame(vec![key(egui::Key::F6, true)]);
    h.frame(vec![key(egui::Key::F6, false)]);
    assert_eq!(h.app.editor_view, EditorView::Rack);
    assert!(h.app.piano_roll.gesture_active(), "the hidden roll saw no release yet");
    h.frame(vec![button(false, at + egui::vec2(40.0, 0.0))]);
    h.frame(vec![]);
    assert!(!h.app.piano_roll.gesture_active() && !h.app.history.gesture_active(), "the release ended the roll's gesture");
    assert!(!h.app.piano_roll.auditioning(), "and its note stopped sounding");
    assert_eq!((h.lane_notes().len(), h.app.history.undo_len()), (notes + 1, depth + 1), "the drawn note kept, one undo step");
    both_open(&mut h, "a piano-roll drag");

    // the automation editor: a point dragged, F6 before the release
    let instance = h.app.project.channels[0].instrument.id;
    super::automation::create_pattern_curve_for(&mut h.app, instance, rawdawg_synthesizer::params::MASTER_GAIN);
    assert_eq!(h.app.editor_view, EditorView::Automation);
    h.frame(vec![]);
    h.frame(vec![]);
    let curve_id = h.app.project.automation.last().unwrap().id;
    let points = |h: &Harness| h.app.project.automation.iter().find(|c| c.id == curve_id).unwrap().points.clone();
    let before = points(&h);
    let point = h
        .shapes()
        .into_iter()
        .find_map(|c| match c.shape {
            egui::Shape::Circle(s) if s.fill == crate::ui::theme::WARNING => Some(s.center),
            _ => None,
        })
        .expect("a point of the curve is painted");
    let depth = h.app.history.undo_len();
    h.move_to(point);
    h.frame(vec![button(true, point)]);
    h.frame(vec![egui::Event::PointerMoved(point + egui::vec2(0.0, 25.0))]);
    assert!(h.app.automation.gesture_active(), "dragging the point");
    h.frame(vec![key(egui::Key::F6, true)]);
    h.frame(vec![key(egui::Key::F6, false)]);
    assert_eq!(h.app.editor_view, EditorView::Rack);
    h.frame(vec![button(false, point + egui::vec2(0.0, 25.0))]);
    h.frame(vec![]);
    assert!(!h.app.automation.gesture_active(), "the release ended the point drag");
    assert_ne!(points(&h), before, "the dragged point kept");
    assert_eq!(h.app.history.undo_len(), depth + 1, "one undo step");
    both_open(&mut h, "an automation drag");

    // the rack: a channel's gain fader dragged, F7 before the release
    h.frame(vec![]);
    let fader = h.drawn_nodes().into_iter().find(|(t, _)| t.ends_with(" dB")).map(|(_, r)| r).expect("a channel's gain fader");
    let (gain, depth) = (h.app.project.channels[0].gain_db.0, h.app.history.undo_len());
    h.move_to(fader.center());
    h.frame(vec![button(true, fader.center())]);
    h.frame(vec![egui::Event::PointerMoved(fader.center() - egui::vec2(30.0, 0.0))]);
    assert!(h.app.history.gesture_active(), "dragging the fader");
    h.frame(vec![key(egui::Key::F7, true)]);
    h.frame(vec![key(egui::Key::F7, false)]);
    assert_eq!(h.app.editor_view, EditorView::PianoRoll);
    h.frame(vec![button(false, fader.center() - egui::vec2(30.0, 0.0))]);
    h.frame(vec![]);
    assert!(!h.app.history.gesture_active(), "the release committed the fader's gesture");
    assert_ne!(h.app.project.channels[0].gain_db.0, gain, "at the dragged gain");
    assert_eq!(h.app.history.undo_len(), depth + 1, "one undo step");
    both_open(&mut h, "a fader drag");

    // the quantize preview: an undo gesture without a drag, which stays
    h.frame(vec![]);
    let quantize = h.node("Quantize…").expect("the piano roll's Quantize button");
    h.click_at(quantize.center(), egui::PointerButton::Primary);
    let preview = h.node("Preview (hear it before applying)").expect("the quantize dialog");
    h.click_at(preview.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    assert!(h.app.history.gesture_active(), "the preview holds its undo gesture");
    let depth = h.app.history.undo_len();
    // (a drag of its Strength ends while it previews: that ends no undo gesture)
    let strength = h.drawn_nodes().into_iter().find(|(t, _)| t == "100 %").map(|(_, r)| r).expect("the Strength slider");
    h.drag(strength.center(), strength.center() - egui::vec2(40.0, 0.0), egui::PointerButton::Primary);
    assert!(h.app.history.gesture_active(), "the preview, at the new strength, still holds its undo gesture");
    for _ in 0..3 {
        h.frame(vec![]);
    }
    assert!(h.app.history.gesture_active(), "the preview stays, for its dialog to apply or cancel");
    assert_eq!(h.app.history.undo_len(), depth, "and nothing of it was committed");
}

/// The quantize preview belongs to its project's notes and history: while it previews, saving
/// (Ctrl+S in place, and into Save As on a project never saved), File › Save As…, the Open
/// window, opening another project and a new project wait until it is applied or cancelled, and
/// say so. A project switch closes the quantize dialog, so nothing of it acts on the next
/// project; there, a preview keeps Ctrl+S from writing it, and once applied it is saved.
#[test]
fn a_quantize_preview_is_applied_or_cancelled_before_saving_or_switching_projects() {
    use rawdawg_project::{Command, Note};
    let root = std::env::temp_dir().join(format!("rawdawg-ui-quantize-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let off_grid = |tick| Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(tick),
        duration_ticks: Tick(200),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    };
    let ticks = |h: &Harness| h.lane_notes().iter().map(|n| n.tick.0).collect::<Vec<_>>();
    let set_notes = |h: &mut Harness, notes: Vec<Note>| {
        let (pattern_id, channel_id) = (h.app.project.selected_pattern.unwrap(), h.app.selected_channel.unwrap());
        h.app.apply(Command::AddNotes { pattern_id, channel_id, notes });
        assert!(!h.lane_notes().is_empty(), "notes added: {}", h.app.status_line);
    };
    // project B on disk, its notes off the grid
    let b = root.join("B.rawdawg");
    {
        let mut hb = Harness::new(None);
        set_notes(&mut hb, vec![off_grid(130), off_grid(610)]);
        rawdawg_project::save_project_dir(&b, &hb.app.project).unwrap();
    }
    let preview_quantize = |h: &mut Harness| {
        h.app.editor_view = EditorView::PianoRoll;
        h.frame(vec![]);
        let quantize = h.node("Quantize…").expect("the piano roll's Quantize button");
        h.click_at(quantize.center(), egui::PointerButton::Primary);
        let preview = h.node("Preview (hear it before applying)").expect("the quantize dialog");
        h.click_at(preview.center(), egui::PointerButton::Primary);
        h.frame(vec![]);
        assert!(super::piano_roll::quantize_previewing(&h.app), "previewing");
    };
    let waits = |h: &Harness, what: &str| assert!(h.app.status_line.starts_with("Apply or cancel the quantize preview first"), "{what} waits and says why: {}", h.app.status_line);

    // project A, never saved, previews a quantize of its off-grid note
    let mut h = Harness::new(None);
    set_notes(&mut h, vec![off_grid(130)]);
    preview_quantize(&mut h);
    let previewed = ticks(&h);
    assert_ne!(previewed, vec![130], "the preview shows the note on the grid");
    let revision = h.app.history.revision();
    h.key(egui::Key::S, egui::Modifiers::CTRL);
    assert!(h.app.files.dialog.is_none(), "Ctrl+S opens no Save As");
    waits(&h, "Ctrl+S");
    h.app.open_save_as();
    h.frame(vec![]);
    assert!(h.app.files.dialog.is_none(), "nor File › Save As…");
    waits(&h, "Save As");
    h.app.show_open_window();
    h.frame(vec![]);
    assert!(h.app.files.dialog.is_none(), "nor the Open window");
    waits(&h, "Open");
    assert!(!h.app.open_project_checked(b.clone()), "nor opening another project");
    waits(&h, "opening");
    h.app.new_project();
    waits(&h, "a new project");
    assert!(h.app.project_path.as_ref().is_none_or(|p| !p.ends_with("B.rawdawg")));
    assert_eq!((ticks(&h), h.app.history.revision()), (previewed.clone(), revision), "A as it was, still previewing");
    assert!(super::piano_roll::quantize_previewing(&h.app));
    // the preview off (the dialog stays open): the note as it was
    let preview = h.node("Preview (hear it before applying)").expect("the quantize dialog");
    h.click_at(preview.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    assert!(!super::piano_roll::quantize_previewing(&h.app));
    assert_eq!(ticks(&h), vec![130]);
    assert!(h.app.piano_roll.quantize.is_some(), "the dialog still open");
    // a switch to B closes the dialog: nothing of it acts on B's notes
    assert!(h.app.open_project_checked(b.clone()));
    assert!(h.app.piano_roll.quantize.is_none(), "the quantize dialog closed with its project");
    for _ in 0..3 {
        h.frame(vec![]);
    }
    assert_eq!(ticks(&h), vec![130, 610], "B's notes as saved");
    assert!(!h.app.history.is_dirty() && !h.app.history.gesture_active());

    // in B (saved), a preview keeps Ctrl+S from writing it; applied, it is saved
    let manifest = std::fs::read(b.join("project.json")).unwrap();
    preview_quantize(&mut h);
    h.key(egui::Key::S, egui::Modifiers::CTRL);
    waits(&h, "Save");
    assert_eq!(std::fs::read(b.join("project.json")).unwrap(), manifest, "nothing written");
    let apply = h.node("Apply").expect("the quantize dialog's Apply");
    h.click_at(apply.center(), egui::PointerButton::Primary);
    assert!(h.app.piano_roll.quantize.is_none() && !h.app.history.gesture_active());
    h.key(egui::Key::S, egui::Modifiers::CTRL);
    assert!(h.app.status_line.starts_with("Saved"), "{}", h.app.status_line);
    let saved = rawdawg_project::load_project_dir(&b).unwrap();
    let pid = saved.selected_pattern.unwrap();
    let on_disk: Vec<i64> = saved.pattern(pid).unwrap().lanes.iter().flat_map(|l| l.notes.iter().map(|n| n.tick.0)).collect();
    assert_eq!(on_disk, ticks(&h), "the applied quantize saved");
    assert_ne!(on_disk, vec![130, 610]);
    // a new project closes a quantize dialog left open too
    let quantize = h.node("Quantize…").expect("the piano roll's Quantize button");
    h.click_at(quantize.center(), egui::PointerButton::Primary);
    assert!(h.app.piano_roll.quantize.is_some());
    h.app.new_project();
    assert!(h.app.piano_roll.quantize.is_none(), "closed with its project");
    let _ = std::fs::remove_dir_all(&root);
}

/// Automatic writes record the committed project, never an open gesture's preview: an autosave
/// that falls due while the quantize previews (an unrelated edit unsaved) holds that edit and the
/// note where it was, so after Cancel the recovery offer is the committed work; a never-saved
/// project's first working manifest is written the same way; and an import while the quantize
/// previews copies nothing in (its edit could not be applied) and says so.
#[test]
fn automatic_writes_record_the_committed_project_not_a_quantize_preview() {
    use rawdawg_project::{Command, Note};
    let root = std::env::temp_dir().join(format!("rawdawg-ui-committed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let off_grid = |tick| Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(tick),
        duration_ticks: Tick(200),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    };
    let ticks_of = |p: &rawdawg_project::Project, cid| {
        p.pattern(p.selected_pattern.unwrap()).unwrap().lanes.iter().filter(|l| l.channel_id == cid).flat_map(|l| l.notes.iter().map(|n| n.tick.0)).collect::<Vec<_>>()
    };
    let add_note = |h: &mut Harness| {
        let (pattern_id, channel_id) = (h.app.project.selected_pattern.unwrap(), h.app.selected_channel.unwrap());
        h.app.apply(Command::AddNotes { pattern_id, channel_id, notes: vec![off_grid(130)] });
        channel_id
    };
    let preview_quantize = |h: &mut Harness| {
        h.app.editor_view = EditorView::PianoRoll;
        h.frame(vec![]);
        let quantize = h.node("Quantize…").expect("the piano roll's Quantize button");
        h.click_at(quantize.center(), egui::PointerButton::Primary);
        let preview = h.node("Preview (hear it before applying)").expect("the quantize dialog");
        h.click_at(preview.center(), egui::PointerButton::Primary);
        h.frame(vec![]);
        assert!(super::piano_roll::quantize_previewing(&h.app), "previewing");
    };

    // a saved project with an off-grid note, an unrelated edit unsaved, the quantize previewing
    let dir = root.join("A.rawdawg");
    let mut h = Harness::new(None);
    let cid = add_note(&mut h);
    h.app.save_project_as(dir.clone());
    assert!(!h.app.history.is_dirty());
    let channel = h.app.project.channels[0].id;
    // (no autosave before the preview: the one that falls due below is the only one)
    h.app.autosave_enabled = true;
    h.app.files.last_autosave = Some(std::time::Instant::now());
    h.app.apply(Command::RenameChannel { id: channel, name: "Edited".into() });
    preview_quantize(&mut h);
    assert!(rawdawg_project::recovery_candidates(&dir).is_empty(), "nothing autosaved yet");
    assert_ne!(ticks_of(&h.app.project, cid), vec![130], "the preview shows the note on the grid");
    // left open, the preview takes no further step: its recovery snapshot costs no more later
    let steps = h.app.history.gesture_steps();
    assert_eq!(steps, 1, "one preview step");
    for _ in 0..30 {
        h.frame(vec![]);
    }
    assert_eq!(h.app.history.gesture_steps(), steps, "an idle preview adds no step");
    // the autosave falls due while it previews
    h.app.files.last_autosave = Some(std::time::Instant::now() - super::project_files::AUTOSAVE_EVERY - std::time::Duration::from_secs(1));
    h.frame(vec![]);
    assert!(h.app.files.last_autosave_note.as_ref().is_some_and(|n| n.is_ok()), "autosaved: {:?}", h.app.files.last_autosave_note);
    // cancelled: the recovery offer is the committed work, not the preview
    let cancel = h.node("Cancel").expect("the quantize dialog's Cancel");
    h.click_at(cancel.center(), egui::PointerButton::Primary);
    assert!(!h.app.history.gesture_active());
    assert_eq!(ticks_of(&h.app.project, cid), vec![130]);
    let offers = rawdawg_project::recovery_candidates(&dir);
    assert_eq!(offers.len(), 1, "the one autosave is offered: {offers:?}");
    let offer = &offers[0];
    assert_eq!(offer.revision, h.app.history.revision(), "at the committed revision");
    let recovered = rawdawg_project::persist::load_candidate(offer).unwrap();
    assert_eq!(recovered.channels[0].name, "Edited", "the unrelated edit is in it");
    assert_eq!(ticks_of(&recovered, cid), vec![130], "the note where it was, not the preview");

    // a never-saved project's first working manifest, written while the quantize previews
    let mut h = Harness::new(None);
    assert!(h.app.is_never_saved());
    let cid = add_note(&mut h);
    preview_quantize(&mut h);
    // an import now copies nothing in, and says why
    let wav = root.join("tone.wav");
    let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(&wav, spec).unwrap();
    for i in 0..4800 {
        w.write_sample(((i % 100) as i16) * 100).unwrap();
    }
    w.finalize().unwrap();
    let assets = h.app.project.assets.len();
    assert!(h.app.import_asset_only(&wav).is_err());
    assert!(h.app.status_line.starts_with("Apply or cancel the quantize preview first"), "{}", h.app.status_line);
    assert!(h.app.project_path.is_none() && h.app.project.assets.len() == assets, "no working folder made, nothing imported");
    let channels = h.app.project.channels.len();
    h.app.import_file_as_channel(&wav);
    assert!(h.app.status_line.starts_with("Apply or cancel the quantize preview first"), "{}", h.app.status_line);
    assert!(h.app.project_path.is_none() && h.app.project.channels.len() == channels, "nor as a sampler channel");
    let work = h.app.working_dir().expect("the working folder");
    let manifest = rawdawg_project::load_project_dir(&work).unwrap();
    assert_eq!(ticks_of(&manifest, cid), vec![130], "its manifest holds the note where it was");
    assert_ne!(ticks_of(&h.app.project, cid), vec![130], "while the preview goes on");
    let _ = std::fs::remove_dir_all(&root);
}

/// Save in place writes the committed project: Ctrl+S in the middle of a note drag (the button
/// down, the pointer over the roll) writes the note where it was and marks that saved; Escape
/// then cancels the drag, and the project is clean and as its manifest says. Committed, the drag
/// would be a change to save.
#[test]
fn a_save_in_the_middle_of_a_drag_writes_the_committed_project() {
    use rawdawg_project::{Command, Note};
    let root = std::env::temp_dir().join(format!("rawdawg-ui-save-drag-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let key = |key, pressed, modifiers| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
    let button = |pressed, pos| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    let mut h = Harness::new(None);
    let (pattern_id, channel_id) = (h.app.project.selected_pattern.unwrap(), h.app.selected_channel.unwrap());
    let note = Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(960),
        duration_ticks: Tick(480),
        pitch: 64,
        velocity: 0.8,
        channel: 0,
    };
    h.app.apply(Command::AddNotes { pattern_id, channel_id, notes: vec![note] });
    let dir = root.join("A.rawdawg");
    h.app.save_project_as(dir.clone());
    assert!(!h.app.history.is_dirty());
    let on_disk = |dir: &std::path::Path| {
        let p = rawdawg_project::load_project_dir(dir).unwrap();
        p.pattern(pattern_id).unwrap().lanes.iter().flat_map(|l| l.notes.iter().map(|n| n.tick.0)).collect::<Vec<_>>()
    };
    let ticks = |h: &Harness| h.lane_notes().iter().map(|n| n.tick.0).collect::<Vec<_>>();
    h.app.editor_view = EditorView::PianoRoll;
    h.frame(vec![]);
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    let at = super::piano_roll::grid_point(&h.app.piano_roll, surface, 960 + 100, 64.5);
    let to = at + egui::vec2(80.0, 0.0);
    // the note dragged later, the button still down: Ctrl+S
    h.move_to(at);
    h.frame(vec![button(true, at)]);
    h.frame(vec![egui::Event::PointerMoved(to)]);
    assert!(h.app.piano_roll.gesture_active());
    assert_ne!(ticks(&h), vec![960], "the drag shows the note later");
    h.frame(vec![key(egui::Key::S, true, egui::Modifiers::CTRL)]);
    h.frame(vec![key(egui::Key::S, false, egui::Modifiers::CTRL)]);
    assert!(h.app.status_line.starts_with("Saved"), "{}", h.app.status_line);
    assert_eq!(on_disk(&dir), vec![960], "the note saved where it was: the drag is no edit yet");
    // Escape cancels the drag, then the release: clean, and as saved
    h.frame(vec![key(egui::Key::Escape, true, egui::Modifiers::NONE)]);
    h.frame(vec![key(egui::Key::Escape, false, egui::Modifiers::NONE)]);
    h.frame(vec![button(false, to)]);
    h.frame(vec![]);
    assert!(!h.app.piano_roll.gesture_active() && !h.app.history.gesture_active());
    assert_eq!(ticks(&h), vec![960], "the drag cancelled");
    assert!(!h.app.history.is_dirty(), "clean");
    assert_eq!(on_disk(&dir), ticks(&h), "and the manifest says the same");
    // the same drag released: a change, not yet saved
    h.move_to(at);
    h.frame(vec![button(true, at)]);
    h.frame(vec![egui::Event::PointerMoved(to)]);
    h.frame(vec![key(egui::Key::S, true, egui::Modifiers::CTRL)]);
    h.frame(vec![key(egui::Key::S, false, egui::Modifiers::CTRL)]);
    h.frame(vec![button(false, to)]);
    h.frame(vec![]);
    assert_ne!(ticks(&h), vec![960]);
    assert!(h.app.history.is_dirty(), "the committed drag is a change to save");
    assert_eq!(on_disk(&dir), vec![960]);
    h.key(egui::Key::S, egui::Modifiers::CTRL);
    assert_eq!(on_disk(&dir), ticks(&h), "saved once committed");
    assert!(!h.app.history.is_dirty());
    let _ = std::fs::remove_dir_all(&root);
}

/// The history's gesture has an owner: a rack fader dragged while the quantize previews cannot
/// start its own, so it neither changes the gain nor commits the preview on release; Cancel then
/// takes the preview back, and the saved manifest holds the off-grid note where it was.
#[test]
fn a_control_dragged_during_a_quantize_preview_never_resolves_it() {
    use rawdawg_project::{Command, Note};
    let root = std::env::temp_dir().join(format!("rawdawg-ui-owner-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let button = |pressed, pos| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    let mut h = Harness::new(None);
    let (pattern_id, channel_id) = (h.app.project.selected_pattern.unwrap(), h.app.selected_channel.unwrap());
    let note = Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(130),
        duration_ticks: Tick(200),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    };
    h.app.apply(Command::AddNotes { pattern_id, channel_id, notes: vec![note] });
    let dir = root.join("A.rawdawg");
    h.app.save_project_as(dir.clone());
    let ticks = |h: &Harness| h.lane_notes().iter().map(|n| n.tick.0).collect::<Vec<_>>();
    // the quantize previews the note onto the grid
    h.app.editor_view = EditorView::PianoRoll;
    h.frame(vec![]);
    let quantize = h.node("Quantize…").expect("the piano roll's Quantize button");
    h.click_at(quantize.center(), egui::PointerButton::Primary);
    let preview = h.node("Preview (hear it before applying)").expect("the quantize dialog");
    h.click_at(preview.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    assert!(super::piano_roll::quantize_previewing(&h.app));
    assert_ne!(ticks(&h), vec![130]);
    let (gain, revision, depth) = (h.app.project.channels[0].gain_db.0, h.app.history.revision(), h.app.history.undo_len());
    // the Rack: a gain fader dragged and let go
    h.app.editor_view = EditorView::Rack;
    h.frame(vec![]);
    let fader = h.drawn_nodes().into_iter().find(|(t, _)| t.ends_with(" dB")).map(|(_, r)| r).expect("a channel's gain fader");
    h.move_to(fader.center());
    h.frame(vec![button(true, fader.center())]);
    for dx in [10.0, 20.0, 30.0] {
        h.frame(vec![egui::Event::PointerMoved(fader.center() - egui::vec2(dx, 0.0))]);
    }
    h.frame(vec![button(false, fader.center() - egui::vec2(30.0, 0.0))]);
    h.frame(vec![]);
    assert_eq!(h.app.project.channels[0].gain_db.0, gain, "the fader changed nothing while another edit was open");
    assert!(h.app.history.owns_gesture(super::gesture_owner::QUANTIZE), "the preview is still the quantize dialog's");
    assert_eq!((h.app.history.revision(), h.app.history.undo_len()), (revision, depth), "nothing committed");
    // Cancel takes the preview back; saved, the manifest holds the note where it was
    h.app.editor_view = EditorView::PianoRoll;
    h.frame(vec![]);
    let cancel = h.node("Cancel").expect("the quantize dialog's Cancel");
    h.click_at(cancel.center(), egui::PointerButton::Primary);
    assert!(!h.app.history.gesture_active());
    assert_eq!(ticks(&h), vec![130], "the preview taken back");
    assert!(!h.app.history.is_dirty(), "nothing to save");
    h.key(egui::Key::S, egui::Modifiers::CTRL);
    let saved = rawdawg_project::load_project_dir(&dir).unwrap();
    let on_disk: Vec<i64> = saved.pattern(pattern_id).unwrap().lanes.iter().flat_map(|l| l.notes.iter().map(|n| n.tick.0)).collect();
    assert_eq!(on_disk, vec![130], "the saved note where it was");
    assert_eq!(saved.channels[0].gain_db.0, gain);
    let _ = std::fs::remove_dir_all(&root);
}

/// A control's gesture ends when egui stops dragging that control, also when the drag ends
/// before the button comes up: a rack fader dragged, F7 hiding the Rack with the button held,
/// then Escape (egui ends the drag, the button still down) and the release in frames of their
/// own. The fader's gesture is committed as Escape ends the drag, so later edits apply and Save
/// As can hold the project and write it.
#[test]
fn a_hidden_controls_drag_ended_by_escape_before_the_release_is_committed() {
    use rawdawg_project::Command;
    let root = std::env::temp_dir().join(format!("rawdawg-ui-escape-drag-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let key = |key, pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
    let button = |pressed, pos| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Rack;
    h.frame(vec![]);
    let fader = h.drawn_nodes().into_iter().find(|(t, _)| t.ends_with(" dB")).map(|(_, r)| r).expect("a channel's gain fader");
    let (gain, depth) = (h.app.project.channels[0].gain_db.0, h.app.history.undo_len());
    let to = fader.center() - egui::vec2(30.0, 0.0);
    h.move_to(fader.center());
    h.frame(vec![button(true, fader.center())]);
    h.frame(vec![egui::Event::PointerMoved(to)]);
    assert!(h.app.history.gesture_owner().is_some_and(super::gesture_owner::is_control), "the fader's own gesture");
    h.frame(vec![key(egui::Key::F7, true)]);
    h.frame(vec![key(egui::Key::F7, false)]);
    assert_eq!(h.app.editor_view, EditorView::PianoRoll);
    assert!(h.app.history.gesture_active(), "still dragging, the Rack hidden");
    // Escape, the button still down: egui ends the drag
    h.frame(vec![key(egui::Key::Escape, true)]);
    h.frame(vec![key(egui::Key::Escape, false)]);
    h.frame(vec![]);
    assert!(!h.app.history.gesture_active(), "the fader's gesture ended with its drag");
    assert_ne!(h.app.project.channels[0].gain_db.0, gain, "at the dragged gain");
    assert_eq!(h.app.history.undo_len(), depth + 1, "one undo step");
    // the release, a frame of its own: nothing more
    h.frame(vec![button(false, to)]);
    h.frame(vec![]);
    assert_eq!(h.app.history.undo_len(), depth + 1);
    // later edits apply, and Save As holds the project and writes it
    let channel = h.app.project.channels[0].id;
    h.app.apply(Command::RenameChannel { id: channel, name: "After".into() });
    assert_eq!(h.app.project.channels[0].name, "After", "an edit applies: {}", h.app.status_line);
    let dir = root.join("Saved.rawdawg");
    h.app.start_save(dir.clone(), None);
    assert!(h.app.files.save_job.is_some(), "Save As started: {:?}", h.app.files.error);
    h.settle_trash();
    assert!(h.app.files.error.is_none(), "{:?}", h.app.files.error);
    let saved = rawdawg_project::load_project_dir(&dir).unwrap();
    assert_eq!((saved.channels[0].name.as_str(), saved.channels[0].gain_db.0), ("After", h.app.project.channels[0].gain_db.0));
    let _ = std::fs::remove_dir_all(&root);
}

/// A control's drag owns its gesture for that control alone: during a rack gain fader's drag, a
/// screen reader's Increment on the toolbar tempo (egui's DragValue takes it without a drag) and
/// on the rack's pan fader are ordinary edits, refused while the fader's gesture is open, never
/// steps of it. Released, the fader's one undo step holds the gain alone; with no gesture open,
/// the same Increment on the tempo applies as an undo step of its own.
#[test]
fn a_controls_change_during_another_controls_drag_is_not_part_of_its_gesture() {
    use egui::accesskit::{Action, ActionRequest, TreeId};
    let button = |pressed, pos| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    let increment = |target_node| egui::Event::AccessKitActionRequest(ActionRequest { action: Action::Increment, target_node, target_tree: TreeId::ROOT, data: None });
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Rack;
    h.frame(vec![]);
    let bpm = |h: &Harness| h.app.project.tempo[0].us_per_quarter.bpm().0;
    let state = |h: &Harness| (bpm(h), h.app.project.channels[0].gain_db.0, h.app.project.channels[0].pan.0);
    let (tempo, gain, pan) = state(&h);
    let depth = h.app.history.undo_len();
    // a screen reader's nodes: the toolbar tempo (20–400 BPM) and the first channel's pan fader
    let tempo_node =
        h.main_node_where(|n| n.min_numeric_value() == Some(20.0) && n.max_numeric_value() == Some(400.0) && n.supports_action(Action::Increment)).expect("the toolbar tempo");
    let pan_node = h
        .main_node_where(|n| {
            n.role() == egui::accesskit::Role::Slider && n.min_numeric_value() == Some(-1.0) && n.max_numeric_value() == Some(1.0) && n.supports_action(Action::Increment)
        })
        .expect("the channel's pan fader");
    // the gain fader dragged, the button held
    let fader = h.drawn_nodes().into_iter().find(|(t, _)| t.ends_with(" dB")).map(|(_, r)| r).expect("a channel's gain fader");
    h.move_to(fader.center());
    h.frame(vec![button(true, fader.center())]);
    h.frame(vec![egui::Event::PointerMoved(fader.center() - egui::vec2(10.0, 0.0))]);
    let owner = h.app.history.gesture_owner().filter(|o| super::gesture_owner::is_control(*o)).expect("the fader's own gesture");
    // Increment on the tempo, then on the pan, the fader still dragged: refused, nothing changes
    h.frame(vec![increment(tempo_node)]);
    assert_eq!(bpm(&h), tempo, "the tempo is not a step of the fader's gesture");
    assert!(h.app.status_line.starts_with("Edit rejected"), "the tempo edit was refused: {}", h.app.status_line);
    h.frame(vec![increment(pan_node)]);
    assert_eq!(h.app.project.channels[0].pan.0, pan, "nor the pan");
    assert_eq!(h.app.history.gesture_owner(), Some(owner), "the fader's gesture goes on");
    // the drag goes on and ends: one undo step, the gain alone
    h.frame(vec![egui::Event::PointerMoved(fader.center() - egui::vec2(30.0, 0.0))]);
    h.frame(vec![button(false, fader.center() - egui::vec2(30.0, 0.0))]);
    h.frame(vec![]);
    assert!(!h.app.history.gesture_active());
    let dragged = h.app.project.channels[0].gain_db.0;
    assert_ne!(dragged, gain, "at the dragged gain");
    assert_eq!((bpm(&h), h.app.project.channels[0].pan.0), (tempo, pan));
    assert_eq!(h.app.history.undo_len(), depth + 1, "one undo step");
    h.app.undo();
    assert_eq!(state(&h), (tempo, gain, pan), "undone, the gain alone went back");
    h.app.redo();
    assert_eq!(state(&h), (tempo, dragged, pan));
    // with no gesture open, the tempo's Increment is an edit of its own
    h.frame(vec![increment(tempo_node)]);
    h.frame(vec![]);
    assert!(bpm(&h) > tempo, "the tempo went up: {}", h.app.status_line);
    assert_eq!(h.app.history.undo_len(), depth + 2, "an undo step of its own");
    h.app.undo();
    assert_eq!(state(&h), (tempo, dragged, pan), "undone, the tempo alone went back");
}

/// While a file window holds the main window, its wait box has the main window's keyboard: a
/// playlist track being renamed gives it up (it asks for it once, as the rename starts), Tab
/// reaches the box's buttons and Space on **Cancel Open** gives Open up; the typed name waits,
/// and commits once the field is taken up again.
#[test]
fn a_track_rename_behind_the_wait_box_leaves_the_keyboard_to_the_box_and_keeps_its_draft() {
    let mut h = Harness::new(Some("../../fixtures/demo-song.rawdawg"));
    for _ in 0..3 {
        h.frame(vec![]);
    }
    let track = h.app.project.tracks[0].clone();
    let name_at = h
        .shapes()
        .into_iter()
        .find_map(|c| match c.shape {
            egui::Shape::Text(t) if t.galley.text() == track.name => Some(t.visual_bounding_rect().center()),
            _ => None,
        })
        .expect("the track's name is painted");
    // double-click the name: the rename field has the keyboard
    h.move_to(name_at);
    for pressed in [true, false, true, false] {
        h.frame(vec![egui::Event::PointerButton { pos: name_at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }]);
    }
    h.frame(vec![]);
    assert!(h.app.playlist.rename.is_some(), "the rename started");
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Bass line".into())]);
    assert_eq!(h.app.playlist.rename.as_ref().map(|(_, n)| n.as_str()), Some("Bass line"));
    let revision = h.app.history.revision();
    // File › Open… (the wait box drawn): from then on the box has the keyboard, so the first Tab
    // reaches its first button; Tab again Cancel Open, Space there gives Open up
    h.app.show_open_window();
    h.frame(vec![]);
    h.key(egui::Key::Tab, egui::Modifiers::NONE);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open));
    assert_eq!(h.main_focus().as_deref(), Some("Show it"), "the first Tab reached the wait box");
    h.key(egui::Key::Tab, egui::Modifiers::NONE);
    assert_eq!(h.main_focus().as_deref(), Some("Cancel Open"), "and the next its other button");
    h.key(egui::Key::Space, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "Space on Cancel Open gave Open up");
    for _ in 0..3 {
        h.frame(vec![]);
    }
    assert_eq!((h.app.project.tracks[0].name.as_str(), h.app.history.revision()), (track.name.as_str(), revision), "nothing renamed");
    assert_eq!(h.app.playlist.rename.as_ref().map(|(_, n)| n.as_str()), Some("Bass line"), "the draft waits");
    // taken up again (a screen reader's Focus on the field), Enter commits it
    let field = h.main_node_with_value("Bass line").expect("the rename field, still showing the draft");
    h.frame(vec![egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
        action: egui::accesskit::Action::Focus,
        target_node: field,
        target_tree: egui::accesskit::TreeId::ROOT,
        data: None,
    })]);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(h.app.project.tracks[0].name, "Bass line", "committed once the field was taken up again");
    assert!(h.app.playlist.rename.is_none());
}

#[test]
fn mixer_rename_dialog_tracks_same_frame_ime_transitions_and_enter_during_preedit() {
    let mut h = Harness::new(None);

    // 1. Preedit("") + Commit("Song") + next Preedit("na") in one frame preserves "Song" and drops "na".
    open_mixer_rename_dialog(&mut h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Vocal".into())]);
    h.frame(vec![egui::Event::Ime(egui::ImeEvent::Preedit { text: "ka".into(), active_range_chars: None })]);
    h.frame(vec![
        egui::Event::Ime(egui::ImeEvent::Preedit { text: String::new(), active_range_chars: None }),
        egui::Event::Ime(egui::ImeEvent::Commit("Song".into())),
        egui::Event::Ime(egui::ImeEvent::Preedit { text: "na".into(), active_range_chars: None }),
    ]);
    let btn = h.node("Rename").expect("Rename confirm button");
    h.click_at(btn.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.mixer.channels[1].name, "VocalSong");
    assert!(h.node("Rename channel").is_none());

    // 2. Ordinary Text("s") followed by Preedit("ka") in one frame preserves "s" and drops "ka".
    open_mixer_rename_dialog(&mut h, "VocalSong", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Vocal".into())]);
    h.frame(vec![egui::Event::Text("s".into()), egui::Event::Ime(egui::ImeEvent::Preedit { text: "ka".into(), active_range_chars: None })]);
    let btn = h.node("Rename").expect("Rename confirm button");
    h.click_at(btn.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.project.mixer.channels[1].name, "Vocals");
    assert!(h.node("Rename channel").is_none());

    // 3. Preedit("ka") followed by Enter in one frame discards "ka" instead of committing "Vocalska".
    open_mixer_rename_dialog(&mut h, "Vocals", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Drums".into())]);
    h.frame(vec![
        egui::Event::Ime(egui::ImeEvent::Preedit { text: "ka".into(), active_range_chars: None }),
        egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE },
    ]);
    assert_eq!(h.app.project.mixer.channels[1].name, "Drums");
    assert!(h.node("Rename channel").is_none());
}

/// Texts painted this frame (shapes, not the accessibility tree: the IME composition is painted).
fn painted_texts(h: &mut Harness) -> Vec<String> {
    h.shapes().into_iter().filter_map(|c| if let egui::Shape::Text(t) = c.shape { Some(t.galley.text().to_owned()) } else { None }).collect()
}

fn preedit(text: &str) -> egui::Event {
    egui::Event::Ime(egui::ImeEvent::Preedit { text: text.into(), active_range_chars: None })
}

fn key_down(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
}

/// Open the rename dialog on "Insert 1" with the confirmed text `name` typed in.
fn rename_draft(h: &mut Harness, name: &str) {
    open_mixer_rename_dialog(h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text(name.into())]);
}

fn confirm_rename(h: &mut Harness) -> String {
    let btn = h.node("Rename").expect("Rename confirm button");
    h.click_at(btn.center(), egui::PointerButton::Primary);
    assert!(h.node("Rename channel").is_none(), "Rename closed the dialog");
    h.app.project.mixer.channels[1].name.clone()
}

#[test]
fn mixer_rename_dialog_keeps_ime_composition_out_of_the_confirmed_name() {
    // 1. A selection made before the composition starts survives it: the composition never
    //    replaced it in the buffer (review: Shift+Left + Preedit saved "Vocal").
    let mut h = Harness::new(None);
    rename_draft(&mut h, "Vocals");
    h.frame(vec![key_down(egui::Key::ArrowLeft, egui::Modifiers::SHIFT), preedit("ka")]);
    assert!(painted_texts(&mut h).iter().any(|t| t == "ka"), "the composition is shown at the caret");
    assert!(h.drawn_texts().iter().any(|t| t == "Vocals"), "the field holds the confirmed text only");
    assert_eq!(confirm_rename(&mut h), "Vocals");

    // 2. Moving the caret during a composition does not turn it into text (review: Preedit +
    //    ArrowLeft + Enter saved "Vocalska").
    let mut h = Harness::new(None);
    rename_draft(&mut h, "Vocals");
    h.frame(vec![preedit("ka"), key_down(egui::Key::ArrowLeft, egui::Modifiers::NONE), key_down(egui::Key::Enter, egui::Modifiers::NONE)]);
    assert!(h.node("Rename channel").is_none(), "Enter confirmed");
    assert_eq!(h.app.project.mixer.channels[1].name, "Vocals");

    // 3. A middle-click paste during a composition inserts the paste only (review: "Vocalska 2").
    let mut h = Harness::new(None);
    rename_draft(&mut h, "Vocals");
    h.frame(vec![preedit("ka")]);
    let field = h.node("Vocals").expect("rename field");
    let at = egui::pos2(field.right() - 4.0, field.center().y);
    h.move_to(at);
    h.frame(vec![egui::Event::MiddleClickPaste { pos: at, text: " 2".into() }]);
    assert_eq!(confirm_rename(&mut h), "Vocals 2");

    // 4. Committing replaces the selection, the way typed text does.
    let mut h = Harness::new(None);
    rename_draft(&mut h, "Vocals");
    h.frame(vec![key_down(egui::Key::ArrowLeft, egui::Modifiers::SHIFT), preedit("ka")]);
    h.frame(vec![preedit(""), egui::Event::Ime(egui::ImeEvent::Commit("é".into()))]);
    assert!(!painted_texts(&mut h).iter().any(|t| t == "ka"), "nothing is composed any more");
    assert_eq!(confirm_rename(&mut h), "Vocalé");

    // 5. Cancelling the composition leaves the selection selected: the next key replaces it.
    let mut h = Harness::new(None);
    rename_draft(&mut h, "Vocals");
    h.frame(vec![key_down(egui::Key::ArrowLeft, egui::Modifiers::SHIFT), preedit("ka")]);
    h.frame(vec![preedit("")]);
    h.frame(vec![egui::Event::Text("z".into())]);
    assert_eq!(confirm_rename(&mut h), "Vocalz");

    // 6. A composition started after typing in the same frame keeps the typing, and a later
    //    composition after a commit stays provisional.
    let mut h = Harness::new(None);
    rename_draft(&mut h, "Voc");
    h.frame(vec![egui::Event::Text("al".into()), preedit("ka"), egui::Event::Ime(egui::ImeEvent::Commit("s".into())), preedit("na")]);
    assert!(painted_texts(&mut h).iter().any(|t| t == "na"));
    assert_eq!(confirm_rename(&mut h), "Vocals");
}

/// One keystroke as the OS sends it: the key (which the typing keyboard plays) and its text.
fn type_key(h: &mut Harness, key: egui::Key, text: &str) {
    h.frame(vec![key_down(key, egui::Modifiers::NONE), egui::Event::Text(text.into())]);
    h.frame(vec![egui::Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers: egui::Modifiers::NONE }]);
}

#[test]
fn mixer_rename_dialog_keeps_the_keyboard_after_a_refused_submission() {
    let mut h = Harness::new(None);
    h.app.typing_enabled = true;

    // 1. Enter on a blank name is refused; the correction is typed into the field, not played.
    rename_draft(&mut h, "   ");
    h.app.live_log.clear();
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert!(h.node("Rename channel").is_some(), "a blank name is refused");
    type_key(&mut h, egui::Key::Z, "z");
    assert!(h.app.live_log.is_empty(), "the correction plays no notes: {:?}", h.app.live_log);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert!(h.node("Rename channel").is_none(), "the corrected name is confirmed by Enter");
    assert_eq!(h.app.project.mixer.channels[1].name, "z");
    assert!(h.app.live_log.is_empty(), "{:?}", h.app.live_log);

    // 2. A rename the project refuses (an edit gesture is open) keeps the keyboard in the field too.
    open_mixer_rename_dialog(&mut h, "z", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Lea".into())]);
    h.app.history.begin_gesture(ANOTHER_EDIT).unwrap();
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert!(h.app.status_line.contains("Edit rejected"), "{}", h.app.status_line);
    h.app.history.commit_gesture(ANOTHER_EDIT).unwrap();
    type_key(&mut h, egui::Key::D, "d");
    assert!(h.app.live_log.is_empty(), "{:?}", h.app.live_log);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(h.app.project.mixer.channels[1].name, "Lead");
    assert!(h.app.live_log.is_empty(), "{:?}", h.app.live_log);
}

#[test]
fn mixer_rename_dialog_shows_the_whole_ime_composition_inside_the_field() {
    // Where the composition is painted and what of it is visible (its rect clipped to the clip rect).
    fn composition(h: &mut Harness, text: &str) -> (egui::Rect, egui::Rect) {
        h.shapes()
            .into_iter()
            .find_map(|c| match c.shape {
                egui::Shape::Text(t) if t.galley.text() == text => Some((egui::Rect::from_min_size(t.pos, t.galley.size()), c.clip_rect)),
                _ => None,
            })
            .expect("the composition is painted")
    }
    let long = "A channel name far too long for the field";
    let mut h = Harness::new(None);
    rename_draft(&mut h, long);
    let field = h.node(long).expect("rename field");

    // A composition that fits the field is drawn in full, inside it, even with the caret at the
    // right edge of a scrolled name.
    h.frame(vec![preedit("composition preview")]);
    let (painted, clip) = composition(&mut h, "composition preview");
    assert!(painted.width() < field.width(), "the sample fits the field: {painted:?} in {field:?}");
    assert!(field.contains_rect(painted), "inside the field: {painted:?} in {field:?}");
    assert!(clip.contains_rect(painted), "not clipped: {painted:?} clipped to {clip:?}");

    // One wider than the field shows its end, where the input method is typing.
    let wide = "a composition much wider than the whole name field";
    h.frame(vec![preedit(wide)]);
    let (painted, clip) = composition(&mut h, wide);
    assert!(painted.width() > field.width());
    assert!(
        painted.right() <= field.right() && clip.max.x >= painted.right() && clip.max.x <= field.right() + 1.0,
        "its end is visible inside the field: {painted:?} clipped to {clip:?} in {field:?}"
    );
    assert_eq!(confirm_rename(&mut h), long, "the composition never became part of the name");
}

#[test]
fn mixer_rename_dialog_escape_closes_settings_brought_to_front_over_the_rename() {
    let mut h = Harness::new(None);
    rename_draft(&mut h, "Draft");
    h.app.show_settings = true;
    h.frame(vec![]);
    // Click inside Settings: it comes to the front and the rename field loses keyboard focus.
    let audio = h.node("Audio").expect("Settings window");
    h.click_at(audio.center(), egui::PointerButton::Primary);
    assert!(h.ctx.memory(|m| m.focused()).is_none(), "no widget has keyboard focus");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.show_settings, "Escape closed the frontmost Settings window");
    assert!(h.node("Rename channel").is_some(), "the rename behind it stayed open");
    assert!(h.drawn_texts().iter().any(|t| t == "Draft"), "with its draft");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.node("Rename channel").is_none(), "the next Escape closes the rename");
    assert_eq!(h.app.project.mixer.channels[1].name, "Insert 1");
}

#[test]
fn mixer_rename_dialog_escape_closes_rename_when_its_button_has_focus_over_save_as() {
    let mut h = Harness::new(None);
    // dialogs side by side in the main window: Save As drawn there (no window of its own, so
    // it does not hold the main window up)
    h.ctx.set_embed_viewports(true);
    open_mixer_rename_dialog(&mut h, "Insert 1", false);
    h.key(egui::Key::A, egui::Modifiers::COMMAND);
    h.frame(vec![egui::Event::Text("Draft".into())]);

    // Open Save As above Rename channel via Ctrl+S.
    h.key_event(egui::Key::S, true, false, egui::Modifiers { ctrl: true, command: true, ..Default::default() });
    h.key_event(egui::Key::S, false, false, egui::Modifiers::NONE);
    h.frame(vec![]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    // move Save As aside (by its title bar) so the rename can be clicked
    h.size = egui::vec2(2400.0, 1200.0);
    h.frame(vec![]);
    let window = h.node("Save project as").expect("Save As inside the main window");
    h.drag(egui::pos2(window.center().x, window.top() + 10.0), egui::pos2(2000.0, 30.0), egui::PointerButton::Primary);

    // Click back into the Rename channel field, then Tab to its Rename button.
    let field = h.node("Draft").expect("Rename channel field");
    h.click_at(field.center(), egui::PointerButton::Primary);
    let field_focus = h.ctx.memory(|m| m.focused()).expect("field focused");
    h.key(egui::Key::Tab, egui::Modifiers::NONE);
    let button_focus = h.ctx.memory(|m| m.focused()).expect("Rename button focused");
    assert_ne!(button_focus, field_focus, "Tab moved focus from the text field to a dialog button");

    // Escape must close the focused Rename channel dialog and leave Save As open.
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.node("Rename channel").is_none(), "Escape closed Rename channel");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Save As remained open");
    assert_eq!(h.app.project.mixer.channels[1].name, "Insert 1");

    // A second Escape closes Save As.
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "second Escape closed Save As");
}

#[test]
fn file_dialogs_open_and_save_as_do_not_share_text_undo_history() {
    let mut h = Harness::new(None);
    let save_as = super::save_as::viewport_id();

    // Type into Save As, let the TextEdit undoer settle an undo point, then cancel.
    h.key_event(egui::Key::S, true, false, egui::Modifiers { ctrl: true, command: true, ..Default::default() });
    h.key_event(egui::Key::S, false, false, egui::Modifiers::NONE);
    h.frame(vec![]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    assert_eq!(h.app.files.save_as.name, "Untitled", "named after the project");
    h.window_key(save_as, egui::Key::A, egui::Modifiers::COMMAND);
    h.window_type(save_as, "PreviousSavePath");
    assert_eq!(h.app.files.save_as.name, "PreviousSavePath");
    for _ in 0..75 {
        h.in_window(save_as, vec![]);
    }
    h.window_key(save_as, egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none());

    // Open File › Open… (starts empty): Ctrl+Z must not restore the cancelled Save As path.
    let file = h.node("File").expect("File menu");
    h.click_at(file.center(), egui::PointerButton::Primary);
    let open = h.node("Open…").expect("Open menu item");
    h.click_at(open.center(), egui::PointerButton::Primary);
    h.settle_open();
    let open = super::open_window::viewport_id();
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open));
    assert_eq!(h.app.files.open.text, "");
    h.window_key(open, egui::Key::Z, egui::Modifiers::COMMAND);
    assert_eq!(h.app.files.open.text, "", "Open must not undo into Save As history");
    h.window_key(open, egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none());

    // Reopening Save As also starts with a fresh undo history.
    h.key_event(egui::Key::S, true, false, egui::Modifiers { ctrl: true, command: true, ..Default::default() });
    h.key_event(egui::Key::S, false, false, egui::Modifiers::NONE);
    h.frame(vec![]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    assert_eq!(h.app.files.save_as.name, "Untitled");
    h.window_key(save_as, egui::Key::Z, egui::Modifiers::COMMAND);
    assert_eq!(h.app.files.save_as.name, "Untitled", "reopened Save As must not undo into a cancelled session");
}

#[test]
fn mixer_strips_are_deleted_from_their_menu_and_a_deleted_channel_takes_its_own_strip() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Mixer;
    h.frame(vec![]);
    let node = |h: &mut Harness, text: &str| {
        h.drawn_nodes().into_iter().filter(|(t, _)| t == text).map(|(_, r)| r).max_by(|a, b| a.top().total_cmp(&b.top())).unwrap_or_else(|| panic!("{text:?} not drawn"))
    };
    let names = |h: &Harness| h.app.project.mixer.channels.iter().map(|m| m.name.clone()).collect::<Vec<_>>();
    // + Bus, then the synth plays into it
    let plus = node(&mut h, "+ Bus");
    h.click_at(plus.center(), egui::PointerButton::Primary);
    assert_eq!(names(&h), ["Master", "Insert 1", "Bus 2"]);
    let bus = h.app.project.mixer.channels[2].id;
    let cid = h.app.project.channels[0].id;
    h.app.apply(Command::SetChannelMixer { id: cid, mixer_id: bus });
    let depth = h.app.history.undo_len();
    // right-click its name: Delete strip
    h.frame(vec![]);
    let name = node(&mut h, "Bus 2");
    h.click_at(name.center(), egui::PointerButton::Secondary);
    h.frame(vec![]);
    let del = node(&mut h, "Delete strip (undoable)");
    h.click_at(del.center(), egui::PointerButton::Primary);
    assert_eq!(names(&h), ["Master", "Insert 1"], "the bus is gone");
    assert_eq!(h.app.project.channel(cid).unwrap().mixer_id, h.app.project.mixer.master_id, "its source plays where it played");
    assert!(h.app.status_line.contains("Synth now plays into Master"), "{}", h.app.status_line);
    assert_eq!(h.app.history.undo_len(), depth + 1, "one undo step");
    h.app.undo();
    assert_eq!(names(&h), ["Master", "Insert 1", "Bus 2"]);
    assert_eq!(h.app.project.channel(cid).unwrap().mixer_id, bus);
    // the master has no delete entry
    h.frame(vec![]);
    let master = node(&mut h, "Master");
    h.click_at(master.center(), egui::PointerButton::Secondary);
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t == "Rename"));
    assert!(!h.drawn_texts().iter().any(|t| t == "Delete strip (undoable)"), "never the master");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    // a channel deleted in the rack takes the strip that only existed for it
    h.app.apply(Command::SetChannelMixer { id: cid, mixer_id: h.app.project.mixer.channels[1].id });
    h.app.editor_view = EditorView::Rack;
    rack_menu(&mut h, 0, "Delete channel (undoable)");
    assert!(h.app.project.channels.is_empty());
    assert_eq!(names(&h), ["Master", "Bus 2"], "Insert 1 went with its channel, the bus stays");
    assert!(h.app.status_line.contains("and its mixer strip Insert 1"), "{}", h.app.status_line);
    h.app.undo();
    assert_eq!(names(&h), ["Master", "Insert 1", "Bus 2"], "one undo brings both back");
    assert_eq!(h.app.project.channels.len(), 1);
    // a new synth's strip never repeats a name that is taken
    h.app.add_synth_channel();
    let last = h.app.project.mixer.channels.last().unwrap().name.clone();
    assert_eq!(last, "Insert 3");
    h.app.add_synth_channel();
    assert_eq!(h.app.project.mixer.channels.last().unwrap().name, "Insert 4");
    // Master, Insert 1, Insert 3, Insert 4: three strips, but "Insert 4" is taken
    let (cmd, _) = rawdawg_project::routing::remove_mixer_channel(&h.app.project, bus).unwrap();
    h.app.apply(cmd);
    h.app.add_synth_channel();
    assert_eq!(h.app.project.mixer.channels.last().unwrap().name, "Insert 5");
}

/// Every non-ASCII character in the code outside comments, by crate source file: what the UI
/// can draw (labels, parameter names and units, messages).
fn source_symbols() -> std::collections::BTreeMap<char, std::collections::BTreeSet<String>> {
    fn walk(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for c in std::fs::read_dir(crates).unwrap().flatten() {
        walk(&c.path().join("src"), &mut files);
    }
    let mut found: std::collections::BTreeMap<char, std::collections::BTreeSet<String>> = Default::default();
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap();
        for line in text.lines() {
            // drop a line comment (one not inside a string literal)
            let (mut in_str, mut esc, mut end) = (false, false, line.len());
            for (i, ch) in line.char_indices() {
                match ch {
                    _ if esc => esc = false,
                    '\\' => esc = true,
                    '"' => in_str = !in_str,
                    '/' if !in_str && line[i..].starts_with("//") => {
                        end = i;
                        break;
                    }
                    _ => {}
                }
            }
            for ch in line[..end].chars().filter(|c| !c.is_ascii()) {
                found.entry(ch).or_default().insert(f.strip_prefix(crates).unwrap().display().to_string());
            }
        }
    }
    found
}

#[test]
fn every_symbol_the_code_can_draw_has_a_glyph_in_the_fonts() {
    let mut h = Harness::new(None);
    h.frame(vec![]);
    let mut symbols = source_symbols();
    assert!(symbols.contains_key(&'·'), "the scan sees the UI's strings");
    // the user guide is shown in Help too
    for ch in super::USER_GUIDE.chars().filter(|c| !c.is_ascii() && !c.is_whitespace()) {
        symbols.entry(ch).or_default().insert("docs/USER_GUIDE.md".into());
    }
    let missing: Vec<String> = h.ctx.fonts_mut(|f| {
        symbols
            .iter()
            .filter(|(c, _)| !(f.has_glyph(&egui::FontId::proportional(14.0), **c) && f.has_glyph(&egui::FontId::monospace(14.0), **c)))
            .map(|(c, files)| format!("{c:?} (U+{:04X}) in {files:?}", *c as u32))
            .collect()
    });
    assert!(missing.is_empty(), "no font draws these (they show as empty boxes):\n{}", missing.join("\n"));
}

#[test]
fn at_the_minimum_window_size_the_toolbar_and_status_bar_keep_every_control_visible() {
    // UI_UX: responsive down to 1024×720 with no clipped critical controls (issues #12, #21)
    let long_error = "opening audio stream: the audio stream was lost: ALSA function 'snd_pcm_avail_delay' failed with error 'I/O error (5)'; \
                      fallback to device default buffer also failed: opening audio stream: the audio stream was lost: ALSA function 'snd_pcm_avail_delay' failed with error 'I/O error (5)'";
    for (size, audio, toolbar_audio, status_audio, button) in [
        (egui::vec2(1024.0, 720.0), AudioState::Failed(long_error.into()), "Audio unavailable", "Audio unavailable: opening", "Retry audio"),
        (egui::vec2(1024.0, 720.0), AudioState::Disabled, "Audio off", "Audio off —", "Start audio"),
        // the window's default size
        (egui::vec2(1440.0, 900.0), AudioState::Failed(long_error.into()), "Audio unavailable", "Audio unavailable: opening", "Retry audio"),
    ] {
        let mut h = Harness::new(None);
        h.size = size;
        h.app.audio = audio;
        h.app.project_path = Some(PathBuf::from("/home/me/Music/My first song.rawdawg"));
        h.app.apply(Command::RenameProject { name: "edited".into() });
        h.frame(vec![]);
        h.frame(vec![]);
        let nodes = h.drawn_nodes();
        let (w, ht) = (h.size.x, h.size.y);
        let find = |pred: &dyn Fn(&str) -> bool, in_status: bool, what: &str| {
            nodes
                .iter()
                .find(|(t, r)| pred(t) && if in_status { r.center().y > ht - 40.0 } else { r.center().y < 100.0 })
                .map(|(_, r)| *r)
                .unwrap_or_else(|| panic!("{what} not drawn ({toolbar_audio})"))
        };
        let mut toolbar: Vec<(&str, egui::Rect)> =
            ["Undo", "Redo", "Settings", toolbar_audio, "Metronome", "Play", "Typing keys", "C4", "Vel"].into_iter().map(|t| (t, find(&|x: &str| x == t, false, t))).collect();
        // "MIDI n/a" without a MIDI backend, "MIDI 0" with one (the Windows runner has WinMM)
        let midi = |x: &str| x.strip_prefix("MIDI ").is_some_and(|n| n == "n/a" || n.parse::<usize>().is_ok());
        toolbar.push(("MIDI status", find(&midi, false, "MIDI status")));
        let status: Vec<(&str, egui::Rect)> = vec![
            ("message", find(&|t: &str| t.starts_with("Ready"), true, "message")),
            ("audio state", find(&|t: &str| t.starts_with(status_audio), true, "audio state")),
            (button, find(&|t: &str| t == button, true, button)),
            ("unsaved", find(&|t: &str| t == "unsaved", true, "unsaved")),
            ("project", find(&|t: &str| t == "My first song.rawdawg", true, "project")),
            ("brand", find(&|t: &str| t.contains("Less thinking."), true, "brand")),
        ];
        for group in [&toolbar, &status] {
            for (i, (a, ra)) in group.iter().enumerate() {
                assert!(ra.left() >= 0.0 && ra.right() <= w + 0.5, "{a} {ra:?} leaves the {w} px window ({toolbar_audio})");
                for (b, rb) in &group[i + 1..] {
                    assert!(ra.intersect(*rb).area() <= 1.0, "{a} {ra:?} overlaps {b} {rb:?} ({toolbar_audio})");
                }
            }
        }
        // Undo/Redo stay on the first row with the transport; the typing-keys group moves as one
        let t = |name: &str| toolbar.iter().find(|(n, _)| *n == name).unwrap().1;
        assert!((t("Undo").center().y - t("Play").center().y).abs() < 2.0, "Undo is on the transport row");
        for part in ["C4", "Vel"] {
            assert!((t(part).center().y - t("Typing keys").center().y).abs() < 6.0, "{part} stays with Typing keys");
        }
        // the status bar keeps its reading order
        let x = |name: &str| status.iter().find(|(n, _)| *n == name).unwrap().1;
        assert!(x("message").right() <= x("audio state").left() && x("audio state").right() <= x(button).left());
        assert!(x(button).right() <= x("unsaved").left() && x("unsaved").right() <= x("project").left() && x("project").right() <= x("brand").left());
    }
}

/// Fill colour of every rectangle painted in `shapes`, with its rect.
fn filled_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(egui::Color32, egui::Rect)> {
    fn walk(s: &egui::Shape, out: &mut Vec<(egui::Color32, egui::Rect)>) {
        match s {
            egui::Shape::Rect(r) => out.push((r.fill, r.rect)),
            egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for c in shapes {
        walk(&c.shape, &mut out);
    }
    out
}

#[test]
fn held_keys_are_named_in_the_toolbar_and_light_up_in_the_piano_roll() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::PianoRoll;
    h.app.typing_enabled = true;
    h.frame(vec![]);
    let toolbar_text = |h: &mut Harness| h.drawn_nodes().into_iter().filter(|(_, r)| r.center().y < 100.0).map(|(t, _)| t).collect::<Vec<_>>();
    let lit = |h: &mut Harness| {
        let mut ys: Vec<f32> = filled_rects(&h.shapes()).into_iter().filter(|(c, _)| *c == theme::KEY_HELD).map(|(_, r)| r.center().y).collect();
        ys.sort_by(|a, b| b.total_cmp(a));
        ys
    };
    assert!(lit(&mut h).is_empty());
    // C, Eb and G on the typing keys (Z, D, B): middle C is C4
    for k in [egui::Key::Z, egui::Key::D, egui::Key::B] {
        h.key_event(k, true, false, egui::Modifiers::NONE);
    }
    h.frame(vec![]);
    assert_eq!(h.app.held_notes.pitches(), vec![60, 63, 67]);
    assert!(toolbar_text(&mut h).iter().any(|t| t == "C4 Eb4 G4 · Cm"), "{:?}", toolbar_text(&mut h));
    // the piano roll lights those three keys: rows 3 and 4 semitones apart, lowest at the bottom
    let ys = lit(&mut h);
    assert_eq!(ys.len(), 3, "{ys:?}");
    let row = h.app.piano_roll.row_h;
    assert!(((ys[0] - ys[1]) - 3.0 * row).abs() < 1.0 && ((ys[1] - ys[2]) - 4.0 * row).abs() < 1.0, "{ys:?} with rows of {row}");
    // letting go of Eb leaves C and G, then nothing
    h.key_event(egui::Key::D, false, false, egui::Modifiers::NONE);
    h.frame(vec![]);
    assert!(toolbar_text(&mut h).iter().any(|t| t == "C4 G4 · C power"));
    assert_eq!(lit(&mut h).len(), 2);
    h.key_event(egui::Key::Z, false, false, egui::Modifiers::NONE);
    h.key_event(egui::Key::B, false, false, egui::Modifiers::NONE);
    h.frame(vec![]);
    assert!(h.app.held_notes.pitches().is_empty());
    assert!(lit(&mut h).is_empty());
    // a MIDI keyboard's keys show too, and a panic (Esc) clears them
    h.app.live(TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 40, 64, 0.7));
    h.app.live(TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 41, 67, 0.7));
    h.app.live(TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 42, 72, 0.7));
    h.frame(vec![]);
    assert!(toolbar_text(&mut h).iter().any(|t| t == "E4 G4 C5 · C/E"));
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.held_notes.pitches().is_empty(), "Panic lets go of the display too");
    // with typing keys on, S plays C#4 over the playlist instead of splitting clips
    h.app.key_target = super::KeyTarget::Playlist;
    let status = h.app.status_line.clone();
    h.key_event(egui::Key::S, true, false, egui::Modifiers::NONE);
    h.frame(vec![]);
    assert_eq!(h.app.held_notes.pitches(), vec![61]);
    assert!(toolbar_text(&mut h).iter().any(|t| t == "C#4"));
    assert_eq!(h.app.status_line, status, "no split message");
    h.key_event(egui::Key::S, false, false, egui::Modifiers::NONE);
    h.frame(vec![]);
}

#[test]
fn the_amplitude_envelope_is_edited_by_dragging_its_points_and_the_values_follow_live() {
    use rawdawg_synthesizer::params;
    use rawdawg_ui::envelope::{Adsr, AdsrPoint, curve_rect, point_pos};
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let instance = h.app.project.channels[0].instrument.id;
    let id = super::synth_panel::envelope_id(instance);
    let norm = |h: &Harness, pid: u32| h.app.synth_mirrors[&instance].param(rawdawg_types::ParamId(pid)).unwrap();
    let phys = |h: &Harness, pid: u32| {
        let d = params::DESCRIPTORS.iter().find(|d| d.id.0 == pid).unwrap();
        d.to_physical(norm(h, pid)) as f32
    };
    let adsr = |h: &Harness| Adsr {
        attack_s: phys(h, params::AMP_ATTACK),
        decay_s: phys(h, params::AMP_DECAY),
        sustain: phys(h, params::AMP_SUSTAIN),
        release_s: phys(h, params::AMP_RELEASE),
    };
    // the envelope and the Release row below it, in view together
    h.scroll_into_view("the envelope and its Release row", |h| {
        h.frame(vec![]);
        Some(h.ctx.read_response(id)?.rect.union(h.node("Release")?))
    });
    let rect = h.ctx.read_response(id).map(|r| r.rect).expect("the envelope");
    for name in ["Attack", "Decay", "Sustain", "Release"] {
        assert!(h.node(name).is_some(), "{name} slider");
    }
    let saved = |h: &Harness| -> rawdawg_synthesizer::Patch { serde_json::from_value(h.app.project.channels[0].instrument.state.clone()).unwrap() };
    let before = saved(&h);
    let depth = h.app.history.undo_len();
    // drag the release point to the right, step by step: the value follows while dragging
    let release_text = |h: &mut Harness| {
        let l = h.node("Release").unwrap();
        h.drawn_nodes().into_iter().filter(|(t, r)| t != "Release" && (r.center().y - l.center().y).abs() < 4.0 && r.left() > l.right()).map(|(t, _)| t).next().unwrap()
    };
    let text0 = release_text(&mut h);
    let from = point_pos(curve_rect(rect), &adsr(&h), AdsrPoint::Release);
    let to = from - egui::vec2(50.0, 0.0);
    h.move_to(from);
    h.frame(vec![egui::Event::PointerButton { pos: from, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
    for i in 1..=4 {
        h.frame(vec![egui::Event::PointerMoved(from + (to - from) * (i as f32 / 8.0))]);
    }
    let text_mid = release_text(&mut h);
    assert_ne!(text_mid, text0, "the Release readout follows the drag");
    assert_eq!(h.app.history.undo_len(), depth, "nothing committed mid-drag");
    for i in 5..=8 {
        h.frame(vec![egui::Event::PointerMoved(from + (to - from) * (i as f32 / 8.0))]);
    }
    h.frame(vec![egui::Event::PointerButton { pos: to, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![]);
    let after = saved(&h);
    assert!(after.amp_env.release_s < before.amp_env.release_s, "dragged left: shorter release ({} → {})", before.amp_env.release_s, after.amp_env.release_s);
    assert_eq!(h.app.history.undo_len(), depth + 1, "one undo step");
    let mut only_release = before.clone();
    only_release.amp_env.release_s = after.amp_env.release_s;
    assert_eq!(after, only_release, "nothing else moved");
    let now = point_pos(curve_rect(rect), &adsr(&h), AdsrPoint::Release);
    assert!((now.x - to.x).abs() < 1.5, "the release end is where it was dropped: {now:?} vs {to:?}");
    // the attack peak follows the pointer too
    let from = point_pos(curve_rect(rect), &adsr(&h), AdsrPoint::Attack);
    h.drag(from, from + egui::vec2(60.0, 0.0), egui::PointerButton::Primary);
    let now = point_pos(curve_rect(rect), &adsr(&h), AdsrPoint::Attack);
    assert!((now.x - from.x - 60.0).abs() < 1.5 && saved(&h).amp_env.attack_s > after.amp_env.attack_s, "{now:?} vs {from:?}");
    h.app.undo();
    assert_eq!(saved(&h), after, "the attack drag is one undo step");
    // the decay point moves decay (left/right) and sustain (up/down) in one step
    let from = point_pos(curve_rect(rect), &adsr(&h), AdsrPoint::Decay);
    h.drag(from, from + egui::vec2(40.0, 30.0), egui::PointerButton::Primary);
    let moved = saved(&h);
    assert!(point_pos(curve_rect(rect), &adsr(&h), AdsrPoint::Decay).distance(from + egui::vec2(40.0, 30.0)) < 1.5);
    assert!(moved.amp_env.decay_s > after.amp_env.decay_s && moved.amp_env.sustain < after.amp_env.sustain, "{:?}", moved.amp_env);
    assert_eq!(h.app.history.undo_len(), depth + 2);
    h.app.undo();
    assert_eq!(saved(&h), after, "one undo restores both");
    // the sustain point only moves the level
    let from = point_pos(curve_rect(rect), &adsr(&h), AdsrPoint::Sustain);
    h.drag(from, from - egui::vec2(0.0, 20.0), egui::PointerButton::Primary);
    let up = saved(&h);
    assert!(up.amp_env.sustain > after.amp_env.sustain && up.amp_env.decay_s == after.amp_env.decay_s);
    // a press away from the points changes nothing
    let depth = h.app.history.undo_len();
    let empty = egui::pos2(rect.center().x, rect.max.y - 40.0);
    h.drag(empty, empty + egui::vec2(30.0, 0.0), egui::PointerButton::Primary);
    assert_eq!(h.app.history.undo_len(), depth);
}

#[test]
fn oscillators_start_from_templates_and_stack_up_to_three_with_octave_detune_and_level() {
    use rawdawg_dsp::oscillator::BasicWave;
    use rawdawg_synthesizer::patch::Generator;
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let saved = |h: &Harness| -> rawdawg_synthesizer::Patch { serde_json::from_value(h.app.project.channels[0].instrument.state.clone()).unwrap() };
    let start_from = h.scroll_into_view("Start from", |h| h.node("Start from"));
    // a template button: on the "Start from" row
    // a template button: the first with that name from the "Start from" row on (it may wrap)
    let template = |h: &mut Harness, name: &str| {
        let row = h.node("Start from").unwrap();
        let r = h
            .drawn_nodes()
            .into_iter()
            .filter(|(t, r)| t == name && r.top() > row.top() - 4.0)
            .map(|(_, r)| r)
            .min_by(|a, b| a.top().total_cmp(&b.top()).then(a.left().total_cmp(&b.left())))
            .unwrap_or_else(|| panic!("template {name}"));
        h.click_at(r.center(), egui::PointerButton::Primary);
    };
    let _ = start_from;
    let wave = |p: &rawdawg_synthesizer::Patch, i: usize| match &p.layers[i].generator {
        Generator::Basic { wave, .. } => Some(*wave),
        _ => None,
    };
    let depth = h.app.history.undo_len();
    for (name, w) in [("Sine", BasicWave::Sine), ("Saw", BasicWave::Saw), ("Square", BasicWave::Pulse), ("Triangle", BasicWave::Triangle)] {
        template(&mut h, name);
        let p = saved(&h);
        assert_eq!(p.layers.len(), 1);
        assert_eq!(wave(&p, 0), Some(w), "{name}");
        assert_eq!(p.name, name);
    }
    assert_eq!(h.app.history.undo_len(), depth + 4, "one undo step each");
    template(&mut h, "Saw octaves");
    let p = saved(&h);
    assert_eq!(
        (0..3).map(|i| (wave(&p, i), p.layers[i].coarse_semitones)).collect::<Vec<_>>(),
        vec![(Some(BasicWave::Saw), 0), (Some(BasicWave::Saw), 12), (Some(BasicWave::Saw), 24)]
    );
    template(&mut h, "Detuned saws + sub");
    let p = saved(&h);
    assert_eq!(p.layers.len(), 3);
    assert_eq!((wave(&p, 0), p.layers[0].fine_cents, p.layers[0].coarse_semitones), (Some(BasicWave::Saw), -7.0, 0));
    assert_eq!((wave(&p, 1), p.layers[1].fine_cents), (Some(BasicWave::Saw), 7.0));
    assert_eq!((wave(&p, 2), p.layers[2].coarse_semitones), (Some(BasicWave::Sine), -12));
    h.frame(vec![]);
    let texts = h.drawn_texts();
    for t in ["-7 cents", "+7 cents", "70%", "40%", "OSC 3"] {
        assert!(texts.iter().any(|x| x == t), "{t} shown");
    }
    assert!(h.node("+ Oscillator").is_none(), "three is the most");
    // from one saw: + Oscillator stacks a copy an octave up; its octave + goes one more
    template(&mut h, "Saw");
    let add = h.node("+ Oscillator").unwrap();
    h.click_at(add.center(), egui::PointerButton::Primary);
    let p = saved(&h);
    assert_eq!(p.layers.len(), 2);
    assert_eq!((wave(&p, 1), p.layers[1].coarse_semitones), (Some(BasicWave::Saw), 12));
    let osc2 = h.node("OSC 2").unwrap();
    let plus = h
        .drawn_nodes()
        .into_iter()
        .filter(|(t, r)| t == "+" && (r.center().y - osc2.center().y).abs() < 6.0 && r.left() > osc2.right())
        .map(|(_, r)| r)
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .expect("octave + on OSC 2");
    let depth = h.app.history.undo_len();
    h.click_at(plus.center(), egui::PointerButton::Primary);
    assert_eq!(saved(&h).layers[1].coarse_semitones, 24, "two octaves up");
    assert_eq!(h.app.history.undo_len(), depth + 1);
    // OSC 1's waveform menu: Square
    let osc1 = h.node("OSC 1").unwrap();
    let combo = h
        .drawn_nodes()
        .into_iter()
        .filter(|(t, r)| t == "Saw" && (r.center().y - osc1.center().y).abs() < 6.0 && r.left() > osc1.right())
        .map(|(_, r)| r)
        .next()
        .expect("OSC 1 waveform");
    h.click_at(combo.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    let square =
        h.drawn_nodes().into_iter().filter(|(t, r)| t == "Square" && r.top() > combo.top()).map(|(_, r)| r).min_by(|a, b| a.top().total_cmp(&b.top())).expect("menu entry");
    h.click_at(square.center(), egui::PointerButton::Primary);
    assert_eq!(wave(&saved(&h), 0), Some(BasicWave::Pulse));
    // × removes an oscillator
    let x = h.drawn_nodes().into_iter().filter(|(t, _)| t == "×").map(|(_, r)| r).max_by(|a, b| a.top().total_cmp(&b.top())).expect("remove");
    h.click_at(x.center(), egui::PointerButton::Primary);
    assert_eq!(saved(&h).layers.len(), 1);
}

#[test]
fn the_harmonic_editor_builds_the_wave_from_levels_shapes_and_random_harmonics() {
    use rawdawg_synthesizer::sculpt;
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.app.synth_panel.waveform.mode = super::waveform::CanvasMode::Harmonics;
    h.frame(vec![]);
    let instance = h.app.project.channels[0].instrument.id;
    let cycle = |h: &Harness| -> Vec<f32> {
        let p: rawdawg_synthesizer::Patch = serde_json::from_value(h.app.project.channels[0].instrument.state.clone()).unwrap();
        match &p.layers[0].generator {
            rawdawg_synthesizer::patch::Generator::Wavetable { cycle, .. } => cycle.clone(),
            g => panic!("not a drawn wave: {g:?}"),
        }
    };
    // the editor's own buttons sit under its bars (the Oscillators section has a "Square" too)
    let bars_rect = |h: &mut Harness| {
        h.frame(vec![]);
        h.ctx.read_response(super::waveform::harmonic_bars_id(instance)).map(|r| r.rect)
    };
    let button = |h: &mut Harness, name: &str| {
        let r = h.scroll_into_view(name, |h| {
            let bars = bars_rect(h)?;
            h.drawn_nodes().into_iter().filter(|(t, r)| t == name && r.top() > bars.bottom()).map(|(_, r)| r).min_by(|a, b| a.top().total_cmp(&b.top()))
        });
        h.click_at(r.center(), egui::PointerButton::Primary);
    };
    let depth = h.app.history.undo_len();
    button(&mut h, "Square");
    let (levels, _) = sculpt::harmonic_levels(&cycle(&h), 20);
    for (k, l) in levels.iter().enumerate().take(16) {
        let want = if k % 2 == 0 { 1.0 / (k + 1) as f32 } else { 0.0 };
        assert!((l - want).abs() < 0.01, "harmonic {}: {l} vs {want}", k + 1);
    }
    assert!(sculpt::energy_above(&cycle(&h), 16) < 1e-6, "nothing above the 16 harmonics");
    assert_eq!(h.app.history.undo_len(), depth + 1);
    // paint harmonic 2 to about half height
    let bars = h.scroll_into_view("the bars", bars_rect);
    let slot = bars.width() / 16.0;
    let at = egui::pos2(bars.min.x + slot * 1.5, bars.max.y - bars.height() * 0.5);
    h.click_at(at, egui::PointerButton::Primary);
    let (levels, _) = sculpt::harmonic_levels(&cycle(&h), 16);
    assert!((levels[1] - 0.5).abs() < 0.03, "harmonic 2 at half: {}", levels[1]);
    assert!((levels[0] - 1.0).abs() < 1e-3 && (levels[2] - 1.0 / 3.0).abs() < 0.01, "the others stay: {levels:?}");
    assert_eq!(h.app.history.undo_len(), depth + 2, "a click is one undo step");
    // a drag across bars 5..8 at full height sets each of them
    let y = bars.min.y + 2.0;
    h.drag(egui::pos2(bars.min.x + slot * 4.5, y), egui::pos2(bars.min.x + slot * 7.5, y), egui::PointerButton::Primary);
    let (levels, _) = sculpt::harmonic_levels(&cycle(&h), 16);
    assert!(levels[4..8].iter().all(|l| *l > 0.95), "{levels:?}");
    assert_eq!(h.app.history.undo_len(), depth + 3, "a drag is one undo step");
    // fewer bars: looking at 8 changes nothing yet (no rewrite, no undo step) ...
    h.app.synth_panel.waveform.harmonics.count = 9;
    let minus = {
        let label = h.scroll_into_view("the count", |h| h.node("9 harmonics"));
        h.drawn_nodes().into_iter().filter(|(t, r)| t == "−" && (r.center().y - label.center().y).abs() < 6.0).map(|(_, r)| r).next().expect("−")
    };
    let (wave, depth) = (cycle(&h), h.app.history.undo_len());
    h.click_at(minus.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.synth_panel.waveform.harmonics.count, 8);
    assert_eq!(cycle(&h), wave, "changing the count does not rewrite the wave");
    assert_eq!(h.app.history.undo_len(), depth);
    assert!(sculpt::energy_above(&cycle(&h), 8) > 1e-4, "the 9th is still in the wave");
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t.starts_with("This wave also has harmonics above 8")), "and the editor says so");
    // ... the next edit keeps the first 8
    // random harmonics: within the count, the fundamental kept, one undo step, new each time
    let before = cycle(&h);
    button(&mut h, "Randomize harmonics");
    let first = cycle(&h);
    assert_ne!(first, before);
    assert!(sculpt::energy_above(&first, 8) < 1e-6);
    let (levels, _) = sculpt::harmonic_levels(&first, 8);
    assert!(levels[0] >= 0.5, "the fundamental keeps the pitch: {levels:?}");
    button(&mut h, "Randomize harmonics");
    assert_ne!(cycle(&h), first, "another set");
    h.app.undo();
    assert_eq!(cycle(&h), first, "Undo goes back one randomization");
    // the editor follows an undo: its bars describe the wave again
    h.frame(vec![]);
    let shown = h.app.synth_panel.waveform.harmonics.levels.clone();
    let (levels, _) = sculpt::harmonic_levels(&first, sculpt::MAX_HARMONICS);
    assert!(shown.iter().zip(&levels).all(|(a, b)| (a - b).abs() < 1e-4));
}

#[test]
fn the_clip_menu_belongs_to_the_clip_right_clicked_and_the_ruler_opens_none() {
    let mut h = Harness::new(Some("../../fixtures/demo-song.rawdawg"));
    h.frame(vec![]);
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    let track = h.app.project.tracks[0].id;
    let clip = h.app.project.clips.iter().filter(|c| c.track_id == track).min_by_key(|c| c.start_tick.0).unwrap().clone();
    let clips = h.app.project.clips.len();
    // right-click the clip: its menu
    let p = super::playlist::lane_point(&h.app.playlist, surface, clip.start_tick.0 + clip.length_ticks.0 / 2, 0);
    h.click_at(p, egui::PointerButton::Secondary);
    h.frame(vec![]);
    assert!(h.node("Delete").is_some(), "the clip menu is open");
    // close it (click elsewhere), then right-click the ruler: no clip menu, nothing deleted
    let heading = h.node("Playlist").unwrap();
    h.click_at(heading.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    let ruler = egui::pos2(p.x + 40.0, surface.min.y + 6.0);
    h.click_at(ruler, egui::PointerButton::Secondary);
    h.frame(vec![]);
    let deletes: Vec<egui::Rect> = h.drawn_nodes().into_iter().filter(|(t, r)| t == "Delete" && r.top() > surface.min.y).map(|(_, r)| r).collect();
    assert!(deletes.is_empty(), "no clip menu on the ruler: {deletes:?}");
    assert_eq!(h.app.project.clips.len(), clips);
}

#[test]
fn with_audio_off_the_toolbar_shows_the_playhead_and_paste_goes_into_view() {
    let mut h = Harness::new(None);
    h.app.seek(2 * 3840 + 960);
    h.frame(vec![]);
    let toolbar: Vec<String> = h.drawn_nodes().into_iter().filter(|(_, r)| r.center().y < 100.0).map(|(t, _)| t).collect();
    assert!(toolbar.iter().any(|t| t == "3:2"), "bar 3, beat 2 with audio off: {toolbar:?}");
    // a copied note pastes into the visible part of the roll, not at the playhead off-screen
    h.app.editor_view = EditorView::PianoRoll;
    h.app.key_target = super::KeyTarget::PianoRoll;
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    h.app.apply(Command::SetPatternLength { id: pid, length_ticks: Tick(8 * 3840), steps: 16 * 8, step_ticks: Tick(240) });
    let note = rawdawg_project::Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(240),
        pitch: 60,
        velocity: 0.8,
        channel: 0,
    };
    h.app.apply(Command::AddNotes { pattern_id: pid, channel_id: cid, notes: vec![note] });
    h.app.seek(0);
    h.app.piano_roll.clipboard = vec![rawdawg_project::Note { tick: Tick(0), ..note }];
    h.app.piano_roll.scroll_tick = 4.0 * 3840.0;
    h.frame(vec![]);
    // Ctrl+V: the window system sends it as a paste (egui-winit), not as a key
    h.frame(vec![egui::Event::Paste("x".into())]);
    let ticks: Vec<i64> = h.app.project.pattern(pid).unwrap().lanes.iter().find(|l| l.channel_id == cid).unwrap().notes.iter().map(|n| n.tick.0).collect();
    assert!(ticks.iter().any(|t| *t >= 4 * 3840), "pasted at the view start: {ticks:?}");
}

#[test]
fn save_and_close_is_forgotten_when_its_save_as_is_left_for_another_dialog() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-save-close-left-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut h = Harness::new(None);
    h.app.new_project();
    h.app.apply(Command::RenameProject { name: "changed".into() });
    let click = |h: &mut Harness, text: &str| {
        h.frame(vec![]);
        h.frame(vec![]);
        let r = h.drawn_nodes().into_iter().find(|(t, _)| t == text).map(|(_, r)| r).unwrap_or_else(|| panic!("{text:?} not drawn"));
        h.click_at(r.center(), egui::PointerButton::Primary);
    };
    h.app.files.close_prompt = true;
    click(&mut h, "Save and close");
    assert!(h.app.files.close_after_save, "Save As opened for the close");
    // the user goes to File › New instead
    h.app.files.dialog = Some(super::project_files::FileDialog::New);
    h.frame(vec![]);
    assert!(!h.app.files.close_after_save, "leaving that Save As forgets the close");
    h.app.files.dialog = None;
    // a later ordinary Save As saves and stays open
    h.app.save_project_checked();
    h.settle_save_as();
    h.app.files.save_as.name = root.join("later").display().to_string();
    h.window_click(super::save_as::viewport_id(), "Save");
    assert!(root.join("later.rawdawg/project.json").is_file());
    assert!(!h.app.files.closing, "an ordinary Save As does not quit");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn export_replaces_only_what_it_named_and_its_path_follows_the_project() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-export-replace-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut h = Harness::new(None);
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    h.app.apply(Command::AddNotes {
        pattern_id: pid,
        channel_id: cid,
        notes: vec![rawdawg_project::Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: rawdawg_types::NoteId::new(),
            tick: Tick(0),
            duration_ticks: Tick(240),
            pitch: 60,
            velocity: 0.8,
            channel: 0,
        }],
    });
    h.app.export.song = false;
    std::fs::write(root.join("a.mid"), b"old a").unwrap();
    std::fs::write(root.join("precious.mid"), b"precious").unwrap();
    h.app.export.open = true;
    h.app.export.path = root.join("a").display().to_string();
    h.frame(vec![]);
    super::export::request_midi(&mut h.app);
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t.contains("a.mid already exists")));
    // the target changes before Replace (the form is locked; anything else changing it): asked again
    h.app.export.path = root.join("precious").display().to_string();
    let replace = h.node("Replace").unwrap();
    h.click_at(replace.center(), egui::PointerButton::Primary);
    assert_eq!(std::fs::read(root.join("precious.mid")).unwrap(), b"precious", "never overwritten without being named");
    assert!(h.drawn_texts().iter().any(|t| t.contains("precious.mid already exists")), "the prompt names the new target");
    let keep = h.node("Keep the existing file").unwrap();
    h.click_at(keep.center(), egui::PointerButton::Primary);
    // relative paths are in the project folder, a folder gets the project's name, names are made safe
    h.app.project_path = Some(root.clone());
    h.app.project.name = "Mix: final?".into();
    h.app.export.path = "rel/mix".into();
    assert_eq!(super::export::midi_path(&h.app).unwrap(), root.join("rel/mix.mid"));
    h.app.export.path = format!("{}/", root.display());
    assert_eq!(super::export::audio_path(&h.app).unwrap(), root.join("Mix_ final_.wav"));
    h.app.export.path = root.join("Song v1.2").display().to_string();
    assert_eq!(super::export::midi_path(&h.app).unwrap(), root.join("Song v1.2.mid"), "a dot in the name stays");
    // a never-saved project's typed path does not follow File › New
    h.app.project_path = None;
    h.app.export.path = "/somewhere/mix".into();
    h.frame(vec![]);
    h.app.new_project();
    h.frame(vec![]);
    assert_eq!(h.app.export.path, "", "a new project starts without the old path");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn oscillator_rows_drive_detune_level_switch_octave_and_waveform() {
    use rawdawg_dsp::oscillator::BasicWave;
    use rawdawg_synthesizer::patch::Generator;
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let instance = h.app.project.channels[0].instrument.id;
    let saved = |h: &Harness| -> rawdawg_synthesizer::Patch { serde_json::from_value(h.app.project.channels[0].instrument.state.clone()).unwrap() };
    // Init's custom wave becomes a square from the waveform menu
    let osc1 = h.scroll_into_view("OSC 1", |h| h.node("OSC 1"));
    let combo = h.drawn_nodes().into_iter().filter(|(t, r)| t == "Custom wave" && (r.center().y - osc1.center().y).abs() < 6.0).map(|(_, r)| r).next().expect("waveform menu");
    h.click_at(combo.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    let square = h.drawn_nodes().into_iter().filter(|(t, r)| t == "Square" && r.top() > combo.top()).map(|(_, r)| r).min_by(|a, b| a.top().total_cmp(&b.top())).unwrap();
    h.click_at(square.center(), egui::PointerButton::Primary);
    assert!(matches!(saved(&h).layers[0].generator, Generator::Basic { wave: BasicWave::Pulse, .. }), "a basic square now");
    // detune and level sliders: one undo step per drag, the readouts follow
    let slider = |h: &mut Harness, name: &str| h.scroll_into_view(name, |h| h.node(name));
    let depth = h.app.history.undo_len();
    let detune = slider(&mut h, "OSC 1 Detune");
    h.drag(detune.center(), detune.center() + egui::vec2(20.0, 0.0), egui::PointerButton::Primary);
    let cents = saved(&h).layers[0].fine_cents;
    assert!(cents > 5.0, "detuned up: {cents}");
    assert_eq!(h.app.history.undo_len(), depth + 1);
    assert!(h.drawn_texts().iter().any(|t| *t == format!("{cents:+.0} cents")));
    let level = slider(&mut h, "OSC 1 Level");
    h.drag(level.center(), level.left_center() + egui::vec2(2.0, 0.0), egui::PointerButton::Primary);
    assert!(saved(&h).layers[0].level_db < -20.0, "turned down: {}", saved(&h).layers[0].level_db);
    // octave − / + move whole octaves; on/off switches the oscillator
    let osc1 = slider(&mut h, "OSC 1");
    let minus = h.drawn_nodes().into_iter().filter(|(t, r)| t == "−" && (r.center().y - osc1.center().y).abs() < 6.0 && r.left() > osc1.right()).map(|(_, r)| r).next().unwrap();
    h.click_at(minus.center(), egui::PointerButton::Primary);
    assert_eq!(saved(&h).layers[0].coarse_semitones, -12);
    h.click_at(osc1.center(), egui::PointerButton::Primary);
    assert!(!saved(&h).layers[0].enabled, "switched off");
    // a layer louder than 100 % keeps its level when its slider is touched where it stands
    let mut p = saved(&h);
    p.layers[0].level_db = 3.0;
    p.layers[0].enabled = true;
    super::synth_panel::commit_patch(&mut h.app, instance, p);
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t.starts_with("141%")), "+3 dB reads 141 %");
    let level = slider(&mut h, "OSC 1 Level");
    let depth = h.app.history.undo_len();
    // the handle is at the right end (141 % is the top of the scale now); nudge it a little
    let handle = level.right_center() - egui::vec2(6.0, 0.0);
    h.drag(handle, handle - egui::vec2(9.0, 0.0), egui::PointerButton::Primary);
    let db = saved(&h).layers[0].level_db;
    assert!(db > 1.0 && db < 3.0, "a small step down from +3 dB, not a drop to 100 % or less: {db}");
    assert_eq!(h.app.history.undo_len(), depth + 1);
}

#[test]
fn transpose_moves_one_oscillator_by_whole_semitones_apart_from_its_octave_and_is_saved() {
    use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
    use rawdawg_synthesizer::params;
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let instance = h.app.project.channels[0].instrument.id;
    let saved = |h: &Harness| -> rawdawg_synthesizer::Patch { serde_json::from_value(h.app.project.channels[0].instrument.state.clone()).unwrap() };
    // a sine, and + Oscillator stacks a second one an octave up
    let start = h.scroll_into_view("Start from", |h| h.node("Start from"));
    let sine = h.drawn_nodes().into_iter().filter(|(t, r)| t == "Sine" && r.top() > start.top() - 4.0).map(|(_, r)| r).next().unwrap();
    h.click_at(sine.center(), egui::PointerButton::Primary);
    let add = h.scroll_into_view("+ Oscillator", |h| h.node("+ Oscillator"));
    h.click_at(add.center(), egui::PointerButton::Primary);
    assert_eq!(saved(&h).layers.len(), 2);
    let pattern = h.app.project.selected_pattern.unwrap();
    let channel = h.app.project.channels[0].id;
    let note = rawdawg_project::Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(960),
        pitch: 57,
        velocity: 0.8,
        channel: 0,
    };
    h.app.apply(rawdawg_project::Command::AddNotes { pattern_id: pattern, channel_id: channel, notes: vec![note] });
    let render = |p: &rawdawg_project::Project| render_project(p, &OfflineOptions { tail_seconds: 0.0, ..OfflineOptions::default() }).expect("render").0;
    let untransposed = render(&h.app.project);
    // the column sits between Octave and Detune
    h.frame(vec![]);
    let header = |h: &mut Harness, name: &str| h.drawn_nodes().into_iter().find(|(t, _)| t == name).map(|(_, r)| r).unwrap();
    let (octave, transpose, detune) = (header(&mut h, "Octave"), header(&mut h, "Transpose"), header(&mut h, "Detune"));
    assert!(octave.right() < transpose.left() && transpose.right() < detune.left(), "{octave:?} {transpose:?} {detune:?}");
    assert!((octave.center().y - transpose.center().y).abs() < 2.0 && (transpose.center().y - detune.center().y).abs() < 2.0);
    // dragging OSC 2's Transpose: live while dragging, whole semitones, one undo step
    let pid = rawdawg_types::ParamId(params::layer_param(1, params::L_TRANSPOSE));
    let slider = h.scroll_into_view("OSC 2 Transpose", |h| h.node("OSC 2 Transpose"));
    let depth = h.app.history.undo_len();
    let (from, to) = (slider.center(), slider.center() + egui::vec2(20.0, 0.0));
    h.move_to(from);
    h.frame(vec![egui::Event::PointerButton { pos: from, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
    for i in 1..=6 {
        h.frame(vec![egui::Event::PointerMoved(from + (to - from) * (i as f32 / 6.0))]);
    }
    let live = h.app.synth_mirrors[&instance].param(pid).unwrap();
    assert!(live > 0.5 + 1e-3, "the sound follows the drag before release: {live}");
    assert_eq!(h.app.history.undo_len(), depth, "nothing committed mid-drag");
    h.frame(vec![egui::Event::PointerButton { pos: to, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![]);
    let p = saved(&h);
    let t = p.layers[1].transpose_semitones;
    assert!((1..=11).contains(&t), "transposed up: {t}");
    assert_eq!((p.layers[1].coarse_semitones, p.layers[0].transpose_semitones, p.layers[0].coarse_semitones), (12, 0, 0), "only OSC 2's transposition moved");
    assert_eq!(h.app.history.undo_len(), depth + 1);
    assert!(h.drawn_texts().iter().any(|x| *x == format!("{t:+} st")), "readout {t:+} st");
    // the export plays the interval: exactly what the same sound plays with the interval folded
    // into OSC 2's coarse tuning (ADR 0015 invariant 3), and not what it played before
    let folded = |p: &rawdawg_project::Project| -> rawdawg_project::Project {
        let mut p = p.clone();
        let mut patch: rawdawg_synthesizer::Patch = serde_json::from_value(p.channels[0].instrument.state.clone()).unwrap();
        for l in &mut patch.layers {
            (l.coarse_semitones, l.transpose_semitones) = (l.coarse_semitones + l.transpose_semitones, 0);
        }
        p.channels[0].instrument.state = serde_json::to_value(&patch).unwrap();
        p
    };
    let reference = render(&folded(&h.app.project));
    assert!(render(&h.app.project) == reference, "the export plays OSC 2 {t:+} semitones above its octave");
    assert!(reference != untransposed, "the interval is audible");
    // a saved and reopened project keeps the transposition and still plays it
    let dir = std::env::temp_dir().join(format!("rawdawg-ui-transpose-{}.rawdawg", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    rawdawg_project::save_project_dir(&dir, &h.app.project).unwrap();
    let reopened = rawdawg_project::load_project_dir(&dir).unwrap();
    let back: rawdawg_synthesizer::Patch = serde_json::from_value(reopened.channels[0].instrument.state.clone()).unwrap();
    assert_eq!(back.layers[1].transpose_semitones, t);
    assert!(render(&reopened) == reference, "the reopened project plays the interval");
    let _ = std::fs::remove_dir_all(&dir);
    // Octave + on OSC 2 moves the octave and keeps the transposition; the export plays both
    let osc2 = h.node("OSC 2").unwrap();
    let plus = h
        .drawn_nodes()
        .into_iter()
        .filter(|(x, r)| x == "+" && (r.center().y - osc2.center().y).abs() < 6.0 && r.left() > osc2.right())
        .map(|(_, r)| r)
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .unwrap();
    h.click_at(plus.center(), egui::PointerButton::Primary);
    assert_eq!((saved(&h).layers[1].coarse_semitones, saved(&h).layers[1].transpose_semitones), (24, t));
    let both = render(&folded(&h.app.project));
    assert!(render(&h.app.project) == both && both != reference, "an octave above the interval");
    // undo: the octave, then the transposition
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!((saved(&h).layers[1].coarse_semitones, saved(&h).layers[1].transpose_semitones), (12, t));
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!((saved(&h).layers[1].coarse_semitones, saved(&h).layers[1].transpose_semitones), (12, 0));
}

#[test]
fn the_transpose_tooltip_names_the_interval() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let instance = h.app.project.channels[0].instrument.id;
    for (t, readout, name) in [(7, "+7 st", "Perfect fifth up (+7 semitones)"), (-3, "-3 st", "Minor third down (-3 semitones)"), (0, "0 st", "Unison: plays the note as it is")] {
        let mut p = h.app.synth_mirrors[&instance].patch().clone();
        p.layers[0].transpose_semitones = t;
        super::synth_panel::commit_patch(&mut h.app, instance, p);
        h.frame(vec![]);
        let label = h.scroll_into_view(readout, |h| h.drawn_nodes().into_iter().find(|(x, _)| x == readout).map(|(_, r)| r));
        for at in [label.center(), h.node("OSC 1 Transpose").unwrap().center()] {
            h.move_to(at);
            for _ in 0..60 {
                h.frame(vec![]);
            }
            assert!(h.drawn_texts().iter().any(|x| x.contains(name)), "{name} over {at:?}: {:?}", h.drawn_texts());
            h.move_to(egui::pos2(2.0, 2.0));
            h.frame(vec![]);
        }
    }
}

#[test]
fn every_transposition_has_an_interval_name() {
    use super::synth_panel::interval_name;
    let names: Vec<String> = (-11..=11).map(interval_name).collect();
    assert_eq!(names.iter().collect::<std::collections::HashSet<_>>().len(), 23, "all different: {names:?}");
    assert_eq!(interval_name(1), "Minor second up (+1 semitone)");
    assert_eq!(interval_name(-11), "Major seventh down (-11 semitones)");
    assert_eq!(interval_name(6), "Tritone up (+6 semitones)");
    assert_eq!(interval_name(-7), "Perfect fifth down (-7 semitones)");
}

#[test]
fn at_1920_the_oscillators_and_envelope_sit_side_by_side_and_both_work() {
    let mut h = Harness::new(None);
    h.size = egui::vec2(1920.0, 1036.0);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    h.frame(vec![]);
    let instance = h.app.project.channels[0].instrument.id;
    let env_id = super::synth_panel::envelope_id(instance);
    let start = h.scroll_into_view("Start from", |h| h.node("Start from"));
    let saw_square = h.drawn_nodes().into_iter().filter(|(t, r)| t == "Saw + Square" && r.top() > start.top() - 4.0).map(|(_, r)| r).next().unwrap();
    h.click_at(saw_square.center(), egui::PointerButton::Primary);
    let env = h.scroll_into_view("the envelope", |h| {
        h.frame(vec![]);
        h.ctx.read_response(env_id).map(|r| r.rect)
    });
    let osc2 = h.node("OSC 2").unwrap();
    assert!((env.top() - osc2.top()).abs() < 200.0 && env.left() > osc2.right(), "side by side: {env:?} / {osc2:?}");
    let x = h.drawn_nodes().into_iter().filter(|(t, r)| t == "×" && (r.center().y - osc2.center().y).abs() < 6.0).map(|(_, r)| r).next().unwrap();
    assert!(x.right() < env.left(), "the oscillator table stays left of the envelope: {x:?} / {env:?}");
    h.click_at(x.center(), egui::PointerButton::Primary);
    let layers = |h: &Harness| -> usize { serde_json::from_value::<rawdawg_synthesizer::Patch>(h.app.project.channels[0].instrument.state.clone()).unwrap().layers.len() };
    assert_eq!(layers(&h), 1, "× removed the second oscillator");
}

#[test]
fn harmonic_edits_on_a_plain_oscillator_rebuild_the_synth_and_the_bars_follow_the_layer() {
    use rawdawg_synthesizer::sculpt;
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let instance = h.app.project.channels[0].instrument.id;
    let saved = |h: &Harness| -> rawdawg_synthesizer::Patch { serde_json::from_value(h.app.project.channels[0].instrument.state.clone()).unwrap() };
    super::synth_panel::commit_patch(&mut h.app, instance, super::synth_panel::Template::SawOctaves.patch());
    h.app.synth_panel.waveform.mode = super::waveform::CanvasMode::Harmonics;
    let bars_rect = |h: &mut Harness| {
        h.frame(vec![]);
        h.ctx.read_response(super::waveform::harmonic_bars_id(instance)).map(|r| r.rect)
    };
    let shape = |h: &mut Harness, name: &str| {
        let r = h.scroll_into_view(name, |h| {
            let bars = bars_rect(h)?;
            h.drawn_nodes().into_iter().filter(|(t, r)| t == name && r.top() > bars.bottom()).map(|(_, r)| r).next()
        });
        h.click_at(r.center(), egui::PointerButton::Primary);
    };
    shape(&mut h, "Square");
    let p = saved(&h);
    let rawdawg_synthesizer::patch::Generator::Wavetable { cycle, .. } = &p.layers[0].generator else { panic!("a drawn wave now") };
    // the running synth cannot play it (its basic voices drop tables): it is rebuilt, not reused
    let fp = rawdawg_audio_engine::fingerprint_state(rawdawg_synthesizer::TYPE_ID, &h.app.project.channels[0].instrument.state);
    assert_ne!(h.app.live_fingerprints.get(&instance), Some(&fp), "the old instance is not claimed to play the new wave");
    // a bar raised from silence is a sine-phase harmonic
    let bars = h.scroll_into_view("the bars", bars_rect);
    let slot = bars.width() / h.app.synth_panel.waveform.harmonics.count as f32;
    h.click_at(egui::pos2(bars.min.x + slot * 1.5, bars.max.y - bars.height() * 0.5), egui::PointerButton::Primary);
    let wave = |h: &Harness| match &saved(h).layers[0].generator {
        rawdawg_synthesizer::patch::Generator::Wavetable { cycle, .. } => cycle.clone(),
        _ => unreachable!(),
    };
    let (levels, phases) = sculpt::harmonic_levels(&wave(&h), 4);
    assert!((levels[1] - 0.5).abs() < 0.03 && (phases[1] + std::f32::consts::FRAC_PI_2).abs() < 1e-3, "{levels:?} {phases:?}");
    let _ = cycle;
    // right-drag turns a bar off
    h.drag(egui::pos2(bars.min.x + slot * 2.5, bars.min.y + 5.0), egui::pos2(bars.min.x + slot * 2.5, bars.min.y + 8.0), egui::PointerButton::Secondary);
    let (levels, _) = sculpt::harmonic_levels(&wave(&h), 4);
    assert!(levels[2] < 1e-3, "harmonic 3 off: {levels:?}");
    // the bars describe the layer shown: Layer 2 is a plain saw an octave up
    h.app.synth_panel.waveform.layer = 1;
    h.frame(vec![]);
    let shown = h.app.synth_panel.waveform.harmonics.levels.clone();
    let (want, _) = sculpt::harmonic_levels(&rawdawg_dsp::wavetable::cycles::saw(), sculpt::MAX_HARMONICS);
    assert!(shown.iter().zip(&want).all(|(a, b)| (a - b).abs() < 1e-3), "layer 2's harmonics: {:?}", &shown[..4]);
}

#[test]
fn a_drag_abandoned_by_switching_views_is_committed_and_does_not_eat_the_next_edit() {
    use rawdawg_ui::envelope::{Adsr, AdsrPoint, curve_rect, point_pos};
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let a = h.app.project.channels[0].instrument.id;
    let saved = |h: &Harness, i: usize| -> rawdawg_synthesizer::Patch { serde_json::from_value(h.app.project.channels[i].instrument.state.clone()).unwrap() };
    let rect = h.scroll_into_view("the envelope", |h| {
        h.frame(vec![]);
        h.ctx.read_response(super::synth_panel::envelope_id(a)).map(|r| r.rect)
    });
    let env = saved(&h, 0).amp_env;
    let from = point_pos(curve_rect(rect), &Adsr { attack_s: env.attack_s, decay_s: env.decay_s, sustain: env.sustain, release_s: env.release_s }, AdsrPoint::Release);
    let depth = h.app.history.undo_len();
    h.move_to(from);
    h.frame(vec![egui::Event::PointerButton { pos: from, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![egui::Event::PointerMoved(from + egui::vec2(40.0, 0.0))]);
    // F6 mid-drag: the envelope is gone when the button comes up
    h.app.editor_view = EditorView::Rack;
    h.frame(vec![egui::Event::PointerButton { pos: from + egui::vec2(40.0, 0.0), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![]);
    assert_eq!(h.app.history.undo_len(), depth + 1, "the drag was committed");
    assert!(saved(&h, 0).amp_env.release_s > env.release_s, "with its value");
    assert_eq!(h.app.synth_mirrors[&a].patch(), &saved(&h, 0), "the project holds what the synth plays");
    // another synth's edit is saved normally
    h.app.add_synth_channel();
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let attack_slider = |h: &mut Harness| {
        let l = h.node("Attack")?;
        h.drawn_nodes().into_iter().filter(|(t, r)| t == "Attack" && r.top() > l.bottom() - 1.0).map(|(_, r)| r).next()
    };
    let s = h.scroll_into_view("B's Attack slider", attack_slider);
    let before = saved(&h, 1).amp_env.attack_s;
    h.drag(s.center(), s.center() + egui::vec2(30.0, 0.0), egui::PointerButton::Primary);
    assert_ne!(saved(&h, 1).amp_env.attack_s, before, "B's edit reached the project");
}

#[test]
fn the_on_screen_piano_lights_and_names_what_the_mouse_plays() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let hint = h.scroll_into_view("the on-screen piano", |h| h.node("Click or drag to play"));
    // the keys are just above their hint row
    let key = egui::pos2(hint.left() + 30.0, hint.top() - 20.0);
    h.move_to(key);
    h.frame(vec![egui::Event::PointerButton { pos: key, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![]);
    let held = h.app.held_notes.pitches();
    assert_eq!(held.len(), 1, "the mouse holds one key");
    let name = super::held::describe(&held);
    let toolbar: Vec<String> = h.drawn_nodes().into_iter().filter(|(_, r)| r.center().y < 100.0).map(|(t, _)| t).collect();
    assert!(toolbar.contains(&name), "{name} in {toolbar:?}");
    assert!(filled_rects(&h.shapes()).iter().any(|(c, r)| *c == theme::KEY_HELD && r.contains(key)), "the key is lit");
    h.frame(vec![egui::Event::PointerButton { pos: key, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![]);
    assert!(h.app.held_notes.pitches().is_empty());
}

#[test]
fn the_running_status_puts_voices_first_and_only_shows_counters_that_matter() {
    let plain = super::running_status(3, 0.0, 0, 0, None);
    assert_eq!(plain.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), ["voices 3"]);
    let busy = super::running_status(12, 2.5, 4, 2, Some("plan error"));
    assert_eq!(busy.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(), ["voices 12", "limiter −2.5 dB", "dropped 4", "late MIDI 2", "plan error"]);
    assert_eq!(busy[2].1, theme::ERROR);
}

/// A saved project folder `root/<name>.rawdawg` with `notes` notes, at `revision`.
fn saved_song(root: &std::path::Path, name: &str, notes: usize, revision: u64) -> PathBuf {
    let dir = root.join(format!("{name}.rawdawg"));
    let mut p = rawdawg_project::Project::new_default(name, serde_json::to_value(rawdawg_synthesizer::Patch::default()).unwrap());
    p.revision = revision;
    p.patterns[0].lanes[0].notes = (0..notes)
        .map(|i| rawdawg_project::Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: rawdawg_types::NoteId::new(),
            tick: Tick(i as i64 * 240),
            duration_ticks: Tick(120),
            pitch: 60,
            velocity: 0.8,
            channel: 0,
        })
        .collect();
    rawdawg_project::save_project_dir(&dir, &p).unwrap();
    dir
}

fn add_note(h: &mut Harness, tick: i64) {
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    h.app.apply(Command::AddNotes {
        pattern_id: pid,
        channel_id: cid,
        notes: vec![rawdawg_project::Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: rawdawg_types::NoteId::new(),
            tick: Tick(tick),
            duration_ticks: Tick(120),
            pitch: 64,
            velocity: 0.8,
            channel: 0,
        }],
    });
}

/// A screen reader's or a switch control's click on a node.
fn accessibility_click(node: egui::accesskit::NodeId) -> egui::Event {
    egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
        action: egui::accesskit::Action::Click,
        target_node: node,
        target_tree: egui::accesskit::TreeId::ROOT,
        data: None,
    })
}

fn note_count(h: &Harness) -> usize {
    h.app.project.patterns[0].lanes[0].notes.len()
}

fn lock_file(dir: &std::path::Path) -> PathBuf {
    dir.join("recovery/lock.json")
}

/// Whether a project holds a lock record.
fn locked(dir: &std::path::Path) -> bool {
    rawdawg_project::lock::ProjectLock::read(dir).is_some()
}

#[test]
fn opening_another_project_asks_about_unsaved_changes_and_moves_the_lock() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-prompt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 3);
    let b = saved_song(&root, "B", 2, 3);
    let mut h = Harness::new(None);
    h.app.prefs.recent_projects = vec![a.clone(), b.clone()];
    h.app.request_open(a.clone());
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()));
    assert!(locked(&a), "A is locked");
    add_note(&mut h, 960);
    // Browser › Projects › B: asked first, nothing lost yet
    let click = |h: &mut Harness, text: &str| {
        h.frame(vec![]);
        h.frame(vec![]);
        let r = h.node(text).unwrap_or_else(|| panic!("{text:?} not drawn"));
        h.click_at(r.center(), egui::PointerButton::Primary);
    };
    click(&mut h, "B.rawdawg");
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t == "Save the current project before opening B.rawdawg?"));
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()));
    click(&mut h, "Cancel");
    assert_eq!((h.app.project_path.as_deref(), note_count(&h)), (Some(a.as_path()), 2), "cancelled: A with its edit");
    assert!(h.app.history.is_dirty() && h.app.history.can_undo());
    // again, discarding: B opens, locked; A's lock is released
    click(&mut h, "B.rawdawg");
    answer(&mut h, "Discard and open");
    assert_eq!((h.app.project_path.as_deref(), note_count(&h)), (Some(b.as_path()), 2));
    assert!(locked(&b), "the project opened from the list is locked");
    assert!(!locked(&a), "the one left is not");
    assert_eq!(rawdawg_project::load_project_dir(&a).unwrap().patterns[0].lanes[0].notes.len(), 1, "A as saved");
    // File › Open › Recent with an edit in B: Save and open keeps it
    add_note(&mut h, 1920);
    let open = super::open_window::viewport_id();
    h.app.show_open_window();
    h.settle_open();
    h.window_double_click(open, "A");
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(b.as_path()), "asked first");
    h.window_click(open, "Save and open");
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()));
    assert_eq!(rawdawg_project::load_project_dir(&b).unwrap().patterns[0].lanes[0].notes.len(), 3, "B was saved with its edit");
    assert!(locked(&a) && !locked(&b));
    // a project that is not dirty opens at once
    h.app.request_open(b.clone());
    assert_eq!(h.app.project_path.as_deref(), Some(b.as_path()));
    assert!(h.app.files.open_prompt.is_none());
    // a never-saved project: Save and open goes through Save As, then opens
    h.app.new_project();
    add_note(&mut h, 0);
    h.app.request_open(a.clone());
    answer(&mut h, "Save and open");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    h.settle_save_as();
    h.app.files.save_as.name = root.join("Fresh").display().to_string();
    h.window_click(super::save_as::viewport_id(), "Save");
    assert!(root.join("Fresh.rawdawg/project.json").is_file());
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()), "then the project asked for opened");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_question_that_takes_the_place_of_another_on_screen_is_armed_afresh() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-prompt-replaced-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 3);
    let b = saved_song(&root, "B", 2, 3);
    let c = saved_song(&root, "C", 1, 3);
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    h.app.prefs.recent_projects = vec![b.clone(), c.clone()];
    add_note(&mut h, 960);
    let asked = |h: &Harness| h.app.files.open_prompt.as_ref().map(|p| p.path.clone());
    let kept = |h: &mut Harness, why: &str| {
        assert_eq!((h.app.project_path.as_deref(), h.app.history.is_dirty(), note_count(h)), (Some(a.as_path()), true, 2), "{why}");
        assert!(locked(&a) && !locked(&b) && !locked(&c), "{why}");
        assert_eq!(rawdawg_project::load_project_dir(&a).unwrap().patterns[0].lanes[0].notes.len(), 1, "{why}: A not saved");
    };
    // Browser › Projects › B: asked; its answers armed once it has been there long enough
    click(&mut h, "B.rawdawg");
    assert_eq!(asked(&h), Some(b.clone()));
    for _ in 0..(super::file_window::QUESTION_READY_AFTER * 60.0) as usize + 4 {
        h.frame(vec![]);
    }
    // then C from the Browser, B's question still on screen: C's takes its place
    click(&mut h, "C.rawdawg");
    assert_eq!(asked(&h), Some(c.clone()));
    assert!(h.drawn_texts().iter().any(|t| t == "Save the current project before opening C.rawdawg?"));
    // C's question takes the care B's took, from its own start: Cancel has the keyboard, and
    // Discard and open or Save and open right after it appeared answer nothing
    assert_eq!(h.main_focus().as_deref(), Some("Cancel"), "Cancel has the keyboard again");
    click(&mut h, "Discard and open");
    kept(&mut h, "Discard and open before C's answers were armed");
    click(&mut h, "Save and open");
    kept(&mut h, "Save and open before C's answers were armed");
    assert_eq!(asked(&h), Some(c.clone()), "still asked about C");
    // armed, they answer: C opens, A's edit discarded
    answer(&mut h, "Discard and open");
    assert_eq!(h.app.project_path.as_deref(), Some(c.as_path()));
    assert!(locked(&c) && !locked(&a) && !locked(&b));
    assert_eq!(rawdawg_project::load_project_dir(&a).unwrap().patterns[0].lanes[0].notes.len(), 1, "A as saved");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_question_in_the_open_window_that_another_request_replaces_is_armed_afresh() {
    let music = save_as_fixture("open-question-replaced");
    let a = saved_song(&music, "A", 1, 3);
    let b = saved_song(&music, "B", 2, 3);
    // (in another folder: the Open window does not list it)
    let c = saved_song(&music.parent().unwrap().join("elsewhere"), "C", 1, 3);
    let mut h = Harness::new(None);
    h.ctx.set_embed_viewports(true);
    h.app.request_open(a.clone());
    h.app.prefs.recent_projects = vec![c.clone()];
    add_note(&mut h, 960);
    let asked = |h: &Harness| h.app.files.open_prompt.as_ref().map(|p| p.path.clone());
    let kept = |h: &mut Harness, why: &str| {
        assert_eq!((h.app.project_path.as_deref(), h.app.history.is_dirty(), note_count(h)), (Some(a.as_path()), true, 2), "{why}");
        assert!(locked(&a) && !locked(&b) && !locked(&c), "{why}");
    };
    // B chosen in the Open window (drawn inside the main window, which stays usable): asked
    // there, and armed once it has been there long enough
    open_window_from_the_menu(&mut h);
    click(&mut h, "B.rawdawg");
    click(&mut h, "Open");
    h.settle_open();
    assert_eq!(asked(&h), Some(b.clone()));
    for _ in 0..(super::file_window::QUESTION_READY_AFTER * 60.0) as usize + 4 {
        h.frame(vec![]);
    }
    // C asked for from the main window (Browser › Projects does this): the Open window's
    // question is now about C, and waits again before its answers count
    h.app.request_open(c.clone());
    assert_eq!(asked(&h), Some(c.clone()));
    click(&mut h, "Discard and open");
    kept(&mut h, "Discard and open before C's answers were armed");
    assert!(h.drawn_texts().iter().any(|t| t == "Save “A” before opening C.rawdawg?"), "still asked about C, in the Open window");
    answer(&mut h, "Discard and open");
    assert_eq!(h.app.project_path.as_deref(), Some(c.as_path()));
    assert!(locked(&c) && !locked(&a) && !locked(&b));
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

fn autosave_count(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir.join("recovery/autosave")).map_or(0, |r| r.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "json")).count())
}

/// Another rawDAWg (on another machine) holds `dir`.
fn foreign_lock(dir: &std::path::Path) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let live = rawdawg_project::lock::LockInfo { pid: 1, host: "elsewhere".into(), acquired_unix_ms: now };
    std::fs::create_dir_all(dir.join("recovery")).unwrap();
    std::fs::write(lock_file(dir), serde_json::to_vec(&live).unwrap()).unwrap();
}

/// Crash autosave of a saved song: `notes` more notes than it was saved with.
fn crash_autosave(dir: &std::path::Path, notes: usize) {
    let mut h = Harness::new(None);
    assert!(h.app.open_project_checked(dir.to_path_buf()));
    let before = note_count(&h);
    for t in 0..notes {
        add_note(&mut h, 1000 + t as i64 * 120);
    }
    h.app.autosave_now(dir);
    assert_eq!(note_count(&h), before + notes, "the notes fit the pattern");
    crash(h);
}

#[test]
fn kept_autosaves_survive_exit_new_and_save_and_only_this_sessions_autosaves_go() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-keep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = saved_song(&root, "K", 1, 5);
    crash_autosave(&dir, 2);
    assert_eq!(autosave_count(&dir), 1);
    // Keep saved version, then a clean exit: the kept autosave is still there and offered again
    let mut h = Harness::new(None);
    h.app.open_project_checked(dir.clone());
    assert_eq!(h.app.files.recovery.len(), 1);
    click(&mut h, "Keep saved version (keep autosaves)");
    assert!(h.app.files.recovery.is_empty());
    eframe::App::on_exit(&mut h.app);
    drop(h);
    assert_eq!(autosave_count(&dir), 1, "kept means kept");
    let mut h = Harness::new(None);
    h.app.open_project_checked(dir.clone());
    assert_eq!(h.app.files.recovery.len(), 1, "offered again");
    click(&mut h, "Keep saved version (keep autosaves)");
    // this session's own autosave goes with the save; the kept one stays
    add_note(&mut h, 0);
    h.app.autosave_now(&dir);
    assert_eq!(autosave_count(&dir), 2);
    h.app.save_project_checked();
    assert_eq!(autosave_count(&dir), 1, "only this session's autosave is removed");
    // the save is newer than the kept autosave: not offered as a crash any more
    drop(h);
    let mut h = Harness::new(None);
    h.app.open_project_checked(dir.clone());
    assert!(h.app.files.recovery.is_empty(), "{:?}", h.app.files.recovery);
    // New project and a discarded close leave it alone too
    add_note(&mut h, 0);
    h.app.autosave_now(&dir);
    h.app.new_project();
    assert_eq!(autosave_count(&dir), 1, "this session's autosave went, the kept one stayed");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_copy_open_read_only_neither_autosaves_nor_takes_the_other_ones_autosaves() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-readonly-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = saved_song(&root, "R", 1, 5);
    crash_autosave(&dir, 3); // the running one's autosave, as far as this window can tell
    foreign_lock(&dir);
    let mut h = Harness::new(None);
    assert!(h.app.open_project_checked(dir.clone()));
    assert!(h.app.files.read_only.is_some());
    assert!(h.app.files.recovery.is_empty(), "the running copy's autosaves are not a crash");
    add_note(&mut h, 0);
    h.app.files.last_autosave = None;
    h.frame(vec![]);
    assert_eq!(autosave_count(&dir), 1, "no autosave into the other copy's folder");
    h.app.new_project();
    eframe::App::on_exit(&mut h.app);
    assert_eq!(autosave_count(&dir), 1, "and nothing of it deleted");
    // taking the lock over (the other one crashed elsewhere): its autosave is offered
    let mut h = Harness::new(None);
    h.app.open_project_checked(dir.clone());
    h.app.take_over_lock();
    assert!(h.app.files.read_only.is_none());
    assert_eq!(h.app.files.recovery.len(), 1);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn save_as_a_failed_discard_and_open_and_a_failed_reopen_keep_what_they_must() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-session-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 5);
    // Save As leaves no autosave of this session in the old folder
    let mut h = Harness::new(None);
    h.app.open_project_checked(a.clone());
    add_note(&mut h, 0);
    h.app.autosave_now(&a);
    assert_eq!(autosave_count(&a), 1);
    h.app.save_project_as(root.join("C"));
    assert_eq!(autosave_count(&a), 0, "the work was saved (elsewhere)");
    drop(h);
    // Discard and open a project that fails to load: nothing is discarded
    let bad = root.join("Bad.rawdawg");
    std::fs::create_dir_all(&bad).unwrap();
    std::fs::write(bad.join("project.json"), b"{ broken").unwrap();
    let mut h = Harness::new(None);
    h.app.open_project_checked(a.clone());
    add_note(&mut h, 0);
    h.app.autosave_now(&a);
    h.app.request_open(bad.clone());
    answer(&mut h, "Discard and open");
    assert_eq!(h.app.project_path.as_ref(), Some(&a));
    assert_eq!(note_count(&h), 2, "the edit is still here");
    assert_eq!(autosave_count(&a), 1, "and its autosave");
    assert!(h.app.files.open_prompt.is_some(), "the prompt stays");
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t.starts_with("Could not open")), "and says why");
    click(&mut h, "Cancel");
    // reopening this project when its file is damaged keeps our lock on it
    let ours = rawdawg_project::lock::ProjectLock::read(&a).expect("locked");
    let manifest = std::fs::read(a.join("project.json")).unwrap();
    std::fs::write(a.join("project.json"), b"{ broken").unwrap();
    assert!(!h.app.open_project_checked(a.clone()));
    assert_eq!(rawdawg_project::lock::ProjectLock::read(&a), Some(ours), "still held by this window");
    std::fs::write(a.join("project.json"), manifest).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn recovering_asks_before_replacing_edits_made_while_the_offer_was_open() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-confirm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = saved_song(&root, "S", 1, 5);
    crash_autosave(&dir, 3);
    let mut h = Harness::new(None);
    h.app.open_project_checked(dir.clone());
    assert_eq!(h.app.files.recovery.len(), 1);
    add_note(&mut h, 0); // an edit while the offer is up
    click(&mut h, "Recover");
    assert_eq!(note_count(&h), 2, "not replaced yet");
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t.contains("recovering replaces them")));
    click(&mut h, "Replace my changes and recover");
    assert_eq!(note_count(&h), 4, "the autosave's 1 + 3 notes");
    assert!(h.app.files.recovery.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn opening_another_project_while_listening_to_an_autosave_plays_the_opened_one() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-listen-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = saved_song(&root, "L", 1, 5);
    let other = saved_song(&root, "O", 6, 5);
    crash_autosave(&dir, 3);
    let mut h = Harness::new(None);
    h.app.open_project_checked(dir.clone());
    h.app.autosave_now(&root.join("L.rawdawg"));
    assert!(h.app.files.last_autosave_note.is_some());
    click(&mut h, "Compare");
    click(&mut h, "Autosave");
    let notes = |p: &rawdawg_project::Project| p.patterns[0].lanes.iter().map(|l| l.notes.len()).sum::<usize>();
    assert_eq!(notes(&h.app.engine_project()), 4);
    assert!(h.app.open_project_checked(other.clone()));
    assert!(h.app.files.compare.is_none());
    assert_eq!(notes(&h.app.engine_project()), 6, "the opened project plays");
    assert!(h.app.files.last_autosave_note.is_none(), "the File menu does not show the other project's autosave");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn starting_on_the_marker_file_opens_the_folder_with_its_lock() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-marker-start-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = crate::prefs::absolute(&saved_song(&root, "M", 2, 5));
    let marker = dir.join(rawdawg_project::persist::PROJECT_MARKER);
    assert!(marker.is_file());
    let h = Harness::with_recovery_dir(Some(marker.to_str().unwrap()), None, root.join("unsaved"));
    assert_eq!(h.app.project_path.as_ref(), Some(&dir), "the folder, not the marker");
    assert!(h.app.files.read_only.is_none(), "{:?}", h.app.files.read_only);
    assert!(locked(&dir));
    assert_eq!(h.app.prefs.recent_projects.first(), Some(&dir));
    drop(h);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn never_saved_projects_are_offered_after_the_opened_projects_own_offer() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-both-offers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let recovery = root.join("unsaved");
    let dir = saved_song(&root, "B", 1, 5);
    crash_autosave(&dir, 2);
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    add_note(&mut h, 0);
    h.frame(vec![]);
    crash(h);
    let mut h = Harness::with_recovery_dir(Some(dir.to_str().unwrap()), None, recovery.clone());
    assert!(!h.app.files.recovery_unsaved && h.app.files.recovery.len() == 1, "the opened project's offer first");
    click(&mut h, "Keep saved version (keep autosaves)");
    h.frame(vec![]);
    assert!(h.app.files.recovery_unsaved && h.app.files.recovery.len() == 1, "then the never-saved one");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn preset_and_screenshot_runs_never_autosave_or_offer_recovery() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-preset-runs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let recovery = root.join("unsaved");
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    add_note(&mut h, 0);
    h.frame(vec![]);
    crash(h);
    let mut h = Harness::with_recovery_dir(None, Some("rack"), recovery.clone());
    assert!(h.app.files.recovery.is_empty(), "no offer in a preset run");
    add_note(&mut h, 0);
    h.frame(vec![]);
    assert!(h.app.unsaved_dir().is_none_or(|d| !d.exists()), "no autosave either");
    drop(h);
    let h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert_eq!(h.app.files.recovery.len(), 1, "the crash is still there for a normal start");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn save_and_open_or_close_on_a_read_only_project_keeps_the_prompt_and_says_why() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-readonly-prompt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 5);
    let b = saved_song(&root, "B", 1, 5);
    foreign_lock(&a);
    let mut h = Harness::new(None);
    h.app.open_project_checked(a.clone());
    add_note(&mut h, 0);
    h.app.request_open(b.clone());
    answer(&mut h, "Save and open");
    assert!(h.app.files.open_prompt.is_some(), "the prompt stays");
    assert_eq!(h.app.project_path.as_ref(), Some(&a));
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t.starts_with("Read-only")), "{:?}", h.app.files.prompt_note);
    click(&mut h, "Cancel");
    assert!(h.app.files.prompt_note.is_none() || h.app.files.open_prompt.is_none());
    h.app.files.close_prompt = true;
    click(&mut h, "Save and close");
    assert!(h.app.files.close_prompt && !h.app.files.closing, "not closed: nothing was saved");
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t.starts_with("Read-only")));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_crash_in_a_reopened_project_is_offered_for_recovery() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-reopen-crash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // saved after 25 edits in an earlier session
    let dir = saved_song(&root, "Rand", 1, 25);
    let mut h = Harness::new(None);
    h.app.open_project_checked(dir.clone());
    assert_eq!(h.app.history.revision(), 25, "this session's edits number after the saved ones");
    assert!(!h.app.history.is_dirty());
    for t in 1..=3 {
        add_note(&mut h, t * 240);
    }
    h.app.autosave_now(&dir);
    drop(h); // the crash (no save, no clean exit)
    let mut h = Harness::new(None);
    h.app.open_project_checked(dir.clone());
    assert_eq!(h.app.files.recovery.len(), 1, "the autosave with 3 more notes is offered");
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t == "Recover"));
    let c = h.app.files.recovery[0].clone();
    h.app.recover_from(&c);
    assert_eq!(note_count(&h), 4);
    assert!(h.app.history.revision() >= 28 && h.app.history.is_dirty(), "work after recovery is numbered above it too");
    let _ = std::fs::remove_dir_all(&root);
}

/// A crash: the process ends without running any destructor, so its lock stays behind.
fn crash(mut h: Harness) {
    std::mem::forget(h.app.files.lock.take());
    drop(h);
}

#[test]
fn a_crash_in_a_never_saved_project_is_offered_at_the_next_start() {
    let base = std::env::temp_dir().join(format!("rawdawg-ui-unsaved-crash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let recovery = base.join("unsaved");
    // a new project, a few edits, autosaved into the per-user folder
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert!(h.app.files.recovery.is_empty(), "nothing to offer on a first start");
    for t in 0..4 {
        add_note(&mut h, t * 240);
    }
    h.frame(vec![]);
    let own = h.app.unsaved_dir().unwrap();
    assert!(own.starts_with(&recovery));
    assert_eq!(std::fs::read_dir(own.join("recovery/autosave")).unwrap().count(), 1, "a never-saved project autosaves");
    assert!(locked(&own), "and holds its folder");
    crash(h);
    // the next start offers it, named with what it holds
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert!(h.app.files.recovery_unsaved && h.app.files.recovery.len() == 1);
    h.frame(vec![]);
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t.starts_with("rawDAWg did not close normally: a project was never saved")), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("1 channel, 4 notes, 0 clips")), "{texts:?}");
    assert!(h.node("Compare").is_none(), "nothing to compare a never-saved project with");
    let recover = h.node("Recover").unwrap();
    h.click_at(recover.center(), egui::PointerButton::Primary);
    assert_eq!(note_count(&h), 4, "the four notes are back");
    assert!(h.app.is_never_saved() && h.app.history.is_dirty());
    // Save asks where (in a folder of the user's, named after the project); Save As keeps it, and
    // the per-user folder is done with
    h.app.files.save_as.name = "/somewhere/typed/for/another/dialog".into();
    h.app.save_project_checked();
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "never into the hidden folder");
    assert_eq!(h.app.files.save_as.name, h.app.project.name, "no stale path proposed");
    assert!(!h.app.files.save_as.browser.dir.starts_with(&recovery), "the window does not show the per-user folder");
    h.app.save_project_as(base.join("Kept"));
    assert!(!h.app.history.is_dirty() && base.join("Kept.rawdawg/project.json").is_file());
    assert!(!own.exists(), "the per-user folder is removed once the project is saved elsewhere");
    drop(h);
    let h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert!(h.app.files.recovery.is_empty(), "nothing left to offer");
    drop(h);
    // work given up on purpose is not offered: New project, Discard and close, a clean exit
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    add_note(&mut h, 0);
    h.frame(vec![]);
    let discarded = h.app.unsaved_dir().unwrap();
    assert!(discarded.join("recovery/autosave").is_dir());
    h.app.new_project();
    assert!(!discarded.exists(), "New project removes the discarded work's folder");
    crash(h);
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert!(h.app.files.recovery.is_empty(), "New project discarded it");
    add_note(&mut h, 0);
    h.frame(vec![]);
    let closed = h.app.unsaved_dir().unwrap();
    h.app.history.mark_saved();
    eframe::App::on_exit(&mut h.app);
    assert!(!closed.exists(), "a clean exit removes it");
    drop(h);
    let h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert!(h.app.files.recovery.is_empty(), "a clean exit leaves nothing to recover");
    drop(h);
    // another running rawDAWg's never-saved project is not taken for a crash
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    add_note(&mut h, 0);
    h.frame(vec![]);
    let other = h.app.unsaved_dir().unwrap();
    crash(h);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let live = rawdawg_project::lock::LockInfo { pid: 1, host: "elsewhere".into(), acquired_unix_ms: now };
    std::fs::write(lock_file(&other), serde_json::to_vec(&live).unwrap()).unwrap();
    let h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert!(h.app.files.recovery.is_empty(), "held by a live rawDAWg");
    drop(h);
    // a folder without a lock was closed by an older version: not a crash either
    std::fs::remove_file(lock_file(&other)).unwrap();
    let h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert!(h.app.files.recovery.is_empty(), "no lock left behind, no crash");
    drop(h);
    // once that one is gone (its lock left behind by a process that ended), its work is
    // offered; Discard removes it for good
    let dead = rawdawg_project::lock::LockInfo { pid: std::process::id(), host: live_host(), acquired_unix_ms: now };
    std::fs::write(lock_file(&other), serde_json::to_vec(&dead).unwrap()).unwrap();
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert_eq!(h.app.files.recovery.len(), 1);
    h.frame(vec![]);
    let discard = h.node("Discard this project").unwrap();
    h.click_at(discard.center(), egui::PointerButton::Primary);
    assert!(!other.exists(), "its folder is gone");
    drop(h);
    let h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert!(h.app.files.recovery.is_empty());
    let _ = std::fs::remove_dir_all(&base);
}

/// Draw two frames, then click the widget labelled `label`.
fn click(h: &mut Harness, label: &str) {
    // a Save As drawn in this window may still be checking: let it answer, so the layout (and the
    // widget's place) has settled before the click, and what the click starts answers after it
    h.settle_workers();
    h.frame(vec![]);
    h.frame(vec![]);
    let r = h.drawn_nodes().into_iter().find(|(t, _)| t == label).map(|(_, r)| r).unwrap_or_else(|| panic!("{label:?} not drawn"));
    h.click_at(r.center(), egui::PointerButton::Primary);
    h.settle_workers();
}

/// Answer the main window's question about opening another project: its two answers that leave
/// the project are armed `QUESTION_READY_AFTER` after it appeared (frames of 1/60 s until then).
fn answer(h: &mut Harness, label: &str) {
    h.settle_workers();
    for _ in 0..(super::file_window::QUESTION_READY_AFTER * 60.0) as usize + 4 {
        h.frame(vec![]);
    }
    click(h, label);
}

/// This machine's name as the lock records it.
fn live_host() -> String {
    rawdawg_project::lock::hostname()
}

#[test]
fn two_crashed_never_saved_projects_are_offered_apart_and_handled_one_by_one() {
    let base = std::env::temp_dir().join(format!("rawdawg-ui-unsaved-two-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let recovery = base.join("unsaved");
    let mut dirs = Vec::new();
    for notes in [2, 5] {
        let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
        for t in 0..notes {
            add_note(&mut h, t * 240);
        }
        h.frame(vec![]);
        dirs.push(h.app.unsaved_dir().unwrap());
        crash(h);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // a third crashed before its first autosave, after an import wrote its working manifest
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    for t in 0..3 {
        add_note(&mut h, t * 240);
    }
    h.app.autosave_enabled = false;
    let third = h.app.working_dir().unwrap();
    assert!(third.join("project.json").is_file() && !third.join("recovery/autosave").exists());
    crash(h);
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert_eq!(h.app.files.recovery.len(), 3, "one line per project");
    assert_eq!(h.app.files.recovery[0].dir, third, "newest first");
    assert!(
        h.app.files.recovery_labels[0].contains("3 notes") && h.app.files.recovery_labels[1].contains("5 notes") && h.app.files.recovery_labels[2].contains("2 notes"),
        "{:?}",
        h.app.files.recovery_labels
    );
    h.frame(vec![]);
    // discard the chosen one only (the 5-note project)
    h.app.files.recovery_selected = 1;
    h.frame(vec![]);
    click(&mut h, "Discard this project");
    assert!(!dirs[1].exists() && dirs[0].exists() && third.exists());
    assert_eq!(h.app.files.recovery.len(), 2, "the others are still offered");
    // another window recovers the 2-note one first: this one refuses rather than share it
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let taken = rawdawg_project::lock::LockInfo { pid: 1, host: "elsewhere".into(), acquired_unix_ms: now };
    std::fs::write(lock_file(&dirs[0]), serde_json::to_vec(&taken).unwrap()).unwrap();
    h.app.files.recovery_selected = 1;
    h.frame(vec![]);
    click(&mut h, "Recover");
    assert_eq!(note_count(&h), 0, "not recovered");
    assert!(h.app.status_line.contains("recovered in another rawDAWg window"), "{}", h.app.status_line);
    assert_eq!(h.app.files.recovery.len(), 1);
    // the manifest-only crash is recovered from its working manifest
    h.frame(vec![]);
    click(&mut h, "Recover");
    assert_eq!(note_count(&h), 3);
    assert_eq!(h.app.project_path.as_ref(), Some(&third));
    assert!(h.app.files.recovery.is_empty());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn splitting_audio_and_automation_clips_changes_nothing_you_hear() {
    use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
    let fixture = PathBuf::from("../../fixtures/demo-song.rawdawg");
    let mut h = Harness::new(Some("../../fixtures/demo-song.rawdawg"));
    h.frame(vec![]);
    let render = |p: &rawdawg_project::Project| {
        let opts = OfflineOptions { mode: TransportMode::Song, tail_seconds: 0.0, project_dir: Some(fixture.clone()), ..OfflineOptions::default() };
        render_project(p, &opts).expect("render").0
    };
    let before = render(&h.app.project);
    let audio = h.app.project.clips.iter().find(|c| matches!(c.content, rawdawg_project::ClipContent::Audio { .. })).unwrap().clone();
    let auto = h.app.project.clips.iter().find(|c| matches!(c.content, rawdawg_project::ClipContent::Automation { .. })).unwrap().clone();
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    let row = |h: &Harness, track| h.app.project.tracks.iter().position(|t| t.id == track).unwrap();
    // right-click › Split here, on the sample at beat 2 (0.5 s) and on the ramp at bar 4
    let split_here = |h: &mut Harness, tick: i64, row: usize| {
        let p = super::playlist::lane_point(&h.app.playlist, surface, tick, row);
        h.click_at(p, egui::PointerButton::Secondary);
        h.frame(vec![]);
        let entry = h.drawn_nodes().into_iter().find(|(t, _)| t.starts_with("Split here")).map(|(_, r)| r).expect("Split here");
        h.click_at(entry.center(), egui::PointerButton::Primary);
    };
    let audio_row = row(&h, audio.track_id);
    split_here(&mut h, 960, audio_row);
    let halves: Vec<rawdawg_project::Clip> = h.app.project.clips.iter().filter(|c| c.track_id == audio.track_id).cloned().collect();
    assert_eq!(halves.len(), 2, "split in two");
    let bounds = |c: &rawdawg_project::Clip| match &c.content {
        rawdawg_project::ClipContent::Audio { source_offset_frames, source_length_frames, fade_in_frames, fade_out_frames, .. } => {
            (*source_offset_frames, *source_length_frames, *fade_in_frames, *fade_out_frames)
        }
        _ => unreachable!(),
    };
    let (l, r) = if halves[0].start_tick.0 == 0 { (&halves[0], &halves[1]) } else { (&halves[1], &halves[0]) };
    assert_eq!(bounds(l), (0, 24_000, 480, 0), "the left half's sample ends at the split, it keeps the fade-in");
    assert_eq!(bounds(r), (24_000, 24_000, 0, 4_800), "the right half continues from there with the fade-out");
    let auto_row = row(&h, auto.track_id);
    split_here(&mut h, 3 * 3840, auto_row);
    let ramps: Vec<i64> = h
        .app
        .project
        .clips
        .iter()
        .filter_map(|c| match &c.content {
            rawdawg_project::ClipContent::Automation { source_offset_ticks, .. } => Some(source_offset_ticks.0),
            _ => None,
        })
        .collect();
    assert_eq!(ramps.len(), 2);
    assert!(ramps.contains(&0) && ramps.contains(&3840), "the second half of the ramp continues it: {ramps:?}");
    // the song renders the same as before the splits
    let after = render(&h.app.project);
    assert_eq!(before.len(), after.len());
    let worst = before.iter().zip(&after).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert!(worst < 1e-4, "splits are inaudible: largest difference {worst}");
    // a split after the sample has ended (the clip runs on in silence) only trims the clip
    h.app.undo();
    h.app.undo();
    let clips = h.app.project.clips.len();
    split_here(&mut h, 2400, audio_row);
    assert_eq!(h.app.project.clips.len(), clips, "nothing to the right but silence: no new clip");
    let trimmed = h.app.project.clips.iter().find(|c| c.id == audio.id).unwrap();
    assert_eq!(bounds(trimmed), (0, 48_000, 480, 4_800), "the whole sample, once");
    assert_eq!(render(&h.app.project), before, "still the same sound");
}

#[test]
fn splitting_a_44k_sample_inside_its_fades_changes_nothing_you_hear() {
    use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
    use rawdawg_project::{ClipContent, Command};
    let root = std::env::temp_dir().join(format!("rawdawg-ui-split-fades-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // one second of 220 Hz at 44.1 kHz, in a 48 kHz project
    let wav = root.join("tone44k.wav");
    {
        let spec = hound::WavSpec { channels: 1, sample_rate: 44_100, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        for i in 0..44_100 {
            w.write_sample(((i as f32 * 220.0 * std::f32::consts::TAU / 44_100.0).sin() * 16_000.0) as i16).unwrap();
        }
        w.finalize().unwrap();
    }
    let mut h = Harness::new(None);
    assert_eq!(h.app.project.sample_rate_hz.0, 48_000);
    let id = rawdawg_types::AssetId::from_hex(&h.app.import_asset_only(&wav).unwrap()).unwrap();
    let track = rawdawg_project::Track { id: rawdawg_types::TrackId::new(), name: "Audio".into(), color: None, mute: false, solo: false, height: None, mixer_id: None };
    let tid = track.id;
    h.app.apply(Command::AddTrack { track, index: None });
    let mut clip = super::playlist::audio_clip_for(&h.app, &id, tid, 0).expect("measured");
    assert_eq!(clip.length_ticks, Tick(1920), "one second is two beats at 120 BPM, read at the file's own rate");
    // 0.4 s fades in and out (source frames)
    if let ClipContent::Audio { fade_in_frames, fade_out_frames, .. } = &mut clip.content {
        (*fade_in_frames, *fade_out_frames) = (17_640, 17_640);
    }
    let cid = clip.id;
    h.app.apply(Command::AddClip { clip });
    let render = |h: &Harness| {
        let opts =
            OfflineOptions { mode: TransportMode::Song, tail_seconds: 0.0, end_tick: Some(Tick(1920)), project_dir: h.app.project_path.clone(), ..OfflineOptions::default() };
        render_project(&h.app.project, &opts).expect("render").0
    };
    let before = render(&h);
    assert!(rawdawg_dsp::math::rms(&before) > 0.05, "the tone plays");
    // split at 0.2 s (inside the fade-in), then the right part at 0.8 s (inside the fade-out)
    let split = |h: &mut Harness, id: rawdawg_types::ClipId, at: i64| {
        let c = h.app.project.clips.iter().find(|c| c.id == id).unwrap().clone();
        let mut cmds = Vec::new();
        super::playlist::split_clips_at(&mut h.app, &mut cmds, &[c], at);
        for cmd in cmds {
            h.app.apply(cmd);
        }
    };
    split(&mut h, cid, 384);
    let right = h.app.project.clips.iter().find(|c| c.track_id == tid && c.start_tick == Tick(384)).unwrap().id;
    split(&mut h, right, 1536);
    let parts: Vec<(i64, u64, u64, u64, u64, u64, u64)> = {
        let mut v: Vec<_> = h
            .app
            .project
            .clips
            .iter()
            .filter(|c| c.track_id == tid)
            .map(|c| match &c.content {
                ClipContent::Audio { source_offset_frames, source_length_frames, fade_in_frames, fade_in_offset_frames, fade_out_frames, fade_out_offset_frames, .. } => {
                    (c.start_tick.0, *source_offset_frames, *source_length_frames, *fade_in_frames, *fade_in_offset_frames, *fade_out_frames, *fade_out_offset_frames)
                }
                _ => unreachable!(),
            })
            .collect();
        v.sort();
        v
    };
    assert_eq!(
        parts,
        vec![
            (0, 0, 8_820, 17_640, 0, 0, 0),                     // the fade-in begins; it never reaches the fade-out
            (384, 8_820, 26_460, 17_640, 8_820, 17_640, 8_820), // continues the fade-in, reaches the fade-out's start
            (1536, 35_280, 8_820, 0, 0, 17_640, 0),             // the fade-in is over; the fade-out's last 0.2 s
        ],
        "cut at the file's own rate (44.1 kHz), each part playing its piece of the ramps"
    );
    let after = render(&h);
    assert_eq!(before.len(), after.len());
    let worst = before.iter().zip(&after).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert!(worst < 1e-3, "splits inside fades are inaudible: largest difference {worst}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn trimming_the_left_edge_stops_at_the_files_start_and_keeps_automation_in_place() {
    use rawdawg_project::{ClipContent, Command};
    let mut h = Harness::new(Some("../../fixtures/demo-song.rawdawg"));
    h.frame(vec![]);
    let audio = h.app.project.clips.iter().find(|c| matches!(c.content, ClipContent::Audio { .. })).unwrap().clone();
    let auto = h.app.project.clips.iter().find(|c| matches!(c.content, ClipContent::Automation { .. })).unwrap().clone();
    // move both clips a bar right, so their left edges have room to be dragged left
    for c in [&audio, &auto] {
        h.app.apply(Command::UpdateClip { clip: rawdawg_project::Clip { start_tick: Tick(c.start_tick.0 + 3840), ..c.clone() } });
    }
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    let row = |h: &Harness, track| h.app.project.tracks.iter().position(|t| t.id == track).unwrap();
    let clip = |h: &Harness, id| h.app.project.clips.iter().find(|c| c.id == id).unwrap().clone();
    // the audio clip's left edge, dragged a whole bar left: it stops where the file starts
    let (start, arow) = (clip(&h, audio.id).start_tick.0, row(&h, audio.track_id));
    let from = super::playlist::lane_point(&h.app.playlist, surface, start, arow) + egui::vec2(2.0, 0.0);
    let to = super::playlist::lane_point(&h.app.playlist, surface, start - 3840, arow) + egui::vec2(2.0, 0.0);
    h.drag(from, to, egui::PointerButton::Primary);
    let a = clip(&h, audio.id);
    assert_eq!(a.start_tick.0, start, "the file starts there: the edge goes no further (the audio does not slide)");
    assert!(matches!(a.content, ClipContent::Audio { source_offset_frames: 0, .. }));
    // trimming an automation clip's start keeps its curve where it was in time
    let (astart, rrow) = (clip(&h, auto.id).start_tick.0, row(&h, auto.track_id));
    let from = super::playlist::lane_point(&h.app.playlist, surface, astart, rrow) + egui::vec2(2.0, 0.0);
    let to = super::playlist::lane_point(&h.app.playlist, surface, astart + 960, rrow) + egui::vec2(2.0, 0.0);
    h.drag(from, to, egui::PointerButton::Primary);
    let t = clip(&h, auto.id);
    assert_eq!(t.start_tick.0, astart + 960, "trimmed a beat");
    assert!(matches!(t.content, ClipContent::Automation { source_offset_ticks: Tick(960), .. }), "{:?}", t.content);
}

#[test]
fn transpose_and_voices_show_and_take_their_real_values() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.app.synth_panel.advanced = true;
    h.frame(vec![]);
    let saved = |h: &Harness| -> rawdawg_synthesizer::Patch { serde_json::from_value(h.app.project.channels[0].instrument.state.clone()).unwrap() };
    // the instrument's Transpose (tuning), not the oscillators' Transpose column: the one whose
    // row reads +0 st
    let row_of = |h: &mut Harness, label: egui::Rect| -> Vec<(String, egui::Rect)> {
        h.drawn_nodes().into_iter().filter(|(_, r)| (r.center().y - label.center().y).abs() < 6.0 && r.left() > label.right()).collect()
    };
    let label = h.scroll_into_view("Transpose", |h| {
        let labels: Vec<egui::Rect> = h.drawn_nodes().into_iter().filter(|(t, _)| t == "Transpose").map(|(_, r)| r).collect();
        labels.into_iter().find(|l| row_of(h, *l).iter().any(|(t, _)| t == "+0 st"))
    });
    let row = row_of(&mut h, label);
    assert!(row.iter().any(|(t, _)| t == "+0 st"), "the readout says +0 st: {row:?}");
    let value = row.iter().filter(|(t, _)| t == "0").map(|(_, r)| *r).next().expect("the slider's value box shows 0, not 48");
    // type 12 into it, as a user does
    h.click_at(value.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    for _ in 0..4 {
        h.key(egui::Key::Backspace, egui::Modifiers::NONE);
    }
    h.frame(vec![egui::Event::Text("12".into())]);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    h.frame(vec![]);
    assert_eq!(saved(&h).tuning.transpose_semitones, 12, "an octave up, not three octaves down");
    assert!(row_of(&mut h, label).iter().any(|(t, _)| t == "+12 st"), "the readout says +12 st");
    // Voices reads 32, the voice count the project stores
    let voices = h.scroll_into_view("Voices", |h| h.node("Voices"));
    let row: Vec<String> = h.drawn_nodes().into_iter().filter(|(_, r)| (r.center().y - voices.center().y).abs() < 6.0).map(|(t, _)| t).collect();
    assert!(row.iter().any(|t| t == "32"), "{row:?}");
    assert!(!row.iter().any(|t| t == "31"));
}

#[test]
fn export_creates_a_folder_typed_with_the_name() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-export-folder-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut h = Harness::new(None);
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    h.app.apply(Command::AddNotes {
        pattern_id: pid,
        channel_id: cid,
        notes: vec![rawdawg_project::Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: rawdawg_types::NoteId::new(),
            tick: Tick(0),
            duration_ticks: Tick(480),
            pitch: 60,
            velocity: 0.8,
            channel: 0,
        }],
    });
    h.app.project_path = Some(root.clone());
    h.app.export.song = false;
    h.app.export.open = true;
    h.frame(vec![]);
    h.app.export.path = "mixes/bounces/final".into();
    // MIDI
    super::export::request_midi(&mut h.app);
    assert!(root.join("mixes/bounces/final.mid").is_file(), "{:?}", h.app.export.last_result);
    // audio, on its worker
    std::fs::remove_dir_all(root.join("mixes")).unwrap();
    h.app.export.tail_seconds = 0.0;
    super::export::request_audio(&mut h.app);
    for _ in 0..2000 {
        super::export::poll(&mut h.app);
        if !h.app.export.running() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let wav = root.join("mixes/bounces/final.wav");
    assert!(wav.is_file(), "{:?}", h.app.export.last_result);
    assert!(h.app.export.last_result.as_deref().is_some_and(|r| !r.starts_with("Export failed")), "{:?}", h.app.export.last_result);
    // stems into a folder that does not exist yet, next to the main file
    let run = |h: &mut Harness| {
        super::export::request_audio(&mut h.app);
        for _ in 0..2000 {
            super::export::poll(&mut h.app);
            if !h.app.export.running() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    h.app.export.path = "stems/take".into();
    h.app.export.stems = true;
    run(&mut h);
    let stems = std::fs::read_dir(root.join("stems/take-stems")).map(|r| r.count()).unwrap_or(0);
    assert!(root.join("stems/take.wav").is_file() && stems > 0, "{:?}", h.app.export.last_result);
    // a folder that cannot be made (a file is in the way): said so, nothing written
    std::fs::write(root.join("blocked"), b"a file").unwrap();
    h.app.export.stems = false;
    h.app.export.path = "blocked/mix".into();
    run(&mut h);
    assert!(h.app.export.last_result.as_deref().is_some_and(|r| r.contains("Could not create the folder")), "{:?}", h.app.export.last_result);
    super::export::request_midi(&mut h.app);
    assert!(h.app.export.last_result.as_deref().is_some_and(|r| r.contains("Could not create the folder")), "{:?}", h.app.export.last_result);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_project_takes_its_folder_name_and_can_be_renamed() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-rename-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut h = Harness::new(None);
    h.app.new_project();
    add_note(&mut h, 0);
    assert_eq!(h.app.project.name, "Untitled");
    // Save As names an untitled project after its folder; exports follow
    h.app.save_project_as(root.join("RandA"));
    assert_eq!(h.app.project.name, "RandA");
    assert_eq!(rawdawg_project::load_project_dir(&root.join("RandA.rawdawg")).unwrap().name, "RandA", "saved with the name");
    h.app.export.open = true;
    h.frame(vec![]);
    assert!(h.app.export.path.ends_with("RandA.wav"), "{}", h.app.export.path);
    // Save As again: a name that matched its folder follows the new folder
    h.app.save_project_as(root.join("RandB"));
    assert_eq!(h.app.project.name, "RandB");
    h.frame(vec![]);
    assert!(h.app.export.path.ends_with("RandB.wav"), "{}", h.app.export.path);
    // File › Rename project…: type, Enter; one undo step
    h.app.export.open = false;
    h.frame(vec![]);
    let file = h.node("File").unwrap();
    h.click_at(file.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    let item = h.drawn_nodes().into_iter().find(|(t, _)| t.starts_with("Rename project")).map(|(_, r)| r).expect("the menu item");
    h.click_at(item.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    let ctrl = egui::Modifiers { ctrl: true, command: true, ..Default::default() };
    h.key_event(egui::Key::A, true, false, ctrl);
    h.key_event(egui::Key::A, false, false, ctrl);
    h.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE), egui::Event::Text("Night Drive".into())]);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(h.app.project.name, "Night Drive");
    assert!(h.app.files.rename.is_none(), "the window closed");
    // the export proposes the new name (it was not typed by the user)
    h.app.export.open = true;
    h.frame(vec![]);
    assert!(h.app.export.path.ends_with("Night Drive.wav"), "{}", h.app.export.path);
    // a path the user typed is kept through a rename
    h.app.export.path = root.join("mine").display().to_string();
    h.app.export.path_custom_for_tests();
    h.app.rename_project("Night Drive 2");
    h.frame(vec![]);
    assert!(h.app.export.path.ends_with("mine"), "{}", h.app.export.path);
    h.app.undo();
    h.app.export.open = false;
    // a name the user chose stays through Save As
    h.app.save_project_as(root.join("Elsewhere"));
    assert_eq!(h.app.project.name, "Night Drive");
    h.app.undo();
    assert_eq!(h.app.project.name, "RandB", "the rename is one undo step");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn opening_a_song_starts_it_at_bar_one() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-playhead-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 1);
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    h.app.seek(3 * 3840);
    h.frame(vec![]);
    assert_eq!(h.app.playhead_tick(), Some(3 * 3840));
    h.app.request_open(PathBuf::from("../../fixtures/demo-song.rawdawg"));
    assert_eq!(h.app.playhead_tick(), Some(0), "the new song starts at its beginning");
    h.frame(vec![]);
    let toolbar: Vec<String> = h.drawn_nodes().into_iter().filter(|(_, r)| r.center().y < 100.0).map(|(t, _)| t).collect();
    assert!(toolbar.iter().any(|t| t == "1:1"), "{toolbar:?}");
    h.app.seek(3840);
    h.app.new_project();
    assert_eq!(h.app.playhead_tick(), Some(0), "so does a new project");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn enter_confirms_and_escape_cancels_dialogs_and_the_effect_search() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-enter-esc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut h = Harness::new(None);
    add_note(&mut h, 0);
    // Ctrl+S on a new project: type a path into the Save As window's name, Enter saves
    h.key_event(egui::Key::S, true, false, egui::Modifiers { ctrl: true, command: true, ..Default::default() });
    h.key_event(egui::Key::S, false, false, egui::Modifiers::NONE);
    h.frame(vec![]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    let save_as = super::save_as::viewport_id();
    h.window_key(save_as, egui::Key::A, egui::Modifiers::COMMAND);
    h.window_type(save_as, &root.join("EnterTest").display().to_string());
    h.window_key(save_as, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(root.join("EnterTest.rawdawg/project.json").is_file(), "{:?} {:?}", h.app.files.save_as.name, h.app.files.error);
    assert!(h.app.files.dialog.is_none() && !h.app.history.is_dirty());
    // File › Open…: Escape closes it, also with the field unfocused (and it is not a panic)
    let open = super::open_window::viewport_id();
    h.app.show_open_window();
    h.settle_open();
    h.window_key(open, egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "Escape cancelled Open");
    h.app.show_open_window();
    h.settle_open();
    h.window_click(open, "Recent projects");
    assert!(h.window_focus(open).is_none(), "the field has no focus");
    h.window_key(open, egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "also when the field has no focus");
    // Enter in Open opens
    h.app.show_open_window();
    h.settle_open();
    h.window_type(open, &std::env::current_dir().unwrap().join("../../fixtures/demo-song.rawdawg").display().to_string());
    h.window_key(open, egui::Key::Enter, egui::Modifiers::NONE);
    h.settle_open();
    assert!(h.app.project_path.as_ref().is_some_and(|p| p.ends_with("demo-song.rawdawg")), "{:?} {:?}", h.app.project_path, h.app.files.error);
    // Settings closes on Escape
    h.app.show_settings = true;
    h.frame(vec![]);
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.show_settings);
    // the mixer's effect search: Enter adds the only match; it starts empty when reopened
    h.app.editor_view = EditorView::Mixer;
    h.app.mixer.selected = Some(h.app.project.mixer.master_id);
    h.frame(vec![]);
    let add = h.scroll_into_view("+ Add effect", |h| h.node("+ Add effect"));
    h.click_at(add.center(), egui::PointerButton::Primary);
    h.frame(vec![egui::Event::Text("Delay".into())]);
    let inserts = |h: &Harness| h.app.project.mixer_channel(h.app.project.mixer.master_id).unwrap().inserts.len();
    let before = inserts(&h);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(inserts(&h), before + 1, "Enter added the Delay");
    assert!(!h.app.mixer.add_open);
    h.app.editor_view = EditorView::Mixer;
    h.frame(vec![]);
    let add = h.scroll_into_view("+ Add effect", |h| h.node("+ Add effect"));
    h.click_at(add.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    assert_eq!(h.app.mixer.add_search_text(), "", "a fresh search, not \"DelayDelay\"");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.mixer.add_open, "Escape closes the search");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn enter_confirms_only_from_the_field_and_never_on_the_frame_a_dialog_opens_nor_in_new() {
    let mut h = Harness::new(None);
    add_note(&mut h, 0);
    // New: Enter does not throw the unsaved changes away
    h.app.files.dialog = Some(super::project_files::FileDialog::New);
    h.frame(vec![]);
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(note_count(&h), 1, "Enter in New discards nothing");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::New));
    click(&mut h, "Cancel");
    // the Enter that opened a dialog (a menu entry chosen with the keyboard) does not confirm it
    h.app.history.mark_saved();
    let open = super::open_window::viewport_id();
    let demo = std::env::current_dir().unwrap().join("../../fixtures/demo-song.rawdawg").display().to_string();
    let enter = |pressed| egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
    h.app.show_open_window();
    h.app.files.open.text = demo.clone();
    h.in_window_now(open, vec![enter(true)]);
    h.in_window_now(open, vec![enter(false)]);
    h.settle_open();
    assert!(h.app.project_path.is_none(), "not opened by the Enter of the frame it appeared");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open));
    // nor when that Enter finds no field with the keyboard (the list's Enter opens what is named)
    h.window_key(open, egui::Key::Escape, egui::Modifiers::NONE);
    h.app.show_open_window();
    h.app.files.focus_field = false;
    h.app.files.open.text = demo.clone();
    // (the folder's contents are there on that frame: without them the list takes no key anyway)
    let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !h.app.files.open.browser.poll() {
        assert!(std::time::Instant::now() < until, "the folder was never read");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    h.in_window_now(open, vec![enter(true)]);
    h.in_window_now(open, vec![enter(false)]);
    h.settle_open();
    assert!(h.app.project_path.is_none() && h.app.files.dialog.is_some(), "not by the list's Enter either");
    // a button with the keyboard takes Enter for itself: on Cancel it cancels, it does not open
    h.app.files.open.text = demo.clone();
    let cancel = h.window_node_id(open, "Cancel").expect("Cancel");
    h.in_window(
        open,
        vec![egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Focus,
            target_node: cancel,
            target_tree: egui::accesskit::TreeId::ROOT,
            data: None,
        })],
    );
    assert_eq!(h.window_focus(open).as_deref(), Some("Cancel"));
    h.window_key(open, egui::Key::Enter, egui::Modifiers::NONE);
    h.settle_open();
    assert!(h.app.project_path.is_none() && h.app.files.dialog.is_none(), "Enter on Cancel");
    // from the field it opens
    h.app.show_open_window();
    h.settle_open();
    h.window_type(open, &demo);
    h.window_key(open, egui::Key::Enter, egui::Modifiers::NONE);
    h.settle_open();
    assert!(h.app.project_path.as_ref().is_some_and(|p| p.ends_with("demo-song.rawdawg")));
    // Rename keeps its own focus: opening it while Save As is pending does not steal that flag
    h.app.files.rename = Some("Song".into());
    h.app.files.focus_rename = true;
    h.app.files.focus_field = false;
    h.frame(vec![]);
    h.frame(vec![]);
    assert!(h.ctx.memory(|m| m.focused().is_some()), "the rename field has the keyboard");
}

#[test]
fn escape_goes_to_a_gesture_then_a_menu_then_the_dialog_and_otherwise_is_panic() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::PianoRoll;
    h.frame(vec![]);
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    let p = super::piano_roll::grid_point(&h.app.piano_roll, surface, 960 + 100, 64.5);
    h.click_at(p, egui::PointerButton::Primary);
    assert_eq!(h.lane_notes().len(), 1);
    // a drag of the note in progress, with the Rename window open
    let from = super::piano_roll::grid_point(&h.app.piano_roll, surface, 960 + 60, 64.5);
    let to = super::piano_roll::grid_point(&h.app.piano_roll, surface, 1920 + 60, 66.5);
    h.move_to(from);
    h.frame(vec![egui::Event::PointerButton { pos: from, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![egui::Event::PointerMoved(to)]);
    h.frame(vec![egui::Event::PointerMoved(to)]);
    assert!(h.app.piano_roll.gesture_active());
    h.app.files.rename = Some("Song".into());
    h.frame(vec![]);
    h.frame(vec![egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }]);
    assert!(!h.app.piano_roll.gesture_active(), "the gesture is cancelled");
    assert_eq!(h.lane_notes()[0].tick, Tick(960), "the note stays where it was");
    assert!(h.app.files.rename.is_some(), "the dialog stays");
    h.frame(vec![egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: false, repeat: false, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![egui::Event::PointerButton { pos: to, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![]);
    // an open menu takes Escape before the dialog
    let file = h.node("File").unwrap();
    h.click_at(file.center(), egui::PointerButton::Primary);
    assert!(egui::Popup::is_any_open(&h.ctx), "the File menu is open");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!egui::Popup::is_any_open(&h.ctx), "Escape closed the menu");
    assert!(h.app.files.rename.is_some(), "not the dialog");
    // holding Escape closes the frontmost dialog only, not the one under it as the key repeats;
    // Settings opens over the rename, so it is the frontmost
    h.app.show_settings = true;
    h.frame(vec![]);
    let esc = |pressed| egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
    h.frame(vec![esc(true)]);
    assert!(!h.app.show_settings, "a fresh press closes the frontmost");
    for _ in 0..3 {
        h.frame(vec![esc(true)]); // the platform's key repeat (egui marks it as a repeat)
    }
    h.frame(vec![esc(false)]);
    assert!(h.app.files.rename.is_some(), "the repeats did not close the rename under it");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.rename.is_none(), "the next press does");
    // with nothing to cancel it is the panic key: held notes are released
    h.app.held_notes.track(&TimedEvent::note_on(0, rawdawg_types::events::EventSource::Mouse, 0, 7, 60, 0.8));
    assert!(h.app.held_notes.contains(60));
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.held_notes.contains(60), "Escape is panic");
}

/// The menu bar's menus, each with the start of an item that menu alone draws.
const BAR_MENUS: [(&str, &str); 4] = [("File", "Save As…"), ("Edit", "Undo "), ("View", "Channel rack (F6)"), ("Help", "User guide (offline)")];

/// The menus of the menu bar whose items are drawn, two frames on (a popup's first frame is an
/// invisible sizing pass: a menu opened a frame late shows by then).
fn open_bar_menus(h: &mut Harness) -> Vec<&'static str> {
    h.frame(vec![]);
    h.frame(vec![]);
    let texts = h.drawn_texts();
    BAR_MENUS.iter().filter(|(_, item)| texts.iter().any(|t| t.starts_with(item))).map(|(menu, _)| *menu).collect()
}

/// The titles of the menu bar, in order.
fn bar_titles(h: &mut Harness) -> Vec<egui::Rect> {
    h.frame(vec![]);
    BAR_MENUS.iter().map(|(menu, _)| h.node(menu).unwrap_or_else(|| panic!("{menu} in the menu bar"))).collect()
}

#[test]
fn once_a_menu_is_open_hovering_another_in_the_menu_bar_opens_that_one() {
    // as in any application's menu bar: File opened by a click, the pointer slid over Edit
    // opens Edit in its place, and so on along the bar and back; before any click, hovering
    // opens nothing
    let mut h = Harness::new(None);
    let bar = bar_titles(&mut h);
    // (the pointer's first position in the window is no movement: it comes from File)
    h.move_to(bar[0].center());
    h.move_to(bar[1].center());
    assert!(open_bar_menus(&mut h).is_empty(), "the pointer moving onto Edit with no menu open opens nothing");
    // nor with another popup open (the playlist's Snap list): only a menu of the bar switches
    let snap = h.node("Beat").expect("the playlist's Snap list");
    h.click_at(snap.center(), egui::PointerButton::Primary);
    assert!(egui::Popup::is_any_open(&h.ctx), "the Snap list is open");
    h.move_to(bar[0].center());
    h.move_to(bar[1].center());
    assert!(open_bar_menus(&mut h).is_empty(), "the pointer moving along the bar with the Snap list open opens no menu");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    h.click_at(bar[0].center(), egui::PointerButton::Primary);
    assert_eq!(open_bar_menus(&mut h), ["File"], "the click opened File");
    for (i, (menu, _)) in BAR_MENUS.iter().enumerate().skip(1).chain(BAR_MENUS.iter().enumerate().rev().skip(1)) {
        h.move_to(bar[i].center());
        assert_eq!(open_bar_menus(&mut h), [*menu], "hovering {menu} opened it in place of the menu open before");
    }
    // the menu opened by hovering works like one opened by a click
    h.move_to(bar[3].center());
    let guide = h.node("User guide (offline)").expect("Help is open");
    h.click_at(guide.center(), egui::PointerButton::Primary);
    assert!(h.app.show_help, "Help › User guide opened the guide");
    assert!(!egui::Popup::is_any_open(&h.ctx), "and the menu closed");
}

#[test]
fn clicking_another_title_while_a_menu_is_open_opens_that_one() {
    // the habit from before hovering switched menus: File clicked, then Edit clicked, shows
    // Edit (the pointer opens it on its way, the click keeps it); a second click on the open
    // menu's title closes it, as one on File does
    let mut h = Harness::new(None);
    let bar = bar_titles(&mut h);
    h.click_at(bar[0].center(), egui::PointerButton::Primary);
    assert_eq!(open_bar_menus(&mut h), ["File"]);
    h.click_at(bar[0].center(), egui::PointerButton::Primary);
    assert!(open_bar_menus(&mut h).is_empty(), "a click on the open menu's title closes it");
    h.click_at(bar[0].center(), egui::PointerButton::Primary);
    h.click_at(bar[1].center(), egui::PointerButton::Primary);
    assert_eq!(open_bar_menus(&mut h), ["Edit"], "File, then a click on Edit, shows Edit");
    h.click_at(bar[1].center(), egui::PointerButton::Primary);
    assert!(open_bar_menus(&mut h).is_empty(), "a second click on Edit closes it");
    // a tap (or a quick click): the pointer reaches Edit in the frame of the press
    h.click_at(bar[0].center(), egui::PointerButton::Primary);
    let at = bar[1].center();
    let button = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    h.pointer = at;
    h.frame(vec![egui::Event::PointerMoved(at), button(true)]);
    h.frame(vec![button(false)]);
    assert_eq!(open_bar_menus(&mut h), ["Edit"], "File, then a tap on Edit, shows Edit");
}

#[test]
fn only_a_pointer_click_keeps_a_menu_the_pointer_opened() {
    // Edit opened by the pointer moving onto it: a screen reader's click on the title (or Space
    // on it) toggles it shut like any title activation, and Escape in the frame of the mouse's
    // confirming click still closes it
    let mut h = Harness::new(None);
    let bar = bar_titles(&mut h);
    let edit = h.main_node_ids("Edit");
    h.click_at(bar[0].center(), egui::PointerButton::Primary);
    h.move_to(bar[1].center());
    assert_eq!(open_bar_menus(&mut h), ["Edit"], "the pointer opened Edit");
    h.frame(vec![accessibility_click(edit[0])]);
    assert!(open_bar_menus(&mut h).is_empty(), "a screen reader's click on Edit closed it");
    h.click_at(bar[0].center(), egui::PointerButton::Primary);
    h.move_to(bar[1].center());
    assert_eq!(open_bar_menus(&mut h), ["Edit"]);
    let at = bar[1].center();
    let button = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    let escape = egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
    h.frame(vec![button(true)]);
    h.frame(vec![button(false), escape]);
    assert!(open_bar_menus(&mut h).is_empty(), "Escape in the frame of the confirming click closed Edit");
}

#[test]
fn on_the_frame_the_pointer_switches_menus_the_old_menu_is_gone() {
    // the switch is decided before any menu is drawn: in the very frame the pointer reaches
    // the other title, the menu it leaves draws nothing (either way along the bar), and the
    // new one shows from the next frame (egui's sizing pass for a popup just opened)
    let mut h = Harness::new(None);
    let bar = bar_titles(&mut h);
    h.click_at(bar[0].center(), egui::PointerButton::Primary);
    assert_eq!(open_bar_menus(&mut h), ["File"]);
    for (from, to) in [(0, 1), (1, 0)] {
        let (left, right) = (BAR_MENUS[from], BAR_MENUS[to]);
        h.pointer = bar[to].center();
        let texts = h.drawn_texts_in(vec![egui::Event::PointerMoved(bar[to].center())]);
        assert!(!texts.iter().any(|t| t.starts_with(left.1)), "{} drew nothing in the frame the pointer reached {}", left.0, right.0);
        assert_eq!(open_bar_menus(&mut h), [right.0], "{} showed after it", right.0);
    }
}

#[test]
fn an_open_menus_items_do_nothing_once_a_file_window_takes_the_main_window() {
    // Edit open, the mouse pressed on Undo, its release in the frame whose Ctrl+S opens Save As
    // (a project never saved): Undo does nothing while Save As holds the main window (ADR 0013
    // invariant 6). A menu left open while Save As holds the window still closes with Escape,
    // before Save As does.
    let mut h = Harness::new(None);
    add_note(&mut h, 0);
    let bar = bar_titles(&mut h);
    let revision = h.app.history.revision();
    h.click_at(bar[1].center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    let undo = h.drawn_nodes().into_iter().find(|(t, _)| t.starts_with("Undo ")).map(|(_, r)| r.center()).expect("Edit › Undo");
    let button = |pressed| egui::Event::PointerButton { pos: undo, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    let ctrl_s = |pressed| {
        let modifiers = if pressed { egui::Modifiers::CTRL } else { egui::Modifiers::NONE };
        vec![egui::Event::ModifiersChanged(modifiers), egui::Event::Key { key: egui::Key::S, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::CTRL }]
    };
    h.move_to(undo);
    h.frame(vec![button(true)]);
    let mut release = vec![button(false)];
    release.extend(ctrl_s(true));
    h.frame(release);
    h.frame(ctrl_s(false));
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Ctrl+S opened Save As");
    assert_eq!((note_count(&h), h.app.history.revision()), (1, revision), "the release on Undo undid nothing");
    h.settle_save_as();
    // (that click closed the menu, as any click in a menu does)
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "Escape closed Save As");
    assert_eq!(note_count(&h), 1);
    // Edit open, then Ctrl+S: Edit stays open behind the wait box, and Escape closes it first
    h.click_at(bar[1].center(), egui::PointerButton::Primary);
    h.frame(ctrl_s(true));
    h.frame(ctrl_s(false));
    h.settle_save_as();
    assert_eq!(open_bar_menus(&mut h), ["Edit"], "Edit stayed open");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!egui::Popup::is_any_open(&h.ctx), "Escape closed the menu");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "not Save As");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "the next Escape closed Save As");
}

#[test]
fn a_menu_takes_one_choice_a_frame_the_first_in_its_order() {
    // an accessibility tool can click several items of an open menu in one frame: the menu takes
    // the first, in its order, and closes. File › Open… and Save As… together: Open opens and
    // stays (Save As does not replace it before either window is drawn). Edit › Undo and Redo
    // together: one Undo.
    let mut h = Harness::new(None);
    let bar = bar_titles(&mut h);
    h.click_at(bar[0].center(), egui::PointerButton::Primary);
    let (open, save_as) = (h.main_node_ids("Open…"), h.main_node_ids("Save As…"));
    assert_eq!((open.len(), save_as.len()), (1, 1), "File › Open… and Save As…");
    h.frame(vec![accessibility_click(open[0]), accessibility_click(save_as[0])]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open), "Open… was the choice");
    h.settle_open();
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open), "and Open stays");
    h.window_key(super::open_window::viewport_id(), egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none());
    add_note(&mut h, 0);
    add_note(&mut h, 120);
    h.app.undo();
    assert_eq!(note_count(&h), 1, "one note to undo, one to redo");
    h.frame(vec![]);
    h.click_at(bar[1].center(), egui::PointerButton::Primary);
    let (undo, redo) = (h.main_node_ids_where(|l| l.starts_with("Undo ")), h.main_node_ids_where(|l| l.starts_with("Redo ")));
    assert_eq!((undo.len(), redo.len()), (1, 1), "Edit › Undo and Redo");
    h.frame(vec![accessibility_click(undo[0]), accessibility_click(redo[0])]);
    assert_eq!(note_count(&h), 0, "one Undo, no Redo after it");
    assert!(open_bar_menus(&mut h).is_empty(), "and Edit closed");
}

#[test]
fn a_menu_opened_without_the_mouse_stays_open_under_a_resting_pointer() {
    // the pointer resting on File: Edit opened by an accessibility tool, or from the keyboard,
    // stays Edit (only the pointer moving onto another title switches menus)
    let mut h = Harness::new(None);
    let bar = bar_titles(&mut h);
    h.move_to(bar[0].center());
    let edit = h.main_node_ids("Edit");
    assert_eq!(edit.len(), 1, "one Edit in the main window");
    h.frame(vec![accessibility_click(edit[0])]);
    h.frame(vec![]);
    assert_eq!(open_bar_menus(&mut h), ["Edit"], "a screen reader's click on Edit opened Edit");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(open_bar_menus(&mut h).is_empty());
    let focus = egui::accesskit::ActionRequest { action: egui::accesskit::Action::Focus, target_node: edit[0], target_tree: egui::accesskit::TreeId::ROOT, data: None };
    h.frame(vec![egui::Event::AccessKitActionRequest(focus)]);
    assert_eq!(h.main_focus().as_deref(), Some("Edit"));
    h.key(egui::Key::Space, egui::Modifiers::NONE);
    assert_eq!(open_bar_menus(&mut h), ["Edit"], "Space on the focused Edit opened Edit");
    // the pointer moving over File then opens File, as for a menu opened by a click
    h.move_to(bar[0].center() + egui::vec2(2.0, 0.0));
    assert_eq!(open_bar_menus(&mut h), ["File"]);
}

#[test]
fn no_menu_of_the_bar_opens_in_the_frame_a_file_window_takes_the_main_window() {
    // Ctrl+S on a project never saved opens Save As, which holds the main window: a menu the
    // pointer would open in that very frame (moving onto its title, or a click released there)
    // would be drawn over the wait box, its items in reach. ADR 0013 invariant 6: the main
    // window takes no edit meanwhile. (Save As shown once before puts its wait box in egui's
    // layer order, under a menu opened after it.)
    let ctrl_s = |pressed| {
        let modifiers = if pressed { egui::Modifiers::CTRL } else { egui::Modifiers::NONE };
        vec![egui::Event::ModifiersChanged(modifiers), egui::Event::Key { key: egui::Key::S, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::CTRL }]
    };
    let save_as_in = |h: &mut Harness, mut events: Vec<egui::Event>| {
        events.extend(ctrl_s(true));
        h.frame(events);
        h.frame(ctrl_s(false));
        assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Ctrl+S opened Save As");
        h.settle_save_as();
    };
    let cancel = |h: &mut Harness| {
        h.key(egui::Key::Escape, egui::Modifiers::NONE);
        h.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(h.app.files.dialog.is_none() && !egui::Popup::is_any_open(&h.ctx));
    };
    let mut h = Harness::new(None);
    add_note(&mut h, 0);
    let bar = bar_titles(&mut h);
    save_as_in(&mut h, vec![]);
    cancel(&mut h);
    let revision = h.app.history.revision();
    // Edit open; the pointer moves onto File in the frame of Ctrl+S
    h.click_at(bar[1].center(), egui::PointerButton::Primary);
    h.pointer = bar[0].center();
    save_as_in(&mut h, vec![egui::Event::PointerMoved(bar[0].center())]);
    assert!(!open_bar_menus(&mut h).contains(&"File"), "File did not open while Save As holds the main window");
    if let Some(export) = h.node("Export…") {
        h.click_at(export.center(), egui::PointerButton::Primary);
    }
    assert!(!h.app.export.open && h.app.files.dialog == Some(super::project_files::FileDialog::SaveAs), "File › Export… out of reach");
    cancel(&mut h);
    // File open; the pointer moves onto Edit in the frame of Ctrl+S
    h.click_at(bar[0].center(), egui::PointerButton::Primary);
    h.pointer = bar[1].center();
    save_as_in(&mut h, vec![egui::Event::PointerMoved(bar[1].center())]);
    assert!(!open_bar_menus(&mut h).contains(&"Edit"), "Edit did not open while Save As holds the main window");
    if let Some(undo) = h.drawn_nodes().into_iter().find(|(t, _)| t.starts_with("Undo ")).map(|(_, r)| r) {
        h.click_at(undo.center(), egui::PointerButton::Primary);
    }
    assert_eq!((note_count(&h), h.app.history.revision()), (1, revision), "Edit › Undo out of reach");
    cancel(&mut h);
    // no menu open; a click on File released in the frame of Ctrl+S
    let at = bar[0].center();
    let button = |pressed| egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    h.move_to(at);
    h.frame(vec![button(true)]);
    save_as_in(&mut h, vec![button(false)]);
    assert!(open_bar_menus(&mut h).is_empty(), "the click did not open File while Save As holds the main window");
    if let Some(export) = h.node("Export…") {
        h.click_at(export.center(), egui::PointerButton::Primary);
    }
    assert!(!h.app.export.open, "File › Export… out of reach");
}

#[test]
fn the_keys_the_menus_name_open_those_views() {
    // View's items name their key ("Synth (F8)") and Help lists them ("F6 rack · …"): pressing
    // each key so named opens that view
    let view = |name: &str| match name {
        "Channel rack" | "rack" => EditorView::Rack,
        "piano roll" => EditorView::PianoRoll,
        "Synth" | "synth" => EditorView::Synth,
        "mixer" => EditorView::Mixer,
        other => panic!("{other:?} names no view"),
    };
    let mut h = Harness::new(None);
    let bar = bar_titles(&mut h);
    let mut named = Vec::new();
    h.click_at(bar[2].center(), egui::PointerButton::Primary);
    for text in h.drawn_texts() {
        if let Some((name, key)) = text.strip_suffix(')').and_then(|t| t.rsplit_once(" (F")) {
            named.push((view(name), format!("F{key}")));
        }
    }
    assert_eq!(named.len(), 2, "Channel rack and Synth in View: {named:?}");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    h.click_at(bar[3].center(), egui::PointerButton::Primary);
    let keys = h.drawn_texts().into_iter().find(|t| t.starts_with("F6 ")).expect("the keys in Help");
    for entry in keys.split(" · ") {
        let (key, name) = entry.split_once(' ').expect("a key and a view");
        named.push((view(name), key.to_owned()));
    }
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!egui::Popup::is_any_open(&h.ctx));
    for (expected, key) in named {
        h.app.editor_view = EditorView::Automation;
        h.key(egui::Key::from_name(&key).unwrap_or_else(|| panic!("{key} is a key")), egui::Modifiers::NONE);
        assert_eq!(h.app.editor_view, expected, "{key} opens the view the menus name for it");
    }
}

#[test]
fn the_edit_menu_names_what_undo_and_redo_take_back() {
    // "Undo <what> (Ctrl+Z)" with something to undo, plain "Undo (Ctrl+Z)" without (it read
    // "Undo Undo (Ctrl+Z)"); the same for Redo
    let mut h = Harness::new(None);
    let bar = bar_titles(&mut h);
    let edit_items = |h: &mut Harness| {
        h.click_at(bar[1].center(), egui::PointerButton::Primary);
        assert_eq!(open_bar_menus(h), ["Edit"]);
        let items: Vec<String> = h.drawn_texts().into_iter().filter(|t| t.ends_with("(Ctrl+Z)") || t.ends_with("(Ctrl+Shift+Z)")).collect();
        h.key(egui::Key::Escape, egui::Modifiers::NONE);
        items
    };
    assert_eq!(edit_items(&mut h), ["Undo (Ctrl+Z)", "Redo (Ctrl+Shift+Z)"], "nothing to undo or redo");
    add_note(&mut h, 0);
    let what = h.app.history.undo_label().expect("the note is in the history");
    assert_eq!(edit_items(&mut h), [format!("Undo {what} (Ctrl+Z)"), "Redo (Ctrl+Shift+Z)".to_owned()], "the note to undo");
    h.click_at(bar[1].center(), egui::PointerButton::Primary);
    let undo = h.node(&format!("Undo {what} (Ctrl+Z)")).expect("Edit › Undo");
    h.click_at(undo.center(), egui::PointerButton::Primary);
    assert_eq!(note_count(&h), 0, "the menu's Undo took the note back");
    assert_eq!(edit_items(&mut h), ["Undo (Ctrl+Z)".to_owned(), format!("Redo {what} (Ctrl+Shift+Z)")], "the note to redo");
}

#[test]
fn the_effect_search_takes_the_focus_once_and_escape_is_its_only_where_it_shows() {
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Mixer;
    h.app.mixer.selected = Some(h.app.project.mixer.master_id);
    h.frame(vec![]);
    let add = h.scroll_into_view("+ Add effect", |h| h.node("+ Add effect"));
    h.click_at(add.center(), egui::PointerButton::Primary);
    assert!(h.ctx.memory(|m| m.focused().is_some()), "typed into at once");
    let inserts = |h: &Harness| h.app.project.mixer_channel(h.app.project.mixer.master_id).unwrap().inserts.len();
    let before = inserts(&h);
    // Enter on an empty search adds nothing
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(inserts(&h), before);
    // clicking elsewhere leaves the field: it does not grab the keyboard back
    let heading = h.node("Playlist").unwrap();
    h.click_at(heading.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    assert!(h.ctx.memory(|m| m.focused().is_none()), "the focus stays where the user put it");
    // shown in another view, Escape is not swallowed by the hidden search
    h.app.editor_view = EditorView::Rack;
    h.app.show_settings = false;
    h.app.held_notes.track(&TimedEvent::note_on(0, rawdawg_types::events::EventSource::Mouse, 0, 7, 60, 0.8));
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.held_notes.contains(60), "Escape was panic, not the hidden search");
}

#[test]
fn a_failed_autosave_says_so_in_the_file_menu() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-autosave-fail-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("file"), b"in the way").unwrap();
    let mut h = Harness::new(None);
    add_note(&mut h, 0);
    h.app.autosave_now(&root.join("file").join("Song.rawdawg"));
    assert!(matches!(h.app.files.last_autosave_note, Some(Err(_))));
    let file = h.node("File").unwrap();
    h.click_at(file.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t == "Autosave failed (hover for why)"), "{:?}", h.drawn_texts());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn escape_answers_the_unsaved_changes_prompts_with_cancel() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-esc-prompt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let b = saved_song(&root, "B", 1, 3);
    let mut h = Harness::new(None);
    add_note(&mut h, 0);
    h.app.request_open(b.clone());
    h.frame(vec![]);
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.open_prompt.is_none() && h.app.project_path.is_none(), "cancelled: nothing opened");
    assert_eq!(note_count(&h), 1, "nothing discarded");
    h.app.files.close_prompt = true;
    h.frame(vec![]);
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.files.close_prompt && !h.app.files.closing, "cancelled: the window stays");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_import_after_an_autosave_in_a_never_saved_project_is_what_is_recovered() {
    let base = std::env::temp_dir().join(format!("rawdawg-ui-import-after-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let recovery = base.join("unsaved");
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    add_note(&mut h, 0);
    h.frame(vec![]); // the first autosave: one note
    let dir = h.app.unsaved_dir().unwrap();
    assert_eq!(autosave_count(&dir), 1);
    add_note(&mut h, 240);
    add_note(&mut h, 480);
    // an import gives it a working folder with a manifest (three notes), newer than the autosave
    std::thread::sleep(std::time::Duration::from_millis(20));
    let wav = base.join("hit.wav");
    {
        let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&wav, spec).unwrap();
        for i in 0..480 {
            w.write_sample(((i % 50) as i16 - 25) * 300).unwrap();
        }
        w.finalize().unwrap();
    }
    h.app.import_asset_only(&wav).unwrap();
    assert!(dir.join("project.json").is_file());
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
    std::fs::File::options().write(true).open(dir.join("project.json")).unwrap().set_modified(later).unwrap();
    crash(h);
    let mut h = Harness::with_recovery_dir(None, None, recovery.clone());
    assert_eq!(h.app.files.recovery.len(), 1);
    assert!(h.app.files.recovery_labels[0].contains("3 notes"), "the newest version, not the older autosave: {:?}", h.app.files.recovery_labels);
    click(&mut h, "Recover");
    assert_eq!(note_count(&h), 3);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn the_file_menus_autosave_line_is_short_and_fits() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-autosave-line-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let dir = saved_song(&root, "Long project folder name for the autosave line", 1, 1);
    let mut h = Harness::new(None);
    h.app.request_open(dir.clone());
    add_note(&mut h, 240);
    h.app.autosave_now(&dir);
    let file = h.node("File").unwrap();
    h.click_at(file.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    let nodes = h.drawn_nodes();
    let line = nodes.iter().find(|(t, _)| t.starts_with("Autosaved")).expect("the autosave line");
    assert!(line.0.ends_with(" ago"), "{:?}", line.0);
    assert!(!line.0.contains(std::path::MAIN_SEPARATOR), "no path in the line: {:?}", line.0);
    let export = nodes.iter().find(|(t, _)| t == "Export…").map(|(_, r)| *r).unwrap();
    assert!(line.1.right() <= export.right() + 1.0 && line.1.height() < 20.0, "one line inside the menu: {:?} vs {export:?}", line.1);
    let _ = std::fs::remove_dir_all(&root);
}

/// A folder for a Save As test, with a few things in it.
fn save_as_fixture(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-save-as-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let music = root.join("Music");
    for d in ["Drafts", ".hidden-stuff"] {
        std::fs::create_dir_all(music.join(d)).unwrap();
    }
    rawdawg_project::save_project_dir(&music.join("Old.rawdawg"), &rawdawg_project::Project::new_default("Old", serde_json::json!({}))).unwrap();
    std::fs::write(music.join("notes.txt"), "not a project").unwrap();
    music
}

/// File › Save As… from the main window's menu.
fn open_save_as_from_the_menu(h: &mut Harness) {
    h.frame(vec![]);
    let file = h.node("File").expect("File menu");
    h.click_at(file.center(), egui::PointerButton::Primary);
    let item = h.node("Save As…").expect("Save As… in the File menu");
    h.click_at(item.center(), egui::PointerButton::Primary);
    h.settle_save_as();
}

#[test]
fn save_as_opens_a_window_of_its_own_and_saves_where_the_user_browsed() {
    let music = save_as_fixture("browse");
    let mut h = Harness::new(None);
    add_note(&mut h, 0);
    h.app.save_project_as(music.join("Current"));
    assert_eq!(h.app.project.name, "Current");
    add_note(&mut h, 240);
    open_save_as_from_the_menu(&mut h);
    let id = super::save_as::viewport_id();
    // an OS window of its own, centred on the main window, dark, a dialog that is not in the taskbar
    let (builder, class) = h.window(id).expect("Save As drew its own window");
    assert!(class == egui::ViewportClass::Immediate);
    assert_eq!(builder.title.as_deref(), Some("Save project as"));
    assert_eq!(builder.inner_size, Some(super::save_as::SIZE));
    assert_eq!(builder.min_inner_size, Some(egui::vec2(520.0, 340.0)));
    assert_eq!((builder.taskbar, builder.window_type), (Some(false), Some(egui::X11WindowType::Dialog)));
    assert_eq!(builder.position, Some(MAIN_WINDOW_AT + egui::vec2(W, H) / 2.0 - super::save_as::SIZE / 2.0));
    // above rawDAWg's windows while rawDAWg is in use (the system may stack the main window over
    // a window it does not know belongs to it), an ordinary window while another app is
    assert_eq!(builder.window_level, Some(egui::WindowLevel::AlwaysOnTop));
    h.window_click(id, "Music");
    assert_eq!(h.window(id).unwrap().0.window_level, Some(egui::WindowLevel::AlwaysOnTop), "also while Save As has the keyboard");
    h.other_app_takes_focus();
    assert_eq!(h.window(id).unwrap().0.window_level, Some(egui::WindowLevel::Normal));
    h.move_to(egui::pos2(500.0, 300.0));
    assert_eq!(h.window(id).unwrap().0.window_level, Some(egui::WindowLevel::AlwaysOnTop), "back above when rawDAWg is used again");
    assert!(h.windows.borrow().commands.get(&id).is_some_and(|c| c.contains(&egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark))), "its title bar is asked to be dark");
    // it starts in the open project's folder, named after the project, and lists what is there
    assert_eq!(h.app.files.save_as.browser.dir, music);
    assert_eq!(h.app.files.save_as.name, "Current");
    let texts = h.window_texts(id);
    for t in ["Drafts", "Old.rawdawg", "Current.rawdawg", "notes.txt", "folder", "project", "file", "Music"] {
        assert!(texts.iter().any(|x| x == t), "{t:?} in {texts:?}");
    }
    assert!(!texts.iter().any(|t| t == ".hidden-stuff"), "hidden entries are left out");
    // the open project's own name: Save As does not replace it (Save does)
    assert!(texts.iter().any(|t| t == "This is the project you have open: Save (Ctrl+S) saves it in place"), "{texts:?}");
    h.window_click(id, "Save");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "nothing saved over a project");
    // into a folder and back up
    h.window_double_click(id, "Drafts");
    h.settle_save_as();
    assert_eq!(h.app.files.save_as.browser.dir, music.join("Drafts"));
    assert!(h.window_texts(id).iter().any(|t| t == "This folder is empty"));
    h.window_click(id, "Up");
    h.settle_save_as();
    assert_eq!(h.app.files.save_as.browser.dir, music);
    // hidden entries on request
    h.window_click(id, "Show hidden");
    assert!(h.window_texts(id).iter().any(|t| t == ".hidden-stuff"));
    // a project in the list gives its name; Use "Old 2" picks a free one
    h.window_click(id, "Old.rawdawg");
    assert_eq!(h.app.files.save_as.name, "Old");
    h.window_click(id, "Use “Old 2”");
    assert_eq!(h.app.files.save_as.name, "Old 2");
    let target = music.join("Old 2.rawdawg");
    assert!(h.window_texts(id).iter().any(|t| *t == format!("Creates {}", target.display())));
    // a file is not something to pick
    h.window_click(id, "notes.txt");
    assert_eq!(h.app.files.save_as.browser.selected.as_ref(), Some(&music.join("Old.rawdawg")), "the file was not selected");
    h.window_click(id, "Save");
    assert!(target.join("project.json").is_file());
    assert_eq!(h.app.project_path.as_deref(), Some(target.as_path()));
    assert!(!h.app.history.is_dirty());
    assert!(h.app.files.dialog.is_none());
    h.frame(vec![]);
    assert!(h.window(id).is_none(), "the window is gone");
    assert!(rawdawg_project::load_project_dir(&music.join("Old.rawdawg")).unwrap().name == "Old", "the other project untouched");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn the_save_as_windows_close_button_and_escape_cancel_and_a_failed_save_keeps_it_open() {
    let music = save_as_fixture("close");
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    add_note(&mut h, 0);
    let id = super::save_as::viewport_id();
    open_save_as_from_the_menu(&mut h);
    h.window_close(id);
    assert!(h.app.files.dialog.is_none(), "the title bar's close button cancels");
    h.frame(vec![]);
    assert!(h.window(id).is_none());
    open_save_as_from_the_menu(&mut h);
    h.window_key(id, egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "Escape in the window cancels");
    assert!(h.app.history.is_dirty(), "nothing was saved");
    // a name under a file is refused before saving, and says why
    open_save_as_from_the_menu(&mut h);
    h.app.files.save_as.name = "notes.txt/inside".into();
    h.window_click(id, "Save");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    assert!(h.window_texts(id).iter().any(|t| t == "“notes.txt” is a file, not a folder"));
    // a save the system refuses says why and stays open
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro = music.join("Read-only");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        // (root writes anyway: nothing to check then)
        if std::fs::write(ro.join("probe"), "x").is_err() {
            h.app.files.save_as.name = "Read-only/Song".into();
            h.window_click(id, "Save");
            assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
            let err = h.app.files.error.clone().expect("the save failed");
            assert!(h.window_texts(id).contains(&err), "the reason is shown in the window");
        }
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(h.app.history.is_dirty());
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn without_os_windows_save_as_is_drawn_inside_the_main_window() {
    let music = save_as_fixture("embedded");
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    add_note(&mut h, 0);
    // a backend that cannot open windows
    h.ctx.set_embed_viewports(true);
    open_save_as_from_the_menu(&mut h);
    assert!(h.window(super::save_as::viewport_id()).is_none(), "no OS window");
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "Save project as") && texts.iter().any(|t| t == "Old.rawdawg"), "{texts:?}");
    // Escape in the main window closes it (it is the frontmost dialog there), not a panic
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none());
    // and it saves from there too
    open_save_as_from_the_menu(&mut h);
    h.app.files.save_as.name = "Embedded".into();
    click(&mut h, "Save");
    assert!(music.join("Embedded.rawdawg/project.json").is_file());
    assert!(h.app.files.dialog.is_none());
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn while_save_as_is_open_the_main_window_waits_for_it() {
    let music = save_as_fixture("modal");
    let mut h = Harness::new(Some("../../fixtures/demo-song.rawdawg"));
    // a copy to work on (the fixture stays as it is)
    h.app.save_project_as(music.join("Song"));
    add_note(&mut h, 0);
    let clips = h.app.project.clips.len();
    let view = h.app.editor_view;
    let id = super::save_as::viewport_id();
    open_save_as_from_the_menu(&mut h);
    // the main window says so and dims (a modal layer over everything)
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "Save As is open in its own window."), "{texts:?}");
    // typing plays nothing, shortcuts do nothing, Ctrl+S saves nothing
    h.key_event(egui::Key::Z, true, false, egui::Modifiers::NONE);
    assert!(h.app.held.is_empty(), "no note from the typing keyboard");
    h.key_event(egui::Key::Z, false, false, egui::Modifiers::NONE);
    h.key(egui::Key::F7, egui::Modifiers::NONE);
    assert_eq!(h.app.editor_view, view, "F7 did not switch the editor");
    h.key(egui::Key::S, egui::Modifiers::CTRL);
    assert!(h.app.history.is_dirty(), "Ctrl+S in the main window did not save");
    // a click on the playlist does not paint a clip: it brings Save As to the front
    h.take_commands(id);
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    let p = super::playlist::lane_point(&h.app.playlist, surface, 3840 * 5 + 200, 0);
    h.click_at(p, egui::PointerButton::Primary);
    assert_eq!(h.app.project.clips.len(), clips, "the playlist took no click");
    assert!(h.take_commands(id).contains(&egui::ViewportCommand::Focus), "Save As was brought to the front");
    // the main window coming to the front (after the user used Save As) does the same
    h.window_click(id, "Drafts");
    h.take_commands(id);
    h.move_to(egui::pos2(500.0, 300.0));
    assert!(h.take_commands(id).contains(&egui::ViewportCommand::Focus), "focus went back to Save As");
    click(&mut h, "Show it");
    assert!(h.take_commands(id).contains(&egui::ViewportCommand::Focus));
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    // Escape in the main window closes Save As (not a panic, not the dialog under it)
    h.app.show_settings = true;
    h.frame(vec![]);
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "Escape in the main window cancelled Save As");
    assert!(h.app.show_settings, "Settings, under Save As, stays open");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.show_settings, "the next Escape closes Settings");
    assert!(!h.drawn_texts().iter().any(|t| t == "Save As is open in its own window."));
    // and the main window works again
    h.key_event(egui::Key::Z, true, false, egui::Modifiers::NONE);
    assert!(!h.app.held.is_empty(), "typing plays again");
    h.key_event(egui::Key::Z, false, false, egui::Modifiers::NONE);
    // Cancel Save As from the main window
    open_save_as_from_the_menu(&mut h);
    click(&mut h, "Cancel Save As");
    assert!(h.app.files.dialog.is_none());
    h.frame(vec![]);
    assert!(h.window(id).is_none());
    // where Save As is drawn inside the main window, nothing is held up
    h.ctx.set_embed_viewports(true);
    open_save_as_from_the_menu(&mut h);
    assert!(!h.drawn_texts().iter().any(|t| t == "Save As is open in its own window."));
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn closing_the_main_window_gives_up_save_as_first() {
    let music = save_as_fixture("close-main");
    let id = super::save_as::viewport_id();
    // nothing unsaved: the main window closes, Save As with it
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Clean"));
    open_save_as_from_the_menu(&mut h);
    h.take_commands(egui::ViewportId::ROOT);
    h.close_main_window();
    assert!(h.app.files.dialog.is_none() && !h.app.files.close_prompt);
    assert!(!h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose), "rawDAWg closes");
    // unsaved changes: Save As goes, the usual question comes
    add_note(&mut h, 0);
    open_save_as_from_the_menu(&mut h);
    h.close_main_window();
    assert!(h.app.files.dialog.is_none(), "Save As was given up");
    assert!(h.app.files.close_prompt, "unsaved changes: asked first");
    assert!(h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose));
    // a never-saved project: Save and close opens Save As; closing again asks again, and does not
    // quit when a later Save As succeeds
    let mut h = Harness::new(None);
    add_note(&mut h, 0);
    h.app.files.close_prompt = true;
    click(&mut h, "Save and close");
    assert!(h.app.files.close_after_save && h.app.files.dialog == Some(super::project_files::FileDialog::SaveAs));
    h.close_main_window();
    assert!(h.app.files.dialog.is_none() && !h.app.files.close_after_save, "the Save As for the close was given up");
    assert!(h.app.files.close_prompt, "the question again");
    click(&mut h, "Cancel");
    h.app.save_project_checked();
    h.settle_save_as();
    h.app.files.save_as.name = music.join("Later").display().to_string();
    h.window_click(id, "Save");
    assert!(music.join("Later.rawdawg/project.json").is_file());
    assert!(!h.app.files.closing, "an ordinary Save As does not quit");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_double_click_on_save_asks_the_replace_question_and_does_not_answer_it() {
    let music = save_as_fixture("replace-double-click");
    let old = music.join("Old.rawdawg");
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    let current = h.app.project_path.clone();
    let id = super::save_as::viewport_id();
    open_save_as_from_the_menu(&mut h);
    h.window_click(id, "Old.rawdawg");
    // Save, clicked twice in a row (a habit, or a bouncing mouse button): the question appears
    // after the first click, with Replace where Save was, a few frames before the second click
    let save = h.window_node(id, "Save").expect("Save");
    h.window_click_at(id, save.center(), 1);
    for _ in 0..4 {
        h.in_window(id, vec![]);
    }
    let replace = h.window_node(id, "Replace").expect("the question is asked");
    assert!(replace.contains(save.center()), "Replace is drawn where Save was clicked: {replace:?} / {save:?}");
    let b = |pressed| egui::Event::PointerButton { pos: save.center(), button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    h.in_window(id, vec![b(true)]);
    h.in_window(id, vec![b(false)]);
    h.settle_workers();
    assert!(h.app.files.save_as.confirm.is_some() && h.app.files.save_job.is_none(), "the second click answered nothing");
    assert_eq!(h.app.project_path, current, "nothing was replaced");
    assert!(h.trash.contents().is_empty(), "{:?}", h.trash.contents());
    // a click made once the question has been there to read replaces
    h.window_click(id, "Replace");
    assert_eq!(h.app.project_path, Some(old), "replaced by the later click");
    assert_eq!(h.trash.contents().len(), 1);
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn enter_never_answers_replace_and_space_or_an_accessibility_click_on_replace_do() {
    let music = save_as_fixture("replace-keyboard");
    let old = music.join("Old.rawdawg");
    let other = music.join("Other.rawdawg");
    rawdawg_project::save_project_dir(&other, &rawdawg_project::Project::new_default("Other", serde_json::json!({}))).unwrap();
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    let current = h.app.project_path.clone();
    let id = super::save_as::viewport_id();
    open_save_as_from_the_menu(&mut h);
    // the question for `name`, long enough there for Replace to be ready
    let ask = |h: &mut Harness, name: &str| {
        h.window_click(id, name);
        h.window_click(id, "Save");
        assert!(h.app.files.save_as.confirm.is_some(), "the question is asked");
        *h.windows.borrow_mut().time.entry(id).or_default() += 2.0;
        h.in_window(id, vec![]);
    };
    // the keyboard walked from Cancel onto Replace (Tab)
    let onto_replace = |h: &mut Harness| {
        for _ in 0..6 {
            if h.window_focus(id).as_deref() == Some("Replace") {
                return;
            }
            h.window_key(id, egui::Key::Tab, egui::Modifiers::NONE);
        }
        panic!("Tab never reached Replace: {:?}", h.window_focus(id));
    };
    let untouched = |h: &Harness| {
        assert!(h.app.files.save_job.is_none() && h.app.project_path == current, "nothing replaced");
        assert!(h.trash.contents().is_empty());
    };
    // Enter where the question appears (the keyboard is on Cancel): answers no
    ask(&mut h, "Old.rawdawg");
    assert_eq!(h.window_focus(id).as_deref(), Some("Cancel"));
    h.window_key(id, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(h.app.files.save_as.confirm.is_none(), "answered");
    untouched(&h);
    // Enter with the keyboard on Replace: answers no as well
    ask(&mut h, "Old.rawdawg");
    onto_replace(&mut h);
    h.window_key(id, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(h.app.files.save_as.confirm.is_none(), "answered");
    untouched(&h);
    assert!(!locked(&old), "and the project let go");
    // an accessibility tool's click on Replace before the question could be read: nothing
    h.window_click(id, "Old.rawdawg");
    h.window_click(id, "Save");
    let replace = h.window_node_id(id, "Replace").expect("Replace");
    let tool_click = |node| {
        egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Click,
            target_tree: egui::accesskit::TreeId::ROOT,
            target_node: node,
            data: None,
        })
    };
    assert!(h.window_texts(id).iter().any(|t| t == "Replace “Old.rawdawg”?"));
    h.in_window(id, vec![tool_click(replace)]);
    h.settle_workers();
    assert!(h.app.files.save_as.confirm.is_some(), "still asked");
    untouched(&h);
    // Space held down since before the keyboard got to Replace (the repeats of that press): nothing
    *h.windows.borrow_mut().time.entry(id).or_default() += 2.0;
    h.in_window(id, vec![]);
    let away = h.window_node(id, "Replace “Old.rawdawg”?").unwrap();
    h.window_click_at(id, away.center(), 1);
    assert_eq!(h.window_focus(id), None, "nothing has the keyboard");
    let space = |pressed| egui::Event::Key { key: egui::Key::Space, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
    h.in_window(id, vec![space(true)]);
    onto_replace(&mut h);
    h.in_window(id, vec![space(true)]);
    h.settle_workers();
    assert!(h.app.files.save_as.confirm.is_some(), "still asked");
    untouched(&h);
    h.in_window(id, vec![space(false)]);
    // Space pressed with the keyboard on Replace: replaces
    h.window_key(id, egui::Key::Space, egui::Modifiers::NONE);
    assert_eq!(h.app.project_path, Some(old.clone()), "replaced from the keyboard");
    assert_eq!(h.trash.contents().len(), 1);
    // an accessibility tool's click on Replace, once it is ready: replaces
    open_save_as_from_the_menu(&mut h);
    ask(&mut h, "Other.rawdawg");
    let replace = h.window_node_id(id, "Replace").expect("Replace");
    h.in_window(id, vec![tool_click(replace)]);
    h.settle_workers();
    assert_eq!(h.app.project_path, Some(other), "replaced by the tool");
    assert_eq!(h.trash.contents().len(), 2);
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn save_as_replaces_a_project_only_after_asking_and_moves_the_old_one_to_the_trash() {
    let music = save_as_fixture("replace");
    let old = music.join("Old.rawdawg");
    // the old project has an autosave with work never saved into it
    let mut unsaved = rawdawg_project::load_project_dir(&old).unwrap();
    unsaved.name = "Old, edited".into();
    unsaved.revision = 9;
    rawdawg_project::autosave(&old, &unsaved).unwrap();
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    add_note(&mut h, 0);
    add_note(&mut h, 240);
    let id = super::save_as::viewport_id();
    open_save_as_from_the_menu(&mut h);
    // a project in the list: Save replaces it, after asking
    h.window_click(id, "Old.rawdawg");
    assert!(h.window_texts(id).iter().any(|t| t == "A project named “Old.rawdawg” is already here: Save replaces it (you are asked first)."));
    let ask = |h: &mut Harness| {
        h.window_click(id, "Save");
        assert!(h.app.files.save_as.confirm.is_some(), "the question is asked");
    };
    ask(&mut h);
    let texts = h.window_texts(id);
    assert!(texts.iter().any(|t| t == "Replace “Old.rawdawg”?"), "{texts:?}");
    assert!(texts.iter().any(|t| t.starts_with("The project “Old” · last saved ") && t.ends_with(" · 0 samples")), "{texts:?}");
    assert!(texts.iter().any(|t| t == "1 autosave with work never saved into it go with it."), "{texts:?}");
    let goes = format!("It goes to the {}; your project is saved in its place.", super::project_files::TRASH_NAME);
    assert!(texts.contains(&goes), "{texts:?}");
    assert!(locked(&old), "nobody else opens it while the question is open");
    // Enter with nothing focused does not replace (only a click does)
    let away = h.window_node(id, "Replace “Old.rawdawg”?").unwrap();
    h.window_click_at(id, away.center(), 1);
    h.window_key(id, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(h.app.files.save_as.confirm.is_some() && h.app.files.dialog.is_some());
    assert_eq!(rawdawg_project::load_project_dir(&old).unwrap().name, "Old", "not replaced by Enter");
    h.window_key(id, egui::Key::Escape, egui::Modifiers::NONE);
    // Enter answers Cancel (it has the keyboard when the question appears): nothing replaced,
    // the lock let go
    ask(&mut h);
    h.window_key(id, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(h.app.files.save_as.confirm.is_none());
    assert_eq!(rawdawg_project::load_project_dir(&old).unwrap().name, "Old");
    assert!(!locked(&old));
    // closing the window during the question lets go of the project too
    ask(&mut h);
    h.window_close(id);
    h.frame(vec![]);
    assert!(h.app.files.dialog.is_none() && !locked(&old), "the question ended with its window");
    open_save_as_from_the_menu(&mut h);
    h.window_click(id, "Old.rawdawg");
    // Escape answers no as well, and leaves the window open
    ask(&mut h);
    h.window_key(id, egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.save_as.confirm.is_none());
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    // the project changes on disk while the question is open: asked again, not replaced
    ask(&mut h);
    unsaved.revision = 10;
    rawdawg_project::autosave(&old, &unsaved).unwrap();
    h.window_click(id, "Replace");
    assert!(h.app.files.save_as.confirm.as_ref().is_some_and(|c| c.changed));
    assert!(h.window_texts(id).iter().any(|t| t == "It changed while you were deciding: check again."));
    assert_eq!(rawdawg_project::load_project_dir(&old).unwrap().name, "Old");
    // a click on Replace replaces it
    h.window_click(id, "Replace");
    assert!(h.app.files.dialog.is_none());
    assert_eq!(h.app.project_path.as_deref(), Some(old.as_path()));
    assert!(!h.app.history.is_dirty());
    let saved = rawdawg_project::load_project_dir(&old).unwrap();
    assert_eq!(saved.patterns[0].lanes[0].notes.len(), 2, "our project is in its place");
    assert!(locked(&old), "and ours, locked");
    assert!(!old.join(rawdawg_project::persist::AUTOSAVE_DIR).read_dir().is_ok_and(|mut d| d.next().is_some()), "the old autosaves went with it");
    h.settle_trash();
    // under a name the user can find in the trash, and said
    assert!(h.app.status_line.ends_with(&format!("the project it replaced is in the {} as “Old (replaced).rawdawg”", super::project_files::TRASH_NAME)), "{}", h.app.status_line);
    let binned = h.trash.contents();
    assert_eq!(binned.len(), 1, "{binned:?}");
    assert_eq!(binned[0].file_name().unwrap(), "Old (replaced).rawdawg", "{binned:?}");
    assert_eq!(rawdawg_project::load_project_dir(&binned[0]).unwrap().name, "Old", "the old project is in the trash, whole");
    let beside: Vec<String> =
        std::fs::read_dir(&music).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains("Old") || n.starts_with(".rawdawg-tx-")).collect();
    assert_eq!(beside, vec!["Old.rawdawg".to_owned()], "nothing left beside it (no copy, no journal)");
    assert!(music.join("Current.rawdawg/project.json").is_file(), "the folder it came from is left as it was");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_project_that_cannot_be_replaced_says_why_and_a_refusing_trash_keeps_it() {
    let music = save_as_fixture("refuse");
    let old = music.join("Old.rawdawg");
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    add_note(&mut h, 0);
    let id = super::save_as::viewport_id();
    // open in another running rawDAWg
    let mut child = std::process::Command::new("sleep").arg("60").stdout(std::process::Stdio::null()).spawn().unwrap();
    let info = format!(
        r#"{{"pid":{},"host":"{}","acquired_unix_ms":{}}}"#,
        child.id(),
        live_host(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
    );
    std::fs::create_dir_all(old.join("recovery")).unwrap();
    std::fs::write(lock_file(&old), info).unwrap();
    open_save_as_from_the_menu(&mut h);
    h.window_click(id, "Old.rawdawg");
    h.window_click(id, "Save");
    let _ = child.kill();
    let _ = child.wait();
    assert!(h.app.files.save_as.confirm.is_none(), "not asked: it cannot be replaced");
    let texts = h.window_texts(id);
    assert!(texts.iter().any(|t| t.starts_with("A project named “Old.rawdawg” is already here. It cannot be replaced: it is open in another rawDAWg")), "{texts:?}");
    h.window_click(id, "Save");
    assert!(h.app.files.save_as.confirm.is_none() && h.app.files.dialog.is_some(), "Save stays refused for it");
    h.window_double_click(id, "Old.rawdawg");
    assert!(h.app.files.save_as.confirm.is_none(), "so does a double click on it");
    // another name is fine
    h.window_click(id, "Use “Old 2”");
    assert_eq!(h.app.files.save_as.name, "Old 2");
    // a long message never pushes that button out of the window (Windows host names are long)
    let long = "Old, the version with the long name from the session in March";
    rawdawg_project::save_project_dir(&music.join(format!("{long}.rawdawg")), &rawdawg_project::Project::new_default(long, serde_json::json!({}))).unwrap();
    h.app.files.save_as.name = long.into();
    h.window_click(id, &format!("Use “{long} 2”"));
    assert_eq!(h.app.files.save_as.name, format!("{long} 2"));
    h.window_click(id, "Cancel");
    // the lock is gone (that rawDAWg ended); the trash refuses: the old project stays, and we are told
    std::fs::remove_file(lock_file(&old)).unwrap();
    h.trash.refuse.store(true, std::sync::atomic::Ordering::Relaxed);
    open_save_as_from_the_menu(&mut h);
    h.window_click(id, "Old.rawdawg");
    h.window_click(id, "Save");
    h.window_click(id, "Replace");
    h.settle_trash();
    assert!(h.app.status_line.contains(&format!("could not go to the {} (this test's trash refuses): it is still in ", super::project_files::TRASH_NAME)), "{}", h.app.status_line);
    // kept beside it, under a visible name
    let kept = [music.join("Old (replaced).rawdawg")];
    assert!(kept[0].is_dir(), "never deleted outright");
    assert_eq!(rawdawg_project::load_project_dir(&kept[0]).unwrap().name, "Old");
    assert!(h.app.status_line.ends_with(&kept[0].display().to_string()), "it says where: {}", h.app.status_line);
    // nothing throws it away later on its own: the next save into that folder tells about it
    h.trash.refuse.store(false, std::sync::atomic::Ordering::Relaxed);
    h.app.save_project_as(music.join("Another"));
    h.settle_trash();
    assert!(kept[0].is_dir() && h.trash.contents().is_empty(), "still there, nothing trashed");
    assert!(h.app.files.leftovers.is_empty(), "an ordinary project folder now, not a leftover");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_replaced_project_whose_move_to_the_trash_is_not_confirmed_is_said_where_it_is() {
    let music = save_as_fixture("unconfirmed");
    let mut h = Harness::new(None);
    h.app.prefs.last_save_folder = Some(music.clone());
    add_note(&mut h, 0);
    let id = super::save_as::viewport_id();
    h.trash.unconfirmed.store(true, std::sync::atomic::Ordering::Relaxed);
    h.close_main_window();
    click(&mut h, "Save and close");
    h.settle_save_as();
    h.window_click(id, "Old.rawdawg");
    h.window_click(id, "Save");
    h.window_click(id, "Replace");
    h.settle_trash();
    h.frame(vec![]);
    // it is in the trash folder, not beside the new project: the status line says so, and rawDAWg
    // stays open so the user sees it
    assert!(!h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::Close) && !h.app.files.closing, "saved, but not closed");
    let at = h.trash.bin.join("Old (replaced).rawdawg");
    assert_eq!(rawdawg_project::load_project_dir(&at).unwrap().name, "Old");
    assert!(!music.join("Old (replaced).rawdawg").exists());
    let said = format!("is not safely in the {} (this test's trash could not confirm the move): it is in {}", super::project_files::TRASH_NAME, at.display());
    assert!(h.app.status_line.ends_with(&said), "{}", h.app.status_line);
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn an_interrupted_save_as_is_told_about_and_its_folders_kept_only_when_the_user_asks() {
    // a crash between a replace's renames left the old project aside and the new copy beside it
    let music = save_as_fixture("leftovers");
    let left = |kind: &str, name: &str| {
        let dir = music.join(format!(".rawdawg-tx-999999999-1000-0123abcd{kind}"));
        rawdawg_project::save_project_dir(&dir, &rawdawg_project::Project::new_default(name, serde_json::json!({}))).unwrap();
        dir
    };
    let (aside, copy) = (left(".replaced", "Song"), left(".saving", "Song, newer"));
    let names = || {
        let mut n: Vec<String> = std::fs::read_dir(&music).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        n.sort();
        n
    };
    let before = names();
    // opening a project in that folder tells about them, and changes nothing
    let mut h = Harness::new(None);
    h.app.open_project_checked(music.join("Old.rawdawg"));
    h.frame(vec![]);
    assert!(h.node("Left over from an interrupted Save As").is_some());
    let texts = h.drawn_texts();
    for (dir, what) in [(&aside, "a project moved aside to be replaced"), (&copy, "a new copy that was never put in place")] {
        assert!(texts.iter().any(|t| t.contains(&dir.display().to_string()) && t.contains(what)), "{what}: {texts:?}");
    }
    assert_eq!(names(), before, "nothing moved");
    // not now: nothing changes, and it is told about again next time
    let later = h.node("Not now").expect("Not now");
    h.click_at(later.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    assert!(h.node("Left over from an interrupted Save As").is_none());
    assert_eq!(names(), before);
    h.app.save_project_as(music.join("Mine"));
    h.settle_trash();
    h.frame(vec![]);
    assert!(h.node("Left over from an interrupted Save As").is_some(), "told again after a save there");
    // kept: ordinary project folders beside it, named after their projects
    let keep = h.node("Keep as project folders").expect("Keep as project folders");
    h.click_at(keep.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    assert!(h.node("Left over from an interrupted Save As").is_none());
    let kept = [music.join("Song (left by Save As).rawdawg"), music.join("Song, newer (left by Save As).rawdawg")];
    for k in &kept {
        assert!(rawdawg_project::load_project_dir(k).is_ok(), "{}", k.display());
        assert!(h.app.status_line.contains(&k.display().to_string()), "{}", h.app.status_line);
    }
    assert!(!aside.exists() && !copy.exists());
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn inside_the_main_window_a_replace_question_ends_when_another_file_dialog_takes_over() {
    let music = save_as_fixture("embedded-replace");
    let old = music.join("Old.rawdawg");
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    h.ctx.set_embed_viewports(true);
    open_save_as_from_the_menu(&mut h);
    // name checks as slow as on a busy machine (each answer reshapes the window's lower panel)
    h.app.files.save_as.check_name = std::sync::Arc::new(|dir: &std::path::Path, name: &str, open: Option<&std::path::Path>| {
        std::thread::sleep(std::time::Duration::from_millis(200));
        super::file_browser::target_info(dir, name, open)
    });
    click(&mut h, "Old.rawdawg");
    click(&mut h, "Save");
    h.frame(vec![]);
    let st = &h.app.files.save_as;
    assert!(st.confirm.is_some() && locked(&old), "no question: dialog {:?}, name {:?}, refusal {:?}, error {:?}", h.app.files.dialog, st.name, st.refusal, h.app.files.error);
    // the main window is not held up here: File › New takes the dialog's place (Save As moved
    // off the menu bar first)
    let window = h.node("Save project as").unwrap();
    h.drag(egui::pos2(window.center().x, window.top() + 10.0), egui::pos2(window.center().x + 300.0, 300.0), egui::PointerButton::Primary);
    let file = h.node("File").unwrap();
    h.click_at(file.center(), egui::PointerButton::Primary);
    let new = h.node("New…").unwrap();
    h.click_at(new.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::New));
    assert!(h.app.files.save_as.confirm.is_none() && !locked(&old), "the question let go of the project");
    assert_eq!(rawdawg_project::load_project_dir(&old).unwrap().name, "Old");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn save_as_makes_new_folders_moves_with_the_keys_and_remembers_where_it_saved() {
    let music = save_as_fixture("keys");
    let id = super::save_as::viewport_id();
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    open_save_as_from_the_menu(&mut h);
    // while the name has the keyboard, the arrow keys stay in it
    h.window_key(id, egui::Key::ArrowDown, egui::Modifiers::NONE);
    assert!(h.app.files.save_as.browser.selected.is_none(), "the list did not take the key");
    // New folder: a name Windows refuses is explained, an existing one too, then it is made
    h.window_click(id, "New folder");
    assert!(h.app.files.save_as.new_folder.as_deref() == Some("New folder"));
    h.window_type(id, "Mixes?");
    assert_eq!(h.app.files.save_as.new_folder.as_deref(), Some("Mixes?"), "typing replaced the proposed name");
    h.window_key(id, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(h.window_texts(id).iter().any(|t| t.starts_with("A name cannot contain “?”")));
    h.app.files.save_as.new_folder = Some("Drafts".into());
    h.window_click(id, "Create");
    assert!(h.window_texts(id).iter().any(|t| t == "“Drafts” is already here"));
    h.app.files.save_as.new_folder = Some("Mixes".into());
    h.window_click(id, "Create");
    h.settle_save_as();
    assert!(music.join("Mixes").is_dir());
    assert_eq!(h.app.files.save_as.browser.selected.as_deref(), Some(music.join("Mixes").as_path()), "the new folder is selected");
    assert!(h.app.files.save_as.new_folder.is_none());
    // Escape gives up naming a folder before it closes the window
    h.window_click(id, "New folder");
    h.window_key(id, egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.save_as.new_folder.is_none() && h.app.files.dialog.is_some());
    assert!(!music.join("New folder").exists());
    // the keys: Down and Up walk folders and projects (files are skipped), a project gives its name
    h.window_click(id, "Drafts");
    h.window_key(id, egui::Key::ArrowDown, egui::Modifiers::NONE);
    assert_eq!(h.app.files.save_as.browser.selected.as_deref(), Some(music.join("Mixes").as_path()));
    h.window_key(id, egui::Key::ArrowDown, egui::Modifiers::NONE);
    h.window_key(id, egui::Key::ArrowDown, egui::Modifiers::NONE);
    assert_eq!(h.app.files.save_as.browser.selected.as_deref(), Some(music.join("Old.rawdawg").as_path()));
    assert_eq!(h.app.files.save_as.name, "Old");
    h.window_key(id, egui::Key::ArrowDown, egui::Modifiers::NONE);
    assert_eq!(h.app.files.save_as.browser.selected.as_deref(), Some(music.join("Old.rawdawg").as_path()), "notes.txt is not picked");
    h.window_key(id, egui::Key::ArrowUp, egui::Modifiers::NONE);
    h.window_key(id, egui::Key::ArrowUp, egui::Modifiers::NONE);
    assert_eq!(h.app.files.save_as.browser.selected.as_deref(), Some(music.join("Mixes").as_path()));
    // Enter opens the selected folder, Backspace goes back up
    h.window_key(id, egui::Key::Enter, egui::Modifiers::NONE);
    h.settle_save_as();
    assert_eq!(h.app.files.save_as.browser.dir, music.join("Mixes"));
    h.window_key(id, egui::Key::Backspace, egui::Modifiers::NONE);
    h.settle_save_as();
    assert_eq!(h.app.files.save_as.browser.dir, music);
    // with nothing selected, Enter saves the typed name there
    h.app.files.save_as.name = "Keyed".into();
    h.window_key(id, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(music.join("Keyed.rawdawg/project.json").is_file());
    assert_eq!(h.app.prefs.last_save_folder.as_deref(), Some(music.as_path()));
    // a new project starts where the last Save As went
    h.app.new_project();
    open_save_as_from_the_menu(&mut h);
    assert_eq!(h.app.files.save_as.browser.dir, music, "the remembered folder");
    h.window_key(id, egui::Key::Escape, egui::Modifiers::NONE);
    // a remembered folder that is gone: the listing finds out, Save As goes to the documents folder
    h.app.prefs.last_save_folder = Some(music.join("gone"));
    open_save_as_from_the_menu(&mut h);
    assert_ne!(h.app.files.save_as.browser.dir, music.join("gone"));
    assert!(h.app.files.save_as.browser.listing.as_ref().is_some_and(|l| l.error.is_none()), "{:?}", h.app.files.save_as.browser.listing);
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn the_save_as_list_keeps_the_selected_row_in_view() {
    let music = save_as_fixture("scroll");
    for i in 0..60 {
        std::fs::create_dir_all(music.join(format!("Folder {i:02}"))).unwrap();
    }
    let id = super::save_as::viewport_id();
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    open_save_as_from_the_menu(&mut h);
    h.window_click(id, "Drafts");
    for _ in 0..50 {
        h.window_key(id, egui::Key::ArrowDown, egui::Modifiers::NONE);
    }
    assert_eq!(h.app.files.save_as.browser.selected.as_deref(), Some(music.join("Folder 49").as_path()));
    assert!(h.window_node(id, "Folder 49").is_some(), "the selected row was scrolled into view");
    assert!(h.window_node(id, "Drafts").is_none(), "the top of the list scrolled away");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn behind_the_replace_question_the_browser_takes_no_keys_and_nothing_else_saves() {
    let music = save_as_fixture("prompt-keys");
    let old = music.join("Old.rawdawg");
    let id = super::save_as::viewport_id();
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    add_note(&mut h, 0);
    open_save_as_from_the_menu(&mut h);
    h.window_click(id, "Old.rawdawg");
    h.window_click(id, "Save");
    assert!(h.app.files.save_as.confirm.is_some());
    // nothing focused (a click on the question's heading), then the browser's keys
    let heading = h.window_node(id, "Replace “Old.rawdawg”?").unwrap();
    h.window_click_at(id, heading.center(), 1);
    for key in [egui::Key::Backspace, egui::Key::ArrowDown, egui::Key::ArrowUp, egui::Key::Enter] {
        h.window_key(id, key, egui::Modifiers::NONE);
        assert_eq!(h.app.files.save_as.browser.dir, music, "{key:?} did not move the browser behind the question");
        assert!(h.app.files.save_as.confirm.as_ref().is_some_and(|c| c.check.target == old), "{key:?}: the question stands");
    }
    assert!(!music.parent().unwrap().join("Old.rawdawg").exists(), "nothing was saved in the parent folder");
    assert_eq!(h.app.project_path.as_deref(), Some(music.join("Current.rawdawg").as_path()));
    assert!(h.app.history.is_dirty(), "nothing saved at all");
    assert_eq!(rawdawg_project::load_project_dir(&old).unwrap().name, "Old");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn the_name_is_checked_off_the_ui_thread_and_a_quick_enter_still_saves() {
    let music = save_as_fixture("checked-later");
    let id = super::save_as::viewport_id();
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    open_save_as_from_the_menu(&mut h);
    // asking what Save does starts a check and returns at once
    h.app.files.save_as.name = "Quick".into();
    assert!(h.app.files.save_as.target().is_none(), "not read on the UI thread");
    assert!(h.app.files.save_as.busy());
    h.settle_workers();
    assert!(h.window_texts(id).iter().any(|t| *t == format!("Creates {}", music.join("Quick.rawdawg").display())));
    // the name typed and Enter pressed in the same frame, before the check answered: saved once it did
    h.window_key(id, egui::Key::A, egui::Modifiers::COMMAND);
    h.in_window_now(
        id,
        vec![egui::Event::Text("Fast".into()), egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }],
    );
    assert!(!music.join("Fast.rawdawg").exists(), "not before the check answered");
    h.settle_workers();
    h.frame(vec![]);
    assert!(music.join("Fast.rawdawg/project.json").is_file(), "saved once it did");
    assert!(h.app.files.dialog.is_none());
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

/// Name checks that wait until the test lets each one through (a slow network folder).
fn gated_name_checks(h: &mut Harness) -> std::sync::mpsc::Sender<()> {
    let (open, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Arc::new(std::sync::Mutex::new(gate));
    h.app.files.save_as.check_name = std::sync::Arc::new(move |dir: &std::path::Path, name: &str, open: Option<&std::path::Path>| {
        let _ = gate.lock().unwrap().recv();
        super::file_browser::target_info(dir, name, open)
    });
    open
}

#[test]
fn a_save_waiting_for_its_name_check_is_dropped_by_an_edit_in_the_frame_the_check_answers() {
    let music = save_as_fixture("stale-save");
    let id = super::save_as::viewport_id();
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    open_save_as_from_the_menu(&mut h);
    let release = gated_name_checks(&mut h);
    let key = |key, modifiers| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers };
    let click = |h: &mut Harness, at: egui::Pos2| {
        for e in [
            egui::Event::PointerMoved(at),
            egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
            egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
        ] {
            h.in_window_now(id, vec![e]);
        }
    };
    let field = h.window_nodes(id).into_iter().find(|(t, _)| t == "Current").map(|(_, r)| r).expect("the name field");
    // "Draft" and Enter: Save waits for the (slow) check of "Draft"; Enter took the field's focus
    h.in_window_now(id, vec![key(egui::Key::A, egui::Modifiers::COMMAND), egui::Event::Text("Draft".into()), key(egui::Key::Enter, egui::Modifiers::NONE)]);
    // the user clicks back into the name while the check still runs
    click(&mut h, field.center());
    assert!(h.app.files.save_as.busy() && !music.join("Draft.rawdawg").exists());
    // the check answers (not seen yet), and the frame that sees it also brings an edit
    release.send(()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));
    h.in_window_now(id, vec![key(egui::Key::A, egui::Modifiers::COMMAND), egui::Event::Text("Corrected".into())]);
    assert_eq!(h.app.files.save_as.name, "Corrected", "the edit reached the field");
    for _ in 0..20 {
        let _ = release.send(());
    }
    h.settle_workers();
    for _ in 0..5 {
        h.frame(vec![]);
    }
    assert!(!music.join("Draft.rawdawg").exists(), "the name edited away was not written");
    assert!(!music.join("Corrected.rawdawg").exists(), "nor the new one: nobody asked to save it");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "the window stays open");
    // moving to another folder drops a waiting Save too
    let release = gated_name_checks(&mut h);
    h.app.files.save_as.name = "Moved".into();
    click(&mut h, field.center());
    h.in_window_now(id, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
    h.app.files.save_as.go(music.join("Drafts"));
    for _ in 0..20 {
        let _ = release.send(());
    }
    h.settle_workers();
    for _ in 0..5 {
        h.frame(vec![]);
    }
    assert!(!music.join("Moved.rawdawg").exists() && !music.join("Drafts/Moved.rawdawg").exists(), "the Save was for the folder left");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn use_a_free_name_keeps_the_folder_that_was_typed() {
    let music = save_as_fixture("typed-folder");
    let drafts = music.join("Drafts");
    rawdawg_project::save_project_dir(&drafts.join("Old.rawdawg"), &rawdawg_project::Project::new_default("Old draft", serde_json::json!({}))).unwrap();
    let id = super::save_as::viewport_id();
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    open_save_as_from_the_menu(&mut h);
    assert_eq!(h.app.files.save_as.browser.dir, music);
    // a relative path into a folder below: the free name is the one in that folder, kept there
    h.app.files.save_as.name = "Drafts/Old".into();
    h.window_click(id, "Use “Old 2”");
    assert_eq!(h.app.files.save_as.name, "Drafts/Old 2");
    h.window_click(id, "Save");
    assert!(drafts.join("Old 2.rawdawg/project.json").is_file(), "saved where the collision was");
    assert!(!music.join("Old 2.rawdawg").exists(), "not in the folder shown");
    // an absolute path while another folder is shown, through the replace question's button
    open_save_as_from_the_menu(&mut h);
    h.app.files.save_as.go(music.clone());
    h.settle_save_as();
    let typed = format!("{}/Old", drafts.display());
    h.app.files.save_as.name = typed.clone();
    h.window_click(id, "Save");
    assert!(h.app.files.save_as.confirm.is_some(), "asked about Drafts/Old.rawdawg");
    h.window_click(id, "Use “Old 3”");
    assert_eq!(h.app.files.save_as.name, format!("{}/Old 3", drafts.display()), "the typed folder kept, the next free name there");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_save_as_writes_on_a_worker_thread_and_nothing_cuts_it_short() {
    let music = save_as_fixture("background-save");
    let id = super::save_as::viewport_id();
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    add_note(&mut h, 0);
    open_save_as_from_the_menu(&mut h);
    h.app.files.save_as.name = "Slow".into();
    let save = h.window_node(id, "Save").unwrap();
    // a save that takes until the test lets it finish (a large project on a slow drive)
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Arc::new(std::sync::Mutex::new(gate));
    h.app.files.save_runner = super::project_files::SaveRunner(std::sync::Arc::new(move |src, dst, snapshot, check, trash| {
        let _ = gate.lock().unwrap().recv();
        super::project_files::run_save(src, dst, snapshot, check, trash)
    }));
    for pressed in [true, false] {
        h.in_window_now(
            id,
            vec![
                egui::Event::PointerMoved(save.center()),
                egui::Event::PointerButton { pos: save.center(), button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE },
            ],
        );
    }
    h.in_window_now(id, vec![]);
    assert!(h.app.files.save_job.is_some(), "saving");
    let texts = h
        .windows
        .borrow()
        .nodes
        .get(&id)
        .cloned()
        .unwrap_or_default()
        .iter()
        .flat_map(|n| n.label().into_iter().chain(n.value()).map(str::to_owned).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    assert!(texts.iter().any(|t| t.starts_with("Saving to ")), "{texts:?}");
    // the main window keeps working meanwhile (its frames are not held up) ...
    for _ in 0..5 {
        h.frame(vec![]);
    }
    // ... and neither Escape, the window's close button nor closing rawDAWg cut the save short
    h.in_window_now(id, vec![egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }]);
    h.windows.borrow_mut().close.insert(id);
    h.in_window_now(id, vec![]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "still open while it writes");
    h.take_commands(egui::ViewportId::ROOT);
    let mut input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, h.size)), ..Default::default() };
    input.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
    h.run(input);
    assert!(h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose), "rawDAWg waits for the save");
    assert!(h.app.files.close_after_save && !h.app.files.closing);
    assert!(!music.join("Slow.rawdawg").exists());
    // the save finishes: the window closes, and so does rawDAWg, as asked
    release.send(()).unwrap();
    h.settle_workers();
    h.frame(vec![]);
    assert!(music.join("Slow.rawdawg/project.json").is_file());
    assert!(h.app.files.dialog.is_none() && !h.app.history.is_dirty());
    assert!(h.app.files.closing, "closed once saved");
    assert!(h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::Close));
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

/// Saves that wait until the test lets each one through (a large project on a slow drive).
fn gated_saves(h: &mut Harness) -> std::sync::mpsc::Sender<()> {
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Arc::new(std::sync::Mutex::new(gate));
    h.app.files.save_runner = super::project_files::SaveRunner(std::sync::Arc::new(move |src, dst, snapshot, check, trash| {
        let _ = gate.lock().unwrap().recv();
        super::project_files::run_save(src, dst, snapshot, check, trash)
    }));
    release
}

/// Click Save in the Save As window without waiting for what it starts.
fn start_saving(h: &mut Harness, name: &str) {
    let id = super::save_as::viewport_id();
    h.app.files.save_as.name = name.into();
    let save = h.window_node(id, "Save").unwrap();
    for pressed in [true, false] {
        h.in_window_now(
            id,
            vec![
                egui::Event::PointerMoved(save.center()),
                egui::Event::PointerButton { pos: save.center(), button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE },
            ],
        );
    }
    h.in_window_now(id, vec![]);
    assert!(h.app.files.save_job.is_some(), "saving");
}

/// A file dropped onto the window, as the backend hands it over.
#[derive(Debug)]
struct TestDrop(PathBuf);

impl egui::DroppedFile for TestDrop {
    fn path(&self) -> &std::path::Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

fn a_wav(path: &std::path::Path) {
    let spec = hound::WavSpec { channels: 1, sample_rate: 48_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..4800 {
        w.write_sample(((i % 100) as i16) * 100).unwrap();
    }
    w.finalize().unwrap();
}

#[test]
fn while_a_save_as_writes_nothing_dismisses_it_or_switches_projects() {
    let music = save_as_fixture("hold-while-saving");
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    add_note(&mut h, 0);
    open_save_as_from_the_menu(&mut h);
    let release = gated_saves(&mut h);
    start_saving(&mut h, "Held");
    // Escape in the main window, its Cancel Save As, opening another project, a new one: all wait
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Escape in the main window waits");
    let cancel = h.node("Cancel Save As").expect("the main window's box");
    h.click_at(cancel.center(), egui::PointerButton::Primary);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "so does Cancel Save As");
    h.app.request_open(music.join("Old.rawdawg"));
    assert!(h.app.files.open_prompt.is_none(), "not even asked about");
    // (and where answering "Discard and open" or "Save and open" leads): no lock of it touched
    std::fs::write(music.join("Old.rawdawg/recovery/lock.json"), "foreign").unwrap();
    assert!(!h.app.open_project_checked(music.join("Old.rawdawg")));
    assert_eq!(std::fs::read_to_string(music.join("Old.rawdawg/recovery/lock.json")).unwrap(), "foreign");
    std::fs::remove_file(music.join("Old.rawdawg/recovery/lock.json")).unwrap();
    h.app.new_project();
    assert_eq!(h.app.project_path.as_deref(), Some(music.join("Current.rawdawg").as_path()), "no project switch meanwhile");
    assert!(h.app.status_line.contains("wait until the save is done"), "{}", h.app.status_line);
    release.send(()).unwrap();
    h.settle_workers();
    assert_eq!(h.app.project_path.as_deref(), Some(music.join("Held.rawdawg").as_path()));
    assert!(h.app.files.dialog.is_none() && !h.app.history.is_dirty());
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn keys_of_the_frame_a_save_as_finishes_in_do_not_reach_the_saved_project() {
    let music = save_as_fixture("keys-as-save-ends");
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    add_note(&mut h, 0);
    add_note(&mut h, 240);
    open_save_as_from_the_menu(&mut h);
    let release = gated_saves(&mut h);
    start_saving(&mut h, "Held");
    release.send(()).unwrap();
    // the worker has answered; no frame has taken its answer yet
    let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !h.app.files.save_job.as_ref().is_some_and(|j| j.worker_ended()) {
        assert!(std::time::Instant::now() < until, "the save did not end");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let (notes, revision, depth) = (h.lane_notes(), h.app.history.revision(), h.app.history.undo_len());
    // one main-window frame: the save's answer is taken in it, and it carries Ctrl+Z
    h.key_event(egui::Key::Z, true, false, egui::Modifiers::CTRL);
    let held = music.join("Held.rawdawg");
    assert_eq!(h.app.project_path.as_deref(), Some(held.as_path()), "the save finished in that frame: {}", h.app.status_line);
    assert!(h.app.files.dialog.is_none() && h.app.files.save_job.is_none());
    assert_eq!(h.lane_notes(), notes, "a Ctrl+Z of a frame that began with the main window held undid nothing");
    assert_eq!((h.app.history.revision(), h.app.history.undo_len(), h.app.history.is_dirty()), (revision, depth, false), "the saved project's history as saved");
    // from the next frame on the main window takes its shortcuts again
    h.key_event(egui::Key::Z, false, false, egui::Modifiers::CTRL);
    h.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!(h.lane_notes().len(), notes.len() - 1, "the next Ctrl+Z undoes");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_save_as_that_finishes_in_another_project_session_leaves_that_project_alone() {
    let music = save_as_fixture("stale-session");
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    add_note(&mut h, 0);
    let lock = h.app.files.lock.as_ref().map(|l| l.info.clone());
    open_save_as_from_the_menu(&mut h);
    let release = gated_saves(&mut h);
    start_saving(&mut h, "Copy");
    // another project session begins (by a way that does not wait for the save)
    h.app.session += 1;
    release.send(()).unwrap();
    h.settle_workers();
    assert!(music.join("Copy.rawdawg/project.json").is_file(), "the copy is on disk");
    assert_eq!(h.app.project_path.as_deref(), Some(music.join("Current.rawdawg").as_path()), "the open project keeps its path");
    assert_eq!(h.app.files.lock.as_ref().map(|l| l.info.clone()), lock, "and its lock");
    assert!(h.app.history.is_dirty(), "and its unsaved changes");
    assert!(rawdawg_project::lock::ProjectLock::read(&music.join("Copy.rawdawg")).is_none(), "the copy is not held");
    assert!(h.app.status_line.starts_with("Saved a copy as "), "{}", h.app.status_line);
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn while_a_save_as_writes_the_project_is_held_as_it_is() {
    let music = save_as_fixture("held-project");
    let wav = music.parent().unwrap().join("late.wav");
    a_wav(&wav);
    let drop_file = |h: &mut Harness, path: &std::path::Path| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, h.size)),
            dropped_files: vec![std::sync::Arc::new(TestDrop(path.to_path_buf()))],
            ..Default::default()
        };
        h.run(input);
    };
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    add_note(&mut h, 0);
    add_note(&mut h, 240);
    open_save_as_from_the_menu(&mut h);
    let release = gated_saves(&mut h);
    start_saving(&mut h, "Held");
    let (project, revision, assets) = (h.app.project.clone(), h.app.history.revision(), h.app.project.assets.len());
    // a dropped sample, an import, an edit, undo: all wait (and say so); nothing changes
    drop_file(&mut h, &wav);
    assert!(h.app.status_line.contains("once the save is done"), "{}", h.app.status_line);
    assert!(h.app.import_asset_only(&wav).is_err());
    h.app.import_file_as_channel(&wav);
    h.app.import_midi_file(&wav);
    add_note(&mut h, 480);
    h.app.undo();
    assert_eq!(h.app.project, project, "the project is as it is being saved");
    assert_eq!((h.app.history.revision(), h.app.project.assets.len()), (revision, assets));
    // a MIDI controller's change keeps sounding and is committed once the save is done
    let synth = *h.app.synth_mirrors.keys().next().expect("the synth channel");
    h.app.midi_dirty.insert(synth, std::time::Instant::now() - std::time::Duration::from_secs(5));
    h.frame(vec![]);
    assert!(h.app.midi_dirty.contains_key(&synth), "pending while held");
    release.send(()).unwrap();
    h.settle_workers();
    h.frame(vec![]);
    assert!(!h.app.midi_dirty.contains_key(&synth), "committed after");
    let held = music.join("Held.rawdawg");
    assert_eq!(h.app.project_path.as_deref(), Some(held.as_path()));
    assert_eq!(rawdawg_project::load_project_dir(&held).unwrap().patterns[0].lanes[0].notes.len(), 2, "the project as it was when Save started");
    // and changes are taken again
    drop_file(&mut h, &wav);
    assert_eq!(h.app.project.assets.len(), assets + 1, "the drop is taken now");
    // Save As does not start while an edit gesture is open
    open_save_as_from_the_menu(&mut h);
    h.app.history.begin_gesture(ANOTHER_EDIT).unwrap();
    h.app.files.save_as.name = "Mid-gesture".into();
    h.window_click(super::save_as::viewport_id(), "Save");
    assert!(h.app.files.save_job.is_none() && h.app.files.error.as_deref().is_some_and(|e| e.starts_with("Finish the edit first")));
    h.app.history.commit_gesture(ANOTHER_EDIT).unwrap();
    // ... nor while a recording runs (it would change the project halfway)
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    let tempo = h.app.project.tempo_map().unwrap();
    h.app.record.take = Some(rawdawg_audio_engine::record::Take::new(pid, cid, 3840, 0, false, tempo, h.app.project.sample_rate_hz, 0.0));
    h.app.files.error = None;
    // (straight to the start: with no engine playing, the next frame would end the take)
    h.app.start_save(music.join("While recording"), None);
    assert!(h.app.files.save_job.is_none() && h.app.files.error.as_deref().is_some_and(|e| e.starts_with("Stop recording first")));
    assert!(!h.app.history.is_held());
    h.app.record.take = None;
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn every_close_request_waits_while_unsaved_changes_wait_for_an_answer() {
    let mut h = Harness::new(None);
    add_note(&mut h, 0);
    for attempt in 0..3 {
        h.close_main_window();
        assert!(h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose), "attempt {attempt}: held back");
        assert!(h.app.files.close_prompt && !h.app.files.closing, "attempt {attempt}");
    }
    // the answer lets it close
    click(&mut h, "Discard and close");
    assert!(h.app.files.closing);
    h.close_main_window();
    assert!(!h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose), "closes");
}

#[test]
fn edits_that_came_in_while_saving_are_asked_about_before_leaving_the_project() {
    let music = save_as_fixture("leave-after-save");
    let old = music.join("Old.rawdawg");
    let attack = rawdawg_types::ParamId(rawdawg_synthesizer::params::AMP_ATTACK);
    // "Save and open" on a never-saved project: a controller moves while Save As writes it
    let mut h = Harness::new(None);
    add_note(&mut h, 0);
    let synth = *h.app.synth_mirrors.keys().next().expect("the synth channel");
    let before = h.app.project.instance(synth).unwrap().state.clone();
    h.app.request_open(old.clone());
    answer(&mut h, "Save and open");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    h.settle_save_as();
    let release = gated_saves(&mut h);
    start_saving(&mut h, &music.join("First").display().to_string());
    h.app.synth_mirrors.get_mut(&synth).unwrap().set_param(attack, 0.3);
    h.app.midi_dirty.insert(synth, std::time::Instant::now());
    let depth = h.app.history.undo_len();
    release.send(()).unwrap();
    h.settle_workers();
    let first = music.join("First.rawdawg");
    assert!(first.join("project.json").is_file());
    assert_eq!(h.app.project_path.as_deref(), Some(first.as_path()), "the project is not left with the change unsaved");
    assert_eq!(h.app.history.undo_len(), depth + 1, "the controller's change is in it");
    assert!(h.app.midi_dirty.is_empty() && h.app.history.is_dirty());
    assert_eq!(h.app.files.open_prompt.as_ref().map(|p| p.path.as_path()), Some(old.as_path()), "asked again");
    assert!(h.drawn_texts().iter().any(|t| t.starts_with("Changes came in while saving")));
    // the question asked again takes the care the first one took: a click on Discard and open
    // right after it appeared answers nothing, Cancel has the keyboard, and Enter on Discard
    // and open (Tab to it) answers no
    let kept = |h: &mut Harness, why: &str| {
        assert_eq!((h.app.project_path.as_deref(), h.app.history.is_dirty()), (Some(first.as_path()), true), "{why}");
        assert!(!locked(&old), "{why}");
    };
    assert_eq!(h.main_focus().as_deref(), Some("Cancel"), "Cancel has the keyboard");
    click(&mut h, "Discard and open");
    kept(&mut h, "a click before the answers were armed");
    assert!(h.app.files.open_prompt.is_some(), "still asked");
    click(&mut h, "Cancel");
    assert!(h.app.files.open_prompt.is_none());
    let shift_tab = |h: &mut Harness| {
        h.key_event(egui::Key::Tab, true, false, egui::Modifiers::SHIFT);
        h.key_event(egui::Key::Tab, false, false, egui::Modifiers::SHIFT);
        h.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
    };
    h.app.request_open(old.clone());
    for _ in 0..(super::file_window::QUESTION_READY_AFTER * 60.0) as usize + 4 {
        h.frame(vec![]);
    }
    assert_eq!(h.main_focus().as_deref(), Some("Cancel"), "asked afresh: Cancel has the keyboard again");
    shift_tab(&mut h);
    assert_eq!(h.main_focus().as_deref(), Some("Discard and open"));
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    kept(&mut h, "Enter on Discard and open");
    assert!(h.app.files.open_prompt.is_none(), "Enter answered no");
    // and Enter on Save and open saves nothing
    let on_disk = std::fs::read(first.join("project.json")).unwrap();
    h.app.request_open(old.clone());
    for _ in 0..(super::file_window::QUESTION_READY_AFTER * 60.0) as usize + 4 {
        h.frame(vec![]);
    }
    shift_tab(&mut h);
    shift_tab(&mut h);
    assert_eq!(h.main_focus().as_deref(), Some("Save and open"));
    h.key(egui::Key::Enter, egui::Modifiers::NONE);
    kept(&mut h, "Enter on Save and open");
    assert_eq!(std::fs::read(first.join("project.json")).unwrap(), on_disk, "nothing was saved");
    assert!(h.app.files.open_prompt.is_none(), "Enter answered no");
    h.app.request_open(old.clone());
    answer(&mut h, "Save and open");
    assert_eq!(h.app.project_path.as_deref(), Some(old.as_path()));
    let saved = rawdawg_project::load_project_dir(&first).unwrap();
    assert_ne!(saved.instance(synth).unwrap().state, before, "saved with the change");
    // a change the controller made last counts even when nothing else is unsaved
    assert!(!h.app.history.is_dirty());
    let synth = *h.app.synth_mirrors.keys().next().unwrap();
    h.app.synth_mirrors.get_mut(&synth).unwrap().set_param(attack, 0.6);
    h.app.midi_dirty.insert(synth, std::time::Instant::now());
    h.app.request_open(first.clone());
    assert_eq!(h.app.files.open_prompt.as_ref().map(|p| p.path.as_path()), Some(first.as_path()), "asked first");
    assert_eq!(h.app.project_path.as_deref(), Some(old.as_path()));
    // "Save and close": a plugin window edits while Save As writes the project
    let mut h = Harness::new(None);
    let hosted = hosted_reverb_on_master(&mut h);
    add_note(&mut h, 0);
    h.app.files.close_prompt = true;
    click(&mut h, "Save and close");
    assert!(h.app.files.close_after_save);
    h.settle_save_as();
    let release = gated_saves(&mut h);
    start_saving(&mut h, &music.join("Second").display().to_string());
    let param = *h.app.other_mirrors[&hosted].descriptors().iter().find(|d| !d.flags.is_bypass).unwrap();
    assert!(h.app.other_mirrors.get_mut(&hosted).unwrap().set_param(param.id, 0.123));
    h.app.plugin_editor_edits.insert(hosted, std::time::Instant::now());
    h.take_commands(egui::ViewportId::ROOT);
    release.send(()).unwrap();
    h.settle_workers();
    assert!(!h.app.files.closing && !h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::Close), "not closed");
    assert!(h.app.files.close_prompt && h.app.history.is_dirty() && h.app.plugin_editor_edits.is_empty(), "asked again, with the edit in the project");
    // the title bar's close while that question is open is held back too (no answer yet)
    h.close_main_window();
    assert!(h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose), "not closed");
    assert!(h.app.files.close_prompt && !h.app.files.closing);
    click(&mut h, "Save and close");
    assert!(h.app.files.closing && !h.app.history.is_dirty());
    let saved = rawdawg_project::load_project_dir(&music.join("Second.rawdawg")).unwrap();
    assert_eq!(saved.instance(hosted).unwrap().state, h.app.project.instance(hosted).unwrap().state, "saved with the edit");
    // closing with only a plugin window's last edit unsaved asks too
    let mut h = Harness::new(None);
    let hosted = hosted_reverb_on_master(&mut h);
    h.app.save_project_as(music.join("Third"));
    assert!(!h.app.history.is_dirty());
    assert!(h.app.other_mirrors.get_mut(&hosted).unwrap().set_param(param.id, 0.456));
    h.app.plugin_editor_edits.insert(hosted, std::time::Instant::now());
    h.close_main_window();
    assert!(h.app.files.close_prompt && !h.app.files.closing, "asked first");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn edits_still_in_flight_wait_for_a_save_as_instead_of_being_lost() {
    use rawdawg_project::{AutomationMode, Command};
    let music = save_as_fixture("in-flight");
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    // an automation Write pass under way: Save As does not start
    let instance = h.app.project.channels[0].instrument.id;
    let param = rawdawg_synthesizer::params::MASTER_GAIN;
    let plen = h.app.project.pattern(h.app.project.selected_pattern.unwrap()).unwrap().length_ticks.0;
    super::automation::create_pattern_curve_for(&mut h.app, instance, param);
    let curve = h.app.project.automation.last().unwrap().clone();
    h.app.apply(Command::UpdateAutomationCurve { curve: rawdawg_project::AutomationCurve { mode: AutomationMode::Write, ..curve.clone() } });
    h.app.transport_mode = TransportMode::Pattern;
    h.app.automation.test_transport = Some((true, plen / 4));
    super::automation::capture_edit(&mut h.app, instance, param, 0.9, true, false);
    assert!(super::automation::capture_in_progress(&h.app));
    h.app.start_save(music.join("Mid-pass"), None);
    assert!(h.app.files.save_job.is_none() && h.app.files.error.as_deref().is_some_and(|e| e.starts_with("Stop writing automation first")));
    // the pass ends (playback stops) while another edit's drag holds the history: kept, and
    // written once the drag is done (only then reported)
    h.app.automation.test_transport = Some((false, plen / 2));
    h.app.history.begin_gesture(ANOTHER_EDIT).unwrap();
    h.frame(vec![]);
    assert!(super::automation::capture_in_progress(&h.app), "kept while it cannot be written");
    assert!(!h.app.status_line.starts_with("Automation written"));
    h.app.history.commit_gesture(ANOTHER_EDIT).unwrap();
    h.frame(vec![]);
    assert!(!super::automation::capture_in_progress(&h.app));
    assert!(h.app.status_line.starts_with("Automation written"), "{}", h.app.status_line);
    assert!(h.app.project.automation.iter().find(|c| c.id == curve.id).unwrap().points.iter().any(|p| p.value == 0.9), "the pass is in the curve");
    // a plugin window (outside the held main window) edits during a save
    let hosted = hosted_reverb_on_master(&mut h);
    let stored = h.app.project.instance(hosted).unwrap().state.clone();
    let depth = h.app.history.undo_len();
    h.app.files.error = None;
    open_save_as_from_the_menu(&mut h);
    let release = gated_saves(&mut h);
    start_saving(&mut h, "Held");
    let first = *h.app.other_mirrors[&hosted].descriptors().iter().find(|d| !d.flags.is_bypass).unwrap();
    assert!(h.app.other_mirrors.get_mut(&hosted).unwrap().set_param(first.id, 0.123));
    h.app.plugin_editor_edits.insert(hosted, std::time::Instant::now() - crate::plugins::EDITOR_COMMIT_AFTER);
    h.frame(vec![]);
    assert_eq!(h.app.project.instance(hosted).unwrap().state, stored, "not into the project while it is saved");
    assert!(h.app.plugin_editor_edits.contains_key(&hosted), "kept in the queue");
    // a commit asked for directly goes back to the queue too
    h.app.plugin_editor_edits.clear();
    h.app.commit_plugin_state(hosted, "plugin window edit");
    assert!(h.app.plugin_editor_edits.contains_key(&hosted));
    // nor does a touch on an armed parameter begin recording while the project is held
    h.app.automation.test_transport = Some((true, plen / 4));
    super::automation::capture_edit(&mut h.app, instance, param, 0.2, true, false);
    assert!(!super::automation::capture_in_progress(&h.app));
    h.app.automation.test_transport = None;
    // the save done: the plugin window's edit is committed, as one undo step (not while another
    // edit's drag holds the history: it waits for that too)
    release.send(()).unwrap();
    h.settle_workers();
    h.frame(vec![]);
    assert_ne!(h.app.project.instance(hosted).unwrap().state, stored);
    assert!(h.app.plugin_editor_edits.is_empty());
    assert_eq!(h.app.history.undo_len(), depth + 1);
    // another plugin window edit and a controller's change while a drag holds the history: both
    // wait for it, then go in
    let stored = h.app.project.instance(hosted).unwrap().state.clone();
    assert!(h.app.other_mirrors.get_mut(&hosted).unwrap().set_param(first.id, 0.789));
    h.app.plugin_editor_edits.insert(hosted, std::time::Instant::now() - crate::plugins::EDITOR_COMMIT_AFTER);
    let synth = *h.app.synth_mirrors.keys().next().unwrap();
    h.app.midi_dirty.insert(synth, std::time::Instant::now() - std::time::Duration::from_secs(5));
    h.app.history.begin_gesture(ANOTHER_EDIT).unwrap();
    h.frame(vec![]);
    assert!(h.app.plugin_editor_edits.contains_key(&hosted) && h.app.project.instance(hosted).unwrap().state == stored, "the plugin edit waits for the drag");
    assert!(h.app.midi_dirty.contains_key(&synth), "so does the controller's change");
    h.app.history.commit_gesture(ANOTHER_EDIT).unwrap();
    h.frame(vec![]);
    assert!(h.app.plugin_editor_edits.is_empty() && !h.app.midi_dirty.contains_key(&synth));
    assert_ne!(h.app.project.instance(hosted).unwrap().state, stored);
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

// ---------------------------------------------------------------------------------------------
// audio settings: audio systems, devices, buffer sizes, diagnostics (no device is opened)

fn fake_output(backend: rawdawg_audio_io::AudioBackend, id: &str, name: &str, default: bool, buffer: Option<(u32, u32)>, format: (&str, u8)) -> rawdawg_audio_io::DeviceInfo {
    rawdawg_audio_io::DeviceInfo {
        backend,
        id: id.into(),
        name: name.into(),
        is_default_output: default,
        is_default_input: false,
        output: [44_100u32, 48_000, 96_000]
            .into_iter()
            .map(|rate| rawdawg_audio_io::SupportedRange {
                channels: 2,
                min_rate_hz: rate,
                max_rate_hz: rate,
                sample_format: format.0.into(),
                // WASAPI's one size is its 10 ms period in frames at each rate
                buffer_min: buffer.map(|b| if b.0 == b.1 && backend == rawdawg_audio_io::AudioBackend::Wasapi { rate / 100 } else { b.0 }),
                buffer_max: buffer.map(|b| if b.0 == b.1 && backend == rawdawg_audio_io::AudioBackend::Wasapi { rate / 100 } else { b.1 }),
                format_rank: format.1,
            })
            .collect(),
        input: vec![],
        default_output_rate_hz: Some(48_000),
        default_output_channels: Some(2),
        default_input_rate_hz: None,
        default_input_channels: None,
    }
}

const SCARLETT_WASAPI: &str = "wasapi:{0.0.0.00000000}.{scarlett}";
const SCARLETT_ASIO: &str = "asio:Focusrite USB ASIO";

/// A Windows machine with a Scarlett: the interface once as a Windows (WASAPI) device and once
/// as its maker's ASIO driver, the laptop speakers, and a second ASIO driver. As Windows lists
/// them: CPAL asks the ASIO host before WASAPI, and ASIO, which has no default device, flags
/// its first driver as its default (cpal 0.18.2, `platform/mod.rs`, `host/asio/mod.rs`).
fn windows_with_a_scarlett() -> rawdawg_audio_io::DeviceSnapshot {
    use rawdawg_audio_io::AudioBackend::{Asio, Wasapi};
    rawdawg_audio_io::DeviceSnapshot {
        hosts: vec![],
        devices: vec![
            fake_output(Asio, SCARLETT_ASIO, "Focusrite USB ASIO", true, Some((128, 128)), ("I32", 1)),
            fake_output(Asio, "asio:ASIO4ALL v2", "ASIO4ALL v2", false, Some((64, 2048)), ("I32", 1)),
            fake_output(Wasapi, "wasapi:{0.0.0.00000000}.{speakers}", "Speakers (Realtek Audio)", false, Some((480, 480)), ("F32", 0)),
            fake_output(Wasapi, SCARLETT_WASAPI, "Speakers (Focusrite USB Audio)", true, Some((480, 480)), ("F32", 0)),
        ],
        default_backend: Some(Wasapi),
        unscanned: vec![],
    }
}

fn settings_on(devices: rawdawg_audio_io::DeviceSnapshot) -> Harness {
    let mut h = Harness::new(None);
    h.app.devices = devices;
    h.app.settings = super::settings::SettingsState::default();
    h.app.show_settings = true;
    h.frame(vec![]);
    h.frame(vec![]);
    h
}

/// The combo box in the settings row labelled `row`, which shows `shown`.
fn combo_in_row(h: &mut Harness, row: &str, shown: &str) -> egui::Rect {
    let nodes = h.drawn_nodes();
    let label = nodes.iter().filter(|(t, _)| t == row).map(|(_, r)| *r).min_by(|a, b| a.width().total_cmp(&b.width())).unwrap_or_else(|| panic!("no row {row:?}"));
    nodes
        .iter()
        .filter(|(t, r)| t == shown && (r.center().y - label.center().y).abs() < 12.0 && r.left() >= label.right() - 1.0)
        .map(|(_, r)| *r)
        .min_by(|a, b| a.left().total_cmp(&b.left()))
        .unwrap_or_else(|| {
            panic!(
                "row {row:?} has no combo box showing {shown:?}: {:?}",
                nodes.iter().filter(|(_, r)| (r.center().y - label.center().y).abs() < 12.0).map(|(t, _)| t).collect::<Vec<_>>()
            )
        })
}

/// Open the combo box of the settings row `row` (it shows `shown`); returns the entries of its
/// list (what the click made appear), top to bottom, with where they are.
fn open_list(h: &mut Harness, row: &str, shown: &str) -> Vec<(String, egui::Rect)> {
    let key = |t: &str, r: &egui::Rect| (t.to_owned(), r.left().round() as i32, r.top().round() as i32);
    h.frame(vec![]);
    let before: std::collections::HashSet<_> = h.drawn_nodes().iter().map(|(t, r)| key(t, r)).collect();
    let combo = combo_in_row(h, row, shown);
    h.click_at(combo.center(), egui::PointerButton::Primary);
    // a popup's first frame is an invisible sizing pass; let it take its place
    h.frame(vec![]);
    h.frame(vec![]);
    let mut entries: Vec<(String, egui::Rect)> = h.drawn_nodes().into_iter().filter(|(t, r)| !t.is_empty() && r.is_positive() && !before.contains(&key(t, r))).collect();
    entries.sort_by(|a, b| a.1.top().total_cmp(&b.1.top()));
    entries.dedup_by(|a, b| a.0 == b.0);
    entries
}

/// Pick `item` from the list of the settings row `row`, whose combo box shows `shown`.
fn pick(h: &mut Harness, row: &str, shown: &str, item: &str) {
    let entries = open_list(h, row, shown);
    let entry =
        entries.iter().find(|(t, _)| t == item).unwrap_or_else(|| panic!("{item:?} is not in the list of {row:?}: {:?}", entries.iter().map(|e| &e.0).collect::<Vec<_>>())).1;
    h.click_at(entry.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
}

/// The entries of the list of the settings row `row` (the list is closed again).
fn list_of(h: &mut Harness, row: &str, shown: &str) -> Vec<String> {
    let entries = open_list(h, row, shown);
    // picking what is already chosen closes the list and changes nothing
    let current =
        entries.iter().find(|(t, _)| t == shown).unwrap_or_else(|| panic!("{shown:?} is not in the list of {row:?}: {:?}", entries.iter().map(|e| &e.0).collect::<Vec<_>>())).1;
    h.click_at(current.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    entries.into_iter().map(|(t, _)| t).collect()
}

#[test]
fn settings_keep_the_asio_driver_and_the_windows_device_of_one_interface_apart() {
    use rawdawg_audio_io::AudioBackend::{Asio, Wasapi};
    let mut h = settings_on(windows_with_a_scarlett());
    // the audio system is named, and the device list holds that system's devices only
    assert_eq!(h.app.settings.backend(&h.app.devices), Some(Wasapi));
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "Audio system") && texts.iter().any(|t| t == "WASAPI"), "{texts:?}");
    let wasapi_devices = list_of(&mut h, "Output device", "System default");
    assert!(wasapi_devices.contains(&"Speakers (Focusrite USB Audio)".to_owned()) && wasapi_devices.contains(&"Speakers (Realtek Audio)".to_owned()), "{wasapi_devices:?}");
    assert!(!wasapi_devices.iter().any(|d| d.contains("ASIO")), "no ASIO driver among the Windows devices: {wasapi_devices:?}");
    // choosing ASIO takes its first driver and never leaves a WASAPI device selected under it
    pick(&mut h, "Audio system", "WASAPI", "ASIO");
    assert_eq!(h.app.settings.device_id.as_deref(), Some(SCARLETT_ASIO));
    assert_eq!(h.app.settings.backend(&h.app.devices), Some(Asio));
    let asio_devices = list_of(&mut h, "Output device", "Focusrite USB ASIO");
    assert!(asio_devices.contains(&"ASIO4ALL v2".to_owned()), "{asio_devices:?}");
    assert!(!asio_devices.iter().any(|d| d.contains("Speakers") || d == "System default"), "ASIO has no system default and no Windows devices: {asio_devices:?}");
    // the driver's buffer is the driver's: one size, and where to change it
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t.contains("ASIO driver is set to 128 frames (2.7 ms)") && t.contains("control panel")), "{texts:?}");
    assert_eq!(list_of(&mut h, "Buffer", "Device default"), vec!["Device default".to_owned(), "128 frames (2.7 ms)".to_owned()]);
    // back to Windows audio: the system default again
    pick(&mut h, "Audio system", "ASIO", "WASAPI");
    assert_eq!(h.app.settings.device_id, None);
    assert_eq!(h.app.settings.backend(&h.app.devices), Some(Wasapi));
    // a machine with one audio system shows it, with nothing to choose
    let mut linux = settings_on(rawdawg_audio_io::DeviceSnapshot {
        hosts: vec![],
        devices: vec![fake_output(rawdawg_audio_io::AudioBackend::Alsa, "alsa:default", "Default Audio Device", true, Some((32, 8192)), ("F32", 0))],
        default_backend: Some(rawdawg_audio_io::AudioBackend::Alsa),
        unscanned: vec![],
    });
    let texts = linux.drawn_texts();
    assert!(texts.iter().any(|t| t == "ALSA"), "{texts:?}");
    assert!(!texts.iter().any(|t| t == "WASAPI" || t == "ASIO"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "device offers 32–8192 frames"), "{texts:?}");
}

#[test]
fn system_default_shows_no_other_devices_capabilities_when_the_default_is_not_listed() {
    use rawdawg_audio_io::AudioBackend::Wasapi;
    // review 6181404888: "System default" opens the default audio system's default device
    // (WASAPI's here) or nothing. With only the ASIO drivers listed (the Windows devices
    // unplugged), Settings showed the first driver's one 128-frame buffer under it, and
    // choosing it cleared a rate and a buffer by that driver's ranges
    let mut snap = windows_with_a_scarlett();
    snap.devices.retain(|d| d.backend != Wasapi);
    let mut h = settings_on(snap);
    assert_eq!((h.app.settings.device_id.clone(), h.app.settings.backend(&h.app.devices)), (None, Some(Wasapi)), "System default, of WASAPI");
    let texts = h.drawn_texts();
    assert!(!texts.iter().any(|t| t.contains("128 frames")), "no ASIO driver's buffer under System default: {texts:?}");
    let buffers = list_of(&mut h, "Buffer", "Device default");
    // unknown: the usual sizes, without milliseconds (its rate is unknown too)
    assert!(buffers.contains(&"256 frames".to_owned()) && buffers.len() > 2, "its sizes are unknown, not the driver's: {buffers:?}");
    // a draft rate and buffer stay when System default is chosen again
    h.app.settings.sample_rate = Some(44_100);
    h.app.settings.buffer = Some(256);
    pick(&mut h, "Output device", "System default", "System default");
    assert_eq!((h.app.settings.sample_rate, h.app.settings.buffer), (Some(44_100), Some(256)), "not cleared by another device's ranges");
}

#[test]
fn an_input_control_in_settings_waits_for_apply_and_never_opens_the_unapplied_output() {
    use rawdawg_audio_io::stream::StreamConfigRequest;
    // independent review of 6180048666: only Apply changes the running stream (ADR 0010). The
    // input controls reopened it at once, with whatever the output controls showed, applied or
    // not, and saved that as the preference: here ASIO, chosen and not applied
    let mut h = settings_on(windows_with_a_scarlett());
    h.app.audio_opens = Some(Vec::new());
    let saved = (h.app.prefs.audio_device_id.clone(), h.app.prefs.sample_rate_hz, h.app.prefs.buffer_frames);
    pick(&mut h, "Audio system", "WASAPI", "ASIO");
    assert_eq!(h.app.settings.device_id.as_deref(), Some(SCARLETT_ASIO), "the draft");
    assert!(!h.app.prefs.input_enabled);
    let input = h.node("Open an input device").expect("the input checkbox");
    h.click_at(input.left_center() + egui::vec2(8.0, 0.0), egui::PointerButton::Primary);
    h.frame(vec![]);
    assert!(h.app.prefs.input_enabled, "the choice is remembered");
    assert_eq!(h.app.audio_opens.as_deref(), Some(&[][..]), "nothing was reopened");
    assert_eq!((h.app.prefs.audio_device_id.clone(), h.app.prefs.sample_rate_hz, h.app.prefs.buffer_frames), saved, "the output preference is as it was");
    // a reopen rawDAWg does by itself (Windows' default output changed) keeps the applied
    // configuration: the system default, and no input (independent review: the input ticked
    // and not applied was opened by it)
    let running = rawdawg_audio_io::stream::ActualConfig {
        device_id: "wasapi:{0.0.0.00000000}.{speakers}".into(),
        device_name: "Speakers".into(),
        backend: rawdawg_audio_io::AudioBackend::Wasapi,
        sample_rate_hz: 48_000,
        channels: 2,
        sample_format: "f32".into(),
        buffer: rawdawg_audio_io::BufferReport { requested_frames: None, asked_frames: None, negotiated_frames: Some(480), note: None },
        system_default: true,
    };
    h.app.after_stream_failure("stream invalidated", &running, true);
    assert_eq!(h.app.audio_opens.as_deref(), Some(&[StreamConfigRequest { device_id: None, sample_rate_hz: Some(48_000), buffer_frames: None }][..]));
    assert_eq!(h.app.audio_input_opens, vec![None], "the input that was not applied is not opened");
    // Apply opens what Settings shows, the input with it
    let apply = h.node("Apply").expect("the Apply button");
    h.click_at(apply.center(), egui::PointerButton::Primary);
    h.frame(vec![]);
    assert_eq!(
        h.app.audio_opens.as_ref().and_then(|o| o.last().cloned()),
        Some(StreamConfigRequest { device_id: Some(SCARLETT_ASIO.into()), sample_rate_hz: None, buffer_frames: None })
    );
    assert_eq!(h.app.audio_opens.as_ref().map(Vec::len), Some(2));
    assert!(h.app.audio_input_opens.last().is_some_and(|i| i.is_some()), "Apply opens the input");
}

#[test]
fn a_device_note_that_found_no_engine_on_the_route_is_shown_and_not_played_a_frame_later() {
    use rawdawg_midi::{MidiEvent, MidiTime};
    use rawdawg_types::events::{EventSource, TimedEvent};
    // independent review of 6180048666: a key pressed while audio restarts finds no engine on
    // the direct route. Left to the UI, it was played at the UI's next frame, by when the new
    // engine was connected and had the key's release directly: the note-on came after its
    // note-off and sounded for good. The device's tap now says it dealt with it, and the UI
    // shows the key and plays nothing. Through the device thread's real tap, then the UI
    let mut h = Harness::new(None);
    let src = EventSource::MidiDevice(0);
    let time = MidiTime { device_us: 5_000, arrival_us: 5_300 };
    let on = TimedEvent::note_on(0, src, 0, 1, 60, 0.8);
    h.app.live_route.set_destination(h.app.selected_channel, &crate::live_route::UiControls::default());
    assert!(!h.app.live_route.is_connected(), "audio is restarting: no engine on the route");
    let mut tap = h.app.live_route.tap("a keyboard");
    let routed = tap(&on, time);
    // the new engine is connected before the UI's next frame
    let limits = rawdawg_types::limits::EngineLimits::DEFAULT;
    let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = rawdawg_audio_engine::Engine::new(rawdawg_types::units::SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    h.app.live_route.connect(handle.take_live_input().unwrap(), 48_000);
    h.app.test_engine = Some(handle);
    h.app.midi_event(MidiEvent { event: on, time, routed });
    assert_eq!(h.app.held_notes.pitches(), vec![60], "the key is shown");
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut peak = 0.0f32;
    for _ in 0..20 {
        engine.render_block(&mut l, &mut r);
        peak = l.iter().fold(peak, |p, v| p.max(v.abs()));
    }
    assert!(peak < 1e-6, "the note that found no engine was played a frame later: {peak}");
}

#[test]
fn asio_is_offered_before_its_drivers_were_listed_and_choosing_it_looks_for_them() {
    use rawdawg_audio_io::AudioBackend::{Asio, Wasapi};
    // a start on WASAPI: no ASIO driver was loaded, yet ASIO can be chosen
    let mut devices = windows_with_a_scarlett();
    devices.devices.retain(|d| d.backend == Wasapi);
    devices.unscanned = vec![Asio];
    let mut h = settings_on(devices);
    assert_eq!(list_of(&mut h, "Audio system", "WASAPI"), vec!["WASAPI".to_owned(), "ASIO".to_owned()]);
    pick(&mut h, "Audio system", "WASAPI", "ASIO");
    match h.app.settings.device_id.clone() {
        // this machine has no ASIO driver (every CI machine, every Linux one): nothing
        // changes, the status line says what to do, and ASIO can be chosen again
        None => {
            assert!(h.app.status_line.contains("No ASIO driver found") && h.app.status_line.contains("choose ASIO again"), "{}", h.app.status_line);
            assert_eq!(h.app.settings.backend(&h.app.devices), Some(Wasapi));
            assert!(h.app.devices.selectable_backends().contains(&Asio));
            assert!(h.app.devices.find(SCARLETT_WASAPI).is_some(), "the other devices are kept");
        }
        // a Windows machine with a real ASIO driver: its first driver was chosen
        Some(id) => {
            assert_eq!(rawdawg_audio_io::AudioBackend::of_device_id(&id), Some(Asio), "{id}");
            assert!(h.app.devices.unscanned.is_empty());
        }
    }
    // the headless test app itself never asked for ASIO devices
    let h = Harness::new(None);
    assert!(!h.app.devices.devices.iter().any(|d| d.backend == Asio));
}

#[test]
fn the_buffer_list_offers_what_the_chosen_device_offers() {
    let mut h = settings_on(windows_with_a_scarlett());
    // WASAPI shared mode: its one size at this rate, and why 32 frames is not on offer
    assert_eq!(list_of(&mut h, "Buffer", "Device default").into_iter().filter(|t| t.contains("frames")).collect::<Vec<_>>(), vec!["480 frames (10.0 ms)".to_owned()]);
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t.contains("Windows runs this device at 480 frames (10.0 ms) in shared mode") && t.contains("ASIO driver")), "{texts:?}");
    // the period is 10 ms at every rate: at 96 kHz the one size is 960 frames
    h.app.settings.sample_rate = Some(96_000);
    h.frame(vec![]);
    assert_eq!(list_of(&mut h, "Buffer", "Device default").into_iter().filter(|t| t.contains("frames")).collect::<Vec<_>>(), vec!["960 frames (10.0 ms)".to_owned()]);
    h.app.settings.sample_rate = None;
    // a driver with a range offers the sizes inside it, with the range named
    h.app.settings.choose_device(&h.app.devices.clone(), Some("asio:ASIO4ALL v2".into()));
    h.frame(vec![]);
    let sizes: Vec<String> = list_of(&mut h, "Buffer", "Device default").into_iter().filter(|t| t.contains("frames")).collect();
    assert_eq!(sizes, ["64 frames (1.3 ms)", "128 frames (2.7 ms)", "256 frames (5.3 ms)", "512 frames (10.7 ms)", "1024 frames (21.3 ms)", "2048 frames (42.7 ms)"]);
    assert!(h.drawn_texts().iter().any(|t| t == "device offers 64–2048 frames"));
    // a chosen size the next device does not offer goes back to its default where it is seen
    pick(&mut h, "Buffer", "Device default", "64 frames (1.3 ms)");
    assert_eq!(h.app.settings.buffer, Some(64));
    h.app.settings.choose_device(&h.app.devices.clone(), Some(SCARLETT_WASAPI.into()));
    assert_eq!(h.app.settings.buffer, None, "64 frames is not a WASAPI size");
    h.app.settings.buffer = Some(480);
    h.app.settings.sample_rate = Some(96_000);
    h.app.settings.choose_device(&h.app.devices.clone(), Some(SCARLETT_ASIO.into()));
    assert_eq!((h.app.settings.buffer, h.app.settings.sample_rate), (None, Some(96_000)), "the rate is offered by the driver, the size is not");
    // a size saved earlier that the device does not offer is shown as such, not as if it applied
    h.app.settings.choose_device(&h.app.devices.clone(), None);
    h.app.settings.sample_rate = None;
    h.app.settings.buffer = Some(32);
    h.frame(vec![]);
    assert!(h.drawn_texts().iter().any(|t| t == "32 frames (not offered by device)"), "{:?}", h.drawn_texts());
}

#[test]
fn a_saved_asio_device_comes_back_as_itself_after_a_restart_even_when_it_is_missing() {
    let prefs = Preferences { audio_device_id: Some(SCARLETT_ASIO.into()), sample_rate_hz: Some(48_000), buffer_frames: Some(128), ..Preferences::default() };
    // what is written is what is read
    let json = serde_json::to_string(&prefs).unwrap();
    let back: Preferences = serde_json::from_str(&json).unwrap();
    assert_eq!(back, prefs);
    assert!(json.contains("asio:Focusrite USB ASIO"), "the audio system is part of the saved device: {json}");
    // the next start asks for exactly that device (here with audio off: no device is touched)
    let ctx = egui::Context::default();
    let opts = |no_audio: bool| GuiOptions {
        open: None,
        safe_mode: false,
        device: None,
        buffer: None,
        no_audio,
        screenshot: None,
        ui_preset: None,
        catalog: None,
        recovery_dir: Some(std::env::temp_dir().join(format!("rawdawg-test-asio-{}-{no_audio}", std::process::id()))),
        // never the user's preset folder
        presets_dir: Some(std::env::temp_dir().join(format!("rawdawg-test-asio-presets-{}-{no_audio}", std::process::id()))),
    };
    let app = App::build(&ctx, opts(true), back.clone(), false);
    assert_eq!(app.settings.request(), StreamConfigRequest { device_id: Some(SCARLETT_ASIO.into()), sample_rate_hz: Some(48_000), buffer_frames: Some(128) });
    assert_eq!(app.settings.backend(&app.devices), Some(rawdawg_audio_io::AudioBackend::Asio), "also while the driver is not listed");
    // started with audio on a machine without that driver: it fails by name. It is not opened
    // through another audio system, and the saved choice is not overwritten
    let app = App::build(&egui::Context::default(), opts(false), back.clone(), false);
    match &app.audio {
        AudioState::Failed(e) => assert!(e.to_ascii_lowercase().contains("asio"), "{e}"),
        AudioState::Running(sys) => panic!("opened {} ({}) instead of the saved ASIO driver", sys.stream.config.device_name, sys.stream.config.backend.label()),
        AudioState::Disabled => panic!("audio was asked for"),
    }
    assert_eq!(app.prefs.audio_device_id.as_deref(), Some(SCARLETT_ASIO));
    assert_eq!(app.settings.device_id.as_deref(), Some(SCARLETT_ASIO));
    // and the settings show the missing driver as missing, under its own audio system
    let mut h = settings_on(windows_with_a_scarlett());
    h.app.devices.devices.retain(|d| d.id != SCARLETT_ASIO);
    h.app.settings.device_id = Some(SCARLETT_ASIO.into());
    h.frame(vec![]);
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "Focusrite USB ASIO (not found)"), "{texts:?}");
    assert_eq!(h.app.settings.backend(&h.app.devices), Some(rawdawg_audio_io::AudioBackend::Asio));
}

#[test]
fn diagnostics_keep_requested_negotiated_and_observed_buffers_apart() {
    use rawdawg_audio_io::stream::ActualConfig;
    use rawdawg_audio_io::{AudioBackend, BufferReport, StreamStatus};
    use std::sync::atomic::Ordering::Relaxed;
    let row = |rows: &[(&'static str, String)], label: &str| rows.iter().find(|(l, _)| *l == label).unwrap_or_else(|| panic!("no {label} row")).1.clone();
    // the report that started this: WASAPI, 32 frames requested, 480 delivered, 42.6 ms latency
    let wasapi = ActualConfig {
        device_id: SCARLETT_WASAPI.into(),
        device_name: "Speakers (Focusrite USB Audio)".into(),
        backend: AudioBackend::Wasapi,
        sample_rate_hz: 48_000,
        channels: 2,
        sample_format: "F32".into(),
        buffer: BufferReport {
            requested_frames: Some(32),
            asked_frames: Some(480),
            negotiated_frames: Some(480),
            note: Some("This device runs at 480 frames only, so the requested 32 frames is not available; using 480 frames".into()),
        },
        system_default: false,
    };
    let st = StreamStatus::default();
    st.last_callback_frames.store(480, Relaxed);
    st.min_callback_frames.store(480, Relaxed);
    st.max_callback_frames.store(480, Relaxed);
    st.last_callback_ns.store(1_250_000, Relaxed);
    st.max_callback_ns.store(3_400_000, Relaxed);
    st.last_load.store(0.125);
    st.max_load.store(0.34);
    st.output_latency_s.store(0.0426);
    st.output_latency_reported.store(true, Relaxed);
    let rows = super::settings::diagnostics(&wasapi, &st);
    assert_eq!(row(&rows, "Audio system"), "WASAPI");
    assert_eq!(row(&rows, "Device"), "Speakers (Focusrite USB Audio)");
    assert_eq!(row(&rows, "Sample rate"), "48000 Hz");
    assert_eq!(row(&rows, "Sample format"), "F32");
    assert_eq!(row(&rows, "Channels"), "2");
    assert_eq!(row(&rows, "Buffer requested"), "32 frames (0.7 ms)", "what was asked, not what runs");
    assert_eq!(row(&rows, "Buffer negotiated"), "480 frames (10.0 ms)");
    assert_eq!(row(&rows, "Callback size"), "480 frames (10.0 ms)");
    assert_eq!(row(&rows, "Output latency"), "42.6 ms, as reported by the audio system");
    assert_eq!(row(&rows, "Callback time"), "last 1.25 ms · max 3.40 ms");
    assert_eq!(row(&rows, "Load"), "12% of the callback's deadline · peak 34%");
    assert_eq!(row(&rows, "Xruns"), "0 reported by the audio system · 0 late callbacks");
    assert_eq!(row(&rows, "Stream errors"), "0");
    assert_eq!(super::settings::running_summary(&wasapi, &st), "Running: WASAPI · Speakers (Focusrite USB Audio) · 48000 Hz · 480 frames (10.0 ms) · output latency 42.6 ms");
    // callbacks of varying size, a backend that reports neither its buffer nor a latency, glitches
    let pulse = ActualConfig { backend: AudioBackend::Alsa, device_name: "pulse".into(), buffer: BufferReport::default(), ..wasapi.clone() };
    let st = StreamStatus::default();
    st.last_callback_frames.store(441, Relaxed);
    st.min_callback_frames.store(441, Relaxed);
    st.max_callback_frames.store(882, Relaxed);
    st.xruns.add(2);
    st.late_callbacks.add(5);
    st.realtime_denied.store(true, Relaxed);
    let rows = super::settings::diagnostics(&pulse, &st);
    assert_eq!(row(&rows, "Buffer requested"), "device default");
    assert_eq!(row(&rows, "Buffer negotiated"), "not reported by this audio system");
    assert_eq!(row(&rows, "Callback size"), "441–882 frames (9.2–18.4 ms), varies; last 441");
    assert_eq!(row(&rows, "Output latency"), "not reported by this audio system", "never 0.0 ms");
    assert_eq!(row(&rows, "Xruns"), "2 reported by the audio system · 5 late callbacks");
    assert!(row(&rows, "Scheduling").contains("real-time priority was refused"));
    assert!(super::settings::running_summary(&pulse, &st).ends_with("441 frames (9.2 ms) · latency not reported"));
    // nothing has run yet
    let rows = super::settings::diagnostics(&pulse, &StreamStatus::default());
    assert_eq!(row(&rows, "Callback size"), "no callback yet");
    // an ASIO driver's latency is the driver's word
    let asio = ActualConfig { backend: AudioBackend::Asio, ..wasapi };
    let st = StreamStatus::default();
    st.output_latency_s.store(0.0041);
    st.output_latency_reported.store(true, Relaxed);
    assert_eq!(row(&super::settings::diagnostics(&asio, &st), "Output latency"), "4.1 ms, as reported by the driver");
    // what the settings say about a size before anything is opened
    use rawdawg_audio_io::BufferRange;
    assert_eq!(super::settings::buffer_hint(Some(AudioBackend::Alsa), BufferRange::Range { min: 32, max: 8192 }, Some(48_000)), None, "nothing to explain");
    assert!(super::settings::buffer_hint(Some(AudioBackend::Asio), BufferRange::Range { min: 64, max: 2048 }, Some(48_000)).unwrap().contains("control panel"));
    assert!(super::settings::buffer_hint(Some(AudioBackend::Alsa), BufferRange::Range { min: 1024, max: 1024 }, None).unwrap().contains("1024 frames only"));
}

#[test]
fn midi_the_device_thread_already_played_is_shown_and_not_played_again() {
    use rawdawg_midi::{MidiEvent, MidiTime};
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    let mut h = Harness::new(None);
    let src = EventSource::MidiDevice(0);
    let time = MidiTime { device_us: 5_000, arrival_us: 5_300 };
    // a note the device's thread sent to the engine itself: the keys show it
    h.app.midi_event(MidiEvent { event: TimedEvent::note_on(0, src, 0, 1, 60, 0.8), time, routed: true });
    assert_eq!(h.app.held_notes.pitches(), vec![60], "shown as held");
    h.app.midi_event(MidiEvent { event: TimedEvent::note_off(0, src, 0, 1, 60), time, routed: true });
    assert!(h.app.held_notes.pitches().is_empty());
    // an unplugged device: rawDAWg's own (untimed) releases end the source in the engine, on
    // the queue its notes went through, and the keys go dark
    let limits = rawdawg_types::limits::EngineLimits::DEFAULT;
    let (_engine, mut handle) = rawdawg_audio_engine::Engine::new(rawdawg_types::units::SampleRate(48_000), 256, &limits);
    h.app.live_route.connect(handle.take_live_input().unwrap(), 48_000);
    assert!(h.app.selected_channel.is_some());
    h.app.live_route.set_destination(h.app.selected_channel, &crate::live_route::UiControls::default());
    h.app.midi_event(MidiEvent { event: TimedEvent::note_on(0, src, 0, 2, 62, 0.8), time, routed: true });
    h.app.midi_event(MidiEvent { event: TimedEvent::note_off(0, src, 0, 2, 62), time: MidiTime::UNTIMED, routed: false });
    assert_eq!(h.app.live_route.queued(), 0, "a per-note release waits for the device's end");
    h.app.midi_event(MidiEvent { event: TimedEvent::new(0, src, 0, EventKind::AllNotesOff { source: Some(src) }), time: MidiTime::UNTIMED, routed: false });
    assert_eq!(h.app.live_route.queued(), 2, "the held note's release (what a hosted plugin understands), then the device's cancellation, after its notes");
    assert!(h.app.held_notes.pitches().is_empty(), "the unplugged device's keys are let go");
    h.app.live_route.disconnect();
    // the route follows the UI: the selected channel, and the controllers the UI keeps
    h.app.sync_live_route();
    let (channel, controls) = h.app.live_route.destination();
    assert_eq!(channel, h.app.selected_channel);
    assert_eq!(controls, crate::live_route::UiControls::default(), "no mapped controller: every CC travels with the notes");
    assert!(!h.app.live_route.is_connected(), "audio is off in this test: nothing to route to");
    // a controller mapped to a parameter stays with the UI, and only that one
    let mut h = Harness::with_preset(Some("../../fixtures/demo-song.rawdawg"), Some(&format!("effect:{}", rawdawg_effects::reverb::TYPE_ID)));
    let iid = h.app.effect_editor.expect("the preset opened a fresh insert");
    super::effect_panel::ensure_mirror(&mut h.app, iid).unwrap();
    h.app.arm_midi_learn(iid, rawdawg_effects::reverb::P_DECAY);
    h.app.sync_live_route();
    assert!(h.app.live_route.destination().1.takes(Some("any device"), 9, 1), "while learning, the next controller is the UI's whichever it is");
    let cc = TimedEvent::new(0, src, 0, EventKind::Control { cc: 74, value: 0.3 });
    h.app.midi_event(MidiEvent { event: cc, time, routed: false });
    assert_eq!(h.app.midi_mapping_for(iid, rawdawg_effects::reverb::P_DECAY).map(|m| m.cc), Some(74), "the UI learned it");
    h.app.sync_live_route();
    let controls = h.app.live_route.destination().1;
    assert!(!controls.learn && controls.takes(Some("any device"), 0, 74), "CC 74 moves a parameter now");
    assert!(!controls.takes(Some("any device"), 0, 64) && !controls.takes(Some("any device"), 0, 1), "the pedal and the wheel go straight to the engine");
}

#[test]
fn saving_a_project_whose_folder_is_gone_says_so_and_never_makes_it_again() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-gone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let song = root.join("Song.rawdawg");
    rawdawg_project::save_project_dir(&song, &rawdawg_project::Project::new_default("Song", serde_json::json!({}))).unwrap();
    let mut h = Harness::new(Some(song.to_str().unwrap()));
    assert!(h.app.files.lock.is_some(), "opened with its lock");
    // moved away meanwhile (as a replace in another rawDAWg does between its renames)
    let aside = root.join("aside");
    std::fs::rename(&song, &aside).unwrap();
    h.key_event(egui::Key::S, true, false, egui::Modifiers { ctrl: true, command: true, ..Default::default() });
    h.key_event(egui::Key::S, false, false, egui::Modifiers::NONE);
    h.frame(vec![]);
    assert!(!song.exists(), "no empty shell made at its name");
    assert!(h.app.status_line.contains("is gone") && h.app.status_line.contains("Save As"), "{}", h.app.status_line);
    assert_eq!(rawdawg_project::load_project_dir(&aside).unwrap().name, "Song", "the moved project untouched");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn opening_a_project_an_interrupted_replace_left_missing_says_where_its_copies_are() {
    // a crash between a replace's renames: the project's name is empty, both copies beside it
    let music = save_as_fixture("missing-open");
    let song = music.join("Old.rawdawg");
    let mut h = Harness::new(None);
    h.app.prefs.remember_project(song.clone());
    let aside = music.join(".rawdawg-tx-999999999-1000-0123abcd.replaced");
    std::fs::rename(&song, &aside).unwrap();
    let copy = music.join(".rawdawg-tx-999999999-1000-0123abcd.saving");
    rawdawg_project::save_project_dir(&copy, &rawdawg_project::Project::new_default("Old, newer", serde_json::json!({}))).unwrap();
    let listed = |h: &mut Harness| {
        h.frame(vec![]);
        let texts = h.drawn_texts();
        h.node("Left over from an interrupted Save As").is_some() && [&aside, &copy].iter().all(|d| texts.iter().any(|t| t.contains(&d.display().to_string())))
    };
    // File › Open › Recent: the open fails, and says where the copies are
    let open = super::open_window::viewport_id();
    h.app.show_open_window();
    h.settle_open();
    h.window_double_click(open, "Old");
    h.settle_open();
    assert!(h.app.status_line.starts_with("Could not open"), "{}", h.app.status_line);
    // the Open window gives way to the notice (a window of the main window, behind it otherwise)
    assert!(h.app.files.dialog.is_none() && h.window(open).is_none(), "the Open window closed for the notice");
    assert!(listed(&mut h), "the notice lists both copies");
    assert!(aside.is_dir() && copy.is_dir() && !song.exists(), "nothing moved");
    // with that notice not answered yet, another choice that fails is said in the Open window,
    // which stays for correcting it: the notice was there before and is not news
    h.app.show_open_window();
    h.settle_open();
    type_and_enter(&mut h, open, "Nothing here");
    h.settle_open();
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open), "the window stays");
    assert!(h.window_texts(open).iter().any(|t| t.starts_with("Could not open")), "{:?}", h.window_texts(open));
    assert_eq!(h.app.files.open.text, "Nothing here");
    h.window_close(open);
    assert!(listed(&mut h), "the notice is still there");
    drop(h);
    // started on it, also on its manifest or marker file
    for start in [song.clone(), song.join("project.json"), song.join("project.rawdawg")] {
        let mut h = Harness::new(Some(start.to_str().unwrap()));
        assert!(h.app.status_line.starts_with("Could not open"), "{}", h.app.status_line);
        assert!(listed(&mut h), "started on {}", start.display());
    }
    assert!(aside.is_dir() && copy.is_dir() && !song.exists());
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_save_as_holds_every_other_save_and_project_switch_until_its_old_project_is_in_the_trash() {
    let music = save_as_fixture("one-operation");
    let id = super::save_as::viewport_id();
    let closes = |h: &mut Harness| h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::Close);
    let held_back = |h: &mut Harness| h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose);
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    h.settle_trash();
    // a replace whose trash step is held: the whole Save As is still running
    h.trash.hold.store(true, std::sync::atomic::Ordering::SeqCst);
    open_save_as_from_the_menu(&mut h);
    h.window_click(id, "Old.rawdawg");
    h.window_click(id, "Save");
    h.window_click_no_wait(id, "Replace");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::time::Instant::now() < until && !h.trash.waiting.load(std::sync::atomic::Ordering::SeqCst) {
        h.frame(vec![]);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(h.trash.waiting.load(std::sync::atomic::Ordering::SeqCst), "the save reached its trash step");
    assert!(h.app.files.save_job.is_some(), "and is still one running operation");
    // meanwhile: no other save, no project switch, no edit
    let current = music.join("Current.rawdawg");
    h.app.save_project_checked();
    assert!(h.app.status_line.contains("wait until the save is done"), "{}", h.app.status_line);
    h.app.request_open(music.join("Old.rawdawg"));
    h.app.new_project();
    h.app.show_open_window();
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "File › Open… does not start meanwhile");
    assert_eq!(h.app.project_path.as_deref(), Some(current.as_path()), "no project switch");
    assert!(h.app.history.is_held(), "the project is held");
    // closing waits for it, then closes
    h.close_main_window();
    assert!(held_back(&mut h) && h.app.files.close_after_save);
    h.trash.hold.store(false, std::sync::atomic::Ordering::SeqCst);
    h.settle_trash();
    assert!(h.app.status_line.contains("is in the"), "{}", h.app.status_line);
    assert_eq!(h.app.project_path.as_deref(), Some(music.join("Old.rawdawg").as_path()));
    assert!(closes(&mut h), "closed once the whole Save As was done");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_refused_trash_keeps_rawdawg_open_to_say_where_the_old_project_is() {
    let music = save_as_fixture("refused-trash-close");
    let id = super::save_as::viewport_id();
    let closes = |h: &mut Harness| h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::Close);
    let held_back = |h: &mut Harness| h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose);
    // (an old project the trash refused is kept beside it under a visible name)
    let kept = || -> Vec<PathBuf> { std::fs::read_dir(&music).unwrap().flatten().map(|e| e.path()).filter(|p| p.to_string_lossy().contains(" (replaced")).collect() };
    // "Save and close" on a never-saved project onto Old.rawdawg, the trash refusing
    let mut h = Harness::new(None);
    h.app.prefs.last_save_folder = Some(music.clone());
    add_note(&mut h, 0);
    h.trash.refuse.store(true, std::sync::atomic::Ordering::Relaxed);
    h.close_main_window();
    click(&mut h, "Save and close");
    h.settle_save_as();
    h.window_click(id, "Old.rawdawg");
    h.window_click(id, "Save");
    h.window_click(id, "Replace");
    h.settle_trash();
    h.frame(vec![]);
    assert!(!closes(&mut h) && !h.app.files.closing, "saved, but not closed");
    let old = kept();
    assert_eq!(old.len(), 1);
    assert!(h.app.status_line.contains(&old[0].display().to_string()), "it says where: {}", h.app.status_line);
    assert_eq!(old[0], music.join("Old (replaced).rawdawg"), "under a name the user can find");
    // the refusal ready when a close comes, in the same frame: said, not closed
    rawdawg_project::save_project_dir(&music.join("Other.rawdawg"), &rawdawg_project::Project::new_default("Other", serde_json::json!({}))).unwrap();
    h.trash.hold.store(true, std::sync::atomic::Ordering::SeqCst);
    open_save_as_from_the_menu(&mut h);
    h.window_click(id, "Other.rawdawg");
    h.window_click(id, "Save");
    h.window_click_no_wait(id, "Replace");
    while !h.trash.waiting.load(std::sync::atomic::Ordering::SeqCst) {
        h.frame(vec![]);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let calls = h.trash.calls.load(std::sync::atomic::Ordering::SeqCst);
    h.trash.hold.store(false, std::sync::atomic::Ordering::SeqCst);
    while h.trash.calls.load(std::sync::atomic::Ordering::SeqCst) == calls {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    // (the worker sends right after its trash call and a look for leftovers)
    wait_for_the_save_worker_to_end(&h);
    let _ = h.take_commands(egui::ViewportId::ROOT);
    h.close_main_window();
    assert!(held_back(&mut h), "the close in the frame that brought the refusal is held back");
    assert!(h.app.files.save_job.is_none());
    assert!(kept().iter().any(|o| h.app.status_line.contains(&o.display().to_string())), "{}", h.app.status_line);
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn startup_locks_a_project_before_it_reads_it() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-startup-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let song = root.join("Song.rawdawg");
    rawdawg_project::save_project_dir(&song, &rawdawg_project::Project::new_default("Song", serde_json::json!({}))).unwrap();
    // what it reads is read under the lock it holds (no other rawDAWg can replace the project
    // between the two), also when started on its manifest
    for start in [song.clone(), song.join("project.json")] {
        let locked_when_read = std::cell::Cell::new(false);
        let opened = super::open_at_start(&start, &|| locked_when_read.set(rawdawg_project::lock::ProjectLock::read(&song).is_some()));
        assert!(locked_when_read.get(), "locked before it is read ({})", start.display());
        assert_eq!(opened.project.name, "Song");
        assert_eq!(opened.dir.as_deref(), Some(song.as_path()));
        assert!(matches!(opened.lock, Some(Ok(_))));
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_replace_that_kept_both_projects_is_said_before_rawdawg_closes() {
    // a clean project replaces Old.rawdawg; the replace fails halfway and cannot be undone, so
    // both projects are kept (the worker's answer is played here, with the folders it leaves)
    let music = save_as_fixture("both-kept-close");
    let id = super::save_as::viewport_id();
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    h.settle_trash();
    assert!(!h.app.history.is_dirty());
    let aside = music.join(".rawdawg-tx-1-1000-0123abcd.replaced");
    let copy = music.join(".rawdawg-tx-1-1000-0123abcd.saving");
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Arc::new(std::sync::Mutex::new(gate));
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (a, c, d) = (aside.clone(), copy.clone(), done.clone());
    h.app.files.save_runner = super::project_files::SaveRunner(std::sync::Arc::new(move |_src, dst, snapshot, check, _trash| {
        let _ = gate.lock().unwrap().recv();
        drop(check);
        std::fs::rename(&dst, &a).unwrap();
        rawdawg_project::save_project_dir(&c, &snapshot).unwrap();
        let why = format!(
            "the new project could not be moved in; the old project could not be moved back. Both projects are kept: the old one in {}, the new one in {}",
            a.display(),
            c.display()
        );
        let leftovers = rawdawg_project::replace::leftovers(dst.parent().unwrap());
        d.store(true, std::sync::atomic::Ordering::SeqCst);
        super::project_files::SaveOutcome { result: Err(rawdawg_project::PersistError::BothKept(why)), leftovers }
    }));
    open_save_as_from_the_menu(&mut h);
    h.window_click(id, "Old.rawdawg");
    h.window_click(id, "Save");
    h.window_click_no_wait(id, "Replace");
    release.send(()).unwrap();
    while !done.load(std::sync::atomic::Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    wait_for_the_save_worker_to_end(&h);
    let _ = h.take_commands(egui::ViewportId::ROOT);
    // the close comes in the very frame that brings that answer: held back, and both are named
    h.close_main_window();
    assert!(h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose), "not closed");
    assert!(h.app.files.save_job.is_none());
    let error = h.app.files.error.clone().unwrap_or_default();
    assert!(error.contains(&aside.display().to_string()) && error.contains(&copy.display().to_string()), "{error}");
    let mut listed: Vec<PathBuf> = h.app.files.leftovers.iter().map(|l| l.path.clone()).collect();
    listed.sort();
    assert_eq!(listed, vec![aside, copy], "and the notice lists both");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

/// Every file under `dir`.
fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[test]
fn project_switches_wait_while_a_take_is_recorded() {
    let music = save_as_fixture("switch-recording");
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    let current = music.join("Current.rawdawg");
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    let tempo = h.app.project.tempo_map().unwrap();
    h.app.record.take = Some(rawdawg_audio_engine::record::Take::new(pid, cid, 3840, 0, false, tempo, h.app.project.sample_rate_hz, 0.0));
    h.app.request_open(music.join("Old.rawdawg"));
    assert!(h.app.status_line.starts_with("Recording… stop recording first"), "{}", h.app.status_line);
    assert!(!h.app.open_project_checked(music.join("Old.rawdawg")));
    h.app.new_project();
    assert_eq!(h.app.project_path.as_deref(), Some(current.as_path()), "still the project being recorded into");
    h.app.record.take = None;
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

/// Wait, without running a frame, until the Save As worker thread has ended, so the next frame is
/// the one that hears from it. A fixed pause is not enough on a busy machine: a worker that stops
/// unexpectedly ends only after its panic message (with a backtrace, as CI prints) is written.
fn wait_for_the_save_worker_to_end(h: &Harness) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !h.app.files.save_job.as_ref().is_some_and(|job| job.worker_ended()) {
        assert!(std::time::Instant::now() < deadline, "the save worker never ended");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[test]
fn a_save_worker_that_stops_unexpectedly_says_where_its_folders_are_before_closing() {
    let music = save_as_fixture("worker-panic");
    let id = super::save_as::viewport_id();
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    h.settle_trash();
    let left = music.join(".rawdawg-tx-1-1000-0123abcd.replaced");
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Arc::new(std::sync::Mutex::new(gate));
    let (l, done) = (left.clone(), std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let d = done.clone();
    h.app.files.save_runner = super::project_files::SaveRunner(std::sync::Arc::new(move |_src, _dst, snapshot, _check, _trash| {
        let _ = gate.lock().unwrap().recv();
        // it got as far as moving the old project aside, then failed in a way that unwinds
        rawdawg_project::save_project_dir(&l, &snapshot).unwrap();
        d.store(true, std::sync::atomic::Ordering::SeqCst);
        panic!("a save worker that stops unexpectedly (test)")
    }));
    open_save_as_from_the_menu(&mut h);
    h.app.files.save_as.name = "Copy".into();
    h.settle_workers();
    h.window_click_no_wait(id, "Save");
    release.send(()).unwrap();
    while !done.load(std::sync::atomic::Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    wait_for_the_save_worker_to_end(&h);
    let _ = h.take_commands(egui::ViewportId::ROOT);
    h.close_main_window();
    assert!(h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose), "said before closing");
    assert!(h.app.files.save_job.is_none());
    assert_eq!(h.app.files.leftovers.iter().map(|l| l.path.clone()).collect::<Vec<_>>(), vec![left], "the folder it left is listed");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn stay_read_only_puts_the_notice_away_and_project_windows_close_with_their_project() {
    let music = save_as_fixture("read-only-notice");
    let song = music.join("Old.rawdawg");
    foreign_lock(&song);
    let mut h = Harness::new(None);
    assert!(h.app.open_project_checked(song.clone()));
    h.frame(vec![]);
    assert!(h.node("Project is open elsewhere").is_some());
    click(&mut h, "Stay read-only");
    h.frame(vec![]);
    assert!(h.node("Project is open elsewhere").is_none(), "put away");
    assert!(h.app.files.read_only.is_some(), "still read-only");
    // a Rename or Relink window of this project does not act on the next one
    h.app.files.rename = Some("typed for Old".into());
    h.app.new_project();
    assert!(h.app.files.rename.is_none() && h.app.files.relink.is_none());
    // reopening a project whose lock another rawDAWg took over: taken anew (read-only here), and
    // that one's autosaves are not offered as a crash
    std::fs::remove_file(lock_file(&song)).unwrap();
    assert!(h.app.open_project_checked(song.clone()));
    assert!(h.app.files.read_only.is_none() && locked(&song));
    foreign_lock(&song);
    assert!(h.app.open_project_checked(song.clone()));
    assert!(h.app.files.read_only.is_some(), "not taken for this window's own lock");
    assert!(h.app.files.recovery.is_empty());
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[cfg(unix)]
#[test]
fn save_as_rescues_the_edits_of_a_project_opened_through_a_link_whose_folder_went_away() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-dangling-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let song = root.join("Song.rawdawg");
    rawdawg_project::save_project_dir(&song, &rawdawg_project::Project::new_default("Song", serde_json::json!({}))).unwrap();
    let alias = root.join("Alias.rawdawg");
    std::os::unix::fs::symlink(&song, &alias).unwrap();
    let mut h = Harness::new(None);
    assert!(h.app.open_project_checked(alias.clone()));
    add_note(&mut h, 0);
    let notes = h.app.project.patterns[0].lanes[0].notes.len();
    // the folder behind the open path is moved away while the project is open
    std::fs::rename(&song, root.join("Moved.rawdawg")).unwrap();
    // Save As to a fresh folder keeps the edits (as the user guide says to do)
    h.app.save_project_as(root.join("Rescued"));
    let rescued = root.join("Rescued.rawdawg");
    assert_eq!(h.app.project_path.as_deref(), Some(rescued.as_path()), "{}", h.app.status_line);
    let saved = rawdawg_project::load_project_dir(&rescued).unwrap();
    assert_eq!(saved.patterns[0].lanes[0].notes.len(), notes, "the edits are in the rescued project");
    assert!(!h.app.history.is_dirty());
    let _ = std::fs::remove_dir_all(&root);
}

// ---- File › Open in a window of its own (ADR 0013)

/// File › Open… from the main window's menu.
fn open_window_from_the_menu(h: &mut Harness) {
    h.frame(vec![]);
    let file = h.node("File").expect("File menu");
    h.click_at(file.center(), egui::PointerButton::Primary);
    let item = h.node("Open…").expect("Open… in the File menu");
    h.click_at(item.center(), egui::PointerButton::Primary);
    h.settle_open();
}

/// The Open window, shown and settled, then `how` (a choice in it), settled again.
fn choose_in_open_window(h: &mut Harness, how: impl FnOnce(&mut Harness, egui::ViewportId)) {
    let open = super::open_window::viewport_id();
    h.app.show_open_window();
    h.settle_open();
    how(h, open);
    h.settle_open();
}

/// Type into the Open window's field (it has the keyboard when the window opens) and press Enter.
fn type_and_enter(h: &mut Harness, open: egui::ViewportId, text: &str) {
    h.window_type(open, text);
    h.window_key(open, egui::Key::Enter, egui::Modifiers::NONE);
}

/// A press and release at `at` in an OS window, at once: no pause before it, as the later
/// clicks of a double click come.
fn fast_click(h: &mut Harness, id: egui::ViewportId, at: egui::Pos2) {
    for e in [
        egui::Event::PointerMoved(at),
        egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
        egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
    ] {
        h.in_window_now(id, vec![e]);
    }
}

/// Give a widget of an OS window the keyboard, as a screen reader (or Tab) does.
fn focus_in_window(h: &mut Harness, id: egui::ViewportId, label: &str) {
    let node = h.window_node_id(id, label).unwrap_or_else(|| panic!("{label:?} not drawn"));
    h.in_window(
        id,
        vec![egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Focus,
            target_node: node,
            target_tree: egui::accesskit::TreeId::ROOT,
            data: None,
        })],
    );
    assert_eq!(h.window_focus(id).as_deref(), Some(label));
}

/// What an OS window draws now, without waiting for its worker threads (one held by the test).
fn window_texts_now(h: &mut Harness, id: egui::ViewportId) -> Vec<String> {
    h.ctx.enable_accesskit();
    h.frame(vec![]);
    let nodes = h.windows.borrow().nodes.get(&id).cloned().unwrap_or_default();
    nodes.iter().flat_map(|n| n.label().into_iter().chain(n.value()).map(str::to_owned).collect::<Vec<_>>()).collect()
}

/// Every file and folder under `root` with its size and modification time. Each entry's own
/// metadata, not the listing's: on Windows (NTFS) the times a folder listing reports are copies
/// in the parent folder's index, brought up to date lazily, so a read of a folder written to
/// earlier can change them in a later listing although nothing was written.
fn tree_snapshot(root: &std::path::Path) -> Vec<(PathBuf, u64, Option<std::time::SystemTime>)> {
    let mut out = Vec::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let meta = std::fs::symlink_metadata(e.path()).unwrap();
            out.push((e.path(), if meta.is_dir() { 0 } else { meta.len() }, meta.modified().ok()));
            if meta.is_dir() {
                todo.push(e.path());
            }
        }
    }
    out.sort();
    out
}

#[test]
fn open_window_is_a_window_of_its_own_and_starts_where_the_projects_are() {
    let music = save_as_fixture("open-start");
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    // nothing known yet: the documents folder
    open_window_from_the_menu(&mut h);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open));
    let (builder, class) = h.window(open).expect("Open drew its own window");
    assert!(class == egui::ViewportClass::Immediate);
    assert_eq!(builder.title.as_deref(), Some("Open project"));
    assert_eq!(builder.inner_size, Some(super::file_window::SIZE));
    assert_eq!(builder.min_inner_size, Some(egui::vec2(520.0, 340.0)));
    assert_eq!((builder.taskbar, builder.window_type), (Some(false), Some(egui::X11WindowType::Dialog)));
    assert_eq!(builder.position, Some(MAIN_WINDOW_AT + egui::vec2(W, H) / 2.0 - super::file_window::SIZE / 2.0));
    assert_eq!(builder.window_level, Some(egui::WindowLevel::AlwaysOnTop));
    assert!(h.windows.borrow().commands.get(&open).is_some_and(|c| c.contains(&egui::ViewportCommand::SetTheme(egui::SystemTheme::Dark))), "its title bar is asked to be dark");
    assert_eq!(h.app.files.open.browser.dir, super::file_browser::documents_folder());
    assert!(h.app.files.open.text.is_empty() && h.app.files.open.browser.selected.is_none(), "nothing chosen yet");
    h.window_type(open, "typed");
    assert_eq!(h.app.files.open.text, "typed", "the field has the keyboard when the window opens");
    h.other_app_takes_focus();
    assert_eq!(h.window(open).unwrap().0.window_level, Some(egui::WindowLevel::Normal), "an ordinary window while another app is used");
    h.window_key(open, egui::Key::Escape, egui::Modifiers::NONE);
    // the folder of the last Save As
    h.app.prefs.last_save_folder = Some(music.join("Drafts"));
    open_window_from_the_menu(&mut h);
    assert_eq!(h.app.files.open.browser.dir, music.join("Drafts"));
    h.window_key(open, egui::Key::Escape, egui::Modifiers::NONE);
    // rather the folder of the most recent project
    h.app.prefs.recent_projects = vec![music.join("Old.rawdawg")];
    open_window_from_the_menu(&mut h);
    assert_eq!(h.app.files.open.browser.dir, music);
    h.window_key(open, egui::Key::Escape, egui::Modifiers::NONE);
    // a remembered folder that is gone: the documents folder instead
    h.app.prefs.recent_projects = vec![music.join("gone").join("Lost.rawdawg")];
    open_window_from_the_menu(&mut h);
    assert_eq!(h.app.files.open.browser.dir, super::file_browser::documents_folder());
    h.window_key(open, egui::Key::Escape, egui::Modifiers::NONE);
    // a project that is open: its folder, whatever is remembered
    std::fs::create_dir_all(music.join("Mixes")).unwrap();
    let deep = saved_song(&music.join("Mixes"), "Deep", 1, 3);
    assert_eq!(h.app.request_open(deep.clone()), super::project_files::OpenRequest::Opened);
    h.app.prefs.recent_projects = vec![music.join("Old.rawdawg")];
    open_window_from_the_menu(&mut h);
    assert_eq!(h.app.files.open.browser.dir, music.join("Mixes"));
    h.window_key(open, egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none());
    // the screenshot preset opens the same window
    let mut preset = Harness::with_preset(None, Some("open-dialog"));
    preset.settle_open();
    assert!(preset.app.files.dialog == Some(super::project_files::FileDialog::Open) && preset.window(open).is_some());
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn open_window_browses_folders_lists_files_without_taking_them_and_writes_nothing() {
    let music = save_as_fixture("open-browse");
    let root = music.parent().unwrap().to_path_buf();
    let song = saved_song(&music, "Song", 2, 3);
    saved_song(&music.join("Drafts"), "Sketch", 1, 3);
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    assert_eq!(h.app.request_open(song.clone()), super::project_files::OpenRequest::Opened);
    let before = tree_snapshot(&root);
    open_window_from_the_menu(&mut h);
    let texts = h.window_texts(open);
    for shown in ["Drafts", "Old.rawdawg", "Song.rawdawg", "notes.txt", "Project:", "Open", "Cancel", "Up", "Refresh", "Show hidden"] {
        assert!(texts.iter().any(|t| t == shown), "{shown:?} not drawn: {texts:?}");
    }
    assert!(!texts.iter().any(|t| t == ".hidden-stuff" || t == "New folder"), "{texts:?}");
    // while the field has the keyboard, the arrow keys stay in it
    h.window_key(open, egui::Key::ArrowDown, egui::Modifiers::NONE);
    assert!(h.app.files.open.browser.selected.is_none(), "the list did not take the key");
    h.window_click(open, "Show hidden");
    assert!(h.window_texts(open).iter().any(|t| t == ".hidden-stuff"));
    // a file is listed and takes no click
    h.window_double_click(open, "notes.txt");
    h.settle_open();
    assert!(h.app.files.open.browser.selected.is_none() && h.app.files.open.text.is_empty() && h.app.files.dialog.is_some());
    // a folder: a click selects it (and names nothing), a double click goes into it
    h.window_click(open, "Drafts");
    assert_eq!(h.app.files.open.browser.selected.as_deref(), Some(music.join("Drafts").as_path()));
    assert!(h.app.files.open.text.is_empty(), "a folder is not a project to open");
    h.window_double_click(open, "Drafts");
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, music.join("Drafts"));
    assert!(h.window_texts(open).iter().any(|t| t == "Sketch.rawdawg"));
    h.window_click(open, "Up");
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, music);
    // the path above the list
    h.window_click(open, &root.file_name().unwrap().to_string_lossy());
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, root);
    h.window_double_click(open, "Music");
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, music);
    // the keys, now that the field has let go of the keyboard: Down, Enter into a folder, Backspace up
    h.window_key(open, egui::Key::ArrowDown, egui::Modifiers::NONE);
    assert_eq!(h.app.files.open.browser.selected.as_deref(), Some(music.join(".hidden-stuff").as_path()));
    h.window_key(open, egui::Key::ArrowDown, egui::Modifiers::NONE);
    assert_eq!(h.app.files.open.browser.selected.as_deref(), Some(music.join("Drafts").as_path()));
    h.window_key(open, egui::Key::Enter, egui::Modifiers::NONE);
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, music.join("Drafts"), "Enter on a folder goes into it");
    h.window_key(open, egui::Key::Backspace, egui::Modifiers::NONE);
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, music);
    // Enter with nothing typed and nothing chosen does nothing
    h.window_key(open, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(!h.app.files.open.busy() && h.app.files.dialog.is_some() && h.app.files.error.is_none());
    h.window_click(open, "Refresh");
    h.settle_open();
    h.window_click(open, "Cancel");
    assert!(h.app.files.dialog.is_none());
    assert_eq!(h.app.project_path.as_deref(), Some(song.as_path()));
    // looking around wrote nothing: no folder, no file, no change
    assert_eq!(tree_snapshot(&root), before);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_window_opens_a_project_by_double_click_button_enter_name_or_path() {
    let music = save_as_fixture("open-ways");
    let song = saved_song(&music, "Song", 2, 3);
    let other = saved_song(&music, "Other", 1, 3);
    let deep = saved_song(&music.join("Mixes"), "Deep", 3, 3);
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.prefs.recent_projects = vec![music.join("Old.rawdawg")];
    let opened = |h: &mut Harness, dir: &std::path::Path, how: &str| {
        assert_eq!(h.app.project_path.as_deref(), Some(dir), "{how}: {:?}", h.app.files.error);
        assert!(h.app.files.dialog.is_none() && h.window(open).is_none(), "{how}: the window closed");
        assert!(locked(dir), "{how}: opened with its lock");
        assert_eq!(h.app.prefs.recent_projects.first().map(PathBuf::as_path), Some(dir), "{how}: remembered");
        assert!(!h.app.history.is_dirty());
    };
    choose_in_open_window(&mut h, |h, open| h.window_double_click(open, "Song.rawdawg"));
    opened(&mut h, &song, "a double click");
    assert_eq!(note_count(&h), 2);
    choose_in_open_window(&mut h, |h, open| {
        h.window_click(open, "Other.rawdawg");
        assert_eq!(h.app.files.open.text, "Other.rawdawg", "a click on a project names it");
        assert!(h.window_texts(open).iter().any(|t| *t == format!("Opens {}", other.display())));
        assert_eq!(h.app.project_path.as_deref(), Some(song.as_path()), "a click alone opens nothing");
        h.window_click(open, "Open");
    });
    opened(&mut h, &other, "Open");
    assert!(!locked(&song), "the project left is let go");
    choose_in_open_window(&mut h, |h, open| {
        h.window_click(open, "Song.rawdawg");
        h.window_key(open, egui::Key::Enter, egui::Modifiers::NONE);
    });
    opened(&mut h, &song, "Enter in the list");
    choose_in_open_window(&mut h, |h, open| type_and_enter(h, open, "Other"));
    opened(&mut h, &other, "its name");
    choose_in_open_window(&mut h, |h, open| type_and_enter(h, open, "Song.rawdawg"));
    opened(&mut h, &song, "its folder's name");
    choose_in_open_window(&mut h, |h, open| type_and_enter(h, open, "Mixes/Deep"));
    opened(&mut h, &deep, "a relative path");
    // (the window starts in Mixes now)
    choose_in_open_window(&mut h, |h, open| type_and_enter(h, open, "../Song"));
    opened(&mut h, &song, "a path through the folder above");
    choose_in_open_window(&mut h, |h, open| type_and_enter(h, open, &other.display().to_string()));
    opened(&mut h, &other, "an absolute path");
    choose_in_open_window(&mut h, |h, open| type_and_enter(h, open, "Song.rawdawg/project.json"));
    opened(&mut h, &song, "its project.json");
    assert!(other.join("project.rawdawg").is_file(), "the marker a save writes");
    choose_in_open_window(&mut h, |h, open| type_and_enter(h, open, "Other.rawdawg/project.rawdawg"));
    opened(&mut h, &other, "its marker file");
    // a folder typed is a place to go: nothing opens, the field is free for the next name
    choose_in_open_window(&mut h, |h, open| type_and_enter(h, open, "Mixes"));
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open));
    assert_eq!(h.app.files.open.browser.dir, music.join("Mixes"));
    assert!(h.app.files.open.text.is_empty() && h.app.files.error.is_none());
    assert_eq!(h.app.project_path.as_deref(), Some(other.as_path()));
    type_and_enter(&mut h, open, "Deep");
    h.settle_open();
    opened(&mut h, &deep, "a name in the folder gone to");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn open_window_hands_a_held_or_crashed_project_to_the_notices_of_the_main_window() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-notices-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 3);
    let held = saved_song(&root, "Held", 1, 3);
    foreign_lock(&held);
    let crashed = saved_song(&root, "Crashed", 1, 3);
    crash_autosave(&crashed, 2);
    let mut h = Harness::new(None);
    h.app.prefs.recent_projects = vec![a.clone()];
    choose_in_open_window(&mut h, |h, open| h.window_double_click(open, "Held.rawdawg"));
    assert_eq!(h.app.project_path.as_deref(), Some(held.as_path()));
    assert!(h.app.files.read_only.is_some() && h.app.files.lock.is_none(), "read-only: another rawDAWg holds it");
    assert!(h.node("Project is open elsewhere").is_some(), "the notice, in the main window");
    click(&mut h, "Stay read-only");
    choose_in_open_window(&mut h, |h, open| h.window_double_click(open, "Crashed.rawdawg"));
    assert_eq!(h.app.project_path.as_deref(), Some(crashed.as_path()));
    assert!(!h.app.files.recovery.is_empty());
    assert!(h.node("Recover unsaved changes?").is_some(), "the recovery offer, in the main window");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_window_closes_without_opening_by_escape_its_close_button_cancel_and_from_the_main_window() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 3);
    saved_song(&root, "B", 2, 3);
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    let session = h.app.session;
    let closed = |h: &mut Harness, how: &str| {
        h.frame(vec![]);
        assert!(h.app.files.dialog.is_none() && h.window(open).is_none(), "{how}");
        assert_eq!((h.app.project_path.as_deref(), h.app.session), (Some(a.as_path()), session), "{how}: nothing opened");
        assert!(locked(&a) && !h.drawn_texts().iter().any(|t| t == "Choose a project in the Open window."), "{how}");
    };
    // (each time with a project chosen, so that only the way out decides)
    let choose = |h: &mut Harness| {
        open_window_from_the_menu(h);
        h.window_click(open, "B.rawdawg");
        assert_eq!(h.app.files.open.text, "B.rawdawg");
    };
    choose(&mut h);
    h.window_key(open, egui::Key::Escape, egui::Modifiers::NONE);
    closed(&mut h, "Escape");
    choose(&mut h);
    h.window_close(open);
    closed(&mut h, "the window's close button");
    choose(&mut h);
    h.window_click(open, "Cancel");
    closed(&mut h, "Cancel");
    choose(&mut h);
    assert!(h.drawn_texts().iter().any(|t| t == "Choose a project in the Open window."));
    click(&mut h, "Cancel Open");
    closed(&mut h, "Cancel Open in the main window");
    choose(&mut h);
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    closed(&mut h, "Escape in the main window");
    // the next time it starts with nothing chosen
    open_window_from_the_menu(&mut h);
    assert!(h.app.files.open.text.is_empty() && h.app.files.open.browser.selected.is_none());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn enter_in_a_file_windows_field_is_the_fields_alone_also_with_a_folder_selected() {
    let music = save_as_fixture("field-enter");
    let song = saved_song(&music, "Song", 2, 3);
    let mut h = Harness::new(None);
    h.app.prefs.recent_projects = vec![music.join("Old.rawdawg")];
    // Open: a folder selected in the list, then a name typed in the field and Enter: the name
    // opens (the field gives the keyboard up on Enter, and the list must not take that Enter
    // for the selected folder)
    let open = super::open_window::viewport_id();
    h.app.show_open_window();
    h.settle_open();
    h.window_click(open, "Drafts");
    assert_eq!(h.app.files.open.browser.selected.as_deref(), Some(music.join("Drafts").as_path()));
    let field = h.window_node(open, "Project:").expect("the field's label").right_center() + egui::vec2(80.0, 0.0);
    h.window_click_at(open, field, 1);
    type_and_enter(&mut h, open, "Song");
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, music, "the list went nowhere");
    assert_eq!(h.app.project_path.as_deref(), Some(song.as_path()), "{:?}", h.app.files.error);
    // Save As: the same Enter saves in the folder shown, and the list stays in it
    let save_as = super::save_as::viewport_id();
    h.app.open_save_as();
    h.settle_save_as();
    h.window_click(save_as, "Drafts");
    assert_eq!(h.app.files.save_as.browser.selected.as_deref(), Some(music.join("Drafts").as_path()));
    let field = h.window_node(save_as, "Name:").expect("the field's label").right_center() + egui::vec2(80.0, 0.0);
    h.window_click_at(save_as, field, 1);
    h.window_key(save_as, egui::Key::A, egui::Modifiers::COMMAND);
    h.window_type(save_as, "Copy");
    h.window_key(save_as, egui::Key::Enter, egui::Modifiers::NONE);
    assert_eq!(h.app.files.save_as.browser.dir, music, "the list went nowhere");
    assert!(music.join("Copy.rawdawg/project.json").is_file(), "{:?}", h.app.files.error);
    assert!(h.app.files.dialog.is_none());
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_listed_or_recent_project_is_opened_by_its_own_path_and_says_so_when_it_is_none_any_more() {
    let music = save_as_fixture("open-rows");
    // (a name the field's reading of typed text would change: it trims)
    let spaced = saved_song(&music, " Spaced", 1, 3);
    let other = saved_song(&music, " Other one", 2, 3);
    let emptied = saved_song(&music, "Emptied", 1, 3);
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.prefs.recent_projects = vec![other.clone()];
    choose_in_open_window(&mut h, |h, open| {
        h.window_click(open, " Spaced.rawdawg");
        h.window_click(open, "Open");
    });
    assert_eq!(h.app.project_path.as_deref(), Some(spaced.as_path()), "the row's own folder: {:?}", h.app.files.error);
    choose_in_open_window(&mut h, |h, open| h.window_double_click(open, " Other one"));
    assert_eq!(h.app.project_path.as_deref(), Some(other.as_path()), "the recent project's own folder: {:?}", h.app.files.error);
    // (a name Windows does not allow) a recent project whose path, read as typed text, would
    // lose its last blank
    #[cfg(unix)]
    {
        let trailing = music.join("Elsewhere").join("Trailing.rawdawg ");
        std::fs::create_dir_all(music.join("Elsewhere")).unwrap();
        std::fs::rename(saved_song(&music, "Trailing", 3, 3), &trailing).unwrap();
        h.app.prefs.recent_projects = vec![trailing.clone()];
        choose_in_open_window(&mut h, |h, open| h.window_double_click(open, "Trailing.rawdawg "));
        assert_eq!(h.app.project_path.as_deref(), Some(trailing.as_path()), "{:?}", h.app.files.error);
        h.app.request_open(other.clone());
    }
    // a project that stopped being one after it was listed: the open says so, in the window;
    // its folder is not gone into as if a folder had been chosen
    h.app.show_open_window();
    h.settle_open();
    std::fs::remove_file(emptied.join("project.json")).unwrap();
    h.window_double_click(open, "Emptied.rawdawg");
    h.settle_open();
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open));
    assert_eq!(h.app.files.open.browser.dir, music, "not gone into");
    assert!(h.window_texts(open).iter().any(|t| t.starts_with("Could not open")), "{:?}", h.window_texts(open));
    assert_eq!(h.app.project_path.as_deref(), Some(other.as_path()), "the open project stays");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_held_enter_in_the_open_window_asks_about_unsaved_changes_once() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-held-enter-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 3);
    saved_song(&root, "B", 2, 3);
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    add_note(&mut h, 960);
    let lookups = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = lookups.clone();
    h.app.files.open.resolve = std::sync::Arc::new(move |dir: &std::path::Path, typed: &str| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        super::file_browser::resolve_open(dir, typed)
    });
    h.app.show_open_window();
    h.settle_open();
    h.window_type(open, "B");
    // Enter pressed and held: the question appears, Cancel has the keyboard, and the key's
    // repeats answer no at most; they do not ask again from the field
    let enter = |repeat| egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat, modifiers: egui::Modifiers::NONE };
    h.in_window(open, vec![enter(false)]);
    h.settle_open();
    assert!(h.app.files.open_prompt.is_some(), "asked: {:?}", h.app.files.error);
    for _ in 0..8 {
        h.in_window(open, vec![enter(true)]);
        h.settle_open();
    }
    assert_eq!(lookups.load(std::sync::atomic::Ordering::SeqCst), 1, "the held key asked again");
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()));
    assert!(h.app.history.is_dirty() && h.app.files.dialog.is_some(), "nothing opened, saved or thrown away");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_lookup_in_the_open_window_that_stops_without_answering_says_so() {
    let music = save_as_fixture("open-lookup-stops");
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.prefs.recent_projects = vec![music.join("Old.rawdawg")];
    h.app.files.open.resolve = std::sync::Arc::new(|_: &std::path::Path, _: &str| panic!("the lookup stops (a test: this panic is expected)"));
    h.app.show_open_window();
    h.settle_open();
    type_and_enter(&mut h, open, "Old");
    h.settle_open();
    assert!(!h.app.files.open.busy(), "nothing waits for it");
    assert!(h.window_texts(open).iter().any(|t| t == "The lookup stopped unexpectedly"), "{:?}", h.window_texts(open));
    assert!(h.app.project_path.is_none() && h.app.files.dialog.is_some());
    // and the window goes on: the same name, looked up properly, opens
    h.app.files.open.resolve = std::sync::Arc::new(super::file_browser::resolve_open);
    h.window_key(open, egui::Key::Enter, egui::Modifiers::NONE);
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(music.join("Old.rawdawg").as_path()), "{:?}", h.app.files.error);
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

/// A project's folder renamed to a name only its bytes tell apart (on Ubuntu a file name need
/// not be UTF-8: the two names below read the same on screen).
#[cfg(unix)]
fn song_named_by_bytes(parent: &std::path::Path, bytes: &[u8], notes: usize) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let made = saved_song(parent, &format!("tmp-{notes}"), notes, 3);
    let named = parent.join(std::ffi::OsStr::from_bytes(bytes));
    std::fs::rename(&made, &named).unwrap();
    named
}

/// (Ubuntu only: Windows file names are always readable text.)
#[cfg(unix)]
#[test]
fn a_recent_or_listed_project_opens_by_its_own_path_also_when_another_reads_the_same() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-same-text-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let older = song_named_by_bytes(&root, b"Mix\xfe.rawdawg", 1);
    let newer = song_named_by_bytes(&root, b"Mix\xff.rawdawg", 2);
    assert_eq!(older.display().to_string(), newer.display().to_string(), "the two read the same");
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    // the newer one first in the recent list, as after opening both
    h.app.prefs.recent_projects = vec![newer.clone(), older.clone()];
    let rows = |h: &mut Harness, text: &str| {
        let mut r: Vec<egui::Rect> = h.window_nodes(open).into_iter().filter(|(t, _)| t == text).map(|(_, r)| r).collect();
        r.sort_by(|a, b| a.top().total_cmp(&b.top()));
        r.dedup_by(|a, b| (a.top() - b.top()).abs() < 1.0);
        r
    };
    let shown = older.file_name().unwrap().to_string_lossy().into_owned();
    let stem = shown.trim_end_matches(".rawdawg").to_owned();
    // a double click on the older recent row opens the older project
    h.app.show_open_window();
    h.settle_open();
    let recent = rows(&mut h, &stem);
    assert_eq!(recent.len(), 2, "two recent rows that read the same");
    h.window_click_at(open, recent[1].center(), 2);
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(older.as_path()), "the row double-clicked: {:?}", h.app.files.error);
    // a click on it, then Open, also opens that one
    h.app.prefs.recent_projects = vec![newer.clone(), older.clone()];
    h.app.request_open(newer.clone());
    h.app.prefs.recent_projects = vec![newer.clone(), older.clone()];
    h.app.show_open_window();
    h.settle_open();
    let recent = rows(&mut h, &stem);
    h.window_click_at(open, recent[1].center(), 1);
    assert_eq!(h.app.files.open.text, older.display().to_string());
    h.window_click(open, "Open");
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(older.as_path()), "the row clicked, then Open: {:?}", h.app.files.error);
    // and in the list: the second of two rows that read the same, then Open
    h.app.request_open(newer.clone());
    h.app.show_open_window();
    h.settle_open();
    let listed = rows(&mut h, &shown);
    assert_eq!(listed.len(), 2, "two listed rows that read the same");
    let second = h.app.files.open.browser.visible().into_iter().filter(|e| e.name == shown).nth(1).unwrap().path;
    h.window_click_at(open, listed[1].center(), 1);
    h.window_click(open, "Open");
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(second.as_path()), "the listed row clicked: {:?}", h.app.files.error);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_project_the_window_named_is_let_go_when_the_field_is_edited_or_another_folder_shown() {
    let music = save_as_fixture("open-let-go");
    let a = saved_song(&music, "A", 1, 3);
    let b = saved_song(&music, "B", 2, 3);
    let deep = saved_song(&music.join("Drafts"), "B", 3, 3);
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    // B clicked, then the field edited to A: the typed name opens, not the row clicked before
    choose_in_open_window(&mut h, |h, open| {
        h.window_click(open, "B.rawdawg");
        h.window_click(open, "B.rawdawg");
        let field = h.window_node(open, "Project:").expect("the field's label").right_center() + egui::vec2(80.0, 0.0);
        h.window_click_at(open, field, 1);
        h.window_key(open, egui::Key::A, egui::Modifiers::COMMAND);
        type_and_enter(h, open, "A");
    });
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()), "the typed name: {:?}", h.app.files.error);
    // B clicked, then another folder shown (one with its own B): the name is one in that folder
    h.app.request_open(b.clone());
    choose_in_open_window(&mut h, |h, open| {
        h.window_click(open, "A.rawdawg");
        h.window_click(open, "B.rawdawg");
        assert_eq!(h.app.files.open.text, "B.rawdawg");
        h.window_double_click(open, "Drafts");
        h.settle_open();
        assert_eq!(h.app.files.open.text, "B.rawdawg", "the name stays in the field");
        h.window_click(open, "Open");
    });
    assert_eq!(h.app.project_path.as_deref(), Some(deep.as_path()), "the B of the folder shown: {:?}", h.app.files.error);
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

/// (Ubuntu: a link to a folder elsewhere; a project of the same name beside the link and beside
/// the link's target.)
#[cfg(unix)]
#[test]
fn a_typed_path_through_a_link_opens_the_project_the_system_finds_there() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-link-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (work, archive) = (root.join("work"), root.join("archive"));
    std::fs::create_dir_all(archive.join("set")).unwrap();
    let here = saved_song(&work, "Song", 1, 3);
    let there = saved_song(&archive, "Song", 3, 3);
    std::os::unix::fs::symlink(archive.join("set"), work.join("link")).unwrap();
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.request_open(here.clone());
    choose_in_open_window(&mut h, |h, open| type_and_enter(h, open, "link/../Song.rawdawg"));
    let opened = h.app.project_path.clone().expect("opened");
    assert_eq!(std::fs::canonicalize(&opened).unwrap(), std::fs::canonicalize(&there).unwrap(), "{}: {:?}", opened.display(), h.app.files.error);
    assert_eq!(note_count(&h), 3, "the project beside the link's target");
    // and `link/..` alone goes into the target's parent
    h.app.show_open_window();
    h.settle_open();
    type_and_enter(&mut h, open, &work.join("link").join("..").display().to_string());
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, std::fs::canonicalize(&archive).unwrap());
    let _ = std::fs::remove_dir_all(&root);
}

/// (Ubuntu: `Mix` a link that loops, a project `Mix.rawdawg` beside it.) Typing `Mix` says that
/// `Mix` cannot be looked up, and opens nothing: not the project beside it either.
#[cfg(unix)]
#[test]
fn a_typed_name_that_cannot_be_looked_up_opens_no_other_project() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-lookup-error-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let here = saved_song(&root, "Here", 1, 3);
    let mix = saved_song(&root, "Mix", 2, 3);
    std::os::unix::fs::symlink(root.join("Mix"), root.join("Mix")).unwrap();
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.request_open(here.clone());
    // with unsaved work: a lookup error is said before anything is asked
    add_note(&mut h, 960);
    let not_asked = |h: &mut Harness, why: &str| {
        assert!(h.app.files.open_prompt.is_none(), "{why}: not asked about the unsaved work");
        assert!(!h.window_texts(open).iter().any(|t| t.starts_with("Save “")), "{why}: no question drawn");
        assert!(h.app.history.is_dirty(), "{why}: the work still unsaved");
    };
    h.app.show_open_window();
    h.settle_open();
    type_and_enter(&mut h, open, "Mix");
    h.settle_open();
    not_asked(&mut h, "Mix");
    assert_eq!(h.app.project_path.as_deref(), Some(here.as_path()), "nothing opened");
    assert!(!locked(&mix), "not the project beside it");
    let error = h.app.files.error.clone().unwrap_or_default();
    assert!(error.contains("cannot be looked up") && error.contains("Mix"), "{error:?}");
    assert!(h.window_texts(open).contains(&error), "the window says why");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open), "and stays");
    // a folder whose project file cannot be looked up (a link that loops) is not taken for a
    // plain folder: typed, the window says why and keeps the text; listed, it is a project
    // that is not opened from the list (a double click does not go into it either)
    let odd = root.join("Odd.rawdawg");
    std::fs::create_dir_all(&odd).unwrap();
    std::os::unix::fs::symlink(odd.join("project.json"), odd.join("project.json")).unwrap();
    h.app.files.open.text.clear();
    type_and_enter(&mut h, open, "Odd.rawdawg");
    h.settle_open();
    let error = h.app.files.error.clone().unwrap_or_default();
    assert!(error.contains("cannot be looked up") && error.contains("project.json"), "{error:?}");
    assert_eq!((h.app.files.open.text.as_str(), h.app.files.open.browser.dir.as_path()), ("Odd.rawdawg", root.as_path()), "the text kept, not gone into");
    not_asked(&mut h, "Odd.rawdawg");
    // the same folder by its name without the suffix: the same error, also before any question
    h.app.files.open.text.clear();
    h.app.files.error = None;
    type_and_enter(&mut h, open, "Odd");
    h.settle_open();
    let error = h.app.files.error.clone().unwrap_or_default();
    assert!(error.contains("cannot be looked up") && error.contains("Odd.rawdawg") && error.contains("project.json"), "{error:?}");
    assert_eq!((h.app.files.open.text.as_str(), h.app.files.open.browser.dir.as_path()), ("Odd", root.as_path()), "the text kept, not gone into");
    not_asked(&mut h, "Odd");
    h.app.files.open.text.clear();
    h.app.files.error = None;
    h.window_click(open, "Refresh");
    h.settle_open();
    h.window_double_click(open, "Odd.rawdawg");
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, root, "not gone into from the list");
    let error = h.app.files.error.clone().unwrap_or_default();
    assert!(error.contains("is not opened from this list") && error.contains("could not be looked up"), "{error:?}");
    not_asked(&mut h, "listed Odd.rawdawg");
    assert_eq!(h.app.project_path.as_deref(), Some(here.as_path()), "nothing opened");
    let _ = std::fs::remove_dir_all(&root);
}

/// Put another project (a new id) at `dir`, the one there moved aside, as a Save As from
/// elsewhere or another program would.
fn replace_with_another_project(dir: &std::path::Path) {
    let aside = dir.with_extension("moved-away");
    std::fs::rename(dir, &aside).unwrap();
    let mut other = rawdawg_project::Project::new_default("Impostor", serde_json::to_value(rawdawg_synthesizer::Patch::default()).unwrap());
    other.revision = 9;
    rawdawg_project::save_project_dir(dir, &other).unwrap();
}

#[test]
fn a_listed_project_replaced_before_it_is_opened_is_refused_and_nothing_changes() {
    let music = save_as_fixture("open-replaced");
    let a = saved_song(&music, "A", 1, 3);
    let b = saved_song(&music, "B", 2, 3);
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    let session = h.app.session;
    let unchanged = |h: &mut Harness, notes: usize, what: &str| {
        assert_eq!((h.app.project_path.as_deref(), h.app.session, note_count(h)), (Some(a.as_path()), session, notes), "{what}");
        assert!(locked(&a) && h.app.files.lock.is_some() && h.app.files.read_only.is_none(), "{what}: A is still held");
        assert!(!locked(&b), "{what}: the replacement is not held");
        assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open), "{what}: the window stays");
        let texts = h.window_texts(open);
        assert!(texts.iter().any(|t| t.contains("another project is there now")), "{what}: {texts:?}");
    };
    // listed, then replaced, then double-clicked (the list is as it was read)
    h.app.show_open_window();
    h.settle_open();
    replace_with_another_project(&b);
    h.window_double_click(open, "B.rawdawg");
    h.settle_open();
    unchanged(&mut h, 1, "a clean project");
    // with unsaved changes: listed, asked about, replaced meanwhile, then Discard and open
    add_note(&mut h, 960);
    let autosaves = vec![a.join("recovery").join("autosave-of-this-session.json")];
    h.app.files.session_autosaves = autosaves.clone();
    let undo = h.app.history.can_undo();
    std::fs::remove_dir_all(&b).unwrap();
    std::fs::remove_dir_all(b.with_extension("moved-away")).unwrap();
    saved_song(&music, "B", 2, 3);
    h.app.show_open_window();
    h.settle_open();
    h.window_double_click(open, "B.rawdawg");
    h.settle_open();
    assert!(h.app.files.open_prompt.is_some(), "asked first");
    replace_with_another_project(&b);
    h.window_click(open, "Discard and open");
    h.settle_open();
    unchanged(&mut h, 2, "Discard and open");
    assert!(h.app.history.is_dirty() && h.app.history.can_undo() == undo, "the unsaved edit is still there");
    assert_eq!(h.app.files.session_autosaves, autosaves, "and its autosaves");
    // Save and open for a choice replaced while asked: the save is done (as asked), the open is
    // refused, and the window says both
    h.window_click(open, "Refresh");
    h.settle_open();
    h.window_double_click(open, "B.rawdawg");
    h.settle_open();
    assert!(h.app.files.open_prompt.is_some(), "asked first");
    std::fs::remove_dir_all(b.with_extension("moved-away")).unwrap();
    replace_with_another_project(&b);
    h.window_click(open, "Save and open");
    h.settle_open();
    unchanged(&mut h, 2, "Save and open");
    assert_eq!(rawdawg_project::load_project_dir(&a).unwrap().patterns[0].lanes[0].notes.len(), 2, "A was saved with its edit");
    assert!(!h.app.history.is_dirty(), "and is clean");
    assert!(h.window_texts(open).iter().any(|t| t.starts_with("Your project is saved.") && t.contains("another project is there now")), "{:?}", h.window_texts(open));
    // a project listed afresh opens
    h.window_click(open, "Refresh");
    h.settle_open();
    h.app.history.mark_saved();
    h.window_double_click(open, "B.rawdawg");
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(b.as_path()), "{:?}", h.app.files.error);
    assert_eq!(h.app.project.name, "Impostor");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_listed_project_whose_file_could_not_be_read_is_not_opened_from_that_list() {
    let music = save_as_fixture("open-unread-id");
    let a = saved_song(&music, "A", 1, 3);
    let b = music.join("B.rawdawg");
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(b.join("project.json"), "{ half written").unwrap();
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    h.app.show_open_window();
    h.settle_open();
    // a valid project put at B after the folder was read: the stale row does not open it
    std::fs::remove_dir_all(&b).unwrap();
    let mut other = rawdawg_project::Project::new_default("Arrived later", serde_json::to_value(rawdawg_synthesizer::Patch::default()).unwrap());
    other.revision = 2;
    rawdawg_project::save_project_dir(&b, &other).unwrap();
    h.window_double_click(open, "B.rawdawg");
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()), "A stays open");
    assert!(!locked(&b), "B was not taken");
    assert!(h.window_texts(open).iter().any(|t| t.contains("is not opened from this list")), "{:?}", h.window_texts(open));
    // read again, it is chosen afresh and opens
    h.window_click(open, "Refresh");
    h.settle_open();
    h.window_double_click(open, "B.rawdawg");
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(b.as_path()), "{:?}", h.app.files.error);
    assert_eq!(h.app.project.name, "Arrived later");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_choice_replaced_while_its_save_as_runs_stays_refused_on_every_retry() {
    let music = save_as_fixture("open-replaced-save-as");
    let b = saved_song(&music, "B", 2, 3);
    let open = super::open_window::viewport_id();
    let attack = rawdawg_types::ParamId(rawdawg_synthesizer::params::AMP_ATTACK);
    // a never-saved project, B chosen from the list, "Save and open": Save As first
    let mut h = Harness::new(None);
    h.app.prefs.recent_projects.clear();
    h.app.prefs.last_save_folder = Some(music.clone());
    add_note(&mut h, 0);
    let synth = *h.app.synth_mirrors.keys().next().expect("the synth channel");
    h.app.show_open_window();
    h.settle_open();
    h.window_double_click(open, "B.rawdawg");
    h.settle_open();
    assert_eq!(h.app.files.open_prompt.as_ref().map(|p| p.path.as_path()), Some(b.as_path()), "asked first");
    h.window_click(open, "Save and open");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    h.settle_save_as();
    // a controller moves while Save As writes: asked again in the main window afterwards
    let release = gated_saves(&mut h);
    start_saving(&mut h, &music.join("First").display().to_string());
    h.app.synth_mirrors.get_mut(&synth).unwrap().set_param(attack, 0.3);
    h.app.midi_dirty.insert(synth, std::time::Instant::now());
    release.send(()).unwrap();
    h.settle_workers();
    let first = music.join("First.rawdawg");
    assert_eq!(h.app.project_path.as_deref(), Some(first.as_path()));
    assert_eq!(h.app.files.open_prompt.as_ref().map(|p| p.path.as_path()), Some(b.as_path()), "asked again");
    // B replaced meanwhile: every Discard and open is refused, and the late edit stays
    replace_with_another_project(&b);
    for attempt in 0..2 {
        answer(&mut h, "Discard and open");
        assert_eq!(h.app.project_path.as_deref(), Some(first.as_path()), "attempt {attempt}: {}", h.app.status_line);
        assert!(h.app.history.is_dirty(), "attempt {attempt}: the late edit is kept");
        assert!(h.app.status_line.contains("another project is there now"), "attempt {attempt}: {}", h.app.status_line);
        assert!(!locked(&b), "attempt {attempt}");
    }
    // and Save and open saves (as asked) and still does not open it
    answer(&mut h, "Save and open");
    assert_eq!(h.app.project_path.as_deref(), Some(first.as_path()));
    assert!(!h.app.history.is_dirty(), "the late edit is saved");
    assert!(h.app.status_line.starts_with("Your project is saved.") && h.app.status_line.contains("another project is there now"), "{}", h.app.status_line);
    assert!(!locked(&b));
    // replaced after the save began: the save is done as asked, the open is not, and it says so
    drop(h);
    let b2 = saved_song(&music, "B2", 1, 3);
    let mut h = Harness::new(None);
    h.app.prefs.recent_projects.clear();
    h.app.prefs.last_save_folder = Some(music.clone());
    add_note(&mut h, 0);
    h.app.show_open_window();
    h.settle_open();
    h.window_double_click(open, "B2.rawdawg");
    h.settle_open();
    h.window_click(open, "Save and open");
    h.settle_save_as();
    replace_with_another_project(&b2);
    h.app.files.save_as.name = music.join("Second").display().to_string();
    h.window_click(super::save_as::viewport_id(), "Save");
    h.settle_workers();
    let second = music.join("Second.rawdawg");
    assert_eq!(h.app.project_path.as_deref(), Some(second.as_path()), "saved as asked");
    assert!(!h.app.history.is_dirty());
    assert!(h.app.status_line.starts_with("Your project is saved.") && h.app.status_line.contains("another project is there now"), "{}", h.app.status_line);
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_second_open_request_leaves_the_first_ones_save_as_and_its_check_alone() {
    let music = save_as_fixture("open-second-request");
    let b = saved_song(&music, "B", 2, 3);
    let c = saved_song(&music, "C", 1, 3);
    let mut h = Harness::new(None);
    h.ctx.set_embed_viewports(true);
    h.app.prefs.recent_projects = vec![c.clone()];
    h.app.prefs.last_save_folder = Some(music.clone());
    add_note(&mut h, 0);
    // a never-saved project: B chosen from the Open window's list (drawn inside the main window,
    // which then stays usable), "Save and open": Save As waits for a name
    open_window_from_the_menu(&mut h);
    click(&mut h, "B.rawdawg");
    click(&mut h, "Open");
    h.settle_open();
    let asked = h.app.files.open_prompt.as_ref().expect("asked first").choice.clone();
    assert!(asked.expected.is_some(), "the choice carries B's id");
    h.app.save_and_open(asked);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs));
    h.settle_save_as();
    // meanwhile another project is asked for in the main window (Browser › Projects does this),
    // and that question is cancelled
    h.app.request_open(c.clone());
    assert_eq!(h.app.files.open_prompt.as_ref().map(|p| p.path.as_path()), Some(c.as_path()));
    h.app.files.open_prompt = None;
    // B is replaced, then the Save As finishes: its open is still checked against B's id
    replace_with_another_project(&b);
    h.app.files.save_as.name = music.join("First").display().to_string();
    click(&mut h, "Save");
    h.settle_workers();
    let first = music.join("First.rawdawg");
    assert_eq!(h.app.project_path.as_deref(), Some(first.as_path()), "saved as asked: {}", h.app.status_line);
    assert!(h.app.status_line.starts_with("Your project is saved.") && h.app.status_line.contains("another project is there now"), "{}", h.app.status_line);
    assert!(!locked(&b), "the replacement was not opened");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn save_and_open_for_a_project_an_interrupted_save_as_left_missing_shows_its_copies() {
    let music = save_as_fixture("missing-save-and-open");
    let a = saved_song(&music, "A", 1, 3);
    let old = music.join("Old.rawdawg");
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    add_note(&mut h, 960);
    h.app.show_open_window();
    h.settle_open();
    h.window_double_click(open, "Old.rawdawg");
    h.settle_open();
    assert!(h.app.files.open_prompt.is_some(), "asked first");
    // a crash between a replace's renames (another rawDAWg's Save As onto Old): its name is
    // empty, both copies beside it
    let aside = music.join(".rawdawg-tx-999999999-1000-0123abcd.replaced");
    std::fs::rename(&old, &aside).unwrap();
    let copy = music.join(".rawdawg-tx-999999999-1000-0123abcd.saving");
    rawdawg_project::save_project_dir(&copy, &rawdawg_project::Project::new_default("Old, newer", serde_json::json!({}))).unwrap();
    h.window_click(open, "Save and open");
    h.settle_open();
    // A is saved as asked, Old does not open, and the notice saying where its copies are is in
    // front (the Open window gave way to it)
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()));
    assert!(!h.app.history.is_dirty() && rawdawg_project::load_project_dir(&a).unwrap().patterns[0].lanes[0].notes.len() == 2);
    assert!(h.app.files.dialog.is_none() && h.window(open).is_none(), "the Open window closed for the notice");
    h.frame(vec![]);
    let texts = h.drawn_texts();
    assert!(h.node("Left over from an interrupted Save As").is_some() && [&aside, &copy].iter().all(|d| texts.iter().any(|t| t.contains(&d.display().to_string()))), "{texts:?}");
    assert!(h.app.status_line.starts_with("Your project is saved."), "{}", h.app.status_line);
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn save_and_open_goes_on_only_after_a_save_that_happened() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-save-and-open-failed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 3);
    let b = saved_song(&root, "B", 2, 3);
    let mut h = Harness::new(None);
    // the Open window drawn inside the main window, which then stays usable
    h.ctx.set_embed_viewports(true);
    h.app.request_open(a.clone());
    add_note(&mut h, 960);
    open_window_from_the_menu(&mut h);
    click(&mut h, "B.rawdawg");
    click(&mut h, "Open");
    h.settle_open();
    assert!(h.app.files.open_prompt.is_some(), "asked first");
    // A saved from the main window meanwhile: clean, and the question still up
    h.key(egui::Key::S, egui::Modifiers::CTRL);
    assert!(!h.app.history.is_dirty() && h.app.files.open_prompt.is_some(), "{}", h.app.status_line);
    // A's folder goes away (a drive disconnected), then Save and open: that save fails, so B is
    // not opened, and nothing says A is saved
    std::fs::rename(&a, root.join("A, elsewhere")).unwrap();
    answer(&mut h, "Save and open");
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()), "B was not opened: {}", h.app.status_line);
    assert!(!locked(&b));
    assert!(h.app.status_line.starts_with("Save failed") && !h.app.status_line.contains("Your project is saved"), "{}", h.app.status_line);
    assert!(h.app.files.open_prompt.is_some(), "the question stays, saying why");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cancel_open_in_the_main_window_wins_over_a_lookup_that_answers_in_the_same_frame() {
    let music = save_as_fixture("open-cancel-race");
    let a = saved_song(&music, "A", 1, 3);
    saved_song(&music, "Song", 2, 3);
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    // a lookup held on a gate, which says when it has answered
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(gate);
    let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let told = answered.clone();
    h.app.files.open.resolve = std::sync::Arc::new(move |dir: &std::path::Path, typed: &str| {
        let _ = gate.lock().unwrap().recv();
        let r = super::file_browser::resolve_open(dir, typed);
        told.store(true, std::sync::atomic::Ordering::SeqCst);
        r
    });
    h.app.show_open_window();
    h.settle_open();
    // (where the button is, before the lookup holds the window's workers)
    let cancel = h.node("Cancel Open").expect("Cancel Open in the main window");
    let key = |pressed| egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
    h.in_window_now(open, vec![egui::Event::Text("Song".into()), key(true)]);
    h.in_window_now(open, vec![key(false)]);
    assert!(h.app.files.open.busy(), "looking it up: {:?}", h.app.files.error);
    let button = |pressed| egui::Event::PointerButton { pos: cancel.center(), button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    h.move_to(cancel.center());
    h.frame(vec![button(true)]);
    // the answer is waiting when the click is let go
    release.send(()).unwrap();
    while !answered.load(std::sync::atomic::Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    h.frame(vec![button(false)]);
    h.frame(vec![]);
    assert!(h.app.files.dialog.is_none(), "Cancel Open closed the window");
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()), "and nothing was opened");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn a_file_dropped_on_the_main_window_while_a_file_window_waits_is_not_imported() {
    let midi = std::env::current_dir().unwrap().join("../../fixtures/motif.mid");
    assert!(midi.is_file());
    let drop_file = |h: &mut Harness| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, h.size)),
            dropped_files: vec![std::sync::Arc::new(TestDrop(midi.clone()))],
            ..Default::default()
        };
        h.run(input);
    };
    let mut h = Harness::new(None);
    for (window, name) in [("open", "the Open window"), ("save-as", "Save As")] {
        if window == "open" {
            h.app.show_open_window();
            h.settle_open();
        } else {
            h.app.open_save_as();
            h.settle_save_as();
        }
        let (project, revision) = (h.app.project.clone(), h.app.history.revision());
        drop_file(&mut h);
        assert_eq!(h.app.project, project, "{name}: nothing imported");
        assert_eq!(h.app.history.revision(), revision, "{name}: no edit");
        assert!(h.app.status_line.contains(name), "{name}: {}", h.app.status_line);
        h.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(h.app.files.dialog.is_none());
    }
    // Escape and a drop in the same frame: the window closes, and the file dropped while the main
    // window still waited is not taken
    h.app.show_open_window();
    h.settle_open();
    let (project, revision) = (h.app.project.clone(), h.app.history.revision());
    let escape = |pressed| egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
    h.run(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, h.size)),
        events: vec![escape(true), escape(false)],
        dropped_files: vec![std::sync::Arc::new(TestDrop(midi.clone()))],
        ..Default::default()
    });
    h.frame(vec![]);
    assert!(h.app.files.dialog.is_none(), "Escape closed the Open window");
    assert_eq!((h.app.project == project, h.app.history.revision()), (true, revision), "and the drop of that frame was not imported: {}", h.app.status_line);
    // with no file window, the same drop imports
    let revision = h.app.history.revision();
    drop_file(&mut h);
    assert_ne!(h.app.history.revision(), revision, "imported: {}", h.app.status_line);
}

#[test]
fn the_documents_folder_a_file_window_starts_in_is_looked_up_off_the_ui_thread() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-documents-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let docs = root.join("Documents");
    let elsewhere = root.join("Elsewhere");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.prefs.recent_projects.clear();
    h.app.prefs.last_save_folder = None;
    // the documents folder, found on a gate, by a thread that is not the UI's
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Arc::new(std::sync::Mutex::new(gate));
    let threads = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
    let gated = |gate: std::sync::Arc<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
                 threads: std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>,
                 docs: PathBuf|
     -> super::file_window::DocumentsFn {
        std::sync::Arc::new(move || {
            threads.lock().unwrap().push(std::thread::current().name().map(str::to_owned));
            let _ = gate.lock().unwrap().recv();
            docs.clone()
        })
    };
    h.app.files.open.browser.documents = gated(gate.clone(), threads.clone(), docs.clone());
    h.app.show_open_window();
    h.frame(vec![]);
    assert!(h.app.files.open.browser.starting(), "the window is up while the folder is looked up");
    assert!(window_texts_now(&mut h, open).iter().any(|t| t == "Reading folder…"));
    // Enter with a name means nothing yet: no lookup in no folder
    h.in_window_now(open, vec![egui::Event::Text("Song".into())]);
    h.in_window_now(open, vec![egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }]);
    assert_eq!(h.app.files.open.text, "Song", "typed into the field");
    assert!(h.app.files.open.browser.starting() && h.app.files.error.is_none());
    assert!(h.app.files.open.busy_with().ends_with("lookup false"), "no lookup in no folder: {}", h.app.files.open.busy_with());
    release.send(()).unwrap();
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, docs);
    // a folder chosen before the answer comes stays: the answer is dropped
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    h.app.show_open_window();
    h.frame(vec![]);
    h.app.files.open.browser.go(elsewhere.clone());
    release.send(()).unwrap();
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, elsewhere, "the user's move wins");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    // Save As: no name check and no save while there is no folder yet
    h.app.files.save_as.browser.documents = gated(gate.clone(), threads.clone(), docs.clone());
    let before = std::fs::read_dir(std::env::current_dir().unwrap()).unwrap().count();
    h.app.open_save_as();
    h.frame(vec![]);
    assert!(h.app.files.save_as.browser.starting());
    let save_as = super::save_as::viewport_id();
    h.in_window_now(save_as, vec![egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![]);
    assert!(h.app.files.save_job.is_none() && h.app.files.save_as.busy_with().contains("name check false"), "nothing saved, no name checked: {}", h.app.files.save_as.busy_with());
    assert_eq!(std::fs::read_dir(std::env::current_dir().unwrap()).unwrap().count(), before, "nothing written where rawDAWg runs");
    release.send(()).unwrap();
    h.settle_save_as();
    assert_eq!(h.app.files.save_as.browser.dir, docs);
    assert!(h.app.files.save_job.is_none(), "the Save pressed before is not done in the folder found later");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    let threads = threads.lock().unwrap().clone();
    assert_eq!(threads.len(), 3);
    assert!(threads.iter().all(|t| t.as_deref() == Some("rawdawg-documents")), "{threads:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn while_the_open_window_is_open_the_main_window_waits_for_it() {
    let music = save_as_fixture("open-modal");
    let mut h = Harness::new(Some("../../fixtures/demo-song.rawdawg"));
    // a copy to work on (the fixture stays as it is)
    h.app.save_project_as(music.join("Song"));
    add_note(&mut h, 0);
    // a clip painted in the playlist and clicked: selected, the playlist the editor that takes
    // the keys (its own Delete, Ctrl+D, S)
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    let before = h.app.project.clips.len();
    h.click_at(super::playlist::lane_point(&h.app.playlist, surface, 3840 * 4 + 200, 0), egui::PointerButton::Primary);
    assert_eq!(h.app.project.clips.len(), before + 1, "a clip painted at bar 5");
    let clip = h.app.project.clips.last().unwrap().id;
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    h.click_at(super::playlist::lane_point(&h.app.playlist, surface, 3840 * 4 + 1000, 0), egui::PointerButton::Primary);
    assert!(h.app.playlist.selection.contains(&clip) && h.app.key_target == super::KeyTarget::Playlist, "the clip is selected");
    let clips = h.app.project.clips.len();
    let view = h.app.editor_view;
    let open = super::open_window::viewport_id();
    open_window_from_the_menu(&mut h);
    assert!(h.drawn_texts().iter().any(|t| t == "Choose a project in the Open window."));
    // typing plays nothing, shortcuts do nothing, Ctrl+S saves nothing
    h.key_event(egui::Key::Z, true, false, egui::Modifiers::NONE);
    assert!(h.app.held.is_empty(), "no note from the typing keyboard");
    h.key_event(egui::Key::Z, false, false, egui::Modifiers::NONE);
    h.key(egui::Key::F7, egui::Modifiers::NONE);
    assert_eq!(h.app.editor_view, view, "F7 did not switch the editor");
    h.key(egui::Key::S, egui::Modifiers::CTRL);
    assert!(h.app.history.is_dirty(), "Ctrl+S in the main window did not save");
    // nor do the playlist's own keys: Delete leaves the selected clip, and its selection
    let revision = h.app.history.revision();
    h.key(egui::Key::Delete, egui::Modifiers::NONE);
    h.key(egui::Key::D, egui::Modifiers::CTRL);
    assert!(h.app.project.clips.iter().any(|c| c.id == clip) && h.app.playlist.selection.contains(&clip), "Delete removed nothing");
    assert_eq!((h.app.project.clips.len(), h.app.history.revision()), (clips, revision), "nothing changed");
    // nor an accessibility tool's click on the playlist's Delete button (egui hands such a click
    // to any enabled widget, a modal in front or not)
    let delete = h.main_node_ids("Delete");
    assert_eq!(delete.len(), 1, "the playlist's Delete button, there for a screen reader");
    h.frame(vec![accessibility_click(delete[0])]);
    h.frame(vec![]);
    assert!(h.app.project.clips.iter().any(|c| c.id == clip) && h.app.playlist.selection.contains(&clip), "an accessibility click on Delete removed nothing");
    assert_eq!((h.app.project.clips.len(), h.app.history.revision()), (clips, revision), "nothing changed");
    // while the wait box's own buttons take one: Show it brings Open to the front
    let show = h.main_node_ids("Show it");
    h.take_commands(open);
    h.frame(vec![accessibility_click(show[0])]);
    assert!(h.take_commands(open).contains(&egui::ViewportCommand::Focus), "Show it, clicked by an accessibility tool");
    // a click on the playlist does not paint a clip: it brings the Open window to the front
    h.take_commands(open);
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    let p = super::playlist::lane_point(&h.app.playlist, surface, 3840 * 5 + 200, 0);
    h.click_at(p, egui::PointerButton::Primary);
    assert_eq!(h.app.project.clips.len(), clips, "the playlist took no click");
    assert!(h.take_commands(open).contains(&egui::ViewportCommand::Focus), "Open was brought to the front");
    // the main window coming to the front (after the user used the Open window) does the same
    h.window_click(open, "Drafts");
    h.take_commands(open);
    h.move_to(egui::pos2(500.0, 300.0));
    assert!(h.take_commands(open).contains(&egui::ViewportCommand::Focus), "focus went back to Open");
    assert!(!h.take_commands(super::save_as::viewport_id()).contains(&egui::ViewportCommand::Focus), "not to a Save As that is not there");
    click(&mut h, "Show it");
    assert!(h.take_commands(open).contains(&egui::ViewportCommand::Focus));
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open));
    // the wait box by the keyboard: Tab into it, then Space on Cancel Open gives Open up (the
    // main window's keys are the wait box's while one of its buttons has the keyboard)
    for _ in 0..4 {
        if h.main_focus().as_deref() == Some("Cancel Open") {
            break;
        }
        h.key(egui::Key::Tab, egui::Modifiers::NONE);
    }
    assert_eq!(h.main_focus().as_deref(), Some("Cancel Open"), "Tab reached the wait box");
    h.key(egui::Key::Space, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "Space on Cancel Open gave Open up");
    h.app.show_open_window();
    h.settle_open();
    // Escape in the main window closes Open (not a panic, not the dialog under it)
    h.app.show_settings = true;
    h.frame(vec![]);
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "Escape in the main window cancelled Open");
    assert!(h.app.show_settings, "Settings, under it, stays open");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.show_settings);
    // Escape and a key of the typing keyboard in one frame: the window closes, and the key, typed
    // while the main window still waited, plays nothing
    h.app.show_open_window();
    h.settle_open();
    let key = |key, pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
    h.frame(vec![key(egui::Key::Escape, true), key(egui::Key::Escape, false), key(egui::Key::Z, true)]);
    assert!(h.app.files.dialog.is_none(), "Escape closed the Open window");
    assert!(h.app.held.is_empty(), "no note from that frame's key");
    h.frame(vec![key(egui::Key::Z, false)]);
    // and the main window works again
    h.key_event(egui::Key::Z, true, false, egui::Modifiers::NONE);
    assert!(!h.app.held.is_empty(), "typing plays again");
    h.key_event(egui::Key::Z, false, false, egui::Modifiers::NONE);
    assert!(h.app.history.is_dirty(), "the edit is still there, unsaved");
    h.key(egui::Key::Delete, egui::Modifiers::NONE);
    assert!(!h.app.project.clips.iter().any(|c| c.id == clip), "and the playlist's Delete deletes the selected clip again");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn the_editors_take_no_keys_while_a_file_window_holds_the_main_window() {
    let music = save_as_fixture("editor-keys-held");
    let mut h = Harness::new(None);
    let key = |key, pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
    let ctrl_s = egui::Event::Key { key: egui::Key::S, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL };
    // a project never saved, with an edit, its Edit menu open: Ctrl+S opens Save As (in the
    // frame's logic), and neither a key of the typing keyboard nor an accessibility tool's
    // click on Undo, both read after that in the same frame, does anything
    assert!(h.app.selected_channel.is_some() && h.app.typing_enabled);
    add_note(&mut h, 0);
    let (edited, revision) = (note_count(&h), h.app.history.revision());
    h.frame(vec![]);
    let edit = h.node("Edit").expect("Edit menu");
    h.click_at(edit.center(), egui::PointerButton::Primary);
    let undo = h.main_node_ids_where(|l| l.starts_with("Undo "));
    assert_eq!(undo.len(), 1, "Edit › Undo, there for a screen reader");
    h.frame(vec![ctrl_s.clone(), key(egui::Key::Z, true), accessibility_click(undo[0])]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Ctrl+S opened Save As");
    assert!(h.app.held.is_empty(), "the key read after it played nothing");
    assert_eq!((note_count(&h), h.app.history.revision()), (edited, revision), "the click on Undo undid nothing");
    h.frame(vec![key(egui::Key::Z, false)]);
    // (Escape closes the open menu first, then Save As)
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none());
    // (closed: the edit undone, through the menu as a screen reader would)
    h.frame(vec![]);
    if h.main_node_ids_where(|l| l.starts_with("Undo ")).is_empty() {
        let edit = h.node("Edit").expect("Edit menu");
        h.click_at(edit.center(), egui::PointerButton::Primary);
    }
    let undo = h.main_node_ids_where(|l| l.starts_with("Undo "));
    h.frame(vec![accessibility_click(undo[0])]);
    assert_eq!(note_count(&h), edited - 1, "Undo through the menu works once Save As is closed");
    h.app.save_project_as(music.join("Song"));
    // (a track for the playlist part)
    h.app.apply(Command::AddTrack {
        track: rawdawg_project::Track { id: rawdawg_types::TrackId::new(), name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None },
        index: None,
    });
    let held_keys = |h: &mut Harness| {
        let keys = [
            (egui::Key::Delete, egui::Modifiers::NONE),
            (egui::Key::Backspace, egui::Modifiers::NONE),
            (egui::Key::X, egui::Modifiers::CTRL),
            (egui::Key::D, egui::Modifiers::CTRL),
            (egui::Key::ArrowRight, egui::Modifiers::NONE),
            (egui::Key::ArrowUp, egui::Modifiers::NONE),
            (egui::Key::S, egui::Modifiers::NONE),
        ];
        for (key, modifiers) in keys {
            h.key_event(key, true, false, modifiers);
            h.key_event(key, false, false, modifiers);
            h.frame(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
        }
        // Ctrl+X and Ctrl+V, as the window system sends them
        h.frame(vec![egui::Event::Cut]);
        h.frame(vec![egui::Event::Paste("x".into())]);
    };
    // a note drawn in the piano roll and clicked: selected, the piano roll the editor that
    // takes the keys
    h.app.editor_view = EditorView::PianoRoll;
    h.frame(vec![]);
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    h.click_at(super::piano_roll::grid_point(&h.app.piano_roll, surface, 960 + 100, 64.5), egui::PointerButton::Primary);
    let surface = h.rect(egui::Id::unique("piano-roll-surface"));
    h.click_at(super::piano_roll::grid_point(&h.app.piano_roll, surface, 960 + 60, 64.5), egui::PointerButton::Primary);
    let notes = h.lane_notes();
    assert_eq!(notes.len(), 1);
    assert!(h.app.piano_roll.selection.contains(&notes[0].id) && h.app.key_target == super::KeyTarget::PianoRoll, "the note is selected");
    // File › Open… chosen in the frame that also carries Ctrl+S and Delete: the keys read before
    // the menu opened the window (Ctrl+S, in the frame's logic) are taken, the ones read after
    // it (the piano roll's, as it is drawn) are not: saved, Open opened, the note still there
    h.frame(vec![]);
    let file = h.node("File").expect("File menu");
    h.click_at(file.center(), egui::PointerButton::Primary);
    let item = h.node("Open…").expect("Open… in the File menu").center();
    let button = |pressed| egui::Event::PointerButton { pos: item, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    h.frame(vec![egui::Event::PointerMoved(item), button(true)]);
    assert!(h.app.history.is_dirty(), "the note is not saved yet");
    h.frame(vec![button(false), ctrl_s.clone(), key(egui::Key::Delete, true)]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open), "Open opened in that frame");
    assert!(!h.app.history.is_dirty(), "the Ctrl+S read before it saved");
    let on_disk = rawdawg_project::load_project_dir(&music.join("Song.rawdawg")).unwrap();
    assert!(on_disk.patterns.iter().flat_map(|p| &p.lanes).flat_map(|l| &l.notes).any(|n| n.id == notes[0].id), "with the note");
    assert_eq!(h.lane_notes(), notes, "the Delete read after it deleted nothing");
    h.frame(vec![key(egui::Key::Delete, false)]);
    h.settle_open();
    // behind the Open window none of its keys (delete, cut, duplicate, move) reaches it
    let revision = h.app.history.revision();
    held_keys(&mut h);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open), "Open stayed up");
    assert_eq!((h.lane_notes(), h.app.history.revision()), (notes.clone(), revision), "no key reached the piano roll");
    assert!(h.app.piano_roll.selection.contains(&notes[0].id), "its selection kept");
    // Escape and Delete in one frame: the window closes, and the Delete, pressed while the main
    // window still waited, deletes nothing
    h.frame(vec![key(egui::Key::Escape, true), key(egui::Key::Escape, false), key(egui::Key::Delete, true)]);
    assert!(h.app.files.dialog.is_none(), "Escape closed Open");
    assert_eq!(h.lane_notes(), notes, "that frame's Delete deleted nothing");
    h.frame(vec![key(egui::Key::Delete, false)]);
    // closed, the piano roll takes them again
    h.key(egui::Key::Delete, egui::Modifiers::NONE);
    assert!(h.lane_notes().is_empty(), "Delete deletes the selected note once Open is closed");
    // a clip painted in the playlist and clicked: selected, the playlist the editor that takes
    // the keys; behind a Save As in its own window none of its keys reaches it either
    let before = h.app.project.clips.len();
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    h.click_at(super::playlist::lane_point(&h.app.playlist, surface, 3840 + 200, 0), egui::PointerButton::Primary);
    assert_eq!(h.app.project.clips.len(), before + 1, "a clip painted");
    let clip = h.app.project.clips.last().unwrap().id;
    let surface = h.rect(egui::Id::unique("playlist-surface"));
    h.click_at(super::playlist::lane_point(&h.app.playlist, surface, 3840 + 1000, 0), egui::PointerButton::Primary);
    assert!(h.app.playlist.selection.contains(&clip) && h.app.key_target == super::KeyTarget::Playlist, "the clip is selected");
    // File › Save As… chosen in the frame that also carries a Delete and an accessibility tool's
    // click on the playlist's Delete button: the window opens in that frame, and neither deletes
    let delete = h.main_node_ids("Delete");
    assert_eq!(delete.len(), 1, "the playlist's Delete button");
    h.frame(vec![]);
    let file = h.node("File").expect("File menu");
    h.click_at(file.center(), egui::PointerButton::Primary);
    let item = h.node("Save As…").expect("Save As… in the File menu").center();
    let button = |pressed| egui::Event::PointerButton { pos: item, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    h.frame(vec![egui::Event::PointerMoved(item), button(true)]);
    h.frame(vec![button(false), key(egui::Key::Delete, true), accessibility_click(delete[0])]);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Save As opened in that frame");
    assert!(h.app.project.clips.iter().any(|c| c.id == clip), "that frame's Delete key and click deleted nothing");
    h.frame(vec![key(egui::Key::Delete, false)]);
    h.settle_save_as();
    let (clips, revision) = (h.app.project.clips.iter().map(|c| (c.id, c.start_tick)).collect::<Vec<_>>(), h.app.history.revision());
    held_keys(&mut h);
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Save As stayed up");
    assert_eq!((h.app.project.clips.iter().map(|c| (c.id, c.start_tick)).collect::<Vec<_>>(), h.app.history.revision()), (clips, revision), "no key reached the playlist");
    assert!(h.app.playlist.selection.contains(&clip), "its selection kept");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none());
    h.key(egui::Key::Delete, egui::Modifiers::NONE);
    assert!(!h.app.project.clips.iter().any(|c| c.id == clip), "Delete deletes the selected clip once Save As is closed");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn open_window_asks_about_unsaved_changes_and_only_a_deliberate_answer_leaves_them() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-question-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 3);
    let b = saved_song(&root, "B", 2, 3);
    let open = super::open_window::viewport_id();
    let on_disk = |dir: &std::path::Path| rawdawg_project::load_project_dir(dir).unwrap().patterns[0].lanes[0].notes.len();
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    add_note(&mut h, 960);
    // nothing has left A, and nothing was written, whatever was tried
    let untouched = |h: &mut Harness, why: &str| {
        assert_eq!((h.app.project_path.as_deref(), note_count(h)), (Some(a.as_path()), 2), "{why}");
        assert!(h.app.history.is_dirty() && locked(&a), "{why}");
        assert_eq!((on_disk(&a), on_disk(&b)), (1, 2), "{why}: nothing saved");
    };
    let asking = |h: &mut Harness| {
        h.app.files.open_prompt.as_ref().map(|p| p.path.as_path()) == Some(b.as_path()) && h.window_texts(open).iter().any(|t| t == "Save “A” before opening B.rawdawg?")
    };
    // a question asked in the main window about another choice does not come along
    h.app.request_open(b.clone());
    assert!(h.app.files.open_prompt.is_some());
    open_window_from_the_menu(&mut h);
    assert!(h.app.files.open_prompt.is_none() && h.window_texts(open).iter().any(|t| t == "Project:"));
    // B chosen: asked in the Open window, and only there
    h.window_double_click(open, "B.rawdawg");
    h.settle_open();
    assert!(asking(&mut h), "{:?}", h.window_texts(open));
    assert!(!h.window_texts(open).iter().any(|t| t == "Project:" || t == "Open"), "the question takes the field's place");
    assert!(!h.drawn_texts().iter().any(|t| t.starts_with("Save the current project before opening")), "not asked twice");
    assert_eq!(h.window_focus(open).as_deref(), Some("Cancel"), "Cancel has the keyboard");
    untouched(&mut h, "asked first");
    // Enter answers no (Cancel has the keyboard), and the window is there to choose again
    h.window_key(open, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(h.app.files.open_prompt.is_none() && h.app.files.dialog == Some(super::project_files::FileDialog::Open));
    assert!(h.window_texts(open).iter().any(|t| t == "Project:"));
    untouched(&mut h, "Enter");
    h.window_double_click(open, "B.rawdawg");
    h.settle_open();
    assert!(asking(&mut h));
    // a click that was on its way (the rest of a double click) answers nothing
    for answer in ["Discard and open", "Save and open"] {
        let at = h.window_node(open, answer).unwrap_or_else(|| panic!("{answer:?} not drawn")).center();
        fast_click(&mut h, open, at);
        assert!(asking(&mut h), "{answer} took a click before the question could be read");
        untouched(&mut h, answer);
    }
    // nor does the browser behind the question take anything
    let row = h.window_node(open, "A.rawdawg").expect("the list, behind the question").center();
    fast_click(&mut h, open, row);
    assert!(h.app.files.open.browser.selected.as_deref() == Some(b.as_path()) && asking(&mut h));
    untouched(&mut h, "a click on the list behind the question");
    h.window_click(open, "Cancel");
    assert!(h.app.files.open_prompt.is_none() && h.app.files.dialog.is_some());
    // a double click on Open: its second click finds the question, which does not take it
    h.window_click(open, "B.rawdawg");
    let button = h.window_node(open, "Open").unwrap().center();
    h.window_click_at(open, button, 2);
    h.settle_open();
    assert!(asking(&mut h));
    untouched(&mut h, "a double click on Open");
    // Escape answers no, then closes the window
    h.window_key(open, egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.open_prompt.is_none() && h.app.files.dialog.is_some());
    // a triple click on the project: the third click finds the question
    let row = h.window_node(open, "B.rawdawg").unwrap().center();
    h.window_click_at(open, row, 3);
    h.settle_open();
    assert!(asking(&mut h));
    untouched(&mut h, "a triple click");
    // Enter with the keyboard on an answer that leaves the project: no as well
    *h.windows.borrow_mut().time.entry(open).or_default() += 1.0;
    focus_in_window(&mut h, open, "Discard and open");
    h.window_key(open, egui::Key::Enter, egui::Modifiers::NONE);
    assert!(h.app.files.open_prompt.is_none() && h.app.files.dialog.is_some());
    untouched(&mut h, "Enter on Discard and open");
    // closing the window with the question up ends the question too
    h.window_double_click(open, "B.rawdawg");
    h.settle_open();
    assert!(asking(&mut h));
    h.window_close(open);
    h.frame(vec![]);
    assert!(h.app.files.dialog.is_none() && h.app.files.open_prompt.is_none());
    assert!(!h.drawn_texts().iter().any(|t| t.starts_with("Save the current project before opening")), "not asked again in the main window");
    untouched(&mut h, "the window closed");
    // a deliberate click, once the question has been there to read: Discard and open
    choose_in_open_window(&mut h, |h, open| h.window_double_click(open, "B.rawdawg"));
    assert!(asking(&mut h));
    h.window_click(open, "Discard and open");
    assert_eq!((h.app.project_path.as_deref(), note_count(&h)), (Some(b.as_path()), 2));
    assert!(h.app.files.dialog.is_none() && !h.app.history.is_dirty() && locked(&b) && !locked(&a));
    assert_eq!(on_disk(&a), 1, "A as it was saved: the edit was discarded");
    // Save and open: B's edit is saved, then A opens
    add_note(&mut h, 1920);
    choose_in_open_window(&mut h, |h, open| h.window_double_click(open, "A.rawdawg"));
    assert!(h.window_texts(open).iter().any(|t| t == "Save “B” before opening A.rawdawg?"));
    h.window_click(open, "Save and open");
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()));
    assert_eq!(on_disk(&b), 3, "B was saved with its edit");
    assert!(h.app.files.dialog.is_none() && locked(&a) && !locked(&b));
    // Space pressed anew on an answer chooses it, as a click does
    add_note(&mut h, 1920);
    choose_in_open_window(&mut h, |h, open| h.window_double_click(open, "B.rawdawg"));
    *h.windows.borrow_mut().time.entry(open).or_default() += 1.0;
    focus_in_window(&mut h, open, "Discard and open");
    h.window_key(open, egui::Key::Space, egui::Modifiers::NONE);
    assert_eq!(h.app.project_path.as_deref(), Some(b.as_path()));
    drop(h);
    // a project never saved: Save and open goes through Save As, then opens
    let mut h = Harness::new(None);
    h.app.prefs.recent_projects = vec![a.clone()];
    add_note(&mut h, 0);
    choose_in_open_window(&mut h, |h, open| h.window_double_click(open, "B.rawdawg"));
    assert!(h.window_texts(open).iter().any(|t| t == "Save “Untitled” before opening B.rawdawg?"));
    h.window_click(open, "Save and open");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::SaveAs), "Save As takes the Open window's place");
    h.settle_save_as();
    assert!(h.window(open).is_none());
    h.app.files.save_as.name = root.join("Fresh").display().to_string();
    h.window_click(super::save_as::viewport_id(), "Save");
    assert!(root.join("Fresh.rawdawg/project.json").is_file());
    assert_eq!(h.app.project_path.as_deref(), Some(b.as_path()), "then the project asked for opened");
    drop(h);
    // a project that cannot be saved (another rawDAWg holds it): the question stays, with why
    foreign_lock(&a);
    let mut h = Harness::new(None);
    h.app.open_project_checked(a.clone());
    add_note(&mut h, 0);
    choose_in_open_window(&mut h, |h, open| h.window_double_click(open, "B.rawdawg"));
    h.window_click(open, "Save and open");
    assert!(h.app.files.open_prompt.is_some() && h.app.project_path.as_deref() == Some(a.as_path()));
    assert!(h.window_texts(open).iter().any(|t| t.starts_with("Read-only")), "{:?}", h.window_texts(open));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_choice_in_the_open_window_that_cannot_be_opened_changes_nothing_and_says_why() {
    let music = save_as_fixture("open-fails");
    let a = saved_song(&music, "A", 1, 3);
    let broken = music.join("Broken.rawdawg");
    std::fs::create_dir_all(&broken).unwrap();
    // (its id reads, so the list offers it as that project; the open then finds a project file it
    // cannot load: a manifest unreadable already when listed is not offered, see
    // `a_listed_project_whose_file_could_not_be_read_is_not_opened_from_that_list`)
    std::fs::write(broken.join("project.json"), r#"{ "project_id": "3f0e4d2a-8c1b-4e5f-9a6d-7b2c1d0e9f8a", "name": "not a whole project" }"#).unwrap();
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    let session = h.app.session;
    // (an autosave this session wrote: a failed open must not forget it)
    let autosaves = vec![a.join("recovery").join("autosave-of-this-session.json")];
    h.app.files.session_autosaves = autosaves.clone();
    let refused = |h: &mut Harness, what: &str| {
        assert_eq!(h.app.files.session_autosaves, autosaves, "{what}: the session's autosaves are still known");
        let texts = h.window_texts(open);
        assert!(texts.iter().any(|t| t.starts_with("Could not open")), "{what}: {texts:?}");
        assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open), "{what}: the window stays");
        assert_eq!((h.app.project_path.as_deref(), h.app.session, note_count(h)), (Some(a.as_path()), session, 1), "{what}");
        assert!(locked(&a) && h.app.files.lock.is_some() && h.app.files.read_only.is_none(), "{what}: A is still held");
    };
    open_window_from_the_menu(&mut h);
    type_and_enter(&mut h, open, "Nope");
    h.settle_open();
    refused(&mut h, "a name that is not there");
    assert_eq!(h.app.files.open.text, "Nope", "the text stays for correcting");
    // typing takes the old error away
    h.window_click(open, "Nope");
    h.window_key(open, egui::Key::A, egui::Modifiers::COMMAND);
    h.window_type(open, "notes.txt");
    assert!(h.app.files.error.is_none());
    h.window_key(open, egui::Key::Enter, egui::Modifiers::NONE);
    h.settle_open();
    refused(&mut h, "a file that is no project");
    // a project whose manifest does not read
    h.window_double_click(open, "Broken.rawdawg");
    h.settle_open();
    refused(&mut h, "a damaged project");
    // moving on takes the error away
    h.window_double_click(open, "Drafts");
    h.settle_open();
    assert!(h.app.files.error.is_none() && !h.window_texts(open).iter().any(|t| t.starts_with("Could not open")));
    h.window_click(open, "Up");
    h.settle_open();
    // with unsaved changes: Discard and open on a project that does not open discards nothing
    add_note(&mut h, 960);
    h.window_double_click(open, "Broken.rawdawg");
    h.settle_open();
    assert!(h.app.files.open_prompt.is_some());
    h.window_click(open, "Discard and open");
    h.settle_open();
    assert!(h.app.files.open_prompt.is_none(), "the question is answered");
    assert!(h.window_texts(open).iter().any(|t| t.starts_with("Could not open")));
    assert_eq!((h.app.project_path.as_deref(), note_count(&h)), (Some(a.as_path()), 2), "A with its edit");
    assert!(h.app.history.is_dirty() && h.app.history.can_undo() && locked(&a));
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn open_window_says_why_nothing_opens_while_a_take_is_recorded() {
    let music = save_as_fixture("open-recording");
    let mut h = Harness::new(None);
    h.app.save_project_as(music.join("Current"));
    let current = music.join("Current.rawdawg");
    let open = super::open_window::viewport_id();
    let (pid, cid) = (h.app.project.patterns[0].id, h.app.project.channels[0].id);
    let tempo = h.app.project.tempo_map().unwrap();
    h.app.show_open_window();
    h.settle_open();
    h.window_click(open, "Old.rawdawg");
    // (a take lives only while the engine plays, which no test window does: it is put there for
    // the moment the window's choice arrives, and the choice made as the window makes it)
    h.app.record.take = Some(rawdawg_audio_engine::record::Take::new(pid, cid, 3840, 0, false, tempo, h.app.project.sample_rate_hz, 0.0));
    super::open_window::choose(&mut h.app, music.join("Old.rawdawg"), None);
    h.app.record.take = None;
    assert_eq!(h.app.project_path.as_deref(), Some(current.as_path()), "still the project being recorded into");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open));
    // in the window: the status line is in the main window, behind it
    assert!(h.window_texts(open).iter().any(|t| t.starts_with("Recording… stop recording first")), "{:?}", h.window_texts(open));
    h.window_click(open, "Open");
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(music.join("Old.rawdawg").as_path()), "once the take is stopped it opens");
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

/// Lookups of what was typed that wait until the test lets each one through (a slow network folder).
fn gated_lookups(h: &mut Harness) -> std::sync::mpsc::Sender<()> {
    let (open, gate) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Arc::new(std::sync::Mutex::new(gate));
    h.app.files.open.resolve = std::sync::Arc::new(move |dir: &std::path::Path, typed: &str| {
        let _ = gate.lock().unwrap().recv();
        super::file_browser::resolve_open(dir, typed)
    });
    open
}

#[test]
fn open_window_never_waits_for_the_disk_and_drops_an_answer_nobody_waits_for() {
    let music = save_as_fixture("open-slow");
    let a = saved_song(&music, "A", 1, 3);
    saved_song(&music, "Song", 2, 3);
    let open = super::open_window::viewport_id();
    let key = |key| egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
    // (pressed and let go: a second press of a key still down is a repeat, which the field ignores)
    let enter_up = || egui::Event::Key { key: egui::Key::Enter, physical_key: None, pressed: false, repeat: false, modifiers: egui::Modifiers::NONE };
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    let release = gated_lookups(&mut h);
    let still_a = |h: &mut Harness, why: &str| {
        // until a let-go lookup has answered and its answer was taken, and some frames more
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while h.app.files.open.busy() && std::time::Instant::now() < deadline {
            h.frame(vec![]);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        for _ in 0..3 {
            h.frame(vec![]);
        }
        assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()), "{why}");
        assert!(!h.app.files.open.busy(), "{why}");
    };
    // a lookup that does not answer: the window says so and goes on drawing; it takes no typing
    open_window_from_the_menu(&mut h);
    let row = h.window_node(open, "A.rawdawg").expect("A in the list").center();
    let field = h.window_node(open, "Project:").expect("the field's label").right_center() + egui::vec2(80.0, 0.0);
    h.in_window_now(open, vec![egui::Event::Text("Song".into()), key(egui::Key::Enter)]);
    h.in_window_now(open, vec![enter_up()]);
    assert!(h.app.files.open.busy());
    assert!(window_texts_now(&mut h, open).iter().any(|t| t == "Looking for “Song”…"));
    // (a click on a project would name it, a click in the field and a key would change the text)
    fast_click(&mut h, open, row);
    assert_eq!(h.app.files.open.text, "Song", "the list takes no click while it looks");
    fast_click(&mut h, open, field);
    h.in_window_now(open, vec![egui::Event::Text("x".into())]);
    assert_eq!(h.app.files.open.text, "Song", "the text it is looking for stays as it is");
    assert!(h.app.files.open.busy());
    // Escape gives the lookup up and keeps the window; the answer that comes later opens nothing
    h.in_window_now(open, vec![key(egui::Key::Escape)]);
    assert!(!h.app.files.open.busy() && h.app.files.dialog.is_some());
    release.send(()).unwrap();
    still_a(&mut h, "a lookup given up with Escape");
    // the window closed while it looked: nothing opens afterwards, nor in the window opened next
    h.app.files.open.text = "Song".into();
    h.in_window_now(open, vec![key(egui::Key::Enter)]);
    h.in_window_now(open, vec![enter_up()]);
    assert!(h.app.files.open.busy(), "{:?}", h.app.files.error);
    h.window_close(open);
    assert!(h.app.files.dialog.is_none());
    h.app.show_open_window();
    release.send(()).unwrap();
    still_a(&mut h, "a lookup whose window closed");
    // the browser went elsewhere meanwhile (a start folder that could not be read falls back):
    // the answer was for another folder
    h.app.files.open.text = "Song".into();
    h.in_window_now(open, vec![key(egui::Key::Enter)]);
    h.in_window_now(open, vec![enter_up()]);
    assert!(h.app.files.open.busy(), "{:?}", h.app.files.error);
    h.app.files.open.browser.go(music.join("Drafts"));
    release.send(()).unwrap();
    still_a(&mut h, "a lookup for the folder left");
    assert_eq!(h.app.files.dialog, Some(super::project_files::FileDialog::Open));
    // and one that is waited for opens
    h.app.files.open.browser.go(music.clone());
    h.settle_open();
    h.app.files.open.text = "Song".into();
    h.in_window_now(open, vec![key(egui::Key::Enter)]);
    h.in_window_now(open, vec![enter_up()]);
    release.send(()).unwrap();
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(music.join("Song.rawdawg").as_path()));
    // a folder that does not answer: the window draws, says it is reading, and takes the field
    let (list_release, list_gate) = std::sync::mpsc::channel::<()>();
    let list_gate = std::sync::Mutex::new(list_gate);
    h.app.files.open.browser.lister = super::file_browser::Lister::new(std::sync::Arc::new(move |dir: &std::path::Path| {
        let _ = list_gate.lock().unwrap().recv();
        super::file_browser::list_dir(dir)
    }));
    h.app.show_open_window();
    h.frame(vec![]);
    assert!(window_texts_now(&mut h, open).iter().any(|t| t == "Reading folder…"));
    h.in_window_now(open, vec![egui::Event::Text("Typed meanwhile".into())]);
    assert_eq!(h.app.files.open.text, "Typed meanwhile");
    list_release.send(()).unwrap();
    h.settle_open();
    assert!(h.window_texts(open).iter().any(|t| t == "A.rawdawg"));
    let _ = std::fs::remove_dir_all(music.parent().unwrap());
}

#[test]
fn inside_the_main_window_the_open_window_holds_nothing_up_and_escape_answers_then_closes() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-embedded-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 3);
    let b = saved_song(&root, "B", 2, 3);
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    // (only A in the Browser's Projects list: "B.rawdawg" is the Open window's row)
    assert_eq!(h.app.prefs.recent_projects, vec![a.clone()]);
    h.ctx.set_embed_viewports(true);
    open_window_from_the_menu(&mut h);
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "Project:") && texts.iter().any(|t| t == "B.rawdawg"), "{texts:?}");
    assert!(!texts.iter().any(|t| t == "Choose a project in the Open window."), "nothing is held up");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "Escape closed it");
    // opened over Settings, it is the one in front: Escape closes it, and Settings stays
    h.app.show_settings = true;
    h.frame(vec![]);
    h.app.show_open_window();
    h.settle_open();
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none() && h.app.show_settings, "the Open window first");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!h.app.show_settings);
    // with unsaved changes: the question is in that window, once; Escape answers it, then closes
    add_note(&mut h, 960);
    open_window_from_the_menu(&mut h);
    click(&mut h, "B.rawdawg");
    click(&mut h, "Open");
    h.settle_open();
    let texts = h.drawn_texts();
    assert!(texts.iter().any(|t| t == "Save “A” before opening B.rawdawg?"), "{texts:?}");
    assert!(!texts.iter().any(|t| t.starts_with("Save the current project before opening")), "asked once, in that window: {texts:?}");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.open_prompt.is_none() && h.app.files.dialog.is_some(), "the first Escape answers no");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(h.app.files.dialog.is_none(), "the second closes the window");
    assert_eq!((h.app.project_path.as_deref(), note_count(&h)), (Some(a.as_path()), 2));
    // another file dialog taking the window's place (the main window is not held here) ends its
    // question too: it is not asked again in the main window beside that dialog
    for other in ["New…", "Save As…"] {
        open_window_from_the_menu(&mut h);
        click(&mut h, "B.rawdawg");
        click(&mut h, "Open");
        h.settle_open();
        assert!(h.app.files.open_prompt.is_some(), "{other}: asked");
        // (the window moved off the menu bar first)
        let window = h.node("Open project").expect("the embedded window's title");
        h.drag(egui::pos2(window.center().x, window.top() + 10.0), egui::pos2(window.center().x + 300.0, 300.0), egui::PointerButton::Primary);
        let file = h.node("File").expect("File menu");
        h.click_at(file.center(), egui::PointerButton::Primary);
        let item = h.node(other).unwrap_or_else(|| panic!("{other} in the File menu"));
        h.click_at(item.center(), egui::PointerButton::Primary);
        h.settle_workers();
        assert!(h.app.files.dialog.is_some_and(|d| d != super::project_files::FileDialog::Open), "{other}: {:?}", h.app.files.dialog);
        assert!(h.app.files.open_prompt.is_none(), "{other}: the question ended with the Open window");
        h.key(egui::Key::Escape, egui::Modifiers::NONE);
        assert!(h.app.files.dialog.is_none(), "{other}: closed");
    }
    assert_eq!((h.app.project_path.as_deref(), note_count(&h)), (Some(a.as_path()), 2));
    // and a choice opens
    h.app.history.mark_saved();
    open_window_from_the_menu(&mut h);
    click(&mut h, "B.rawdawg");
    click(&mut h, "Open");
    h.settle_open();
    assert_eq!(h.app.project_path.as_deref(), Some(b.as_path()));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn closing_rawdawg_gives_the_open_window_up_and_asks_about_unsaved_changes() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-close-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 3);
    let b = saved_song(&root, "B", 2, 3);
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    add_note(&mut h, 960);
    // the Open window with its question up, and the main window's close button
    open_window_from_the_menu(&mut h);
    h.window_double_click(open, "B.rawdawg");
    h.settle_open();
    assert_eq!(h.app.files.open_prompt.as_ref().map(|p| p.path.as_path()), Some(b.as_path()));
    h.close_main_window();
    assert!(h.app.files.dialog.is_none() && h.window(open).is_none(), "the Open window is given up");
    assert!(h.app.files.open_prompt.is_none(), "and its question with it");
    assert!(h.app.files.close_prompt && !h.app.files.closing, "the unsaved changes are asked about before anything closes");
    assert_eq!((h.app.project_path.as_deref(), note_count(&h)), (Some(a.as_path()), 2));
    assert!(h.drawn_texts().iter().any(|t| t == "Save the project before closing?"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn open_window_shows_a_recent_project_in_its_folder_on_a_click_and_opens_it_on_a_double_click() {
    let root = std::env::temp_dir().join(format!("rawdawg-ui-open-recent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let a = saved_song(&root, "A", 1, 3);
    let far = saved_song(&root.join("elsewhere"), "Far", 3, 3);
    let open = super::open_window::viewport_id();
    let mut h = Harness::new(None);
    h.app.request_open(a.clone());
    h.app.prefs.recent_projects = vec![a.clone(), far.clone()];
    open_window_from_the_menu(&mut h);
    assert_eq!(h.app.files.open.browser.dir, root);
    let texts = h.window_texts(open);
    assert!(["Recent projects", "A", "Far", "Places"].iter().all(|s| texts.iter().any(|t| t == s)), "{texts:?}");
    // a click: its folder, the project selected there, its path in the field; nothing opened
    h.window_click(open, "Far");
    h.settle_open();
    assert_eq!(h.app.files.open.browser.dir, root.join("elsewhere"));
    assert_eq!(h.app.files.open.browser.selected.as_deref(), Some(far.as_path()));
    assert_eq!(h.app.files.open.text, far.display().to_string());
    assert!(h.window_texts(open).iter().any(|t| t == "Far.rawdawg"), "listed in its folder");
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()));
    // Open opens what the field names
    h.window_click(open, "Open");
    h.settle_open();
    assert_eq!((h.app.project_path.as_deref(), note_count(&h)), (Some(far.as_path()), 3));
    // a double click opens at once
    choose_in_open_window(&mut h, |h, open| h.window_double_click(open, "A"));
    assert_eq!(h.app.project_path.as_deref(), Some(a.as_path()));
    assert!(h.app.files.dialog.is_none());
    let _ = std::fs::remove_dir_all(&root);
}

/// The live level matches `want` within 1 %.
fn assert_level(what: &str, got: f32, want: f32) {
    assert!((got / want - 1.0).abs() < 0.01, "{what}: level {got:.5}, expected {want:.5} (ratio {:.4})", got / want);
}

/// Every slider drawn, with its bounds and value range.
fn sliders(h: &mut Harness) -> Vec<(egui::Rect, f64, f64)> {
    h.accessibility_nodes()
        .iter()
        .filter(|n| n.role() == egui::Role::Slider)
        .filter_map(|n| Some((Harness::node_rect(n), n.min_numeric_value()?, n.max_numeric_value()?)))
        .collect()
}

/// The slider in the grid row labelled `label` (between the label and its readout in dB).
fn slider_in_row(h: &mut Harness, label: &str) -> Option<(egui::Rect, f64, f64)> {
    let nodes = h.drawn_nodes();
    let row = nodes.iter().filter(|(t, _)| t == label).find_map(|(_, l)| {
        let readout =
            nodes.iter().filter(|(t, r)| t != label && (r.center().y - l.center().y).abs() < 4.0 && r.left() > l.right()).min_by(|a, b| a.1.left().total_cmp(&b.1.left()))?;
        readout.0.ends_with("dB").then(|| egui::Rect::from_min_max(egui::pos2(l.right(), l.top()), egui::pos2(readout.1.left(), l.bottom())))
    })?;
    sliders(h).into_iter().find(|(r, _, _)| row.contains(r.center()))
}

/// Drag a linear slider (bounds, range) to `value`: pressed anywhere, it follows the pointer.
fn drag_slider_to(h: &mut Harness, (rect, min, max): (egui::Rect, f64, f64), value: f64, vertical: bool) {
    let t = ((value - min) / (max - min)) as f32;
    let to = if vertical { egui::pos2(rect.center().x, rect.bottom() - t * rect.height()) } else { egui::pos2(rect.left() + t * rect.width(), rect.center().y) };
    h.drag(rect.center(), to, egui::PointerButton::Primary);
}

/// Issue 38: Master in the synth panel, the strip's fader in the Mixer and the channel volume
/// in the rack, moved with the mouse while the pattern plays, are heard at once (not after a
/// restart of the audio engine), and what is heard is what the export holds.
#[test]
fn volume_changes_made_while_playing_are_heard_at_once_and_exported_as_heard() {
    use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    let pid = h.app.project.selected_pattern.unwrap();
    let ch = h.app.project.channels[0].clone();
    // a note held for most of the bar: every loop starts and ends in silence
    let note = rawdawg_project::Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(3360),
        pitch: 48,
        velocity: 0.9,
        channel: 0,
    };
    h.app.apply(rawdawg_project::Command::AddNotes { pattern_id: pid, channel_id: ch.id, notes: vec![note] });
    h.key(egui::Key::Space, egui::Modifiers::NONE);
    let exported = |h: &Harness| {
        let (l, r, _) = render_project(&h.app.project, &OfflineOptions { tail_seconds: 0.0, ..Default::default() }).unwrap();
        rms(&[l, r].concat())
    };
    let base = rms(&h.listen_loop());
    assert!(base > 0.01, "the note plays ({base})");
    assert_level("before any edit, against the export", base, exported(&h));

    // the synth's Master, dragged in the synth panel
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let master_db = |h: &Harness| serde_json::from_value::<rawdawg_synthesizer::Patch>(h.app.project.channels[0].instrument.state.clone()).unwrap().master_db;
    let db_before = master_db(&h);
    h.scroll_into_view("Master", |h| slider_in_row(h, "Master").map(|s| s.0));
    let slider = slider_in_row(&mut h, "Master").unwrap();
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id.0 == rawdawg_synthesizer::params::MASTER_GAIN).unwrap();
    drag_slider_to(&mut h, slider, f64::from(d.to_normalized(f64::from(db_before) - 12.0)), false);
    let db_after = master_db(&h);
    assert!(db_after < db_before - 6.0, "Master moved down ({db_before} → {db_after} dB)");
    let level = rms(&h.listen_loop());
    assert_level("synth Master", level, base * 10f32.powf((db_after - db_before) / 20.0));
    assert_level("synth Master, against the export", level, exported(&h));

    // the channel's fader in the Mixer
    let before = level;
    h.key(egui::Key::F9, egui::Modifiers::NONE);
    let strip = h.drawn_nodes().into_iter().filter(|(t, r)| t == "Insert 1" && h.app.editor_clip.contains(r.center())).map(|(_, r)| r).next().expect("the channel's strip");
    let fader = sliders(&mut h)
        .into_iter()
        .filter(|(r, min, max)| (*min, *max) == (-60.0, 12.0) && r.height() > r.width())
        .min_by(|a, b| (a.0.center().x - strip.center().x).abs().total_cmp(&(b.0.center().x - strip.center().x).abs()))
        .expect("the channel's fader");
    drag_slider_to(&mut h, fader, -10.0, true);
    let fader_db = h.app.project.mixer_channel(ch.mixer_id).unwrap().gain_db.0 as f32;
    assert!(fader_db < -4.0, "the fader moved down ({fader_db} dB)");
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
    let level = rms(&h.listen_loop());
    assert_level("mixer fader", level, before * 10f32.powf(fader_db / 20.0));
    assert_level("mixer fader, against the export", level, exported(&h));

    // the channel's volume in the rack
    let before = level;
    h.key(egui::Key::F6, egui::Modifiers::NONE);
    let clip = h.app.editor_clip;
    let volume = sliders(&mut h).into_iter().find(|(r, min, max)| (*min, *max) == (-60.0, 12.0) && clip.contains(r.center())).expect("the channel's volume");
    drag_slider_to(&mut h, volume, -8.0, false);
    let volume_db = h.app.project.channels[0].gain_db.0 as f32;
    assert!(volume_db < -4.0, "the volume moved down ({volume_db} dB)");
    let level = rms(&h.listen_loop());
    assert_level("channel volume", level, before * 10f32.powf(volume_db / 20.0));
    assert_level("channel volume, against the export", level, exported(&h));
}

/// The level one loop plays now, against the export of the project as it stands.
fn heard_and_exported(h: &mut Harness) -> (f32, f32) {
    use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
    let heard = rawdawg_dsp::math::rms(&h.listen_loop());
    let (l, r, _) = render_project(&h.app.project, &OfflineOptions { tail_seconds: 0.0, ..Default::default() }).unwrap();
    (heard, rawdawg_dsp::math::rms(&[l, r].concat()))
}

/// A playing test engine with a note held for most of the bar.
fn playing_note() -> Harness {
    playing_note_in(Harness::with_engine())
}

/// [`playing_note`] in the harness `h` (with an engine).
fn playing_note_in(mut h: Harness) -> Harness {
    let pid = h.app.project.selected_pattern.unwrap();
    let cid = h.app.project.channels[0].id;
    let note = rawdawg_project::Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(3360),
        pitch: 48,
        velocity: 0.9,
        channel: 0,
    };
    h.app.apply(rawdawg_project::Command::AddNotes { pattern_id: pid, channel_id: cid, notes: vec![note] });
    h.key(egui::Key::Space, egui::Modifiers::NONE);
    h.listen_loop();
    h
}

/// Issue 38 review: fader edits faster than the audio thread takes plans fill the plan handoff
/// (four plans); the refused last one is rebuilt once there is room, with no later edit needed.
#[test]
fn the_last_of_a_burst_of_fader_edits_is_heard_after_the_engine_catches_up() {
    use rawdawg_project::Command;
    let mut h = playing_note();
    let strip = h.app.project.channels[0].mixer_id;
    h.audio_held = true;
    for db in [-1.0, -2.0, -3.0, -4.0, -30.0] {
        h.app.apply(Command::SetMixerGain { id: strip, gain_db: rawdawg_types::units::Db(db) });
    }
    assert!(h.app.plan_error.is_some(), "the fifth plan did not fit");
    h.frame(vec![]);
    h.frame(vec![]);
    h.audio_held = false;
    for _ in 0..4 {
        h.frame(vec![]);
    }
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
    let (heard, exported) = heard_and_exported(&mut h);
    assert_level("after a burst of fader edits", heard, exported);
}

/// Issue 38 review: a Master gesture whose final value found the engine's command queue full,
/// after an earlier value was accepted, ends at the final value once the queue drains, on the
/// synth that is playing: the sounding note goes on, only quieter.
#[test]
fn a_master_move_the_engine_refused_is_redelivered_without_cutting_the_note() {
    let mut h = playing_note();
    let reference = h.listen_loop(); // a whole loop at the patch's Master
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    h.scroll_into_view("Master", |h| slider_in_row(h, "Master").map(|s| s.0));
    let slider = slider_in_row(&mut h, "Master").unwrap();
    let position = |h: &Harness| h.engine.as_ref().unwrap().position_frame() as usize;
    while position(&h) < 20_000 {
        h.play_blocks(1);
    }
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id.0 == rawdawg_synthesizer::params::MASTER_GAIN).unwrap();
    let master = |db: f64| rawdawg_types::events::EventKind::Param { id: d.id, value: d.to_normalized(db) };
    let ch = h.app.project.channels[0].id;
    // the device stalls; an earlier Master value is queued, then the queue fills up
    h.audio_held = true;
    h.app.send(EngineCommand::Live { channel: ch, event: TimedEvent::new(0, EventSource::Mouse, 0, master(-6.0)) });
    let AudioState::Running(sys) = &mut h.app.audio else { unreachable!() };
    while sys.handle.send(EngineCommand::SetMetronome(false)).is_ok() {}
    let overflows = |h: &Harness| match &h.app.audio {
        AudioState::Running(sys) => sys.handle.status.command_overflows.get(),
        _ => unreachable!(),
    };
    let refused = overflows(&h);
    drag_slider_to(&mut h, slider, f64::from(d.to_normalized(-30.0)), false);
    let patch = |h: &Harness| serde_json::from_value::<rawdawg_synthesizer::Patch>(h.app.project.channels[0].instrument.state.clone()).unwrap();
    let master_db = patch(&h).master_db;
    assert!(master_db < -20.0, "Master was committed ({master_db} dB)");
    assert!(overflows(&h) > refused, "the gesture's values were refused");
    h.audio_held = false;
    for _ in 0..4 {
        h.frame(vec![]);
    }
    // still inside the held note (it ends at frame 84 000)
    let start = position(&h);
    let after = h.play_blocks(60);
    assert!(start + 60 * BLOCK < 84_000);
    assert!(h.engine.as_ref().unwrap().status().active_voices.load(std::sync::atomic::Ordering::Relaxed) > 0, "the note still sounds");
    let block = start / BLOCK;
    let (now, then) = (rawdawg_dsp::math::rms(&after[30 * 2 * BLOCK..]), rawdawg_dsp::math::rms(&reference[(block + 30) * 2 * BLOCK..(block + 60) * 2 * BLOCK]));
    let want = then * 10f32.powf((master_db + 10.0) / 20.0);
    assert!((now / want - 1.0).abs() < 0.05, "the sounding note plays at the final Master: {now} against {want} ({then} before)");
    let (heard, exported) = heard_and_exported(&mut h);
    assert_level("Master after the queue drained", heard, exported);
    assert!(h.app.params_in_flight.is_empty(), "every change confirmed");
}

/// Issue 38, third review: a Master change for a synth whose plan is still queued behind older
/// plans reaches that synth once it plays (the engine reports the change dropped while the synth
/// is absent, and the app sends it again), instead of being lost while the export has it.
#[test]
fn a_master_change_for_a_synth_whose_plan_is_still_queued_is_heard_once_it_plays() {
    use rawdawg_project::Command;
    let mut h = playing_note();
    let strip = h.app.project.channels[0].mixer_id;
    h.audio_held = true;
    // two plans ahead of the new synth's
    h.app.apply(Command::SetMixerGain { id: strip, gain_db: rawdawg_types::units::Db(-1.0) });
    h.app.apply(Command::SetMixerGain { id: strip, gain_db: rawdawg_types::units::Db(-2.0) });
    h.app.add_synth_channel();
    let ch = h.app.selected_channel.unwrap();
    let instance = h.app.project.channel(ch).unwrap().instrument.id;
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id.0 == rawdawg_synthesizer::params::MASTER_GAIN).unwrap();
    super::synth_panel::apply_edits(&mut h.app, instance, vec![(d.id, d.to_normalized(-30.0), true, true)]);
    let pid = h.app.project.selected_pattern.unwrap();
    let note = rawdawg_project::Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(3360),
        pitch: 60,
        velocity: 0.9,
        channel: 0,
    };
    h.app.apply(Command::AddNotes { pattern_id: pid, channel_id: ch, notes: vec![note] });
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
    h.audio_held = false;
    for _ in 0..6 {
        h.frame(vec![]);
    }
    let (heard, exported) = heard_and_exported(&mut h);
    assert_level("the new synth's Master", heard, exported);
    assert!(h.app.params_in_flight.is_empty(), "every change confirmed");
}

/// Issue 38, third review: when held timed events and a burst of parameter changes overfill a
/// channel's event stage for one block, the engine reports the changes it dropped and the app
/// sends the final value again. The stage is made small (64 events a channel): an engine takes
/// fewer commands in a block than the default stage holds, and changes to apply at once are
/// never held for a later block (review 6185093348), so only a small stage overflows.
#[test]
fn a_final_master_value_dropped_by_a_full_event_stage_is_sent_again() {
    let mut h = playing_note_in(Harness::with_engine_limits(|l| l.max_scheduled_events_per_block = 64));
    let ch = h.app.project.channels[0].id;
    let instance = h.app.project.channels[0].instrument.id;
    // two timed note events, held by the engine for a later block
    let AudioState::Running(sys) = &h.app.audio else { unreachable!() };
    // due in the block after the next: the next one holds them, the one after plays them with the burst
    let due = sys.handle.status.block_start_frame.load(std::sync::atomic::Ordering::Acquire) + 2 * BLOCK as u64;
    for (ev, at) in [(TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 77, 72, 0.5), due), (TimedEvent::note_off(0, EventSource::MidiDevice(0), 0, 77, 72), due + 1)] {
        h.app.send(EngineCommand::LiveAt { channel: ch, event: ev, stream_frame: at });
    }
    h.play_blocks(1);
    // a full queue of Master changes, due with them: the stage overflows on the last two
    h.audio_held = true;
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id.0 == rawdawg_synthesizer::params::MASTER_GAIN).unwrap();
    let n = h.app.limits.max_control_messages_per_queue as usize;
    let mut edits: Vec<_> = (0..n).map(|k| (d.id, d.to_normalized(if k + 2 < n { -6.0 } else { -30.0 }), k == 0, false)).collect();
    edits.last_mut().unwrap().3 = true;
    super::synth_panel::apply_edits(&mut h.app, instance, edits);
    let dropped = h.engine.as_ref().unwrap().status().dropped_events.get();
    h.audio_held = false;
    for _ in 0..6 {
        h.frame(vec![]);
    }
    assert!(h.engine.as_ref().unwrap().status().dropped_events.get() > dropped, "the stage overflowed");
    let (heard, exported) = heard_and_exported(&mut h);
    assert_level("Master after the stage overflowed", heard, exported);
    assert!(h.app.params_in_flight.is_empty(), "every change confirmed");
}

/// Issue 38, third review: the engine's send budget is not a file format rule. A saved project
/// with more sends opens and edits; it plays nothing (rather than the previous mix) and says
/// why; adding another send is refused; once a send is removed it plays as exported.
#[test]
fn a_project_over_the_send_budget_opens_silent_and_plays_once_a_send_is_removed() {
    use rawdawg_project::{Command, Send, SendTap};
    let mut h = playing_note();
    let mut p = h.app.project.clone();
    let (strip, master) = (p.channels[0].mixer_id, p.mixer.master_id);
    let send = Send { target_id: master, level_db: rawdawg_types::units::Db(-40.0), tap: SendTap::PreFader, sidechain: false };
    p.mixer.channels.iter_mut().find(|m| m.id == strip).unwrap().sends = vec![send.clone(); 513];
    let dir = std::env::temp_dir().join(format!("rawdawg-send-budget-{}.rawdawg", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    rawdawg_project::save_project_dir(&dir, &p).unwrap();
    assert!(h.app.open_project(dir.clone()), "{}", h.app.status_line);
    assert_eq!(h.app.project.mixer.channels.iter().map(|m| m.sends.len()).sum::<usize>(), 513, "opened as saved");
    assert!(h.app.plan_error.as_deref().is_some_and(|e| e.contains("513 sends")), "{:?}", h.app.plan_error);
    if !h.app.is_playing() {
        h.key(egui::Key::Space, egui::Modifiers::NONE);
    }
    assert_eq!(rawdawg_dsp::math::rms(&h.listen_loop()), 0.0, "nothing plays, not even the previous project");
    // one more is refused; one less plays
    let sends = |n: usize| Command::SetMixerSends { id: strip, sends: vec![send.clone(); n] };
    assert!(!h.app.try_apply(sends(514)));
    assert!(h.app.status_line.contains("at most 512 sends"), "{}", h.app.status_line);
    assert!(h.app.try_apply(sends(512)));
    assert!(h.app.plan_error.is_none(), "{:?}", h.app.plan_error);
    let (heard, exported) = heard_and_exported(&mut h);
    assert!(heard > 0.01);
    assert_level("within the send budget", heard, exported);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Issue 38, fourth review: a Master move made after a preset load, while the mixer edit and the
/// preset's plan still wait for the audio thread, reaches the preset's new synth (it waits for
/// that plan), not the outgoing synth the preset replaces.
#[test]
fn a_master_move_after_a_queued_preset_load_reaches_the_new_synth() {
    use rawdawg_project::Command;
    let mut h = playing_note();
    let strip = h.app.project.channels[0].mixer_id;
    let instance = h.app.project.channels[0].instrument.id;
    h.audio_held = true;
    h.app.apply(Command::SetMixerGain { id: strip, gain_db: rawdawg_types::units::Db(-1.0) });
    super::synth_panel::commit_patch(&mut h.app, instance, rawdawg_synthesizer::Patch { name: "Preset".into(), ..Default::default() });
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id.0 == rawdawg_synthesizer::params::MASTER_GAIN).unwrap();
    super::synth_panel::apply_edits(&mut h.app, instance, vec![(d.id, d.to_normalized(-30.0), true, true)]);
    let master_db = serde_json::from_value::<rawdawg_synthesizer::Patch>(h.app.project.channels[0].instrument.state.clone()).unwrap().master_db;
    assert!((master_db + 30.0).abs() < 0.1, "committed {master_db} dB");
    h.audio_held = false;
    for _ in 0..6 {
        h.frame(vec![]);
    }
    let (heard, exported) = heard_and_exported(&mut h);
    assert_level("Master after a queued preset load", heard, exported);
    assert!(h.app.params_in_flight.is_empty(), "every change confirmed");
}

/// Issue 38, fifth review: a preset load the engine refused (the plan handoff was full) is rebuilt
/// from the project even when a Master move is committed before the rebuild. The move confirms
/// Master on the synth that plays; it does not make the preset that never reached it count as live.
#[test]
fn a_refused_preset_load_is_not_lost_to_a_master_move_before_its_rebuild() {
    use rawdawg_project::Command;
    let mut h = playing_note();
    let strip = h.app.project.channels[0].mixer_id;
    let instance = h.app.project.channels[0].instrument.id;
    h.audio_held = true;
    for db in [-1.0, -2.0, -3.0, -4.0] {
        h.app.apply(Command::SetMixerGain { id: strip, gain_db: rawdawg_types::units::Db(db) });
    }
    // a preset 20 dB quieter than the sound that plays
    let mut preset = h.app.synth_mirrors[&instance].patch().clone();
    preset.name = "Quiet".into();
    for layer in &mut preset.layers {
        layer.level_db -= 20.0;
    }
    super::synth_panel::commit_patch(&mut h.app, instance, preset);
    assert!(h.app.recompile_pending, "the preset's plan did not fit");
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id.0 == rawdawg_synthesizer::params::MASTER_GAIN).unwrap();
    super::synth_panel::apply_edits(&mut h.app, instance, vec![(d.id, d.to_normalized(-6.0), true, true)]);
    h.audio_held = false;
    for _ in 0..6 {
        h.frame(vec![]);
    }
    assert!(!h.app.recompile_pending, "rebuilt once the engine had room");
    let (heard, exported) = heard_and_exported(&mut h);
    assert_level("a refused preset load, then a Master move", heard, exported);
    assert!(h.app.params_in_flight.is_empty(), "every change confirmed");
}

/// Issue 38, review 6185392784: the opposite order. A Master change from a mapped MIDI control,
/// made while a refused preset load waits for its rebuild, is applied by the synth that is
/// about to be replaced, and the rebuild comes before the controller's change is committed (it
/// rests for 300 ms first). The rebuilt synth still gets the change: the engine plays what the
/// project exports once it is committed.
#[test]
fn a_mapped_master_change_applied_before_a_refused_preset_is_rebuilt_reaches_the_rebuilt_synth() {
    use rawdawg_project::{AutomationTarget, Command, MidiMapping};
    use rawdawg_types::events::EventKind;
    let mut h = playing_note();
    let strip = h.app.project.channels[0].mixer_id;
    let instance = h.app.project.channels[0].instrument.id;
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id.0 == rawdawg_synthesizer::params::MASTER_GAIN).unwrap();
    let target = AutomationTarget { instance_id: instance, param_id: d.id.0 };
    h.app.apply(Command::SetMidiMappings {
        mappings: vec![MidiMapping { id: rawdawg_types::MappingId::new(), device: None, channel: None, cc: 20, target, min: 0.0, max: 1.0, invert: false }],
    });
    for _ in 0..4 {
        h.frame(vec![]);
    }
    h.audio_held = true;
    for db in [-1.0, -2.0, -3.0, -4.0] {
        h.app.apply(Command::SetMixerGain { id: strip, gain_db: rawdawg_types::units::Db(db) });
    }
    // a preset 20 dB quieter than the sound that plays
    let mut preset = h.app.synth_mirrors[&instance].patch().clone();
    preset.name = "Quiet".into();
    for layer in &mut preset.layers {
        layer.level_db -= 20.0;
    }
    super::synth_panel::commit_patch(&mut h.app, instance, preset);
    assert!(h.app.recompile_pending, "the preset's plan did not fit");
    // the controller moves Master to −30 dB: sent to the synth that plays, committed after it rests
    let cc = TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Control { cc: 20, value: d.to_normalized(-30.0) });
    assert!(h.app.handle_midi_control(&cc), "the mapping took the controller");
    // still moving, however slowly the frames run here: committed only when the test says so
    h.app.midi_dirty.insert(instance, std::time::Instant::now() + std::time::Duration::from_secs(3600));
    // the engine takes the fader plans and applies the change to the outgoing synth
    h.audio_held = false;
    h.play_blocks(8);
    for _ in 0..6 {
        h.frame(vec![]);
    }
    assert!(!h.app.recompile_pending, "rebuilt once the engine had room");
    assert!(h.app.midi_dirty.contains_key(&instance), "the controller's change is not committed yet");
    h.app.commit_midi_changes(true);
    for _ in 0..4 {
        h.frame(vec![]);
    }
    let (heard, exported) = heard_and_exported(&mut h);
    assert_level("a mapped Master change, then the refused preset's rebuild, then the commit", heard, exported);
    assert!(h.app.params_in_flight.is_empty(), "every change confirmed");
}

/// Map CC 20 to the Master of the first synth and settle; returns the Master descriptor.
fn map_cc20_to_master(h: &mut Harness) -> &'static rawdawg_types::params::ParamDescriptor {
    use rawdawg_project::{AutomationTarget, Command, MidiMapping};
    let instance = h.app.project.channels[0].instrument.id;
    let d = rawdawg_synthesizer::params::DESCRIPTORS.iter().find(|d| d.id.0 == rawdawg_synthesizer::params::MASTER_GAIN).unwrap();
    let target = AutomationTarget { instance_id: instance, param_id: d.id.0 };
    h.app.apply(Command::SetMidiMappings {
        mappings: vec![MidiMapping { id: rawdawg_types::MappingId::new(), device: None, channel: None, cc: 20, target, min: 0.0, max: 1.0, invert: false }],
    });
    for _ in 0..4 {
        h.frame(vec![]);
    }
    d
}

/// Move the control mapped by [`map_cc20_to_master`] to `db`, and keep it moving (not committed)
/// until the test commits it, however slowly the frames run here.
fn move_cc20(h: &mut Harness, d: &rawdawg_types::params::ParamDescriptor, db: f64) {
    use rawdawg_types::events::EventKind;
    let cc = TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Control { cc: 20, value: d.to_normalized(db) });
    assert!(h.app.handle_midi_control(&cc), "the mapping took the controller");
    let instance = h.app.project.channels[0].instrument.id;
    h.app.midi_dirty.insert(instance, std::time::Instant::now() + std::time::Duration::from_secs(3600));
}

/// Issue 38, review 6186277358: a mapped Master change the old engine applied is not lost to an
/// audio restart (a device or buffer change) before the controller's change is committed. The
/// new engine's synth is built from the project, which does not have it yet: it is sent again.
/// A change still on its way to the old engine is sent to the new one too.
#[test]
fn a_mapped_master_change_the_old_engine_applied_reaches_the_new_engines_synth() {
    let mut h = playing_note();
    let d = map_cc20_to_master(&mut h);
    move_cc20(&mut h, d, -30.0);
    for _ in 0..6 {
        h.frame(vec![]);
    }
    assert!(h.app.params_in_flight.is_empty(), "the old engine applied it");
    let restart = |h: &mut Harness| {
        h.restart_engine();
        h.key(egui::Key::Space, egui::Modifiers::NONE);
        for _ in 0..4 {
            h.frame(vec![]);
        }
        assert!(h.app.is_playing());
    };
    restart(&mut h);
    h.app.commit_midi_changes(true);
    for _ in 0..4 {
        h.frame(vec![]);
    }
    let (heard, exported) = heard_and_exported(&mut h);
    assert_level("a mapped Master change, an audio restart, then the commit", heard, exported);
    assert!(h.app.params_in_flight.is_empty(), "every change confirmed");
    // a committed change the old engine never took (its callbacks held): numbered by the old
    // engine, it is sent to the new one (whose synth the project already gives it)
    let instance = h.app.project.channels[0].instrument.id;
    let glide = rawdawg_types::ParamId(rawdawg_synthesizer::params::PORTAMENTO);
    h.audio_held = true;
    super::synth_panel::apply_edits(&mut h.app, instance, vec![(glide, 0.3, true, true)]);
    h.frame(vec![]);
    assert!(matches!(h.app.params_in_flight[..], [super::ParamInFlight { seq: Some(_), .. }]), "{:?}", h.app.params_in_flight);
    h.audio_held = false;
    restart(&mut h);
    let (heard, exported) = heard_and_exported(&mut h);
    assert_level("a change on its way to the old engine, then an audio restart", heard, exported);
    assert!(h.app.params_in_flight.is_empty(), "the change on its way was sent to the new engine and confirmed");
}

/// Issue 38, review 6186277358: comparing a recovery autosave plays it as it was saved, not with
/// the document's live edits, and the document plays with them again afterwards. The document
/// has Master at −6 dB committed and a mapped control at −12 dB not committed yet, applied
/// before the comparison and, in some cases, moved on to −20 dB while the autosave plays. The
/// autosave has the same synth (same instance) at −30 dB, at −12 dB, or as the document was
/// committed (its synth would carry over into the comparison and back); the control's change
/// is committed after the comparison or while the autosave plays.
#[test]
fn comparing_an_autosave_plays_it_as_saved_and_the_document_keeps_its_live_edits() {
    use rawdawg_audio_engine::offline::{OfflineOptions, render_project};
    let export = |p: &rawdawg_project::Project| rawdawg_dsp::math::rms(&render_project(p, &OfflineOptions { tail_seconds: 0.0, ..Default::default() }).unwrap().0);
    let cases = [(Some(-30.0), true, false), (None, true, false), (None, false, true), (None, false, false), (Some(-12.0), false, false)];
    for (autosave_db, move_while_comparing, commit_while_comparing) in cases {
        let what = |s: &str| format!("{s} (autosave Master {autosave_db:?}, moved while comparing: {move_while_comparing}, committed while comparing: {commit_while_comparing})");
        let mut h = playing_note();
        let instance = h.app.project.channels[0].instrument.id;
        let d = map_cc20_to_master(&mut h);
        super::synth_panel::apply_edits(&mut h.app, instance, vec![(d.id, d.to_normalized(-6.0), true, true)]);
        for _ in 0..4 {
            h.frame(vec![]);
        }
        let mut autosave = h.app.project.clone();
        if let Some(db) = autosave_db {
            let mut synth = rawdawg_synthesizer::Synth::default();
            synth.load_state(&serde_json::to_vec(&autosave.channels[0].instrument.state).unwrap()).unwrap();
            synth.set_param(d.id, d.to_normalized(db));
            autosave.channels[0].instrument.state = serde_json::from_slice(&synth.save_state()).unwrap();
        }
        move_cc20(&mut h, d, -12.0);
        for _ in 0..6 {
            h.frame(vec![]);
        }
        // the recovery offer, compared: listen to the autosave
        h.app.files.recovery = vec![rawdawg_project::persist::RecoveryCandidate { path: "a.json".into(), dir: ".".into(), revision: 1, saved_unix_ms: 0, autosave: true }];
        h.app.files.compare = Some(super::project_files::RecoveryCompare { autosave: autosave.clone(), changes: vec![], listen_autosave: false });
        h.app.listen_to_autosave(true);
        for _ in 0..6 {
            h.frame(vec![]);
        }
        let saved = export(&autosave);
        assert_level(&what("the autosave as saved"), rawdawg_dsp::math::rms(&h.listen_loop()), saved);
        // the control moves on while the autosave plays: the document's change waits
        if move_while_comparing {
            move_cc20(&mut h, d, -20.0);
        }
        for _ in 0..6 {
            h.frame(vec![]);
        }
        if commit_while_comparing {
            h.app.commit_midi_changes(true);
            for _ in 0..4 {
                h.frame(vec![]);
            }
        }
        assert_level(&what("the autosave, the control moved meanwhile"), rawdawg_dsp::math::rms(&h.listen_loop()), saved);
        // back to the document: it plays with the control's change, committed then if not yet
        h.app.listen_to_autosave(false);
        for _ in 0..6 {
            h.frame(vec![]);
        }
        h.app.commit_midi_changes(true);
        for _ in 0..4 {
            h.frame(vec![]);
        }
        let (heard, exported) = heard_and_exported(&mut h);
        assert_level(&what("the document after the comparison"), heard, exported);
        assert!(h.app.params_in_flight.is_empty(), "{}", what("every change confirmed"));
    }
}

/// Issue 38, review 6186630301: an effect edit the engine's full queue refused is not sent
/// after its Undo. A native Stereo insert's Gain goes from 0 to −30 dB while the command queue
/// is full (the edit is committed, its send waits); the rack is shown and the edit undone, which
/// rebuilds the controls from the project (the effect's go with its closed editor). Once the
/// queue has room, the effect plays at 0 dB, as the project exports it.
#[test]
fn an_effect_edit_the_engine_refused_is_not_sent_after_its_undo() {
    use rawdawg_project::{Command, Instance};
    let mut h = playing_note_in(Harness::with_engine_limits(|l| l.max_control_messages_per_queue = 16));
    let strip = h.app.project.channels[0].mixer_id;
    let stereo = Instance::native(rawdawg_effects::stereo::TYPE_ID, serde_json::Value::Null);
    let id = stereo.id;
    h.app.apply(Command::AddInsert { mixer_id: strip, instance: stereo, index: None });
    h.app.effect_editor = Some(id);
    h.app.editor_view = EditorView::Effect;
    for _ in 0..4 {
        h.frame(vec![]);
    }
    let gain = rawdawg_types::ParamId(rawdawg_effects::stereo::P_GAIN);
    let d = *h.app.other_mirrors.get(&id).expect("the effect's controls").descriptors().iter().find(|d| d.id == gain).unwrap();
    // the engine's callbacks are late and its command queue full
    h.audio_held = true;
    {
        let AudioState::Running(sys) = &mut h.app.audio else { unreachable!() };
        while sys.handle.send(EngineCommand::SetMetronome(false)).is_ok() {}
    }
    super::effect_panel::apply_edits(&mut h.app, id, rawdawg_effects::stereo::TYPE_ID, vec![(gain, d.to_normalized(-30.0), true, true)]);
    assert!(matches!(h.app.params_in_flight[..], [super::ParamInFlight { seq: None, .. }]), "refused, waiting: {:?}", h.app.params_in_flight);
    // the rack, and Undo
    h.app.effect_editor = None;
    h.app.editor_view = EditorView::Rack;
    h.frame(vec![]);
    h.app.undo();
    assert!(!h.app.other_mirrors.contains_key(&id), "the effect's controls went with the Undo");
    h.audio_held = false;
    for _ in 0..8 {
        h.frame(vec![]);
    }
    let (heard, exported) = heard_and_exported(&mut h);
    assert_level("an effect edit refused, then undone", heard, exported);
    assert!(h.app.params_in_flight.is_empty(), "nothing left to send");
}

/// Issue 38, review 6186630301: while a recovery autosave is compared, the document's
/// third-party plugins play with their settings in the document (one live instance serves both
/// versions), and the Compare view says so before listening. The autosave's saved state is not
/// loaded into the live instance, and when the document plays again its saved state is not
/// loaded over what the instance holds and the project does not have yet (as a plugin window's
/// edit before it is committed: here a Decay of 0.9). The autosave saves the plugin as the
/// document does, or with another Size (0.6).
#[test]
fn comparing_an_autosave_keeps_the_documents_plugins_as_they_are_and_says_so() {
    let lib = hosted_catalog();
    let module_path = lib.path.clone();
    let (size, decay) = (rawdawg_types::ParamId(rawdawg_effects::reverb::P_SIZE), rawdawg_types::ParamId(rawdawg_effects::reverb::P_DECAY));
    // plugin states made on an instance that never plays (its values are set in the plugin)
    let states = {
        let mut aux = Harness::new(None);
        aux.app.plugin_host.catalog.insert_library(lib.clone());
        let (reverb, _) = aux.app.plugin_host.catalog.find(rawdawg_plugin_host::Format::Clap, "rawdawg.fx.reverb", None).map(|(l, p)| (p.clone(), l.path.clone())).unwrap();
        let master = aux.app.project.mixer.master_id;
        aux.app.add_catalog_plugin(&reverb, &module_path, master);
        aux.frame(vec![]);
        let id = aux.app.project.mixer_channel(master).unwrap().inserts[0].id;
        let m = aux.app.other_mirrors.get_mut(&id).expect("an inactive instance");
        let defaults = (m.param(size).unwrap(), m.param(decay).unwrap());
        m.set_param(size, 0.6);
        let other_size: serde_json::Value = serde_json::from_slice(&m.save_state()).unwrap();
        m.set_param(size, defaults.0);
        m.set_param(decay, 0.9);
        let unsaved: Vec<u8> = m.save_state();
        (defaults, other_size, unsaved)
    };
    let ((default_size, _), other_size, unsaved) = states;
    for autosave_differs in [false, true] {
        let what = |s: &str| format!("{s} (the autosave's plugin state differs: {autosave_differs})");
        let mut h = playing_note();
        h.app.plugin_host.catalog.insert_library(lib.clone());
        let master = h.app.project.mixer.master_id;
        let (reverb, _) = h.app.plugin_host.catalog.find(rawdawg_plugin_host::Format::Clap, "rawdawg.fx.reverb", None).map(|(l, p)| (p.clone(), l.path.clone())).unwrap();
        h.app.add_catalog_plugin(&reverb, &module_path, master);
        let ext = h.app.project.mixer_channel(master).unwrap().inserts[0].clone();
        for _ in 0..8 {
            h.frame(vec![]);
        }
        // the document saves the plugin's state
        let saved: serde_json::Value = serde_json::from_slice(&h.app.other_mirrors[&ext.id].save_state()).unwrap();
        h.app.apply(rawdawg_project::Command::SetInstanceState { instance_id: ext.id, state_version: 1, state: saved });
        for _ in 0..8 {
            h.frame(vec![]);
        }
        let at = |h: &Harness, p| h.app.other_mirrors.get(&ext.id).and_then(|m| m.param(p)).unwrap();
        let mut autosave = h.app.project.clone();
        if autosave_differs {
            autosave.mixer.channels.iter_mut().find(|c| c.id == master).unwrap().inserts[0].state = other_size.clone();
        }
        // an edit the instance holds and the project does not have yet
        h.app.other_mirrors.get_mut(&ext.id).unwrap().load_state(&unsaved).unwrap();
        for _ in 0..8 {
            h.frame(vec![]);
        }
        assert!((at(&h, decay) - 0.9).abs() < 1e-3, "{}", what("the instance holds the edit"));
        h.app.files.recovery = vec![rawdawg_project::persist::RecoveryCandidate { path: "a.json".into(), dir: ".".into(), revision: 1, saved_unix_ms: 0, autosave: true }];
        h.app.files.compare = Some(super::project_files::RecoveryCompare { autosave, changes: vec![], listen_autosave: false });
        h.frame(vec![]);
        h.frame(vec![]);
        assert!(
            h.drawn_texts().iter().any(|t| t.contains("Third-party plugins your project has play the autosave with their settings in your project now")),
            "{}",
            what("said before listening")
        );
        h.app.listen_to_autosave(true);
        for _ in 0..8 {
            h.frame(vec![]);
        }
        assert!((at(&h, size) - default_size).abs() < 1e-3, "{}: {}", what("the autosave's plugin state is not loaded into the live instance"), at(&h, size));
        assert!((at(&h, decay) - 0.9).abs() < 1e-3, "{}: {}", what("the edit stays while the autosave plays"), at(&h, decay));
        h.app.listen_to_autosave(false);
        for _ in 0..8 {
            h.frame(vec![]);
        }
        assert!((at(&h, size) - default_size).abs() < 1e-3, "{}: {}", what("the document's Size after the comparison"), at(&h, size));
        assert!((at(&h, decay) - 0.9).abs() < 1e-3, "{}: {}", what("the edit stays after the comparison"), at(&h, decay));
    }
}

/// Issue 38, review 6187303019: a mapped change to an effect whose editor never opened is kept
/// until it is heard and saved: refused by the engine's full queue, or made while a recovery
/// autosave plays. A native Stereo insert's Gain is mapped to CC 21 and moved to −30 dB; once
/// the engine takes it and the controller rests, it is heard and exported.
#[test]
fn a_mapped_change_to_an_effect_whose_editor_never_opened_is_heard_and_saved() {
    use rawdawg_project::{AutomationTarget, Command, Instance, MidiMapping};
    use rawdawg_types::events::EventKind;
    for while_comparing in [false, true] {
        let what = |s: &str| format!("{s} (while comparing an autosave: {while_comparing})");
        let mut h = playing_note_in(Harness::with_engine_limits(|l| l.max_control_messages_per_queue = 16));
        let strip = h.app.project.channels[0].mixer_id;
        let stereo = Instance::native(rawdawg_effects::stereo::TYPE_ID, serde_json::Value::Null);
        let id = stereo.id;
        h.app.apply(Command::AddInsert { mixer_id: strip, instance: stereo, index: None });
        let gain = rawdawg_effects::stereo::P_GAIN;
        let target = AutomationTarget { instance_id: id, param_id: gain };
        h.app.apply(Command::SetMidiMappings {
            mappings: vec![MidiMapping { id: rawdawg_types::MappingId::new(), device: None, channel: None, cc: 21, target, min: 0.0, max: 1.0, invert: false }],
        });
        for _ in 0..6 {
            h.frame(vec![]);
        }
        assert!(!h.app.other_mirrors.contains_key(&id), "{}", what("the effect's editor never opened"));
        let before = rawdawg_dsp::math::rms(&h.listen_loop());
        let d = *rawdawg_effects::make_effect(rawdawg_effects::stereo::TYPE_ID, None).unwrap().descriptors().iter().find(|d| d.id.0 == gain).unwrap();
        if while_comparing {
            h.app.files.recovery = vec![rawdawg_project::persist::RecoveryCandidate { path: "a.json".into(), dir: ".".into(), revision: 1, saved_unix_ms: 0, autosave: true }];
            h.app.files.compare = Some(super::project_files::RecoveryCompare { autosave: h.app.project.clone(), changes: vec![], listen_autosave: false });
            h.app.listen_to_autosave(true);
        } else {
            // the engine's callbacks are late and its command queue full
            h.audio_held = true;
            let AudioState::Running(sys) = &mut h.app.audio else { unreachable!() };
            while sys.handle.send(EngineCommand::SetMetronome(false)).is_ok() {}
        }
        let cc = TimedEvent::new(0, EventSource::MidiDevice(0), 0, EventKind::Control { cc: 21, value: d.to_normalized(-30.0) });
        assert!(h.app.handle_midi_control(&cc), "{}", what("the mapping took the controller"));
        h.app.midi_dirty.insert(id, std::time::Instant::now() + std::time::Duration::from_secs(3600));
        for _ in 0..6 {
            h.frame(vec![]);
        }
        if while_comparing {
            h.app.listen_to_autosave(false);
        } else {
            h.audio_held = false;
        }
        for _ in 0..8 {
            h.frame(vec![]);
        }
        h.app.commit_midi_changes(true);
        for _ in 0..4 {
            h.frame(vec![]);
        }
        let (heard, exported) = heard_and_exported(&mut h);
        assert_level(&what("a mapped effect change"), heard, exported);
        assert!(exported < before * 0.1, "{}: {exported} against {before} before", what("the change is saved"));
        assert!(h.app.params_in_flight.is_empty(), "{}", what("every change confirmed"));
    }
}

/// Issue 38, review 6194723090: Undo of a step that does not touch the synth keeps the synth's
/// live value. A rename is undone between a mapped Master move to −30 dB and its commit (the
/// controller has not rested yet): the move, applied by the engine or refused by its full
/// queue, is heard and then saved, so playback and export agree.
#[test]
fn undoing_an_unrelated_step_keeps_a_mapped_change_waiting_to_be_committed() {
    use rawdawg_project::Command;
    for refused in [false, true] {
        let what = |s: &str| format!("{s} (the engine refused the move: {refused})");
        let mut h = playing_note_in(Harness::with_engine_limits(|l| l.max_control_messages_per_queue = 16));
        let d = map_cc20_to_master(&mut h);
        let before = rawdawg_dsp::math::rms(&h.listen_loop());
        let ch = h.app.project.channels[0].id;
        let name = h.app.project.channels[0].name.clone();
        h.app.apply(Command::RenameChannel { id: ch, name: "Lead".into() });
        for _ in 0..4 {
            h.frame(vec![]);
        }
        if refused {
            h.audio_held = true;
            let AudioState::Running(sys) = &mut h.app.audio else { unreachable!() };
            while sys.handle.send(EngineCommand::SetMetronome(false)).is_ok() {}
        }
        move_cc20(&mut h, d, -30.0);
        for _ in 0..4 {
            h.frame(vec![]);
        }
        h.app.undo();
        assert_eq!(h.app.project.channels[0].name, name, "{}", what("the rename was undone"));
        h.audio_held = false;
        for _ in 0..8 {
            h.frame(vec![]);
        }
        h.app.commit_midi_changes(true);
        for _ in 0..4 {
            h.frame(vec![]);
        }
        let (heard, exported) = heard_and_exported(&mut h);
        assert_level(&what("a mapped move, an unrelated Undo, then the commit"), heard, exported);
        assert!(exported < before * 0.1, "{}: {exported} against {before} before", what("the move is saved"));
        assert!(h.app.params_in_flight.is_empty(), "{}", what("every change confirmed"));
    }
}

#[test]
fn audio_that_fails_while_running_is_reopened_as_applied_never_as_the_settings_draft() {
    use rawdawg_audio_io::stream::ActualConfig;
    use rawdawg_audio_io::{AudioBackend, BufferReport};
    // a stream ran on one audio system with a fixed buffer; another system's device is chosen
    // in Settings but not applied. The automatic reopening used to take the draft. JACK is
    // part of neither platform's build: opening it touches no device and loads no driver
    let mut h = Harness::new(None);
    h.app.settings.device_id = Some("wasapi:{0.0.0.00000000}.{scarlett-solo}".into());
    h.app.settings.sample_rate = Some(44_100);
    let applied = ActualConfig {
        device_id: "jack:system".into(),
        device_name: "system".into(),
        backend: AudioBackend::Jack,
        sample_rate_hz: 48_000,
        channels: 2,
        sample_format: "f32".into(),
        buffer: BufferReport { requested_frames: Some(64), asked_frames: Some(64), negotiated_frames: Some(64), note: None },
        system_default: false,
    };
    let req = crate::audio::automatic_recovery(&applied).expect("a stream with an id is reopened");
    assert_eq!(
        (req.device_id.as_deref(), req.sample_rate_hz, req.buffer_frames),
        (Some("jack:system"), Some(48_000), None),
        "the applied device and rate, with the device's own buffer"
    );
    h.app.after_stream_failure("the driver reset the stream", &applied, false);
    let status = h.app.status_line.clone();
    assert!(status.contains("jack:system") && status.contains("JACK"), "the stream's own system was tried: {status}");
    assert!(!status.to_lowercase().contains("wasapi"), "the unapplied draft was opened: {status}");
    assert!(status.contains("the driver reset the stream"), "the backend's own error is kept: {status}");
    assert!(matches!(h.app.audio, super::AudioState::Failed(_)));
    assert_eq!(h.app.settings.device_id.as_deref(), Some("wasapi:{0.0.0.00000000}.{scarlett-solo}"), "the draft stays a draft");
    // one attempt only; the next failure just says so
    h.app.after_stream_failure("again", &applied, false);
    assert!(h.app.status_line.starts_with("Audio stream lost (again)"), "{}", h.app.status_line);
    // a stream applied as "System default" reopens the system default (owner decision
    // 2026-12-01: it follows Windows' default device), never the draft's device
    let default = ActualConfig { device_id: "wasapi:{0.0.0.00000000}.{speakers}".into(), backend: AudioBackend::Wasapi, system_default: true, ..applied.clone() };
    let req = crate::audio::automatic_recovery(&default).expect("the system default is reopened");
    assert_eq!((req.device_id, req.sample_rate_hz, req.buffer_frames), (None, Some(48_000), None));
    // a stream whose device has no id to open it by is not replaced by anything
    let mut h = Harness::new(None);
    assert!(crate::audio::automatic_recovery(&ActualConfig { device_id: String::new(), ..applied.clone() }).is_none());
    h.app.after_stream_failure("lost", &ActualConfig { device_id: String::new(), ..applied }, false);
    assert!(h.app.status_line.starts_with("Audio stream lost (lost)"), "{}", h.app.status_line);
}

#[test]
fn a_system_default_stream_follows_every_change_of_the_systems_default_output() {
    use rawdawg_audio_io::stream::{ActualConfig, StreamConfigRequest};
    use rawdawg_audio_io::{AudioBackend, BufferReport};
    // WASAPI never moves a running stream: when Windows' default output changes it ends a
    // default-device stream (StreamInvalidated). The handler only retried a fixed buffer once,
    // so with "Device default" (the usual WASAPI setting) switching from speakers to headphones
    // left audio off until Retry audio. No device is opened here: the test records the requests
    let mut h = Harness::new(None);
    h.app.audio_opens = Some(Vec::new());
    h.app.settings.device_id = Some("wasapi:{0.0.0.00000000}.{draft}".into());
    let speakers = ActualConfig {
        device_id: "wasapi:{0.0.0.00000000}.{speakers}".into(),
        device_name: "Speakers".into(),
        backend: AudioBackend::Wasapi,
        sample_rate_hz: 48_000,
        channels: 2,
        sample_format: "f32".into(),
        buffer: BufferReport { requested_frames: None, asked_frames: None, negotiated_frames: Some(480), note: None },
        system_default: true,
    };
    let default_again = StreamConfigRequest { device_id: None, sample_rate_hz: Some(48_000), buffer_frames: None };
    h.app.after_stream_failure("stream invalidated", &speakers, true);
    assert_eq!(h.app.audio_opens.as_deref(), Some(&[default_again.clone()][..]), "the system default reopened, not the endpoint it had, not the draft");
    assert!(h.app.status_line.contains("default output changed"), "{}", h.app.status_line);
    // the next change is followed too: no one-shot limit, and the buffer retry is untouched
    let headphones = ActualConfig { device_id: "wasapi:{0.0.0.00000000}.{headphones}".into(), device_name: "Headphones".into(), ..speakers.clone() };
    h.app.after_stream_failure("stream invalidated", &headphones, true);
    assert_eq!(h.app.audio_opens.as_ref().map(Vec::len), Some(2), "the second change of the default is followed as well");
    // a fixed buffer request goes along unchanged (moving to the new default is not a buffer retry)
    let fixed = ActualConfig { buffer: BufferReport { requested_frames: Some(256), asked_frames: Some(256), negotiated_frames: Some(256), note: None }, ..speakers.clone() };
    h.app.after_stream_failure("stream invalidated", &fixed, true);
    assert_eq!(h.app.audio_opens.as_ref().and_then(|o| o.last().cloned()), Some(StreamConfigRequest { buffer_frames: Some(256), ..default_again.clone() }));
    // a system default stream that failed otherwise, with the device's own buffer: nothing to try
    h.app.after_stream_failure("device lost", &speakers, false);
    assert_eq!(h.app.audio_opens.as_ref().map(Vec::len), Some(3));
    assert!(h.app.status_line.starts_with("Audio stream lost (device lost)"), "{}", h.app.status_line);
    // a chosen device is never moved to another: invalidated with the device's own buffer, it
    // waits for Retry audio
    let chosen = ActualConfig { system_default: false, ..speakers };
    h.app.after_stream_failure("stream invalidated", &chosen, true);
    assert_eq!(h.app.audio_opens.as_ref().map(Vec::len), Some(3), "a chosen device is not replaced by the default");
}

#[test]
fn following_the_default_waits_for_an_output_and_gives_way_to_the_users_choice() {
    use rawdawg_audio_io::stream::{ActualConfig, StreamConfigRequest};
    use rawdawg_audio_io::{AudioBackend, BufferReport};
    // the review's case: the only output is unplugged (WASAPI ends the default stream with no
    // default left), another is connected later. Nothing told rawDAWg, which stayed off until
    // Retry audio. No device is opened here: the test records the requests
    let mut h = Harness::new(None);
    h.app.audio_opens = Some(Vec::new());
    let speakers = ActualConfig {
        device_id: "wasapi:{0.0.0.00000000}.{speakers}".into(),
        device_name: "Speakers".into(),
        backend: AudioBackend::Wasapi,
        sample_rate_hz: 48_000,
        channels: 2,
        sample_format: "f32".into(),
        buffer: BufferReport::default(),
        system_default: true,
    };
    let opens = |h: &Harness| h.app.audio_opens.as_ref().map_or(0, Vec::len);
    h.app.after_stream_failure("no default output", &speakers, true);
    assert_eq!(opens(&h), 1, "the system default tried at once");
    assert!(h.app.follow_default.is_some(), "no output yet: rawDAWg waits for one");
    assert!(h.app.status_line.contains("opens the next one"), "{}", h.app.status_line);
    let start = std::time::Instant::now();
    h.app.poll_default_follow(start + std::time::Duration::from_millis(500));
    assert_eq!(opens(&h), 1, "not more often than every two seconds");
    h.app.poll_default_follow(start + std::time::Duration::from_secs(3));
    assert_eq!(opens(&h), 2, "tried again: an output that appears is opened");
    assert_eq!(h.app.audio_opens.as_ref().unwrap()[1], StreamConfigRequest { device_id: None, sample_rate_hz: Some(48_000), buffer_frames: None });
    h.app.poll_default_follow(start + std::time::Duration::from_secs(6));
    assert_eq!(opens(&h), 3, "and keeps trying while there is none");
    // the user's own choice (Apply, Retry audio, Start audio) ends the wait
    let chosen = StreamConfigRequest { device_id: Some("wasapi:{0.0.0.00000000}.{headphones}".into()), sample_rate_hz: None, buffer_frames: None };
    h.app.restart_audio(&chosen);
    assert!(h.app.follow_default.is_none());
    h.app.poll_default_follow(start + std::time::Duration::from_secs(60));
    assert_eq!(opens(&h), 4, "only the user's open; the default is not tried over it");
    // a chosen device that went away is not replaced by the default, and not waited for
    let mut h = Harness::new(None);
    h.app.audio_opens = Some(Vec::new());
    h.app.after_stream_failure("device gone", &ActualConfig { system_default: false, ..speakers }, true);
    assert_eq!(opens(&h), 0);
    assert!(h.app.follow_default.is_none());
}

#[test]
fn reopening_audio_finishes_the_audio_take_while_its_input_still_exists() {
    // a take records from the input of the stream being replaced. It used to finish only once
    // the new engine reported stopped, and then handed the old capture queue to the new input,
    // whose own queue was lost: the next take read nothing
    let mut h = Harness::new(None);
    h.app.audio_opens = Some(Vec::new());
    let dir = std::env::temp_dir().join(format!("rawdawg-take-restart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (_producer, queue) = rawdawg_rt::ControlQueue::create::<rawdawg_audio_io::capture::CaptureBlock>(64);
    let writer = rawdawg_audio_io::capture_writer::CaptureWriter::start(&dir, queue, 48_000, 0).expect("writer");
    let track = rawdawg_types::TrackId::new(); // nothing is captured: nothing is placed
    h.app.record.audio = Some(super::recording::AudioTake { writer, track, start_frame: 0, sample_rate: 48_000 });
    h.app.restart_audio(&rawdawg_audio_io::stream::StreamConfigRequest::default());
    assert!(h.app.record.audio.is_none(), "the take ended with its stream, before the new one was opened");
    assert_eq!(h.app.audio_opens.as_ref().map(Vec::len), Some(1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_new_engine_gets_the_controls_the_old_one_had() {
    use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
    // a reopened engine starts in Pattern mode, stopped, without metronome or record arm: the
    // toolbar showed Song while the engine played the pattern
    let mut h = Harness::new(None);
    assert_eq!(
        h.app.engine_controls().iter().filter(|c| matches!(c, EngineCommand::SetLoopEnabled(_))).count(),
        0,
        "the Loop toggle untouched: the schedule's own setting, as at start"
    );
    h.app.transport_mode = TransportMode::Song;
    h.app.record.armed = true;
    h.app.loop_enabled = false;
    h.app.loop_set_by_user = true;
    // the metronome as the toolbar sets it (kept by the app, not read back from an engine that
    // may be gone by the time the new one opens)
    h.frame(vec![]);
    let metronome = h.node("Metronome").expect("the toolbar's metronome toggle");
    h.click_at(metronome.center(), egui::PointerButton::Primary);
    assert!(h.app.metronome);
    let cmds = h.app.engine_controls();
    assert!(cmds.contains(&EngineCommand::SetLoopEnabled(false)));
    // applied to a real engine, it plays as the old one did
    let limits = rawdawg_types::limits::EngineLimits::DEFAULT;
    let (mut engine, mut handle) = rawdawg_audio_engine::Engine::new(rawdawg_types::units::SampleRate(48_000), 256, &limits);
    for cmd in cmds {
        handle.send(cmd).unwrap();
    }
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    engine.render_block(&mut l, &mut r);
    let st = &handle.status;
    assert_eq!(st.mode.load(std::sync::atomic::Ordering::Relaxed), TransportMode::Song as u8, "Song, as the toolbar shows");
    assert!(st.metronome.load(std::sync::atomic::Ordering::Relaxed));
    assert!(st.recording.load(std::sync::atomic::Ordering::Relaxed));
}

#[test]
fn a_stream_that_ends_finishes_the_midi_take_where_it_ended_and_keeps_the_metronome() {
    use rawdawg_audio_engine::RecordedEvent;
    use rawdawg_audio_engine::commands::EngineCommand;
    use rawdawg_audio_io::stream::ActualConfig;
    use rawdawg_audio_io::{AudioBackend, BufferReport};
    use rawdawg_types::events::{EventSource, TimedEvent};
    // the review's case: a note held in an armed take, then the only default output is
    // unplugged and the first reopen fails. The take was left open and finished by a later
    // poll at frame 0: a note held for a beat was saved as one tick. And the metronome was read
    // back from the dropped engine, so the reopened one always had it off
    let mut h = Harness::new(None);
    h.app.audio_opens = Some(Vec::new());
    h.app.metronome = true;
    let pattern = h.app.project.patterns[0].id;
    let channel = h.app.selected_channel.expect("a channel");
    let len = h.app.project.patterns[0].length_ticks.0;
    // 120 BPM at 48 kHz: 24 000 frames are one beat, 960 ticks
    h.app.record.take = Some(rawdawg_audio_engine::Take::new(
        pattern,
        channel,
        len,
        0,
        true,
        rawdawg_transport::TempoMap::constant(rawdawg_types::units::UsPerQuarter(500_000)),
        rawdawg_types::units::SampleRate(48_000),
        0.0,
    ));
    let before = h.app.project.patterns[0].lanes.iter().map(|l| l.notes.len()).sum::<usize>();
    let on = RecordedEvent { frame: 0, clock: 0, event: TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 60, 0.9) };
    let applied = ActualConfig {
        device_id: "wasapi:{0.0.0.00000000}.{speakers}".into(),
        device_name: "Speakers".into(),
        backend: AudioBackend::Wasapi,
        sample_rate_hz: 48_000,
        channels: 2,
        sample_format: "f32".into(),
        buffer: BufferReport::default(),
        system_default: true,
    };
    h.app.stream_ended(super::EndedStream {
        msg: "no default output".into(),
        applied,
        device_changed: true,
        playhead_tick: 960,
        clock: 24_000,
        recorded: vec![rawdawg_audio_engine::Recorded::Event(on)],
    });
    assert!(h.app.record.take.is_none(), "the take ended with its engine");
    assert_eq!(h.app.audio_opens.as_ref().map(Vec::len), Some(1), "the first reopen was tried (and failed: no output)");
    let notes: Vec<_> = h.app.project.patterns[0].lanes.iter().flat_map(|l| l.notes.iter()).cloned().collect();
    assert_eq!(notes.len(), before + 1, "the held note is in the take");
    let note = notes.iter().find(|n| n.pitch == 60).expect("the held note");
    assert_eq!(note.duration_ticks.0, 960, "held for a beat, saved as a beat (not one tick)");
    // a later poll with no engine finds nothing left to cut short
    h.app.poll_record();
    assert_eq!(h.app.project.patterns[0].lanes.iter().map(|l| l.notes.len()).sum::<usize>(), before + 1);
    // the metronome survives for the engine that opens later
    assert!(h.app.engine_controls().contains(&EngineCommand::SetMetronome(true)));
}

#[test]
fn a_song_take_keeps_what_was_played_after_the_loop_wrapped_back_before_its_start_bar() {
    use rawdawg_audio_engine::Engine;
    use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
    use rawdawg_project::ClipContent;
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    use rawdawg_types::limits::EngineLimits;
    use rawdawg_types::units::SampleRate;
    // the review's case: a Song loop over bars 2–3 (ticks 3 840–11 520), recording started in
    // bar 3 (tick 7 680), a note played after the wrap at tick 3 900. The take made ticks
    // relative to bar 3 and clamped what came before it to 0: the note was saved in bar 3
    let mut h = Harness::new(None);
    h.app.project.r#loop = Some(rawdawg_project::LoopRange { start_tick: Tick(3840), end_tick: Tick(11_520), enabled: true });
    h.app.transport_mode = TransportMode::Song;
    let ch = h.app.selected_channel.expect("a channel");
    let patterns_before = h.app.project.patterns.len();
    // 120 BPM at 48 kHz: 25 frames per tick. The playhead starts at tick 11 400 (frame 285 000):
    // the engine's start of the recording opens the take in bar 3 (tick 7 680)
    let limits = EngineLimits::DEFAULT;
    let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    let mut live = handle.take_live_input().expect("one live input");
    for cmd in [EngineCommand::SetMode(TransportMode::Song), EngineCommand::SetRecording(true), EngineCommand::SeekTick(11_400), EngineCommand::Play] {
        handle.send(cmd).unwrap();
    }
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    engine.render_block(&mut l, &mut r);
    // a CC at tick 11 450 (before the wrap at stream frame 3 000), then a note from tick 3 900
    // to 4 320 after it
    let src = EventSource::MidiDevice(0);
    assert!(live.send_event(ch, TimedEvent::new(0, src, 0, EventKind::Control { cc: 74, value: 0.5 }), 1_250));
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 4_500));
    assert!(live.send_event(ch, TimedEvent::note_off(0, src, 0, 1, 60), 15_000));
    for _ in 0..80 {
        engine.render_block(&mut l, &mut r);
    }
    let recorded: Vec<_> = std::iter::from_fn(|| handle.poll_record()).collect();
    let clock = handle.status.transport_clock.load(std::sync::atomic::Ordering::Relaxed);
    h.app.end_midi_take(recorded, clock, SampleRate(48_000));
    assert_eq!(h.app.project.patterns.len(), patterns_before + 1, "the take is a new pattern");
    let take = h.app.project.patterns.last().expect("the take");
    let clip = h.app.project.clips.iter().find(|c| matches!(c.content, ClipContent::Pattern { pattern_id, .. } if pattern_id == take.id)).expect("its clip");
    assert_eq!(clip.start_tick.0, 3840, "the clip starts at bar 2, where the earliest event is");
    let lane = &take.lanes[0];
    assert_eq!(lane.notes.iter().map(|n| (clip.start_tick.0 + n.tick.0, n.duration_ticks.0)).collect::<Vec<_>>(), [(3900, 420)], "the note where it sounded");
    assert_eq!(lane.controllers.iter().map(|c| clip.start_tick.0 + c.tick.0).collect::<Vec<_>>(), [11_450], "the CC where it sounded");
    assert!(clip.start_tick.0 + clip.length_ticks.0 >= 11_520, "the clip covers the CC: {clip:?}");
}

#[test]
fn switching_rec_off_while_a_block_records_ends_the_take_where_the_engine_stopped_recording() {
    use rawdawg_audio_engine::Engine;
    use rawdawg_audio_engine::commands::EngineCommand;
    use rawdawg_types::events::{EventSource, TimedEvent};
    use rawdawg_types::limits::EngineLimits;
    use rawdawg_types::units::SampleRate;
    // the review's case (6143723061): Rec switched off while the block in flight records a
    // note; the app read the queue before or after that block's echo. The take used to end at
    // the status the app had read: one tick, or the note lost. The test drives a real engine
    // as the stream would, in the racing order: the block in flight has taken its commands, so
    // the switch reaches the engine after it. `poll` is what `App::poll_record` does
    for read_before_the_echo in [false, true] {
        let mut h = Harness::new(None);
        let ch = h.app.selected_channel.expect("a channel");
        let pattern = h.app.project.patterns[0].id;
        let limits = EngineLimits::DEFAULT;
        let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(plan);
        let mut live = handle.take_live_input().expect("one live input");
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let rate = SampleRate(48_000);
        let read = |h: &mut Harness, handle: &mut rawdawg_audio_engine::EngineHandle| {
            let recorded = std::iter::from_fn(|| handle.poll_record()).collect();
            h.app.record_poll(recorded, rate);
        };
        let poll = |h: &mut Harness, handle: &mut rawdawg_audio_engine::EngineHandle| {
            h.app.record.deliver_pending(handle);
            read(h, handle);
        };
        h.app.set_record_armed(true);
        handle.send(EngineCommand::Play).unwrap();
        poll(&mut h, &mut handle);
        for _ in 0..187 {
            engine.render_block(&mut l, &mut r);
        }
        poll(&mut h, &mut handle);
        assert!(h.app.record.take.is_some(), "recording");
        // block 188 starts at clock 47 872: a held note at its offset 50 (clock 47 922)
        assert!(live.send_event(ch, TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 60, 0.9), 187 * 256 + 50));
        if read_before_the_echo {
            h.app.set_record_armed(false);
            read(&mut h, &mut handle);
            engine.render_block(&mut l, &mut r);
        } else {
            engine.render_block(&mut l, &mut r);
            h.app.set_record_armed(false);
            read(&mut h, &mut handle);
        }
        assert!(h.app.record.take.is_some(), "the take waits for the engine to stop recording");
        // the switch reaches the engine; the next block ends the recording at clock 48 128,
        // the end of block 188
        h.app.record.deliver_pending(&mut handle);
        engine.render_block(&mut l, &mut r);
        poll(&mut h, &mut handle);
        assert!(h.app.record.take.is_none(), "the take ended where the engine stopped recording");
        let notes: Vec<_> = h.app.project.pattern(pattern).unwrap().lanes.iter().flat_map(|l| l.notes.iter()).filter(|n| n.pitch == 60).cloned().collect();
        let on = 187 * 256 + 50;
        let end = 188 * 256;
        assert_eq!(notes.len(), 1, "the note is in the take (read before its echo: {read_before_the_echo})");
        assert_eq!(notes[0].tick.0, on / 25);
        assert_eq!(notes[0].duration_ticks.0, end / 25 - on / 25, "held until the engine stopped recording, not one tick");
        // Rec on again: the engine starts the next recording, and the app a new take
        engine.render_block(&mut l, &mut r);
        poll(&mut h, &mut handle);
        assert!(h.app.record.take.is_none());
        h.app.set_record_armed(true);
        poll(&mut h, &mut handle);
        engine.render_block(&mut l, &mut r);
        poll(&mut h, &mut handle);
        assert!(h.app.record.take.is_some(), "a new take");
    }
}

#[test]
fn a_take_the_engine_recorded_is_kept_when_rec_went_off_before_the_app_read_any_of_it() {
    use rawdawg_audio_engine::Engine;
    use rawdawg_audio_engine::commands::EngineCommand;
    use rawdawg_types::events::{EventSource, TimedEvent};
    use rawdawg_types::limits::EngineLimits;
    use rawdawg_types::units::SampleRate;
    // the review's case (6144078607): Play with Rec on, the app polls before the first block
    // records anything; that block records a note; Rec goes off before the next poll, which
    // then reads the note and the end at once. With Rec already off the note opened no take
    // and was dropped. `poll` is what `App::poll_record` does
    let mut h = Harness::new(None);
    let ch = h.app.selected_channel.expect("a channel");
    let pattern = h.app.project.patterns[0].id;
    let limits = EngineLimits::DEFAULT;
    let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    let mut live = handle.take_live_input().expect("one live input");
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let rate = SampleRate(48_000);
    let poll = |h: &mut Harness, handle: &mut rawdawg_audio_engine::EngineHandle| {
        h.app.record.deliver_pending(handle);
        let recorded = std::iter::from_fn(|| handle.poll_record()).collect();
        h.app.record_poll(recorded, rate);
    };
    h.app.set_record_armed(true);
    handle.send(EngineCommand::Play).unwrap();
    poll(&mut h, &mut handle);
    assert!(h.app.record.take.is_none(), "nothing recorded yet");
    assert!(live.send_event(ch, TimedEvent::note_on(0, EventSource::MidiDevice(0), 0, 1, 60, 0.9), 50));
    engine.render_block(&mut l, &mut r);
    // Rec off before the app reads; the engine ends the recording at clock 256
    h.app.set_record_armed(false);
    h.app.record.deliver_pending(&mut handle);
    engine.render_block(&mut l, &mut r);
    poll(&mut h, &mut handle);
    assert!(h.app.record.take.is_none(), "the take ended");
    let notes: Vec<_> = h.app.project.pattern(pattern).unwrap().lanes.iter().flat_map(|l| l.notes.iter()).map(|n| (n.pitch, n.tick.0, n.duration_ticks.0)).collect();
    assert_eq!(notes, [(60, 50 / 25, 256 / 25 - 50 / 25)], "the note the engine recorded is kept");
}

#[test]
fn a_rec_switch_the_engine_refused_is_delivered_without_a_second_click() {
    use rawdawg_audio_engine::Engine;
    use rawdawg_audio_engine::commands::EngineCommand;
    use rawdawg_types::events::{EventSource, TimedEvent};
    use rawdawg_types::limits::EngineLimits;
    use rawdawg_types::units::SampleRate;
    // the review's cases: the command queue is full when Rec goes off (6143872357: the switch
    // was lost, the engine went on recording into the take), and Rec goes on again before the
    // off is taken (6144078607: the on replaced the off, so the two performances became one
    // take). `poll` is what `App::poll_record` does
    for then_on_again in [false, true] {
        let mut h = Harness::new(None);
        let ch = h.app.selected_channel.expect("a channel");
        let pattern = h.app.project.patterns[0].id;
        let limits = EngineLimits { max_control_messages_per_queue: 48, ..EngineLimits::DEFAULT };
        let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
        engine.install_plan(plan);
        let mut live = handle.take_live_input().expect("one live input");
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        let rate = SampleRate(48_000);
        let poll = |h: &mut Harness, handle: &mut rawdawg_audio_engine::EngineHandle| {
            h.app.record.deliver_pending(handle);
            let recorded = std::iter::from_fn(|| handle.poll_record()).collect();
            h.app.record_poll(recorded, rate);
        };
        h.app.set_record_armed(true);
        handle.send(EngineCommand::Play).unwrap();
        poll(&mut h, &mut handle);
        engine.render_block(&mut l, &mut r);
        poll(&mut h, &mut handle);
        assert!(h.app.record.take.is_some(), "recording");
        let src = EventSource::MidiDevice(0);
        assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 256 + 10));
        // a full command queue, then Rec off (and on again)
        while handle.send(EngineCommand::SetMetronome(false)).is_ok() {}
        h.app.set_record_armed(false);
        h.app.record.deliver_pending(&mut handle);
        assert_eq!(h.app.record.pending.commands(), [EngineCommand::SetRecording(false)], "refused: kept");
        if then_on_again {
            h.app.set_record_armed(true);
            h.app.record.deliver_pending(&mut handle);
            assert_eq!(h.app.record.pending.commands(), [EngineCommand::SetRecording(false), EngineCommand::SetRecording(true)], "the on waits behind the off");
        }
        // the engine takes the queue (still recording, to clock 512); the next poll delivers;
        // the block after it ends the recording at its start, clock 512
        engine.render_block(&mut l, &mut r);
        poll(&mut h, &mut handle);
        assert!(h.app.record.pending.is_empty(), "delivered");
        assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 2, 64, 0.9), 512 + 10));
        for _ in 0..3 {
            engine.render_block(&mut l, &mut r);
            poll(&mut h, &mut handle);
        }
        let notes = |h: &Harness| {
            let mut n: Vec<_> = h.app.project.pattern(pattern).unwrap().lanes.iter().flat_map(|l| l.notes.iter()).map(|n| (n.pitch, n.tick.0, n.duration_ticks.0)).collect();
            n.sort();
            n
        };
        let first = (60, 266 / 25, 512 / 25 - 266 / 25);
        if !then_on_again {
            assert!(h.app.record.take.is_none(), "the take ended");
            assert_eq!(notes(&h), [first], "the note before Rec off, held to it; none after");
        } else {
            // the first take ended at the off; the second started there and records the next note
            assert!(h.app.record.take.is_some(), "the second take");
            assert_eq!(notes(&h), [first], "the first take ends at the off, not with the second");
            h.app.set_record_armed(false);
            poll(&mut h, &mut handle);
            engine.render_block(&mut l, &mut r);
            poll(&mut h, &mut handle);
            assert_eq!(notes(&h), [first, (64, 522 / 25, 1280 / 25 - 522 / 25)]);
        }
    }
}

#[test]
fn a_stream_retired_with_an_end_of_recording_waiting_for_room_still_ends_the_take_there() {
    use rawdawg_audio_engine::Engine;
    use rawdawg_audio_engine::commands::EngineCommand;
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    use rawdawg_types::limits::EngineLimits;
    use rawdawg_types::units::SampleRate;
    use std::sync::atomic::Ordering::Relaxed;
    // the review's case: a held note, a full record queue, Rec off while playing (the end
    // waits for room), the transport goes on one more block, then the stream is retired. The
    // end was lost with the engine: the take ended a block later, at the engine's last clock
    let mut h = Harness::new(None);
    let ch = h.app.selected_channel.expect("a channel");
    let pattern = h.app.project.patterns[0].id;
    let limits = EngineLimits { max_control_messages_per_queue: 48, ..EngineLimits::DEFAULT };
    let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = Engine::new(SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    let mut live = handle.take_live_input().expect("one live input");
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let rate = SampleRate(48_000);
    h.app.record.armed = true;
    handle.send(EngineCommand::SetRecording(true)).unwrap();
    handle.send(EngineCommand::Play).unwrap();
    engine.render_block(&mut l, &mut r);
    let src = EventSource::MidiDevice(0);
    assert!(live.send_event(ch, TimedEvent::note_on(0, src, 0, 1, 60, 0.9), 256 + 10));
    // the start, the note and 50 CCs over five blocks fill the 48 slots (the app does not read
    // meanwhile)
    for block in 1..6u64 {
        for i in 0..10u64 {
            assert!(live.send_event(ch, TimedEvent::new(0, src, 0, EventKind::Control { cc: i as u8, value: 0.5 }), block * 256 + 20 + i));
        }
        engine.render_block(&mut l, &mut r);
    }
    // Rec off at clock 1536; the transport plays on to 1792
    h.app.record.armed = false;
    handle.send(EngineCommand::SetRecording(false)).unwrap();
    engine.render_block(&mut l, &mut r);
    assert_eq!(handle.status.pending_record_end.load(Relaxed), 1536, "the end waits for room");
    let end = crate::audio::stop_and_read(engine, &mut handle);
    assert_eq!(end.clock, 1792);
    h.app.end_midi_take(end.recorded, end.clock, rate);
    let notes: Vec<_> = h.app.project.pattern(pattern).unwrap().lanes.iter().flat_map(|l| l.notes.iter()).map(|n| (n.pitch, n.tick.0, n.duration_ticks.0)).collect();
    assert_eq!(notes, [(60, 266 / 25, 1536 / 25 - 266 / 25)], "held to Rec off, not to the engine's last block");
}

/// A real engine the test renders itself, handed to the app as its engine (`App::test_engine`):
/// the app's own handlers send to it and read its record queue.
struct RecordRig {
    engine: rawdawg_audio_engine::Engine,
    live: rawdawg_audio_engine::LiveInputSender,
    channel: rawdawg_types::ChannelId,
    pattern: rawdawg_types::PatternId,
}

impl RecordRig {
    /// The app's project compiled as plan revision 1, whose tempo the app remembers as its
    /// `recompile` does.
    fn new(h: &mut Harness) -> Self {
        let limits = rawdawg_types::limits::EngineLimits::DEFAULT;
        let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 1, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
        h.app.record.plan_tempos.remember(1, h.app.project.tempo_map().unwrap());
        let (mut engine, mut handle) = rawdawg_audio_engine::Engine::new(rawdawg_types::units::SampleRate(48_000), 256, &limits);
        engine.install_plan(plan);
        let live = handle.take_live_input().expect("one live input");
        h.app.test_engine = Some(handle);
        Self { engine, live, channel: h.app.selected_channel.expect("a channel"), pattern: h.app.project.patterns[0].id }
    }
    fn render(&mut self, blocks: usize) {
        let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
        for _ in 0..blocks {
            self.engine.render_block(&mut l, &mut r);
        }
    }
    fn note(&mut self, id: u32, pitch: u8, on: bool, stream_frame: u64) {
        let src = rawdawg_types::events::EventSource::MidiDevice(0);
        let ev = if on { rawdawg_types::events::TimedEvent::note_on(0, src, 0, id, pitch, 0.9) } else { rawdawg_types::events::TimedEvent::note_off(0, src, 0, id, pitch) };
        assert!(self.live.send_event(self.channel, ev, stream_frame));
    }
    fn notes(&self, h: &Harness) -> Vec<(u8, i64, i64)> {
        let mut n: Vec<_> = h.app.project.pattern(self.pattern).unwrap().lanes.iter().flat_map(|l| l.notes.iter()).map(|n| (n.pitch, n.tick.0, n.duration_ticks.0)).collect();
        n.sort();
        n
    }
}

#[test]
fn project_persistence_waits_for_a_recording_session_until_its_take_is_committed() {
    // owner decision 2026-12-02: project persistence and recording sessions are exclusive.
    // During a recording or its count-in, Save, Save As, Open, New and Close are refused by
    // their handlers, until the engine ended the recording and the take is committed; stopping
    // the recording is always taken
    let dir = save_as_fixture("recording-session");
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    let other = dir.join("Other.rawdawg");
    rawdawg_project::save_project_dir(&other, &rawdawg_project::Project::new_default("Other", serde_json::json!({}))).unwrap();
    let project = h.app.project.project_id;
    let refused = |h: &mut Harness, what: &str| {
        assert!(h.app.status_line.starts_with("Recording…"), "{what} was not refused: {}", h.app.status_line);
        assert_eq!(h.app.project.project_id, project, "{what} left the project");
        assert!(h.app.files.save_job.is_none(), "{what} started a save");
        h.app.status_line.clear();
    };
    let try_everything = |h: &mut Harness, rig: &mut RecordRig| {
        h.app.save_project_checked();
        refused(h, "Save");
        h.app.start_save(dir.join("Copy.rawdawg"), None);
        refused(h, "Save As");
        assert!(!dir.join("Copy.rawdawg").exists());
        h.app.request_open(other.clone());
        refused(h, "Open");
        assert!(h.app.files.open_prompt.is_none());
        h.app.open_project(other.clone());
        refused(h, "Open (after a save)");
        h.app.new_project();
        refused(h, "New");
        let _ = h.take_commands(egui::ViewportId::ROOT);
        h.close_main_window();
        assert!(h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose), "Close went on");
        assert!(!h.app.files.closing && !h.app.files.close_prompt);
        let _ = rig;
    };
    // Play with Rec on and a one-bar count-in: refused before the engine even reports it
    h.app.prefs.count_in_bars = 1;
    h.app.set_record_armed(true);
    h.app.play_pressed();
    try_everything(&mut h, &mut rig);
    // during the count-in (four beats, 375 blocks), and once recording
    rig.render(10);
    try_everything(&mut h, &mut rig);
    rig.render(370);
    rig.note(1, 60, true, 380 * 256 + 10);
    rig.render(1);
    h.app.poll_record();
    assert!(h.app.record.take.is_some(), "recording");
    try_everything(&mut h, &mut rig);
    // Rec off is taken; the engine ends the recording at its next block; then persistence goes
    // on, and the take is committed first (the check takes up what the engine recorded)
    h.app.set_record_armed(false);
    assert!(!h.app.status_line.starts_with("Saving"));
    try_everything(&mut h, &mut rig);
    rig.render(1);
    assert!(!h.app.recording_session(), "the take is in");
    assert_eq!(rig.notes(&h).len(), 1, "committed before anything else");
    h.app.new_project();
    assert_ne!(h.app.project.project_id, project, "New goes on once the take is in");
}

#[test]
fn a_close_refused_during_a_recording_is_not_taken_up_by_a_preset_save_started_in_its_frame() {
    // nothing closes on a recording: a preset save started in the frame of that close does not
    // make rawDAWg close once it is written
    let mut h = Harness::new(None);
    settle_presets(&mut h);
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 1;
    h.app.set_record_armed(true);
    h.app.play_pressed();
    rig.render(10);
    assert!(h.app.recording_session(), "counting in");
    // the preset folder held by "another window": the save waits on it, so it is still running
    // when the frame ends (unheld, its worker can write and answer within that frame)
    let other_window = rawdawg_project::preset::lock_preset_dir(&user_preset_dir(&h)).unwrap();
    type_preset_name(&mut h, "Recording Pad");
    release_save_with_close_request(&mut h);
    assert!(h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::CancelClose), "refused");
    assert!(h.app.recording_session(), "still recording");
    assert!(h.app.synth_panel.presets.save.is_some(), "the save started in that frame");
    assert!(!h.app.synth_panel.presets.close_after_save, "and the refused close does not wait for it");
    assert!(!user_preset_dir(&h).join("Recording Pad.rawdawgpreset").exists());
    drop(other_window);
    settle_presets(&mut h);
    assert!(user_preset_dir(&h).join("Recording Pad.rawdawgpreset").exists(), "the preset was written");
    assert!(!h.take_commands(egui::ViewportId::ROOT).contains(&egui::ViewportCommand::Close), "rawDAWg stays open");
    let _ = rig;
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_recording_does_not_start_while_the_project_is_being_saved() {
    use std::sync::atomic::Ordering::Relaxed;
    // owner decision 2026-12-02: while a save holds the project (as Save As does until its
    // worker is done), Rec on and Play with Rec on are refused by their handlers. This is
    // what the review's Save-and-Open case needs: no recording can begin inside the save
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.app.history.hold().expect("the save holds the project");
    h.app.set_record_armed(true);
    assert!(!h.app.record.armed, "Rec on waits for the save");
    assert!(h.app.status_line.starts_with("Saving…"));
    h.app.history.release();
    h.app.set_record_armed(true);
    assert!(h.app.record.armed);
    h.app.history.hold().expect("the save holds the project");
    h.app.play_pressed();
    rig.render(2);
    assert!(!h.app.test_engine.as_ref().unwrap().status.playing.load(Relaxed), "Play with Rec on waits for the save");
    h.app.poll_record();
    assert!(h.app.record.take.is_none() && !h.app.record.start_sent);
    // Rec off is always taken
    h.app.set_record_armed(false);
    assert!(!h.app.record.armed);
    h.app.history.release();
}

#[test]
fn a_take_keeps_the_mode_it_was_recorded_in_when_the_toolbar_switches_before_it_is_read() {
    use rawdawg_audio_engine::commands::TransportMode;
    // the review's case (6144251366): the first block records a note in Pattern mode; the
    // toolbar switches to Song before the app reads it. The take used the toolbar's mode and
    // made a Song take (a new pattern and clip) of a Pattern recording
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 0;
    let patterns = h.app.project.patterns.len();
    let clips = h.app.project.clips.len();
    h.app.set_record_armed(true);
    h.app.play_pressed();
    rig.note(1, 60, true, 50);
    rig.note(1, 60, false, 200);
    rig.render(1);
    h.app.transport_mode = TransportMode::Song;
    h.app.poll_record();
    assert!(h.app.record.take.as_ref().is_some_and(|t| t.wrap), "a Pattern take (it wraps in the pattern)");
    h.app.set_record_armed(false);
    rig.render(1);
    h.app.poll_record();
    assert!(h.app.record.take.is_none());
    assert_eq!((h.app.project.patterns.len(), h.app.project.clips.len()), (patterns, clips), "no Song take pattern or clip");
    assert_eq!(rig.notes(&h), [(60, 2, 6)], "the note in the selected pattern, where it played");
}

#[test]
fn a_take_is_read_with_the_tempo_its_recording_started_under() {
    use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
    use rawdawg_project::ClipContent;
    // the review's case (6144336559): a Song recording at 120 BPM records a note at frame
    // 24 000 (tick 960); the tempo is changed to 60 BPM before the app reads the start. The
    // take used the project's tempo then and saved the note at tick 480
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 0;
    h.app.transport_mode = TransportMode::Song;
    h.app.send(EngineCommand::SetMode(TransportMode::Song));
    h.app.set_record_armed(true);
    h.app.play_pressed();
    rig.note(1, 60, true, 24_000);
    rig.note(1, 60, false, 36_000);
    rig.render(150);
    // the edit: the project at 60 BPM, compiled as revision 2 (the engine still plays 1)
    h.app.project.tempo[0].us_per_quarter = rawdawg_types::units::UsPerQuarter(1_000_000);
    h.app.record.plan_tempos.remember(2, h.app.project.tempo_map().unwrap());
    h.app.poll_record();
    h.app.set_record_armed(false);
    rig.render(1);
    h.app.poll_record();
    let take = h.app.project.patterns.last().expect("the take");
    let clip = h.app.project.clips.iter().find(|c| matches!(c.content, ClipContent::Pattern { pattern_id, .. } if pattern_id == take.id)).expect("its clip");
    let notes: Vec<_> = take.lanes[0].notes.iter().map(|n| (clip.start_tick.0 + n.tick.0, n.duration_ticks.0)).collect();
    assert_eq!(notes, [(960, 480)], "at 120 BPM, as it was recorded");
}

#[test]
fn a_save_waits_until_the_engine_applied_a_rec_off_sent_before_its_recording_reached_the_app() {
    use rawdawg_audio_engine::commands::EngineCommand;
    // the review's case (6145160539): Play with Rec on, a note, then Rec off before the engine
    // published anything. The app saw no take, an empty record queue, no pending switch and no
    // playing status, and admitted Save As, while an engine whose callback had already taken
    // Play went on recording that block; the start it queued was read during the save and its
    // note lost. Until the engine reports it applied the Rec off (published after the block's
    // recording is queued, engine test `applied_commands_are_published_after_what_their_block_recorded`),
    // and what it recorded by then is read, the session holds
    let dir = save_as_fixture("rec-off-in-flight");
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 0;
    h.app.set_record_armed(true);
    h.app.play_pressed();
    rig.note(1, 60, true, 10);
    h.app.set_record_armed(false);
    let engine = h.app.test_engine.as_ref().unwrap();
    assert!(!engine.status.playing.load(std::sync::atomic::Ordering::Relaxed) && engine.applied() == 0, "nothing published yet");
    assert!(h.app.record.take.is_none() && !h.app.record.start_sent && h.app.record.pending.is_empty());
    h.app.start_save(dir.join("Copy.rawdawg"), None);
    assert!(h.app.status_line.starts_with("Recording…"), "Save As before the engine applied Rec off: {}", h.app.status_line);
    assert!(h.app.files.save_job.is_none() && !h.app.history.is_held(), "the save holds nothing");
    // the engine applies Play and Rec off in one block (nothing recorded): then Save As goes on
    rig.render(1);
    assert!(!h.app.recording_session(), "the engine applied everything sent");
    h.app.start_save(dir.join("Copy.rawdawg"), None);
    assert!(h.app.files.save_job.is_some(), "Save As goes on: {}", h.app.status_line);
    h.settle_trash();
    assert!(dir.join("Copy.rawdawg").exists());
    // Play with Rec on, then Stop, neither applied yet: the same (Stop is no Rec switch)
    h.app.send(EngineCommand::Stop);
    h.app.set_record_armed(true);
    rig.render(1);
    assert!(!h.app.recording_session(), "armed, stopped and applied: no session");
    h.app.play_pressed();
    h.app.send(EngineCommand::Stop);
    assert!(!h.app.record.start_sent);
    h.app.start_save(dir.join("Copy3.rawdawg"), None);
    assert!(h.app.status_line.starts_with("Recording…"), "Save As before the engine applied Stop: {}", h.app.status_line);
    rig.render(1);
    h.app.set_record_armed(false);
    rig.render(1);
    assert!(!h.app.recording_session());
    // the same with the engine's block done before Rec off: the take is committed first
    h.app.status_line.clear();
    h.app.set_record_armed(true);
    h.app.play_pressed();
    rig.render(1);
    rig.note(2, 62, true, rig.engine.status().block_start_frame.load(std::sync::atomic::Ordering::Relaxed) + 300);
    rig.render(1);
    h.app.set_record_armed(false);
    h.app.start_save(dir.join("Copy2.rawdawg"), None);
    assert!(h.app.status_line.starts_with("Recording…"), "the take is open: {}", h.app.status_line);
    rig.render(1);
    assert!(!h.app.recording_session());
    assert_eq!(rig.notes(&h).iter().map(|n| n.0).collect::<Vec<_>>(), [62], "the note recorded before Rec off is committed");
}

#[test]
fn a_close_prompt_answered_during_a_count_in_discards_and_saves_nothing() {
    // the review's case (6145421552): the close prompt opened while idle; Play with Rec on and a
    // count-in started while it was open; Discard and close removed the session's autosaves and
    // the never-saved project's folder and marked the edits saved, before the close was refused
    let base = std::env::temp_dir().join(format!("rawdawg-ui-close-count-in-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let mut h = Harness::with_recovery_dir(None, None, base.join("unsaved"));
    let mut rig = RecordRig::new(&mut h);
    add_note(&mut h, 0);
    h.frame(vec![]);
    let folder = h.app.unsaved_dir().unwrap();
    assert!(folder.join("recovery/autosave").is_dir());
    h.close_main_window();
    assert!(h.app.files.close_prompt);
    h.app.prefs.count_in_bars = 1;
    h.app.set_record_armed(true);
    h.app.play_pressed();
    rig.render(10);
    for answer in ["Discard and close", "Save and close"] {
        h.app.files.prompt_note = None;
        click(&mut h, answer);
        assert!(folder.join("recovery/autosave").is_dir(), "{answer}: the work's folder is kept");
        assert!(h.app.history.is_dirty(), "{answer}: the edits are still unsaved");
        assert!(!h.app.files.closing && h.app.files.close_prompt, "{answer}: the prompt stays");
        assert!(h.app.files.prompt_note.as_deref().is_some_and(|n| n.starts_with("Recording…")), "{answer}: says why");
        assert!(h.app.files.dialog.is_none() && h.app.files.save_job.is_none(), "{answer}: no save");
    }
    // once stopped (Space, during the count-in), Discard and close goes on
    h.key(egui::Key::Space, egui::Modifiers::NONE);
    rig.render(1);
    h.app.set_record_armed(false);
    rig.render(1);
    click(&mut h, "Discard and close");
    assert!(h.app.files.closing, "{}", h.app.status_line);
    assert!(!folder.exists(), "the discarded work's folder goes");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn stop_during_a_count_in_cancels_the_recording_and_lets_persistence_go_on() {
    use std::sync::atomic::Ordering::Relaxed;
    // the review's case (6145421552): Stop was disabled during a count-in (it looked only at
    // playing), Space pressed Play again, and the engine kept counting: at the end of the four
    // beats it played and recorded, and persistence stayed refused
    let dir = save_as_fixture("stop-count-in");
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 1;
    h.app.set_record_armed(true);
    h.frame(vec![]);
    h.app.play_pressed();
    rig.render(10);
    let engine = |h: &Harness| h.app.test_engine.as_ref().unwrap().status.clone();
    assert!(engine(&h).count_in_frames.load(Relaxed) > 0, "counting in");
    click(&mut h, "Stop");
    rig.render(1);
    assert_eq!(engine(&h).count_in_frames.load(Relaxed), 0, "the toolbar's Stop ends the count-in");
    rig.render(400);
    assert!(!engine(&h).playing.load(Relaxed), "nothing plays after the count-in's end");
    h.frame(vec![]);
    assert!(h.app.record.take.is_none(), "nothing recorded");
    assert!(!h.app.recording_session(), "Rec stays armed, nothing records");
    h.app.start_save(dir.join("Copy.rawdawg"), None);
    assert!(h.app.files.save_job.is_some(), "Save As goes on: {}", h.app.status_line);
    h.settle_trash();
    // Space stops a count-in too
    h.app.play_pressed();
    rig.render(10);
    h.frame(vec![]);
    h.key(egui::Key::Space, egui::Modifiers::NONE);
    rig.render(400);
    assert!(!engine(&h).playing.load(Relaxed) && engine(&h).count_in_frames.load(Relaxed) == 0, "Space stopped it");
    h.frame(vec![]);
    assert!(!h.app.recording_session());
}

#[test]
fn a_stop_the_full_command_queue_refused_still_cancels_the_count_in_without_a_second_click() {
    use rawdawg_audio_engine::commands::EngineCommand;
    use std::sync::atomic::Ordering::Relaxed;
    // the review's case (6145569530): an armed count-in, the engine's command queue full, one
    // click on Stop. The refused Stop was dropped: the count-in ran out, playback and recording
    // started, and persistence stayed refused
    let dir = save_as_fixture("stop-queue-full");
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 1;
    h.app.set_record_armed(true);
    h.app.play_pressed();
    rig.render(10);
    h.frame(vec![]);
    let fill = |h: &mut Harness| {
        let engine = h.app.test_engine.as_mut().unwrap();
        while engine.send(EngineCommand::SetMetronome(false)).is_ok() {}
    };
    fill(&mut h);
    click(&mut h, "Stop");
    assert_eq!(h.app.record.pending.commands(), [EngineCommand::Stop], "refused: kept");
    // the engine takes its queue; the next frames send the Stop; past the count-in's end
    // nothing plays or records, and Save As goes on
    for _ in 0..20 {
        rig.render(20);
        h.frame(vec![]);
    }
    assert!(h.app.record.pending.is_empty(), "delivered");
    let status = h.app.test_engine.as_ref().unwrap().status.clone();
    assert!(!status.playing.load(Relaxed) && status.count_in_frames.load(Relaxed) == 0, "the count-in was stopped");
    assert!(h.app.record.take.is_none() && !h.app.recording_session(), "nothing recorded, no session");
    h.app.start_save(dir.join("Copy.rawdawg"), None);
    assert!(h.app.files.save_job.is_some(), "Save As goes on: {}", h.app.status_line);
    h.settle_trash();
    // in order: Stop then Play, both refused, reach the engine as clicked (a new count-in, not
    // a stopped one)
    h.app.play_pressed();
    rig.render(10);
    h.frame(vec![]);
    fill(&mut h);
    click(&mut h, "Stop");
    h.app.play_pressed();
    assert_eq!(h.app.record.pending.commands(), [EngineCommand::Stop, EngineCommand::PlayWithCountInBars { bars: 1 }]);
    for _ in 0..4 {
        rig.render(10);
        h.frame(vec![]);
    }
    assert!(h.app.record.pending.is_empty());
    let left = status.count_in_frames.load(Relaxed);
    assert!(left > 96_000 - 40 * 256, "a new count-in, started after the Stop: {left}");
    // Rec on and Play both refused, the engine still taking nothing: the recording waits to
    // start, and Save As waits for it
    h.app.send(EngineCommand::Stop);
    h.app.set_record_armed(false);
    rig.render(2);
    h.frame(vec![]);
    assert!(!h.app.recording_session());
    fill(&mut h);
    h.app.set_record_armed(true);
    h.app.play_pressed();
    h.frame(vec![]);
    h.frame(vec![]);
    h.app.status_line.clear();
    h.app.start_save(dir.join("Copy2.rawdawg"), None);
    assert!(h.app.status_line.starts_with("Recording…"), "a recording waiting to start: {}", h.app.status_line);
    // bounded: while the engine takes nothing, clicks past the limit are refused and say so
    while h.app.record.pending.commands().len() < super::recording::PendingTransport::MAX {
        assert!(h.app.send(EngineCommand::Pause));
    }
    assert!(!h.app.send(EngineCommand::Stop), "one too many");
    assert!(h.app.status_line.starts_with("The audio engine is not taking commands"));
}

#[test]
fn a_seek_after_a_stop_the_busy_engine_refused_is_not_undone_by_it() {
    use rawdawg_audio_engine::commands::EngineCommand;
    use std::sync::atomic::Ordering::Relaxed;
    // the review's case (6145736034): playing, the command queue full, Stop clicked (it waits);
    // a block frees room, and a ruler click's seek went straight in ahead of the waiting Stop,
    // which then set the playhead back to 0
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.app.play_pressed();
    rig.render(4);
    h.frame(vec![]);
    let status = h.app.test_engine.as_ref().unwrap().status.clone();
    assert!(status.playing.load(Relaxed));
    let engine = h.app.test_engine.as_mut().unwrap();
    while engine.send(EngineCommand::SetMetronome(false)).is_ok() {}
    click(&mut h, "Stop");
    assert_eq!(h.app.record.pending.commands(), [EngineCommand::Stop], "refused: waits");
    // the callback frees room before the app retries; the ruler click comes then (its seek
    // follows the Stop into the engine, never ahead of it)
    rig.render(1);
    h.app.seek(960);
    for _ in 0..40 {
        rig.render(1);
        h.frame(vec![]);
    }
    assert!(h.app.record.pending.is_empty());
    assert!(!status.playing.load(Relaxed), "stopped");
    assert_eq!(status.position_tick.load(Relaxed), 960, "the playhead where it was clicked, after the Stop");
    // a ruler drag while the engine is busy waits as one seek, to where it ended
    let engine = h.app.test_engine.as_mut().unwrap();
    while engine.send(EngineCommand::SetMetronome(false)).is_ok() {}
    for t in [100, 200, 300] {
        h.app.seek(t);
    }
    assert_eq!(h.app.record.pending.commands(), [EngineCommand::SeekTick(300)]);
}

#[test]
fn a_mode_click_the_busy_engine_refused_leaves_the_toolbar_in_the_engines_mode() {
    use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
    use std::sync::atomic::Ordering::Relaxed;
    // the review's case (6145736034): the backlog full, a click on the mode toggle was
    // refused, yet the toolbar showed Song while the engine stayed in Pattern (and recorded
    // Pattern takes under a toolbar saying Song)
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.frame(vec![]);
    let engine = h.app.test_engine.as_mut().unwrap();
    while engine.send(EngineCommand::SetMetronome(false)).is_ok() {}
    while h.app.record.pending.commands().len() < super::recording::PendingTransport::MAX {
        assert!(h.app.send(EngineCommand::Pause));
    }
    // the toolbar's mode toggle (the leftmost "Pattern": the editor's tabs say it too)
    let toggle = |h: &mut Harness| {
        h.frame(vec![]);
        let r = h.drawn_nodes().into_iter().filter(|(t, _)| t == "Pattern" || t == "Song").map(|(_, r)| r).min_by(|a, b| a.left().total_cmp(&b.left())).expect("the mode toggle");
        h.click_at(r.center(), egui::PointerButton::Primary);
    };
    toggle(&mut h);
    assert!(h.app.status_line.starts_with("The audio engine is not taking commands"), "{}", h.app.status_line);
    assert_eq!(h.app.transport_mode, TransportMode::Pattern, "the refused click changed nothing");
    let status = h.app.test_engine.as_ref().unwrap().status.clone();
    for _ in 0..40 {
        rig.render(1);
        h.frame(vec![]);
    }
    assert!(h.app.record.pending.is_empty());
    assert_eq!(status.mode.load(Relaxed), TransportMode::Pattern as u8, "the engine in the toolbar's mode");
    // once the engine takes commands again, the click switches both
    toggle(&mut h);
    rig.render(1);
    h.frame(vec![]);
    assert_eq!(h.app.transport_mode, TransportMode::Song);
    assert_eq!(status.mode.load(Relaxed), TransportMode::Song as u8);
}

#[test]
fn a_pattern_take_after_a_seek_lands_where_the_pattern_played_despite_a_song_tempo_change() {
    // the review's case (6146045732): 120 BPM from tick 0 and 60 BPM from tick 960; in Pattern
    // mode a seek to tick 1 920 took the engine to frame 72 000 (the song's map), where the
    // Pattern take, read at the tempo of tick 0, saw tick 2 880: a note played on the first
    // frame was saved there
    let mut h = Harness::new(None);
    h.app.project.tempo.push(rawdawg_project::TempoPoint { tick: rawdawg_types::units::Tick(960), us_per_quarter: rawdawg_types::units::UsPerQuarter(1_000_000) });
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 0;
    h.app.seek(1920);
    h.app.set_record_armed(true);
    h.app.play_pressed();
    rig.note(1, 60, true, 0);
    rig.note(1, 60, false, 2400);
    rig.render(20);
    h.app.poll_record();
    h.app.set_record_armed(false);
    rig.render(1);
    h.app.poll_record();
    assert_eq!(rig.notes(&h), [(60, 1920, 96)], "on the tick the pattern played, at 120 BPM");
}

#[test]
fn a_one_bar_count_in_after_a_meter_change_is_one_bar_of_the_meter_where_playback_starts() {
    use std::sync::atomic::Ordering::Relaxed;
    // the review's case (6154311609): a bar of 7/8 then 4/4 from tick 3 360; seek to the 4/4
    // downbeat, a one-bar count-in, Rec on, Play. The app sent seven beats (the first meter's
    // numerator) and the engine counted seven quarters: 3.5 s instead of 2 at 120 BPM
    let mut h = Harness::new(None);
    h.app.project.patterns[0].length_ticks = rawdawg_types::units::Tick(3840 * 4);
    h.app.project.meter = vec![
        rawdawg_project::MeterPoint { tick: rawdawg_types::units::Tick(0), numerator: 7, denominator: 8 },
        rawdawg_project::MeterPoint { tick: rawdawg_types::units::Tick(3360), numerator: 4, denominator: 4 },
    ];
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 1;
    h.app.seek(3360);
    h.app.set_record_armed(true);
    h.app.play_pressed();
    let status = h.app.test_engine.as_ref().unwrap().status.clone();
    // four quarters: 96 000 frames, 375 blocks; playback starts with the last one's end
    rig.render(374);
    assert!(status.count_in_frames.load(Relaxed) > 0 && !status.playing.load(Relaxed), "still counting in");
    rig.render(1);
    assert!(status.playing.load(Relaxed), "the count-in was one bar of 4/4");
    assert_eq!(status.count_in_frames.load(Relaxed), 0);
    h.app.set_record_armed(false);
}

/// A processor that keeps the note and controller events it was given, with the project
/// frame each played on.
struct EventSpy(std::sync::Arc<std::sync::Mutex<Vec<(i64, rawdawg_types::events::EventKind)>>>);

impl rawdawg_dsp::processor::Processor for EventSpy {
    fn type_id(&self) -> &'static str {
        "test.event_spy"
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn descriptors(&self) -> &'static [rawdawg_types::params::ParamDescriptor] {
        &[]
    }
    fn prepare(&mut self, _spec: &rawdawg_dsp::processor::PrepareSpec) -> Result<(), rawdawg_dsp::processor::PrepareError> {
        Ok(())
    }
    fn process(&mut self, ctx: &mut rawdawg_dsp::processor::ProcessContext<'_>) {
        use rawdawg_types::events::EventKind;
        let mut seen = self.0.lock().unwrap();
        for e in ctx.events.iter() {
            if matches!(e.kind, EventKind::NoteOn { .. } | EventKind::NoteOff { .. } | EventKind::PitchBend { .. }) {
                seen.push((ctx.transport.block_start_frame + i64::from(e.frame), e.kind));
            }
        }
    }
    fn reset(&mut self) {}
    fn param(&self, _id: rawdawg_types::ParamId) -> Option<f32> {
        None
    }
    fn set_param(&mut self, _id: rawdawg_types::ParamId, _normalized: f32) -> bool {
        false
    }
    fn save_state(&self) -> Vec<u8> {
        Vec::new()
    }
    fn load_state(&mut self, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn all_notes_off_from_one_device_ends_only_its_notes_in_the_take_and_its_playback() {
    use rawdawg_audio_engine::commands::EngineCommand;
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    // review 6163609630: two devices hold notes on one rack channel and MIDI channel; device A
    // sends All Notes Off (CC 123). Live it ends A's note only. The take ended A's note there
    // but also kept the CC 123, which replays with the one playback source and ended B's note
    // too. Recorded, committed, played back: B's note lasts to its own note-off
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 0;
    h.app.set_record_armed(true);
    h.app.play_pressed();
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    assert!(rig.live.send_event(rig.channel, TimedEvent::note_on(0, a, 0, 1, 60, 0.9), 2_500));
    assert!(rig.live.send_event(rig.channel, TimedEvent::note_on(0, b, 0, 1, 64, 0.9), 2_500));
    assert!(rig.live.send_event(rig.channel, TimedEvent::new(0, a, 0, EventKind::Control { cc: 123, value: 0.0 }), 12_500));
    assert!(rig.live.send_event(rig.channel, TimedEvent::note_off(0, a, 0, 1, 60), 25_000));
    assert!(rig.live.send_event(rig.channel, TimedEvent::note_off(0, b, 0, 1, 64), 25_000));
    rig.render(110);
    h.app.poll_record();
    h.app.set_record_armed(false);
    rig.render(1);
    h.app.poll_record();
    assert_eq!(rig.notes(&h), vec![(60, 100, 400), (64, 100, 900)], "A's note ends at the CC 123, B's at its key");
    let lane = h.app.project.pattern(rig.pattern).unwrap().lanes.iter().find(|l| !l.notes.is_empty()).expect("the take");
    assert!(lane.controllers.is_empty(), "no unscoped CC 123 kept: {:?}", lane.controllers);
    // played back
    let limits = rawdawg_types::limits::EngineLimits::DEFAULT;
    let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 2, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = rawdawg_audio_engine::Engine::new(rawdawg_types::units::SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    let ci = h.app.project.channels.iter().position(|c| c.id == rig.channel).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(1024)));
    engine.plan_mut().channels[ci].processor = Box::new(EventSpy(seen.clone()));
    handle.send(EngineCommand::Play).unwrap();
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    for _ in 0..110 {
        engine.render_block(&mut l, &mut r);
    }
    let events: Vec<(i64, String)> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(f, k)| {
            (
                *f,
                match k {
                    EventKind::NoteOn { pitch, .. } => format!("on {pitch}"),
                    EventKind::NoteOff { pitch, .. } => format!("off {pitch}"),
                    other => format!("{other:?}"),
                },
            )
        })
        .collect();
    let want: Vec<(i64, String)> = [(2_500, "on 60"), (2_500, "on 64"), (12_500, "off 60"), (25_000, "off 64")].iter().map(|(f, s)| (*f, s.to_string())).collect();
    assert_eq!(events, want, "B's note plays to its key");
}

#[test]
fn a_take_keeps_the_pedal_lift_of_a_cancelled_device_and_replays_its_next_note_unheld() {
    use rawdawg_audio_engine::commands::EngineCommand;
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    // review 6164276117: a device pressed the sustain pedal, then was cancelled (unplugged and
    // plugged back, a flood) without a pedal-up. The engine's cancellation lifts its pedal in
    // the instrument, so its next note ends at its key; the take kept the pedal-down alone and
    // replay held that note. Recorded, committed, replayed on the native synth
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 0;
    h.app.set_record_armed(true);
    h.app.play_pressed();
    let src = EventSource::MidiDevice(0);
    assert!(rig.live.send_event(rig.channel, TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value: 1.0 }), 2_500));
    rig.note(1, 60, true, 2_500);
    rig.note(1, 60, false, 5_000);
    rig.render(30);
    assert!(rig.live.send_cancel(src));
    rig.render(10);
    rig.note(2, 64, true, 12_500);
    rig.note(2, 64, false, 15_000);
    rig.render(170);
    h.app.poll_record();
    h.app.set_record_armed(false);
    rig.render(1);
    h.app.poll_record();
    let lane = h.app.project.pattern(rig.pattern).unwrap().lanes.iter().find(|l| !l.notes.is_empty()).expect("the take");
    let pedal: Vec<f32> = lane.controllers.iter().filter_map(|c| if let rawdawg_project::ControllerKind::Cc { cc: 64, value } = c.kind { Some(value) } else { None }).collect();
    assert_eq!(pedal, vec![1.0, 0.0], "the cancellation's lift is kept");
    // replayed on the native synth: the second note ends at its key (plus the release), not held
    let limits = rawdawg_types::limits::EngineLimits::DEFAULT;
    let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 2, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = rawdawg_audio_engine::Engine::new(rawdawg_types::units::SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    handle.send(EngineCommand::Play).unwrap();
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut peaks = Vec::new();
    for _ in 0..170 {
        engine.render_block(&mut l, &mut r);
        peaks.push(l.iter().fold(0.0f32, |p, v| p.max(v.abs())));
    }
    // blocks 52..58 hold frames 13 312..15 104: the second note sounds; from block 120 (frame
    // 30 720, more than 15 000 plus the release) it is silent
    assert!(peaks[52..58].iter().any(|p| *p > 0.01), "the second note sounds");
    assert!(peaks[120..].iter().all(|p| *p < 1e-4), "the second note was held past its key: {:?}", &peaks[120..125]);
}

/// Record live events (each at its stream frame; a `None` event cancels the device then) into
/// the app's pattern with the native synth, commit the take, and return the block peaks heard
/// live while recording and those of the committed pattern played back from its start.
fn record_and_replay(h: &mut Harness, events: &[(Option<rawdawg_types::events::TimedEvent>, rawdawg_types::events::EventSource, u64)], blocks: usize) -> (Vec<f32>, Vec<f32>) {
    record_and_replay_after(h, events, blocks, 0)
}

/// [`record_and_replay`] after a count-in of `count_in_blocks` blocks (one bar at 120 BPM is
/// 375): the events' frames count from the count-in's start, the live peaks returned from the
/// recording's start, where the replay starts.
fn record_and_replay_after(
    h: &mut Harness,
    events: &[(Option<rawdawg_types::events::TimedEvent>, rawdawg_types::events::EventSource, u64)],
    blocks: usize,
    count_in_blocks: usize,
) -> (Vec<f32>, Vec<f32>) {
    use rawdawg_audio_engine::commands::EngineCommand;
    let mut rig = RecordRig::new(h);
    h.app.prefs.count_in_bars = (count_in_blocks / 375) as u32;
    h.app.set_record_armed(true);
    h.app.play_pressed();
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut live = Vec::new();
    let mut sent = 0;
    for block in 0..count_in_blocks + blocks {
        let end = (block as u64 + 1) * 256;
        while sent < events.len() && events[sent].2 < end + 256 {
            match events[sent].0 {
                Some(ev) => assert!(rig.live.send_event(rig.channel, ev, events[sent].2)),
                None => assert!(rig.live.send_cancel(events[sent].1)),
            }
            sent += 1;
        }
        rig.engine.render_block(&mut l, &mut r);
        if block >= count_in_blocks {
            live.push(l.iter().fold(0.0f32, |p, v| p.max(v.abs())));
        }
    }
    h.app.poll_record();
    h.app.set_record_armed(false);
    rig.render(1);
    h.app.poll_record();
    let limits = rawdawg_types::limits::EngineLimits::DEFAULT;
    let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 2, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = rawdawg_audio_engine::Engine::new(rawdawg_types::units::SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    handle.send(EngineCommand::Play).unwrap();
    let mut replay = Vec::new();
    for _ in 0..blocks {
        engine.render_block(&mut l, &mut r);
        replay.push(l.iter().fold(0.0f32, |p, v| p.max(v.abs())));
    }
    (live, replay)
}

/// The blocks where something sounds (a peak above -60 dB).
fn sounding(peaks: &[f32]) -> Vec<bool> {
    peaks.iter().map(|p| *p > 1e-3).collect()
}

#[test]
fn a_take_replays_the_sustain_pedal_as_it_was_heard_live() {
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    // ADR 0012 (owner decision on reviews 6164028285..6164523843): one sustain pedal per MIDI
    // channel, whoever presses it, live and in replay, so a take replays as it was heard. At
    // 120 BPM a tick is 25 frames
    let (a, b) = (EventSource::MidiDevice(0), EventSource::MidiDevice(1));
    let pedal = |src, value| Some(TimedEvent::new(0, src, 0, EventKind::Control { cc: 64, value }));
    let on = |src, id, pitch| Some(TimedEvent::note_on(0, src, 0, id, pitch, 0.9));
    let off = |src, id, pitch| Some(TimedEvent::note_off(0, src, 0, id, pitch));
    let ctl = |tick: i64, value| rawdawg_project::ControllerEvent {
        id: rawdawg_types::ControllerEventId::new(),
        tick: rawdawg_types::units::Tick(tick),
        channel: 0,
        kind: rawdawg_project::ControllerKind::Cc { cc: 64, value },
    };
    let compare = |what: &str, live: &[f32], replay: &[f32]| {
        assert!(live.iter().any(|p| *p > 0.01), "{what}: something was played");
        let (l, r) = (sounding(live), sounding(replay));
        let differ: Vec<usize> = (0..l.len()).filter(|i| l[*i] != r[*i]).collect();
        assert!(differ.is_empty(), "{what}: replay differs from what was heard in blocks {differ:?}");
    };

    // two devices on one channel, only A pedals; B's key comes up before A lifts the pedal:
    // the one pedal holds B's note too, live and in replay
    let mut h = Harness::new(None);
    let (live, replay) = record_and_replay(
        &mut h,
        &[(pedal(a, 1.0), a, 2_500), (on(a, 1, 60), a, 2_500), (on(b, 1, 64), b, 2_500), (off(a, 1, 60), a, 7_500), (off(b, 1, 64), b, 12_500), (pedal(a, 0.0), a, 25_000)],
        160,
    );
    compare("one pedal, two devices", &live, &replay);
    assert!(sounding(&live)[90], "the pedal holds both notes to its lift (block 90, frame 23 040)");

    // review 6164523843: an overdub onto a pattern whose pedal is down from tick 100 to 900. B
    // presses and lifts (ticks 120, 150), A presses (190), plays a note (240 to 300) and lifts
    // (500). Replay matches what was heard
    let mut h = Harness::new(None);
    let channel = h.app.selected_channel.expect("a channel");
    h.app.project.patterns[0].lanes.iter_mut().find(|l| l.channel_id == channel).expect("its lane").controllers = vec![ctl(100, 1.0), ctl(900, 0.0)];
    let (live, replay) = record_and_replay(
        &mut h,
        &[(pedal(b, 1.0), b, 3_000), (pedal(b, 0.0), b, 3_750), (pedal(a, 1.0), a, 4_750), (on(a, 1, 60), a, 6_000), (off(a, 1, 60), a, 7_500), (pedal(a, 0.0), a, 12_500)],
        160,
    );
    compare("overdub onto a pattern's pedal", &live, &replay);

    // two devices press the pedal, A plays, B is cancelled (unplugged) while A's pedal is down
    // (review 6164383209): A pressed it last, it holds A's note to A's lift, live and in replay
    let mut h = Harness::new(None);
    let (live, replay) = record_and_replay(
        &mut h,
        &[(pedal(b, 1.0), b, 2_500), (pedal(a, 1.0), a, 5_000), (on(a, 1, 60), a, 7_500), (off(a, 1, 60), a, 10_000), (None, b, 12_800), (pedal(a, 0.0), a, 25_000)],
        160,
    );
    compare("another device cancelled", &live, &replay);
    assert!(sounding(&replay)[90], "held to A's lift");

    // review 6165370230: B presses the pedal, A and B each play and release a note, A is
    // cancelled while B's pedal is down, B lifts it later. The cancellation is a note off for
    // A's notes, so B's pedal holds them as it holds B's, live and in replay
    let mut h = Harness::new(None);
    let (live, replay) = record_and_replay(
        &mut h,
        &[
            (pedal(b, 1.0), b, 2_500),
            (on(a, 1, 60), a, 5_000),
            (on(b, 1, 64), b, 5_000),
            (off(a, 1, 60), a, 7_500),
            (off(b, 1, 64), b, 7_500),
            (None, a, 12_800),
            (pedal(b, 0.0), b, 25_000),
        ],
        160,
    );
    compare("the cancelled device's notes under another device's pedal", &live, &replay);
    assert!(sounding(&live)[90], "held to B's lift");

    // review 6177186418: in one block A's pedal-down is queued for offset 192, then B's for
    // offset 32. B presses first, A last: A's cancellation in the next block lifts the pedal,
    // and B's note after it ends at its key. The take took the events as queued (B last) and
    // kept the pedal down in replay
    let mut h = Harness::new(None);
    let (live, replay) = record_and_replay(
        &mut h,
        &[(pedal(a, 1.0), a, 10 * 256 + 192), (pedal(b, 1.0), b, 10 * 256 + 32), (None, a, 12 * 256), (on(b, 1, 64), b, 14_000), (off(b, 1, 64), b, 16_000)],
        160,
    );
    compare("pedals pressed in one block out of arrival order", &live, &replay);
    assert!(!sounding(&live)[110], "B's note ends at its key once A's cancellation lifted the pedal");
}

#[test]
fn a_take_holds_the_events_played_while_recording_not_a_pedal_held_from_before() {
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    // the recorder captures events, not inferred state (owner decision on review 6180048666,
    // ADR 0012). The pedal is pressed during the count-in and held as recording starts; then a
    // note, its key-up and the pedal's lift. The take is what was played while recording: the
    // note and the lift, no pedal-down made up for its start (reviews 6177186418 to 6180048666
    // each found a case where a made-up one was wrong). In replay the note ends at its key
    let a = EventSource::MidiDevice(0);
    let pedal = |value| Some(TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value }));
    let mut h = Harness::new(None);
    let channel = h.app.selected_channel.expect("a channel");
    let (live, replay) = record_and_replay_after(
        &mut h,
        &[
            (pedal(1.0), a, 5_000),
            (Some(TimedEvent::note_on(0, a, 0, 1, 60, 0.9)), a, 96_000 + 5_000),
            (Some(TimedEvent::note_off(0, a, 0, 1, 60)), a, 96_000 + 7_500),
            (pedal(0.0), a, 96_000 + 25_000),
        ],
        160,
        375,
    );
    let lane = h.app.project.patterns[0].lanes.iter().find(|l| l.channel_id == channel).expect("its lane");
    let pedals: Vec<(i64, f32)> = lane
        .controllers
        .iter()
        .filter_map(|c| match c.kind {
            rawdawg_project::ControllerKind::Cc { cc: 64, value } => Some((c.tick.0, value)),
            _ => None,
        })
        .collect();
    assert_eq!(pedals, vec![(1_000, 0.0)], "the lift played at frame 25 000 of the take (tick 1 000), and no other pedal event");
    assert_eq!(lane.notes.iter().map(|n| (n.tick.0, n.duration_ticks.0, n.pitch)).collect::<Vec<_>>(), vec![(200, 100, 60)], "the note as played");
    assert!(sounding(&live)[90], "live: the pedal held from the count-in holds the note to its lift");
    assert!(sounding(&replay)[25] && !sounding(&replay)[90], "replayed: the note sounds and ends at its key");
}

#[test]
fn an_overdub_across_a_loop_wrap_adds_only_what_was_played_to_a_pattern_that_lifts_its_pedal() {
    use rawdawg_audio_engine::commands::EngineCommand;
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    // review 6180048666: a 3 840-tick pattern (96 000 frames, 375 blocks of 256: the loop wraps
    // on a block's end) with its own pedal-up at tick 0. The live pedal goes down late in the
    // pattern, Rec is armed before the wrap; after it a note plays at tick 100, its key comes up
    // at 200 and the pedal lifts at 700. The pattern's pedal-up at tick 0 lifted the pedal live,
    // so the note ended at its key. The take used to add a pedal-down at tick 0 (sampled at the
    // wrap, before the pattern's lift played), which held the note in replay. It adds only what
    // was played: the note and the pedal's lift
    let mut h = Harness::new(None);
    let a = EventSource::MidiDevice(0);
    let channel = h.app.selected_channel.expect("a channel");
    h.app.project.patterns[0].lanes.iter_mut().find(|l| l.channel_id == channel).expect("its lane").controllers = vec![rawdawg_project::ControllerEvent {
        id: rawdawg_types::ControllerEventId::new(),
        tick: rawdawg_types::units::Tick(0),
        channel: 0,
        kind: rawdawg_project::ControllerKind::Cc { cc: 64, value: 0.0 },
    }];
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 0;
    let pedal = |value| TimedEvent::new(0, a, 0, EventKind::Control { cc: 64, value });
    let lane_pedals = |h: &Harness| -> Vec<(i64, f32)> {
        let lane = h.app.project.patterns[0].lanes.iter().find(|l| l.channel_id == channel).expect("its lane");
        let mut pedals: Vec<(i64, f32)> = lane
            .controllers
            .iter()
            .filter_map(|c| match c.kind {
                rawdawg_project::ControllerKind::Cc { cc: 64, value } => Some((c.tick.0, value)),
                _ => None,
            })
            .collect();
        pedals.sort_by_key(|x| x.0);
        pedals
    };
    h.app.play_pressed();
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    let mut live = Vec::new();
    let mut block = |rig: &mut RecordRig, live: &mut Vec<f32>| {
        rig.engine.render_block(&mut l, &mut r);
        live.push(l.iter().fold(0.0f32, |p, v| p.max(v.abs())));
    };
    for _ in 0..340 {
        block(&mut rig, &mut live);
    }
    assert!(rig.live.send_event(rig.channel, pedal(1.0), 88_000));
    for _ in 340..361 {
        block(&mut rig, &mut live);
    }
    h.app.set_record_armed(true);
    let wrap = 96_000;
    rig.note(1, 60, true, wrap + 2_500);
    rig.note(1, 60, false, wrap + 5_000);
    assert!(rig.live.send_event(rig.channel, pedal(0.0), wrap + 17_500));
    for _ in 0..134 {
        block(&mut rig, &mut live);
    }
    h.app.poll_record();
    h.app.set_record_armed(false);
    rig.render(1);
    h.app.poll_record();
    assert_eq!(lane_pedals(&h), vec![(0, 0.0), (700, 0.0)], "the pattern's own pedal-up and the lift that was played: no pedal-down made up");
    let after_wrap = &live[375..];
    assert!(sounding(after_wrap)[15] && !sounding(after_wrap)[70], "live: the pattern lifted the pedal at tick 0, the note ends at its key");
    let limits = rawdawg_types::limits::EngineLimits::DEFAULT;
    let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 2, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = rawdawg_audio_engine::Engine::new(rawdawg_types::units::SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    handle.send(EngineCommand::Play).unwrap();
    let mut replay = Vec::new();
    for _ in 0..after_wrap.len() {
        engine.render_block(&mut l, &mut r);
        replay.push(l.iter().fold(0.0f32, |p, v| p.max(v.abs())));
    }
    let (heard, replayed) = (sounding(after_wrap), sounding(&replay));
    let differ: Vec<usize> = (0..heard.len()).filter(|i| heard[*i] != replayed[*i]).collect();
    assert!(differ.is_empty(), "replayed from tick 0, the pass after the wrap differs from what was heard in blocks {differ:?}");
}

#[test]
fn a_recorded_pitch_bend_is_committed_and_played_back_with_its_note() {
    use rawdawg_audio_engine::commands::EngineCommand;
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    // the review's case (6155028980): a held note bent halfway while recorded; the take kept
    // the bend in the pattern's expression lane, but playback never sent it: the note replayed
    // unbent. Recorded at 120 BPM, 48 kHz (25 frames a tick), committed, compiled, played back
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 0;
    h.app.set_record_armed(true);
    h.app.play_pressed();
    let src = EventSource::MidiDevice(0);
    rig.note(1, 60, true, 2_500);
    assert!(rig.live.send_event(rig.channel, TimedEvent::new(0, src, 0, EventKind::PitchBend { value: 0.5 }), 12_500));
    rig.note(1, 60, false, 25_000);
    rig.render(110);
    h.app.poll_record();
    h.app.set_record_armed(false);
    rig.render(1);
    h.app.poll_record();
    let lane = h.app.project.pattern(rig.pattern).unwrap().lanes.iter().find(|l| !l.notes.is_empty()).expect("the take");
    assert_eq!((lane.notes[0].tick.0, lane.controllers.iter().map(|c| c.tick.0).collect::<Vec<_>>()), (100, vec![500]), "committed");
    // played back: the note, the bend between its on and off, at the frames they were played
    let limits = rawdawg_types::limits::EngineLimits::DEFAULT;
    let plan = rawdawg_audio_engine::plan::compile(&h.app.project, 2, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan;
    let (mut engine, mut handle) = rawdawg_audio_engine::Engine::new(rawdawg_types::units::SampleRate(48_000), 256, &limits);
    engine.install_plan(plan);
    let ci = h.app.project.channels.iter().position(|c| c.id == rig.channel).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::with_capacity(1024)));
    engine.plan_mut().channels[ci].processor = Box::new(EventSpy(seen.clone()));
    handle.send(EngineCommand::Play).unwrap();
    let (mut l, mut r) = (vec![0.0f32; 256], vec![0.0f32; 256]);
    for _ in 0..110 {
        engine.render_block(&mut l, &mut r);
    }
    let events: Vec<(i64, &str)> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(f, k)| {
            (
                *f,
                match k {
                    EventKind::NoteOn { .. } => "on",
                    EventKind::NoteOff { .. } => "off",
                    _ => "bend",
                },
            )
        })
        .collect();
    assert_eq!(events, [(2_500, "on"), (12_500, "bend"), (25_000, "off")], "replayed with its bend");
    assert!(seen.lock().unwrap().iter().any(|(_, k)| *k == EventKind::PitchBend { value: 0.5 }));
}

#[test]
fn splitting_a_clip_keeps_which_of_two_clips_bends_at_one_frame_wins() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    use rawdawg_types::units::{SampleRate, Tick};
    // review 6159616101: two clips on one instrument bend at the same tick (600), A to 0.2 and
    // B to 0.8, with a note there. The value heard followed the project's clip order (the last
    // placed won), and Split appends the right half: [A, B] became [A-left, B, A-right] and A's
    // bend won after the split. Which wins is now the clips' tracks (the lower one) and, on one
    // track, the place of the clip a piece was split from: a split changes nothing
    for (a_track, b_track, winner) in [(0usize, 1usize, 0.8f32), (1, 0, 0.2)] {
        let mut h = Harness::new(None);
        let channel = h.app.selected_channel.expect("a channel");
        let ctl = |value: f32| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(600), channel: 0, kind: ControllerKind::PitchBend { value } };
        let mut a = h.app.project.patterns[0].clone();
        a.length_ticks = Tick(1000);
        a.lanes = vec![rawdawg_project::Lane { channel_id: channel, notes: vec![], controllers: vec![ctl(0.2)] }];
        let mut b = a.clone();
        b.id = rawdawg_types::PatternId::new();
        b.lanes[0].controllers = vec![ctl(0.8)];
        let (a_id, b_id) = (a.id, b.id);
        h.app.project.patterns = vec![a, b];
        let tracks: Vec<_> = (0..2).map(|_| rawdawg_types::TrackId::new()).collect();
        h.app.project.tracks = tracks.iter().map(|id| Track { id: *id, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None }).collect();
        let clip = |track, pattern_id| Clip {
            split_from: None,
            id: rawdawg_types::ClipId::new(),
            track_id: track,
            start_tick: Tick(0),
            length_ticks: Tick(1000),
            muted: false,
            content: ClipContent::Pattern { pattern_id, source_offset_ticks: Tick(0), looped: false },
        };
        let clip_a = clip(tracks[a_track], a_id);
        h.app.project.clips = vec![clip_a.clone(), clip(tracks[b_track], b_id)];
        let heard = |h: &Harness| {
            let song = rawdawg_audio_engine::schedule::Schedule::for_song(&h.app.project, &h.app.project.tempo_map().unwrap(), SampleRate(48_000)).unwrap();
            let at: Vec<_> = song.controllers.iter().filter(|c| c.frame == 600 * 25).map(|c| c.kind).collect();
            assert_eq!(at.len(), 1, "one bend kept at the frame: {at:?}");
            at[0]
        };
        assert_eq!(heard(&h), ControllerKind::PitchBend { value: winner }, "before the split");
        // the playlist's own Split at 480
        let mut cmds = Vec::new();
        super::playlist::split_clips_at(&mut h.app, &mut cmds, &[clip_a], 480);
        assert!(!cmds.is_empty());
        for cmd in cmds {
            h.app.apply(cmd);
        }
        assert_eq!(h.app.project.clips.len(), 3, "split: the right half appended");
        assert_eq!(heard(&h), ControllerKind::PitchBend { value: winner }, "after the split (A on track {a_track}, B on track {b_track})");
    }
}

#[test]
fn a_split_on_one_track_keeps_its_place_against_a_clip_ending_at_the_same_point() {
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Track};
    use rawdawg_types::units::{SampleRate, Tick};
    // review 6160233863: precedence followed the clip a piece was traced back to by where clips
    // stop, and another clip stopping at the same point could stand in for it. Clips [D, B, A]:
    // A and B on one track bend at 600 (0.2 and 0.8; A, later in the list, wins), D on another
    // track plays A's pattern up to 480. Split A at 480: A-left ends where D does, and A-right
    // took D's place before B: B won. The right half now goes just after the left in the list
    // and with B after A ([D, A, B]: B wins), where appending the right half would put it last
    for a_last in [true, false] {
        let mut h = Harness::new(None);
        let channel = h.app.selected_channel.expect("a channel");
        let ctl = |value: f32| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(600), channel: 0, kind: ControllerKind::PitchBend { value } };
        let mut a = h.app.project.patterns[0].clone();
        a.length_ticks = Tick(1000);
        a.lanes = vec![rawdawg_project::Lane { channel_id: channel, notes: vec![], controllers: vec![ctl(0.2)] }];
        let mut b = a.clone();
        b.id = rawdawg_types::PatternId::new();
        b.lanes[0].controllers = vec![ctl(0.8)];
        let (a_id, b_id) = (a.id, b.id);
        h.app.project.patterns = vec![a, b];
        let tracks: Vec<_> = (0..2).map(|_| rawdawg_types::TrackId::new()).collect();
        h.app.project.tracks = tracks.iter().map(|id| Track { id: *id, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None }).collect();
        let clip = |track, pattern_id, len: i64| Clip {
            split_from: None,
            id: rawdawg_types::ClipId::new(),
            track_id: track,
            start_tick: Tick(0),
            length_ticks: Tick(len),
            muted: false,
            content: ClipContent::Pattern { pattern_id, source_offset_ticks: Tick(0), looped: false },
        };
        let clip_a = clip(tracks[0], a_id, 1000);
        let clip_b = clip(tracks[0], b_id, 1000);
        h.app.project.clips = if a_last { vec![clip(tracks[1], a_id, 480), clip_b, clip_a.clone()] } else { vec![clip(tracks[1], a_id, 480), clip_a.clone(), clip_b] };
        let winner = ControllerKind::PitchBend { value: if a_last { 0.2 } else { 0.8 } };
        let heard = |h: &Harness| {
            let song = rawdawg_audio_engine::schedule::Schedule::for_song(&h.app.project, &h.app.project.tempo_map().unwrap(), SampleRate(48_000)).unwrap();
            let at: Vec<_> = song.controllers.iter().filter(|c| c.frame == 600 * 25).map(|c| c.kind).collect();
            assert_eq!(at.len(), 1, "one bend kept at the frame: {at:?}");
            at[0]
        };
        assert_eq!(heard(&h), winner, "before the split (A last: {a_last})");
        let mut cmds = Vec::new();
        super::playlist::split_clips_at(&mut h.app, &mut cmds, &[clip_a], 480);
        for cmd in cmds {
            h.app.apply(cmd);
        }
        assert_eq!(h.app.project.clips.len(), 4);
        assert_eq!(heard(&h), winner, "after the split (A last: {a_last})");
        // undone, the clips are as they were
        h.app.undo();
        assert_eq!(h.app.project.clips.len(), 3);
        assert_eq!(heard(&h), winner);
        // a clip removed and brought back by undo returns to its place in the list (not the end,
        // where it would now win)
        let order = |h: &Harness| h.app.project.clips.iter().map(|c| c.id).collect::<Vec<_>>();
        let before = order(&h);
        let removed = h.app.project.clips[1].id;
        h.app.apply(rawdawg_project::Command::RemoveClip { id: removed });
        h.app.undo();
        assert_eq!(order(&h), before, "back in its place");
        assert_eq!(heard(&h), winner, "the same clip wins");
    }
}

#[test]
fn deleting_a_channel_and_undoing_it_brings_back_its_recorded_expression() {
    use rawdawg_project::{ControllerEvent, ControllerKind, Note};
    use rawdawg_types::units::{SampleRate, Tick};
    // review 6161024506: Delete channel (undoable) restored the channel's notes but not its
    // lanes' recorded controllers: undone, the note came back without its bend and pedal
    let mut h = Harness::new(None);
    let channel = h.app.selected_channel.expect("a channel");
    let pid = h.app.project.patterns[0].id;
    let lane = h.app.project.patterns[0].lanes.iter_mut().find(|l| l.channel_id == channel).expect("its lane");
    lane.notes = vec![Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(0),
        duration_ticks: Tick(960),
        pitch: 60,
        velocity: 0.9,
        channel: 0,
    }];
    let ctl = |tick: i64, kind| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind };
    lane.controllers = vec![ctl(100, ControllerKind::PitchBend { value: 0.5 }), ctl(200, ControllerKind::Cc { cc: 64, value: 1.0 })];
    let before = lane.clone();
    let scheduled = |h: &Harness| {
        rawdawg_audio_engine::schedule::Schedule::for_pattern(&h.app.project, pid, &h.app.project.tempo_map().unwrap(), SampleRate(48_000))
            .controllers
            .iter()
            .map(|c| (c.frame, c.kind))
            .collect::<Vec<_>>()
    };
    let played = scheduled(&h);
    assert_eq!(played.len(), 2);
    // the rack's own Delete channel (undoable), then Undo
    let (cmd, _) = rawdawg_project::routing::remove_channel(&h.app.project, channel);
    h.app.apply(cmd);
    assert!(h.app.project.channel(channel).is_none(), "deleted");
    h.app.undo();
    let lane = h.app.project.patterns[0].lanes.iter().find(|l| l.channel_id == channel).expect("its lane back");
    assert_eq!((lane.notes.clone(), lane.controllers.clone()), (before.notes, before.controllers), "notes and recorded expression back");
    assert_eq!(scheduled(&h), played, "and played as before");
}

#[test]
fn a_channel_whose_shortened_pattern_kept_a_bend_is_deleted_undone_and_duplicated() {
    use rawdawg_project::{Command, ControllerEvent, ControllerKind};
    use rawdawg_types::units::Tick;
    // review 6163174319: a bend recorded in bar 2 of a pattern then shortened to bar 1 stays in
    // the lane; undoing Delete channel re-added it as a new recording, refused past the
    // pattern's end, and lost the undo. Duplicate channel (with notes) copied it the same way
    // and was refused as a whole
    let mut h = Harness::new(None);
    let channel = h.app.selected_channel.expect("a channel");
    let pid = h.app.project.patterns[0].id;
    let length = h.app.project.patterns[0].length_ticks;
    let (steps, step_ticks) = (h.app.project.patterns[0].steps, h.app.project.patterns[0].step_ticks);
    h.app.apply(Command::SetPatternLength { id: pid, length_ticks: Tick(length.0 * 2), steps: steps * 2, step_ticks });
    let bend = ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(length.0 + 480), channel: 0, kind: ControllerKind::PitchBend { value: 0.5 } };
    h.app.apply(Command::AddControllerEvents { pattern_id: pid, channel_id: channel, events: vec![bend] });
    h.app.apply(Command::SetPatternLength { id: pid, length_ticks: length, steps, step_ticks });
    let lane_of = |h: &Harness, c| h.app.project.patterns[0].lanes.iter().find(|l| l.channel_id == c).map(|l| l.controllers.clone());
    assert_eq!(lane_of(&h, channel), Some(vec![bend]), "kept past the end");
    let (cmd, _) = rawdawg_project::routing::remove_channel(&h.app.project, channel);
    h.app.apply(cmd);
    assert!(h.app.project.channel(channel).is_none(), "deleted");
    h.app.undo();
    assert_eq!(lane_of(&h, channel), Some(vec![bend]), "undone: the channel and its bend are back");
    let (cmd, copy) = crate::ui::channels::duplicate_channel(&h.app.project, channel, true).expect("a copy");
    h.app.apply(cmd);
    let copied = lane_of(&h, copy).expect("the copy has a lane");
    assert_eq!(copied.iter().map(|c| (c.tick, c.kind)).collect::<Vec<_>>(), vec![(bend.tick, bend.kind)], "the copy has the bend");
}

#[test]
fn a_take_is_read_with_its_plans_tempo_after_the_handoff_refused_many_newer_plans() {
    use rawdawg_audio_engine::commands::{EngineCommand, TransportMode};
    use rawdawg_project::ClipContent;
    // the review's case (6145160539): the handoff's slots hold plans at 120 BPM while the
    // callback is late; 32 more at 60 BPM are refused. Every compile was remembered and the
    // 32 refused ones pushed the 120 BPM tempos out: the engine then took a 120 BPM plan,
    // recorded a note at frame 24 000 with it, and the take read it at 60 BPM (tick 480, not 960)
    let mut h = Harness::new(None);
    let mut rig = RecordRig::new(&mut h);
    h.app.prefs.count_in_bars = 0;
    let limits = rawdawg_types::limits::EngineLimits::DEFAULT;
    let compile = |project: &rawdawg_project::Project, revision: u64| {
        rawdawg_audio_engine::plan::compile(project, revision, 256, &limits, &Default::default(), &rawdawg_audio_engine::NoAssets).unwrap().plan
    };
    let mut revision = 1;
    let mut accepted = Vec::new();
    loop {
        revision += 1;
        let plan = compile(&h.app.project, revision);
        let tempo = h.app.project.tempo_map().ok();
        match h.app.record.publish_plan(h.app.test_engine.as_mut().unwrap(), plan, tempo) {
            Ok(_) => accepted.push(revision),
            Err(_) => break,
        }
    }
    assert!(!accepted.is_empty());
    // the edit: the project at 60 BPM, compiled 40 times while the handoff is full
    h.app.project.tempo[0].us_per_quarter = rawdawg_types::units::UsPerQuarter(1_000_000);
    for _ in 0..40 {
        revision += 1;
        let tempo = h.app.project.tempo_map().ok();
        let refused = h.app.record.publish_plan(h.app.test_engine.as_mut().unwrap(), compile(&h.app.project, revision), tempo);
        assert!(refused.is_err(), "the handoff is full");
        h.app.poll_record();
    }
    // the callback goes on: Song, Rec on, Play, a note at frame 24 000
    h.app.transport_mode = TransportMode::Song;
    h.app.send(EngineCommand::SetMode(TransportMode::Song));
    h.app.set_record_armed(true);
    h.app.play_pressed();
    rig.note(1, 60, true, 24_000);
    rig.note(1, 60, false, 36_000);
    rig.render(150);
    h.app.poll_record();
    h.app.set_record_armed(false);
    rig.render(1);
    h.app.poll_record();
    let take = h.app.project.patterns.last().expect("the take");
    let clip = h.app.project.clips.iter().find(|c| matches!(c.content, ClipContent::Pattern { pattern_id, .. } if pattern_id == take.id)).expect("its clip");
    let notes: Vec<_> = take.lanes[0].notes.iter().map(|n| (clip.start_tick.0 + n.tick.0, n.duration_ticks.0)).collect();
    assert_eq!(notes, [(960, 480)], "at 120 BPM, the tempo of the plan it was recorded with");
    // what is kept is the plan the engine plays: the earlier ones and the refused ones are gone
    assert_eq!(h.app.record.plan_tempos.len(), 1, "only the plan playing is kept");
}

/// A synth with a full table queue, a brush's sine left waiting for it, then a preset whose wave
/// is silent imported with the panel's Import (review 6234247120).
fn a_sine_stroke_left_waiting(h: &mut Harness) -> rawdawg_types::InstanceId {
    use rawdawg_dsp::math::rms;
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    let silent = vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN];
    super::synth_panel::commit_patch(&mut h.app, instance, wavetable_sound(&base, vec![silent.clone()], 0.0));
    play_a_held_note(h);
    assert!(rms(&h.listen_loop()) < 1e-3, "silent");
    // the audio thread falls behind: the queue fills (with silence), and a stroke's sine waits
    h.audio_held = true;
    let table = h.app.synth_panel.waveform_builder().build(&silent, true);
    while h.app.table_senders.get_mut(&instance).unwrap().send(0, 0, Box::new(table.clone())).is_ok() {}
    super::waveform::apply_cycle_live(&mut h.app, instance, 0, &sine_cycle());
    instance
}

#[test]
fn a_waveform_edit_left_waiting_never_reaches_the_sound_an_import_replaced_it_with() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    let instance = a_sine_stroke_left_waiting(&mut h);
    let before = {
        let base = h.app.project.channels[0].instrument.state.clone();
        serde_json::to_vec(&base).unwrap()
    };
    super::waveform::commit_stroke(&mut h.app, instance, &before);
    // a preset file whose wave (frame 0, as the stroke's) is silent, imported with the panel
    let base = h.app.synth_mirrors[&instance].patch().clone();
    let quiet = wavetable_sound(&base, vec![vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN]], 0.0);
    let dir = user_preset_dir(&h);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("Quiet.rawdawgpreset");
    rawdawg_project::preset::write_preset(&path, &rawdawg_project::preset::PresetManifest::new_synth("Quiet", &quiet, &[]), &[]).unwrap();
    press(&mut h, "Save as preset…");
    h.app.synth_panel.presets.import_path = path.display().to_string();
    h.frame(vec![]);
    // (its button is right of its label)
    let button = h.drawn_nodes().into_iter().filter(|(t, _)| t == "Import").map(|(_, r)| r).max_by(|a, b| a.left().total_cmp(&b.left())).expect("Import");
    h.click_at(button.center(), egui::PointerButton::Primary);
    assert!(super::presets::same_sound(h.app.synth_mirrors[&instance].patch(), &quiet), "Quiet is imported");
    // the new plan installs, the UI retries what waits, the engine catches up; a fresh note
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    let heard = rms(&h.listen_loop());
    assert!(heard < 1e-3, "the imported silent wave plays, not the replaced sound's sine: {heard}");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

#[test]
fn a_waveform_edit_left_waiting_reaches_a_synth_rebuilt_while_the_stroke_goes_on() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    let instance = a_sine_stroke_left_waiting(&mut h);
    // mid-stroke, the plan builds the synth anew from the project (which has no stroke yet), as
    // when the audio device restarts
    h.app.live_fingerprints.remove(&instance);
    h.app.recompile();
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    assert!(rms(&h.listen_loop()) > 0.01, "the new synth plays the stroke's sine, which the controls show");
}

#[test]
fn a_waveform_edit_left_waiting_never_reaches_the_sound_undo_brings_back() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    let instance = a_sine_stroke_left_waiting(&mut h);
    let silent = serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap();
    super::waveform::commit_stroke(&mut h.app, instance, &silent);
    // the stroke undone before its table got through: the silent wave is back
    h.app.undo();
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    let heard = rms(&h.listen_loop());
    assert!(heard < 1e-3, "Undo's silent wave plays, not the undone stroke's sine: {heard}");
}

/// Review 6234443166: a sine left waiting for frame 2 of a three-frame wave; then a preset with
/// two silent frames is imported, whose base cycle (unused: it has frames) is that very sine.
/// The new synth plays the imported frames: Motion at 100% reads the silent frame 1.
#[test]
fn a_waveform_edit_left_waiting_never_reaches_a_frame_an_import_does_not_have() {
    use rawdawg_dsp::math::rms;
    use rawdawg_synthesizer::patch::Generator;
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    let silent = vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN];
    super::synth_panel::commit_patch(&mut h.app, instance, wavetable_sound(&base, vec![silent.clone(); 3], 1.0));
    play_a_held_note(&mut h);
    assert!(rms(&h.listen_loop()) < 1e-3, "silent");
    h.audio_held = true;
    let table = h.app.synth_panel.waveform_builder().build(&silent, true);
    while h.app.table_senders.get_mut(&instance).unwrap().send(0, 0, Box::new(table.clone())).is_ok() {}
    let before = serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap();
    h.app.synth_panel.waveform.frame = 2;
    super::waveform::apply_cycle_live(&mut h.app, instance, 0, &sine_cycle());
    super::waveform::commit_stroke(&mut h.app, instance, &before);
    // two silent frames; the base cycle is the sine
    let mut two = wavetable_sound(&base, vec![silent.clone(); 2], 1.0);
    two.layers[0].generator = Generator::Wavetable { cycle: sine_cycle(), remove_dc: true, frames: vec![silent.clone(); 2], position: 1.0 };
    let dir = user_preset_dir(&h);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("Two.rawdawgpreset");
    rawdawg_project::preset::write_preset(&path, &rawdawg_project::preset::PresetManifest::new_synth("Two", &two, &[]), &[]).unwrap();
    press(&mut h, "Save as preset…");
    h.app.synth_panel.presets.import_path = path.display().to_string();
    h.frame(vec![]);
    let button = h.drawn_nodes().into_iter().filter(|(t, _)| t == "Import").map(|(_, r)| r).max_by(|a, b| a.left().total_cmp(&b.left())).expect("Import");
    h.click_at(button.center(), egui::PointerButton::Primary);
    assert!(super::presets::same_sound(h.app.synth_mirrors[&instance].patch(), &two), "Two is imported");
    // its synth is built (the engine has not taken it yet): the UI's retries send it nothing (the
    // synth would refuse a frame it does not have too)
    for _ in 0..3 {
        h.frame(vec![]);
    }
    assert_eq!(h.app.table_senders.get(&instance).map(|s| s.pending()), Some(0), "nothing sent to the imported sound's synth");
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    let heard = rms(&h.listen_loop());
    assert!(heard < 1e-3, "the imported silent frames play, not the sine on the last one: {heard}");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// Review 6234443166: a waveform edit waiting for the synth (its table queue full) while a
/// recovery autosave of the sound before it is compared. The autosave plays as saved. Then back
/// to the document while the engine has no room for its plan, and a stroke drawn meanwhile: its
/// table waits for the synth that plan builds (from the project, without the stroke), and the
/// stroke ends after that synth plays. The document plays the stroke.
#[test]
fn comparing_an_autosave_holds_a_waiting_waveform_edit_until_the_document_plays_again() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    let instance = a_sine_stroke_left_waiting(&mut h);
    let autosave = h.app.project.clone();
    let silent = serde_json::to_vec(&autosave.channels[0].instrument.state).unwrap();
    super::waveform::commit_stroke(&mut h.app, instance, &silent);
    h.app.files.recovery = vec![rawdawg_project::persist::RecoveryCandidate { path: "a.json".into(), dir: ".".into(), revision: 1, saved_unix_ms: 0, autosave: true }];
    h.app.files.compare = Some(super::project_files::RecoveryCompare { autosave, changes: vec![], listen_autosave: false });
    h.app.listen_to_autosave(true);
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    let heard = rms(&h.listen_loop());
    assert!(heard < 1e-3, "the autosave plays its silent wave as saved, not the document's waiting sine: {heard}");
    // back to the document while the engine takes no plan: the plans of four Master moves fill
    // its handoff, so the document's waits, and its synths are not there yet
    h.audio_held = true;
    let strip = h.app.project.channels[0].mixer_id;
    for db in [-1.0, -2.0, -3.0, -4.0] {
        h.app.apply(rawdawg_project::Command::SetMixerGain { id: strip, gain_db: rawdawg_types::units::Db(db) });
    }
    h.app.listen_to_autosave(false);
    assert!(h.app.recompile_pending, "the document's plan waits");
    // a stroke back to silence meanwhile
    let sine = serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap();
    super::waveform::apply_cycle_live(&mut h.app, instance, 0, &vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN]);
    for _ in 0..4 {
        h.frame(vec![]);
    }
    assert_eq!(h.app.table_senders.get(&instance).map(|s| s.pending()), Some(0), "nothing sent to the autosave's synth meanwhile");
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    assert!(!h.app.recompile_pending, "the document plays again");
    // the stroke ends (its release; the synth that plays is recorded as holding it)
    super::waveform::commit_stroke(&mut h.app, instance, &sine);
    for _ in 0..4 {
        h.frame(vec![]);
    }
    let heard = rms(&h.listen_loop());
    assert!(heard < 1e-3, "the document plays the stroke's silence, not the sine its plan was built with: {heard}");
}

/// Review 6234620738: the morph pad moved while a recovery autosave is compared. Corners: a
/// silent wavetable (A, also the kept sound and the autosave's) and a sine one (B, C, D), so
/// moves between them go live. Started at A, then moved toward D while the autosave plays: the
/// autosave sounds as saved and its synth's fingerprint is left alone; once the document plays
/// again, it plays the morph.
#[test]
fn the_morph_pad_never_changes_an_autosave_being_compared() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    let a = wavetable_sound(&base, vec![vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN]], 0.0);
    let b = wavetable_sound(&base, vec![sine_cycle()], 0.0);
    let corners = [a.clone(), b.clone(), b.clone(), b];
    let refs: [&rawdawg_synthesizer::Patch; 4] = std::array::from_fn(|i| &corners[i]);
    super::synth_panel::commit_patch(&mut h.app, instance, rawdawg_synthesizer::morph::morph(&refs, 0.0, 0.0).unwrap());
    h.app.synth_panel.evolve.morph_corners = corners.map(Some);
    h.app.synth_panel.evolve.show_morph = true;
    play_a_held_note(&mut h);
    assert!(rms(&h.listen_loop()) < 1e-3, "silent");
    // the autosave (the kept silent sound) compared and listened to
    h.app.files.recovery = vec![rawdawg_project::persist::RecoveryCandidate { path: "a.json".into(), dir: ".".into(), revision: 1, saved_unix_ms: 0, autosave: true }];
    h.app.files.compare = Some(super::project_files::RecoveryCompare { autosave: h.app.project.clone(), changes: vec![], listen_autosave: false });
    h.app.listen_to_autosave(true);
    for _ in 0..4 {
        h.frame(vec![]);
    }
    let autosave_synth = h.app.live_fingerprints.get(&instance).copied();
    assert!(autosave_synth.is_some());
    // the synth that plays it (its address: a carried-over synth keeps it)
    let playing = |h: &Harness| h.engine.as_ref().unwrap().plan().processor_of(instance).map(|(p, _)| std::ptr::from_ref(p).cast::<u8>() as usize);
    let compared = playing(&h);
    // the pad: started past A's corner, then moved toward D on the next gesture
    let freeze = h.scroll_into_view("Freeze as current sound", |h| h.node("Freeze as current sound"));
    let (near_a, toward_d) = (egui::pos2(freeze.left() + 8.0, freeze.top() - 215.0), egui::pos2(freeze.left() + 200.0, freeze.top() - 30.0));
    pause(&mut h);
    h.move_to(near_a);
    h.frame(vec![egui::Event::PointerButton { pos: near_a, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![egui::Event::PointerMoved(near_a - egui::vec2(60.0, 60.0))]);
    h.frame(vec![egui::Event::PointerButton { pos: near_a - egui::vec2(60.0, 60.0), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![]);
    assert_eq!(h.app.synth_panel.evolve.morph_xy, (0.0, 0.0));
    pause(&mut h);
    h.click_at(toward_d, egui::PointerButton::Primary);
    for _ in 0..4 {
        h.frame(vec![]);
    }
    let moved = h.app.synth_panel.evolve.morph_last.clone().expect("the pad moved");
    assert!(!super::presets::same_sound(&moved, &a), "the morph moved off the silent corner");
    assert_eq!(h.app.live_fingerprints.get(&instance).copied(), autosave_synth, "the autosave's synth is not recorded as holding the morph");
    assert_eq!(playing(&h), compared, "the autosave's synth plays on: not rebuilt by the moves (its notes are not cut)");
    let heard = rms(&h.listen_loop());
    assert!(heard < 1e-3, "the autosave plays as saved, not the morph: {heard}");
    // back to the document: it plays the morph being auditioned
    h.app.listen_to_autosave(false);
    for _ in 0..4 {
        h.frame(vec![]);
    }
    assert!(rms(&h.listen_loop()) > 0.01, "the document plays the morph");
}

/// Review 6234939784: a committed stroke whose table still waits (the synth's queue full), then a
/// recovery autosave compared that has the stroke (and an unrelated change). The synth recorded
/// as holding the stroke never got it: the autosave is not played on that synth.
#[test]
fn comparing_an_autosave_never_plays_it_on_a_synth_a_waiting_edit_has_not_reached() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    let instance = a_sine_stroke_left_waiting(&mut h);
    let silent = serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap();
    super::waveform::commit_stroke(&mut h.app, instance, &silent);
    let mut autosave = h.app.project.clone();
    autosave.channels[0].name.push_str(" (renamed)");
    h.app.files.recovery = vec![rawdawg_project::persist::RecoveryCandidate { path: "a.json".into(), dir: ".".into(), revision: 1, saved_unix_ms: 0, autosave: true }];
    h.app.files.compare = Some(super::project_files::RecoveryCompare { autosave, changes: vec![], listen_autosave: false });
    h.app.listen_to_autosave(true);
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    let heard = rms(&h.listen_loop());
    assert!(heard > 0.01, "the autosave plays its sine: {heard}");
    h.app.listen_to_autosave(false);
    for _ in 0..10 {
        h.frame(vec![]);
    }
    assert!(rms(&h.listen_loop()) > 0.01, "and so does the document");
}

/// Review 6234939784: strokes on two frames while the synth's queue is full. Each commit records
/// the synth as holding its stroke; the table of the first must not be lost to the second's.
#[test]
fn waveform_edits_to_two_frames_left_waiting_both_reach_the_synth() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    let silent = vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN];
    // two silent frames, Motion on the first
    super::synth_panel::commit_patch(&mut h.app, instance, wavetable_sound(&base, vec![silent.clone(); 2], 0.0));
    play_a_held_note(&mut h);
    assert!(rms(&h.listen_loop()) < 1e-3, "silent");
    h.audio_held = true;
    let table = h.app.synth_panel.waveform_builder().build(&silent, true);
    while h.app.table_senders.get_mut(&instance).unwrap().send(0, 0, Box::new(table.clone())).is_ok() {}
    for frame in [0, 1] {
        let before = serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap();
        h.app.synth_panel.waveform.frame = frame;
        super::waveform::apply_cycle_live(&mut h.app, instance, 0, &sine_cycle());
        super::waveform::commit_stroke(&mut h.app, instance, &before);
    }
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    let heard = rms(&h.listen_loop());
    assert!(heard > 0.01, "the first frame's sine reached the synth: {heard}");
}

/// A cycle with a DC offset: half a sine raised by a quarter.
fn raised_sine() -> Vec<f32> {
    sine_cycle().iter().map(|s| 0.5 * s + 0.25).collect()
}

/// The mean of what the engine plays (its DC).
fn mean(samples: &[f32]) -> f32 {
    samples.iter().sum::<f32>() / samples.len().max(1) as f32
}

/// Review 6234939784: a live wave editor table is built as the synth builds its own: a sound that
/// keeps its DC plays it live as a rebuild of it does.
#[test]
fn a_waveform_edit_plays_live_as_a_rebuild_of_its_sound_does() {
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    let mut keeps_dc = wavetable_sound(&base, vec![vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN]], 0.0);
    if let rawdawg_synthesizer::patch::Generator::Wavetable { remove_dc, .. } = &mut keeps_dc.layers[0].generator {
        *remove_dc = false;
    }
    super::synth_panel::commit_patch(&mut h.app, instance, keeps_dc);
    play_a_held_note(&mut h);
    let before = serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap();
    super::waveform::apply_cycle_live(&mut h.app, instance, 0, &raised_sine());
    super::waveform::commit_stroke(&mut h.app, instance, &before);
    for _ in 0..4 {
        h.frame(vec![]);
    }
    let live = mean(&h.listen_loop());
    // the same sound built anew
    h.app.live_fingerprints.remove(&instance);
    h.app.recompile();
    for _ in 0..4 {
        h.frame(vec![]);
    }
    let rebuilt = mean(&h.listen_loop());
    assert!(rebuilt.abs() > 1e-3, "the sound keeps its DC: {rebuilt}");
    assert!((live - rebuilt).abs() < 0.1 * rebuilt.abs(), "live {live} as rebuilt {rebuilt}");
}

/// Review 6234939784: a table left waiting, then a preset imported with the very same samples at
/// that frame but without DC removal. The new synth keeps the imported sound's DC.
#[test]
fn a_waveform_edit_left_waiting_never_reaches_an_import_of_its_samples_built_another_way() {
    use rawdawg_synthesizer::patch::Generator;
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    let silent = vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN];
    super::synth_panel::commit_patch(&mut h.app, instance, wavetable_sound(&base, vec![silent.clone()], 0.0));
    play_a_held_note(&mut h);
    h.audio_held = true;
    let table = h.app.synth_panel.waveform_builder().build(&silent, true);
    while h.app.table_senders.get_mut(&instance).unwrap().send(0, 0, Box::new(table.clone())).is_ok() {}
    // the stroke: the raised sine, its DC removed as this sound does
    super::waveform::apply_cycle_live(&mut h.app, instance, 0, &raised_sine());
    // the import: the same samples, DC kept
    let mut keeps_dc = wavetable_sound(&base, vec![raised_sine()], 0.0);
    keeps_dc.layers[0].generator = Generator::Wavetable { cycle: raised_sine(), remove_dc: false, frames: vec![], position: 0.0 };
    let dir = user_preset_dir(&h);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("Raised.rawdawgpreset");
    rawdawg_project::preset::write_preset(&path, &rawdawg_project::preset::PresetManifest::new_synth("Raised", &keeps_dc, &[]), &[]).unwrap();
    press(&mut h, "Save as preset…");
    h.app.synth_panel.presets.import_path = path.display().to_string();
    h.frame(vec![]);
    let button = h.drawn_nodes().into_iter().filter(|(t, _)| t == "Import").map(|(_, r)| r).max_by(|a, b| a.left().total_cmp(&b.left())).expect("Import");
    h.click_at(button.center(), egui::PointerButton::Primary);
    assert!(super::presets::same_sound(h.app.synth_mirrors[&instance].patch(), &keeps_dc), "Raised is imported");
    h.audio_held = false;
    for _ in 0..10 {
        h.frame(vec![]);
    }
    let heard = mean(&h.listen_loop());
    assert!(heard.abs() > 1e-3, "the imported sound keeps its DC: {heard}");
    let _ = std::fs::remove_dir_all(user_preset_dir(&h));
}

/// Review 6235180368: the audio engine restarts (a device or buffer change) while a stroke's sine
/// waits for the synth (its queue full). The new engine's synth is built from the project (still
/// silent: the stroke goes on); the stroke's table reaches that synth, not the retired engine's,
/// and once the stroke ends the new engine plays the sine.
#[test]
fn a_waveform_edit_left_waiting_reaches_the_engine_that_replaced_the_one_it_was_cut_for() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    let instance = a_sine_stroke_left_waiting(&mut h);
    let silent = serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap();
    h.restart_engine();
    h.audio_held = false;
    for _ in 0..4 {
        h.frame(vec![]);
    }
    assert_eq!(h.app.synth_panel.waveform.waiting_tables(), 0, "the table went to the new engine's synth");
    // the stroke ends
    super::waveform::commit_stroke(&mut h.app, instance, &silent);
    for _ in 0..4 {
        h.frame(vec![]);
    }
    play_a_held_note(&mut h);
    let heard = rms(&h.listen_loop());
    assert!(heard > 0.01, "the new engine plays the stroke's sine: {heard}");
}

/// Review 6235180368: with no audio, a wave edit waits for a synth that never comes. A new
/// project, again and again, or the instrument deleted, leaves no table waiting.
#[test]
fn waveform_edits_waiting_without_audio_go_with_their_document_and_their_instrument() {
    let mut h = Harness::new(None);
    assert!(!matches!(h.app.audio, AudioState::Running(_)), "no audio");
    for _ in 0..5 {
        let instance = h.app.project.channels[0].instrument.id;
        super::waveform::apply_cycle_live(&mut h.app, instance, 0, &sine_cycle());
        h.frame(vec![]);
        assert_eq!(h.app.synth_panel.waveform.waiting_tables(), 1, "the edit waits for a synth");
        h.app.new_project();
        h.frame(vec![]);
        assert_eq!(h.app.synth_panel.waveform.waiting_tables(), 0, "gone with its project");
    }
    // another document with the same instruments: a saved copy of this one, opened
    let dir = std::env::temp_dir().join(format!("rawdawg-ui-waiting-tables-{}", std::process::id())).join("Copy.rawdawg");
    let _ = std::fs::remove_dir_all(&dir);
    rawdawg_project::save_project_dir(&dir, &h.app.project).unwrap();
    let instance = h.app.project.channels[0].instrument.id;
    super::waveform::apply_cycle_live(&mut h.app, instance, 0, &sine_cycle());
    h.frame(vec![]);
    assert_eq!(h.app.synth_panel.waveform.waiting_tables(), 1);
    assert!(h.app.open_project(dir.clone()));
    assert_eq!(h.app.project.channels[0].instrument.id, instance, "the same instrument");
    h.frame(vec![]);
    assert_eq!(h.app.synth_panel.waveform.waiting_tables(), 0, "gone with its document, though its instrument is in the one opened");
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    let channel = h.app.project.channels[0].id;
    super::waveform::apply_cycle_live(&mut h.app, instance, 0, &sine_cycle());
    h.frame(vec![]);
    assert_eq!(h.app.synth_panel.waveform.waiting_tables(), 1);
    h.app.apply(rawdawg_project::Command::RemoveChannel { id: channel });
    h.frame(vec![]);
    assert_eq!(h.app.synth_panel.waveform.waiting_tables(), 0, "gone with its instrument");
}

/// Review 6235180368: audio stops (a reopen that fails) and a stroke is drawn meanwhile. Its table
/// waits for the next engine instead of going into the stopped one's queue, and reaches the new
/// engine's synth once audio is back.
#[test]
fn a_waveform_edit_made_while_audio_is_stopped_reaches_the_next_engine() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    super::synth_panel::commit_patch(&mut h.app, instance, wavetable_sound(&base, vec![vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN]], 0.0));
    for _ in 0..4 {
        h.frame(vec![]);
    }
    // the device reopened and failed: no engine
    h.app.audio_opens = Some(Vec::new());
    h.app.restart_audio(&rawdawg_audio_io::stream::StreamConfigRequest::default());
    assert!(!matches!(h.app.audio, AudioState::Running(_)), "audio stopped");
    let silent = serde_json::to_vec(&h.app.project.channels[0].instrument.state).unwrap();
    super::waveform::apply_cycle_live(&mut h.app, instance, 0, &sine_cycle());
    h.frame(vec![]);
    assert_eq!(h.app.synth_panel.waveform.waiting_tables(), 1, "the stroke's table waits for an engine");
    // audio back
    h.restart_engine();
    for _ in 0..4 {
        h.frame(vec![]);
    }
    assert_eq!(h.app.synth_panel.waveform.waiting_tables(), 0, "sent to the new engine's synth");
    super::waveform::commit_stroke(&mut h.app, instance, &silent);
    play_a_held_note(&mut h);
    let heard = rms(&h.listen_loop());
    assert!(heard > 0.01, "the new engine plays the stroke's sine: {heard}");
}

/// Review 6235356384: a stroke still under way (the pointer held down) whose tables the old
/// engine took and played (no table left waiting), then the engine restarts, then the stroke is
/// released without another dab. The new engine's synth, built from the project (silent: the
/// stroke is not in it yet), gets the stroke's wave; the release records it as holding it, and
/// it does.
#[test]
fn a_stroke_under_way_keeps_sounding_on_the_engine_that_replaced_the_one_that_played_it() {
    use rawdawg_dsp::math::rms;
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    let instance = h.app.project.channels[0].instrument.id;
    let base = h.app.synth_mirrors[&instance].patch().clone();
    super::synth_panel::commit_patch(&mut h.app, instance, wavetable_sound(&base, vec![vec![0.0; rawdawg_dsp::wavetable::CYCLE_LEN]], 0.0));
    play_a_held_note(&mut h);
    assert!(rms(&h.listen_loop()) < 1e-3, "silent");
    let silent = h.app.project.channels[0].instrument.state.clone();
    // the stroke: its first dab, the button held (off every control) until its release
    super::waveform::begin_stroke(&mut h.app, instance, &sine_cycle());
    let held = egui::pos2(-5.0, -5.0);
    h.frame(vec![egui::Event::PointerButton { pos: held, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
    for _ in 0..4 {
        h.frame(vec![]);
    }
    assert!(super::waveform::edit_in_progress(&h.app), "the stroke goes on");
    assert!(rms(&h.listen_loop()) > 0.01, "the old engine plays it");
    assert_eq!(h.app.synth_panel.waveform.waiting_tables(), 0, "nothing left waiting");
    h.restart_engine();
    for _ in 0..4 {
        h.frame(vec![]);
    }
    assert!(super::waveform::edit_in_progress(&h.app), "the stroke still goes on");
    assert_eq!(h.app.project.channels[0].instrument.state, silent, "the project has not got it");
    // released without another dab
    h.frame(vec![egui::Event::PointerButton { pos: held, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
    h.frame(vec![]);
    assert!(!super::waveform::edit_in_progress(&h.app), "the stroke ended");
    assert_ne!(h.app.project.channels[0].instrument.state, silent, "the project has it");
    play_a_held_note(&mut h);
    let heard = rms(&h.listen_loop());
    assert!(heard > 0.01, "the new engine plays the stroke's sine: {heard}");
}

// ---- SYN-11: the arpeggiator in the synth view ----

const ARP_CONTROLS: [&str; 6] = ["Arp On", "Arp Mode", "Arp Rate", "Arp Octaves", "Arp Gate", "Arp Latch"];

/// The arpeggiator of the first channel's synth as the project stores it.
fn stored_arp(h: &Harness) -> rawdawg_synthesizer::arp::ArpSettings {
    serde_json::from_value::<rawdawg_synthesizer::Patch>(h.app.project.channels[0].instrument.state.clone()).unwrap().arp
}

/// What the engine's synth plays for parameter `id`.
fn engine_value(h: &Harness, id: u32) -> f32 {
    h.engine.as_ref().unwrap().plan().channels[0].processor.param(rawdawg_types::ParamId(id)).unwrap()
}

#[test]
fn the_arp_row_is_the_synths_alone_off_by_default_with_its_six_controls() {
    let shown = |h: &mut Harness| {
        h.app.editor_view = EditorView::Synth;
        h.frame(vec![]);
        h.frame(vec![]);
        ARP_CONTROLS.iter().filter(|n| h.node(n).is_some()).count()
    };
    let mut h = Harness::new(None);
    let before = h.app.project.clone();
    assert_eq!(shown(&mut h), 6);
    assert_eq!(h.app.project, before, "looking changes nothing");
    assert!(stored_arp(&h).is_default());
    // a sampler and a SoundFont have none
    let mut h = Harness::sampler_demo();
    for ci in 0..h.app.project.channels.len() {
        h.app.selected_channel = Some(h.app.project.channels[ci].id);
        let what = h.app.project.channels[ci].instrument.type_id.as_str().to_owned();
        assert_eq!(shown(&mut h), 0, "{what}");
    }
}

#[test]
fn switching_the_arpeggiator_on_is_one_undo_step_heard_at_once_and_escape_ends_a_latched_chord() {
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let steps = h.app.history.undo_len();
    click(&mut h, "Arp On");
    assert!(stored_arp(&h).on);
    assert_eq!(h.app.history.undo_len(), steps + 1, "one undo step");
    click(&mut h, "Arp Latch");
    h.frame(vec![]);
    assert_eq!((engine_value(&h, rawdawg_synthesizer::arp::P_ON), engine_value(&h, rawdawg_synthesizer::arp::P_LATCH)), (1.0, 1.0));
    // a key pressed and let go: Latch keeps it playing
    h.key(egui::Key::Z, egui::Modifiers::NONE);
    h.play_blocks(200);
    assert!(h.play_blocks(100).iter().any(|s| *s > 0.01), "latched: it plays on after the key came up");
    h.key(egui::Key::Escape, egui::Modifiers::NONE);
    h.play_blocks(200);
    assert!(h.play_blocks(200).iter().all(|s| *s == 0.0), "silent after Escape");
    // undo takes the two switches back
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert!(stored_arp(&h).is_default(), "{}", h.app.status_line);
}

#[test]
fn a_gate_drag_is_live_and_one_undo_step_and_the_lists_change_one_value_each() {
    use rawdawg_synthesizer::arp::{Mode, P_GATE, Rate};
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let steps = h.app.history.undo_len();
    let r = h.node("Arp Gate").expect("the gate slider");
    let (from, to) = (r.center(), egui::pos2(r.right() - 2.0, r.center().y));
    let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
    h.move_to(from);
    h.frame(vec![button(from, true)]);
    for i in 1..=4 {
        h.frame(vec![egui::Event::PointerMoved(from + (to - from) * (i as f32 / 4.0))]);
    }
    h.frame(vec![]);
    assert!(engine_value(&h, P_GATE) > 0.9, "the engine plays the dragged gate: {}", engine_value(&h, P_GATE));
    assert_eq!(stored_arp(&h).gate, 0.5, "the project has not got it yet");
    h.frame(vec![button(to, false)]);
    h.frame(vec![]);
    assert!(stored_arp(&h).gate > 0.9, "kept when let go");
    assert_eq!(h.app.history.undo_len(), steps + 1, "one undo step for the drag");
    click(&mut h, "Arp Mode");
    click(&mut h, "Down");
    click(&mut h, "Arp Rate");
    click(&mut h, "1/4T");
    assert_eq!((stored_arp(&h).mode, stored_arp(&h).rate), (Mode::Down, Rate::QuarterTriplet));
    assert_eq!(h.app.history.undo_len(), steps + 3);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    assert_eq!((stored_arp(&h).mode, stored_arp(&h).rate), (Mode::Down, Rate::Sixteenth), "undo takes one value back");
}

#[test]
fn a_right_click_on_the_arp_row_offers_reset_midi_learn_and_automation_and_no_randomize_lock() {
    use rawdawg_synthesizer::arp::{P_ON, P_RATE};
    let mut h = Harness::new(None);
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let synth = h.app.project.channels[0].instrument.id;
    let at = h.node("Arp Rate").unwrap().center();
    h.click_at(at, egui::PointerButton::Secondary);
    let texts = h.drawn_texts();
    for item in ["Reset to default", "MIDI learn (then move a controller)", "Create automation clip", "Automate in this pattern"] {
        assert!(texts.iter().any(|t| t == item), "{item}: {texts:?}");
    }
    assert!(!texts.iter().any(|t| t == "Lock for randomize"));
    click(&mut h, "Create automation clip");
    let curve = h.app.project.automation.last().expect("a curve");
    assert_eq!((curve.target.instance_id, curve.target.param_id), (synth, P_RATE));
    assert_eq!(super::automation::target_label(&h.app, &curve.target), format!("{} · Arp Rate", h.app.project.channels[0].name));
    // MIDI learn: the next controller moved switches the arpeggiator
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    let at = h.node("Arp On").unwrap().center();
    h.click_at(at, egui::PointerButton::Secondary);
    click(&mut h, "MIDI learn (then move a controller)");
    let cc =
        |value: f32| rawdawg_types::events::TimedEvent::new(0, rawdawg_types::events::EventSource::MidiDevice(0), 0, rawdawg_types::events::EventKind::Control { cc: 20, value });
    assert!(h.app.handle_midi_control(&cc(1.0)), "learned");
    assert!(h.app.project.midi_mappings.iter().any(|m| m.target.instance_id == synth && m.target.param_id == P_ON));
    assert!(h.app.handle_midi_control(&cc(0.0)) && h.app.handle_midi_control(&cc(1.0)), "moved");
    h.app.commit_midi_changes(true);
    assert!(stored_arp(&h).on, "the controller switched it on");
}

#[test]
fn the_rack_shows_arp_while_a_synths_arpeggiator_is_on_and_its_click_opens_the_synth() {
    let mut h = Harness::new(None);
    let badge = |h: &mut Harness| {
        h.app.editor_view = EditorView::Rack;
        h.frame(vec![]);
        h.frame(vec![]);
        h.drawn_texts().iter().any(|t| t == "ARP")
    };
    assert!(!badge(&mut h));
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    click(&mut h, "Arp On");
    assert!(badge(&mut h));
    click(&mut h, "ARP");
    assert_eq!(h.app.editor_view, EditorView::Synth, "the click opens the synth");
    click(&mut h, "Arp On");
    assert!(!badge(&mut h));
}

#[test]
fn loading_a_preset_and_reset_to_init_bring_their_own_arpeggiator() {
    let mut h = Harness::with_engine();
    h.app.editor_view = EditorView::Synth;
    h.frame(vec![]);
    click(&mut h, "Arp On");
    let synth = h.app.project.channels[0].instrument.id;
    // a factory preset holds none: the arpeggiator goes off with the old sound, and undo brings
    // both back
    let preset = rawdawg_synthesizer::presets::factory_presets().into_iter().next().expect("a preset").patch;
    assert!(preset.arp.is_default());
    super::synth_panel::commit_patch(&mut h.app, synth, preset);
    h.frame(vec![]);
    assert!(!stored_arp(&h).on);
    assert_eq!(engine_value(&h, rawdawg_synthesizer::arp::P_ON), 0.0);
    h.key(egui::Key::Z, egui::Modifiers::CTRL);
    h.frame(vec![]);
    assert!(stored_arp(&h).on);
    assert_eq!(engine_value(&h, rawdawg_synthesizer::arp::P_ON), 1.0);
    click(&mut h, "Reset to Init");
    assert!(!stored_arp(&h).on);
}

#[test]
fn a_take_holds_the_chord_played_and_replays_to_what_the_arpeggiator_played_live() {
    use rawdawg_types::events::{EventSource, TimedEvent};
    // the take gets the keys, not the steps; replayed through the same synth it sounds as it did
    // live. The chord is pressed and let go on ticks (2 500 and 59 000 frames are ticks 100 and
    // 2 360) and between steps: a take places a key on a tick, so a step within a tick of a key
    // can differ
    let mut h = Harness::new(None);
    let arp = rawdawg_synthesizer::arp::ArpSettings { on: true, mode: rawdawg_synthesizer::arp::Mode::UpDown, octaves: 2, ..Default::default() };
    h.app.project.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { arp, ..Default::default() }).unwrap();
    let src = EventSource::MidiDevice(0);
    let key = |id: u32, pitch: u8| Some(TimedEvent::note_on(0, src, 0, id, pitch, 0.9));
    let up = |id: u32, pitch: u8| Some(TimedEvent::note_off(0, src, 0, id, pitch));
    let (live, replay) = record_and_replay(
        &mut h,
        &[(key(1, 60), src, 2_500), (key(2, 64), src, 2_500), (key(3, 67), src, 2_500), (up(1, 60), src, 59_000), (up(2, 64), src, 59_000), (up(3, 67), src, 59_000)],
        300,
    );
    let channel = h.app.project.channels[0].id;
    let mut notes: Vec<(u8, i64)> = h.app.project.patterns[0].lanes.iter().find(|l| l.channel_id == channel).unwrap().notes.iter().map(|n| (n.pitch, n.tick.0)).collect();
    notes.sort();
    assert_eq!(notes, [(60, 100), (64, 100), (67, 100)], "the take holds the chord as played");
    assert!(live.iter().any(|p| *p > 0.01));
    assert!(live.iter().zip(&replay).all(|(a, b)| (a - b).abs() < 1e-6), "the replay sounds as it did live, block for block");
}

#[test]
fn a_song_take_keeps_a_choke_after_its_notes_end_and_plays_it() {
    // review 6406164792 (1): a latched arpeggio recorded in Song mode, C4's key-up at tick 100 and
    // its choke at tick 5000, past the first bar: the take's pattern and clip reach the choke, and
    // the song stops there
    use rawdawg_audio_engine::commands::RecordedEvent;
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    let mut h = Harness::new(None);
    let arp = rawdawg_synthesizer::arp::ArpSettings { on: true, latch: true, ..Default::default() };
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..rawdawg_synthesizer::Patch::default().amp_env };
    h.app.project.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { amp_env: short, arp, ..Default::default() }).unwrap();
    let cid = h.app.project.channels[0].id;
    let tempo = h.app.project.tempo_map().unwrap();
    let sr = h.app.project.sample_rate_hz;
    let pid = rawdawg_types::PatternId::new();
    let mut take = rawdawg_audio_engine::record::Take::new(pid, cid, i64::MAX / 4, 0, false, tempo, sr, 0.0);
    let dev = EventSource::MidiDevice(0);
    // 25 frames a tick (120 BPM, 48 kHz)
    for (frame, event) in [
        (0, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)),
        (2500, TimedEvent::note_off(0, dev, 0, 1, 60)),
        (125_000, TimedEvent::new(0, dev, 0, EventKind::NoteChoke { note_id: 1, pitch: 60 })),
    ] {
        take.push(RecordedEvent { frame, clock: frame, event });
    }
    h.app.record.take = Some(take);
    h.app.record.song_pattern = Some((pid, "Take".into()));
    h.app.finish_take(200_000);
    let pattern = h.app.project.pattern(pid).expect("the take's pattern");
    let clip = h.app.project.clips.iter().find(|c| matches!(c.content, rawdawg_project::ClipContent::Pattern { pattern_id, .. } if pattern_id == pid)).expect("its clip");
    assert!(pattern.length_ticks.0 >= 5000 && clip.length_ticks.0 >= 5000, "the take reaches its choke: {} {}", pattern.length_ticks.0, clip.length_ticks.0);
    let opts = rawdawg_audio_engine::offline::OfflineOptions {
        mode: rawdawg_audio_engine::commands::TransportMode::Song,
        end_tick: Some(rawdawg_types::units::Tick(12 * 960)),
        ..Default::default()
    };
    let (l, _, _) = rawdawg_audio_engine::offline::render_project(&h.app.project, &opts).unwrap();
    let last = l.iter().rposition(|v| v.abs() > 1e-4).unwrap_or(0);
    // (a step every 6000 frames, sounding half of it: the one at 120 000 plays, the one at
    // 126 000, after the choke at 125 000, does not)
    assert!((120_000..126_000).contains(&last), "the song stops at the choke: {last}");
}

#[test]
fn a_split_between_a_key_up_and_its_choke_changes_nothing_heard() {
    // review 6415184228 (2): a latched arpeggio from a note at tick 0, its key-up at 240 and its
    // choke at 1440, in a one-bar clip; the playlist's Split at 960, between them: the song sounds
    // the same before and after (the left half's note runs on through the right half, which
    // carries on its source). A plain held note across the split too
    use rawdawg_project::{Clip, ClipContent, Note, Track};
    use rawdawg_types::units::Tick;
    for (choke, latch) in [(Some(1440), true), (None, false)] {
        let mut h = Harness::new(None);
        let arp = rawdawg_synthesizer::arp::ArpSettings { on: latch, latch, ..Default::default() };
        let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..rawdawg_synthesizer::Patch::default().amp_env };
        h.app.project.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { amp_env: short, arp, ..Default::default() }).unwrap();
        let pid = h.app.project.patterns[0].id;
        // (unlatched: a note held across the split, to 1200)
        let duration = if latch { 240 } else { 1200 };
        h.app.project.patterns[0].lanes[0].notes = vec![Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: choke.map(Tick),
            id: rawdawg_types::NoteId::new(),
            tick: Tick(0),
            duration_ticks: Tick(duration),
            pitch: 60,
            velocity: 0.8,
            channel: 0,
        }];
        let tid = rawdawg_types::TrackId::new();
        h.app.project.tracks = vec![Track { id: tid, name: "T".into(), color: None, mute: false, solo: false, height: None, mixer_id: None }];
        let clip = Clip {
            split_from: None,
            id: rawdawg_types::ClipId::new(),
            track_id: tid,
            start_tick: Tick(0),
            length_ticks: Tick(3840),
            muted: false,
            content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(0), looped: false },
        };
        h.app.project.clips = vec![clip.clone()];
        rawdawg_project::validate(&h.app.project).unwrap();
        let render = |h: &Harness| {
            let opts =
                rawdawg_audio_engine::offline::OfflineOptions { mode: rawdawg_audio_engine::commands::TransportMode::Song, end_tick: Some(Tick(3840)), ..Default::default() };
            rawdawg_audio_engine::offline::render_project(&h.app.project, &opts).unwrap().0
        };
        let before = render(&h);
        let mut cmds = Vec::new();
        super::playlist::split_clips_at(&mut h.app, &mut cmds, &[clip], 960);
        for cmd in cmds {
            h.app.apply(cmd);
        }
        assert_eq!(h.app.project.clips.len(), 2, "split");
        let after = render(&h);
        let last = |v: &[f32]| v.iter().rposition(|s| s.abs() > 1e-4).unwrap_or(0);
        assert!(last(&before) > 960 * 25, "latch {latch}: it sounds past the split: {}", last(&before));
        assert_eq!(last(&after), last(&before), "latch {latch}: it ends where it did");
        let diff = before.iter().zip(&after).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(diff < 1e-6, "latch {latch}: the same sound: {diff}");
    }
}

#[test]
fn a_split_beside_another_clip_stopping_at_the_split_changes_nothing_heard() {
    // review 6415184228's adversarial pass: C4 from tick 100 to 800 in clip A (track 1, 0 to
    // 1000); clip D (track 2) plays the same pattern from 240 to 480, entering at 240, and comes
    // first in the list. Split A at 480: A's left half stops where D does, and its right half is
    // A's continuation, not D's. The song sounds as before
    use rawdawg_project::{Clip, ClipContent, Note, Track};
    use rawdawg_types::units::Tick;
    // (review 6415820971: D on A's own track too, earlier in the list)
    for same_track in [false, true] {
        let mut h = Harness::new(None);
        let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..rawdawg_synthesizer::Patch::default().amp_env };
        h.app.project.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { amp_env: short, ..Default::default() }).unwrap();
        let pid = h.app.project.patterns[0].id;
        h.app.project.patterns[0].lanes[0].notes = vec![Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: rawdawg_types::NoteId::new(),
            tick: Tick(100),
            duration_ticks: Tick(700),
            pitch: 60,
            velocity: 0.8,
            channel: 0,
        }];
        let track = |name: &str| Track { id: rawdawg_types::TrackId::new(), name: name.into(), color: None, mute: false, solo: false, height: None, mixer_id: None };
        let (t1, t2) = (track("1"), track("2"));
        let clip = |track_id, start: i64, length: i64, offset: i64| Clip {
            split_from: None,
            id: rawdawg_types::ClipId::new(),
            track_id,
            start_tick: Tick(start),
            length_ticks: Tick(length),
            muted: false,
            content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(offset), looped: false },
        };
        let a = clip(t1.id, 0, 1000, 0);
        h.app.project.clips = vec![clip(if same_track { t1.id } else { t2.id }, 240, 240, 240), a.clone()];
        h.app.project.tracks = vec![t1, t2];
        rawdawg_project::validate(&h.app.project).unwrap();
        let render = |h: &Harness| {
            let opts =
                rawdawg_audio_engine::offline::OfflineOptions { mode: rawdawg_audio_engine::commands::TransportMode::Song, end_tick: Some(Tick(1200)), ..Default::default() };
            rawdawg_audio_engine::offline::render_project(&h.app.project, &opts).unwrap().0
        };
        let before = render(&h);
        let mut cmds = Vec::new();
        super::playlist::split_clips_at(&mut h.app, &mut cmds, &[a], 480);
        for cmd in cmds {
            h.app.apply(cmd);
        }
        assert_eq!(h.app.project.clips.len(), 3, "split");
        let after = render(&h);
        let last = |v: &[f32]| v.iter().rposition(|s| s.abs() > 1e-4).unwrap_or(0);
        assert!(last(&before) > 800 * 25, "same track {same_track}: C4 sounds to tick 800: {}", last(&before));
        assert_eq!(last(&after), last(&before), "same track {same_track}: and still does after the split");
    }
}

#[test]
fn a_split_keeps_its_right_half_against_an_earlier_clip_stopping_at_the_split() {
    // review 6415820971 (1): on one track, D plays the pattern from 0 to 480 and A from 100 to
    // 1000 (entering at 100); E4 from tick 50 and C4 from tick 100, both to 800. D's notes stop at
    // 480, A's C4 sounds to 800. Split A at 480: its right half carries on A, not D (which starts
    // earlier and stops at the same point): the song sounds as before
    use rawdawg_project::{Clip, ClipContent, Note, Track};
    use rawdawg_types::units::Tick;
    let mut h = Harness::new(None);
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..rawdawg_synthesizer::Patch::default().amp_env };
    h.app.project.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { amp_env: short, ..Default::default() }).unwrap();
    let pid = h.app.project.patterns[0].id;
    let note = |tick: i64, pitch: u8| Note {
        unlatch_keeps: false,
        unlatch_spares_steps: false,
        unlatch: None,
        order: None,
        choke: None,
        id: rawdawg_types::NoteId::new(),
        tick: Tick(tick),
        duration_ticks: Tick(800 - tick),
        pitch,
        velocity: 0.8,
        channel: 0,
    };
    h.app.project.patterns[0].lanes[0].notes = vec![note(50, 64), note(100, 60)];
    let t = Track { id: rawdawg_types::TrackId::new(), name: "1".into(), color: None, mute: false, solo: false, height: None, mixer_id: None };
    let clip = |start: i64, length: i64| Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: t.id,
        start_tick: Tick(start),
        length_ticks: Tick(length),
        muted: false,
        content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(start), looped: false },
    };
    let a = clip(100, 900);
    h.app.project.clips = vec![clip(0, 480), a.clone()];
    h.app.project.tracks = vec![t.clone()];
    rawdawg_project::validate(&h.app.project).unwrap();
    let render = |h: &Harness| {
        let opts = rawdawg_audio_engine::offline::OfflineOptions { mode: rawdawg_audio_engine::commands::TransportMode::Song, end_tick: Some(Tick(1200)), ..Default::default() };
        rawdawg_audio_engine::offline::render_project(&h.app.project, &opts).unwrap().0
    };
    let before = render(&h);
    let mut cmds = Vec::new();
    super::playlist::split_clips_at(&mut h.app, &mut cmds, &[a], 480);
    for cmd in cmds {
        h.app.apply(cmd);
    }
    assert_eq!(h.app.project.clips.len(), 3, "split");
    let after = render(&h);
    let diff = before.iter().zip(&after).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert!(diff < 1e-6, "the same sound: {diff}");
}

#[test]
fn copies_of_a_splits_halves_keep_their_link_and_a_copied_right_half_alone_does_not() {
    // review 6416545368: a split's right half records its left half; copies (Ctrl-drag,
    // Duplicate) keep that link between the copies of both halves, and a copy of the right half
    // alone is a clip of its own
    use rawdawg_project::{Clip, ClipContent};
    use rawdawg_types::units::Tick;
    let h = Harness::new(None);
    let pid = h.app.project.patterns[0].id;
    let left = Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: rawdawg_types::TrackId::new(),
        start_tick: Tick(0),
        length_ticks: Tick(480),
        muted: false,
        content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(0), looped: false },
    };
    let right = Clip { split_from: Some(left.id), id: rawdawg_types::ClipId::new(), start_tick: Tick(480), ..left.clone() };
    let both = super::playlist::copy_clips([(left.clone(), Some(Tick(3840))), (right.clone(), Some(Tick(4320)))].into_iter());
    assert_eq!(both[1].split_from, Some(both[0].id), "the copies keep their link");
    assert!(both[0].id != left.id && both[1].id != right.id);
    let alone = super::playlist::copy_clips([(right, None)].into_iter());
    assert_eq!(alone[0].split_from, None, "a right half copied alone is a clip of its own");
}

#[test]
fn two_splits_in_either_order_change_nothing_heard() {
    // review 6416545368's adversarial pass: a note from 400 to 600 in a clip [0, 960). Split at
    // 480, then at 240 (the left half again), or at 240 then 480: the right half the first split
    // made carries on the new middle piece, and the song sounds as before
    use rawdawg_project::{Clip, ClipContent, Note, Track};
    use rawdawg_types::units::Tick;
    for order in [[480, 240], [240, 480]] {
        let mut h = Harness::new(None);
        let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..rawdawg_synthesizer::Patch::default().amp_env };
        h.app.project.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { amp_env: short, ..Default::default() }).unwrap();
        let pid = h.app.project.patterns[0].id;
        h.app.project.patterns[0].lanes[0].notes = vec![Note {
            unlatch_keeps: false,
            unlatch_spares_steps: false,
            unlatch: None,
            order: None,
            choke: None,
            id: rawdawg_types::NoteId::new(),
            tick: Tick(400),
            duration_ticks: Tick(200),
            pitch: 60,
            velocity: 0.8,
            channel: 0,
        }];
        let t = Track { id: rawdawg_types::TrackId::new(), name: "1".into(), color: None, mute: false, solo: false, height: None, mixer_id: None };
        let k = Clip {
            split_from: None,
            id: rawdawg_types::ClipId::new(),
            track_id: t.id,
            start_tick: Tick(0),
            length_ticks: Tick(960),
            muted: false,
            content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(0), looped: false },
        };
        h.app.project.clips = vec![k.clone()];
        h.app.project.tracks = vec![t];
        let render = |h: &Harness| {
            let opts =
                rawdawg_audio_engine::offline::OfflineOptions { mode: rawdawg_audio_engine::commands::TransportMode::Song, end_tick: Some(Tick(1200)), ..Default::default() };
            rawdawg_audio_engine::offline::render_project(&h.app.project, &opts).unwrap().0
        };
        let before = render(&h);
        for at in order {
            // (the clip that spans the point: the original keeps its id on its left half)
            let c = h.app.project.clips.iter().find(|c| c.start_tick.0 < at && c.end_tick().0 > at).unwrap().clone();
            let mut cmds = Vec::new();
            super::playlist::split_clips_at(&mut h.app, &mut cmds, &[c], at);
            for cmd in cmds {
                h.app.apply(cmd);
            }
        }
        assert_eq!(h.app.project.clips.len(), 3, "{order:?}: three pieces");
        let after = render(&h);
        let diff = before.iter().zip(&after).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(diff < 1e-6, "{order:?}: the same sound: {diff}");
    }
}

#[test]
fn ctrl_d_duplicates_a_splits_halves_with_their_link() {
    // review 6416545368's adversarial pass: Duplicate (Ctrl+D in the playlist) through the app
    use rawdawg_project::{Clip, ClipContent};
    use rawdawg_types::units::Tick;
    let mut h = Harness::new(None);
    let pid = h.app.project.patterns[0].id;
    let track = h.app.project.tracks.first().map(|t| t.id).unwrap_or_else(|| {
        let t = rawdawg_project::Track { id: rawdawg_types::TrackId::new(), name: "1".into(), color: None, mute: false, solo: false, height: None, mixer_id: None };
        let id = t.id;
        h.app.project.tracks.push(t);
        id
    });
    let left = Clip {
        split_from: None,
        id: rawdawg_types::ClipId::new(),
        track_id: track,
        start_tick: Tick(0),
        length_ticks: Tick(480),
        muted: false,
        content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(0), looped: false },
    };
    let right = Clip {
        split_from: Some(left.id),
        id: rawdawg_types::ClipId::new(),
        start_tick: Tick(480),
        content: ClipContent::Pattern { pattern_id: pid, source_offset_ticks: Tick(480), looped: false },
        ..left.clone()
    };
    h.app.project.clips = vec![left.clone(), right.clone()];
    h.frame(vec![]);
    h.app.playlist.selection = [left.id, right.id].into_iter().collect();
    h.app.key_target = super::KeyTarget::Playlist;
    h.key(egui::Key::D, egui::Modifiers::CTRL);
    h.frame(vec![]);
    assert_eq!(h.app.project.clips.len(), 4, "both halves duplicated");
    let copy_left = h.app.project.clips.iter().find(|c| c.id != left.id && c.split_from.is_none()).expect("the left half's copy").id;
    let copy_right = h.app.project.clips.iter().find(|c| c.id != right.id && c.split_from.is_some()).expect("the right half's copy");
    assert_eq!(copy_right.split_from, Some(copy_left), "the copies keep their link");
}

#[test]
fn a_split_leaves_another_clips_entry_state_as_it_was() {
    // review 6417011446 (2): pattern P (a bend to 0.5 at tick 100, a note at 600) in clip A
    // [0, 960) on track 1, and in clip D on track 2 from 480 entering at 480; pattern Q, on track
    // 3 at 300, bends to 1. D enters P with its state (the bend at 0.5) at 480, and the note at 600
    // plays at 0.5. Split A at 480: D keeps that entry state (its left neighbour is a seam Split
    // made, not a clip's end), and the song sounds the same
    use rawdawg_project::{Clip, ClipContent, ControllerEvent, ControllerKind, Lane, Note, Track};
    use rawdawg_types::units::Tick;
    // (without D too: the right half itself carries on, and restores no state at the seam)
    for with_d in [true, false] {
        let mut h = Harness::new(None);
        let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..rawdawg_synthesizer::Patch::default().amp_env };
        h.app.project.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { amp_env: short, ..Default::default() }).unwrap();
        let channel = h.app.project.channels[0].id;
        let bend = |tick: i64, value: f32| ControllerEvent { id: rawdawg_types::ControllerEventId::new(), tick: Tick(tick), channel: 0, kind: ControllerKind::PitchBend { value } };
        let p_id = h.app.project.patterns[0].id;
        h.app.project.patterns[0].length_ticks = Tick(960);
        h.app.project.patterns[0].lanes = vec![Lane {
            channel_id: channel,
            notes: vec![Note {
                unlatch_keeps: false,
                unlatch_spares_steps: false,
                unlatch: None,
                order: None,
                choke: None,
                id: rawdawg_types::NoteId::new(),
                tick: Tick(600),
                duration_ticks: Tick(200),
                pitch: 60,
                velocity: 0.8,
                channel: 0,
            }],
            controllers: vec![bend(100, 0.5)],
        }];
        let mut q = h.app.project.patterns[0].clone();
        q.id = rawdawg_types::PatternId::new();
        q.lanes = vec![Lane { channel_id: channel, notes: vec![], controllers: vec![bend(0, 1.0)] }];
        let q_id = q.id;
        h.app.project.patterns.push(q);
        let track = |name: &str| Track { id: rawdawg_types::TrackId::new(), name: name.into(), color: None, mute: false, solo: false, height: None, mixer_id: None };
        let (t1, t2, t3) = (track("1"), track("2"), track("3"));
        let clip = |track_id, pattern_id, start: i64, length: i64, offset: i64| Clip {
            split_from: None,
            id: rawdawg_types::ClipId::new(),
            track_id,
            start_tick: Tick(start),
            length_ticks: Tick(length),
            muted: false,
            content: ClipContent::Pattern { pattern_id, source_offset_ticks: Tick(offset), looped: false },
        };
        let a = clip(t1.id, p_id, 0, 960, 0);
        h.app.project.clips = vec![a.clone(), clip(t2.id, p_id, 480, 480, 480), clip(t3.id, q_id, 300, 100, 0)];
        if !with_d {
            h.app.project.clips.remove(1);
        }
        h.app.project.tracks = vec![t1, t2, t3];
        rawdawg_project::validate(&h.app.project).unwrap();
        let render = |h: &Harness| {
            let opts =
                rawdawg_audio_engine::offline::OfflineOptions { mode: rawdawg_audio_engine::commands::TransportMode::Song, end_tick: Some(Tick(1000)), ..Default::default() };
            rawdawg_audio_engine::offline::render_project(&h.app.project, &opts).unwrap().0
        };
        let before = render(&h);
        let mut cmds = Vec::new();
        super::playlist::split_clips_at(&mut h.app, &mut cmds, &[a], 480);
        for cmd in cmds {
            h.app.apply(cmd);
        }
        assert_eq!(h.app.project.clips.len(), if with_d { 4 } else { 3 }, "split");
        let after = render(&h);
        let diff = before.iter().zip(&after).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(diff < 1e-6, "with D {with_d}: the same sound: {diff}");
    }
}

#[test]
fn a_song_take_keeps_an_all_notes_off_after_its_notes_end_and_plays_it() {
    // review 6417011446's adversarial pass: as below, with the latched arpeggio stopped by its
    // sender's All Notes Off (the pedal up) where the choke was: the take reaches it
    // review 6406164792 (1): a latched arpeggio recorded in Song mode, C4's key-up at tick 100 and
    // its choke at tick 5000, past the first bar: the take's pattern and clip reach the choke, and
    // the song stops there
    use rawdawg_audio_engine::commands::RecordedEvent;
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    let mut h = Harness::new(None);
    let arp = rawdawg_synthesizer::arp::ArpSettings { on: true, latch: true, ..Default::default() };
    let short = rawdawg_dsp::envelope::AdsrParams { attack_s: 0.0, release_s: 0.001, ..rawdawg_synthesizer::Patch::default().amp_env };
    h.app.project.channels[0].instrument.state = serde_json::to_value(rawdawg_synthesizer::Patch { amp_env: short, arp, ..Default::default() }).unwrap();
    let cid = h.app.project.channels[0].id;
    let tempo = h.app.project.tempo_map().unwrap();
    let sr = h.app.project.sample_rate_hz;
    let pid = rawdawg_types::PatternId::new();
    let mut take = rawdawg_audio_engine::record::Take::new(pid, cid, i64::MAX / 4, 0, false, tempo, sr, 0.0);
    let dev = EventSource::MidiDevice(0);
    // 25 frames a tick (120 BPM, 48 kHz)
    for (frame, event) in [
        (0, TimedEvent::note_on(0, dev, 0, 1, 60, 0.8)),
        (2500, TimedEvent::note_off(0, dev, 0, 1, 60)),
        (125_000, TimedEvent::new(0, dev, 0, EventKind::Control { cc: 123, value: 0.0 })),
    ] {
        take.push(RecordedEvent { frame, clock: frame, event });
        // (as the engine tells it: the All Notes Off took the latched C4 from the arpeggiator)
        if frame == 125_000 {
            take.arp_release(frame, rawdawg_dsp::processor::PressId { source: dev, channel: 0, note_id: 1, key: 60 }, false, true, true, false);
        }
    }
    h.app.record.take = Some(take);
    h.app.record.song_pattern = Some((pid, "Take".into()));
    h.app.finish_take(200_000);
    let pattern = h.app.project.pattern(pid).expect("the take's pattern");
    let clip = h.app.project.clips.iter().find(|c| matches!(c.content, rawdawg_project::ClipContent::Pattern { pattern_id, .. } if pattern_id == pid)).expect("its clip");
    assert!(pattern.length_ticks.0 >= 5000 && clip.length_ticks.0 >= 5000, "the take reaches its All Notes Off: {} {}", pattern.length_ticks.0, clip.length_ticks.0);
    let opts = rawdawg_audio_engine::offline::OfflineOptions {
        mode: rawdawg_audio_engine::commands::TransportMode::Song,
        end_tick: Some(rawdawg_types::units::Tick(12 * 960)),
        ..Default::default()
    };
    let (l, _, _) = rawdawg_audio_engine::offline::render_project(&h.app.project, &opts).unwrap();
    let last = l.iter().rposition(|v| v.abs() > 1e-4).unwrap_or(0);
    // (a step every 6000 frames, sounding half of it: the one at 120 000 plays, the one at
    // 126 000, after the choke at 125 000, does not)
    assert!((120_000..126_000).contains(&last), "the song stops at the All Notes Off: {last}");
}

#[test]
fn a_panic_extends_a_song_take_only_when_its_arpeggiator_kept_the_notes() {
    // the adversarial pass on review 6418077480, reviews 6418551113 to 6420564261: a note from
    // tick 0 to 100 in Song mode, then a panic at tick 5000. Where the engine tells the take the
    // panic took the press from the arpeggiator (Latch kept it) the take reaches the panic (it
    // stopped the latched arpeggio there); told nothing (the arpeggiator off, or on without
    // Latch, the step over), nothing was kept: a one-bar take, as before
    use rawdawg_audio_engine::commands::RecordedEvent;
    use rawdawg_types::events::{EventKind, EventSource, TimedEvent};
    let dev = EventSource::MidiDevice(0);
    for told in [true, false] {
        let mut h = Harness::new(None);
        h.app.selected_channel = Some(h.app.project.channels[0].id);
        let sr = h.app.project.sample_rate_hz;
        h.app.start_take(0, sr, rawdawg_audio_engine::commands::TransportMode::Song, 0);
        let take = h.app.record.take.as_mut().expect("a take");
        take.push(RecordedEvent { frame: 0, clock: 0, event: TimedEvent::note_on(0, dev, 0, 1, 60, 0.8) });
        take.push(RecordedEvent { frame: 2500, clock: 2500, event: TimedEvent::note_off(0, dev, 0, 1, 60) });
        take.push(RecordedEvent { frame: 125_000, clock: 125_000, event: TimedEvent::new(0, EventSource::Transport, 0, EventKind::AllNotesOff { source: None }) });
        if told {
            take.arp_release(125_000, rawdawg_dsp::processor::PressId { source: dev, channel: 0, note_id: 1, key: 60 }, false, true, true, false);
        }
        let pid = h.app.record.song_pattern.as_ref().expect("a song take").0;
        h.app.finish_take(200_000);
        let length = h.app.project.pattern(pid).expect("the take's pattern").length_ticks.0;
        if told {
            assert!(length >= 5000, "told: the take reaches the panic: {length}");
        } else {
            assert_eq!(length, 3840, "told nothing: one bar");
        }
    }
}
