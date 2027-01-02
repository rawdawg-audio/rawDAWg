# Open gates

What has not been verified yet, and how to verify it. These are the checks the release gate in
[`TESTING.md`](../TESTING.md) needs that no automated run can give: real hardware, real desktops,
independent hosts, clean machines, and decisions only the owner can make.

**Edit this file only when a gate opens, changes or closes.** What a change did and which checks
ran belongs in its pull request; per-requirement evidence is in [`requirements.md`](requirements.md);
bugs are [GitHub issues](https://github.com/rawdawg-audio/rawDAWg/issues). When a gate passes,
record the evidence in `requirements.md` (hardware runs in `hardware.md`, created by the first
one) and delete its section here. Never delete one that was not run.

- **BLOCKED**: needs hardware, software or a system the development machine does not have.
- **NOT RUN**: could be run by anyone with the systems named; nobody has.
- **PARTIAL**: some of it is done; the section says what is left.

Milestones M0 to M7 have passed their automated gates; M8 (packaging, robustness, performance,
releases) is in progress. The build, the tests, the headless and plugin suites and the packages
run in CI on Ubuntu 24.04 and Windows 2022 and are not listed here. The development machine is
Ubuntu 22.04 under WSL2: its audio device and its window system are bridges, so nothing measured
or seen there closes a gate below.

## Audio and MIDI hardware

### HW-01: real audio devices (PLAT-02) — BLOCKED

On real hardware, with WASAPI on Windows and ALSA, PipeWire and JACK on Ubuntu:

- `rawdawg --list-audio-devices`, then
  `rawdawg --audio-smoke --device <id> --buffer 256`. Record the device, backend, rate, buffer,
  xruns and duration in `docs/verification/hardware.md`.
- Recording: `rawdawg --capture-smoke --device <id>`, and a loopback take on each system (record
  the metronome, read the offset). This is also E2E-03.
- The `pipewire` and `jack` features are compile-time options that CI does not build.

### HW-02: low-latency audio on Windows (PLAT-02, IO-01, ADR 0010 and 0011) — BLOCKED

Focusrite Scarlett Solo with the Focusrite ASIO driver and a Korg microKEY2, with a Windows
package built by CI: the eleven steps of [`TESTING.md`](../TESTING.md) §6.1, recorded in
`docs/verification/hardware.md`. The 5–10 ms latency target is read from the driver, not
asserted. ASIO is not called validated until this passes (owner decision of 2026-12-02).

### MIDI-01: a physical MIDI keyboard (IO-01) — BLOCKED

- Settings › MIDI, enable the device, play: note on and off, velocity, sustain, pitch bend, and
  the notes released when it is disconnected.
- Velocity (issue #94, ADR 0023), on Windows and Ubuntu: set 2.00× and watch **Last note** while
  holding a chord and while playing; tick Fixed; record a take and compare its velocity lane with
  the monitor; restart rawDAWg; unplug and replug the keyboard, on Ubuntu also after plugging in
  another MIDI device first.
- With two keyboards of one model: set them differently, restart, answer the question in Settings,
  and on Windows move one to another socket.
- The synth's arpeggiator with a keyboard and a sustain pedal: the first step, the pedal, the
  latch (ADR 0020).

### WASAPI exclusive mode (TESTING §6) — not supported by the pinned CPAL

CPAL 0.18.2 opens WASAPI in shared mode only (no exclusive mode, no `IAudioClient3`). The
low-latency path on Windows is ASIO. Look again at a CPAL upgrade.

## Desktops

### GUI-01: a manual pass on real desktops (PLAT-03, QUAL-04) — BLOCKED

On Windows 11 and an Ubuntu desktop, at 1024×720, 1440×900 and 1920×1080 and at 100, 150 and
200 %: every surface is dark, the typing keyboard plays within 10 s of the first start, the plugin
editors open; screenshots go to `docs/verification/screenshots/`. The first pass (2026-11-26)
filed issues #5 to #22, since fixed; a second one should confirm them.

These features list their own steps for this pass:

- Save preset: [`save-into-user-preset.md`](../plans/save-into-user-preset.md), "Manual gates".
- The arpeggiator's strip at every size and scale: ADR 0020.
- Moving between open menus of the menu bar: ADR 0017.
- Per-oscillator Transpose: [`oscillator-transpose.md`](../plans/oscillator-transpose.md),
  "Not provable here".

### File windows (DATA-01, ADR 0009 and 0013) — BLOCKED

On Windows 11 and an Ubuntu desktop (GNOME or KDE).

**Open window:**

- File › Open… opens a dark-titled window centred on the main window and above it, out of the
  Windows taskbar, with the keyboard in the **Project:** field; clicking the main window brings it
  back to the front.
- A double click opens a project and goes into a folder; typing a name, a path and `~/…`, then
  Enter, works; Up, Down, Enter and Backspace walk the list; a click on a recent project shows it,
  a double click opens it.
- With unsaved changes the question replaces the field, its two right-hand answers greyed for a
  moment; Tab then Space chooses one, Enter does not; a screen reader announces and activates
  them.
- Escape and the close button open nothing.
- On Windows the drives are listed, and a network folder that answers slowly shows "Reading
  folder…" without freezing the window.

**Save As window:**

- File › Save As… opens a dark-titled window centred on the main window and above it, out of the
  Windows taskbar; clicking the main window brings it back to the front; typing, Enter, Escape,
  the arrows and Backspace work in it.
- On Windows, replace a project on a fixed drive (the old one is in the Recycle Bin), and try one
  on a network share and on a USB stick (refused with the reason).
- On Ubuntu, the replaced project shows in the file manager's trash with its original location and
  date and restores from there (rawDAWg writes the trash entry itself); a replace on another drive
  keeps the old project beside the new one and says so.
- Tab to Replace then Space replaces, Enter answers no; a screen reader announces and activates
  Replace.

### App icon (PLAT-01, PLAT-04, ADR 0014) — NOT RUN

- Windows 11: title bar, taskbar, Alt-Tab and Task Manager at 100 and 200 %; `rawdawg.exe` in
  Explorer; the Start-menu shortcut; Apps & features; the `.rawdawgpreset` icon; Save As and Open;
  a hosted plugin's top-level editor.
- Ubuntu 24.04 GNOME (Wayland and X11) with the deb installed: dock, Activities, app grid.

### Piano roll clipboard (CORE-03, ADR 0022) — NOT RUN

On Windows 11 and Ubuntu with a real keyboard. Only this shows that the window system sends the
clipboard events the headless tests inject.

- Select notes, Ctrl+C, Ctrl+V, drag the pasted group; Ctrl+X, Ctrl+V.
- Copy text in another program, then Ctrl+V in the roll pastes the notes.
- Ctrl+C and Ctrl+V inside the project-name field and the Save As window still edit text.
- Right-click empty grid at 100 and 150 % scaling: the menu is dark and not clipped at the roll's
  edges.

### Piano roll note pointers (CORE-03) — NOT RUN

On Windows 11 and Ubuntu: hover a note's right edge, see the ↔ pointer, stretch it; hover its body,
see the four-way arrow, move it; empty grid and Ctrl held show the normal arrow.
Plan: [`piano-roll-resize-cursor.md`](../plans/piano-roll-resize-cursor.md).

### Next drawn note (CORE-03) — NOT RUN

On Windows 11 and Ubuntu with a real mouse: click a long, quiet note and draw another; click a
short one and draw again; draw several notes by clicking near the right side of a cell: all keep
one length; click a note in a window about 1400 points wide: it does not move.
Plan: [`piano-roll-next-note.md`](../plans/piano-roll-next-note.md).

## Plugins

### PL-03: clap-validator — BLOCKED

Install clap-validator; `cargo xtask verify --suite plugins` runs it when it is on `PATH`.

### PL-04: the VST3 validator — BLOCKED

Needs a build of the SDK's validator and the `.vst3` bundle layout.

### PL-05: independent hosts — BLOCKED

Load the exported CLAP and VST3 plugins in an independent host on each system, with their editors;
record versions and paths. Include the synth's Transpose and arpeggiator parameters, and a
third-party instrument hosted in rawDAWg.

### Third-party plugins in an export (IO-06, PLUG-02, ADR 0025) — NOT RUN

Automated with rawDAWg's own plugins hosted as CLAP and VST3. Not run with independent plugins,
on either system. On Windows and on Ubuntu, in a project that plays at least one independent
instrument and one independent effect in each format, one of them a sample player:

- **File › Export…** while the song plays: the file has every plugin as it is heard, from its
  first note (a sample player that starts silent ignores offline mode: record which), and
  playback is not disturbed.
- Change a setting in a plugin's own window and export at once: the file has it.
- Export at another sample rate than the project's, and with **Stems**.
- Cancel during the render, and close rawDAWg during the render: no crash, no plugin left
  running, the earlier file stays.
- Remove a plugin from the catalog (or start with `--safe-mode`): the dialog asks before it
  renders and names the plugin with the reason; **Cancel** writes nothing.
- `rawdawg --headless-render` of the same project: the same file, exit code 0.
- A plugin that allows one instance only, if one is at hand: it is named, not silently missing.

## Packaging, performance and licences

### Packaging (PLAT-04) — PARTIAL

CI builds and uploads the deb, the MSI and the portable zip, and on its Windows Server 2022 machine
installs the MSI, replaces it with another build of its version and uninstalls it. Installing and
uninstalling the packages on clean Ubuntu 24.04 and Windows 11 machines is NOT RUN, and neither is
installing a release over an older release. Signing is an owner decision.

### Reference-workload benchmark (QUAL-04, TESTING §4) — PARTIAL

[`benchmarks.md`](benchmarks.md) has runs under WSL2 only. Left: the same workload on reference
hardware, bare metal, with a real-time-priority thread. The cause of the rare slow blocks is open;
find it there before optimising anything.

### ASIO licence terms (ADR 0010) — OWNER REVIEW

The Windows binary links the Steinberg ASIO SDK 2.3.4 under its GPLv3 option, which is compatible
with the AGPL-3.0 `LICENSE`. To confirm. A project licence incompatible with the GPL would need
Steinberg's proprietary agreement or `--cfg rawdawg_no_asio`.

## Known limits without an issue

Bugs and refactors belong in GitHub issues; these were noted while building and have none yet.

- Hosted plugins are always told the time signature is 4/4, whatever the project's is
  (`TransportView` in `crates/audio-engine/src/engine.rs`).
- A note from a MIDI device for a channel that was just added is dropped until the engine has
  installed the plan with that channel. Typed, clicked and UI-routed notes wait for it.

## Before this file

Until 2026-12-28 this and a log of the work were in `PROGRESS.md`. Older documents that name it
mean its last version: `git show addba08:PROGRESS.md`.
