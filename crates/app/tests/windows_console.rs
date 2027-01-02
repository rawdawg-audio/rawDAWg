//! `rawdawg.exe` opens no terminal, and still prints in the one it is started from (ADR 0026).
//! Windows only. `std::process::Command` always hands its child standard handles, so these tests
//! start it through Windows itself: as Explorer does, and from `cmd` in a terminal without a
//! window (a pseudoconsole).
#![cfg(windows)]

use std::io::{Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, LPARAM, STATUS_CONTROL_C_EXIT, WAIT_OBJECT_0};
use windows_sys::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DETACHED_PROCESS, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, GetProcessId, InitializeProcThreadAttributeList, OpenProcess,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetDlgItemTextW, GetWindowTextW, PostMessageW, WM_CLOSE};
use windows_sys::core::BOOL;

fn exe() -> String {
    std::path::absolute(env!("CARGO_BIN_EXE_rawdawg")).unwrap().display().to_string()
}

/// An empty folder of this test's own.
fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rawdawg-console-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn demo() -> PathBuf {
    std::path::absolute(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/demo.rawdawg")).unwrap()
}

struct Started(OwnedHandle);

impl Started {
    /// The exit status; a run that does not end is ended, and fails the test.
    fn exit(self) -> u32 {
        // SAFETY: the process handle is open until `self` is dropped
        unsafe {
            let handle = self.0.as_raw_handle();
            if WaitForSingleObject(handle, 60_000) != WAIT_OBJECT_0 {
                // with what it started: rawdawg.exe left at a message box could not be built again
                let _ = std::process::Command::new("taskkill").args(["/T", "/F", "/PID"]).arg(GetProcessId(handle).to_string()).output();
                panic!("it was still running after a minute");
            }
            let mut code = 0;
            assert_ne!(GetExitCodeProcess(handle, &mut code), 0);
            code
        }
    }

    /// The `rawdawg.exe` this process starts, once it has.
    fn rawdawg(&self) -> Started {
        // SAFETY: the process handle is open
        let parent = unsafe { GetProcessId(self.0.as_raw_handle()) };
        let since = Instant::now();
        loop {
            // SAFETY: the snapshot is owned here; the entry is plain data with its size filled in;
            // the parent is held open, so its number is not another process's
            unsafe {
                let snapshot = OwnedHandle::from_raw_handle(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0));
                let mut entry: PROCESSENTRY32W = std::mem::zeroed();
                entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
                let mut more = Process32FirstW(snapshot.as_raw_handle(), &mut entry);
                while more != 0 {
                    if entry.th32ParentProcessID == parent && String::from_utf16_lossy(&entry.szExeFile).starts_with("rawdawg.exe\0") {
                        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, entry.th32ProcessID);
                        assert!(!process.is_null(), "{}", std::io::Error::last_os_error());
                        return Started(OwnedHandle::from_raw_handle(process));
                    }
                    more = Process32NextW(snapshot.as_raw_handle(), &mut entry);
                }
            }
            assert!(since.elapsed() < Duration::from_secs(30), "it started no rawdawg.exe");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Have `cmd` run `command`, with no standard handles: in `terminal`, or with no terminal at all, as
/// a program started from Explorer. (Not from this process directly: it may have a terminal.)
/// `cmd /c` waits for the program and returns its status.
fn start(command: &str, terminal: Option<HPCON>) -> Started {
    let mut line: Vec<u16> = format!("cmd.exe /d /c \"{command}\"").encode_utf16().chain([0]).collect();
    let folder: Vec<u16> = std::env::temp_dir().display().to_string().encode_utf16().chain([0]).collect();
    // SAFETY: the structures are plain data, valid when zeroed; the strings and the attribute list
    // outlive the call that reads them; the handles returned are owned here, once each
    unsafe {
        let mut info: STARTUPINFOEXW = std::mem::zeroed();
        info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        // the null handles of this structure; without the flag the child would be given the numbers
        // of this process's own redirected handles, which Explorer has none of
        info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        let mut list = [0u64; 32];
        if let Some(terminal) = terminal {
            let mut size = size_of_val(&list);
            info.lpAttributeList = list.as_mut_ptr().cast();
            assert_ne!(InitializeProcThreadAttributeList(info.lpAttributeList, 1, 0, &mut size), 0);
            assert_ne!(
                UpdateProcThreadAttribute(info.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize, terminal as *const _, size_of::<HPCON>(), null_mut(), null_mut()),
                0
            );
        }
        let flags = EXTENDED_STARTUPINFO_PRESENT | if terminal.is_none() { DETACHED_PROCESS } else { 0 };
        let mut started: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessW(null(), line.as_mut_ptr(), null(), null(), 0, flags, null(), folder.as_ptr(), &info.StartupInfo, &mut started);
        assert_ne!(ok, 0, "{command}: {}", std::io::Error::last_os_error());
        drop(OwnedHandle::from_raw_handle(started.hThread));
        Started(OwnedHandle::from_raw_handle(started.hProcess))
    }
}

/// A terminal with no window (a pseudoconsole).
struct Terminal {
    handle: HPCON,
    keys: std::fs::File,
    shown: std::thread::JoinHandle<String>,
}

impl Terminal {
    fn open() -> Terminal {
        let pipe = || {
            let (mut read, mut write) = (null_mut(), null_mut());
            // SAFETY: two handles written by the call and owned here, once each
            unsafe {
                assert_ne!(CreatePipe(&mut read, &mut write, null(), 0), 0);
                (OwnedHandle::from_raw_handle(read), OwnedHandle::from_raw_handle(write))
            }
        };
        let ((typed, keys), (screen, shown)) = (pipe(), pipe());
        let mut handle: HPCON = 0;
        // SAFETY: both pipe ends are open; the terminal duplicates them
        let made = unsafe { CreatePseudoConsole(COORD { X: 400, Y: 50 }, typed.as_raw_handle(), shown.as_raw_handle(), 0, &mut handle) };
        assert_eq!(made, 0, "a terminal could not be made");
        let shown = std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = std::fs::File::from(screen).read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        });
        Terminal { handle, keys: keys.into(), shown }
    }

    /// Close it: what it showed.
    fn close(self) -> String {
        // SAFETY: the terminal made in `open`, closed once; what it still has to show goes to the
        // reader
        unsafe { ClosePseudoConsole(self.handle) };
        self.shown.join().unwrap()
    }
}

/// Run `command` in a terminal of its own: its exit status and what the terminal showed. Look for
/// single words in the text: the terminal may send a space as a move of the cursor.
fn in_terminal(command: &str) -> (u32, String) {
    let terminal = Terminal::open();
    let code = start(command, Some(terminal.handle)).exit();
    (code, terminal.close())
}

#[test]
fn windows_opens_no_terminal_for_it() {
    let exe = std::fs::read(env!("CARGO_BIN_EXE_rawdawg")).unwrap();
    let header = u32::from_le_bytes(exe[0x3c..0x40].try_into().unwrap()) as usize;
    assert_eq!(&exe[header..header + 4], b"PE\0\0");
    // Subsystem: 68 bytes into the optional header, which follows the 4 + 20 bytes of the others
    let subsystem = u16::from_le_bytes(exe[header + 92..header + 94].try_into().unwrap());
    assert_eq!(subsystem, 2, "IMAGE_SUBSYSTEM_WINDOWS_GUI; a console program (3) gets a terminal");
}

#[test]
fn a_run_with_no_output_to_write_to_does_its_work_all_the_same() {
    let dir = folder("none");
    let wav = dir.join("out.wav");
    let render = |project: &Path| start(&format!("\"{}\" --headless-render \"{}\" --tail 0 --output \"{}\"", exe(), project.display(), wav.display()), None).exit();
    assert_eq!(render(&demo()), 0);
    assert!(std::fs::read(&wav).unwrap().starts_with(b"RIFF"));
    // and a failed one ends: no message box waits for somebody to close it
    assert_eq!(render(&dir.join("missing.rawdawg")), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_terminal_it_is_started_from_shows_what_it_prints() {
    let (code, shown) = in_terminal(&format!("\"{}\" --version", exe()));
    assert!(code == 0 && shown.contains(env!("CARGO_PKG_VERSION")), "{code}: {shown:?}");
    let (code, shown) = in_terminal(&format!("\"{}\" --no-such-flag", exe()));
    assert!(code == 2 && shown.contains("unexpected"), "{code}: {shown:?}");
}

/// PowerShell waits for a GUI program, and takes its output and exit status, only when it is piped:
/// what the user guide says and `packaging/windows/test-upgrade.ps1` does.
#[test]
fn powershell_reads_it_through_a_pipe() {
    let script = format!("$r = (& '{}' --version | Out-String).Trim(); \"[$r] $LASTEXITCODE\"", exe());
    let out = std::process::Command::new("powershell.exe").args(["-NoProfile", "-Command", &script]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), format!("[rawdawg {}] 0", env!("CARGO_PKG_VERSION")), "{out:?}");
}

/// Joining the terminal points every standard handle at it, the redirected ones too.
#[test]
fn output_sent_to_a_file_from_a_terminal_goes_to_the_file() {
    let dir = folder("file");
    // a project without its media: a line on standard output, and a warning on standard error
    let project = dir.join("miss.rawdawg");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::copy(demo().with_file_name("demo-song.rawdawg").join("project.json"), project.join("project.json")).unwrap();
    let file = dir.join("printed.txt");
    let render = format!("\"{}\" --headless-render \"{}\" --mode song --tail 0 --end-tick 3840 --output \"{}\"", exe(), project.display(), dir.join("out.wav").display());
    for (to_file, in_file, in_terminal_) in [(">", "rendered", "sine_440_48k.wav"), ("2>", "sine_440_48k.wav", "rendered")] {
        let (code, shown) = in_terminal(&format!("{render} {to_file} \"{}\"", file.display()));
        let printed = std::fs::read_to_string(&file).unwrap();
        assert_eq!(code, 3, "{shown:?}");
        assert!(printed.contains(in_file) && !printed.contains(in_terminal_), "{to_file} file: {printed:?}");
        assert!(shown.contains(in_terminal_) && !shown.contains(in_file), "{to_file} terminal: {shown:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Windows sends Ctrl+C only to the programs attached to the terminal, so a run joins it also when
/// nothing it prints goes there. A scanner's output always goes to the scan that started it.
#[test]
fn ctrl_c_ends_a_plugin_scan_and_its_scanner_with_all_output_redirected() {
    let dir = folder("ctrl-c");
    std::fs::write(dir.join("hangs.clap"), "not loaded").unwrap();
    let hang = rawdawg_plugin_host::scan::TEST_BEHAVIOUR_ENV;
    let (folder, exe) = (dir.display(), exe());
    let mut terminal = Terminal::open();
    let cmd = start(
        &format!("set {hang}=hang&& set CLAP_PATH={folder}&& \"{exe}\" --scan-plugins --catalog \"{folder}\\catalog.json\" > \"{folder}\\printed.txt\" 2>&1"),
        Some(terminal.handle),
    );
    let scan = cmd.rawdawg();
    let scanner = scan.rawdawg();
    // nothing tells when the scanner has reached its hang; too early would fail the test, not pass it
    std::thread::sleep(Duration::from_secs(2));
    terminal.keys.write_all(b"\x03").unwrap();
    // not the status of a scan that finished, nor of a scanner it stopped after its time limit
    let ended = [scan.exit(), scanner.exit()];
    assert_eq!(ended, [STATUS_CONTROL_C_EXIT as u32; 2], "{ended:x?}");
    cmd.exit();
    assert!(std::fs::read_to_string(dir.join("printed.txt")).unwrap().contains("scanning"));
    terminal.close();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A shortcut with a mistake in it: nothing prints, so a box says what is wrong.
#[test]
fn a_mistake_in_a_shortcut_is_told_in_a_message_box() {
    unsafe extern "system" fn collect(window: HWND, found: LPARAM) -> BOOL {
        // SAFETY: `found` is the Vec passed below, alive for the enumeration
        unsafe { (*(found as *mut Vec<HWND>)).push(window) };
        1
    }
    let flag = format!("--no-such-flag-{}", std::process::id());
    let started = start(&format!("\"{}\" {flag}", exe()), None);
    let since = Instant::now();
    loop {
        let mut windows = Vec::<HWND>::new();
        // SAFETY: the callback gets `windows`, which outlives the call; the texts are read into
        // buffers of the length given; a window gone meanwhile fails the calls, no more
        let found = unsafe {
            EnumWindows(Some(collect), &raw mut windows as LPARAM);
            windows.into_iter().any(|window| {
                let (mut title, mut text) = ([0u16; 64], [0u16; 1024]);
                let title_len = GetWindowTextW(window, title.as_mut_ptr(), 64) as usize;
                if String::from_utf16_lossy(&title[..title_len]) != "rawDAWg" {
                    return false;
                }
                let len = GetDlgItemTextW(window, 0xFFFF, text.as_mut_ptr(), 1024) as usize; // the box's text
                let ours = String::from_utf16_lossy(&text[..len]).contains(&flag);
                if ours {
                    PostMessageW(window, WM_CLOSE, 0, 0);
                }
                ours
            })
        };
        if found {
            break;
        }
        assert!(since.elapsed() < Duration::from_secs(30), "no message box; exit status {}", started.exit());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(started.exit(), 2);
}
