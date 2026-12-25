//! macOS platform layer: ScreenCaptureKit capture, Quartz event injection, the pasteboard. The
//! Mac is a host; it has no viewer yet.
//!
//! The program needs two permissions, granted once at the Mac in System Settings > Privacy &
//! Security: Screen & System Audio Recording (capture) and Accessibility (input). macOS ties them
//! to the program's code signature.

pub mod app;
pub mod audio;
pub mod capture;
pub mod cf;
pub mod clipboard;
pub mod desktop;
pub mod input;
mod keys;
#[macro_use]
pub mod objc;
pub mod privacy;
pub mod viewer;

pub use super::unix::{keystore, local_time, mem, read_secret, stop_on_signals, wait_key};
pub(crate) use super::unix::keymap;

#[cfg(not(target_arch = "aarch64"))]
compile_error!("safe-rdp's macOS layer was written and checked for Apple silicon (aarch64) only");

mod libc {
    use std::ffi::{c_char, c_int};

    #[repr(C)]
    pub struct Rlimit {
        pub cur: u64,
        pub max: u64,
    }

    unsafe extern "C" {
        pub fn ptrace(request: c_int, pid: c_int, addr: *mut c_char, data: c_int) -> c_int;
        pub fn setrlimit(resource: c_int, rlp: *const Rlimit) -> c_int;
        pub fn gethostname(name: *mut c_char, len: usize) -> c_int;
    }

    pub const PT_DENY_ATTACH: c_int = 31;
    pub const RLIMIT_CORE: c_int = 4;
}

/// Per-process hardening: no debugger may attach (other processes of the same user included),
/// and no core file is written, so screen contents and keys cannot be scraped from this
/// process's memory that way.
pub fn init_process() {
    unsafe {
        libc::setrlimit(libc::RLIMIT_CORE, &libc::Rlimit { cur: 0, max: 0 });
        libc::ptrace(libc::PT_DENY_ATTACH, 0, std::ptr::null_mut(), 0);
    }
}

/// Ctrl+Alt+Del has no meaning on a Mac.
pub fn request_sas() -> bool {
    false
}

/// Whether the host goes before ordinary programs (nothing to do here).
pub fn prioritise(_on: bool) {}

/// This machine's name as shown to viewers (without `.local`).
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..end]).into_owned();
    name.strip_suffix(".local").map(str::to_string).unwrap_or(name)
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: cf::CFStringRef;
    fn AXIsProcessTrustedWithOptions(options: cf::CFDictionaryRef) -> bool;
}

/// Asks for screen recording and, for a host that takes input, Accessibility: macOS shows its
/// prompts on the Mac's screen (once per program), and the program needs a restart once they
/// are allowed. Says in the log what is still missing.
pub fn ask_permissions(input: bool) {
    if !capture::screen_recording_allowed(true) {
        crate::log!("screen recording is not allowed yet: allow safe-rdp in System Settings > Privacy & Security > Screen & System Audio Recording, then restart it");
    }
    if input {
        let options = unsafe { cf::dictionary(&[(kAXTrustedCheckOptionPrompt, cf::kCFBooleanTrue)]) };
        if !unsafe { AXIsProcessTrustedWithOptions(options.get()) } {
            crate::log!("input is not allowed yet: allow safe-rdp in System Settings > Privacy & Security > Accessibility, then restart it");
        }
    }
}
