# ADR 0025 — An export plays third-party plugins through copies of its own

Status: proposed · Date: 2027-01-02 · Issue #101 ·
Requirements: IO-06, PLUG-02; `docs/PLUGIN_API.md` §3, `docs/ARCHITECTURE.md` "Offline renderer"

## Context

IO-06 says an export uses the same engine as playback. It did for everything rawDAWg makes
itself, but the offline renderer compiled its plan without a plugin provider (`NoExternals`): a
hosted CLAP or VST3 instrument was silent in the file and a hosted effect was passed through
(issue #101). Since 7758674 the dialog and the command line say which plugins a file lacks, after
it is written.

Three things stood in the way of simply passing the live plugins to the renderer:

- ADR 0004 keeps one plugin instance for each project instance. Its main-thread half belongs to
  the UI thread, its audio half is in the plan the audio thread plays. An export runs on a worker
  thread, with an engine of its own, at its own sample rate and block size, faster than real
  time, while playback goes on.
- `docs/PLUGIN_API.md` §3 asks that an export with a plugin placeholder "requires explicit
  confirmation". The list came after the render.
- `docs/ARCHITECTURE.md` asks that plugins which need real time "report unsupported offline mode".

## Decision

1. **Copies.** When an export starts, rawDAWg makes a second instance of each third-party plugin
   of the project, from the same catalog entry as the live one, on the main thread: create it,
   put it in offline mode, load its state, activate it for the export's sample rate and block
   size. Only its audio half goes to the export's thread, inside the plan the export renders. The
   main-thread halves stay where they were made, owned by the export (`ExportPlugins`), until the
   export's thread has ended; then they take their audio halves back, deactivate and are
   destroyed, on the main thread. This is ADR 0004's split, with the export's thread in the place
   of the audio thread.
2. **State.** A copy gets the state the live instance holds when Export is pressed (asked of the
   plugin then, on the main thread), so the file has what is heard, also an edit that has not
   reached the project yet. Where there is no live instance (the command line, a plugin rawDAWg
   has not loaded), it gets the state the project stores. A plugin that gives no state gets the
   live instance's parameter values.
   So the live instance has to follow the project. With audio running the next plan loads a state
   that Undo, Redo or opening a project changed. Without audio no plan is compiled: there Undo and
   Redo load it themselves, and an instance that the project has no state for, or that belongs to
   the document before, is made anew. Settings that waited for a VST3 plugin to be activated are
   replaced by a state loaded since (issue #247), or the copy would get them.
3. **Offline mode.** CLAP: the `render` extension is set to offline where the plugin has it; a
   plugin that says it has a hard real-time requirement is not rendered. VST3: `kOffline` in
   `setupProcessing` and in every `process` call; a plugin that refuses that setup is set up as for
   playback.
4. **What is left out, asked first.** A plugin without a copy is the stand-in it was (an
   instrument silent, an effect passed through), for whatever reason: not in the catalog,
   quarantined, safe mode, its state file missing, a second instance, its state or its activation
   refused, real time only. After the plan is compiled and before a frame is rendered, when the
   file will lack something that the chosen pattern, song or range plays (the existing
   `left_out` report: plugins and sound files), the export asks whoever started it
   (`Export::incomplete`). The dialog lists the lines with **Export without them** and
   **Cancel**; the command line goes on, prints them and returns 3, as before. Each plugin's line
   now ends with the reason. The finished export still lists them. The list scrolls, so the
   buttons stay in the window; closing the dialog at the question is a Cancel, and a dialog that
   was closed before the question came is brought back.
   A third-party effect that plays may be keyed by its sidechain, which the engine cannot see:
   it is taken to listen, so a missing plugin or sound that reaches the file only as its key is
   named too.
5. **Problems while rendering.** The adapters mute a block a plugin fails or fills with invalid
   samples, drop a note or a setting the plugin cannot take, and count each. The render says
   which third-party plugins the chosen range played (`RenderStats::plugins_played`, by the same
   rules as `left_out`), and an export names each of those whose copy counted a problem, among
   what the file lacks. What a plugin did that the range does not play is not missing from the
   file.
6. **The engine loads no plugin.** `offline::Export` takes an `ExternalPlugins` provider, as the
   live compile does. `PreparedExternals` hands over processors made beforehand, one for each
   instance. The existing functions (`render_project`, `export_project`, …) stay and play no
   third-party plugin.
7. **Command line.** `--headless-render` makes its copies from the user's catalog (or
   `--catalog`), renders on its main thread, and leaves the plugins out with `--safe-mode`.

## Scope

Changes: the offline renderer's entry points, the export dialog (start, question, end, closing
while an export runs), `--headless-render`, and the offline switch of the two hosting adapters.

Also, for decision 2: a hosted plugin follows Undo, Redo and opening a project without audio.

Unchanged: live hosting while audio runs and ADR 0004, the project format, the scanner and the
catalog, how a plugin's state gets into the project, what `left_out` counts as played, MIDI export, and
`cargo xtask render` (no provider: it plays no third-party plugin and says so).

## Invariants

1. **Playback is not touched.** An export calls no function of a live instance except reading its
   state and parameter values on the main thread. It changes neither the live instances, nor the
   project, nor its undo history.
2. **Threads.** Every main-thread function of a copy runs on the thread that created it. Its
   `process` runs only on the export's thread. A copy is deactivated and destroyed only after
   that thread has ended and its audio half is back: when the export finishes, fails, is
   cancelled, is refused at the question, or rawDAWg closes while it runs.
3. **One configuration.** A copy is activated for the sample rate, block size and event budget the
   export renders with (`OfflineOptions::prepare_spec`, which the renderer itself uses). A half
   made for another rate or a smaller block fails the export; it never plays.
4. **Nothing is lost silently.** A plugin that the chosen range plays and that is not in the file,
   or that failed while rendering, is named: before the render where that is known, and in the
   result. A plugin the range does not play is not named.
5. **The moment of Export.** The file has each plugin's state as of the press of Export; what is
   changed afterwards is not in it.
6. **Projects without third-party plugins** export as before, sample for sample.

## Failure model

- A plugin that allows one instance only, or refuses the state, the activation or the start of
  processing for its copy: left out and named with the reason; the copy is destroyed at once.
- The plugin's file changed or went since the scan: as above.
- The export is cancelled at any step, fails to write, or the question is answered with Cancel:
  the copies end as in invariant 2, and no earlier file is replaced (as before).
- rawDAWg is closed while an export with copies runs: the export is cancelled and its thread
  joined first.
- The project, or a plugin, is edited while the export runs: the export has its own snapshot and
  its own instances.
- A plugin fails or returns invalid samples in some blocks: named (decision 5).

Not withstood, as in live hosting (ADR 0004): a plugin that crashes or hangs in `process` or in a
main-thread call takes rawDAWg with it.

## Accepted limitations

- **Memory and start-up.** While an export runs, each of its plugins exists twice. The copies are
  made on the main thread when Export is pressed: the window waits for them, as it does when a
  project is opened.
- **Only what a plugin saves.** What a plugin keeps out of its state (a running LFO or sequencer
  position, a random seed, a sample it can no longer find) is not in the copy, so the file can
  differ from what was heard, and two exports from each other.
- **The plugin that plays wins over the project.** That is what an edit needs that has not
  reached the project yet. It also holds where the two disagree for another reason: with audio
  running, undoing the first change to a plugin does not reach it (issue #240: the project stores
  no state to load), so the change is still heard, and is in the file. A command-line render of
  the saved project does not have it.
- **Automation that already played.** A copy starts with the values its plugin is at. A
  parameter that automation moved during playback starts the export there, until the curve's
  first point: as playback from the start does.
- **Plugins that ignore offline mode** and load their sounds in the background can start silent.
- **Real-time-only plugins** are left out; there is no real-time export.
- **Every third-party plugin of the project gets a copy**, also one the chosen range does not
  play.
- The copies get no main-thread callbacks or timers (issue #238, as live instances without an
  open window) and have no window.
- A plugin's tail is unknown to the engine, as before: the file ends after the chosen Tail.
- `cargo xtask render` and other callers without a provider play no third-party plugin.

## Alternatives

- **Render through the live instances.** One instance each, and exactly the state that is heard.
  But playback would have to stop, every plugin be deactivated and activated again at the
  export's rate and once more afterwards, and a cancelled or failed export put all of it back;
  notes and tails of the render would stay in the live plugin. The owner's projects play while
  they export today.
- **Create the copies on the export's thread.** No wait at the start. CLAP and VST3 bind a
  plugin's main-thread functions to the host's one main thread; plugins share state between
  their instances on that assumption.
- **Record the master in real time.** Always what is heard, but as slow as the song and open to
  the dropouts of the moment. It may come later for real-time-only plugins.
- **Ask on the main thread before starting,** from the list of unavailable plugins. It would ask
  about plugins the chosen range never plays; the compiled plan knows.

## Compatibility

No change to the project format or to the command line's exit codes. Files exported from
projects with third-party plugins now contain them. `clack-extensions` gains the `render`
feature of the version already pinned.

## Verification

- `crates/plugin-host/tests/export_copies.rs`: a copy of rawDAWg's own synth and delay, CLAP and
  VST3, put in offline mode and rendered on another thread, equals the native render; the VST3
  copy is told `kOffline`. `clap_offline.rs`: a CLAP plugin of the test with the `render`
  extension is told offline before it is activated, one that declines plays all the same, one
  with a real-time requirement is refused.
- `crates/audio-engine/tests/engine.rs`: `Export` plays the processors it is given, names those
  it is not with their reason, asks before rendering and stops at a refusal without writing; a
  missing plugin that only keys a plugin that plays is named, and the render says which played.
- `crates/app/src/ui/tests.rs`: an export of a project with a hosted instrument and a hosted
  effect has their sound and no warning, with the state of the live instance; a plugin without a
  catalog entry brings the question, **Cancel** (or closing the dialog) writes nothing and
  renders nothing, **Export without them** writes and lists, the buttons stay in the window with
  25 lines; closing rawDAWg during an export ends it first; a plugin that had problems is named
  only when it played; playback's instances are as they were; without audio, an export after
  Undo, Redo or opening the project again has the state the project has.
- `crates/app/tests/headless_render.rs`: `--headless-render` with a catalog renders the hosted
  synth, and leaves it out with `--safe-mode` (exit 3).
- Not verifiable here (`docs/verification/open-gates.md`): independent third-party instruments
  and effects, in both formats, on Windows and Ubuntu, among them a sample player.
