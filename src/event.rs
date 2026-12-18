//! Events into the state thread. Producers are the main run loop (hotkeys, app
//! lifecycle, Spaces, displays), the per-app AX workers, and the signal waiter.

use std::sync::OnceLock;
use std::sync::mpsc::Sender;

use crate::bsp::Rect;
use crate::config::Command;

/// A display in AX coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Display {
    /// Stays the same for a monitor across unplugging.
    pub id: u32,
    /// Without the menu bar and Dock.
    pub visible: Rect,
    pub bounds: Rect,
}

#[derive(Debug)]
pub enum Event {
    AppLaunched {
        pid: i32,
        bundle_id: String,
        is_hidden: bool,
    },
    AppTerminated {
        pid: i32,
    },
    AppActivated {
        pid: i32,
    },
    AppHidden {
        pid: i32,
        is_hidden: bool,
    },
    WindowReady {
        pid: i32,
        wid: u32,
        frame: Rect,
        is_minimized: bool,
        is_fullscreen: bool,
        /// Not meant to be tiled, such as a dialog or a panel.
        is_dialog: bool,
    },
    WindowGone {
        wid: u32,
    },
    WindowMinimized {
        wid: u32,
        is_minimized: bool,
    },
    /// A window entered or left native full screen, which gives it a Space
    /// of its own.
    WindowFullscreen {
        wid: u32,
        is_fullscreen: bool,
    },
    Focused {
        wid: u32,
    },
    /// The user moved or resized a window with the mouse, from
    /// `landed`, where nook last saw it settle, to `frame`.
    WindowDragged {
        wid: u32,
        frame: Rect,
        landed: Rect,
    },
    MouseDown,
    /// Cmd-Tab or Cmd-` was pressed, to pick an app or window by hand.
    Switcher,
    /// The cursor position is in AX coordinates.
    MouseUp {
        x: f64,
        y: f64,
    },
    /// macOS moved to another Space, which entering or leaving native full
    /// screen always does. It may also reveal windows nook could not see.
    SpaceChanged,
    /// Every display, the main one first.
    Displays(Vec<Display>),
    /// The incoming windows of a switch to `target` are placed.
    SwitchReady {
        target: usize,
    },
    /// The config file was saved, replaced, or removed.
    ConfigChanged,
    Command(Command),
}

static SENDER: OnceLock<Sender<Event>> = OnceLock::new();

pub fn init(sender: Sender<Event>) {
    let _ = SENDER.set(sender);
}

/// Never blocks, so it is safe from event-tap and AX callbacks.
pub fn emit(event: Event) {
    if let Some(sender) = SENDER.get() {
        let _ = sender.send(event);
    }
}
