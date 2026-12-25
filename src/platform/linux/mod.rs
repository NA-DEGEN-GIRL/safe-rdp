//! Linux platform layer (X11).

pub mod audio;
pub mod capture;
pub mod clipboard;
pub mod desktop;
pub mod input;
pub mod privacy;
mod scale;
pub mod viewer;
mod x11;
pub mod xvfb;

use std::ffi::c_ulong;

pub use super::unix::{keystore, local_time, mem, read_secret, stop_on_signals, wait_key};
pub(crate) use super::unix::keymap;

// Constants and structure layouts of the C library and the kernel are written out by hand in
// this module and the ones above, in the Linux parts of net.rs and files.rs, and in
// crypto/openssl.rs. They were checked against the kernel's uapi headers and glibc's and musl's
// for these architectures only; others differ (open flags on arm and powerpc, SOL_SOCKET and
// MAP_ANONYMOUS on mips, the size of time_t and off_t on 32-bit ones), so check them before
// adding one here.
#[cfg(not(all(
    target_pointer_width = "64",
    any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")
)))]
compile_error!("safe-rdp's Linux system interface was checked for 64-bit x86_64, aarch64 and riscv64 only");

unsafe extern "C" {
    /// Takes four `unsigned long` arguments after `option`.
    fn prctl(option: std::ffi::c_int, ...) -> std::ffi::c_int;
}

const PR_SET_DUMPABLE: std::ffi::c_int = 4;

/// Per-process hardening: no core dumps and no ptrace attach by other same-user processes,
/// so screen contents and keys cannot be scraped from this process's memory that way.
pub fn init_process() {
    unsafe { prctl(PR_SET_DUMPABLE, 0 as c_ulong, 0 as c_ulong, 0 as c_ulong, 0 as c_ulong) };
}

/// Ctrl+Alt+Del has no meaning on an X11 host.
pub fn request_sas() -> bool {
    false
}

/// Whether the host goes before ordinary programs (nothing to do here).
pub fn prioritise(_on: bool) {}

/// This machine's name as shown to viewers.
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).unwrap_or_default()
}
