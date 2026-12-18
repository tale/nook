//! Config: gaps, workspaces, hotkeys, app rules, and display homes. The
//! built-in config.toml is the base. The user's file overrides gaps, the
//! workspace count, hotkeys, and display homes, and adds rules.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use crate::bsp::Dir;
use crate::event::{Event, emit};

/// One per digit key.
pub const MAX_WORKSPACES: u8 = 9;

const MAX_GAPS: f64 = 100.0;

// Polling follows a symlink and survives editors replacing the file, which a
// kqueue watch on the file itself would not.
const WATCH_POLL: Duration = Duration::from_secs(1);

const DEFAULT_CONFIG: &str = include_str!("../config.toml");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hotkey {
    pub keycode: u16,
    pub mods: u8,
}

pub const MOD_ALT: u8 = 1;
pub const MOD_SHIFT: u8 = 2;
pub const MOD_CTRL: u8 = 4;
pub const MOD_CMD: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Focus(Dir),
    Move(Dir),
    Resize(Dir),
    Workspace(u8),
    Send(u8),
    Float,
    Fullscreen,
    /// Gives the focused workspace a new home: the next display.
    MoveWorkspaceToDisplay,
    Balance,
    ToggleSplit,
    /// Puts every window back and stops managing them, or starts again.
    ToggleTiling,
    Quit,
}

/// What happens to an app's windows.
#[derive(Clone, Copy, Debug, Default)]
pub struct Rule {
    pub float: bool,
    /// Floats and shows on every workspace.
    pub sticky: bool,
    pub workspace: Option<u8>,
}

#[derive(Debug)]
pub struct Config {
    pub gaps: f64,
    pub workspaces: u8,
    pub binds: HashMap<Hotkey, Command>,
    /// By bundle ID.
    pub rules: HashMap<String, Rule>,
    /// Workspaces whose home is the secondary display. The rest live on the
    /// main one.
    pub secondary: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    gaps: Option<f64>,
    workspaces: Option<u8>,
    #[serde(default)]
    bind: BTreeMap<String, String>,
    #[serde(default)]
    float: Vec<String>,
    #[serde(default)]
    sticky: Vec<String>,
    /// Apps by workspace number.
    #[serde(default)]
    workspace: BTreeMap<String, Vec<String>>,
    display: Option<DisplayHomes>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DisplayHomes {
    #[serde(default)]
    secondary: Vec<u8>,
}

impl Config {
    pub fn load() -> Result<Config, String> {
        let mut config = Config::defaults();
        let path = path();

        match std::fs::read_to_string(&path) {
            Ok(text) => config.apply(&text)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!("no config at {}, using defaults", path.display());
            }
            Err(e) => return Err(format!("cannot read it: {e}")),
        }
        Ok(config)
    }

    pub fn defaults() -> Config {
        let mut config = Config {
            gaps: 0.0,
            workspaces: MAX_WORKSPACES,
            binds: HashMap::new(),
            rules: HashMap::new(),
            secondary: Vec::new(),
        };
        // Covered by a test, so a failure here is a broken build, not bad input.
        config.apply(DEFAULT_CONFIG).expect("built-in config parses");
        config
    }

    /// Layers `text` over this config. Nothing changes if any of it is bad.
    fn apply(&mut self, text: &str) -> Result<(), String> {
        // Short, for the menu: toml's own message is a drawing, and an unknown
        // field lists every known one.
        let file: File = toml::from_str(text).map_err(|e| {
            let message = e.message();
            let message = message
                .split_once(", expected one of")
                .map_or(message, |(head, _)| head);
            match e.span() {
                Some(span) => format!("line {}: {message}", text[..span.start].matches('\n').count() + 1),
                None => message.to_string(),
            }
        })?;

        let count = file.workspaces.unwrap_or(self.workspaces);
        if !(1..=MAX_WORKSPACES).contains(&count) {
            return Err(format!("workspaces must be 1-{MAX_WORKSPACES}"));
        }
        let range = 1..=count;

        let mut binds = Vec::new();
        for (key, action) in &file.bind {
            let hotkey = parse_hotkey(key).ok_or_else(|| format!("bad hotkey `{key}`"))?;
            let command = parse_command(action).ok_or_else(|| format!("bad command `{action}`"))?;
            if let Command::Workspace(n) | Command::Send(n) = command
                && !range.contains(&n)
            {
                return Err(format!("`{action}`: workspace must be 1-{count}"));
            }
            binds.push((hotkey, command));
        }

        let mut rules: HashMap<String, Rule> = HashMap::new();
        for (key, apps) in &file.workspace {
            let n = key
                .parse()
                .ok()
                .filter(|n| range.contains(n))
                .ok_or_else(|| match key.as_str() {
                    // Written below [workspace], they land in it.
                    "float" | "sticky" => format!("{key} must come before the first [table]"),
                    _ => format!("workspace {key} must be 1-{count}"),
                })?;
            for app in apps {
                let rule = rules.entry(app.clone()).or_default();
                if let Some(other) = rule.workspace.replace(n)
                    && other != n
                {
                    return Err(format!("{app} is on workspaces {other} and {n}"));
                }
            }
        }
        for app in &file.float {
            rules.entry(app.clone()).or_default().float = true;
        }
        for app in &file.sticky {
            let rule = rules.entry(app.clone()).or_default();
            if let Some(n) = rule.workspace {
                return Err(format!("{app} is sticky, so it cannot live on workspace {n}"));
            }
            if rule.float {
                return Err(format!("{app} is sticky, which already floats"));
            }
            rule.sticky = true;
        }
        let secondary = file.display.map(|d| d.secondary);
        if secondary.iter().flatten().any(|n| !range.contains(n)) {
            return Err(format!("display: workspaces must be 1-{count}"));
        }

        if file.gaps.is_some_and(|g| !(0.0..=MAX_GAPS).contains(&g)) {
            return Err(format!("gaps must be 0-{MAX_GAPS}"));
        }

        if let Some(gaps) = file.gaps {
            self.gaps = gaps;
        }
        self.workspaces = count;
        // Built-in hotkeys for workspaces past the count go back to apps.
        self.binds
            .retain(|_, c| !matches!(c, Command::Workspace(n) | Command::Send(n) if *n > count));
        self.binds.extend(binds);
        self.rules.extend(rules);
        if let Some(secondary) = secondary {
            self.secondary = secondary;
        }
        Ok(())
    }

    pub fn rule_for(&self, bundle_id: &str) -> Option<&Rule> {
        self.rules.get(bundle_id)
    }
}

/// Reports each change to the file, including it appearing or going away.
pub fn watch() {
    let modified = || std::fs::metadata(path()).and_then(|m| m.modified()).ok();
    let mut last = modified();
    loop {
        std::thread::sleep(WATCH_POLL);
        let now = modified();
        if now != last {
            last = now;
            emit(Event::ConfigChanged);
        }
    }
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"),
        PathBuf::from,
    );
    base.join("nook").join("config.toml")
}

fn parse_command(text: &str) -> Option<Command> {
    let mut words = text.split_whitespace();
    let verb = words.next()?;
    let arg = words.next();
    if words.next().is_some() {
        return None;
    }

    let command = match (verb, arg) {
        ("focus", Some(d)) => Command::Focus(parse_dir(d)?),
        ("move", Some(d)) => Command::Move(parse_dir(d)?),
        ("resize", Some(d)) => Command::Resize(parse_dir(d)?),
        ("workspace", Some(n)) => Command::Workspace(parse_workspace(n)?),
        ("send", Some(n)) => Command::Send(parse_workspace(n)?),
        ("float", None) => Command::Float,
        ("fullscreen", None) => Command::Fullscreen,
        ("move-workspace-to-display", None) => Command::MoveWorkspaceToDisplay,
        ("balance", None) => Command::Balance,
        ("toggle-split", None) => Command::ToggleSplit,
        ("toggle-tiling", None) => Command::ToggleTiling,
        ("quit", None) => Command::Quit,
        _ => return None,
    };
    Some(command)
}

fn parse_dir(text: &str) -> Option<Dir> {
    match text {
        "left" => Some(Dir::Left),
        "right" => Some(Dir::Right),
        "up" => Some(Dir::Up),
        "down" => Some(Dir::Down),
        _ => None,
    }
}

fn parse_workspace(text: &str) -> Option<u8> {
    text.parse().ok().filter(|n| (1..=MAX_WORKSPACES).contains(n))
}

/// `alt-shift-h`: modifiers then one key, joined by `-`.
fn parse_hotkey(text: &str) -> Option<Hotkey> {
    let mut parts: Vec<&str> = text.split('-').collect();
    let key = parts.pop()?;

    let mut mods = 0;
    for part in parts {
        mods |= match part {
            "alt" => MOD_ALT,
            "shift" => MOD_SHIFT,
            "ctrl" => MOD_CTRL,
            "cmd" => MOD_CMD,
            _ => return None,
        };
    }

    Some(Hotkey {
        keycode: keycode(key)?,
        mods,
    })
}

// Virtual keycodes for the US ANSI layout (Carbon kVK_* values). Other
// layouts map these physical keys to different characters.
fn keycode(name: &str) -> Option<u16> {
    let code = match name {
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0B,
        "q" => 0x0C,
        "w" => 0x0D,
        "e" => 0x0E,
        "r" => 0x0F,
        "y" => 0x10,
        "t" => 0x11,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "equal" => 0x18,
        "9" => 0x19,
        "7" => 0x1A,
        "minus" => 0x1B,
        "8" => 0x1C,
        "0" => 0x1D,
        "rightbracket" => 0x1E,
        "o" => 0x1F,
        "u" => 0x20,
        "leftbracket" => 0x21,
        "i" => 0x22,
        "p" => 0x23,
        "return" => 0x24,
        "l" => 0x25,
        "j" => 0x26,
        "quote" => 0x27,
        "k" => 0x28,
        "semicolon" => 0x29,
        "backslash" => 0x2A,
        "comma" => 0x2B,
        "slash" => 0x2C,
        "n" => 0x2D,
        "m" => 0x2E,
        "period" => 0x2F,
        "tab" => 0x30,
        "space" => 0x31,
        "grave" => 0x32,
        "delete" => 0x33,
        "escape" => 0x35,
        "left" => 0x7B,
        "right" => 0x7C,
        "down" => 0x7D,
        "up" => 0x7E,
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind(config: &Config, keycode: u16, mods: u8) -> Option<Command> {
        config.binds.get(&Hotkey { keycode, mods }).copied()
    }

    #[test]
    fn user_file_layers_over_defaults() {
        let mut config = Config::defaults();
        config
            .apply(
                r#"
                [bind]
                "alt-h" = "move left"
                "cmd-ctrl-a" = "workspace 5"
                "alt-return" = "fullscreen"
                "#,
            )
            .unwrap();

        assert_eq!(config.gaps, 4.0);
        assert_eq!(bind(&config, 0x04, MOD_ALT), Some(Command::Move(Dir::Left)));
        assert_eq!(bind(&config, 0x00, MOD_CMD | MOD_CTRL), Some(Command::Workspace(5)));
        assert_eq!(bind(&config, 0x24, MOD_ALT), Some(Command::Fullscreen));
        assert_eq!(bind(&config, 0x26, MOD_ALT), Some(Command::Focus(Dir::Down)));

        config.apply("gaps = 10").unwrap();
        assert_eq!(config.gaps, 10.0);

        // alt-8 types a character again.
        config.apply("workspaces = 7").unwrap();
        assert_eq!(bind(&config, 0x1C, MOD_ALT), None);
    }

    #[test]
    fn syntax_errors_are_one_line_naming_the_line() {
        for text in ["gaps = 4\nworkspaces = \"x\"", "gaps = 4\nbogus = 1"] {
            let error = Config::defaults().apply(text).unwrap_err();
            assert!(error.starts_with("line 2: "), "{error}");
            assert!(!error.contains('\n'), "{error}");
            assert!(!error.contains("expected one of"), "{error}");
        }
    }

    #[test]
    fn an_app_can_float_on_a_workspace() {
        let mut config = Config::defaults();
        config
            .apply("float = [\"x\"]\n[workspace]\n6 = [\"x\", \"y\"]")
            .unwrap();
        let rule = config.rule_for("x").unwrap();
        assert!(rule.float && !rule.sticky);
        assert_eq!(rule.workspace, Some(6));
        assert_eq!(config.rule_for("y").unwrap().workspace, Some(6));
    }

    #[test]
    fn rejects_bad_input_without_changes() {
        let mut config = Config::defaults();
        let bad = [
            "[bind]\n\"alt-hyper\" = \"float\"",
            "[bind]\n\"alt-h\" = \"focus sideways\"",
            "[bind]\n\"alt-h\" = \"workspace 10\"",
            "[workspace]\n0 = [\"x\"]",
            "[workspace]\nx = [\"x\"]",
            "[workspace]\nfloat = [\"x\"]",
            "[workspace]\n1 = [\"x\"]\n2 = [\"x\"]",
            "sticky = [\"x\"]\n[workspace]\n1 = [\"x\"]",
            "sticky = [\"x\"]\nfloat = [\"x\"]",
            "[display]\nsecondary = [10]",
            "workspaces = 0",
            "gaps = -1",
            "workspaces = 7\n[bind]\n\"alt-h\" = \"send 8\"",
            "workspaces = 7\n[workspace]\n8 = [\"x\"]",
            "bogus = 1",
            "gaps = 9\n[bind]\n\"alt-h\" = \"nope\"",
        ];
        for text in bad {
            assert!(config.apply(text).is_err(), "{text}");
        }
        assert_eq!(config.gaps, 4.0);
        assert_eq!(bind(&config, 0x04, MOD_ALT), Some(Command::Focus(Dir::Left)));
    }
}
