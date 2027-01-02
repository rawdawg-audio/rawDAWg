# Implementation plan — no terminal window on Windows

Status: implemented on branch `fix/windows-no-console` (ADR 0026 records the decision; the
Windows 11 desktop gate is open) · Date: 2027-01-02 · Requirements: PLAT-01, PLAT-04, QUAL-04 ·
Reported by the owner on rawDAWg 0.11.0, Windows 11, portable build

Implementation note: what the plan assumed about Windows was measured before the code was written,
and two things came out differently. ADR 0026 describes what was built; where this plan differs,
the ADR is right.

- Closing a terminal ends every program attached to it. So a run that opens the window never joins
  the terminal (the fallback in "Failure model"), and its log is read with `rawdawg 2> log.txt`.
- `AttachConsole` replaces redirected handles too, and sets all three itself. So nothing opens
  `CONOUT$`, and the redirected handles are put back after attaching.
- A command-line mode attaches also when all of its output is redirected, and so does a scanner
  child: otherwise Ctrl+C in the terminal would not end it.
- A command-line mode that fails never shows a message box: with nobody there it would never end,
  against invariant 6. Only a usage error and a window that cannot open show one.
- PowerShell scripts do not wait either unless the output is piped, which accepted limitation 1
  does not say. `packaging/windows/test-upgrade.ps1`, which the table below misses, needed it.
- The terminal, the redirections and the message box, planned as manual checks, are automated
  tests in a pseudoconsole.

## Goal

Starting rawDAWg on Windows shows the rawDAWg window and nothing else: no terminal window
beside it, from Explorer, the Start-menu shortcut, a pinned taskbar item or a double-clicked
`.rawdawg` / `.rawdawgpreset` file. The command-line modes of the same executable
(`--headless-render`, `--scan-plugins`, `--list-audio-devices`, `--audio-backends`, the smoke
tests, `--help`, `--version`) keep working wherever a program or a script runs them.

## What exists today

| Piece | Where | State |
|---|---|---|
| Subsystem of `rawdawg.exe` | `crates/app/src/main.rs` (no `windows_subsystem` attribute anywhere in the repository) | linked as a **console** program: Windows creates a terminal for it whenever its parent has none (Explorer, a shortcut, a file association) |
| One executable, two roles | `crates/app/src/cli.rs` `run` | the GUI and every command-line mode are the same `rawdawg.exe`; the scanner children are this executable too (`crates/app/src/plugins.rs:31`, `std::env::current_exe`) |
| Log | `main.rs:16`, `env_logger` to standard error, level `info` | it is what fills the terminal in the report (wgpu adapters, MIDI, the ASIO stream error) |
| Fatal errors | `main.rs:21` `eprintln!("rawDAWg: {e:#}")`, exit 2; clap prints its own errors | written to standard error only |
| Scanner children | `crates/plugin-host/src/scan.rs:218` | standard input null, output and error piped |
| Other children started by the app at run time | none (every other `Command::new` is in tests or `xtask`) | |
| Callers that read the output | `xtask/src/package.rs:763` (`--audio-backends`), `xtask/src/verify.rs:1302`, `:1390`, `:1401`, `crates/app/tests/headless_render.rs`, `crates/app/tests/plugin_scan.rs`, `.github/workflows/ci.yml:95`, `release.yml:259-260` | all through pipes or a waiting shell (bash), none through an interactive terminal |
| Installer | `packaging/windows/rawdawg.wxs:38-52` | the shortcut and the two `open` verbs start `rawdawg.exe` directly; nothing to change |
| `windows-sys` in the app | `crates/app/Cargo.toml:55` | a dev-dependency only (the icon test) |
| Standard input | nothing in the app or the scanner reads it | |

## Decision

`rawdawg.exe` becomes a **Windows GUI-subsystem** program, in every build profile, and joins the
terminal it was started from when there is one.

1. `#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]` on the binary crate.
   Windows never creates a console for a GUI-subsystem program; this alone removes the window.
   `not(test)` keeps the unit-test harness built from the same crate a console program.
2. At the very start of `main`, before the logger is set up and before clap runs, a small
   Windows-only module (`crates/app/src/console.rs`, a no-op elsewhere) restores output for the
   person who did start it from a terminal: for standard output and standard error separately,
   if the handle the process was given is missing or unusable (`GetStdHandle` returns null or
   `INVALID_HANDLE_VALUE`, or `GetFileType` reports `FILE_TYPE_UNKNOWN`), it calls
   `AttachConsole(ATTACH_PARENT_PROCESS)` once and, if that succeeds, points that handle at
   `CONOUT$` with `SetStdHandle`. A handle that already leads somewhere (a pipe, a file, `NUL`,
   a console handle passed on by `cargo run`) is never touched. Rust's standard library looks
   the handle up on every write, so `println!`, `eprintln!` and `env_logger` need no change.
3. A fatal start-up error that nobody could read is shown in a message box. `main` parses with
   `Args::try_parse()`; an error from clap or from `cli::run` goes to standard error when that
   handle is usable after step 2, and to `MessageBoxW` (title `rawDAWg`, the same text)
   otherwise. `--help` and `--version` with no output attached show nothing and exit 0.

Same in debug and release: the CI test run uses debug builds, and a behaviour that exists only
in release builds would be untested.

### Alternatives considered

- **Stay a console program and hide or free the console at start-up.** The terminal still
  flashes, and with Windows Terminal as the default terminal it is a whole window. Rejected: it
  does not meet the goal.
- **GUI subsystem in release builds only** (`not(debug_assertions)`). Rejected: two behaviours,
  and the tested one would not be the shipped one.
- **Two executables: `rawdawg.exe` (GUI) and a console companion** (`rawdawg.com` in the
  installed folder, found first by `PATHEXT`, which starts `rawdawg.exe` with its handles, waits
  and returns its exit status; the pattern of `devenv.com`). This is the only way to make an
  interactive `cmd` or PowerShell prompt wait for the command-line modes. Not chosen for this
  change: a second binary in the MSI, the portable zip and the package checks, plus Ctrl+C and
  kill-on-close handling in the launcher, for a use no test, script or document here depends on.
  It can be added later without changing anything in this plan (owner decision 1).

## Owner decisions

1. **Interactive prompts do not wait (accepted limitation 1): accepted by the owner on 2027-01-02**,
   and documented in the user guide. The console companion is not built.

## Scope

Changes:

- `crates/app/src/main.rs`: the subsystem attribute, the call into `console`, `try_parse`, one
  place that reports a fatal error.
- `crates/app/src/console.rs` (new): `attach_parent_console()` and `report_fatal(&str)`.
  Windows code behind `#[cfg(windows)]`, each `unsafe` block with its `SAFETY:` comment.
- `crates/app/Cargo.toml`: `windows-sys` becomes a Windows dependency of the binary (features
  `Win32_Foundation`, `Win32_System_Console`, `Win32_Storage_FileSystem`,
  `Win32_UI_WindowsAndMessaging`); the dev-dependency keeps what the tests add
  (`Win32_System_LibraryLoader`, `Win32_System_Threading`). No new crate: `windows-sys` 0.101.0
  is already in `Cargo.lock`.
- `xtask/src/package.rs`: `require_gui_subsystem(&exe)` next to `require_asio` and
  `require_icon` in `windows_payload`: a Windows package is refused when its `rawdawg.exe` is a
  console program.
- `crates/app/tests/windows_console.rs` (new, Windows only): the tests below.
- Docs: ADR 0026, `docs/USER_GUIDE.md` ("Starting", "Troubleshooting"),
  `docs/verification/requirements.md` (PLAT-01), `docs/verification/open-gates.md` (the manual
  gate below).

Left untouched:

- Linux: no behaviour change; `console` compiles to nothing there.
- The command-line interface itself: flags, output formats, exit statuses.
- Where the log goes. It stays on standard error; there is still no log file. Someone who needs
  the log on Windows starts `rawdawg.exe` from a terminal or redirects it (`rawdawg 2> log.txt`).
- The scanner protocol and `crates/plugin-host`.
- The exported CLAP and VST3 plugins (DLLs, no subsystem of their own).
- `packaging/windows/rawdawg.wxs`.
- The audio error visible in the report ("Stream reset was requested by the ASIO driver"): a
  separate matter, not part of this change.

## Invariants

1. On Windows, `rawdawg.exe` is a GUI-subsystem executable in every profile, and a Windows
   package cannot be produced from one that is not.
2. rawDAWg never creates a console: it does not call `AllocConsole`, and it starts no
   console-subsystem child process. Today its only children are itself (the scanner). A future
   child that is a console program must be started with `CREATE_NO_WINDOW`.
3. Output that was directed somewhere stays there. A standard handle that is usable at start-up
   is never replaced, so a pipe or a file receives exactly the bytes it receives today (the
   scanner's JSON report, `--list-audio-devices`, `--audio-backends`, the render summary).
4. The console code runs once, on the main thread, before the logger, clap, any other thread,
   any audio or plugin code, and never again. Nothing in it is reachable from the audio callback.
5. Exit statuses are unchanged in every mode.
6. Missing output is never an error: with no terminal and nothing redirected, every mode runs to
   the same result and exit status as with output attached.

## Failure model

- **No parent console** (Explorer, shortcut, file association, a service): `AttachConsole`
  fails; the handles stay unset; writes are discarded by the standard library; the GUI starts.
- **The parent console goes away while rawDAWg runs** (the user closes the terminal it was
  started from): later log writes fail and are dropped; rawDAWg keeps running. It is not a
  member of that console's process list by creation, so closing the terminal must not end it;
  this is checked in the manual gate (if Windows does end an attached process, the GUI mode
  stops attaching and only the command-line modes attach).
- **One handle redirected, the other not** (`rawdawg --list-audio-devices > devices.json` in a
  terminal): the file gets standard output, the terminal gets standard error.
- **`CONOUT$` cannot be opened after a successful attach**: that handle stays unset, as with no
  console.
- **The GUI cannot start** (no graphics adapter, a broken argument in a shortcut): the message
  goes to standard error if someone can read it, to a message box otherwise. The box is
  OS-owned, so it is not dark (PLAT-03's stated exception).
- **A panic** before or after the window opens: the message goes to standard error as today
  and is lost when there is none. Not made worse: today the terminal closes with the process.
- **A scanner child** always has piped handles: it never attaches and never shows a box (its
  errors go to its parent through the pipe, as today).

## Accepted limitations

1. **An interactive `cmd` or PowerShell prompt does not wait** for a GUI-subsystem program: the
   prompt returns at once, the output of a command-line mode appears after it, and
   `%ERRORLEVEL%` / `$LASTEXITCODE` is not set. Waiting callers are unaffected: batch files,
   `start /wait rawdawg …`, a pipe (`rawdawg --list-audio-devices | more`, `… | Out-Host`), a
   redirection, bash, and every program that starts rawDAWg and waits (xtask, CI, the tests).
   The user guide says so.
2. **The GUI's log lines appear in the terminal it was started from**, after the prompt has
   returned. That is the supported way to read the log on Windows.
3. **No log file.** A user who starts from Explorer has no log to send. A log file is a
   separate feature (location, size bound, privacy) and is not part of this change.
4. **Third-party code can still open a console.** A hosted plugin or an ASIO driver that calls
   `AllocConsole` is outside our control.
5. **`--help` and `--version` from a shortcut show nothing.**

## Steps

1. **ADR 0026** — the decision above, its alternatives and the compatibility note (command-line
   use from an interactive prompt changes; scripts do not).
2. **Subsystem and attach.** The attribute, `console::attach_parent_console()`, the dependency
   move. Check from Linux with the Windows clippy line (`DOCS_RS=1 … --target
   x86_64-pc-windows-msvc`).
3. **Fatal errors.** `try_parse`, `console::report_fatal`, the message box.
4. **Tests** (`crates/app/tests/windows_console.rs`), each mutation-checked:
   - *The executable is a GUI program.* Read `CARGO_BIN_EXE_rawdawg`, follow `e_lfanew` to the
     optional header and require `Subsystem == IMAGE_SUBSYSTEM_WINDOWS_GUI` (2). Mutation:
     remove the attribute.
   - *It runs with nothing attached, as Explorer starts it.* Start the executable with
     `CreateProcessW` directly (no `STARTF_USESTDHANDLES`, `DETACHED_PROCESS`, no inherited
     handles), `--headless-render` of the demo fixture to a temporary file; require exit status
     0 and a valid WAV of the expected length. Mutation: make a failed attach or a failed write
     fatal.
   - *Redirected output is left alone.* Already covered on Windows CI by `headless_render.rs`
     and `plugin_scan.rs` (pipes); add one case with standard output to a file and standard
     error to a pipe, comparing the file with the piped run byte for byte. Mutation: attach and
     replace handles unconditionally.
5. **Packaging check.** `require_gui_subsystem` in `windows_payload`, with a unit test of the
   header reader on the built binary (Windows) and a refusal test on a console executable.
6. **Docs and evidence.** User guide: "Starting" gets a Windows note (no terminal opens; the
   two ways to wait at a prompt; how to read the log), "Troubleshooting" gets the log line.
   `requirements.md`: PLAT-01 evidence. `open-gates.md`: the gate below, `NOT RUN`.
7. **All checks** from AGENTS.md "Checks", then the pull request with commands and statuses.

## Verification criteria

Automated (CI, Windows 2022):

- The three tests of step 4 and the packaging check of step 5 pass; each was seen to fail
  under its mutation.
- `cargo xtask verify --suite headless` and `--suite plugins` pass unchanged (they start
  `rawdawg.exe` through pipes: `--scan-plugins`, the scanner children, `--headless-render`).
- `ci.yml`'s `rawdawg.exe --audio-backends | tr … | tee` still lists ASIO; `release.yml`'s
  `--version` and `--headless-render` smoke steps pass.
- Ubuntu: every check passes with no behaviour change.

Manual, on Windows 11 with the MSI and with the portable zip (cannot run here: the development
machine is WSL2; recorded as an open gate, `NOT RUN`, never as passed):

1. Double-click `rawdawg.exe`; the Start-menu shortcut; a pinned taskbar item; double-click a
   `.rawdawg` folder marker and a `.rawdawgpreset`: the rawDAWg window and no terminal, with
   Windows Terminal and with Windows Console Host as the default terminal.
2. **Settings › Plugins › Scan plugin folders** with several plugins installed: no terminal
   flashes while the scanner children run.
3. From `cmd` and from PowerShell: `rawdawg --version` and `rawdawg --list-audio-devices` print
   in that terminal; `rawdawg --list-audio-devices > d.json` writes valid JSON;
   `rawdawg --audio-backends | more` prints; `start /wait rawdawg --headless-render … ` then
   `echo %ERRORLEVEL%` prints 0, and 2 for a project that does not exist.
4. Start the GUI from a terminal: the log appears there; close that terminal: rawDAWg keeps
   running.
5. A shortcut with a broken argument (`rawdawg.exe --no-such-flag`): a message box with clap's
   text, no terminal.
