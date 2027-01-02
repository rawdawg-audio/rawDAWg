//! Output of `rawdawg.exe` on Windows (ADR 0026). It is a GUI program, so Windows opens no
//! terminal for it, and gives it no output either unless the caller redirected it. Elsewhere
//! everything here is what it always was: standard output and standard error.

/// Belong to the terminal the program was started from, if there is one: print in it, and end with
/// Ctrl+C in it. Output the caller sent somewhere (a pipe, a file, `NUL`) stays there.
///
/// Only for a run that prints and exits: Windows ends every program attached to a terminal when
/// that terminal is closed, and the rawDAWg window must outlive it.
pub fn join_terminal() {
    #[cfg(windows)]
    windows::join_terminal();
}

/// Show `message` in a message box if standard error leads nowhere: a person started rawDAWg
/// from Explorer or a shortcut and would see nothing at all. Whether it was shown.
pub fn show_unprinted(message: &str) -> bool {
    #[cfg(windows)]
    if !windows::has_stderr() {
        windows::message_box(message);
        return true;
    }
    let _ = message;
    false
}

#[cfg(windows)]
mod windows {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW};

    /// The standard handle `which`, if it leads somewhere.
    fn given(which: STD_HANDLE) -> Option<HANDLE> {
        // SAFETY: both calls take any value; a null or stale handle is reported as unknown
        unsafe {
            let handle = GetStdHandle(which);
            (GetFileType(handle) != FILE_TYPE_UNKNOWN).then_some(handle)
        }
    }

    pub fn has_stderr() -> bool {
        given(STD_ERROR_HANDLE).is_some()
    }

    pub fn join_terminal() {
        let before = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|which| (which, given(which)));
        // also with everything redirected: only what is attached to a terminal gets its Ctrl+C
        // SAFETY: plain calls without pointers, at the start of `main`, before another thread or
        // the logger uses the standard handles; the handles put back were usable just before, and
        // attaching closes none
        unsafe {
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                return; // started from no terminal
            }
            // attaching pointed all three at the terminal, the redirected ones too
            for (which, handle) in before {
                if let Some(handle) = handle {
                    SetStdHandle(which, handle);
                }
            }
        }
    }

    pub fn message_box(message: &str) {
        let wide = |s: &str| s.encode_utf16().filter(|&c| c != 0).chain([0]).collect::<Vec<u16>>();
        let (text, title) = (wide(message), wide(rawdawg_types::PRODUCT_NAME));
        // SAFETY: two NUL-terminated strings that outlive the call; no owner window
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR | MB_SETFOREGROUND) };
    }
}
