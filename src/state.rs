//! All window-manager state, owned by the state thread. Each event changes the
//! model, then `plan` sends every visible window's desired placement to its
//! app's worker, which skips whatever is already true.
//!
//! Each display shows one workspace. Every workspace has a home display that
//! it always shows on, so the layout of workspaces across displays stays put.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use objc2_core_graphics::{CGWindowListCreate, CGWindowListOption};
use tracing::{debug, info, warn};

use crate::bsp::{self, Dir, Rect, Tree};
use crate::config::{Command, Config, MAX_WORKSPACES};
use crate::event::{Display, Event, emit};
use crate::runloop;
use crate::worker::{self, Corner, Job};

const RESIZE_STEP: f64 = 0.05;

// Outgoing windows park once incoming ones are placed, so the desktop never
// shows between them. A slow app holds the parking back at most this long.
const SWITCH_PARK_DEADLINE: Duration = Duration::from_millis(200);

// How long to wait for workers to put parked windows back before exiting.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

// A window this close to its display's parking spot was parked by a run of
// nook that crashed.
const STRANDED_MARGIN: f64 = 100.0;

// After nook moves focus or the displays change, reports about other windows
// for this long are stale, or macOS picking a replacement on its own, and
// must not switch workspace.
const FOCUS_SETTLE: Duration = Duration::from_secs(1);

#[allow(clippy::struct_excessive_bools, reason = "independent flags, any mix is valid")]
struct Window {
    pid: i32,
    workspace: usize,
    is_floating: bool,
    /// Follows every switch while it floats.
    has_sticky_rule: bool,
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
        self.has_sticky_rule && self.is_floating && !self.is_fullscreen
    }
}

struct App {
    bundle_id: String,
    /// New windows start hidden while the app is hidden.
    is_hidden: bool,
}

struct Screen {
    display: Display,
    workspace: usize,
}

#[derive(Default)]
struct Workspace {
    tree: Tree,
    focused: Option<u32>,
    zoomed: Option<u32>,
}

pub struct State {
    config: Config,
    /// The main display first, then left to right.
    screens: Vec<Screen>,
    /// Display IDs of workspaces given a home at runtime, until the config
    /// changes. They outlive the display being unplugged, so its workspaces
    /// go back when it returns.
    homes: HashMap<usize, u32>,
    apps: HashMap<i32, App>,
    windows: HashMap<u32, Window>,
    workspaces: Vec<Workspace>,
    active: usize,
    /// The app in front, the only one whose focus changes can switch
    /// workspace. Set when nook focuses, ahead of macOS saying so.
    frontmost: Option<i32>,
    /// The window nook last focused, none for its anchor or a display
    /// change, and when.
    last_focus: Option<(Option<u32>, Instant)>,
    /// Where the mouse was last released, the drop point of a drag.
    mouse_up: (f64, f64),
    /// Set until the incoming windows of a switch are placed. Nothing parks
    /// meanwhile.
    switching_to: Option<usize>,
    /// What the menu bar shows.
    title: String,
    /// Off, nook manages no window and drops every event but a few.
    is_tiling: bool,
    /// Each window's workspace and whether it floated, from when tiling went
    /// off, so turning it on puts them back.
    remembered: HashMap<u32, (usize, bool)>,
}

impl State {
    pub fn new(config: Config) -> State {
        State {
            config,
            screens: Vec::new(),
            homes: HashMap::new(),
            apps: HashMap::new(),
            windows: HashMap::new(),
            workspaces: (0..MAX_WORKSPACES).map(|_| Workspace::default()).collect(),
            active: 0,
            frontmost: None,
            last_focus: None,
            mouse_up: (0.0, 0.0),
            switching_to: None,
            title: String::new(),
            is_tiling: true,
            remembered: HashMap::new(),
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
        if !self.is_tiling {
            self.handle_off(event);
            return;
        }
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
            Event::AppHidden { pid, is_hidden } => self.on_app_hidden(pid, is_hidden),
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
                    self.focus_here();
                }
            }
            Event::WindowMinimized { wid, is_minimized } => {
                let was_focused = self.workspaces[self.active].focused == Some(wid);
                self.update(wid, |w| w.is_minimized = is_minimized);
                if is_minimized && was_focused {
                    self.focus_here();
                }
            }
            Event::WindowFullscreen { wid, is_fullscreen } => {
                self.update(wid, |w| w.is_fullscreen = is_fullscreen);
                // Back on the desktop, it must not be left parked.
                if !is_fullscreen && self.windows.get(&wid).is_some_and(|w| w.workspace == self.active) {
                    self.show(self.active);
                }
            }
            Event::Focused { wid } => self.on_focused(wid),
            Event::SpaceChanged => {
                for &pid in self.apps.keys() {
                    worker::send(pid, Job::Rescan);
                }
                self.reconcile();
                self.follow_space();
            }
            Event::WindowDragged { wid, frame, landed } => self.on_dragged(wid, frame, landed),
            // Focus reports after these are the user's choice, not nook's own
            // focus change settling.
            Event::Switcher => self.last_focus = None,
            Event::MouseDown => {
                self.last_focus = None;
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
            Event::Displays(displays) => self.on_display_report(displays),
            Event::SwitchReady { target } => {
                if self.switching_to == Some(target) {
                    self.switching_to = None;
                }
            }
            Event::ConfigChanged => self.reload(),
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

        let title = self.title();
        if title != self.title {
            runloop::set_title(title.clone());
            self.title = title;
        }
    }

    fn on_display_report(&mut self, displays: Vec<Display>) {
        // macOS repeats a report many times while it rearranges displays.
        let is_same = displays.len() == self.screens.len()
            && displays.first().map(|d| d.id) == self.screens.first().map(|s| s.display.id)
            && displays.iter().all(|d| self.screens.iter().any(|s| s.display == *d));
        if is_same {
            return;
        }

        // macOS shuffles focus while it rearranges displays, but the first
        // report is nook starting, which should follow focus.
        if !self.screens.is_empty() {
            self.last_focus = Some((None, Instant::now()));
        }
        let before = self.home_displays();
        self.assign_screens(displays);
        self.relocate_floating(&before);
        for &pid in self.apps.keys() {
            worker::send(pid, Job::Repark);
        }
    }

    fn home_displays(&self) -> Vec<Option<Display>> {
        (0..self.workspaces.len())
            .map(|ws| self.screens.get(self.home(ws)).map(|s| s.display))
            .collect()
    }

    /// Floating windows go along when their workspace's home display changes,
    /// keeping their spot relative to the display. Sticky ones stay where
    /// they are, since they belong to no display.
    fn relocate_floating(&self, before: &[Option<Display>]) {
        let after = self.home_displays();
        for (&wid, window) in &self.windows {
            if !window.is_floating || window.is_sticky() || window.is_fullscreen || !window.is_visible() {
                continue;
            }
            let (Some(from), Some(to)) = (before[window.workspace], after[window.workspace]) else {
                continue;
            };
            if from.id != to.id {
                let job = Job::Relocate {
                    wid,
                    from: from.visible,
                    to: to.visible,
                };
                worker::send(window.pid, job);
            }
        }
    }

    /// Each display's workspace, left to right as the displays sit, with the
    /// focused one in brackets. A focused workspace off in a full-screen Space
    /// stands in for the one its display shows.
    // Turning tiling on starts from scratch, as at launch, so nothing needs
    // tracking meanwhile but displays and the config.
    fn handle_off(&mut self, event: Event) {
        match event {
            Event::Displays(displays) => self.on_display_report(displays),
            Event::ConfigChanged => self.reload(),
            Event::Command(Command::ToggleTiling) => {
                self.is_tiling = true;
                self.apply_binds();
                runloop::set_tiling(true);
                runloop::announce_running_apps();
                info!("tiling on");
            }
            _ => {}
        }
    }

    fn tiling_off(&mut self) {
        self.remembered = self
            .windows
            .iter()
            .map(|(&wid, w)| (wid, (w.workspace, w.is_floating)))
            .collect();
        self.release();
        for &pid in self.apps.keys() {
            worker::stop(pid);
        }
        self.apps.clear();
        self.windows.clear();
        for workspace in &mut self.workspaces {
            *workspace = Workspace::default();
        }
        self.frontmost = None;
        self.last_focus = None;
        self.switching_to = None;

        self.is_tiling = false;
        self.apply_binds();
        runloop::set_tiling(false);
        info!("tiling off");
    }

    // Off, only the hotkeys that turn tiling back on stay taken.
    fn apply_binds(&self) {
        let binds = self
            .config
            .binds
            .iter()
            .filter(|&(_, &command)| self.is_tiling || command == Command::ToggleTiling)
            .map(|(&hotkey, &command)| (hotkey, command))
            .collect();
        runloop::set_binds(binds);
    }

    fn title(&self) -> String {
        if !self.is_tiling {
            return "off".to_string();
        }
        if self.screens.len() < 2 {
            return (self.active + 1).to_string();
        }

        let is_shown = self.screens.iter().any(|s| s.workspace == self.active);
        let home = self.home(self.active);
        let mut screens: Vec<(usize, &Screen)> = self.screens.iter().enumerate().collect();
        screens.sort_by(|(_, a), (_, b)| a.display.bounds.x.total_cmp(&b.display.bounds.x));

        let labels: Vec<String> = screens
            .into_iter()
            .map(|(index, screen)| {
                let workspace = if !is_shown && index == home {
                    self.active
                } else {
                    screen.workspace
                };
                if workspace == self.active {
                    format!("[{}]", workspace + 1)
                } else {
                    (workspace + 1).to_string()
                }
            })
            .collect();
        labels.join("  ")
    }

    fn assign_screens(&mut self, mut displays: Vec<Display>) {
        // Left to right after the main one, so `secondary` is the leftmost.
        if let Some(others) = displays.get_mut(1..) {
            others.sort_by(|a, b| a.bounds.x.total_cmp(&b.bounds.x));
        }
        let before: HashMap<u32, usize> = self.screens.iter().map(|s| (s.display.id, s.workspace)).collect();
        self.screens = displays
            .into_iter()
            .map(|display| Screen { display, workspace: 0 })
            .collect();

        // The focused workspace stays in view, unless it is off in a
        // full-screen Space, and every other display keeps what it showed if
        // it still lives there.
        let keeps_active = before.is_empty() || before.values().any(|&ws| ws == self.active);
        let mut taken = Vec::new();
        for screen in 0..self.screens.len() {
            let previous = before.get(&self.screens[screen].display.id).copied();
            let workspace = [keeps_active.then_some(self.active), previous]
                .into_iter()
                .flatten()
                .find(|&ws| ws < self.count() && self.home(ws) == screen && !taken.contains(&ws))
                .unwrap_or_else(|| self.pick(screen, &taken));
            self.screens[screen].workspace = workspace;
            taken.push(workspace);
        }

        if keeps_active
            && !taken.contains(&self.active)
            && let Some(screen) = self.screens.first()
        {
            self.set_active(screen.workspace);
        }

        let layout: Vec<(u32, usize)> = self.screens.iter().map(|s| (s.display.id, s.workspace + 1)).collect();
        info!(?layout, "displays");
    }

    /// A workspace for `screen` to show: one that lives there, or else the
    /// last free one, empty and from main if possible, which then lives
    /// there.
    fn pick(&mut self, screen: usize, taken: &[usize]) -> usize {
        let free: Vec<usize> = (0..self.count()).filter(|ws| !taken.contains(ws)).collect();
        if let Some(&ws) = free.iter().find(|&&ws| self.home(ws) == screen) {
            return ws;
        }

        let is_empty = |ws: usize| !self.windows.values().any(|w| w.workspace == ws);
        let Some(&ws) = free
            .iter()
            .rev()
            .find(|&&ws| is_empty(ws) && self.home(ws) == 0)
            .or(free.last())
        else {
            return self.active;
        };
        self.homes.insert(ws, self.screens[screen].display.id);
        ws
    }

    /// The screen a workspace shows on: where it was moved, else where config
    /// puts it, else the main one, also while its own is unplugged.
    fn home(&self, workspace: usize) -> usize {
        let moved = self
            .homes
            .get(&workspace)
            .and_then(|&id| self.screens.iter().position(|s| s.display.id == id));
        let is_secondary =
            self.screens.len() > 1 && self.config.secondary.iter().any(|&n| usize::from(n) == workspace + 1);
        moved.unwrap_or(usize::from(is_secondary))
    }

    fn shown_on(&self, workspace: usize) -> Option<usize> {
        self.screens.iter().position(|s| s.workspace == workspace)
    }

    fn area_of(&self, workspace: usize) -> Option<Rect> {
        let screen = self.screens.get(self.home(workspace))?;
        Some(screen.display.visible.inset(self.config.gaps))
    }

    /// The screen under a window's top-left, top-right, or center. A window
    /// parked off a right corner has only its top-left on screen, one off a
    /// left corner only its top-right, and one hanging off the top or left
    /// edge maybe only its center.
    fn screen_at(&self, frame: Rect) -> Option<usize> {
        [(frame.x, frame.y), (frame.max_x() - 1.0, frame.y), frame.center()]
            .into_iter()
            .find_map(|point| self.screens.iter().position(|s| s.display.bounds.contains(point)))
    }

    /// Where `screen` parks windows: the corner that leaves the least of a
    /// parked window over other displays, bottom ones first. A window hangs
    /// down from the top corners, along the side.
    fn corner(&self, screen: usize) -> Corner {
        let bounds = self.screens[screen].display.bounds;
        // As big as any window is likely to be.
        let size = self
            .screens
            .iter()
            .map(|s| s.display.bounds.w.max(s.display.bounds.h))
            .fold(0.0, f64::max);
        let window = Rect {
            x: 0.0,
            y: 0.0,
            w: size,
            h: size,
        };

        let corners = [bounds.max_y() - 1.0, bounds.y].into_iter().flat_map(|y| {
            [
                Corner {
                    x: bounds.max_x() - 1.0,
                    y,
                    is_left: false,
                },
                Corner {
                    x: bounds.x + 1.0,
                    y,
                    is_left: true,
                },
            ]
        });
        let covered = |corner: &Corner| {
            let parked = corner.place(window);
            self.screens
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != screen)
                .map(|(_, s)| s.display.bounds.overlap_area(parked))
                .sum::<f64>()
        };
        corners
            .min_by(|a, b| covered(a).total_cmp(&covered(b)))
            .expect("four corners")
    }

    /// Sticky windows come along, so they are always on the active workspace.
    fn set_active(&mut self, workspace: usize) {
        if workspace == self.active {
            return;
        }
        for wid in self.windows_where(Window::is_sticky) {
            self.update(wid, |w| w.workspace = workspace);
        }
        self.active = workspace;
        info!("workspace {}", workspace + 1);
    }

    fn on_app_launched(&mut self, pid: i32, bundle_id: String, is_hidden: bool) {
        if self.apps.contains_key(&pid) {
            return;
        }

        debug!(pid, bundle_id, "app");
        self.apps.insert(pid, App { bundle_id, is_hidden });
        worker::spawn(pid);
    }

    fn on_app_hidden(&mut self, pid: i32, is_hidden: bool) {
        let had_focus = is_hidden && self.has_focus_here(pid);
        if let Some(app) = self.apps.get_mut(&pid) {
            app.is_hidden = is_hidden;
        }
        for wid in self.windows_where(|w| w.pid == pid) {
            self.update(wid, |w| w.is_hidden = is_hidden);
        }

        if had_focus {
            self.focus_here();
        }
        // Focus may have gone to a window before it was shown, when state
        // still ignored it.
        if !is_hidden {
            worker::send(pid, Job::QueryFocus);
        }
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
            self.focus_here();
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
        let Some(app) = self.apps.get(&pid) else {
            return;
        };
        let Some(screen) = self
            .screen_at(frame)
            .or_else(|| self.shown_on(self.active))
            .or_else(|| (!self.screens.is_empty()).then_some(0))
        else {
            return;
        };

        let parked = self.corner(screen).place(frame);
        let is_stranded = (frame.x - parked.x).abs() < STRANDED_MARGIN && (frame.y - parked.y).abs() < STRANDED_MARGIN;
        let rule = self.config.rule_for(&app.bundle_id);
        let has_sticky_rule = rule.is_some_and(|r| r.sticky);
        let (workspace, is_floating) = self.remembered.remove(&wid).unwrap_or_else(|| {
            let is_floating = is_dialog || rule.is_some_and(|r| r.float || r.sticky);
            // Parked on another workspace, a stranded floating window would
            // remember the corner as its home, so it ignores its rule.
            let workspace = rule
                .and_then(|r| r.workspace)
                .filter(|_| !(is_stranded && is_floating))
                .map_or(self.screens[screen].workspace, |n| usize::from(n) - 1);
            (workspace, is_floating)
        });
        let window = Window {
            pid,
            // Sticky windows are always on the active workspace.
            workspace: if has_sticky_rule { self.active } else { workspace },
            is_floating,
            has_sticky_rule,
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
            let rect = centered(frame, self.screens[screen].display.visible);
            worker::send(pid, Job::SetFrame { wid, rect });
        }
    }

    fn on_focused(&mut self, wid: u32) {
        let Some(window) = self.windows.get(&wid) else {
            return;
        };
        let (pid, workspace) = (window.pid, window.workspace);

        // Only the front app's own focus changes count. Background apps report
        // focus too, for example when nook moves their windows, and so do apps
        // right after nook moves focus, about other workspaces.
        let is_settling = self
            .last_focus
            .is_some_and(|(target, at)| target != Some(wid) && at.elapsed() < FOCUS_SETTLE);
        if self.frontmost != Some(pid) || (is_settling && workspace != self.active) {
            return;
        }

        self.workspaces[workspace].focused = Some(wid);
        if workspace == self.active || !window.is_visible() {
            return;
        }

        // Cmd-Tab, Cmd-`, a click, or Mission Control reached a window on
        // another workspace: follow it there. A full-screen one is in its own
        // Space, so the desktop stays as it is.
        if window.is_fullscreen {
            self.set_active(workspace);
        } else {
            self.switch_to(workspace, false);
        }
    }

    /// After a Space change, the workspace in view is active: a full-screen
    /// window's, or else the one the desktop shows.
    fn follow_space(&mut self) {
        let on_screen = window_ids(CGWindowListOption::OptionOnScreenOnly);
        // Each display can be in a full-screen Space, and the front app's is
        // where focus is. Another app's swiped into gets activated, which
        // reports its focus.
        let fullscreen = self
            .windows
            .iter()
            .find(|&(wid, w)| w.is_fullscreen && self.frontmost == Some(w.pid) && on_screen.contains(wid))
            .map(|(_, w)| w.workspace);
        if let Some(workspace) = fullscreen {
            self.set_active(workspace);
            return;
        }

        if self.shown_on(self.active).is_none()
            && let Some(screen) = self.screens.get(self.home(self.active))
        {
            self.set_active(screen.workspace);
        }
    }

    fn on_dragged(&mut self, wid: u32, frame: Rect, landed: Rect) {
        let Some(window) = self.windows.get(&wid) else {
            return;
        };
        let from = window.workspace;

        // A floating window belongs to the workspace of the display it is on.
        if window.is_floating {
            if let Some(screen) = self.screen_at(frame)
                && !window.is_sticky()
            {
                let target = self.screens[screen].workspace;
                self.update(wid, |w| w.workspace = target);
            }
            return;
        }

        let ws = &self.workspaces[from];
        if !ws.tree.contains(wid) || ws.zoomed.is_some() {
            return;
        }

        let point = self.mouse_up;
        let dropped_on = self
            .screens
            .iter()
            .find(|s| s.display.bounds.contains(point))
            .map(|s| s.workspace);
        if frame.has_size_of(landed)
            && let Some(target) = dropped_on
            && target != from
        {
            self.move_to_display(wid, target, point);
            return;
        }

        let Some(area) = self.area_of(from) else {
            return;
        };
        let gaps = self.config.gaps;
        self.workspaces[from].tree.drag(wid, frame, landed, point, area, gaps);
    }

    /// Moves a tiled window to the workspace another display shows, next to
    /// the window at `point`.
    fn move_to_display(&mut self, wid: u32, target: usize, point: (f64, f64)) {
        if let Some(area) = self.area_of(target) {
            let ws = &mut self.workspaces[target];
            let under = ws.tree.layout(area, 0.0).into_iter().find(|(_, r)| r.contains(point));
            if let Some((near, _)) = under {
                ws.focused = Some(near);
            }
        }

        self.update(wid, |w| w.workspace = target);
        self.set_active(target);
        self.focus(wid);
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
            Command::MoveWorkspaceToDisplay => self.move_workspace_to_next_display(),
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
            Command::ToggleTiling => self.tiling_off(),
            // `run` stops before quit reaches here.
            Command::Quit => {}
        }
    }

    fn focus_dir(&mut self, dir: Dir) {
        let Some(area) = self.area_of(self.active) else {
            return;
        };

        let tree = &self.workspaces[self.active].tree;
        let next = match self.focused_tiled() {
            Some(wid) => tree.neighbor(wid, dir, area),
            None => tree.windows().first().copied(),
        };
        if let Some(next) = next {
            self.focus(next);
            return;
        }

        // Past the edge of the display, focus goes to the next one.
        if let Some(screen) = self.screen_toward(dir) {
            self.set_active(self.screens[screen].workspace);
            self.focus_here();
        }
    }

    fn move_dir(&mut self, dir: Dir) {
        let (Some(area), Some(wid)) = (self.area_of(self.active), self.focused_tiled()) else {
            return;
        };

        let tree = &mut self.workspaces[self.active].tree;
        if let Some(other) = tree.neighbor(wid, dir, area) {
            tree.swap(wid, other);
            return;
        }

        if let Some(screen) = self.screen_toward(dir) {
            let target = self.screens[screen].workspace;
            self.update(wid, |w| w.workspace = target);
            self.set_active(target);
            self.focus(wid);
        }
    }

    fn screen_toward(&self, dir: Dir) -> Option<usize> {
        let from = self.shown_on(self.active)?;
        let others = self
            .screens
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != from)
            .map(|(i, s)| (i, s.display.bounds));
        bsp::nearest(self.screens[from].display.bounds, dir, others)
    }

    /// Gives the focused workspace the next display as its home. The display
    /// it leaves shows another workspace that lives there.
    fn move_workspace_to_next_display(&mut self) {
        let Some(from) = self.shown_on(self.active) else {
            return;
        };
        let to = (from + 1) % self.screens.len();
        if to == from {
            return;
        }

        // Floating windows keep their spot relative to the display.
        let relocate = |wid| Job::Relocate {
            wid,
            from: self.screens[from].display.visible,
            to: self.screens[to].display.visible,
        };
        let is_moving = |w: &Window| w.workspace == self.active && w.is_floating && w.is_visible() && !w.is_sticky();
        for wid in self.windows_where(is_moving) {
            worker::send(self.windows[&wid].pid, relocate(wid));
        }

        self.homes.insert(self.active, self.screens[to].display.id);
        self.screens[to].workspace = self.active;
        let taken: Vec<usize> = self.screens.iter().map(|s| s.workspace).collect();
        self.screens[from].workspace = self.pick(from, &taken);
        self.switching_to = Some(self.active);
    }

    fn switch_to(&mut self, target: usize, should_focus: bool) {
        if target == self.active || target >= self.count() || self.screens.is_empty() {
            return;
        }

        let sticky_focus = self.workspaces[self.active]
            .focused
            .filter(|wid| self.windows.get(wid).is_some_and(Window::is_sticky));

        // Focusing a full-screen window takes macOS to its Space, so the
        // desktop keeps what it shows for swiping back to.
        let is_fullscreen_focus = self
            .focus_candidate(target, true)
            .is_some_and(|wid| self.windows[&wid].is_fullscreen);
        if !(should_focus && is_fullscreen_focus) {
            self.show(target);
        }

        self.set_active(target);
        if should_focus {
            // A focused sticky window came along, so it keeps focus.
            if sticky_focus.is_some() {
                self.workspaces[target].focused = sticky_focus;
            }
            self.focus_on_active(true);
        }
    }

    /// Shows a workspace on its home display, hiding whatever that one
    /// showed.
    fn show(&mut self, workspace: usize) {
        let screen = self.home(workspace);
        if let Some(s) = self.screens.get_mut(screen)
            && s.workspace != workspace
        {
            s.workspace = workspace;
            self.switching_to = Some(workspace);
        }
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
        if target == self.active || target >= self.count() {
            return;
        }
        let Some(wid) = self.workspaces[self.active].focused else {
            return;
        };
        let Some(window) = self.windows.get(&wid) else {
            return;
        };
        if window.is_sticky() {
            return;
        }

        // A floating window keeps its spot relative to the display.
        if window.is_floating
            && let (Some(from), Some(to)) = (self.shown_on(self.active), self.shown_on(target))
            && from != to
        {
            let job = Job::Relocate {
                wid,
                from: self.screens[from].display.visible,
                to: self.screens[to].display.visible,
            };
            worker::send(window.pid, job);
        }

        self.update(wid, |w| w.workspace = target);
        self.workspaces[target].focused = Some(wid);
        self.focus_here();
    }

    fn reload(&mut self) {
        match Config::load() {
            Ok(config) => {
                self.set_config(config);
                self.apply_binds();
                runloop::set_config_error(None);
                info!("config reloaded");
            }
            Err(e) => {
                warn!("config reload failed: {e}");
                runloop::set_config_error(Some(e));
            }
        }
    }

    /// Workspaces past a lower count go away, and their windows move to the
    /// last one left. Homes given at runtime are dropped.
    fn set_config(&mut self, config: Config) {
        let last = usize::from(config.workspaces) - 1;
        if self.active > last {
            self.switch_to(last, true);
        }
        for wid in self.windows_where(|w| w.workspace > last) {
            self.update(wid, |w| w.workspace = last);
        }
        for (workspace, _) in self.remembered.values_mut() {
            *workspace = (*workspace).min(last);
        }

        let before = self.home_displays();
        self.config = config;
        // The config's display homes start over, as at launch.
        self.homes.clear();
        let displays = self.screens.iter().map(|s| s.display).collect();
        self.assign_screens(displays);
        self.relocate_floating(&before);
    }

    fn count(&self) -> usize {
        usize::from(self.config.workspaces)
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
        let Some(area) = self.area_of(workspace) else {
            return;
        };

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
        self.focus_on_active(false);
    }

    /// Like `focus_here`, but a full-screen window comes first, which takes
    /// macOS to its Space.
    fn focus_on_active(&mut self, prefers_fullscreen: bool) {
        if let Some(wid) = self.focus_candidate(self.active, prefers_fullscreen) {
            self.focus(wid);
            return;
        }

        self.frontmost = None;
        self.last_focus = Some((None, Instant::now()));
        runloop::focus_anchor();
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
        let (pid, workspace) = (window.pid, window.workspace);

        // From a full-screen Space, the workspace may not be on its display
        // yet, and focus would land in a parked window.
        if !window.is_fullscreen && !window.is_sticky() {
            self.show(workspace);
        }

        // Its activation arrives later, and the app in front until then must
        // not pull focus back.
        self.frontmost = Some(pid);
        self.last_focus = Some((Some(wid), Instant::now()));
        self.workspaces[workspace].focused = Some(wid);
        worker::send(pid, Job::Focus { wid });
    }

    /// Focusing a full-screen window is what takes macOS to its Space, and
    /// focusing anything else is what brings macOS back. So one is picked
    /// first only if preferred, and otherwise only the remembered focus can
    /// be one.
    fn focus_candidate(&self, workspace: usize, prefers_fullscreen: bool) -> Option<u32> {
        let ws = &self.workspaces[workspace];
        let is_here = |wid: &u32| {
            self.windows
                .get(wid)
                .is_some_and(|w| w.workspace == workspace && w.is_visible())
        };
        let is_fullscreen = |wid: &u32| is_here(wid) && self.windows[wid].is_fullscreen;
        let is_desktop = |wid: &u32| is_here(wid) && !self.windows[wid].is_fullscreen;

        let fullscreen = prefers_fullscreen
            .then(|| {
                ws.focused
                    .filter(is_fullscreen)
                    .or_else(|| self.windows.keys().copied().find(is_fullscreen))
            })
            .flatten();
        fullscreen
            .or_else(|| ws.focused.filter(is_here))
            .or_else(|| ws.tree.windows().first().copied())
            .or_else(|| self.windows.keys().copied().find(is_desktop))
    }

    fn focused_tiled(&self) -> Option<u32> {
        let ws = &self.workspaces[self.active];
        ws.focused.filter(|wid| ws.tree.contains(*wid))
    }

    /// Every visible window's target: its tile, back on screen if it floats
    /// on a workspace a display shows, or its home display's corner
    /// otherwise.
    fn plan(&self) -> Vec<(i32, Job)> {
        let mut frames = HashMap::new();
        for screen in &self.screens {
            let area = screen.display.visible.inset(self.config.gaps);
            let ws = &self.workspaces[screen.workspace];
            for (wid, rect) in ws.tree.layout(area, self.config.gaps) {
                frames.insert(wid, if ws.zoomed == Some(wid) { area } else { rect });
            }
        }

        // macOS clamps windows moved fully off-screen, so parked windows hang
        // off a corner of their home display with a sliver showing.
        let corners: Vec<Corner> = (0..self.screens.len()).map(|s| self.corner(s)).collect();
        let may_park = self.switching_to.is_none();

        let mut jobs = Vec::new();
        for (&wid, window) in &self.windows {
            if !window.is_visible() || window.is_fullscreen {
                continue;
            }

            let job = match frames.get(&wid) {
                Some(&rect) => Job::SetFrame { wid, rect },
                None if window.is_sticky() || self.shown_on(window.workspace).is_some() => Job::Show { wid },
                None if may_park && let Some(&corner) = corners.get(self.home(window.workspace)) => {
                    Job::Park { wid, corner }
                }
                None => continue,
            };
            jobs.push((window.pid, job));
        }
        jobs
    }

    /// Forgets windows the window server no longer has. Close notifications
    /// get lost, and a lost one would leave an empty tile for good.
    fn reconcile(&self) {
        let alive = window_ids(CGWindowListOption::OptionAll);
        if alive.is_empty() {
            return;
        }

        for (&wid, window) in &self.windows {
            if !alive.contains(&wid) {
                worker::send(window.pid, Job::Destroyed { wid });
            }
        }
    }

    fn windows_where(&self, pred: impl Fn(&Window) -> bool) -> Vec<u32> {
        self.windows
            .iter()
            .filter(|(_, w)| pred(w))
            .map(|(&wid, _)| wid)
            .collect()
    }

    fn shutdown(&self) {
        self.release();
        info!("bye");
        std::process::exit(0);
    }

    /// Puts every parked window back, hidden and minimized ones included, so
    /// none is stranded in the corner.
    fn release(&self) {
        for (&wid, window) in &self.windows {
            worker::send(window.pid, Job::Show { wid });
        }

        if !flush(self.apps.keys().copied().collect(), SHUTDOWN_GRACE) {
            warn!("some apps did not answer in time");
        }
    }
}

fn window_ids(option: CGWindowListOption) -> HashSet<u32> {
    let Some(list) = CGWindowListCreate(option, 0) else {
        return HashSet::new();
    };
    (0..list.count())
        .filter_map(|i| u32::try_from(unsafe { list.value_at_index(i) }.addr()).ok())
        .collect()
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
        state.handle(Event::Displays(vec![main()]));
        for (pid, bundle_id) in [(1, "one"), (2, "two"), (3, "sticky")] {
            let app = App {
                bundle_id: bundle_id.into(),
                is_hidden: false,
            };
            state.apps.insert(pid, app);
        }
        // As at launch, the front app is known.
        state.frontmost = Some(1);
        state
    }

    fn main() -> Display {
        Display {
            id: 1,
            visible: SCREEN,
            bounds: SCREEN,
        }
    }

    // A portrait display left of the main one, reaching above and below it.
    const SIDE: Rect = Rect {
        x: -600.0,
        y: -200.0,
        w: 600.0,
        h: 1000.0,
    };

    fn side() -> Display {
        Display {
            id: 2,
            visible: SIDE,
            bounds: SIDE,
        }
    }

    fn ready_at(state: &mut State, pid: i32, wid: u32, x: f64, y: f64) {
        state.handle(Event::WindowReady {
            pid,
            wid,
            frame: Rect {
                x,
                y,
                w: 100.0,
                h: 100.0,
            },
            is_minimized: false,
            is_fullscreen: false,
            is_dialog: false,
        });
    }

    // Time passes, so focus reports are the user's again.
    fn settle(state: &mut State) {
        state.last_focus = None;
    }

    fn shown(state: &State) -> Vec<usize> {
        state.screens.iter().map(|s| s.workspace + 1).collect()
    }

    fn ready(state: &mut State, pid: i32, wid: u32) {
        ready_at(state, pid, wid, 10.0, 10.0);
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
        settle(&mut state);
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
        state.handle(Event::AppActivated { pid: 3 });
        state.handle(Event::Focused { wid: 30 });
        state.handle(Event::Command(Command::Float));
        state.handle(Event::Command(Command::Workspace(1)));
        state.handle(Event::SwitchReady { target: 0 });
        assert_eq!(places(&state)[&30], Place::Park);
    }

    #[test]
    fn cmd_tab_right_after_a_switch_is_followed() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 2, 20);
        state.handle(Event::Command(Command::Workspace(1)));
        state.handle(Event::SwitchReady { target: 0 });
        state.handle(Event::Command(Command::Workspace(2)));
        state.handle(Event::SwitchReady { target: 1 });

        state.handle(Event::Switcher);
        state.handle(Event::AppActivated { pid: 1 });
        state.handle(Event::Focused { wid: 10 });
        assert_eq!(state.active, 0);
    }

    fn two_displays(secondary: Vec<u8>) -> State {
        let mut state = state();
        state.config.secondary = secondary;
        state.handle(Event::Displays(vec![main(), side()]));
        settle(&mut state);
        state
    }

    #[test]
    fn workspaces_show_on_their_home_display() {
        let mut state = two_displays(vec![3]);
        assert_eq!(shown(&state), [1, 3]);
        // The side display sits left of main.
        assert_eq!(state.title, "3  [1]");

        ready_at(&mut state, 1, 10, -500.0, 0.0);
        ready(&mut state, 1, 11);
        assert_eq!(state.windows[&10].workspace, 2);
        assert_eq!(places(&state)[&10], Place::Tile(SIDE.inset(4.0)));
        assert_eq!(places(&state)[&11], Place::Tile(AREA));

        state.handle(Event::Command(Command::Workspace(2)));
        state.handle(Event::SwitchReady { target: 1 });
        assert_eq!(shown(&state), [2, 3]);
        assert_eq!(places(&state)[&11], Place::Park);

        state.handle(Event::Command(Command::Workspace(3)));
        assert_eq!(shown(&state), [2, 3]);
        assert_eq!(state.active, 2);
        assert_eq!(state.title, "[3]  2");

        // A display nothing lives on borrows the last empty workspace.
        assert_eq!(shown(&two_displays(Vec::new())), [1, 9]);
    }

    #[test]
    fn unplugged_workspaces_visit_main_and_go_back() {
        let mut state = two_displays(vec![3]);
        ready_at(&mut state, 1, 10, -500.0, 0.0);
        state.handle(Event::Command(Command::Workspace(3)));

        state.handle(Event::Displays(vec![main()]));
        assert_eq!(shown(&state), [3]);
        assert_eq!(places(&state)[&10], Place::Tile(AREA));

        state.handle(Event::Displays(vec![main(), side()]));
        assert_eq!(shown(&state), [1, 3]);
        assert_eq!(state.active, 2);
        assert_eq!(places(&state)[&10], Place::Tile(SIDE.inset(4.0)));
    }

    #[test]
    fn fewer_workspaces_bring_their_windows_along() {
        let mut state = state();
        state.handle(Event::Command(Command::Workspace(9)));
        ready(&mut state, 1, 10);

        let mut config = Config::defaults();
        config.workspaces = 7;
        state.set_config(config);
        assert_eq!(state.active, 6);
        assert_eq!(state.windows[&10].workspace, 6);
        assert_eq!(shown(&state), [7]);
    }

    #[test]
    fn moving_a_workspace_gives_it_a_new_home() {
        let mut state = two_displays(Vec::new());
        ready(&mut state, 1, 11);

        state.handle(Event::Command(Command::MoveWorkspaceToDisplay));
        assert_eq!(shown(&state), [2, 1]);
        assert_eq!(places(&state)[&11], Place::Tile(SIDE.inset(4.0)));

        state.handle(Event::Command(Command::Workspace(9)));
        assert_eq!(shown(&state), [2, 9]);
        state.handle(Event::Command(Command::Workspace(1)));
        assert_eq!(shown(&state), [2, 1]);
    }

    #[test]
    fn focus_moves_and_drags_cross_the_display_edge() {
        let mut state = two_displays(vec![3]);
        ready_at(&mut state, 1, 10, -500.0, 0.0);
        ready(&mut state, 1, 11);
        ready(&mut state, 1, 12);
        state.handle(Event::Focused { wid: 11 });

        state.handle(Event::Command(Command::Focus(Dir::Left)));
        assert_eq!((state.active, state.workspaces[2].focused), (2, Some(10)));
        state.handle(Event::Command(Command::Focus(Dir::Right)));
        assert_eq!((state.active, state.workspaces[0].focused), (0, Some(11)));

        state.handle(Event::Command(Command::Move(Dir::Left)));
        assert_eq!((state.active, state.windows[&11].workspace), (2, 2));

        state.handle(Event::MouseUp { x: -300.0, y: 100.0 });
        state.handle(Event::WindowDragged {
            wid: 12,
            frame: Rect {
                x: -400.0,
                y: 50.0,
                w: 100.0,
                h: 100.0,
            },
            landed: Rect {
                x: 10.0,
                y: 10.0,
                w: 100.0,
                h: 100.0,
            },
        });
        assert_eq!(state.windows[&12].workspace, 2);

        // A floating window joins the workspace of the display it is dropped on.
        state.handle(Event::Focused { wid: 12 });
        state.handle(Event::Command(Command::Float));
        let frame = Rect {
            x: 100.0,
            y: 100.0,
            w: 100.0,
            h: 100.0,
        };
        state.handle(Event::WindowDragged {
            wid: 12,
            frame,
            landed: frame,
        });
        assert_eq!(state.windows[&12].workspace, 0);
    }

    #[test]
    fn parked_windows_hang_off_a_corner_clear_of_other_displays() {
        let state = two_displays(Vec::new());
        assert!(!state.corner(0).is_left && !state.corner(1).is_left);

        // A taller display to the right, tops aligned, would show a window
        // parked off the main display's bottom-right corner.
        let mut state = state;
        let right = Rect {
            x: 1000.0,
            y: 0.0,
            w: 1000.0,
            h: 1200.0,
        };
        state.handle(Event::Displays(vec![
            main(),
            Display {
                id: 3,
                visible: right,
                bounds: right,
            },
        ]));
        assert!(state.corner(0).is_left);

        // A display below leaves only the top corners clear.
        let below = Rect { y: 600.0, ..SCREEN };
        state.handle(Event::Displays(vec![
            main(),
            Display {
                id: 4,
                visible: below,
                bounds: below,
            },
        ]));
        assert_eq!(state.corner(0).y, 0.0);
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
    fn tiling_back_on_keeps_workspaces_and_floating() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 1, 11);
        state.handle(Event::Focused { wid: 11 });
        state.handle(Event::Command(Command::Float));
        state.handle(Event::Command(Command::Send(3)));

        state.handle(Event::Command(Command::ToggleTiling));
        assert!(state.windows.is_empty());
        state.handle(Event::Command(Command::ToggleTiling));

        // Turning tiling on announces every app again.
        state.apps.insert(
            1,
            App {
                bundle_id: "one".into(),
                is_hidden: false,
            },
        );
        ready(&mut state, 1, 10);
        ready(&mut state, 1, 11);
        assert_eq!(state.windows[&11].workspace, 2);
        assert!(state.windows[&11].is_floating);
        assert_eq!(places(&state)[&11], Place::Park);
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
    fn focus_follows_the_frontmost_app() {
        let mut state = state();
        ready(&mut state, 1, 10);
        ready(&mut state, 2, 20);

        state.handle(Event::AppActivated { pid: 1 });
        state.handle(Event::Focused { wid: 20 });
        assert_eq!(state.active, 0);

        state.handle(Event::AppActivated { pid: 2 });
        state.handle(Event::Focused { wid: 20 });
        assert_eq!(state.active, 1);

        // Cmd-` between an app's windows on two workspaces.
        state.handle(Event::Command(Command::Workspace(1)));
        state.handle(Event::AppActivated { pid: 1 });
        ready(&mut state, 1, 11);
        state.handle(Event::Focused { wid: 11 });
        state.handle(Event::Command(Command::Send(2)));
        state.handle(Event::Focused { wid: 10 });
        assert_eq!(state.active, 0);
        settle(&mut state);
        state.handle(Event::Focused { wid: 11 });
        assert_eq!(state.active, 1);

        // Switching 2 then 1 quickly, the late report for 2's window does not
        // pull focus back.
        state.handle(Event::Command(Command::Workspace(1)));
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

        // Nothing was left here, so nook took focus.
        settle(&mut state);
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

        // The desktop keeps workspace 1 for swiping back to, even when the
        // display is reported again.
        state.handle(Event::Displays(vec![main()]));
        let during = places(&state);
        assert_eq!((state.active, shown(&state)), (1, vec![1]));
        assert_eq!(during[&10], Place::Tile(AREA));
        assert_eq!(during[&20], Place::Park);
        assert!(!during.contains_key(&21));

        settle(&mut state);
        state.handle(Event::AppActivated { pid: 1 });
        state.handle(Event::Focused { wid: 10 });
        assert_eq!(state.active, 0);
        state.handle(Event::AppActivated { pid: 2 });
        state.handle(Event::Focused { wid: 21 });
        assert_eq!((state.active, shown(&state)), (1, vec![1]));

        state.handle(Event::WindowFullscreen {
            wid: 21,
            is_fullscreen: false,
        });
        assert_eq!(shown(&state), [2]);
        assert!(matches!(places(&state)[&21], Place::Tile(_)));

        // Closing it from its Space focuses a window the desktop then shows.
        state.handle(Event::WindowFullscreen {
            wid: 21,
            is_fullscreen: true,
        });
        state.handle(Event::Command(Command::Workspace(1)));
        state.handle(Event::Command(Command::Workspace(2)));
        assert_eq!(shown(&state), [1]);
        state.handle(Event::WindowGone { wid: 21 });
        assert_eq!((shown(&state), state.workspaces[1].focused), (vec![2], Some(20)));

        // Closing a desktop window does not pull focus into full screen.
        ready(&mut state, 2, 22);
        state.handle(Event::WindowFullscreen {
            wid: 22,
            is_fullscreen: true,
        });
        state.handle(Event::WindowGone { wid: 20 });
        assert_eq!(state.workspaces[1].focused, None);
    }
}
