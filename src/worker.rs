//! One thread per app for every AX message to that app.
//!
//! AX calls block until the app answers, so each app gets its own queue: a
//! hung app stalls its own worker and nothing else. The worker is also the
//! only place that remembers where it put each window, so state can send the
//! full desired placement on every change and unchanged windows cost nothing.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use tracing::{debug, warn};

use crate::ax::{self, CFTypeRef, Element, Observer};
use crate::bsp::Rect;
use crate::event::{Event, emit};

// Apps answer AX only once their run loop is up, which can take seconds after
// launch. Past the quick attempts, setup keeps trying slowly, and right away
// when the app activates.
const SETUP_RETRY: Duration = Duration::from_millis(250);
const SETUP_ATTEMPTS: u32 = 20;
const SETUP_SLOW_RETRY: Duration = Duration::from_secs(5);

// New windows often report no subrole and no frame for a few hundred ms.
const READY_RETRY: Duration = Duration::from_millis(100);
const READY_ATTEMPTS: u32 = 10;

const ENHANCED_UI: &str = "AXEnhancedUserInterface";

const APP_NOTIFICATIONS: [&str; 4] = [
    ax::WINDOW_CREATED,
    ax::FOCUSED_WINDOW_CHANGED,
    ax::APPLICATION_HIDDEN,
    ax::APPLICATION_SHOWN,
];

// Moves and resizes reveal mouse drags. Entering and leaving native full
// screen has no notification of its own, but both resize the window.
const WINDOW_NOTIFICATIONS: [&str; 5] = [
    ax::ELEMENT_DESTROYED,
    ax::WINDOW_MINIATURIZED,
    ax::WINDOW_DEMINIATURIZED,
    ax::WINDOW_MOVED,
    ax::WINDOW_RESIZED,
];

const TITLE_BAR_BUTTONS: [&str; 4] = [
    "AXCloseButton",
    "AXMinimizeButton",
    "AXZoomButton",
    "AXFullScreenButton",
];

// Apps round frames, so a window this close to its placement was not dragged.
const DRAG_TOLERANCE: f64 = 2.0;

pub enum Job {
    Track(Element),
    QueryFocus,
    Destroyed {
        wid: u32,
    },
    Minimized {
        wid: u32,
        is_minimized: bool,
    },
    Moved {
        wid: u32,
    },
    Resized {
        wid: u32,
    },
    MouseDown,
    /// Reports windows the mouse moved away from their placement.
    MouseUp,
    /// Tracks windows that were on another Space, and re-reads full-screen
    /// state for known ones.
    Rescan,
    /// Parks parked windows again. macOS pulls them on screen when displays
    /// change.
    Repark,
    SetFrame {
        wid: u32,
        rect: Rect,
    },
    /// Hides a window in `corner`, remembering its frame for `Show`.
    Park {
        wid: u32,
        corner: Corner,
    },
    /// Moves a window from one display to the same spot on another.
    Relocate {
        wid: u32,
        from: Rect,
        to: Rect,
    },
    /// Puts a parked window back. Any other window is left alone.
    Show {
        wid: u32,
    },
    Focus {
        wid: u32,
    },
    /// Answers once every job queued before it is done.
    Flush(Sender<()>),
}

/// A display corner that a parked window hangs off so all but a sliver is
/// off-screen: its left edge at `x`, or its right edge when `is_left`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Corner {
    pub x: f64,
    pub y: f64,
    pub is_left: bool,
}

impl Corner {
    pub fn place(self, frame: Rect) -> Rect {
        let x = if self.is_left { self.x - frame.w } else { self.x };
        Rect { x, y: self.y, ..frame }
    }
}

static WORKERS: LazyLock<Mutex<HashMap<i32, Sender<Job>>>> = LazyLock::new(Default::default);

// Each parked window and where `Show` puts it back, outside the workers so a
// crash on any thread can still reach them.
static PARKED: LazyLock<Mutex<HashMap<u32, (Element, Rect)>>> = LazyLock::new(Default::default);

fn parked() -> MutexGuard<'static, HashMap<u32, (Element, Rect)>> {
    PARKED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Puts every parked window back, for a crash to call.
pub fn show_parked() {
    // The crashing thread may hold the lock, so this gives up rather than
    // hang.
    for _ in 0..50 {
        let parked = match PARKED.try_lock() {
            Ok(parked) => parked,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        for (element, restore) in parked.values() {
            element.set_frame(*restore, None);
        }
        return;
    }
}

pub fn spawn(pid: i32) {
    let Some(app) = Element::application(pid) else {
        warn!(pid, "cannot create AX element");
        return;
    };

    let (tx, rx) = mpsc::channel();
    let worker = Worker {
        pid,
        app,
        observer: None,
        windows: HashMap::new(),
        placed: HashMap::new(),
        landed: HashMap::new(),
        fullscreen: HashSet::new(),
        focused: None,
        is_mouse_down: false,
        dragged: HashSet::new(),
        pending: Vec::new(),
        setup_attempts: 0,
        next_setup: Some(Instant::now()),
    };

    // Registered before the thread starts: its first notifications route
    // through `send`.
    WORKERS.lock().unwrap().insert(pid, tx);

    let spawned = thread::Builder::new()
        .name(format!("ax-{pid}"))
        .spawn(move || worker.run(&rx));
    if let Err(e) = spawned {
        warn!(pid, "cannot spawn worker: {e}");
        stop(pid);
    }
}

/// Dropping the sender ends the worker once its queue drains.
pub fn stop(pid: i32) {
    WORKERS.lock().unwrap().remove(&pid);
}

pub fn send(pid: i32, job: Job) -> bool {
    WORKERS.lock().unwrap().get(&pid).is_some_and(|tx| tx.send(job).is_ok())
}

/// What the worker last did to a window.
#[derive(Clone, Copy)]
enum Placed {
    Frame(Rect),
    Parked { restore: Rect, corner: Corner },
}

enum Op {
    Frame(Rect),
    Park(Corner),
    Show,
}

struct Pending {
    element: Element,
    attempts: u32,
    due: Instant,
}

enum Inspect {
    Ready {
        wid: u32,
        frame: Rect,
        is_minimized: bool,
        is_fullscreen: bool,
        is_dialog: bool,
    },
    NotReady,
    Ignore,
}

struct Worker {
    pid: i32,
    app: Element,
    observer: Option<Observer>,
    windows: HashMap<u32, Element>,
    placed: HashMap<u32, Placed>,
    /// Where windows ended up after a frame was written, which differs from
    /// the frame when an app enforces a minimum size.
    landed: HashMap<u32, Rect>,
    fullscreen: HashSet<u32>,
    focused: Option<u32>,
    is_mouse_down: bool,
    /// Windows moved or resized while the mouse was down.
    dragged: HashSet<u32>,
    pending: Vec<Pending>,
    setup_attempts: u32,
    next_setup: Option<Instant>,
}

impl Worker {
    fn run(mut self, rx: &Receiver<Job>) {
        loop {
            let first = match self.next_deadline() {
                Some(due) => match rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
                    Ok(job) => Some(job),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match rx.recv() {
                    Ok(job) => Some(job),
                    Err(_) => break,
                },
            };

            let jobs: Vec<Job> = first.into_iter().chain(rx.try_iter()).collect();
            self.handle(jobs);
            self.run_due();
        }

        let mut parked = parked();
        for wid in self.windows.keys() {
            parked.remove(wid);
        }
        debug!(pid = self.pid, "worker stopped");
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.pending.iter().map(|p| p.due).chain(self.next_setup).min()
    }

    fn handle(&mut self, jobs: Vec<Job>) {
        // A slow app can fall several placements behind, and only the last
        // one per window matters.
        let mut ops: Vec<(u32, Op)> = Vec::new();
        let mut to_check = HashSet::new();
        let mut is_mouse_up = false;
        let mut flushes = Vec::new();

        for job in jobs {
            match job {
                Job::Track(element) => self.track(element, 0),
                Job::QueryFocus => self.query_focus(),
                Job::Destroyed { wid } => self.forget(wid),
                Job::Minimized { wid, is_minimized } => {
                    if self.windows.contains_key(&wid) {
                        emit(Event::WindowMinimized { wid, is_minimized });
                    }
                    // Focus may have gone to the window before it was restored,
                    // when state still ignored it.
                    if !is_minimized {
                        self.query_focus();
                    }
                }
                Job::Moved { wid } => {
                    if self.is_mouse_down {
                        self.dragged.insert(wid);
                    }
                }
                // A drag sends dozens, and one check per window is enough.
                Job::Resized { wid } => {
                    to_check.insert(wid);
                    if self.is_mouse_down {
                        self.dragged.insert(wid);
                    }
                }
                Job::MouseDown => {
                    self.is_mouse_down = true;
                    self.dragged.clear();
                }
                Job::MouseUp => {
                    self.is_mouse_down = false;
                    is_mouse_up = true;
                }
                Job::Rescan => self.rescan(&mut to_check),
                Job::Repark => self.repark(),
                Job::SetFrame { wid, rect } => queue(&mut ops, wid, Op::Frame(rect)),
                Job::Park { wid, corner } => queue(&mut ops, wid, Op::Park(corner)),
                Job::Show { wid } => queue(&mut ops, wid, Op::Show),
                Job::Focus { wid } => self.focus(wid),
                Job::Relocate { wid, from, to } => self.relocate(wid, from, to),
                Job::Flush(tx) => flushes.push(tx),
            }
        }

        self.apply(ops);
        for wid in to_check {
            self.check_fullscreen(wid);
        }
        if is_mouse_up {
            self.report_dragged();
        }
        for tx in flushes {
            let _ = tx.send(());
        }
    }

    fn run_due(&mut self) {
        let now = Instant::now();

        if self.next_setup.is_some_and(|due| due <= now) {
            self.next_setup = None;
            self.setup();
        }

        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|p| p.due <= now);
        self.pending = later;

        for p in due {
            self.track(p.element, p.attempts);
        }
    }

    fn setup(&mut self) {
        let Some(observer) = Observer::new(self.pid, on_notification) else {
            warn!(pid = self.pid, "cannot create AX observer");
            return;
        };

        for name in APP_NOTIFICATIONS {
            match observer.add(&self.app, name, 0) {
                Ok(()) => {}
                Err(ax::AX_ERROR_CANNOT_COMPLETE) => {
                    self.setup_attempts += 1;
                    let delay = if self.setup_attempts < SETUP_ATTEMPTS {
                        SETUP_RETRY
                    } else {
                        SETUP_SLOW_RETRY
                    };
                    self.next_setup = Some(Instant::now() + delay);
                    return;
                }
                Err(err) => debug!(pid = self.pid, name, err, "notification unsupported"),
            }
        }

        observer.schedule();
        self.observer = Some(observer);

        for element in self.app.elements("AXWindows") {
            self.track(element, 0);
        }
    }

    fn track(&mut self, element: Element, attempts: u32) {
        // Without an observer nothing would report this window's destruction.
        // Setup rescans every window once it succeeds.
        let Some(observer) = &self.observer else {
            return;
        };

        match inspect(&element, &self.app) {
            Inspect::Ready {
                wid,
                frame,
                is_minimized,
                is_fullscreen,
                is_dialog,
            } => {
                if self.windows.contains_key(&wid) {
                    return;
                }

                for name in WINDOW_NOTIFICATIONS {
                    let _ = observer.add(&element, name, wid as usize);
                }

                self.windows.insert(wid, element);
                if is_fullscreen {
                    self.fullscreen.insert(wid);
                }
                emit(Event::WindowReady {
                    pid: self.pid,
                    wid,
                    frame,
                    is_minimized,
                    is_fullscreen,
                    is_dialog,
                });
            }
            Inspect::NotReady if attempts < READY_ATTEMPTS => self.pending.push(Pending {
                element,
                attempts: attempts + 1,
                due: Instant::now() + READY_RETRY,
            }),
            Inspect::NotReady | Inspect::Ignore => {}
        }
    }

    fn query_focus(&mut self) {
        // Activation is a sign of life, so an unfinished setup runs now.
        if self.observer.is_none() {
            self.next_setup = None;
            self.setup();
        }

        let Some(element) = self.app.element("AXFocusedWindow") else {
            return;
        };
        let Some(wid) = element.window_id() else {
            return;
        };

        // Catches windows whose readiness retries ran out.
        if !self.windows.contains_key(&wid) {
            self.track(element, 0);
        }

        // Closing or minimizing a window also moves focus, and the two
        // notifications come in either order. Reporting the close or minimize
        // first lets state tell macOS picking a replacement from the user
        // switching windows.
        if let Some(old) = self.focused.replace(wid)
            && old != wid
            && let Some(element) = self.windows.get(&old)
        {
            if element.is_destroyed() {
                self.forget(old);
            } else if element.bool("AXMinimized") == Some(true) {
                emit(Event::WindowMinimized {
                    wid: old,
                    is_minimized: true,
                });
            }
        }

        emit(Event::Focused { wid });
    }

    fn forget(&mut self, wid: u32) {
        if self.windows.remove(&wid).is_some() {
            parked().remove(&wid);
            self.placed.remove(&wid);
            self.landed.remove(&wid);
            self.fullscreen.remove(&wid);
            emit(Event::WindowGone { wid });
        }
    }

    // The AX window list holds only windows on the current Space, so a full
    // screen window shows up only once its Space is visited.
    fn rescan(&mut self, to_check: &mut HashSet<u32>) {
        for element in self.app.elements("AXWindows") {
            match element.window_id() {
                Some(wid) if self.windows.contains_key(&wid) => {
                    to_check.insert(wid);
                }
                _ => self.track(element, 0),
            }
        }
    }

    // Waits for mouse up, since a drag sends dozens of moves. Windows the app
    // moved itself, without a mouse drag, are never reported.
    fn report_dragged(&mut self) {
        for wid in std::mem::take(&mut self.dragged) {
            // A floating window was never placed, so any drag counts.
            let landed = match self.placed.get(&wid) {
                Some(Placed::Frame(_)) => self.landed.get(&wid).copied(),
                Some(Placed::Parked { .. }) => continue,
                None => None,
            };
            let Some(frame) = self.windows.get(&wid).and_then(Element::frame) else {
                continue;
            };

            let differs = |now: f64, then: f64| (now - then).abs() > DRAG_TOLERANCE;
            let is_moved = landed.is_none_or(|landed| {
                [
                    (frame.x, landed.x),
                    (frame.y, landed.y),
                    (frame.w, landed.w),
                    (frame.h, landed.h),
                ]
                .into_iter()
                .any(|(now, then)| differs(now, then))
            });
            if !is_moved {
                continue;
            }

            // State answers with a placement, which must be written even if it
            // matches the last one.
            self.placed.remove(&wid);
            emit(Event::WindowDragged {
                wid,
                frame,
                landed: landed.unwrap_or(frame),
            });
        }
    }

    fn check_fullscreen(&mut self, wid: u32) {
        let Some(element) = self.windows.get(&wid) else {
            return;
        };

        let is_fullscreen = element.bool("AXFullScreen") == Some(true);
        let was_fullscreen = self.fullscreen.contains(&wid);
        if is_fullscreen == was_fullscreen {
            return;
        }

        if is_fullscreen {
            self.fullscreen.insert(wid);
        } else {
            self.fullscreen.remove(&wid);
        }

        // macOS moved the window itself, so the next placement must be
        // written even if it matches the last one.
        self.placed.remove(&wid);
        parked().remove(&wid);
        emit(Event::WindowFullscreen { wid, is_fullscreen });
    }

    fn repark(&self) {
        for (wid, placed) in &self.placed {
            if let Placed::Parked { restore, corner } = *placed
                && let Some(element) = self.windows.get(wid)
            {
                let parked = corner.place(restore);
                element.set_position(parked.x, parked.y);
            }
        }
    }

    fn relocate(&mut self, wid: u32, from: Rect, to: Rect) {
        // The same spot relative to the display, kept inside it.
        let map = |frame: Rect| {
            let x = to.x + (frame.x - from.x) / from.w * to.w;
            let y = to.y + (frame.y - from.y) / from.h * to.h;
            Rect {
                x: x.min(to.max_x() - frame.w).max(to.x).round(),
                y: y.min(to.max_y() - frame.h).max(to.y).round(),
                ..frame
            }
        };

        // A parked window moves where `Show` puts it back.
        if let Some(Placed::Parked { restore, corner }) = self.placed.get(&wid).copied() {
            let restore = map(restore);
            self.placed.insert(wid, Placed::Parked { restore, corner });
            if let Some(entry) = parked().get_mut(&wid) {
                entry.1 = restore;
            }
            return;
        }

        let Some(element) = self.windows.get(&wid) else {
            return;
        };
        // macOS already moved windows off a display that went away.
        if let Some(frame) = element.frame()
            && !to.contains(frame.center())
        {
            let moved = map(frame);
            element.set_position(moved.x, moved.y);
            self.placed.remove(&wid);
        }
    }

    fn focus(&self, wid: u32) {
        let Some(element) = self.windows.get(&wid) else {
            return;
        };

        self.app.set_bool("AXFrontmost", true);
        element.set_bool("AXMain", true);
        element.perform("AXRaise");
    }

    fn apply(&mut self, ops: Vec<(u32, Op)>) {
        let mut is_enhanced = None;
        for (wid, op) in ops {
            self.apply_one(wid, op, &mut is_enhanced);
        }

        if is_enhanced == Some(true) {
            self.app.set_bool(ENHANCED_UI, true);
        }
    }

    fn apply_one(&mut self, wid: u32, op: Op, is_enhanced: &mut Option<bool>) {
        let Some(element) = self.windows.get(&wid) else {
            return;
        };

        // Most placements change nothing, so no-ops return before any AX call.
        let (target, next) = match (op, self.placed.get(&wid).copied()) {
            (Op::Frame(rect), Some(Placed::Frame(now))) if now == rect => return,
            (Op::Frame(rect), _) => (rect, Placed::Frame(rect)),
            (Op::Show, Some(Placed::Parked { restore, .. })) => (restore, Placed::Frame(restore)),
            (Op::Show, _) => return,
            (Op::Park(corner), Some(Placed::Parked { corner: now, .. })) if now == corner => return,
            (Op::Park(corner), Some(Placed::Parked { restore, .. })) => {
                (corner.place(restore), Placed::Parked { restore, corner })
            }
            // The live frame, not the last one written: floating windows move.
            (Op::Park(corner), _) => {
                let Some(restore) = element.frame() else {
                    return;
                };
                (corner.place(restore), Placed::Parked { restore, corner })
            }
        };

        // Assistive apps turn enhanced UI on, and while it is on, apps animate
        // every frame change and answer slowly. It is read once per batch,
        // on the first real write.
        if is_enhanced.is_none() {
            let is_on = self.app.bool(ENHANCED_UI) == Some(true);
            if is_on {
                self.app.set_bool(ENHANCED_UI, false);
            }
            *is_enhanced = Some(is_on);
        }

        // Live, not cached: the user or macOS may have moved the window since.
        // An app that did not answer keeps its old placement, so the next
        // one tries again.
        if !element.set_frame(target, element.frame()) {
            return;
        }
        let mut landed = element.frame();

        // Right after a move between displays, the app may still fit the size
        // to the display the window left.
        if landed.is_some_and(|l| (l.w, l.h) != (target.w, target.h)) {
            element.set_size(target.w, target.h);
            landed = element.frame();
        }

        self.placed.insert(wid, next);
        match next {
            Placed::Parked { restore, .. } => {
                parked().insert(wid, (element.clone(), restore));
            }
            Placed::Frame(_) => {
                parked().remove(&wid);
                self.landed.insert(wid, landed.unwrap_or(target));
            }
        }
    }
}

// Show adds nothing to a frame queued before it.
fn queue(ops: &mut Vec<(u32, Op)>, wid: u32, op: Op) {
    if matches!(op, Op::Show) && ops.iter().any(|(w, o)| *w == wid && matches!(o, Op::Frame(_))) {
        return;
    }
    ops.retain(|(w, _)| *w != wid);
    ops.push((wid, op));
}

fn inspect(element: &Element, app: &Element) -> Inspect {
    let Some(wid) = element.window_id() else {
        return Inspect::NotReady;
    };

    match element.string("AXRole").as_deref() {
        Some("AXWindow") => {}
        Some(_) => return Inspect::Ignore,
        None => return Inspect::NotReady,
    }

    let is_standard = match element.string("AXSubrole").as_deref() {
        Some("AXStandardWindow") => true,
        None | Some("AXUnknown") => return Inspect::NotReady,
        Some(_) => false,
    };

    // Tooltips, menus, and popovers are windows to AX too, but have no title
    // bar buttons.
    if !is_standard && !TITLE_BAR_BUTTONS.iter().any(|&b| element.element(b).is_some()) {
        return Inspect::Ignore;
    }

    let Some(frame) = element.frame() else {
        return Inspect::NotReady;
    };

    let is_minimized = element.bool("AXMinimized") == Some(true);
    let is_fullscreen = element.bool("AXFullScreen") == Some(true);

    // Minimized windows, full-screen windows, and hidden apps' windows can
    // report a dialog subrole or disabled buttons, so they count as regular
    // windows.
    let is_reliable = !is_minimized && !is_fullscreen && app.bool("AXHidden") != Some(true);
    let is_dialog = is_reliable && (!is_standard || is_small_by_design(element));

    Inspect::Ready {
        wid,
        frame,
        is_minimized,
        is_fullscreen,
        is_dialog,
    }
}

// Modal windows, fixed-size windows, and windows that cannot go full screen,
// such as settings and progress windows, are not meant to be big.
fn is_small_by_design(element: &Element) -> bool {
    let can_go_fullscreen = element
        .element("AXFullScreenButton")
        .is_some_and(|button| button.bool("AXEnabled") == Some(true));

    element.bool("AXModal") == Some(true) || !element.is_settable("AXSize") || !can_go_fullscreen
}

// Runs on the main run loop: forward only, never message the app here. Window
// notifications go through the app's worker so state sees a window's events
// in the order the worker learned them. `refcon` is the window ID for window
// notifications.
unsafe extern "C" fn on_notification(_observer: CFTypeRef, element: CFTypeRef, name: CFTypeRef, refcon: *mut c_void) {
    let Some(pid) = (unsafe { ax::element_pid(element) }) else {
        return;
    };
    let name = unsafe { ax::cfstring(name) };
    // App notifications carry no window, and 0 matches none.
    let wid = u32::try_from(refcon.addr()).unwrap_or(0);

    let job = match name.as_str() {
        ax::WINDOW_CREATED => Job::Track(unsafe { Element::retain(element) }),
        ax::FOCUSED_WINDOW_CHANGED => Job::QueryFocus,
        ax::APPLICATION_HIDDEN => return emit(Event::AppHidden { pid, is_hidden: true }),
        ax::APPLICATION_SHOWN => return emit(Event::AppHidden { pid, is_hidden: false }),
        ax::ELEMENT_DESTROYED => Job::Destroyed { wid },
        ax::WINDOW_MINIATURIZED => Job::Minimized {
            wid,
            is_minimized: true,
        },
        ax::WINDOW_DEMINIATURIZED => Job::Minimized {
            wid,
            is_minimized: false,
        },
        ax::WINDOW_MOVED => Job::Moved { wid },
        ax::WINDOW_RESIZED => Job::Resized { wid },
        _ => return,
    };
    send(pid, job);
}
