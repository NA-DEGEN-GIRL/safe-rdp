//! Windows platform layer.

pub mod audio;
pub mod capture;
pub mod clipboard;
pub mod desktop;
mod dxgi;
pub mod input;
pub mod keystore;
pub mod launcher;
pub mod mem;
pub mod privacy;
pub mod remember;
pub mod service;
pub mod toolbar;
pub mod viewer;

/// Per-process setup before any window or capture: work in physical pixels.
pub fn init_process() {
    use windows_sys::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Whether this process goes before ordinary programs: a host does while a viewer is connected,
/// a viewer while its window is the active one. With every processor busy (a build, a render),
/// input and pictures would otherwise wait their turn. Windows 11 also slows down programs that
/// show no window, which the host is, unless told not to.
pub fn prioritise(on: bool) {
    use windows_sys::Win32::System::Threading::*;
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: if on { PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION } else { 0 },
        StateMask: 0,
    };
    unsafe {
        let me = GetCurrentProcess();
        SetPriorityClass(me, if on { ABOVE_NORMAL_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS });
        SetProcessInformation(me, ProcessPowerThrottling, (&raw const state).cast(), size_of_val(&state) as u32);
    }
}

/// Local wall-clock time: [year, month, day, hour, minute, second].
pub fn local_time() -> [u16; 6] {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let mut t = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    [t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond]
}

/// Asks the service to generate Ctrl+Alt+Del (only works when running as its agent).
pub fn request_sas() -> bool {
    service::request_sas()
}

static STOP_FLAG: std::sync::OnceLock<&'static std::sync::atomic::AtomicBool> = std::sync::OnceLock::new();
static CONSOLE_EVENTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

unsafe extern "system" fn on_console_event(event: u32) -> i32 {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    let Some(stop) = STOP_FLAG.get() else { return 0 };
    // A second Ctrl+C while shutting down falls through to the default handler (exit now).
    // Counted separately: `stop` may also have been set for another reason.
    if CONSOLE_EVENTS.fetch_add(1, Ordering::SeqCst) > 0 {
        return 0;
    }
    stop.store(true, Ordering::SeqCst);
    if event != CTRL_C_EVENT && event != CTRL_BREAK_EVENT {
        // Console closed / logoff / shutdown: the process ends when this returns, so give
        // the host a moment to release held keys and end the session.
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    1
}

/// Ctrl+C / Ctrl+Break / closing the console set `stop` instead of killing the process, so
/// it can shut down cleanly (release held keys, end privacy mode). A second Ctrl+C exits.
pub fn stop_on_signals(stop: &'static std::sync::atomic::AtomicBool) {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    if STOP_FLAG.set(stop).is_ok() {
        unsafe { SetConsoleCtrlHandler(Some(on_console_event), 1) };
    }
}

/// The console mode `read_secret` switched echo off from.
static ECHO_MODE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Ctrl+C or a closed console while `read_secret` waits: echo goes back on before the next
/// handler (the default one) ends the process, or the console would stay without it.
unsafe extern "system" fn restore_echo(_event: u32) -> i32 {
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode};
    unsafe { SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), ECHO_MODE.load(std::sync::atomic::Ordering::SeqCst)) };
    0
}

/// A terminal of MSYS or Cygwin (Git Bash's) is a pipe to this program: it passes for a
/// terminal, but its echo cannot be switched off from here, nor a key read from it as it is
/// pressed.
const NOT_A_CONSOLE: &str = "this terminal is not a Windows console (Git Bash's and others of MSYS or Cygwin are not); \
                             run it in Windows Terminal, PowerShell or cmd";

/// What `key qr` needs to clear the screen again, whatever ends it: stdin and stdout are a
/// console, and it interprets erase sequences (older consoles do not by default).
pub fn clearable_console() -> crate::util::Result<()> {
    use windows_sys::Win32::System::Console::*;
    unsafe {
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        let (mut i, mut o) = (0, 0);
        if GetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), &mut i) == 0 || GetConsoleMode(out, &mut o) == 0 {
            crate::bail!("{NOT_A_CONSOLE}");
        }
        if SetConsoleMode(out, o | ENABLE_VIRTUAL_TERMINAL_PROCESSING) == 0 {
            crate::bail!("this console cannot clear its screen again; run it in Windows Terminal");
        }
    }
    Ok(())
}

/// Waits for one key on the console (stdin), Ctrl+C included: it arrives as a key, not as the
/// console's interrupt, so that the caller still runs what follows (`key qr` clears the screen).
pub fn wait_key() -> crate::util::Result<()> {
    use std::io::Read;
    use windows_sys::Win32::System::Console::*;
    unsafe {
        let h = GetStdHandle(STD_INPUT_HANDLE);
        let mut mode = 0;
        if GetConsoleMode(h, &mut mode) == 0 {
            crate::bail!("{NOT_A_CONSOLE}");
        }
        ECHO_MODE.store(mode, std::sync::atomic::Ordering::SeqCst);
        // Ctrl+Break and closing the window still end the process: clear the screen first.
        SetConsoleCtrlHandler(Some(clear_on_exit), 1);
        // Not waited for in a mode in which Ctrl+C would end the process, the screen as it is.
        let r = if SetConsoleMode(h, mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT)) != 0 {
            std::io::stdin().read(&mut [0u8; 1]).map(|_| ())
        } else {
            Err(std::io::Error::last_os_error())
        };
        SetConsoleMode(h, mode);
        SetConsoleCtrlHandler(Some(clear_on_exit), 0);
        r?;
    }
    Ok(())
}

/// A console event that ends the process while `wait_key` waits (Ctrl+Break, the window
/// closed): the input mode goes back and the screen and scrollback are cleared before the next
/// handler (the default one) ends the process.
unsafe extern "system" fn clear_on_exit(_event: u32) -> i32 {
    use windows_sys::Win32::Storage::FileSystem::WriteFile;
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode};
    const CLEAR: &[u8] = b"\x1b[2J\x1b[3J\x1b[H";
    unsafe {
        SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), ECHO_MODE.load(std::sync::atomic::Ordering::SeqCst));
        let mut n = 0;
        WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), CLEAR.as_ptr(), CLEAR.len() as u32, &mut n, std::ptr::null_mut());
    }
    0
}

/// Reads one line from stdin: from a console without echoing it, and with `prompt`; from a
/// file or a pipe as it is. Refused on a terminal whose echo cannot be switched off: what is
/// typed there (a key) would show, and stay in its scrollback.
pub fn read_secret(prompt: &str) -> crate::util::Result<String> {
    use std::io::IsTerminal;
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::System::Console::*;
    unsafe {
        let h = GetStdHandle(STD_INPUT_HANDLE);
        // A process started without one: nothing to make a `File` of.
        if h.is_null() || h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            crate::bail!("there is no input to read from");
        }
        let mut mode = 0;
        let console = GetConsoleMode(h, &mut mode) != 0;
        if console {
            ECHO_MODE.store(mode, std::sync::atomic::Ordering::SeqCst);
            SetConsoleCtrlHandler(Some(restore_echo), 1);
            if SetConsoleMode(h, mode & !ENABLE_ECHO_INPUT) == 0 {
                SetConsoleCtrlHandler(Some(restore_echo), 0);
                crate::bail!("cannot hide what is typed on this console");
            }
            // Only now: it may say that the input is hidden.
            eprint!("{prompt}");
        } else if std::io::stdin().is_terminal() {
            crate::bail!("{NOT_A_CONSOLE}");
        }
        // Not through `std::io::stdin`, which reads into a buffer of its own that is never wiped.
        let mut stdin = std::mem::ManuallyDrop::new(std::fs::File::from_raw_handle(h));
        let r = crate::util::read_secret_line(&mut *stdin);
        if console {
            SetConsoleMode(h, mode);
            SetConsoleCtrlHandler(Some(restore_echo), 0);
            eprintln!();
        }
        r
    }
}
/// This machine's name as shown to viewers.
pub fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}
