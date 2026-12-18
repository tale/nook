//! Main thread: the hotkey event tap, app and Space notifications, display
//! changes, and AX observer delivery, which only forward events. Also nook's
//! own UI: the menu bar item, which shows each display's workspace and the
//! Secure Input lock and holds nook's menu, and the invisible anchor window.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{LazyLock, Mutex, RwLock};
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate,
    NSApplicationDidChangeScreenParametersNotification, NSApplicationDidResignActiveNotification,
    NSApplicationTerminateReply, NSBackingStoreType, NSCellImagePosition, NSControlStateValueOff,
    NSControlStateValueOn, NSImage, NSMenu, NSMenuDelegate, NSMenuItem, NSRunningApplication, NSScreen, NSStatusBar,
    NSStatusBarButton, NSStatusItem, NSVariableStatusItemLength, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask, NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidLaunchApplicationNotification,
    NSWorkspaceDidTerminateApplicationNotification,
};
use objc2_core_foundation::{CFMachPort, CFRetained, CFRunLoop, CFString, CGRect, kCFRunLoopCommonModes};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayChangeSummaryFlags, CGDisplayRegisterReconfigurationCallback, CGEvent, CGEventField,
    CGEventFlags, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType,
    CGWindowLevelForKey, CGWindowLevelKey, CGWindowListCopyWindowInfo, CGWindowListOption, kCGWindowBounds,
    kCGWindowLayer,
};
use objc2_foundation::{
    NSArray, NSBundle, NSDictionary, NSNotification, NSNotificationCenter, NSNotificationName, NSNumber, NSObject,
    NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSUserDefaults,
};
use objc2_service_management::{SMAppService, SMAppServiceStatus};
use tracing::{error, info, warn};

use crate::ax::Element;
use crate::bsp::Rect;
use crate::config::{self, Command, Hotkey, MOD_ALT, MOD_CMD, MOD_CTRL, MOD_SHIFT};
use crate::event::{Display, Event, emit};

const KEY_TAB: u16 = 0x30;
const KEY_GRAVE: u16 = 0x32;

static BINDS: LazyLock<RwLock<HashMap<Hotkey, Command>>> = LazyLock::new(Default::default);

// The tap, kept to re-enable it after macOS disables it for a slow callback.
static TAP: AtomicPtr<CFMachPort> = AtomicPtr::new(ptr::null_mut());

const ACCESSIBILITY_SETTINGS: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
const WARNING_SYMBOL: &str = "exclamationmark.triangle";

// Desktop & Dock, which holds Mission Control's and Stage Manager's settings.
const DESKTOP_SETTINGS: &str = "x-apple.systempreferences:com.apple.Desktop-Settings.extension";

const MENU_BAR_DELAY: Duration = Duration::from_secs(1);

// macOS sends no notification when Secure Input or the settings nook
// checks change.
const STATUS_POLL: Duration = Duration::from_secs(1);

static IS_SECURE_INPUT: AtomicBool = AtomicBool::new(false);
static CONFIG_ERROR: Mutex<Option<String>> = Mutex::new(None);

// Marks the menu's problem items, which it rebuilds each time it opens.
const PROBLEM_TAG: isize = 1;

// Each is a defaults domain and key, set when on.
const SPANS_DISPLAYS: (&str, &str) = ("com.apple.spaces", "spans-displays");
const STAGE_MANAGER: (&str, &str) = ("com.apple.WindowManager", "GloballyEnabled");

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> bool;
}

thread_local! {
    // AppKit objects stay on the main thread.
    static STATUS_ITEM: OnceCell<Retained<NSStatusItem>> = const { OnceCell::new() };
    static ANCHOR: OnceCell<Retained<NSWindow>> = const { OnceCell::new() };
    // AppKit holds its delegates weakly.
    static DELEGATE: OnceCell<Retained<Delegate>> = const { OnceCell::new() };
    static TILING_ITEM: OnceCell<Retained<NSMenuItem>> = const { OnceCell::new() };
    static LOGIN_ITEM: OnceCell<Retained<NSMenuItem>> = const { OnceCell::new() };
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and Delegate has no
    // Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "NookDelegate"]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl NSApplicationDelegate for Delegate {
        // Quitting from the menu or at logout goes through nook's own quit,
        // which puts parked windows back and then exits.
        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _sender: &NSApplication) -> NSApplicationTerminateReply {
            emit(Event::Command(Command::Quit));
            NSApplicationTerminateReply::TerminateLater
        }
    }

    // The login item and the settings nook checks can also change in System
    // Settings.
    unsafe impl NSMenuDelegate for Delegate {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            show_problems(self.mtm(), menu, self);

            let state = if is_login_item() {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            };
            LOGIN_ITEM.with(|cell| cell.get().map(|item| item.setState(state)));
        }
    }

    impl Delegate {
        #[unsafe(method(toggleTiling:))]
        fn toggle_tiling(&self, _sender: Option<&AnyObject>) {
            emit(Event::Command(Command::ToggleTiling));
        }

        #[unsafe(method(toggleLoginItem:))]
        fn toggle_login_item(&self, _sender: Option<&AnyObject>) {
            set_login_item(!is_login_item());
        }

        #[unsafe(method(openAccessibilitySettings:))]
        fn open_accessibility_settings(&self, _sender: Option<&AnyObject>) {
            open(&[ACCESSIBILITY_SETTINGS]);
        }

        #[unsafe(method(openDesktopSettings:))]
        fn open_desktop_settings(&self, _sender: Option<&AnyObject>) {
            open(&[DESKTOP_SETTINGS]);
        }

        // In the default text editor, as any app could claim .toml files.
        #[unsafe(method(openConfig:))]
        fn open_config(&self, _sender: Option<&AnyObject>) {
            open(&["-t".as_ref(), config::path().as_os_str()]);
        }
    }
);

pub fn set_binds(binds: HashMap<Hotkey, Command>) {
    *BINDS.write().unwrap() = binds;
}

/// Shows only that nook needs the permission to control windows, until
/// another thread restarts nook once it is granted.
pub fn ask_for_permission(mtm: MainThreadMarker) -> ! {
    let app = accessory_app(mtm);
    let delegate = new_delegate(mtm);

    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = item.button(mtm) {
        let symbol = NSString::from_str(WARNING_SYMBOL);
        let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&symbol, None);
        button.setImage(image.as_deref());
    }

    let menu = NSMenu::new(mtm);
    let reason = menu_item(mtm, "Nook needs the Accessibility permission", None, None);
    reason.setEnabled(false);
    menu.addItem(&reason);
    menu.addItem(&menu_item(
        mtm,
        "Open Accessibility Settings…",
        Some(sel!(openAccessibilitySettings:)),
        Some(&delegate),
    ));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    // Nothing is parked yet, so quitting needs no delegate.
    menu.addItem(&menu_item(mtm, "Quit Nook", Some(sel!(terminate:)), None));
    item.setMenu(Some(&menu));

    STATUS_ITEM.with(|cell| cell.set(item).ok());
    DELEGATE.with(|cell| cell.set(delegate).ok());

    // macOS shows its own prompt only sometimes.
    open(&[ACCESSIBILITY_SETTINGS]);
    app.run();
    std::process::exit(0)
}

fn open<S: AsRef<std::ffi::OsStr>>(args: &[S]) {
    if let Err(e) = std::process::Command::new("open").args(args).status() {
        warn!("cannot run open: {e}");
    }
}

// An accessory app has no Dock icon and never takes focus, but can own a
// menu bar item.
fn accessory_app(mtm: MainThreadMarker) -> Retained<NSApplication> {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app
}

fn new_delegate(mtm: MainThreadMarker) -> Retained<Delegate> {
    unsafe { msg_send![super(Delegate::alloc(mtm).set_ivars(())), init] }
}

pub fn run(mtm: MainThreadMarker) -> ! {
    let app = accessory_app(mtm);
    let delegate = new_delegate(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    add_status_item(mtm, &delegate);
    DELEGATE.with(|cell| cell.set(delegate).ok());
    add_login_item_once();
    add_anchor(mtm);
    std::thread::spawn(watch_status);

    report_displays(mtm);
    install_tap();
    observe_apps();
    announce();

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

/// Sets the menu bar title. Safe from any thread.
pub fn set_title(title: String) {
    update_button(move |button| button.setTitle(&NSString::from_str(&title)));
}

/// Names what the tiling menu item does next. Safe from any thread.
pub fn set_tiling(is_on: bool) {
    on_main(move |_| {
        let title = if is_on { "Disable Tiling" } else { "Enable Tiling" };
        TILING_ITEM.with(|cell| cell.get().map(|item| item.setTitle(&NSString::from_str(title))));
    });
}

fn is_login_item() -> bool {
    let status = unsafe { SMAppService::mainAppService().status() };
    status == SMAppServiceStatus::Enabled
}

fn set_login_item(is_on: bool) -> bool {
    let service = unsafe { SMAppService::mainAppService() };
    let result = if is_on {
        unsafe { service.registerAndReturnError() }
    } else {
        unsafe { service.unregisterAndReturnError() }
    };
    if let Err(e) = &result {
        warn!("cannot change the login item: {}", e.localizedDescription());
    }
    result.is_ok()
}

// Opening nook the first time is asking for it, so it adds itself. From then
// on the menu or System Settings decides. Outside an app, as in development,
// there is no login item to add.
fn add_login_item_once() {
    if NSBundle::mainBundle().bundleIdentifier().is_none() {
        return;
    }

    let defaults = NSUserDefaults::standardUserDefaults();
    let key = NSString::from_str("didAddLoginItem");
    if !defaults.boolForKey(&key) && set_login_item(true) {
        defaults.setBool_forKey(true, &key);
    }
}

/// Shows why the config did not load, or clears it. Safe from any thread.
pub fn set_config_error(error: Option<String>) {
    *CONFIG_ERROR.lock().unwrap() = error;
    on_main(update_icon);
}

// Things nook cannot fix itself, each with what opens where to fix it.
fn problems(mtm: MainThreadMarker) -> Vec<(String, Sel)> {
    let mut problems = Vec::new();
    if let Some(error) = CONFIG_ERROR.lock().unwrap().as_ref() {
        problems.push((format!("Config error: {error}"), sel!(openConfig:)));
    }
    if NSScreen::screens(mtm).count() > 1 && is_setting_on(SPANS_DISPLAYS) {
        let text = "Turn on \u{201c}Displays have separate Spaces\u{201d}, then log out";
        problems.push((text.into(), sel!(openDesktopSettings:)));
    }
    if is_setting_on(STAGE_MANAGER) {
        problems.push(("Turn off Stage Manager".into(), sel!(openDesktopSettings:)));
    }
    problems
}

fn is_setting_on((domain, key): (&str, &str)) -> bool {
    let defaults = NSUserDefaults::initWithSuiteName(NSUserDefaults::alloc(), Some(&NSString::from_str(domain)));
    defaults.is_some_and(|defaults| defaults.boolForKey(&NSString::from_str(key)))
}

fn show_problems(mtm: MainThreadMarker, menu: &NSMenu, delegate: &Delegate) {
    for item in menu.itemArray() {
        if item.tag() == PROBLEM_TAG {
            menu.removeItem(&item);
        }
    }

    let problems = problems(mtm);
    if problems.is_empty() {
        return;
    }
    let warning =
        NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(WARNING_SYMBOL), None);
    for (index, (problem, action)) in problems.iter().enumerate() {
        let item = menu_item(mtm, problem, Some(*action), Some(delegate));
        item.setImage(warning.as_deref());
        item.setTag(PROBLEM_TAG);
        menu.insertItem_atIndex(&item, index.cast_signed());
    }
    let separator = NSMenuItem::separatorItem(mtm);
    separator.setTag(PROBLEM_TAG);
    menu.insertItem_atIndex(&separator, problems.len().cast_signed());
}

// A lock while Secure Input keeps hotkeys from nook, or else a warning while
// the menu has problems to show.
fn update_icon(mtm: MainThreadMarker) {
    let symbol = if IS_SECURE_INPUT.load(Ordering::Relaxed) {
        Some("lock.fill")
    } else if !problems(mtm).is_empty() {
        Some(WARNING_SYMBOL)
    } else {
        None
    };
    let image = symbol.and_then(|symbol| {
        NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(symbol), None)
    });

    STATUS_ITEM.with(|cell| {
        if let Some(button) = cell.get().and_then(|item| item.button(mtm)) {
            button.setImage(image.as_deref());
        }
    });
}

// While any app holds Secure Input, the event tap gets no keys. Nothing works
// around that, so the icon says why hotkeys stopped. It also shows when the
// settings nook checks change.
fn watch_status() {
    let mut last = None;
    loop {
        std::thread::sleep(STATUS_POLL);

        let is_secure_input = unsafe { IsSecureEventInputEnabled() };
        if is_secure_input != IS_SECURE_INPUT.swap(is_secure_input, Ordering::Relaxed) {
            if is_secure_input {
                warn!("Secure Input is on, hotkeys are paused");
            } else {
                info!("Secure Input is off");
            }
        }

        // This thread has no autorelease pool of its own.
        let now = autoreleasepool(|_| (is_setting_on(SPANS_DISPLAYS), is_setting_on(STAGE_MANAGER)));
        let now = (is_secure_input, now);
        if last != Some(now) {
            last = Some(now);
            on_main(update_icon);
        }
    }
}

fn update_button(update: impl Fn(&NSStatusBarButton) + Send + 'static) {
    on_main(move |mtm| {
        STATUS_ITEM.with(|cell| {
            if let Some(button) = cell.get().and_then(|item| item.button(mtm)) {
                update(&button);
            }
        });
    });
}

// AppKit wants the main thread, so the work runs there.
fn on_main(work: impl Fn(MainThreadMarker) + Send + 'static) {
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

fn add_status_item(mtm: MainThreadMarker, delegate: &Delegate) {
    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    if let Some(button) = item.button(mtm) {
        button.setTitle(&NSString::from_str("1"));
        button.setImagePosition(NSCellImagePosition::ImageLeft);
    }

    let menu = NSMenu::new(mtm);
    menu.setDelegate(Some(ProtocolObject::from_ref(delegate)));
    let tiling = menu_item(mtm, "Disable Tiling", Some(sel!(toggleTiling:)), Some(delegate));
    let login = menu_item(mtm, "Start at Login", Some(sel!(toggleLoginItem:)), Some(delegate));
    menu.addItem(&tiling);
    menu.addItem(&login);
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    // To NSApp, through its delegate's quit.
    menu.addItem(&menu_item(mtm, "Quit Nook", Some(sel!(terminate:)), None));
    item.setMenu(Some(&menu));

    TILING_ITEM.with(|cell| cell.set(tiling).ok());
    LOGIN_ITEM.with(|cell| cell.set(login).ok());
    STATUS_ITEM.with(|cell| cell.set(item).ok());
}

fn menu_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Option<Sel>,
    target: Option<&Delegate>,
) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            action,
            &NSString::new(),
        )
    };
    if let Some(target) = target {
        unsafe { item.setTarget(Some(target)) };
    }
    item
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
        error!("cannot create event tap, is Accessibility granted?");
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
        if hotkey.mods & MOD_CMD != 0 && matches!(keycode, KEY_TAB | KEY_GRAVE) {
            emit(Event::Switcher);
        }
        return event.as_ptr();
    };

    // Held down, only resizing keeps going. Anything else would toggle back
    // and forth, or move focus past the window it meant.
    let is_repeat = CGEvent::integer_value_field(Some(cg_event), CGEventField::KeyboardEventAutorepeat) != 0;
    if !is_repeat || matches!(command, Command::Resize(_)) {
        emit(Event::Command(command));
    }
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

/// Reports every running app as if it had just launched, and the one in
/// front. Safe from any thread.
pub fn announce_running_apps() {
    on_main(|_| announce());
}

fn announce() {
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
        // Separate Spaces matter only with more than one display.
        update_icon(mtm);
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
