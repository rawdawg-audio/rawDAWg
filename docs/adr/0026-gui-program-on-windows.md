# ADR 0026 — `rawdawg.exe` is a Windows GUI program that prints in the terminal it is started from

Status: accepted · Date: 2027-01-02 · Owner decision of 2027-01-02 (an interactive prompt does not
wait) · Plan: `docs/plans/windows-no-console.md` · Requirements: PLAT-01, PLAT-04, QUAL-04

## Context

Nothing set the subsystem of `rawdawg.exe`, so it was a console program, and Windows opened a
terminal beside the rawDAWg window whenever it was started from Explorer, a shortcut or a project
file. The same executable is the command-line tool (`--headless-render`, `--scan-plugins`,
`--list-audio-devices`, …) and the plugin scanner's child process, whose output people, scripts
and rawDAWg itself read.

What Windows does was measured on Windows 11 (build 26300) with a small GUI program started by
`cmd` in a pseudoconsole:

| Question | Result |
|---|---|
| Which standard handles does `cmd` give it? | none (null), except the ones it redirects |
| What becomes of a write to a missing handle in Rust? | discarded, reported as a success |
| What does `AttachConsole` do to the handles? | points all three at the terminal, **also the redirected ones** |
| The terminal is closed while the program is attached | **the program is ended** |
| The program attaches, then frees the console and goes on writing | the text is lost |

## Decision

1. **A GUI program in every build profile** (`windows_subsystem = "windows"` in
   `crates/app/src/main.rs`). Windows then never makes a terminal for it. The unit tests built from
   the same file stay a console program. `xtask package` refuses a `rawdawg.exe` that is not one.
2. **A run that prints and exits joins the terminal it was started from** (`console::join_terminal`)
   before the logger starts, and the handles that were redirected are put back afterwards. It joins
   also when all of its output is redirected, as a plugin scanner's is: Windows sends Ctrl+C, and the
   end of the terminal, only to the programs attached to it. Without that a redirected render went on
   after both, and a stopped scan left its scanner behind.
3. **A run that opens the window never joins it** (`Args::opens_window`): closing that terminal, or
   Ctrl+C in it, would end rawDAWg with the work in it. Its log is read by redirecting it.
4. **A start that fails where nobody could read why shows a message box**: an argument rawDAWg does
   not know, and a window that cannot open. A command-line mode that fails never shows one, because
   it would hold up a run nobody watches; its exit status tells.

## Alternatives

- **Hide or free the console at the start**: the terminal still flashes, and with Windows Terminal
  it is a whole window.
- **A GUI program in release builds only**: the tests would run the other one.
- **A second, console executable** (`rawdawg.com`, as Visual Studio has `devenv.com`), which starts
  `rawdawg.exe`, waits and returns its status. It is the only way to have an interactive prompt
  wait. It means another program in both Windows packages and its own handling of Ctrl+C. It can be
  added later without changing the above.

## Accepted limitations

- **An interactive `cmd` or PowerShell prompt does not wait** for a command-line mode: it returns
  at once, the output follows, and the exit status is not set. `start /wait`, a pipe, a batch file
  and every program that waits for its child are as before.
- **A PowerShell script does not wait either**, and `$x = rawdawg …` and `rawdawg … > file` take
  nothing (measured with Windows PowerShell 5.1). Piped (`rawdawg … | Out-String`), it waits, takes the output and sets
  `$LASTEXITCODE`; `packaging/windows/test-upgrade.ps1` does that.
- Started from a terminal, the window prints no log there; `rawdawg 2> log.txt` keeps it. There is
  no log file of its own, and a panic's message is lost without a redirection.
- An argument rawDAWg does not know, in a run with neither a terminal nor a redirection (a scheduled
  task, say), waits at the message box: at that point nothing tells which kind of run was meant.
- `--help` and `--version` started from a shortcut show nothing.
- A plugin or an ASIO driver can open a console of its own.

## Compatibility

Flags, output and exit statuses are unchanged, and so is Linux. Batch files, bash, pipes and programs
that wait for their child see no difference. Typing a command-line mode at a Windows prompt does,
and so does a PowerShell script that does not pipe it (the first two limitations).
`windows-sys`, already locked, becomes a Windows dependency of the app.

## Verification

`crates/app/tests/windows_console.rs` starts the built executable through Windows itself: its
subsystem, a render with no output to write to, `--version` and a usage error in a pseudoconsole,
each output redirected to a file with the other left to the terminal, Ctrl+C in a plugin scan with
all of its output redirected (the scan and its scanner both end), and the message box.
`only_a_run_that_prints_and_exits_opens_no_window` covers `opens_window`, and the xtask test
`a_program_that_opens_a_terminal_is_refused` the packaging check. The desktop itself is the open
gate "No terminal on Windows" in `docs/verification/open-gates.md`.
