//! The clipboard on macOS. Its text goes over a bridge: the general pasteboard, polled for its
//! change count (macOS sends no notification), on a thread of its own. Text marked concealed or
//! transient, as password managers mark what they copy (nspasteboard.org), is never shared, and
//! what comes from the other side stays on this Mac: Universal Clipboard would pass it on to the
//! user's other devices. Files copied in Finder are found when they are asked for.

use crate::platform::handover::Handover;
use super::objc::{self, Id, NIL, Pool};
use crate::log;
use crate::msg;
use crate::proto::MAX_CLIPBOARD;
use crate::util::{Result, wipe};
use std::ffi::{CString, c_char, c_int};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::Thread;
use std::time::Duration;

/// How often the bridge looks for a change here; what comes from the other side wakes it.
const POLL: Duration = Duration::from_millis(100);
const PRIVATE_TYPES: [&std::ffi::CStr; 2] = [c"org.nspasteboard.ConcealedType", c"org.nspasteboard.TransientType"];
/// NSPasteboardContentsCurrentHostOnly
const THIS_MAC_ONLY: usize = 1;
/// Upper bound on the files taken from the pasteboard.
const MAX_COPIED_FILES: usize = 1000;

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSPasteboardTypeString: Id;
    static NSPasteboardURLReadingFileURLsOnlyKey: Id;
}

/// Held by whoever uses the general pasteboard: AppKit's object for it is not made for several
/// threads at once.
static BOARD: Mutex<()> = Mutex::new(());

fn board_lock() -> MutexGuard<'static, ()> {
    BOARD.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Clipboard {
    pending: Arc<Handover>,
    bridge: Thread,
}

impl Clipboard {
    /// Starts watching the clipboard; `on_change` runs on the bridge thread.
    pub fn spawn(on_change: impl Fn(String) + Send + 'static) -> Result<Clipboard> {
        let pending = Arc::new(Handover::default());
        let taken = pending.clone();
        let thread = std::thread::Builder::new().name("clipboard".into()).spawn(move || run(&taken, &on_change))?;
        Ok(Clipboard { pending, bridge: thread.thread().clone() })
    }

    /// Replaces the local clipboard text (asynchronously, on the bridge thread).
    pub fn set(&self, text: String) {
        if self.pending.put(text) {
            self.bridge.unpark();
        }
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        self.pending.close();
        self.bridge.unpark();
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
        msg!(b, c"prepareForNewContentsWithOptions:", THIS_MAC_ONLY; usize => isize);
        let s = objc::ns_string(&text);
        if msg!(b, c"setString:forType:", s.get(); Id, NSPasteboardTypeString; Id => i8) == 0 {
            log!("could not set the clipboard");
        }
        wipe(text.as_bytes_mut());
    }
}

fn run(pending: &Handover, on_change: &dyn Fn(String)) {
    let mut seen = {
        let (_pool, _board) = (Pool::new(), board_lock());
        change_count(board())
    };
    while !pending.is_closed() {
        std::thread::park_timeout(POLL);
        let _pool = Pool::new();
        let only = board_lock();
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
        let text = read(b);
        drop(only);
        if let Some(text) = text {
            on_change(text);
        }
    }
}

/// The files on pasteboard `b`, copied or dragged in Finder; `max` of them at most.
pub(super) fn file_paths(b: Id, max: usize) -> Vec<PathBuf> {
    unsafe {
        let classes = msg!(objc::class(c"NSArray"), c"arrayWithObject:", objc::class(c"NSURL"); Id => Id);
        let yes = msg!(objc::class(c"NSNumber"), c"numberWithBool:", 1i8; i8 => Id);
        let options = msg!(objc::class(c"NSDictionary"), c"dictionaryWithObject:forKey:", yes; Id, NSPasteboardURLReadingFileURLsOnlyKey; Id => Id);
        let urls = msg!(b, c"readObjectsForClasses:options:", classes; Id, options; Id => Id);
        if urls.is_null() {
            return Vec::new();
        }
        let n = msg!(urls, c"count" => usize);
        let path = |i| objc::ns_string_to_string(msg!(msg!(urls, c"objectAtIndex:", i; usize => Id), c"path" => Id));
        (0..n.min(max)).map(path).filter(|p| !p.is_empty()).map(PathBuf::from).collect()
    }
}

/// Regular files on this Mac's own volumes currently copied in Finder, as canonical paths without
/// duplicates. Folders, missing files and those on a server are left out. They are looked at but
/// not opened: for a file in the Documents folder, say, macOS may ask the user about that.
pub fn copied_files() -> Vec<PathBuf> {
    let _pool = Pool::new();
    let paths = {
        let _board = board_lock();
        file_paths(board(), MAX_COPIED_FILES)
    };
    regular_files(paths)
}

fn regular_files(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for p in paths.into_iter().filter(|p| p.is_absolute()) {
        let Ok(c) = std::fs::canonicalize(&p) else { continue };
        if on_local_volume(&c) && std::fs::metadata(&c).is_ok_and(|m| m.is_file()) && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// Whether `p` is on a volume of this Mac, not on a server.
fn on_local_volume(p: &Path) -> bool {
    const MNT_LOCAL: u32 = 0x1000;
    /// macOS's 64-bit `struct statfs` as far as it is read; the rest must fit.
    #[repr(C)]
    struct StatFs {
        before: [u64; 8],
        flags: u32,
        rest: [u32; 575],
    }
    unsafe extern "C" {
        fn statfs(path: *const c_char, buf: *mut StatFs) -> c_int;
    }
    let Ok(path) = CString::new(p.as_os_str().as_bytes()) else { return false };
    let mut st: StatFs = unsafe { std::mem::zeroed() };
    unsafe { statfs(path.as_ptr(), &mut st) == 0 && st.flags & MNT_LOCAL != 0 }
}

/// `name` with every letter in one piece (Unicode's form C), as other systems write names. The
/// Mac's own programs may take letters apart, a syllable of Hangul into its sounds, and those
/// parts are what the file would be called over there.
pub fn composed(name: &str) -> String {
    let _pool = Pool::new();
    unsafe { objc::ns_string_to_string(msg!(objc::ns_string(name).get(), c"precomposedStringWithCanonicalMapping" => Id)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::Outgoing;

    #[test]
    fn names_are_put_together() {
        assert_eq!(composed("\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}.txt"), "\u{d55c}\u{ae00}.txt");
        assert_eq!(composed("cafe\u{301} 1.txt"), "caf\u{e9} 1.txt");
        assert_eq!(composed("plain name.txt"), "plain name.txt");
        assert_eq!(composed(""), "");
    }

    /// What Finder leaves when files are copied, on a pasteboard of this test's own.
    #[test]
    fn files_copied_are_found() {
        let mut r = [0u8; 8];
        crate::crypto::random(&mut r).unwrap();
        let dir = std::env::temp_dir().join(format!("srdp-test-copied-{}", crate::util::hex_encode(&r)));
        std::fs::create_dir_all(dir.join("a folder")).unwrap();
        let (plain, hangul) = (dir.join("plain.txt"), dir.join("\u{1112}\u{1161}\u{11ab}.txt"));
        std::fs::write(&plain, "one").unwrap();
        std::fs::write(&hangul, "two").unwrap();
        std::os::unix::fs::symlink(&plain, dir.join("link.txt")).unwrap();
        let copied = [plain.clone(), dir.join("a folder"), hangul.clone(), dir.join("missing.txt"), dir.join("link.txt")];

        let _pool = Pool::new();
        let read = unsafe {
            let b = msg!(objc::class(c"NSPasteboard"), c"pasteboardWithUniqueName" => Id);
            assert!(!b.is_null(), "a pasteboard");
            let urls = msg!(objc::class(c"NSMutableArray"), c"array" => Id);
            for p in &copied {
                let path = objc::ns_string(p.to_str().unwrap());
                let url = msg!(objc::class(c"NSURL"), c"fileURLWithPath:", path.get(); Id => Id);
                msg!(urls, c"addObject:", url; Id => ());
            }
            msg!(b, c"clearContents" => isize);
            assert_eq!(msg!(b, c"writeObjects:", urls; Id => i8), 1);
            let read = file_paths(b, MAX_COPIED_FILES);
            assert_eq!(file_paths(b, 2).len(), 2);
            msg!(b, c"releaseGlobally" => ());
            read
        };
        assert_eq!(read.len(), copied.len());
        // The folder and the missing file are left out, and the link's file is there already.
        let files = regular_files(read);
        let names: Vec<String> = files.iter().map(|p| Outgoing::open(p, 1).unwrap().name).collect();
        assert_eq!(names, ["plain.txt", "\u{d55c}.txt"]);
        assert!(!on_local_volume(&dir.join("missing.txt")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Text from the other side reaches the bridge at once, not at its next look.
    #[test]
    fn a_wake_up_is_not_lost() {
        let pending = Arc::new(Handover::default());
        let taken = pending.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            while !taken.is_closed() {
                std::thread::park_timeout(Duration::from_secs(20));
                if let Some(t) = taken.take() {
                    tx.send(t).unwrap();
                }
            }
        });
        let c = Clipboard { pending, bridge: thread.thread().clone() };
        for t in ["one", "two"] {
            c.set(t.into());
            assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), t);
        }
        drop(c);
        thread.join().unwrap();
    }
}
