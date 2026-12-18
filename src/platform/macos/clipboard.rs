//! Text clipboard bridge on macOS: the general pasteboard, polled for its change count (macOS
//! sends no notification), on a thread of its own. Text marked concealed or transient, as
//! password managers mark what they copy (nspasteboard.org), is never shared.

use crate::platform::handover::Handover;
use super::objc::{self, Id, NIL, Pool};
use crate::log;
use crate::msg;
use crate::proto::MAX_CLIPBOARD;
use crate::util::{Result, wipe};
use std::sync::Arc;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(250);
const PRIVATE_TYPES: [&std::ffi::CStr; 2] = [c"org.nspasteboard.ConcealedType", c"org.nspasteboard.TransientType"];

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSPasteboardTypeString: Id;
}

pub struct Clipboard {
    pending: Arc<Handover>,
}

impl Clipboard {
    /// Starts watching the clipboard; `on_change` runs on the bridge thread.
    pub fn spawn(on_change: impl Fn(String) + Send + 'static) -> Result<Clipboard> {
        let pending = Arc::new(Handover::default());
        let taken = pending.clone();
        std::thread::Builder::new().name("clipboard".into()).spawn(move || run(&taken, &on_change))?;
        Ok(Clipboard { pending })
    }

    /// Replaces the local clipboard text (asynchronously, on the bridge thread).
    pub fn set(&self, text: String) {
        self.pending.put(text);
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.pending.close();
    }
}

fn board() -> Id {
    unsafe { msg!(objc::class(c"NSPasteboard"), c"generalPasteboard" => Id) }
}

fn change_count(b: Id) -> isize {
    unsafe { msg!(b, c"changeCount" => isize) }
}

/// Whether the pasteboard holds one of `PRIVATE_TYPES`.
fn private(b: Id) -> bool {
    unsafe {
        let types = msg!(b, c"types" => Id);
        if types.is_null() {
            return false;
        }
        PRIVATE_TYPES.iter().any(|t| {
            let name = objc::ns_string(t.to_str().unwrap_or_default());
            msg!(types, c"containsObject:", name.get(); Id => i8) != 0
        })
    }
}

/// The pasteboard's text, cut to `MAX_CLIPBOARD` bytes.
fn read(b: Id) -> Option<String> {
    unsafe {
        let s = msg!(b, c"stringForType:", NSPasteboardTypeString; Id => Id);
        if s.is_null() {
            return None;
        }
        let mut text = objc::ns_string_to_string(s);
        if text.len() > MAX_CLIPBOARD {
            let mut cut = MAX_CLIPBOARD;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            wipe(&mut text.as_bytes_mut()[cut..]);
            text.truncate(cut);
            log!("local clipboard text is too large to share whole; only its first {} KiB are sent", MAX_CLIPBOARD / 1024);
        }
        Some(text)
    }
}

fn write(b: Id, mut text: String) {
    unsafe {
        msg!(b, c"clearContents" => isize);
        let s = objc::ns_string(&text);
        if msg!(b, c"setString:forType:", s.get(); Id, NSPasteboardTypeString; Id => i8) == 0 {
            log!("could not set the clipboard");
        }
        wipe(text.as_bytes_mut());
    }
}

fn run(pending: &Handover, on_change: &dyn Fn(String)) {
    let mut seen = {
        let _pool = Pool::new();
        change_count(board())
    };
    while !pending.is_closed() {
        std::thread::sleep(POLL);
        let _pool = Pool::new();
        let b = board();
        if b == NIL {
            continue;
        }
        if let Some(text) = pending.take() {
            write(b, text);
            // Our own change is not sent back.
            seen = change_count(b);
            continue;
        }
        let count = change_count(b);
        if count == seen {
            continue;
        }
        seen = count;
        if private(b) {
            continue;
        }
        if let Some(text) = read(b) {
            on_change(text);
        }
    }
}

/// Files copied in Finder are not offered yet.
pub fn copied_files() -> Vec<std::path::PathBuf> {
    Vec::new()
}
