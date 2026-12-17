//! Main thread: the hotkey event tap, app and Space notifications, display
//! changes, and AX observer delivery, which only forward events. Also nook's
//! own UI: the menu bar item, which shows the workspace number and the Secure
//! Input lock, and the invisible anchor window.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{LazyLock, RwLock};
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDidChangeScreenParametersNotification,
    NSApplicationDidResignActiveNotification, NSBackingStoreType, NSCellImagePosition, NSImage, NSRunningApplication,
    NSScreen, NSStatusBar, NSStatusBarButton, NSStatusItem, NSVariableStatusItemLength, NSWindow,
    NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification,
    NSWorkspaceApplicationKey, NSWorkspaceDidActivateApplicationNotification,
    NSWorkspaceDidLaunchApplicationNotification, NSWorkspaceDidTerminateApplicationNotification,
};
use objc2_core_foundation::{CFMachPort, CFRetained, CFRunLoop, CFString, CGRect, kCFRunLoopCommonModes};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayChangeSummaryFlags, CGDisplayRegisterReconfigurationCallback, CGEvent, CGEventField,
    CGEventFlags, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType,
    CGWindowLevelForKey, CGWindowLevelKey, CGWindowListCopyWindowInfo, CGWindowListOption, kCGWindowBounds,
    kCGWindowLayer,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSNotification, NSNotificationCenter, NSNotificationName, NSNumber, NSPoint, NSRect, NSSize,
    NSString,
};
use tracing::{error, info, warn};

use crate::ax::Element;
use crate::bsp::Rect;
use crate::config::{Command, Hotkey, MOD_ALT, MOD_CMD, MOD_CTRL, MOD_SHIFT};
use crate::event::{Display, Event, emit};

static BINDS: LazyLock<RwLock<HashMap<Hotkey, Command>>> = LazyLock::new(Default::default);

// The tap, kept to re-enable it after macOS disables it for a slow callback.
static TAP: AtomicPtr<CFMachPort> = AtomicPtr::new(ptr::null_mut());

const MENU_BAR_DELAY: Duration = Duration::from_secs(1);

// macOS sends no notification when Secure Input turns on or off.
const SECURE_INPUT_POLL: Duration = Duration::from_secs(1);

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> bool;
}

thread_local! {
    // AppKit objects stay on the main thread.
    static STATUS_ITEM: OnceCell<Retained<NSStatusItem>> = const { OnceCell::new() };
    static ANCHOR: OnceCell<Retained<NSWindow>> = const { OnceCell::new() };
}

pub fn set_binds(binds: HashMap<Hotkey, Command>) {
    *BINDS.write().unwrap() = binds;
}

pub fn run(mtm: MainThreadMarker) -> ! {
    // An accessory app has no Dock icon and never takes focus, but can own a
    // menu bar item.
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    add_status_item(mtm);
    add_anchor(mtm);
    std::thread::spawn(watch_secure_input);

    report_displays(mtm);
    install_tap();
    observe_apps();
    announce_running_apps();

    unsafe { CGDisplayRegisterReconfigurationCallback(Some(on_display_change), ptr::null_mut()) };

    app.run();
    std::process::exit(0)
}

/// Brings nook to the front with its anchor window as the key window. Never
/// call it from the main thread, which answers the AX message it sends.
pub fn focus_anchor() {
    on_main(|_| {
        ANCHOR.with(|cell| {
            if let Some(window) = cell.get() {
                set_stationary(window, false);
                window.makeKeyAndOrderFront(None);
            }
        });
    });

    // An app asking to activate itself is refused unless the active app
    // yields, but AX may bring any app to the front, nook included.
    if let Some(nook) = Element::application(std::process::id().cast_signed()) {
        nook.set_bool("AXFrontmost", true);
    }
}

/// Shows workspace `n` in the menu bar. Safe from any thread.
pub fn show_workspace(n: usize) {
    update_button(move |button| button.setTitle(&NSString::from_str(&n.to_string())));
}

// While any app holds Secure Input, the event tap gets no keys. Nothing works
// around that, so the lock says why hotkeys stopped.
fn watch_secure_input() {
    let mut was_on = false;
    loop {
        std::thread::sleep(SECURE_INPUT_POLL);

        let is_on = unsafe { IsSecureEventInputEnabled() };
        if is_on == was_on {
            continue;
        }
        was_on = is_on;

        if is_on {
            warn!("Secure Input is on, hotkeys are paused");
        } else {
            info!("Secure Input is off");
        }
        update_button(move |button| {
            let lock = NSString::from_str("lock.fill");
            let image = is_on
                .then(|| NSImage::imageWithSystemSymbolName_accessibilityDescription(&lock, None))
                .flatten();
            button.setImage(image.as_deref());
        });
    }
}

fn update_button(update: impl Fn(&NSStatusBarButton) + 'static) {
    on_main(move |mtm| {
        STATUS_ITEM.with(|cell| {
            if let Some(button) = cell.get().and_then(|item| item.button(mtm)) {
                update(&button);
            }
        });
    });
}

// AppKit wants the main thread, so the work runs there.
fn on_main(work: impl Fn(MainThreadMarker) + 'static) {
    let Some(main) = CFRunLoop::main() else {
        return;
    };

    let block = RcBlock::new(move || {
        if let Some(mtm) = MainThreadMarker::new() {
            work(mtm);
        }
    });

    unsafe { main.perform_block(kCFRunLoopCommonModes.map(|mode| &**mode), Some(&block)) };
    main.wake_up();
}

// A window stays on the Space it was ordered in, the desktop at login. An
// invisible one gives an empty workspace something to focus, which also
// brings macOS back from a full-screen Space. Titled, because borderless
// windows cannot become key.
fn add_anchor(mtm: MainThreadMarker) {
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0));
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Titled,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setAlphaValue(0.0);
    window.setHasShadow(false);
    window.setIgnoresMouseEvents(true);
    window.setExcludedFromWindowsMenu(true);
    window.orderBack(None);
    set_stationary(&window, true);
    ANCHOR.with(|cell| cell.set(window).ok());

    listen(
        &NSNotificationCenter::defaultCenter(),
        unsafe { NSApplicationDidResignActiveNotification },
        |_| {
            ANCHOR.with(|cell| {
                if let Some(window) = cell.get() {
                    set_stationary(window, true);
                }
            });
        },
    );
}

// Stationary keeps the anchor out of Mission Control, like the desktop, but
// also keeps focusing it from leaving a full-screen Space. So it is
// stationary only while nook is not in front.
fn set_stationary(window: &NSWindow, is_stationary: bool) {
    let mut behavior = NSWindowCollectionBehavior::IgnoresCycle;
    if is_stationary {
        behavior |= NSWindowCollectionBehavior::Stationary;
    }
    window.setCollectionBehavior(behavior);
}

fn add_status_item(mtm: MainThreadMarker) {
    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = item.button(mtm) {
        button.setTitle(&NSString::from_str("1"));
        button.setImagePosition(NSCellImagePosition::ImageLeft);
    }
    STATUS_ITEM.with(|cell| cell.set(item).ok());
}

fn install_tap() {
    let mask = [
        CGEventType::KeyDown,
        CGEventType::LeftMouseDown,
        CGEventType::LeftMouseUp,
    ]
    .iter()
    .fold(0u64, |mask, kind| mask | 1 << kind.0);
    let tap = unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::Default,
            mask,
            Some(on_event),
            ptr::null_mut(),
        )
    };
    let Some(tap) = tap else {
        error!("cannot create event tap; is Accessibility granted?");
        std::process::exit(1);
    };

    let Some(source) = CFMachPort::new_run_loop_source(None, Some(&tap), 0) else {
        error!("cannot create event tap source");
        std::process::exit(1);
    };

    let Some(current) = CFRunLoop::current() else {
        error!("no run loop on the main thread");
        std::process::exit(1);
    };
    current.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });

    // Lives for the whole process.
    TAP.store(CFRetained::into_raw(tap).as_ptr(), Ordering::Release);
}

unsafe extern "C-unwind" fn on_event(
    _proxy: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    _user_info: *mut c_void,
) -> *mut CGEvent {
    if kind == CGEventType::TapDisabledByTimeout || kind == CGEventType::TapDisabledByUserInput {
        let tap = TAP.load(Ordering::Acquire);
        if !tap.is_null() {
            CGEvent::tap_enable(unsafe { &*tap }, true);
        }
        return event.as_ptr();
    }

    let cg_event = unsafe { event.as_ref() };
    match kind {
        CGEventType::KeyDown => {}
        CGEventType::LeftMouseDown => {
            emit(Event::MouseDown);
            return event.as_ptr();
        }
        CGEventType::LeftMouseUp => {
            let point = CGEvent::location(Some(cg_event));
            emit(Event::MouseUp { x: point.x, y: point.y });
            return event.as_ptr();
        }
        _ => return event.as_ptr(),
    }

    let field = CGEvent::integer_value_field(Some(cg_event), CGEventField::KeyboardEventKeycode);
    let Ok(keycode) = u16::try_from(field) else {
        return event.as_ptr();
    };
    let hotkey = Hotkey {
        keycode,
        mods: mods(CGEvent::flags(Some(cg_event))),
    };

    let Some(&command) = BINDS.read().unwrap().get(&hotkey) else {
        return event.as_ptr();
    };

    emit(Event::Command(command));
    ptr::null_mut()
}

// Arrow keys also carry the numeric-pad and fn flags, so only the four
// modifiers take part in matching.
fn mods(flags: CGEventFlags) -> u8 {
    let mut mods = 0;
    if flags.contains(CGEventFlags::MaskAlternate) {
        mods |= MOD_ALT;
    }
    if flags.contains(CGEventFlags::MaskShift) {
        mods |= MOD_SHIFT;
    }
    if flags.contains(CGEventFlags::MaskControl) {
        mods |= MOD_CTRL;
    }
    if flags.contains(CGEventFlags::MaskCommand) {
        mods |= MOD_CMD;
    }
    mods
}

fn observe_apps() {
    let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
    let app_center = NSNotificationCenter::defaultCenter();

    listen(
        &workspace,
        unsafe { NSWorkspaceActiveSpaceDidChangeNotification },
        |_| {
            emit(Event::SpaceChanged);
        },
    );
    listen_app(
        &workspace,
        unsafe { NSWorkspaceDidLaunchApplicationNotification },
        |app| {
            if let Some(event) = launched(app) {
                emit(event);
            }
        },
    );
    listen_app(
        &workspace,
        unsafe { NSWorkspaceDidTerminateApplicationNotification },
        |app| {
            emit(Event::AppTerminated {
                pid: app.processIdentifier(),
            });
        },
    );
    // An app that turns regular after launch, such as a menu bar app opening
    // a window, shows up here first. State ignores apps it already has.
    listen_app(
        &workspace,
        unsafe { NSWorkspaceDidActivateApplicationNotification },
        |app| {
            if let Some(event) = launched(app) {
                emit(event);
            }
            emit(Event::AppActivated {
                pid: app.processIdentifier(),
            });
        },
    );

    // Dock and menu bar changes resize the usable area without a display
    // reconfiguration.
    listen(
        &app_center,
        unsafe { NSApplicationDidChangeScreenParametersNotification },
        |_| {
            if let Some(mtm) = MainThreadMarker::new() {
                report_displays(mtm);
            }
        },
    );
}

/// Calls `handler` for every `name` posted, for the whole process.
fn listen(center: &NSNotificationCenter, name: &NSNotificationName, handler: impl Fn(&NSNotification) + 'static) {
    let block = RcBlock::new(move |note: NonNull<NSNotification>| handler(unsafe { note.as_ref() }));
    let token = unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block) };
    std::mem::forget(token);
}

fn listen_app(center: &NSNotificationCenter, name: &NSNotificationName, handler: fn(&NSRunningApplication)) {
    listen(center, name, move |note| {
        if let Some(app) = running_app(note) {
            handler(&app);
        }
    });
}

fn running_app(note: &NSNotification) -> Option<Retained<NSRunningApplication>> {
    let info = note.userInfo()?;
    let app = info.objectForKey(unsafe { NSWorkspaceApplicationKey })?;
    app.downcast::<NSRunningApplication>().ok()
}

fn announce_running_apps() {
    let workspace = NSWorkspace::sharedWorkspace();
    for app in workspace.runningApplications() {
        if let Some(event) = launched(&app) {
            emit(event);
        }
    }

    if let Some(app) = workspace.frontmostApplication() {
        emit(Event::AppActivated {
            pid: app.processIdentifier(),
        });
    }
}

fn launched(app: &NSRunningApplication) -> Option<Event> {
    if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
        return None;
    }

    let pid = app.processIdentifier();
    if pid == std::process::id().cast_signed() {
        return None;
    }

    Some(Event::AppLaunched {
        pid,
        bundle_id: app.bundleIdentifier().map(|b| b.to_string()).unwrap_or_default(),
        is_hidden: app.isHidden(),
    })
}

unsafe extern "C-unwind" fn on_display_change(
    _display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    _user_info: *mut c_void,
) {
    if flags.contains(CGDisplayChangeSummaryFlags::BeginConfigurationFlag) {
        return;
    }

    if let Some(mtm) = MainThreadMarker::new() {
        report_displays(mtm);
    }

    // A new display's menu bar shows up after the display does.
    std::thread::spawn(|| {
        std::thread::sleep(MENU_BAR_DELAY);
        on_main(report_displays);
    });
}

/// Reports every display in AX coordinates (origin top-left of the main
/// display, y down). AppKit's are bottom-left, y up.
fn report_displays(mtm: MainThreadMarker) {
    let screens = NSScreen::screens(mtm);
    let Some(main) = screens.firstObject() else {
        return;
    };

    let main_height = main.frame().size.height;
    let flip = |r: CGRect| Rect {
        x: r.origin.x,
        y: main_height - (r.origin.y + r.size.height),
        w: r.size.width,
        h: r.size.height,
    };

    let bars = menu_bars();
    let key = NSString::from_str("NSScreenNumber");
    let displays = screens
        .iter()
        .filter_map(|screen| {
            let number = screen.deviceDescription().objectForKey(&key)?;
            let id = number.downcast::<NSNumber>().ok()?.unsignedIntValue();
            let bounds = flip(screen.frame());
            let mut visible = flip(screen.visibleFrame());

            // macOS shows a menu bar on every display, but only the main
            // display's visible frame leaves room for it.
            if let Some(bar) = bars.iter().find(|b| (b.x, b.y) == (bounds.x, bounds.y)) {
                let top = bar.max_y().max(visible.y);
                visible = Rect {
                    y: top,
                    h: visible.max_y() - top,
                    ..visible
                };
            }

            Some(Display { id, visible, bounds })
        })
        .collect();
    emit(Event::Displays(displays));
}

/// Every menu bar on screen, in AX coordinates.
fn menu_bars() -> Vec<Rect> {
    let Some(list) = CGWindowListCopyWindowInfo(CGWindowListOption::OptionOnScreenOnly, 0) else {
        return Vec::new();
    };
    // CF collections are toll-free bridged to Foundation ones.
    let list: &NSArray<NSDictionary<NSString, AnyObject>> = unsafe { &*ptr::from_ref(&*list).cast() };
    let key = |cf: &CFString| -> &NSString { unsafe { &*ptr::from_ref(cf).cast() } };
    let level = CGWindowLevelForKey(CGWindowLevelKey::MainMenuWindowLevelKey);

    let number = |dict: &NSDictionary<NSString, AnyObject>, name: &NSString| {
        dict.objectForKey(name)
            .and_then(|value| value.downcast::<NSNumber>().ok())
            .map(|n| n.doubleValue())
    };
    list.iter()
        .filter(|info| number(info, key(unsafe { kCGWindowLayer })) == Some(f64::from(level)))
        .filter_map(|info| {
            let bounds = info.objectForKey(key(unsafe { kCGWindowBounds }))?;
            let bounds = bounds.downcast::<NSDictionary>().ok()?;
            let bounds: &NSDictionary<NSString, AnyObject> = unsafe { &*ptr::from_ref(&*bounds).cast() };
            let field = |name: &str| number(bounds, &NSString::from_str(name));
            Some(Rect {
                x: field("X")?,
                y: field("Y")?,
                w: field("Width")?,
                h: field("Height")?,
            })
        })
        .collect()
}
