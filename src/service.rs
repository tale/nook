//! The launchd agent that starts nook at login. `nook install` writes it and
//! (re)starts nook, `nook uninstall` stops nook and removes it.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const LABEL: &str = "nook";

// Longer than nook's own shutdown grace, so a clean quit always fits.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

pub fn install() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find own path: {e}"))?;
    let home = home()?;
    let plist = plist_path(&home);

    if let Some(dir) = plist.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let agent = agent(&exe, &home.join("Library/Logs/nook.log"));
    std::fs::write(&plist, agent).map_err(|e| format!("{}: {e}", plist.display()))?;

    // Stopping first makes a reinstall restart nook on the new binary.
    stop();
    launchctl(&["bootstrap", &domain(), &plist.to_string_lossy()])?;

    println!("nook starts at login from {}", exe.display());
    Ok(())
}

pub fn uninstall() -> Result<(), String> {
    let plist = plist_path(&home()?);

    stop();
    match std::fs::remove_file(&plist) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {e}", plist.display())),
        _ => Ok(()),
    }
}

// bootout returns while nook is still putting windows back, and bootstrap
// fails until the old service is fully gone.
fn stop() {
    // Fails when nook is not running, which is fine here.
    let _ = launchctl(&["bootout", &service()]);

    let deadline = Instant::now() + STOP_TIMEOUT;
    while launchctl(&["print", &service()]).is_ok() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn launchctl(args: &[&str]) -> Result<(), String> {
    let output = Command::new("launchctl")
        .args(args)
        .output()
        .map_err(|e| format!("launchctl: {e}"))?;
    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(format!("launchctl {}: {}", args.join(" "), stderr.trim()))
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn service() -> String {
    format!("{}/{LABEL}", domain())
}

pub fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_string())
}

fn plist_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

// Restarted after a crash but not after a clean quit. Interactive keeps
// launchd from throttling it like a background job.
fn agent(exe: &Path, log: &Path) -> String {
    let escape = |p: &Path| p.to_string_lossy().replace('&', "&amp;").replace('<', "&lt;");
    let (exe, log) = (escape(exe), escape(log));

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}
