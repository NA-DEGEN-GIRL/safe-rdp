//! The few CoreFoundation calls the macOS layer and its crypto backend make, declared by hand.

use std::ffi::{c_char, c_long, c_void};

pub type CFTypeRef = *const c_void;
pub type CFIndex = c_long;
pub type CFAllocatorRef = *const c_void;
pub type CFStringRef = *const c_void;
pub type CFDataRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFArrayRef = *const c_void;
pub type CFNumberRef = *const c_void;
pub type CFErrorRef = *const c_void;

pub const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
pub const K_CF_NUMBER_SINT32: CFIndex = 3;
pub const K_CF_NUMBER_SINT64: CFIndex = 4;

#[repr(C)]
pub struct CFDictionaryKeyCallBacks {
    _private: [u8; 0],
}

#[repr(C)]
pub struct CFDictionaryValueCallBacks {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CGSize {
    pub width: f64,
    pub height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGSize,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
    pub static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;
    pub static kCFBooleanTrue: CFTypeRef;

    pub fn CFRelease(cf: CFTypeRef);
    pub fn CFGetTypeID(cf: CFTypeRef) -> usize;
    pub fn CFDataCreate(alloc: CFAllocatorRef, bytes: *const u8, len: CFIndex) -> CFDataRef;
    pub fn CFDataGetBytePtr(d: CFDataRef) -> *const u8;
    pub fn CFDataGetLength(d: CFDataRef) -> CFIndex;
    pub fn CFDictionaryCreate(
        alloc: CFAllocatorRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        n: CFIndex,
        key_cb: *const CFDictionaryKeyCallBacks,
        value_cb: *const CFDictionaryValueCallBacks,
    ) -> CFDictionaryRef;
    pub fn CFDictionaryGetTypeID() -> usize;
    pub fn CFDictionaryGetValue(d: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
    pub fn CFNumberCreate(alloc: CFAllocatorRef, kind: CFIndex, value: *const c_void) -> CFNumberRef;
    pub fn CFNumberGetValue(n: CFNumberRef, kind: CFIndex, out: *mut c_void) -> u8;
    pub fn CFStringGetLength(s: CFStringRef) -> CFIndex;
    pub fn CFStringGetMaximumSizeForEncoding(len: CFIndex, encoding: u32) -> CFIndex;
    pub fn CFStringGetCString(s: CFStringRef, buf: *mut c_char, size: CFIndex, encoding: u32) -> u8;
    pub fn CFArrayGetCount(a: CFArrayRef) -> CFIndex;
    pub fn CFArrayGetValueAtIndex(a: CFArrayRef, i: CFIndex) -> CFTypeRef;
    pub fn CFErrorCopyDescription(e: CFErrorRef) -> CFStringRef;
}

/// A CoreFoundation object this code owns (a Create or Copy result), released when dropped.
pub struct Cf(CFTypeRef);

// CF objects are immutable once made (the ones used here) and their reference counts atomic.
unsafe impl Send for Cf {}
unsafe impl Sync for Cf {}

impl Cf {
    /// Takes ownership of `p`; `None` for null.
    pub fn new(p: CFTypeRef) -> Option<Cf> {
        (!p.is_null()).then_some(Cf(p))
    }

    pub fn get(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

pub fn data(b: &[u8]) -> Cf {
    Cf::new(unsafe { CFDataCreate(std::ptr::null(), b.as_ptr(), b.len() as CFIndex) }).expect("CFDataCreate")
}

pub fn number_i32(v: i32) -> Cf {
    Cf::new(unsafe { CFNumberCreate(std::ptr::null(), K_CF_NUMBER_SINT32, (&raw const v).cast()) }).expect("CFNumberCreate")
}

/// A dictionary of CF objects (retained by it).
pub fn dictionary(pairs: &[(CFTypeRef, CFTypeRef)]) -> Cf {
    let keys: Vec<CFTypeRef> = pairs.iter().map(|p| p.0).collect();
    let values: Vec<CFTypeRef> = pairs.iter().map(|p| p.1).collect();
    Cf::new(unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            pairs.len() as CFIndex,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    })
    .expect("CFDictionaryCreate")
}

/// The bytes of a CFData.
///
/// # Safety
/// `d` must be a live CFData; the slice lives no longer than it.
pub unsafe fn bytes<'a>(d: CFDataRef) -> &'a [u8] {
    let n = unsafe { CFDataGetLength(d) }.max(0) as usize;
    if n == 0 {
        return &[];
    }
    unsafe { std::slice::from_raw_parts(CFDataGetBytePtr(d), n) }
}

/// A CFString as a Rust string ("" if it cannot be had).
///
/// # Safety
/// `s` must be null or a live CFString.
pub unsafe fn to_string(s: CFStringRef) -> String {
    if s.is_null() {
        return String::new();
    }
    unsafe {
        let max = CFStringGetMaximumSizeForEncoding(CFStringGetLength(s), K_CF_STRING_ENCODING_UTF8) + 1;
        let mut buf = vec![0u8; max.clamp(1, 1 << 20) as usize];
        if CFStringGetCString(s, buf.as_mut_ptr().cast(), buf.len() as CFIndex, K_CF_STRING_ENCODING_UTF8) == 0 {
            return String::new();
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    }
}

/// What a CFError says, released here.
///
/// # Safety
/// `e` must be null or a CFError this code owns.
pub unsafe fn take_error(e: CFErrorRef) -> String {
    let Some(e) = Cf::new(e) else { return "unknown error".into() };
    let d = Cf::new(unsafe { CFErrorCopyDescription(e.get()) });
    d.map_or_else(|| "unknown error".into(), |d| unsafe { to_string(d.get()) })
}
