//! nook: a minimal BSP tiling window manager for macOS.
//!
//! Threads: the main thread runs the CFRunLoop (hotkeys, app lifecycle,
//! displays, AX notifications) and only forwards events. One state thread
//! owns all state. Each app has a worker thread for the AX messages to it.

mod ax;
mod bsp;
mod config;
mod event;
mod runloop;
mod state;
mod worker;

use objc2::MainThreadMarker;
use tracing::error;
use tracing_subscriber::EnvFilter;

use crate::config::{Command, Config};
use crate::event::Event;
use crate::state::State;

fn main() {
    let (tx, rx) = std::sync::mpsc::channel();
    event::init(tx);
    quit_on_signal();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("nook=info")))
        .init();

    let Some(mtm) = MainThreadMarker::new() else {
        unreachable!("main runs on the main thread");
    };

    if !ax::is_trusted() {
        error!("grant Accessibility to nook in System Settings, then start it again");
        std::process::exit(1);
    }

    let config = match Config::load() {
        Ok(config) => config,
        Err(e) => {
            error!("{e}");
            std::process::exit(1);
        }
    };
    runloop::set_binds(config.binds.clone());

    let state = State::new(config);
    let spawned = std::thread::Builder::new()
        .name("state".into())
        .spawn(move || state.run(rx));
    if let Err(e) = spawned {
        error!("cannot start state thread: {e}");
        std::process::exit(1);
    }

    runloop::run(mtm);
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
