//! The Objective-C runtime, reached directly: messages through `objc_msgSend` cast to the exact
//! signature (arm64 has no variadic messaging), classes made at run time for the callbacks
//! ScreenCaptureKit wants, and blocks for its completion handlers.

use std::ffi::{CStr, c_char, c_void};

pub type Id = *mut c_void;
pub type Sel = *const c_void;
pub type Class = *mut c_void;
pub const NIL: Id = std::ptr::null_mut();

#[link(name = "objc")]
unsafe extern "C" {
    pub fn objc_getClass(name: *const c_char) -> Class;
    pub fn sel_registerName(name: *const c_char) -> Sel;
    pub fn objc_msgSend();
    pub fn objc_msgSendSuper();
    pub fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra: usize) -> Class;
    pub fn objc_registerClassPair(cls: Class);
    pub fn class_addMethod(cls: Class, name: Sel, imp: *const c_void, types: *const c_char) -> i8;
    pub fn class_addIvar(cls: Class, name: *const c_char, size: usize, alignment: u8, types: *const c_char) -> i8;
    pub fn class_getInstanceVariable(cls: Class, name: *const c_char) -> *const c_void;
    pub fn ivar_getOffset(ivar: *const c_void) -> isize;
    pub fn objc_getProtocol(name: *const c_char) -> *const c_void;
    pub fn class_addProtocol(cls: Class, protocol: *const c_void) -> i8;
    pub fn object_getClass(obj: Id) -> Class;
    pub fn objc_retain(obj: Id) -> Id;
    pub fn objc_release(obj: Id);
    pub fn objc_autoreleasePoolPush() -> *mut c_void;
    pub fn objc_autoreleasePoolPop(pool: *mut c_void);
}

// The classes named here live in these frameworks: linked so that the runtime knows them.
#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

pub fn sel(name: &CStr) -> Sel {
    unsafe { sel_registerName(name.as_ptr()) }
}

pub fn class(name: &CStr) -> Class {
    unsafe { objc_getClass(name.as_ptr()) }
}

/// Sends a message: `msg!(receiver, c"selector:with:", arg1: T1, arg2: T2 => Ret)`. The types
/// must be the method's exactly (BOOL is i8, NSInteger isize, NSUInteger usize).
#[macro_export]
macro_rules! msg {
    ($obj:expr, $sel:expr $(, $arg:expr ; $t:ty)* => $ret:ty) => {{
        #[allow(clippy::missing_transmute_annotations)]
        let f: unsafe extern "C" fn($crate::platform::objc::Id, $crate::platform::objc::Sel $(, $t)*) -> $ret =
            std::mem::transmute($crate::platform::objc::objc_msgSend as *const ());
        f($obj as $crate::platform::objc::Id, $crate::platform::objc::sel($sel) $(, $arg)*)
    }};
}

/// An object this code owns (+1: alloc/init, new, copy, or retained), released when dropped.
pub struct Obj(Id);

unsafe impl Send for Obj {}
unsafe impl Sync for Obj {}

impl Obj {
    /// Takes ownership of `p` (already +1); `None` for nil.
    pub fn own(p: Id) -> Option<Obj> {
        (!p.is_null()).then_some(Obj(p))
    }

    /// Retains `p` (borrowed, e.g. autoreleased) and owns that reference.
    pub fn retain(p: Id) -> Option<Obj> {
        (!p.is_null()).then(|| Obj(unsafe { objc_retain(p) }))
    }

    pub fn get(&self) -> Id {
        self.0
    }
}

impl Drop for Obj {
    fn drop(&mut self) {
        unsafe { objc_release(self.0) };
    }
}

/// An autorelease pool for the length of a scope, for threads Cocoa does not manage.
pub struct Pool(*mut c_void);

impl Pool {
    pub fn new() -> Pool {
        Pool(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}

/// `[NSString stringWithUTF8String:]` result's text.
///
/// # Safety
/// `s` must be nil or an NSString.
pub unsafe fn ns_string_to_string(s: Id) -> String {
    if s.is_null() {
        return String::new();
    }
    let p = unsafe { msg!(s, c"UTF8String" => *const c_char) };
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// A new NSString (+1) holding `s`.
pub fn ns_string(s: &str) -> Obj {
    unsafe {
        let alloc = msg!(class(c"NSString"), c"alloc" => Id);
        let o = msg!(alloc, c"initWithBytes:length:encoding:", s.as_ptr() as *const c_void; *const c_void, s.len(); usize, 4usize; usize => Id);
        Obj::own(o).expect("NSString")
    }
}

/// What an NSError says.
///
/// # Safety
/// `e` must be nil or an NSError.
pub unsafe fn ns_error(e: Id) -> String {
    if e.is_null() {
        return "unknown error".into();
    }
    unsafe { ns_string_to_string(msg!(e, c"localizedDescription" => Id)) }
}

// Blocks, as clang lays them out. Ours are marked global: copying one gives the same block and
// releasing it does nothing, so a block lives exactly as long as this code keeps it (`Block`),
// which must be until the framework is done with it.

const BLOCK_IS_GLOBAL: i32 = 1 << 28;

unsafe extern "C" {
    static _NSConcreteGlobalBlock: c_void;
}

#[repr(C)]
struct BlockDescriptor {
    reserved: usize,
    size: usize,
}

#[repr(C)]
pub struct BlockLiteral<C> {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: *const c_void,
    descriptor: *const BlockDescriptor,
    /// What the invoke function reads from the block it is given.
    pub ctx: C,
}

/// A block with context `C` calling `invoke`, whose first argument is the block itself.
pub struct Block<C>(Box<BlockLiteral<C>>);

static DESCRIPTOR: BlockDescriptor = BlockDescriptor { reserved: 0, size: 0 };

impl<C> Block<C> {
    pub fn new(ctx: C, invoke: *const c_void) -> Block<C> {
        Block(Box::new(BlockLiteral {
            isa: &raw const _NSConcreteGlobalBlock,
            flags: BLOCK_IS_GLOBAL,
            reserved: 0,
            invoke,
            descriptor: &DESCRIPTOR,
            ctx,
        }))
    }

    pub fn as_ptr(&self) -> *const c_void {
        (&raw const *self.0).cast()
    }

    /// For a block the framework may still call or release after this code stops waiting (a
    /// completion handler that timed out): it is never freed.
    pub fn leak(self) {
        std::mem::forget(self);
    }
}

#[link(name = "System")]
unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_queue_attr_make_with_qos_class(attr: *const c_void, class: u32, relative: i32) -> *const c_void;
    pub fn dispatch_release(obj: *mut c_void);
}

/// A serial queue for the frames or the sound of a stream, served before ordinary work; released
/// with `dispatch_release`.
pub fn stream_queue(label: &CStr) -> *mut c_void {
    unsafe {
        let attr = dispatch_queue_attr_make_with_qos_class(std::ptr::null(), super::QOS_CLASS_USER_INTERACTIVE, 0);
        dispatch_queue_create(label.as_ptr(), attr)
    }
}
