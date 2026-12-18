//! Accessibility (AX) FFI and owned wrappers.
//!
//! Every AX call is a synchronous message to the target app, so elements are
//! only used from that app's worker thread. Observer callbacks are the
//! exception: they arrive on the main run loop and only forward.

use std::ffi::c_void;

use objc2_core_foundation::{CFRetained, CFRunLoop, CFRunLoopSource, CFString, CGPoint, CGSize, kCFRunLoopCommonModes};
use objc2_foundation::{NSDictionary, NSNumber, NSString};

use crate::bsp::Rect;

pub type CFTypeRef = *const c_void;

pub type ObserverCallback =
    unsafe extern "C" fn(observer: CFTypeRef, element: CFTypeRef, notification: CFTypeRef, refcon: *mut c_void);

// Long enough for a busy app to answer, short enough that a hung app only
// stalls its own worker for a moment. The AX default is 6s.
const MESSAGING_TIMEOUT_SECS: f32 = 1.0;

const AX_SUCCESS: i32 = 0;
const AX_ERROR_INVALID_UI_ELEMENT: i32 = -25202;
pub const AX_ERROR_CANNOT_COMPLETE: i32 = -25204;
const AX_ERROR_NOTIFICATION_ALREADY_REGISTERED: i32 = -25209;

const AX_VALUE_CGPOINT: u32 = 1;
const AX_VALUE_CGSIZE: u32 = 2;

pub const WINDOW_CREATED: &str = "AXWindowCreated";
pub const FOCUSED_WINDOW_CHANGED: &str = "AXFocusedWindowChanged";
pub const APPLICATION_HIDDEN: &str = "AXApplicationHidden";
pub const APPLICATION_SHOWN: &str = "AXApplicationShown";
pub const ELEMENT_DESTROYED: &str = "AXUIElementDestroyed";
pub const WINDOW_MINIATURIZED: &str = "AXWindowMiniaturized";
pub const WINDOW_DEMINIATURIZED: &str = "AXWindowDeminiaturized";
pub const WINDOW_MOVED: &str = "AXWindowMoved";
pub const WINDOW_RESIZED: &str = "AXWindowResized";

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCopyAttributeValue(element: CFTypeRef, attribute: CFTypeRef, value: *mut CFTypeRef) -> i32;
    fn AXUIElementSetAttributeValue(element: CFTypeRef, attribute: CFTypeRef, value: CFTypeRef) -> i32;
    fn AXUIElementPerformAction(element: CFTypeRef, action: CFTypeRef) -> i32;
    fn AXUIElementGetPid(element: CFTypeRef, pid: *mut i32) -> i32;
    fn AXUIElementIsAttributeSettable(element: CFTypeRef, attribute: CFTypeRef, settable: *mut u8) -> i32;
    fn AXUIElementSetMessagingTimeout(element: CFTypeRef, seconds: f32) -> i32;
    fn AXObserverCreate(pid: i32, callback: ObserverCallback, observer: *mut CFTypeRef) -> i32;
    fn AXObserverAddNotification(
        observer: CFTypeRef,
        element: CFTypeRef,
        notification: CFTypeRef,
        refcon: *mut c_void,
    ) -> i32;
    fn AXObserverGetRunLoopSource(observer: CFTypeRef) -> CFTypeRef;
    fn AXValueCreate(kind: u32, value: *const c_void) -> CFTypeRef;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> bool;

    // Private, but the only way to map an AX window to its WindowServer ID.
    fn _AXUIElementGetWindow(element: CFTypeRef, wid: *mut u32) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: CFTypeRef) -> bool;
    fn CFArrayGetCount(array: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
    static kCFBooleanTrue: CFTypeRef;
    static kCFBooleanFalse: CFTypeRef;
}

/// Asks macOS whether this process may use Accessibility, showing the system
/// prompt when `prompt` is set and it may not.
pub fn is_trusted(prompt: bool) -> bool {
    let key = NSString::from_str("AXTrustedCheckOptionPrompt");
    let value = NSNumber::new_bool(prompt);
    let options = NSDictionary::from_slices(&[&*key], &[&*value]);
    unsafe { AXIsProcessTrustedWithOptions(ptr(&*options)) }
}

/// Reads the pid stored in the element without messaging the app.
///
/// # Safety
/// `element` must be a valid AXUIElement.
pub unsafe fn element_pid(element: CFTypeRef) -> Option<i32> {
    let mut pid = 0;
    let err = unsafe { AXUIElementGetPid(element, &raw mut pid) };
    (err == AX_SUCCESS).then_some(pid)
}

/// # Safety
/// `value` must be a valid CFString.
pub unsafe fn cfstring(value: CFTypeRef) -> String {
    unsafe { &*value.cast::<CFString>() }.to_string()
}

fn ptr<T>(value: &T) -> CFTypeRef {
    std::ptr::from_ref(value).cast()
}

fn attr(name: &'static str) -> CFRetained<CFString> {
    CFString::from_static_str(name)
}

/// One owned CF reference, released on drop.
struct Owned(CFTypeRef);

impl Owned {
    fn create(raw: CFTypeRef) -> Option<Owned> {
        // Not `then_some`, which would build and drop an `Owned` of null.
        (!raw.is_null()).then(|| Owned(raw))
    }

    fn type_is(&self, type_id: usize) -> bool {
        unsafe { CFGetTypeID(self.0) == type_id }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}

/// An AXUIElement. Every element carries the short messaging timeout.
pub struct Element(Owned);

// CF objects are reference counted atomically, and the element is only
// messaged from its app's worker, or by a crash putting windows back.
unsafe impl Send for Element {}

impl Element {
    pub fn application(pid: i32) -> Option<Element> {
        let raw = unsafe { AXUIElementCreateApplication(pid) };
        Owned::create(raw).map(Element::with_timeout)
    }

    /// # Safety
    /// `raw` must be a valid AXUIElement the caller does not own.
    pub unsafe fn retain(raw: CFTypeRef) -> Element {
        Element::with_timeout(Owned(unsafe { CFRetain(raw) }))
    }

    fn with_timeout(owned: Owned) -> Element {
        unsafe { AXUIElementSetMessagingTimeout(owned.0, MESSAGING_TIMEOUT_SECS) };
        Element(owned)
    }

    pub fn raw(&self) -> CFTypeRef {
        self.0.0
    }

    pub fn window_id(&self) -> Option<u32> {
        let mut wid = 0;
        let err = unsafe { _AXUIElementGetWindow(self.raw(), &raw mut wid) };
        (err == AX_SUCCESS && wid != 0).then_some(wid)
    }

    fn copy(&self, name: &'static str) -> Option<Owned> {
        let mut value: CFTypeRef = std::ptr::null();
        let err = unsafe { AXUIElementCopyAttributeValue(self.raw(), ptr(&*attr(name)), &raw mut value) };
        if err != AX_SUCCESS {
            return None;
        }
        Owned::create(value)
    }

    /// True only once the app says the element is gone. A slow app's
    /// elements count as alive.
    pub fn is_destroyed(&self) -> bool {
        let mut value: CFTypeRef = std::ptr::null();
        let err = unsafe { AXUIElementCopyAttributeValue(self.raw(), ptr(&*attr("AXRole")), &raw mut value) };
        drop(Owned::create(value));
        err == AX_ERROR_INVALID_UI_ELEMENT
    }

    pub fn is_settable(&self, name: &'static str) -> bool {
        let mut settable = 0u8;
        let err = unsafe { AXUIElementIsAttributeSettable(self.raw(), ptr(&*attr(name)), &raw mut settable) };
        err == AX_SUCCESS && settable != 0
    }

    pub fn string(&self, name: &'static str) -> Option<String> {
        let value = self.copy(name)?;
        if !value.type_is(unsafe { CFStringGetTypeID() }) {
            return None;
        }
        Some(unsafe { cfstring(value.0) })
    }

    pub fn bool(&self, name: &'static str) -> Option<bool> {
        let value = self.copy(name)?;
        if !value.type_is(unsafe { CFBooleanGetTypeID() }) {
            return None;
        }
        Some(unsafe { CFBooleanGetValue(value.0) })
    }

    pub fn element(&self, name: &'static str) -> Option<Element> {
        self.copy(name).map(Element::with_timeout)
    }

    pub fn elements(&self, name: &'static str) -> Vec<Element> {
        let Some(array) = self.copy(name) else {
            return Vec::new();
        };
        if !array.type_is(unsafe { CFArrayGetTypeID() }) {
            return Vec::new();
        }

        let count = unsafe { CFArrayGetCount(array.0) };
        (0..count)
            .map(|i| unsafe { Element::retain(CFArrayGetValueAtIndex(array.0, i)) })
            .collect()
    }

    pub fn frame(&self) -> Option<Rect> {
        let position = self.copy("AXPosition")?;
        let size = self.copy("AXSize")?;

        let mut point = CGPoint { x: 0.0, y: 0.0 };
        let mut extent = CGSize {
            width: 0.0,
            height: 0.0,
        };
        let is_read = unsafe {
            AXValueGetValue(position.0, AX_VALUE_CGPOINT, (&raw mut point).cast())
                && AXValueGetValue(size.0, AX_VALUE_CGSIZE, (&raw mut extent).cast())
        };

        is_read.then_some(Rect {
            x: point.x,
            y: point.y,
            w: extent.width,
            h: extent.height,
        })
    }

    /// Writes only what differs from `current`, since each write is a round
    /// trip and a resize makes the app redraw. macOS fits a size to the
    /// display the window is on, so a window that moves and resizes gets its
    /// size first, to fit where it lands, and again once it is there.
    /// False if the app did not answer in time.
    pub fn set_frame(&self, target: Rect, current: Option<Rect>) -> bool {
        let is_moving = current.is_none_or(|c| (c.x, c.y) != (target.x, target.y));
        let is_resizing = current.is_none_or(|c| (c.w, c.h) != (target.w, target.h));

        // Once a write times out, the rest would wait out the timeout too.
        (!is_resizing || self.set_size(target.w, target.h))
            && (!is_moving || self.set_position(target.x, target.y))
            && (!(is_resizing && is_moving) || self.set_size(target.w, target.h))
    }

    /// False if the app did not answer in time.
    pub fn set_size(&self, w: f64, h: f64) -> bool {
        let size = CGSize { width: w, height: h };
        let Some(value) = Owned::create(unsafe { AXValueCreate(AX_VALUE_CGSIZE, (&raw const size).cast()) }) else {
            return true;
        };
        unsafe { AXUIElementSetAttributeValue(self.raw(), ptr(&*attr("AXSize")), value.0) != AX_ERROR_CANNOT_COMPLETE }
    }

    /// False if the app did not answer in time.
    pub fn set_position(&self, x: f64, y: f64) -> bool {
        let point = CGPoint { x, y };
        let Some(value) = Owned::create(unsafe { AXValueCreate(AX_VALUE_CGPOINT, (&raw const point).cast()) }) else {
            return true;
        };
        unsafe {
            AXUIElementSetAttributeValue(self.raw(), ptr(&*attr("AXPosition")), value.0) != AX_ERROR_CANNOT_COMPLETE
        }
    }

    pub fn set_bool(&self, name: &'static str, value: bool) {
        let value = unsafe { if value { kCFBooleanTrue } else { kCFBooleanFalse } };
        unsafe { AXUIElementSetAttributeValue(self.raw(), ptr(&*attr(name)), value) };
    }

    pub fn perform(&self, action: &'static str) {
        unsafe { AXUIElementPerformAction(self.raw(), ptr(&*attr(action))) };
    }
}

impl Clone for Element {
    fn clone(&self) -> Element {
        unsafe { Element::retain(self.raw()) }
    }
}

/// An AXObserver whose notifications are delivered on the main run loop.
pub struct Observer(Owned);

unsafe impl Send for Observer {}

impl Observer {
    pub fn new(pid: i32, callback: ObserverCallback) -> Option<Observer> {
        let mut raw: CFTypeRef = std::ptr::null();
        let err = unsafe { AXObserverCreate(pid, callback, &raw mut raw) };
        if err != AX_SUCCESS {
            return None;
        }
        Owned::create(raw).map(Observer)
    }

    pub fn add(&self, element: &Element, notification: &'static str, refcon: usize) -> Result<(), i32> {
        let err = unsafe {
            AXObserverAddNotification(
                self.0.0,
                element.raw(),
                ptr(&*attr(notification)),
                std::ptr::without_provenance_mut(refcon),
            )
        };
        match err {
            AX_SUCCESS | AX_ERROR_NOTIFICATION_ALREADY_REGISTERED => Ok(()),
            err => Err(err),
        }
    }

    /// CFRunLoop is thread-safe, so workers attach their observers to the
    /// main run loop directly.
    pub fn schedule(&self) {
        let Some(main) = CFRunLoop::main() else {
            return;
        };
        main.add_source(Some(self.source()), unsafe { kCFRunLoopCommonModes });
        main.wake_up();
    }

    fn source(&self) -> &CFRunLoopSource {
        unsafe { &*AXObserverGetRunLoopSource(self.0.0).cast::<CFRunLoopSource>() }
    }
}

// Removing a source that was never added is a no-op.
impl Drop for Observer {
    fn drop(&mut self) {
        if let Some(main) = CFRunLoop::main() {
            main.remove_source(Some(self.source()), unsafe { kCFRunLoopCommonModes });
        }
    }
}
