//! nook: a minimal BSP tiling window manager for macOS.
//!
//! `nook` runs the window manager. `nook trusted` reports whether the
//! permission to control windows is granted, and `nook --version` prints the
//! version.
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

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use objc2::MainThreadMarker;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use crate::config::{Command, Config};
use crate::event::Event;
use crate::state::State;

fn main() {
    let result = match std::env::args().nth(1).as_deref() {
        None => run(),
        Some("trusted") if ax::is_trusted(false) => Ok(()),
        Some("trusted") => Err("not trusted".to_string()),
        Some("--version") => {
            println!("nook {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(_) => Err("usage: nook [trusted | --version]".to_string()),
    };

    if let Err(e) = result {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    init_logs(&home)?;

    let mtm = MainThreadMarker::new().ok_or("nook must start on the main thread")?;

    // Two copies would fight over every window and hotkey. TMPDIR differs
    // between an app and a shell, so the lock lives under HOME.
    let lock = std::fs::File::create(home.join("Library/Caches/nook.lock"))
        .map_err(|e| format!("cannot create lock file: {e}"))?;
    lock.try_lock().map_err(|_| "nook is already running")?;

    // At first launch the grant does not exist yet. Waiting instead of
    // exiting lets nook start by itself once it is granted.
    if !ax::is_trusted(true) {
        info!("waiting for permission to control windows");
        let exe = std::env::current_exe().map_err(|e| format!("cannot find nook: {e}"))?;
        std::thread::spawn(move || {
            while !is_trusted_in_fresh_process() {
                std::thread::sleep(Duration::from_secs(1));
            }
            // This process would still be refused. A new one, not an exec:
            // the menu bar takes no second item from the same process.
            drop(lock);
            if let Err(e) = std::process::Command::new(exe).spawn() {
                error!("cannot restart nook: {e}");
            }
            std::process::exit(0);
        });
        runloop::ask_for_permission(mtm);
    }

    // A panic aborts, which would leave parked windows off screen until nook
    // starts again.
    std::panic::set_hook(Box::new(|info| {
        error!("{info}");
        worker::show_parked();
    }));
    show_parked_on_crash();

    // Until here a signal just ends nook. From here it quits cleanly, which
    // must be set up before any other thread starts.
    let (tx, rx) = std::sync::mpsc::channel();
    event::init(tx);
    quit_on_signal();

    // A broken file must not leave nook unable to start.
    let config = Config::load().unwrap_or_else(|e| {
        error!("config not loaded, using the built-in one: {e}");
        runloop::set_config_error(Some(e));
        Config::defaults()
    });
    runloop::set_binds(config.binds.clone());

    let state = State::new(config);
    std::thread::Builder::new()
        .name("state".into())
        .spawn(move || state.run(rx))
        .map_err(|e| format!("cannot start state thread: {e}"))?;
    std::thread::Builder::new()
        .name("config".into())
        .spawn(config::watch)
        .map_err(|e| format!("cannot start config thread: {e}"))?;

    runloop::run(mtm);
}

// Started as an app, nothing reads stdout, so the logs go to a file.
fn init_logs(home: &Path) -> Result<(), String> {
    let logs = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("nook=info")));
    if std::io::stdout().is_terminal() {
        logs.init();
        return Ok(());
    }

    let path = home.join("Library/Logs/nook.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    logs.with_ansi(false).with_writer(Mutex::new(file)).init();
    Ok(())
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
// A crash in macOS code or a bad pointer is a signal, not a panic. Once the
// windows are back, the signal goes again with its default action, so nook
// still dies and macOS still writes the crash report.
fn show_parked_on_crash() {
    extern "C" fn on_crash(signal: libc::c_int) {
        // Putting windows back is not safe in a signal handler and could
        // hang, so this ends it anyway. A hung app takes a second per window.
        unsafe { libc::alarm(5) };
        worker::show_parked();
        unsafe { libc::raise(signal) };
    }

    for signal in [
        libc::SIGSEGV,
        libc::SIGBUS,
        libc::SIGILL,
        libc::SIGTRAP,
        libc::SIGFPE,
        libc::SIGABRT,
    ] {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = on_crash as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESETHAND;
        unsafe { libc::sigaction(signal, &raw const action, std::ptr::null_mut()) };
    }
}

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
