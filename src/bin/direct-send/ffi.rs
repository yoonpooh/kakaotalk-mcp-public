//! Thin bindings to the public macOS APIs the Swift helper used: CoreFoundation, the Accessibility API
//! (ApplicationServices), CoreGraphics keyboard events and, through the Objective-C runtime, AppKit's
//! NSRunningApplication, NSWorkspace and NSPasteboard. No private API and no new permission.
#![allow(non_upper_case_globals, non_snake_case, clippy::missing_safety_doc)]

use std::ffi::{CString, c_char, c_void};
use std::time::{Duration, Instant};

pub type CFTypeRef = *const c_void;
type CFIndex = isize;

#[repr(C)]
struct CFRange {
    location: CFIndex,
    length: CFIndex,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFEqual(a: CFTypeRef, b: CFTypeRef) -> u8;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFBooleanGetValue(b: CFTypeRef) -> u8;
    fn CFNumberIsFloatType(n: CFTypeRef) -> u8;
    fn CFNumberGetValue(n: CFTypeRef, kind: CFIndex, out: *mut c_void) -> u8;
    fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        len: CFIndex,
        encoding: u32,
        external: u8,
    ) -> CFTypeRef;
    fn CFStringGetLength(s: CFTypeRef) -> CFIndex;
    fn CFStringGetCharacters(s: CFTypeRef, range: CFRange, buffer: *mut u16);
    fn CFArrayGetCount(a: CFTypeRef) -> CFIndex;
    fn CFArrayGetValueAtIndex(a: CFTypeRef, index: CFIndex) -> CFTypeRef;
    fn CFDictionaryGetValue(d: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFRunLoopRunInMode(mode: CFTypeRef, seconds: f64, return_after_source: u8) -> i32;
    static kCFBooleanTrue: CFTypeRef;
    static kCFBooleanFalse: CFTypeRef;
    static kCFRunLoopDefaultMode: CFTypeRef;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCopyAttributeValue(
        element: CFTypeRef,
        attribute: CFTypeRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: CFTypeRef,
        attribute: CFTypeRef,
        value: CFTypeRef,
    ) -> i32;
    fn AXUIElementPerformAction(element: CFTypeRef, action: CFTypeRef) -> i32;
    fn AXUIElementCopyActionNames(element: CFTypeRef, names: *mut CFTypeRef) -> i32;
    fn AXUIElementGetTypeID() -> usize;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateKeyboardEvent(source: CFTypeRef, key: u16, down: bool) -> CFTypeRef;
    fn CGEventSetFlags(event: CFTypeRef, flags: u64);
    fn CGEventKeyboardSetUnicodeString(event: CFTypeRef, length: usize, text: *const u16);
    fn CGEventPostToPid(pid: i32, event: CFTypeRef);
    fn CGSessionCopyCurrentDictionary() -> CFTypeRef;
}

pub const AX_SUCCESS: i32 = 0;
pub const CG_FLAG_COMMAND: u64 = 1 << 20;

/// An owned CoreFoundation reference (AXUIElement, CFString, ...). Equality is `CFEqual`, as in the Swift helper.
pub struct Cf(CFTypeRef);

impl Cf {
    /// Takes ownership of a +1 reference.
    pub fn owned(ptr: CFTypeRef) -> Option<Cf> {
        (!ptr.is_null()).then_some(Cf(ptr))
    }
    /// Retains a borrowed reference.
    pub fn retained(ptr: CFTypeRef) -> Option<Cf> {
        (!ptr.is_null()).then(|| Cf(unsafe { CFRetain(ptr) }))
    }
    pub fn ptr(&self) -> CFTypeRef {
        self.0
    }
    fn type_id(&self) -> usize {
        unsafe { CFGetTypeID(self.0) }
    }
    pub fn is_ax_element(&self) -> bool {
        self.type_id() == unsafe { AXUIElementGetTypeID() }
    }
    pub fn as_string(&self) -> Option<String> {
        (self.type_id() == unsafe { CFStringGetTypeID() }).then(|| cf_string(self.0))
    }
    /// `as? Bool`: a CFBoolean, or a CFNumber holding exactly 0 or 1 (Foundation's NSNumber bridging).
    pub fn as_bool(&self) -> Option<bool> {
        unsafe {
            if self.type_id() == CFBooleanGetTypeID() {
                return Some(CFBooleanGetValue(self.0) != 0);
            }
            if self.type_id() == CFNumberGetTypeID() && CFNumberIsFloatType(self.0) == 0 {
                let mut value: i64 = 0;
                // kCFNumberSInt64Type
                if CFNumberGetValue(self.0, 4, (&raw mut value).cast()) != 0
                    && (value == 0 || value == 1)
                {
                    return Some(value == 1);
                }
            }
        }
        None
    }
    /// The elements of a CFArray, retained.
    pub fn array(&self) -> Option<Vec<Cf>> {
        if self.type_id() != unsafe { CFArrayGetTypeID() } {
            return None;
        }
        let count = unsafe { CFArrayGetCount(self.0) };
        Some(
            (0..count)
                .filter_map(|i| Cf::retained(unsafe { CFArrayGetValueAtIndex(self.0, i) }))
                .collect(),
        )
    }
}

impl Clone for Cf {
    fn clone(&self) -> Self {
        Cf(unsafe { CFRetain(self.0) })
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}

impl PartialEq for Cf {
    fn eq(&self, other: &Self) -> bool {
        unsafe { CFEqual(self.0, other.0) != 0 }
    }
}

pub fn cf_str(value: &str) -> Cf {
    // kCFStringEncodingUTF8
    Cf::owned(unsafe {
        CFStringCreateWithBytes(
            std::ptr::null(),
            value.as_ptr(),
            value.len() as CFIndex,
            0x0800_0100,
            0,
        )
    })
    .expect("CFString from valid UTF-8")
}

fn cf_string(ptr: CFTypeRef) -> String {
    unsafe {
        let length = CFStringGetLength(ptr);
        let mut units = vec![0u16; length.max(0) as usize];
        CFStringGetCharacters(
            ptr,
            CFRange {
                location: 0,
                length,
            },
            units.as_mut_ptr(),
        );
        String::from_utf16_lossy(&units)
    }
}

pub fn cf_bool(value: bool) -> CFTypeRef {
    unsafe {
        if value {
            kCFBooleanTrue
        } else {
            kCFBooleanFalse
        }
    }
}

// MARK: Accessibility

pub type Ax = Cf;

pub fn process_trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

pub fn application_element(pid: i32) -> Ax {
    Cf::owned(unsafe { AXUIElementCreateApplication(pid) }).expect("AXUIElementCreateApplication")
}

pub fn attr(node: &Ax, name: &str) -> Option<Cf> {
    let mut value: CFTypeRef = std::ptr::null();
    let key = cf_str(name);
    let status = unsafe { AXUIElementCopyAttributeValue(node.ptr(), key.ptr(), &mut value) };
    if status == AX_SUCCESS {
        Cf::owned(value)
    } else {
        None
    }
}

pub fn set_attr(node: &Ax, name: &str, value: CFTypeRef) -> i32 {
    let key = cf_str(name);
    unsafe { AXUIElementSetAttributeValue(node.ptr(), key.ptr(), value) }
}

pub fn perform(node: &Ax, action: &str) -> i32 {
    let name = cf_str(action);
    unsafe { AXUIElementPerformAction(node.ptr(), name.ptr()) }
}

pub fn action_names(node: &Ax) -> Option<Vec<String>> {
    let mut names: CFTypeRef = std::ptr::null();
    if unsafe { AXUIElementCopyActionNames(node.ptr(), &mut names) } != AX_SUCCESS {
        return None;
    }
    let names = Cf::owned(names)?;
    Some(
        names
            .array()
            .unwrap_or_default()
            .iter()
            .filter_map(Cf::as_string)
            .collect(),
    )
}

// MARK: CoreGraphics

pub struct KeyEvent(Cf);

impl KeyEvent {
    pub fn new(code: u16, down: bool) -> Option<KeyEvent> {
        Cf::owned(unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), code, down) }).map(KeyEvent)
    }
    pub fn set_flags(&self, flags: u64) {
        unsafe { CGEventSetFlags(self.0.ptr(), flags) }
    }
    pub fn set_text(&self, units: &[u16]) {
        unsafe { CGEventKeyboardSetUnicodeString(self.0.ptr(), units.len(), units.as_ptr()) }
    }
    pub fn post_to_pid(&self, pid: i32) {
        unsafe { CGEventPostToPid(pid, self.0.ptr()) }
    }
}

/// The login session's screen lock, read from the public CGSession dictionary. `None` when no GUI session exists.
pub fn screen_locked() -> Option<bool> {
    let session = Cf::owned(unsafe { CGSessionCopyCurrentDictionary() })?;
    if session.type_id() != unsafe { CFDictionaryGetTypeID() } {
        return None;
    }
    let key = cf_str("CGSSessionScreenIsLocked");
    let value = Cf::retained(unsafe { CFDictionaryGetValue(session.ptr(), key.ptr()) });
    Some(value.and_then(|v| v.as_bool()).unwrap_or(false))
}

// MARK: Run loop

/// Swift's `RunLoop.current.run(until:)`: services the main run loop (NSWorkspace and NSRunningApplication state is
/// refreshed through it) and, unlike a run loop without sources, always lasts the whole interval.
pub fn run_loop_wait(seconds: f64) {
    if seconds <= 0.0 {
        return;
    }
    let end = Instant::now() + Duration::from_secs_f64(seconds);
    loop {
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        // kCFRunLoopRunFinished: no sources, so the call returned at once.
        if unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, remaining.as_secs_f64(), 0) } == 1 {
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }
}

// MARK: Objective-C runtime (AppKit)

type Id = *mut c_void;
type Sel = *const c_void;
#[cfg(target_arch = "aarch64")]
type ObjcBool = bool;
#[cfg(not(target_arch = "aarch64"))]
type ObjcBool = i8;

fn yes(value: ObjcBool) -> bool {
    value as u8 != 0
}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSPasteboardURLReadingFileURLsOnlyKey: Id;
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
}

fn class(name: &str) -> Id {
    let name = CString::new(name).unwrap();
    unsafe { objc_getClass(name.as_ptr()) }
}

fn sel(name: &str) -> Sel {
    let name = CString::new(name).unwrap();
    unsafe { sel_registerName(name.as_ptr()) }
}

macro_rules! msg {
    ($ret:ty; $obj:expr, $sel:expr $(, $arg:expr => $ty:ty)*) => {{
        let send: unsafe extern "C" fn(Id, Sel $(, $ty)*) -> $ret =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        unsafe { send($obj, sel($sel) $(, $arg)*) }
    }};
}

pub fn autorelease_pool() {
    unsafe {
        objc_autoreleasePoolPush();
    }
}

fn ns_string(value: &str) -> Cf {
    cf_str(value)
}

fn ns_array(objects: &[Id]) -> Id {
    msg!(Id; class("NSArray"), "arrayWithObjects:count:", objects.as_ptr() => *const Id, objects.len() => usize)
}

fn ns_array_items(array: Id) -> Vec<Id> {
    if array.is_null() {
        return vec![];
    }
    let count = msg!(usize; array, "count");
    (0..count)
        .map(|i| msg!(Id; array, "objectAtIndex:", i => usize))
        .collect()
}

fn ns_to_string(value: Id) -> Option<String> {
    (!value.is_null()).then(|| cf_string(value as CFTypeRef))
}

pub struct RunningApp(Id);

impl RunningApp {
    pub fn with_bundle_identifier(bundle: &str) -> Vec<RunningApp> {
        let bundle = ns_string(bundle);
        let apps = msg!(Id; class("NSRunningApplication"), "runningApplicationsWithBundleIdentifier:", bundle.ptr() as Id => Id);
        ns_array_items(apps)
            .into_iter()
            .map(|app| RunningApp(msg!(Id; app, "retain")))
            .collect()
    }
    pub fn pid(&self) -> i32 {
        msg!(i32; self.0, "processIdentifier")
    }
    pub fn is_hidden(&self) -> bool {
        yes(msg!(ObjcBool; self.0, "isHidden"))
    }
    pub fn hide(&self) {
        msg!(ObjcBool; self.0, "hide");
    }
    pub fn unhide(&self) {
        msg!(ObjcBool; self.0, "unhide");
    }
    /// NSApplicationActivationOptions; Swift's `activate()` passes none, `.activateAllWindows` is 1.
    pub fn activate(&self, options: usize) {
        msg!(ObjcBool; self.0, "activateWithOptions:", options => usize);
    }
}

pub fn frontmost_pid() -> Option<i32> {
    let workspace = msg!(Id; class("NSWorkspace"), "sharedWorkspace");
    let app = msg!(Id; workspace, "frontmostApplication");
    (!app.is_null()).then(|| msg!(i32; app, "processIdentifier"))
}

/// One pasteboard item as (type, data) pairs.
pub type PasteboardItem = Vec<(String, Vec<u8>)>;

pub struct Pasteboard(Id);

impl Pasteboard {
    pub fn general() -> Pasteboard {
        Pasteboard(msg!(Id; class("NSPasteboard"), "generalPasteboard"))
    }
    pub fn named(name: &str) -> Pasteboard {
        let name = ns_string(name);
        Pasteboard(msg!(Id; class("NSPasteboard"), "pasteboardWithName:", name.ptr() as Id => Id))
    }
    pub fn release_globally(&self) {
        msg!((); self.0, "releaseGlobally");
    }
    pub fn clear(&self) {
        msg!(isize; self.0, "clearContents");
    }
    pub fn change_count(&self) -> isize {
        msg!(isize; self.0, "changeCount")
    }
    /// Every item with every type it holds data for.
    pub fn items(&self) -> Vec<PasteboardItem> {
        let items = msg!(Id; self.0, "pasteboardItems");
        ns_array_items(items)
            .into_iter()
            .map(|item| {
                ns_array_items(msg!(Id; item, "types"))
                    .into_iter()
                    .filter_map(|kind| {
                        let data = msg!(Id; item, "dataForType:", kind => Id);
                        if data.is_null() {
                            return None;
                        }
                        let bytes = msg!(*const u8; data, "bytes");
                        let length = msg!(usize; data, "length");
                        let bytes = if length == 0 {
                            vec![]
                        } else {
                            unsafe { std::slice::from_raw_parts(bytes, length) }.to_vec()
                        };
                        Some((ns_to_string(kind)?, bytes))
                    })
                    .collect()
            })
            .collect()
    }
    pub fn write_items(&self, items: &[PasteboardItem]) -> bool {
        let objects: Vec<Id> = items
            .iter()
            .map(|entries| {
                let allocated = msg!(Id; class("NSPasteboardItem"), "alloc");
                let item = msg!(Id; allocated, "init");
                for (kind, bytes) in entries {
                    let kind = ns_string(kind);
                    let data = msg!(Id; class("NSData"), "dataWithBytes:length:", bytes.as_ptr() => *const u8, bytes.len() => usize);
                    msg!(ObjcBool; item, "setData:forType:", data => Id, kind.ptr() as Id => Id);
                }
                item
            })
            .collect();
        let written = yes(msg!(ObjcBool; self.0, "writeObjects:", ns_array(&objects) => Id));
        for item in objects {
            msg!((); item, "release");
        }
        written
    }
    pub fn write_file_urls(&self, paths: &[String]) -> bool {
        let urls: Vec<Id> = paths
            .iter()
            .map(|path| {
                let path = ns_string(path);
                msg!(Id; class("NSURL"), "fileURLWithPath:", path.ptr() as Id => Id)
            })
            .collect();
        yes(msg!(ObjcBool; self.0, "writeObjects:", ns_array(&urls) => Id))
    }
    pub fn read_file_urls(&self) -> Vec<String> {
        let classes = ns_array(&[class("NSURL")]);
        let only_files = unsafe { NSPasteboardURLReadingFileURLsOnlyKey };
        let yes_number =
            msg!(Id; class("NSNumber"), "numberWithBool:", true as ObjcBool => ObjcBool);
        let options = msg!(Id; class("NSDictionary"), "dictionaryWithObject:forKey:", yes_number => Id, only_files => Id);
        let urls = msg!(Id; self.0, "readObjectsForClasses:options:", classes => Id, options => Id);
        ns_array_items(urls)
            .into_iter()
            .filter_map(|url| ns_to_string(msg!(Id; url, "path")))
            .collect()
    }
}
