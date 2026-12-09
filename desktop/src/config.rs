//! `~/.config/niruremote/desktop.toml`: flat `key = value` lines.
//!
//! ```toml
//! max_desktops = 1          # desktops per user at the same time
//! idle_timeout = "24h"      # stop a detached desktop after this; "never" keeps it
//! server = "auto"           # auto, xorg (dummy driver) or xvfb (fixed size)
//! size = "1920x1080"        # size when the client sends none
//! displays = "100-199"      # X display numbers to choose from
//! lock_on_detach = true     # lock the desktop (NIRULOCK) when the client leaves
//! audio = true              # private PipeWire with a null sink
//! session = "niruwm-session" # the session program
//! ```

use crate::util;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    pub max_desktops: usize,
    pub idle_timeout: u64,
    pub server: Server,
    pub size: (u32, u32),
    pub displays: (u32, u32),
    pub lock_on_detach: bool,
    pub audio: bool,
    pub session: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Server {
    Auto,
    Xorg,
    Xvfb,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_desktops: 1,
            idle_timeout: 24 * 3600,
            server: Server::Auto,
            size: (1920, 1080),
            displays: (100, 199),
            lock_on_detach: true,
            audio: true,
            session: "niruwm-session".into(),
        }
    }
}

pub fn path() -> PathBuf {
    if let Some(path) = std::env::var_os("NIRUREMOTE_DESKTOP_CONFIG").map(PathBuf::from) {
        if path.is_absolute() {
            return path;
        }
    }
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| util::home().join(".config"))
        .join("niruremote")
        .join("desktop.toml")
}

fn parse_bool(key: &str, value: &str) -> Result<bool, String> {
    match value {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(format!("{key} must be true or false")),
    }
}

fn parse_range(value: &str) -> Result<(u32, u32), String> {
    let (low, high) = value
        .split_once('-')
        .ok_or_else(|| "displays must be a range such as 100-199".to_string())?;
    let low: u32 = low.trim().parse().map_err(|_| "bad displays range")?;
    let high: u32 = high.trim().parse().map_err(|_| "bad displays range")?;
    if low == 0 || high < low || high > 65_000 {
        return Err("displays must be a range such as 100-199 (not :0)".into());
    }
    Ok((low, high))
}

pub fn parse(text: &str) -> Result<Config, String> {
    let mut config = Config::default();
    for (number, raw) in text.lines().enumerate() {
        let line = match raw.find('#') {
            Some(index) if !raw[..index].contains('"') => &raw[..index],
            _ => raw,
        }
        .trim();
        if line.is_empty() || line.starts_with('[') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("line {}: expected key = value", number + 1));
        };
        let key = key.trim();
        let mut value = value.trim();
        if let Some(index) = value.rfind('"').filter(|_| value.starts_with('"')) {
            value = &value[1..index];
        }
        let context = |error: String| format!("line {}: {error}", number + 1);
        match key {
            "max_desktops" => {
                config.max_desktops = value
                    .parse::<usize>()
                    .ok()
                    .filter(|count| (1..=16).contains(count))
                    .ok_or_else(|| context("max_desktops must be 1 to 16".into()))?;
            }
            "idle_timeout" => config.idle_timeout = util::parse_duration(value).map_err(context)?,
            "server" => {
                config.server = match value {
                    "auto" => Server::Auto,
                    "xorg" | "dummy" => Server::Xorg,
                    "xvfb" => Server::Xvfb,
                    _ => return Err(context("server must be auto, xorg or xvfb".into())),
                }
            }
            "size" => config.size = util::clamp_size(util::parse_size(value).map_err(context)?),
            "displays" => config.displays = parse_range(value).map_err(context)?,
            "lock_on_detach" => config.lock_on_detach = parse_bool(key, value).map_err(context)?,
            "audio" => config.audio = parse_bool(key, value).map_err(context)?,
            "session" => {
                if value.is_empty() {
                    return Err(context("session must name a program".into()));
                }
                config.session = value.to_string();
            }
            _ => {} // Unknown keys are ignored so newer files work with older programs.
        }
    }
    Ok(config)
}

/// Load the config file; a missing file is the defaults. Test runs may set
/// `NIRUREMOTE_DESKTOP_CONFIG` (another file) and `NIRUREMOTE_DESKTOP_DISPLAYS`
/// (e.g. `630-659`) to stay in their display range.
pub fn load() -> Result<Config, String> {
    let path = path();
    let mut config = match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text).map_err(|error| format!("{}: {error}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    if let Ok(range) = std::env::var("NIRUREMOTE_DESKTOP_DISPLAYS") {
        config.displays = parse_range(&range)?;
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_values() {
        let config = parse("").unwrap();
        assert_eq!(config.max_desktops, 1);
        assert_eq!(config.idle_timeout, 86_400);
        let config = parse(
            "max_desktops = 2\nidle_timeout = \"90m\" # comment\nserver = \"xvfb\"\nsize = \"1280x720\"\n\
             displays = \"630-659\"\nlock_on_detach = false\naudio = no\nsession = \"/usr/bin/xterm\"\nfuture = 1\n",
        )
        .unwrap();
        assert_eq!(config.max_desktops, 2);
        assert_eq!(config.idle_timeout, 5400);
        assert_eq!(config.server, Server::Xvfb);
        assert_eq!(config.size, (1280, 720));
        assert_eq!(config.displays, (630, 659));
        assert!(!config.lock_on_detach);
        assert!(!config.audio);
        assert_eq!(config.session, "/usr/bin/xterm");
    }

    #[test]
    fn errors() {
        assert!(parse("max_desktops = 0").is_err());
        assert!(parse("displays = 0-10").is_err());
        assert!(parse("garbage").is_err());
        assert!(parse("server = wayland").is_err());
    }
}
