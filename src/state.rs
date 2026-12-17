//! All window-manager state, owned by the state thread. Each event changes the
//! model, then `plan` sends every visible window's desired placement to its
//! app's worker, which skips whatever is already true.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use objc2_core_graphics::{CGWindowListCreate, CGWindowListOption};
use tracing::{debug, info, warn};

use crate::bsp::{Dir, Rect, Tree};
use crate::config::{Command, Config, WORKSPACE_COUNT};
use crate::event::{Display, Event, emit};
use crate::runloop;
use crate::worker::{self, Job};

const RESIZE_STEP: f64 = 0.05;

// Outgoing windows park once incoming ones are placed, so the desktop never
// shows between them. A slow app holds the parking back at most this long.
const SWITCH_PARK_DEADLINE: Duration = Duration::from_millis(200);

// How long to wait for workers to put parked windows back before exiting.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

// A window this close to the bottom-right corner was parked by a run of nook
// that crashed.
const STRANDED_MARGIN: f64 = 100.0;

// After the focused window or its app goes away, macOS picks a replacement on
// its own, from any app. Its focus report arrives within this, and must not
// switch workspace.
const REPLACEMENT_GRACE: Duration = Duration::from_secs(1);

#[allow(clippy::struct_excessive_bools, reason = "independent flags, any mix is valid")]
struct Window {
    pid: i32,
    workspace: usize,
    is_floating: bool,
    /// Follows every switch while it floats.
    is_sticky: bool,
    is_minimized: bool,
    is_hidden: bool,
    /// In its own Space, where nook neither places nor parks it.
    is_fullscreen: bool,
}

impl Window {
    fn is_visible(&self) -> bool {
        !self.is_minimized && !self.is_hidden
    }

    fn is_tiled(&self) -> bool {
        self.is_visible() && !self.is_floating && !self.is_fullscreen
    }

    /// A full-screen window has a Space of its own to stay in.
    fn is_sticky(&self) -> bool {
        self.is_sticky && self.is_floating && !self.is_fullscreen
    }
}

struct App {
    bundle_id: String,
    /// New windows start hidden while the app is hidden.
    is_hidden: bool,
}

#[derive(Default)]
struct Workspace {
    tree: Tree,
    focused: Option<u32>,
    zoomed: Option<u32>,
}

pub struct State {
    config: Config,
    display: Option<Display>,
    apps: HashMap<i32, App>,
    windows: HashMap<u32, Window>,
    workspaces: Vec<Workspace>,
    active: usize,
    /// The app in front, the only one whose focus changes can switch
    /// workspace. Set when nook focuses, ahead of macOS saying so.
    frontmost: Option<i32>,
    /// When the focused window or its app last went away.
    focus_lost: Option<Instant>,
    /// Where the mouse was last released, the drop point of a drag.
    mouse_up: (f64, f64),
    /// Set until the incoming windows of a switch are placed. Nothing parks
    /// meanwhile.
    switching_to: Option<usize>,
}

impl State {
    pub fn new(config: Config) -> State {
        State {
            config,
            display: None,
            apps: HashMap::new(),
            windows: HashMap::new(),
            workspaces: (0..WORKSPACE_COUNT).map(|_| Workspace::default()).collect(),
            active: 0,
            frontmost: None,
            focus_lost: None,
            mouse_up: (0.0, 0.0),
            switching_to: None,
        }
    }

    pub fn run(mut self, rx: Receiver<Event>) {
        for event in rx {
            if matches!(event, Event::Command(Command::Quit)) {
                break;
            }
            self.handle(event);
        }

        self.shutdown();
    }

    fn handle(&mut self, event: Event) {
        debug!(?event);
        let switching_to = self.switching_to;

        match event {
            Event::AppLaunched {
                pid,
                bundle_id,
                is_hidden,
            } => self.on_app_launched(pid, bundle_id, is_hidden),
            Event::AppTerminated { pid } => self.on_app_terminated(pid),
            Event::AppActivated { pid } => {
                self.frontmost = Some(pid);
                worker::send(pid, Job::QueryFocus);
                self.reconcile();
            }
            Event::AppHidden { pid, is_hidden } => {
                let had_focus = is_hidden && self.has_focus_here(pid);
                if let Some(app) = self.apps.get_mut(&pid) {
                    app.is_hidden = is_hidden;
                }
                let affected = self.windows_where(|w| w.pid == pid);
                for wid in affected {
                    self.update(wid, |w| w.is_hidden = is_hidden);
                }
                if had_focus {
                    self.refocus();
                }
            }
            Event::WindowReady {
                pid,
                wid,
                frame,
                is_minimized,
                is_fullscreen,
                is_dialog,
            } => self.on_window_ready(pid, wid, frame, is_minimized, is_fullscreen, is_dialog),
            Event::WindowGone { wid } => {
                let was_focused = self.workspaces[self.active].focused == Some(wid);
                self.forget(wid);
                if was_focused {
                    self.refocus();
                }
            }
            Event::WindowMinimized { wid, is_minimized } => self.update(wid, |w| w.is_minimized = is_minimized),
            Event::WindowFullscreen { wid, is_fullscreen } => self.update(wid, |w| w.is_fullscreen = is_fullscreen),
            Event::Focused { wid } => self.on_focused(wid),
            Event::SpaceChanged => {
                for &pid in self.apps.keys() {
                    worker::send(pid, Job::Rescan);
                }
                self.reconcile();
            }
            Event::WindowDragged { wid, frame, is_resize } => self.on_dragged(wid, frame, is_resize),
            Event::MouseDown => {
                for &pid in self.apps.keys() {
                    worker::send(pid, Job::MouseDown);
                }
            }
            Event::MouseUp { x, y } => {
                self.mouse_up = (x, y);
                for &pid in self.apps.keys() {
                    worker::send(pid, Job::MouseUp);
                }
                // A click can close a window without focusing it first.
                self.reconcile();
            }
            Event::Display(display) => self.display = Some(display),
            Event::SwitchReady { target } => {
                if self.switching_to == Some(target) {
                    self.switching_to = None;
                }
            }
            Event::Command(command) => self.on_command(command),
        }

        for (pid, job) in self.plan() {
            worker::send(pid, job);
        }

        // After the placements, so each app's flush queues behind them.
        if self.switching_to != switching_to
            && let Some(target) = self.switching_to
        {
            self.report_when_placed(target);
        }
    }

    fn on_app_launched(&mut self, pid: i32, bundle_id: String, is_hidden: bool) {
        if self.apps.contains_key(&pid) {
            return;
        }

        debug!(pid, bundle_id, "app");
        self.apps.insert(pid, App { bundle_id, is_hidden });
        worker::spawn(pid);
    }

    fn on_app_terminated(&mut self, pid: i32) {
        if self.apps.remove(&pid).is_none() {
            return;
        }

        let had_focus = self.has_focus_here(pid);
        worker::stop(pid);
        for wid in self.windows_where(|w| w.pid == pid) {
            self.forget(wid);
        }
        if had_focus {
            self.refocus();
        }
    }

    fn on_window_ready(
        &mut self,
        pid: i32,
        wid: u32,
        frame: Rect,
        is_minimized: bool,
        is_fullscreen: bool,
        is_dialog: bool,
    ) {
        if self.windows.contains_key(&wid) {
            return;
        }
        let (Some(display), Some(app)) = (self.display, self.apps.get(&pid)) else {
            return;
        };

        // A parked window's center is off-screen, and a window hanging off the
        // top or left edge has its origin off-screen.
        let center = (frame.x + frame.w / 2.0, frame.y + frame.h / 2.0);
        if !display.bounds.contains((frame.x, frame.y)) && !display.bounds.contains(center) {
            debug!(wid, "window is on another display; leaving it alone");
            return;
        }

        let is_stranded =
            frame.x >= display.bounds.max_x() - STRANDED_MARGIN && frame.y >= display.bounds.max_y() - STRANDED_MARGIN;
        let rule = self.config.rule_for(&app.bundle_id);
        let is_floating = is_dialog || rule.is_some_and(|r| r.float || r.sticky);
        let window = Window {
            pid,
            // Parked on another workspace, a stranded floating window would
            // remember the corner as its home, so it ignores its rule.
            workspace: rule
                .and_then(|r| r.workspace)
                .filter(|_| !(is_stranded && is_floating))
                .map_or(self.active, |n| usize::from(n) - 1),
            is_floating,
            is_sticky: rule.is_some_and(|r| r.sticky),
            is_minimized,
            is_hidden: app.is_hidden,
            is_fullscreen,
        };

        let is_tiled = window.is_tiled();
        let workspace = window.workspace;
        self.windows.insert(wid, window);
        if is_tiled {
            self.tile(wid, workspace);
        }

        // `Show` only puts back windows this run parked, and tiled ones get a
        // frame anyway.
        if is_stranded && is_floating {
            let rect = centered(frame, display.visible);
            worker::send(pid, Job::SetFrame { wid, rect });
        }
    }

    fn on_focused(&mut self, wid: u32) {
        let Some(window) = self.windows.get(&wid) else {
            return;
        };
        let (pid, workspace) = (window.pid, window.workspace);
        self.workspaces[workspace].focused = Some(wid);

        // Background apps report focus too, for example when nook moves their
        // windows, and following those would jump between workspaces.
        let is_replacement = self.focus_lost.is_some_and(|t| t.elapsed() < REPLACEMENT_GRACE);
        if workspace == self.active || !window.is_visible() || self.frontmost != Some(pid) || is_replacement {
            return;
        }

        // Cmd-Tab, Cmd-`, or a Dock click reached a window, and its app has
        // nothing on this workspace: follow it there.
        let has_window_here = self
            .windows
            .values()
            .any(|w| w.pid == pid && w.workspace == self.active && w.is_visible());
        if !has_window_here {
            self.switch_to(workspace, false);
        }
    }

    fn on_dragged(&mut self, wid: u32, frame: Rect, is_resize: bool) {
        let Some(display) = self.display else {
            return;
        };
        let area = self.area(display);
        let ws = &mut self.workspaces[self.active];
        if !ws.tree.contains(wid) || ws.zoomed.is_some() {
            return;
        }

        ws.tree
            .drag(wid, frame, is_resize, self.mouse_up, area, self.config.gaps);
    }

    fn on_command(&mut self, command: Command) {
        match command {
            Command::Focus(dir) => self.focus_dir(dir),
            Command::Move(dir) => self.move_dir(dir),
            Command::Resize(dir) => {
                if let Some(wid) = self.focused_tiled() {
                    self.workspaces[self.active].tree.resize(wid, dir, RESIZE_STEP);
                }
            }
            Command::Workspace(n) => self.switch_to(usize::from(n) - 1, true),
            Command::Send(n) => self.send_to(usize::from(n) - 1),
            Command::Float => {
                if let Some(wid) = self.workspaces[self.active].focused {
                    self.update(wid, |w| w.is_floating = !w.is_floating);
                }
            }
            Command::Fullscreen => {
                if let Some(wid) = self.focused_tiled() {
                    let ws = &mut self.workspaces[self.active];
                    ws.zoomed = if ws.zoomed == Some(wid) { None } else { Some(wid) };
                }
            }
            Command::Balance => self.workspaces[self.active].tree.balance(),
            Command::ToggleSplit => {
                if let Some(wid) = self.focused_tiled() {
                    self.workspaces[self.active].tree.toggle_split(wid);
                }
            }
            Command::Reload => self.reload(),
            // `run` stops before quit reaches here.
            Command::Quit => {}
        }
    }

    fn focus_dir(&mut self, dir: Dir) {
        let Some(display) = self.display else {
            return;
        };

        let tree = &self.workspaces[self.active].tree;
        let next = match self.focused_tiled() {
            Some(wid) => tree.neighbor(wid, dir, self.area(display)),
            None => tree.windows().first().copied(),
        };

        if let Some(next) = next {
            self.focus(next);
        }
    }

    fn move_dir(&mut self, dir: Dir) {
        let (Some(display), Some(wid)) = (self.display, self.focused_tiled()) else {
            return;
        };

        let area = self.area(display);
        let tree = &mut self.workspaces[self.active].tree;
        if let Some(other) = tree.neighbor(wid, dir, area) {
            tree.swap(wid, other);
        }
    }

    fn switch_to(&mut self, target: usize, should_focus: bool) {
        if target == self.active || target >= self.workspaces.len() {
            return;
        }

        let sticky_focus = self.workspaces[self.active]
            .focused
            .filter(|wid| self.windows.get(wid).is_some_and(Window::is_sticky));
        for wid in self.windows_where(Window::is_sticky) {
            self.update(wid, |w| w.workspace = target);
        }
        // A focused sticky window comes along, so it keeps focus, unless the
        // switch follows focus to another window.
        if should_focus && sticky_focus.is_some() {
            self.workspaces[target].focused = sticky_focus;
        }

        self.active = target;
        self.switching_to = Some(target);
        if should_focus {
            self.focus_here();
        }

        runloop::show_workspace(target + 1);
        info!("workspace {}", target + 1);
    }

    /// Emits `SwitchReady` once every app with a window on `target` has
    /// placed it, or at the deadline.
    fn report_when_placed(&self, target: usize) {
        let pids = self
            .windows
            .values()
            .filter(|w| w.workspace == target && w.is_visible())
            .map(|w| w.pid)
            .collect();
        // Spawned after this event's placements were sent, so each flush
        // queues behind them.
        thread::spawn(move || {
            flush(pids, SWITCH_PARK_DEADLINE);
            emit(Event::SwitchReady { target });
        });
    }

    fn send_to(&mut self, target: usize) {
        if target == self.active || target >= self.workspaces.len() {
            return;
        }
        let Some(wid) = self.workspaces[self.active].focused else {
            return;
        };
        if self.windows.get(&wid).is_some_and(Window::is_sticky) {
            return;
        }

        self.update(wid, |w| w.workspace = target);
        self.workspaces[target].focused = Some(wid);
        self.focus_here();
    }

    fn reload(&mut self) {
        match Config::load() {
            Ok(config) => {
                runloop::set_binds(config.binds.clone());
                self.config = config;
                info!("config reloaded");
            }
            Err(e) => warn!("config reload failed: {e}"),
        }
    }

    /// Applies `change` to a window and moves it between trees if that changed
    /// whether, or where, it tiles.
    fn update(&mut self, wid: u32, change: impl FnOnce(&mut Window)) {
        let Some(window) = self.windows.get_mut(&wid) else {
            return;
        };

        let before = (window.is_tiled(), window.workspace);
        change(window);
        let after = (window.is_tiled(), window.workspace);
        if before == after {
            return;
        }

        if before.0 {
            self.untile(wid, before.1);
        }
        if before.1 != after.1 && self.workspaces[before.1].focused == Some(wid) {
            self.workspaces[before.1].focused = None;
        }
        if after.0 {
            self.tile(wid, after.1);
        }
    }

    fn forget(&mut self, wid: u32) {
        let Some(window) = self.windows.remove(&wid) else {
            return;
        };

        self.untile(wid, window.workspace);
        let ws = &mut self.workspaces[window.workspace];
        if ws.focused == Some(wid) {
            ws.focused = None;
        }
    }

    fn tile(&mut self, wid: u32, workspace: usize) {
        let Some(display) = self.display else {
            return;
        };

        let area = self.area(display);
        let ws = &mut self.workspaces[workspace];
        ws.tree.insert(wid, ws.focused, area);
    }

    fn untile(&mut self, wid: u32, workspace: usize) {
        let ws = &mut self.workspaces[workspace];
        ws.tree.remove(wid);
        if ws.zoomed == Some(wid) {
            ws.zoomed = None;
        }
    }

    /// Focuses a window on the active workspace. With none, nook's own window
    /// takes focus, so typing reaches no hidden window, and macOS leaves a
    /// full-screen Space for the desktop.
    fn focus_here(&mut self) {
        if let Some(wid) = self.focus_candidate(self.active) {
            self.focus(wid);
            return;
        }

        self.frontmost = None;
        runloop::focus_anchor();
    }

    // After the focused window or its app went away.
    fn refocus(&mut self) {
        self.focus_lost = Some(Instant::now());
        self.focus_here();
    }

    fn has_focus_here(&self, pid: i32) -> bool {
        self.workspaces[self.active]
            .focused
            .and_then(|wid| self.windows.get(&wid))
            .is_some_and(|w| w.pid == pid)
    }

    fn focus(&mut self, wid: u32) {
        let Some(window) = self.windows.get(&wid) else {
            return;
        };

        // Its activation arrives later, and the app in front until then must
        // not pull focus back.
        self.frontmost = Some(window.pid);
        self.workspaces[window.workspace].focused = Some(wid);
        worker::send(window.pid, Job::Focus { wid });
    }

    /// A full-screen window comes first: focusing it is what takes macOS to
    /// its Space, and focusing anything else is what brings macOS back.
    fn focus_candidate(&self, workspace: usize) -> Option<u32> {
        let ws = &self.workspaces[workspace];
        let is_here = |wid: &u32| {
            self.windows
                .get(wid)
                .is_some_and(|w| w.workspace == workspace && w.is_visible())
        };
        let is_fullscreen = |wid: &u32| is_here(wid) && self.windows[wid].is_fullscreen;

        ws.focused
            .filter(is_fullscreen)
            .or_else(|| self.windows.keys().copied().find(is_fullscreen))
            .or_else(|| ws.focused.filter(is_here))
            .or_else(|| ws.tree.windows().first().copied())
            .or_else(|| self.windows.keys().copied().find(is_here))
    }

    fn focused_tiled(&self) -> Option<u32> {
        let ws = &self.workspaces[self.active];
        ws.focused.filter(|wid| ws.tree.contains(*wid))
    }

    /// Every visible window's target: its tile, back on screen if it floats
    /// on the active workspace, or the corner if it belongs elsewhere.
    fn plan(&self) -> Vec<(i32, Job)> {
        let Some(display) = self.display else {
            return Vec::new();
        };

        let area = self.area(display);
        let ws = &self.workspaces[self.active];
        let frames: HashMap<u32, Rect> = ws
            .tree
            .layout(area, self.config.gaps)
            .into_iter()
            .map(|(wid, rect)| (wid, if ws.zoomed == Some(wid) { area } else { rect }))
            .collect();

        // macOS clamps windows moved fully off-screen, so parked windows sit
        // in the bottom-right corner with a sliver showing.
        let (x, y) = (display.bounds.max_x() - 1.0, display.bounds.max_y() - 1.0);
        let may_park = self.switching_to.is_none();

        let mut jobs = Vec::new();
        for (&wid, window) in &self.windows {
            if !window.is_visible() || window.is_fullscreen {
                continue;
            }

            let job = match frames.get(&wid) {
                Some(&rect) => Job::SetFrame { wid, rect },
                None if window.workspace == self.active => Job::Show { wid },
                None if may_park => Job::Park { wid, x, y },
                None => continue,
            };
            jobs.push((window.pid, job));
        }
        jobs
    }

    /// Forgets windows the window server no longer has. Close notifications
    /// get lost, and a lost one would leave an empty tile for good.
    fn reconcile(&self) {
        let Some(list) = CGWindowListCreate(CGWindowListOption::OptionAll, 0) else {
            return;
        };
        let alive: HashSet<u32> = (0..list.count())
            .filter_map(|i| u32::try_from(unsafe { list.value_at_index(i) }.addr()).ok())
            .collect();

        for (&wid, window) in &self.windows {
            if !alive.contains(&wid) {
                worker::send(window.pid, Job::Destroyed { wid });
            }
        }
    }

    fn area(&self, display: Display) -> Rect {
        display.visible.inset(self.config.gaps)
    }

    fn windows_where(&self, pred: impl Fn(&Window) -> bool) -> Vec<u32> {
        self.windows
            .iter()
            .filter(|(_, w)| pred(w))
            .map(|(&wid, _)| wid)
            .collect()
    }

    /// Puts every parked window back, hidden and minimized ones included, so
    /// quitting never strands one in the corner.
    fn shutdown(&self) {
        for (&wid, window) in &self.windows {
            worker::send(window.pid, Job::Show { wid });
        }

        if !flush(self.apps.keys().copied().collect(), SHUTDOWN_GRACE) {
            warn!("some apps did not answer before exit");
        }

        info!("bye");
        std::process::exit(0);
    }
}

fn centered(frame: Rect, area: Rect) -> Rect {
    let (w, h) = (frame.w.min(area.w), frame.h.min(area.h));
    Rect {
        x: (area.x + (area.w - w) / 2.0).round(),
        y: (area.y + (area.h - h) / 2.0).round(),
        w,
        h,
    }
}

/// Queues a flush on each app's worker and blocks until all of them answer.
/// False if the deadline passes first.
fn flush(pids: Vec<i32>, timeout: Duration) -> bool {
    let (tx, rx) = mpsc::channel();
    let count = pids
        .into_iter()
        .filter(|&pid| worker::send(pid, Job::Flush(tx.clone())))
        .count();

    let deadline = Instant::now() + timeout;
    (0..count).all(|_| {
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Rule;

    const SCREEN: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 1000.0,
        h: 600.0,
    };

    // The screen inset by the default 4px gaps.
    const AREA: Rect = Rect {
        x: 4.0,
        y: 4.0,
        w: 992.0,
        h: 592.0,
    };

    #[derive(Debug, PartialEq)]
    enum Place {
        Tile(Rect),
        Show,
        Park,
    }

    fn state() -> State {
        let mut config = Config::defaults();
        config.rules.push(Rule {
            app: "two".into(),
            float: false,
            sticky: false,
            workspace: Some(2),
        });
        config.rules.push(Rule {
            app: "sticky".into(),
            float: false,
            sticky: true,
            workspace: None,
        });

        let mut state = State::new(config);
        state.handle(Event::Display(Display {
            visible: SCREEN,
            bounds: SCREEN,
        }));
        for (pid, bundle_id) in [(1, "one"), (2, "two"), (3, "sticky")] {
            let app = App {
                bundle_id: bundle_id.into(),
                is_hidden: false,
            };
            state.apps.insert(pid, app);
        }
        state
    }

    fn ready(state: &mut State, pid: i32, wid: u32) {
        state.handle(Event::WindowReady {
            pid,
            wid,
            frame: Rect {
                x: 10.0,
                y: 10.0,
                w: 100.0,
                h: 100.0,
            },
            is_minimized: false,
            is_fullscreen: false,
            is_dialog: false,
        });
    }

    fn places(state: &State) -> HashMap<u32, Place> {
        state
            .plan()
            .into_iter()
            .filter_map(|(_, job)| match job {
                Job::SetFrame { wid, rect } => Some((wid, Place::Tile(rect))),
                Job::Show { wid } => Some((wid, Place::Show)),
                Job::Park { wid, .. } => Some((wid, Place::Park)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn tiles_active_and_parks_by_rule() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 2, 20);

        let places = places(&state);
        assert_eq!(places[&10], Place::Tile(AREA));
        assert_eq!(places[&20], Place::Park);
    }

    #[test]
    fn minimized_and_hidden_windows_leave_the_layout() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 1, 11);

        state.handle(Event::WindowMinimized {
            wid: 11,
            is_minimized: true,
        });
        let after_minimize = places(&state);
        assert_eq!(after_minimize[&10], Place::Tile(AREA));
        assert!(!after_minimize.contains_key(&11));

        state.handle(Event::WindowMinimized {
            wid: 11,
            is_minimized: false,
        });
        assert_eq!(places(&state).len(), 2);

        state.handle(Event::AppHidden {
            pid: 1,
            is_hidden: true,
        });
        assert!(places(&state).is_empty());
    }

    #[test]
    fn sticky_windows_float_on_every_workspace() {
        let mut state = state();
        ready(&mut state, 3, 30);
        assert_eq!(places(&state)[&30], Place::Show);

        state.handle(Event::Command(Command::Workspace(2)));
        state.handle(Event::SwitchReady { target: 1 });
        assert_eq!(places(&state)[&30], Place::Show);

        state.handle(Event::Focused { wid: 30 });
        state.handle(Event::Command(Command::Send(3)));
        assert_eq!(places(&state)[&30], Place::Show);

        state.handle(Event::Command(Command::Workspace(1)));
        state.handle(Event::SwitchReady { target: 0 });
        assert_eq!(state.workspaces[0].focused, Some(30));

        // Following Cmd-Tab focuses where it lands, not the sticky window.
        ready(&mut state, 2, 20);
        state.handle(Event::AppActivated { pid: 2 });
        state.handle(Event::Focused { wid: 20 });
        assert_eq!(state.workspaces[1].focused, Some(20));

        // Full screen, it stays in its own Space.
        state.handle(Event::WindowFullscreen {
            wid: 30,
            is_fullscreen: true,
        });
        state.handle(Event::Command(Command::Workspace(1)));
        assert_eq!(state.windows[&30].workspace, 1);

        // Tiled, it stays put like any other.
        state.handle(Event::WindowFullscreen {
            wid: 30,
            is_fullscreen: false,
        });
        state.handle(Event::Command(Command::Workspace(2)));
        state.handle(Event::Focused { wid: 30 });
        state.handle(Event::Command(Command::Float));
        state.handle(Event::Command(Command::Workspace(1)));
        state.handle(Event::SwitchReady { target: 0 });
        assert_eq!(places(&state)[&30], Place::Park);
    }

    #[test]
    fn hiding_the_front_app_does_not_follow_the_app_macos_picks() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 2, 20);
        state.handle(Event::AppActivated { pid: 1 });
        state.handle(Event::Focused { wid: 10 });

        state.handle(Event::AppHidden {
            pid: 1,
            is_hidden: true,
        });
        state.handle(Event::AppActivated { pid: 2 });
        state.handle(Event::Focused { wid: 20 });
        assert_eq!(state.active, 0);
    }

    #[test]
    fn float_and_send() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 1, 11);
        state.handle(Event::Focused { wid: 11 });

        state.handle(Event::Command(Command::Float));
        let floated = places(&state);
        assert_eq!(floated[&10], Place::Tile(AREA));
        assert_eq!(floated[&11], Place::Show);

        state.handle(Event::Command(Command::Send(2)));
        assert_eq!(places(&state)[&11], Place::Park);
        assert_eq!(state.workspaces[0].focused, Some(10));
    }

    #[test]
    fn switch_parks_only_after_incoming_windows_are_placed() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 2, 20);

        state.handle(Event::Command(Command::Workspace(2)));
        let during = places(&state);
        assert_eq!(during[&20], Place::Tile(AREA));
        assert!(!during.contains_key(&10));

        // A ready report from a superseded switch parks nothing.
        state.handle(Event::Command(Command::Workspace(3)));
        state.handle(Event::Command(Command::Workspace(2)));
        state.handle(Event::SwitchReady { target: 2 });
        assert!(!places(&state).contains_key(&10));

        state.handle(Event::SwitchReady { target: 1 });
        assert_eq!(places(&state)[&10], Place::Park);
    }

    #[test]
    fn focus_follows_the_frontmost_app_only_when_it_has_nothing_here() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 2, 20);

        state.handle(Event::AppActivated { pid: 1 });
        state.handle(Event::Focused { wid: 20 });
        assert_eq!(state.active, 0);

        state.handle(Event::AppActivated { pid: 2 });
        state.handle(Event::Focused { wid: 20 });
        assert_eq!(state.active, 1);

        state.handle(Event::Command(Command::Workspace(1)));
        state.handle(Event::AppActivated { pid: 1 });
        ready(&mut state, 1, 11);
        state.handle(Event::Focused { wid: 11 });
        state.handle(Event::Command(Command::Send(2)));
        assert_eq!(state.windows[&11].workspace, 1);

        state.handle(Event::Focused { wid: 11 });
        assert_eq!(state.active, 0);
    }

    #[test]
    fn closing_the_focused_window_focuses_another_here() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 1, 11);
        state.handle(Event::Focused { wid: 11 });

        state.handle(Event::WindowGone { wid: 11 });
        assert_eq!(state.workspaces[0].focused, Some(10));

        // A floating window is better than none.
        state.handle(Event::Command(Command::Float));
        ready(&mut state, 1, 12);
        state.handle(Event::Focused { wid: 12 });
        state.handle(Event::WindowGone { wid: 12 });
        assert_eq!(state.workspaces[0].focused, Some(10));
    }

    #[test]
    fn a_replacement_after_close_does_not_follow_but_cmd_tab_does() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 1, 11);
        state.handle(Event::AppActivated { pid: 1 });
        state.handle(Event::Focused { wid: 11 });
        state.handle(Event::Command(Command::Send(2)));

        state.handle(Event::WindowGone { wid: 10 });
        state.handle(Event::Focused { wid: 11 });
        assert_eq!(state.active, 0);

        // Nothing was left here, so nook took focus. Later, the grace is over.
        state.focus_lost = None;
        state.handle(Event::AppActivated { pid: 1 });
        state.handle(Event::Focused { wid: 11 });
        assert_eq!(state.active, 1);
    }

    #[test]
    fn fullscreen_leaves_the_layout_and_wins_the_switch() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 2, 20);
        ready(&mut state, 2, 21);

        state.handle(Event::WindowFullscreen {
            wid: 21,
            is_fullscreen: true,
        });
        state.handle(Event::Command(Command::Workspace(2)));
        assert_eq!(state.workspaces[1].focused, Some(21));
        let during = places(&state);
        assert_eq!(during[&20], Place::Tile(AREA));
        assert!(!during.contains_key(&21));

        state.handle(Event::WindowFullscreen {
            wid: 21,
            is_fullscreen: false,
        });
        assert!(matches!(places(&state)[&21], Place::Tile(_)));
    }
}
