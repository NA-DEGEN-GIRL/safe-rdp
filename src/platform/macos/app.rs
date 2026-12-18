//! AppKit wants its windows made and run on the main thread, with the application's event loop
//! there: `run_main` puts the program's own work on a thread of its own and runs that loop until
//! the work is done; `main_sync` and `main_async` hand work to it.

use super::objc::{self, Id, NIL, Pool};
use crate::msg;
use std::ffi::c_void;
use std::sync::mpsc;

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "System")]
unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(queue: *const c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
    fn dispatch_sync_f(queue: *const c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
    fn pthread_main_np() -> i32;
}

/// NSApplicationActivationPolicy.
pub const POLICY_REGULAR: isize = 0;
pub const POLICY_ACCESSORY: isize = 1;
/// NSEventTypeApplicationDefined.
const APPLICATION_DEFINED: usize = 15;

fn main_queue() -> *const c_void {
    &raw const _dispatch_main_q
}

pub fn is_main_thread() -> bool {
    unsafe { pthread_main_np() == 1 }
}

pub fn app() -> Id {
    unsafe { msg!(objc::class(c"NSApplication"), c"sharedApplication" => Id) }
}

extern "C" fn run_boxed(ctx: *mut c_void) {
    let f = unsafe { Box::from_raw(ctx.cast::<Box<dyn FnOnce() + Send>>()) };
    let _pool = Pool::new();
    f();
}

/// Runs `f` on the main thread, later.
pub fn main_async(f: impl FnOnce() + Send + 'static) {
    let b: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(f));
    unsafe { dispatch_async_f(main_queue(), Box::into_raw(b).cast(), run_boxed) };
}

/// Runs `f` on the main thread and returns what it gives; on the main thread itself at once.
pub fn main_sync<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    if is_main_thread() {
        return f();
    }
    let mut out: Option<T> = None;
    {
        let out_ref = &mut out;
        let job: Box<dyn FnOnce() + Send + '_> = Box::new(move || *out_ref = Some(f()));
        // The call waits for the job, so what it borrows lives long enough.
        let job: Box<dyn FnOnce() + Send> = unsafe { std::mem::transmute(job) };
        let b: Box<Box<dyn FnOnce() + Send>> = Box::new(job);
        unsafe { dispatch_sync_f(main_queue(), Box::into_raw(b).cast(), run_boxed) };
    }
    out.expect("main-thread job did not run")
}

/// Stops the event loop `run_main` runs, from its own thread.
fn stop_app() {
    unsafe {
        let a = app();
        msg!(a, c"stop:", NIL; Id => ());
        // `stop:` takes effect after the next event: one that does nothing.
        let ev = msg!(objc::class(c"NSEvent"),
            c"otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:",
            APPLICATION_DEFINED; usize, super::cf::CGPoint::default(); super::cf::CGPoint, 0usize; usize, 0f64; f64,
            0isize; isize, NIL; Id, 0i16; i16, 0isize; isize, 0isize; isize => Id);
        msg!(a, c"postEvent:atStart:", ev; Id, 1i8; i8 => ());
    }
}

/// Runs `work` on a thread of its own while the main thread runs the application's event loop
/// (as an accessory, without a Dock icon, or a regular app), and returns what `work` gives once
/// it ends. Must be called on the main thread.
pub fn run_main<T: Send + 'static>(policy: isize, work: impl FnOnce() -> T + Send + 'static) -> T {
    assert!(is_main_thread(), "run_main off the main thread");
    let _pool = Pool::new();
    let a = app();
    unsafe { msg!(a, c"setActivationPolicy:", policy; isize => i8) };
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("main-work".into())
        .spawn(move || {
            /// Stops the loop also when `work` panics.
            struct Stop;
            impl Drop for Stop {
                fn drop(&mut self) {
                    main_async(stop_app);
                }
            }
            let _stop = Stop;
            let _ = tx.send(work());
        })
        .expect("spawning the work thread");
    unsafe { msg!(a, c"run" => ()) };
    rx.recv().expect("the work thread ended without a result")
}
