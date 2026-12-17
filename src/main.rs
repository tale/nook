//! nook: a minimal BSP tiling window manager for macOS.
//!
//! `nook` runs the window manager. `nook install` and `nook uninstall` manage
//! the launchd agent that starts it at login. `nook trusted` reports whether
//! the permission to control windows is granted.
//!
//! Threads: the main thread runs the CFRunLoop (hotkeys, app lifecycle,
//! displays, AX notifications) and only forwards events. One state thread
//! owns all state. Each app has a worker thread for the AX messages to it.

mod ax;
mod bsp;
mod config;
mod event;
mod runloop;
mod service;
mod state;
mod worker;

use std::io::IsTerminal;
use std::time::Duration;

use objc2::MainThreadMarker;
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::config::{Command, Config};
use crate::event::Event;
use crate::state::State;

fn main() {
    let result = match std::env::args().nth(1).as_deref() {
        None => run(),
        Some("install") => service::install(),
        Some("uninstall") => service::uninstall(),
        Some("trusted") if ax::is_trusted(false) => Ok(()),
        Some("trusted") => Err("not trusted".to_string()),
        Some(_) => Err("usage: nook [install | uninstall | trusted]".to_string()),
    };

    if let Err(e) = result {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("nook=info")))
        .with_ansi(std::io::stdout().is_terminal())
        .init();

    let mtm = MainThreadMarker::new().ok_or("nook must start on the main thread")?;

    // At login the grant may not exist yet. Waiting instead of exiting keeps
    // launchd from relaunching nook into a fresh prompt every few seconds.
    if !ax::is_trusted(true) {
        info!("waiting for permission to control windows");
        while !is_trusted_in_fresh_process() {
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    // Until here a signal just ends nook. From here it quits cleanly, which
    // must be set up before any other thread starts.
    let (tx, rx) = std::sync::mpsc::channel();
    event::init(tx);
    quit_on_signal();

    let config = Config::load()?;
    runloop::set_binds(config.binds.clone());

    let state = State::new(config);
    std::thread::Builder::new()
        .name("state".into())
        .spawn(move || state.run(rx))
        .map_err(|e| format!("cannot start state thread: {e}"))?;

    runloop::run(mtm);
}

// A process never sees a grant made after it started, so each check runs a
// new one.
fn is_trusted_in_fresh_process() -> bool {
    std::env::current_exe()
        .and_then(|exe| std::process::Command::new(exe).arg("trusted").output())
        .is_ok_and(|output| output.status.success())
}

/// Turns SIGINT and SIGTERM into a quit command, so shutdown can put parked
/// windows back. The signals are blocked before any other thread starts, so
/// every thread inherits the mask and only the waiter receives them.
fn quit_on_signal() {
    let mut signals: libc::sigset_t = 0;
    unsafe {
        libc::sigemptyset(&raw mut signals);
        libc::sigaddset(&raw mut signals, libc::SIGINT);
        libc::sigaddset(&raw mut signals, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &raw const signals, std::ptr::null_mut());
    }

    std::thread::spawn(move || {
        let mut signal = 0;
        unsafe { libc::sigwait(&raw const signals, &raw mut signal) };
        event::emit(Event::Command(Command::Quit));
    });
}
