//! Minimal, explicit-ownership C FFI bindings to Apple system frameworks
//! (`CoreFoundation`, `CoreGraphics`, `Carbon`, `ApplicationServices`).
//! Enforces CoreFoundation Create/Copy vs Get ownership rules strictly via RAII `CfOwned`
//! and verifies `CFGetTypeID` before treating any `CFTypeRef` as `CFStringRef`.

use std::ffi::{c_char, c_void, CStr};

pub type CFTypeRef = *const c_void;
pub type CFTypeID = usize;
pub type CFStringRef = *const c_void;
pub type CFArrayRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFBooleanRef = *const c_void;
pub type CFRunLoopRef = *mut c_void;
pub type CFRunLoopSourceRef = *mut c_void;
pub type CFRunLoopTimerRef = *mut c_void;
pub type CFMachPortRef = *mut c_void;
pub type CFAllocatorRef = *const c_void;
pub type CFIndex = isize;
pub type CFHashCode = usize;
pub type CFAbsoluteTime = f64;
pub type CFTimeInterval = f64;
pub type CFStringEncoding = u32;
pub type OSStatus = i32;

pub type CGEventRef = *mut c_void;
pub type CGEventSourceRef = *mut c_void;
pub type CGEventTapProxy = *mut c_void;
pub type CGEventType = u32;
pub type CGEventMask = u64;
pub type CGEventFlags = u64;
pub type CGKeyCode = u16;

pub type TISInputSourceRef = *mut c_void;
pub type AXUIElementRef = *mut c_void;
pub type AXError = i32;

pub const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;

// CGEventTap locations, placements, options
pub const K_CG_SESSION_EVENT_TAP: u32 = 1;
pub const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
pub const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;

// CGEventSourceStateID
pub const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;

// CGEventType constants
pub const K_CG_EVENT_LEFT_MOUSE_DOWN: CGEventType = 1;
pub const K_CG_EVENT_RIGHT_MOUSE_DOWN: CGEventType = 3;
pub const K_CG_EVENT_KEY_DOWN: CGEventType = 10;
pub const K_CG_EVENT_KEY_UP: CGEventType = 11;
pub const K_CG_EVENT_FLAGS_CHANGED: CGEventType = 12;
pub const K_CG_EVENT_OTHER_MOUSE_DOWN: CGEventType = 25;
pub const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: CGEventType = 0xFFFF_FFFE;
pub const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: CGEventType = 0xFFFF_FFFF;

// CGEventField constants
pub const K_CG_KEYBOARD_EVENT_AUTOREPEAT: u32 = 8;
pub const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
pub const K_CG_EVENT_SOURCE_UNIX_PROCESS_ID: u32 = 41;
pub const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;

// CGEventFlags masks (aggregated + device-dependent left/right bits from IOLLEvent.h)
pub const K_CG_EVENT_FLAG_MASK_ALPHA_SHIFT: CGEventFlags = 0x0001_0000;
pub const K_CG_EVENT_FLAG_MASK_SHIFT: CGEventFlags = 0x0002_0000;
pub const K_CG_EVENT_FLAG_MASK_CONTROL: CGEventFlags = 0x0004_0000;
pub const K_CG_EVENT_FLAG_MASK_ALTERNATE: CGEventFlags = 0x0008_0000;
pub const K_CG_EVENT_FLAG_MASK_COMMAND: CGEventFlags = 0x0010_0000;
pub const K_CG_EVENT_FLAG_MASK_SECONDARY_FN: CGEventFlags = 0x0080_0000;

pub const NX_DEVICE_LCTL_MASK: CGEventFlags = 0x0000_0001;
pub const NX_DEVICE_LSHIFT_MASK: CGEventFlags = 0x0000_0002;
pub const NX_DEVICE_RSHIFT_MASK: CGEventFlags = 0x0000_0004;
pub const NX_DEVICE_LCMD_MASK: CGEventFlags = 0x0000_0008;
pub const NX_DEVICE_RCMD_MASK: CGEventFlags = 0x0000_0010;
pub const NX_DEVICE_LALT_MASK: CGEventFlags = 0x0000_0020;
pub const NX_DEVICE_RALT_MASK: CGEventFlags = 0x0000_0040;
pub const NX_DEVICE_RCTL_MASK: CGEventFlags = 0x0000_2000;

// AXError values
pub const K_AX_ERROR_SUCCESS: AXError = 0;
pub const K_AX_ERROR_ATTRIBUTE_UNSUPPORTED: AXError = -25205;
pub const K_AX_ERROR_NO_VALUE: AXError = -25212;

#[repr(C)]
pub struct CFRunLoopSourceContext {
    pub version: CFIndex,
    pub info: *mut c_void,
    pub retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    pub release: Option<unsafe extern "C" fn(*const c_void)>,
    pub copy_description: Option<unsafe extern "C" fn(*const c_void) -> CFStringRef>,
    pub equal: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> u8>,
    pub hash: Option<unsafe extern "C" fn(*const c_void) -> CFHashCode>,
    pub schedule: Option<unsafe extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
    pub cancel: Option<unsafe extern "C" fn(*mut c_void, CFRunLoopRef, CFStringRef)>,
    pub perform: Option<unsafe extern "C" fn(*mut c_void)>,
}

#[repr(C)]
pub struct CFRunLoopTimerContext {
    pub version: CFIndex,
    pub info: *mut c_void,
    pub retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    pub release: Option<unsafe extern "C" fn(*const c_void)>,
    pub copy_description: Option<unsafe extern "C" fn(*const c_void) -> CFStringRef>,
}

pub type CGEventTapCallBack = unsafe extern "C" fn(
    proxy: CGEventTapProxy,
    event_type: CGEventType,
    event: CGEventRef,
    user_info: *mut c_void,
) -> CGEventRef;

pub type CFRunLoopTimerCallBack = unsafe extern "C" fn(timer: CFRunLoopTimerRef, info: *mut c_void);

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub static kCFRunLoopCommonModes: CFStringRef;

    pub fn CFRelease(cf: CFTypeRef);
    pub fn CFEqual(cf1: CFTypeRef, cf2: CFTypeRef) -> u8;
    pub fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    pub fn CFStringGetTypeID() -> CFTypeID;
    pub fn CFBooleanGetValue(boolean: CFBooleanRef) -> u8;

    pub fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: CFStringEncoding,
        is_external_representation: u8,
    ) -> CFStringRef;
    pub fn CFStringGetLength(the_string: CFStringRef) -> CFIndex;
    pub fn CFStringGetMaximumSizeForEncoding(
        length: CFIndex,
        encoding: CFStringEncoding,
    ) -> CFIndex;
    pub fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: CFIndex,
        encoding: CFStringEncoding,
    ) -> u8;

    pub fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
    pub fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> *const c_void;

    pub fn CFAbsoluteTimeGetCurrent() -> CFAbsoluteTime;
    pub fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    pub fn CFRunLoopGetMain() -> CFRunLoopRef;
    pub fn CFRunLoopRun();
    pub fn CFRunLoopStop(rl: CFRunLoopRef);
    pub fn CFRunLoopWakeUp(rl: CFRunLoopRef);
    pub fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    pub fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
    pub fn CFRunLoopSourceCreate(
        allocator: CFAllocatorRef,
        order: CFIndex,
        context: *mut CFRunLoopSourceContext,
    ) -> CFRunLoopSourceRef;
    pub fn CFRunLoopSourceSignal(source: CFRunLoopSourceRef);
    pub fn CFRunLoopSourceInvalidate(source: CFRunLoopSourceRef);

    pub fn CFRunLoopTimerCreate(
        allocator: CFAllocatorRef,
        fire_date: CFAbsoluteTime,
        interval: CFTimeInterval,
        flags: u64,
        order: CFIndex,
        callout: CFRunLoopTimerCallBack,
        context: *mut CFRunLoopTimerContext,
    ) -> CFRunLoopTimerRef;
    pub fn CFRunLoopAddTimer(rl: CFRunLoopRef, timer: CFRunLoopTimerRef, mode: CFStringRef);
    pub fn CFRunLoopTimerInvalidate(timer: CFRunLoopTimerRef);

    pub fn CFMachPortCreateRunLoopSource(
        allocator: CFAllocatorRef,
        port: CFMachPortRef,
        order: CFIndex,
    ) -> CFRunLoopSourceRef;
    pub fn CFMachPortInvalidate(port: CFMachPortRef);
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    pub fn CGPreflightListenEventAccess() -> u8;
    pub fn CGPreflightPostEventAccess() -> u8;

    pub fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: CGEventMask,
        callback: CGEventTapCallBack,
        user_info: *mut c_void,
    ) -> CFMachPortRef;
    pub fn CGEventTapEnable(tap: CFMachPortRef, enable: u8);
    pub fn CGEventTapIsEnabled(tap: CFMachPortRef) -> u8;

    pub fn CGEventGetFlags(event: CGEventRef) -> CGEventFlags;
    pub fn CGEventSetFlags(event: CGEventRef, flags: CGEventFlags);
    pub fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
    pub fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);

    pub fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    pub fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: CGKeyCode,
        key_down: u8,
    ) -> CGEventRef;
    pub fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    pub fn CGEventPost(tap: u32, event: CGEventRef);
}

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    pub static kTISPropertyInputSourceID: CFStringRef;
    pub static kTISPropertyInputSourceCategory: CFStringRef;
    pub static kTISCategoryKeyboardInputSource: CFStringRef;
    pub static kTISPropertyInputSourceIsEnabled: CFStringRef;
    pub static kTISPropertyInputSourceIsSelectCapable: CFStringRef;

    pub fn IsSecureEventInputEnabled() -> u8;
    pub fn TISCopyCurrentKeyboardInputSource() -> TISInputSourceRef;
    pub fn TISCreateInputSourceList(
        properties: CFDictionaryRef,
        include_all_installed: u8,
    ) -> CFArrayRef;
    pub fn TISGetInputSourceProperty(
        input_source: TISInputSourceRef,
        property_key: CFStringRef,
    ) -> *const c_void;
    pub fn TISSelectInputSource(input_source: TISInputSourceRef) -> OSStatus;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    pub fn AXIsProcessTrusted() -> u8;
    pub fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    pub fn AXUIElementSetMessagingTimeout(
        element: AXUIElementRef,
        timeout_in_seconds: f32,
    ) -> AXError;
    pub fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    pub fn AXUIElementIsAttributeSettable(
        element: AXUIElementRef,
        attribute: CFStringRef,
        settable: *mut u8,
    ) -> AXError;
    pub fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    pub fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> AXError;
}

/// RAII wrapper for CoreFoundation objects owned via Create/Copy rules.
pub struct CfOwned(CFTypeRef);

// SAFETY: CoreFoundation reference counting (`CFRelease`), `CFEqual`, and `CFRunLoopSourceSignal`
// on immutable/AX/RunLoopSource CF handles are thread-safe per Apple documentation.
unsafe impl Send for CfOwned {}
unsafe impl Sync for CfOwned {}

impl std::fmt::Debug for CfOwned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CfOwned({:p})", self.0)
    }
}

impl CfOwned {
    /// Wrap a CoreFoundation pointer acquired via a `Create` or `Copy` rule.
    ///
    /// # Safety
    /// `ptr` must either be null or a valid CoreFoundation object whose +1 retain count
    /// ownership is transferred to this `CfOwned` instance.
    #[inline]
    pub unsafe fn from_owned(ptr: CFTypeRef) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr))
        }
    }

    #[inline]
    pub fn as_ptr(&self) -> CFTypeRef {
        self.0
    }

    #[inline]
    pub fn as_mut_ptr(&self) -> *mut c_void {
        self.0 as *mut c_void
    }

    #[inline]
    pub fn cf_equal(&self, other: &Self) -> bool {
        unsafe { CFEqual(self.0, other.0) != 0 }
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

/// Create an owned `CFStringRef` from a Rust `&str`.
pub fn cf_string(s: &str) -> Option<CfOwned> {
    let bytes = s.as_bytes();
    unsafe {
        let raw = CFStringCreateWithBytes(
            std::ptr::null(),
            bytes.as_ptr(),
            bytes.len() as CFIndex,
            K_CF_STRING_ENCODING_UTF8,
            0,
        );
        CfOwned::from_owned(raw)
    }
}

/// Read a borrowed `CFTypeRef` into a Rust `String` ONLY if its runtime `CFGetTypeID`
/// matches `CFStringGetTypeID()`.
///
/// # Safety
/// `cf` must either be null or a valid, live CoreFoundation object pointer.
pub unsafe fn cf_string_to_rust(cf: CFTypeRef) -> Option<String> {
    if cf.is_null() || CFGetTypeID(cf) != CFStringGetTypeID() {
        return None;
    }
    let len = CFStringGetLength(cf);
    let max_size = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) + 1;
    if max_size <= 0 || max_size > 65536 {
        return None;
    }
    let mut buf = vec![0u8; max_size as usize];
    if CFStringGetCString(
        cf,
        buf.as_mut_ptr().cast::<c_char>(),
        max_size,
        K_CF_STRING_ENCODING_UTF8,
    ) == 0
    {
        return None;
    }
    let cstr = CStr::from_ptr(buf.as_ptr().cast::<c_char>());
    Some(cstr.to_string_lossy().into_owned())
}
