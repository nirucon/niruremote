//! `kind=desktop`: a private headless NIRUX desktop on the host, managed
//! by `niruremote-desktop` (the `desktop/` crate, see docs/DESKTOP.md).
//! This module only calls it through its JSON contract:
//!
//! ```text
//! niruremote-desktop start --attach --size WxH --json  -> one desktop
//! niruremote-desktop resize ID WxH --json              -> one desktop
//! niruremote-desktop detach ID --json
//! niruremote-desktop list --json                       -> [desktop]
//! ```
//!
//! `start --attach` re-attaches an existing desktop when the per-user
//! limit is reached (like tmux) and makes the calling process, `serve`,
//! its holder: when `serve` ends for any reason the desktop detaches
//! itself. The binary is taken from next to our own executable, so a
//! non-interactive SSH login with a short PATH finds it.

use crate::util::run_capped;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Audio {
    #[serde(default)]
    pub runtime_dir: Option<String>,
    #[serde(default)]
    pub sink: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Desktop {
    pub id: String,
    #[serde(default)]
    pub size: String,
    #[serde(default)]
    pub started: serde_json::Value,
    #[serde(default)]
    pub attached: bool,
    #[serde(default)]
    pub display: String,
    #[serde(default)]
    pub xauthority: Option<String>,
    #[serde(default)]
    pub resizable: bool,
    #[serde(default)]
    pub audio: Option<Audio>,
    #[serde(default)]
    pub keyring: Option<String>,
    #[serde(default)]
    pub notes: Vec<String>,
    /// The lock on detach as the desktop reports it; `unverified` means it
    /// could not be confirmed and [`unlock`] must pass first.
    #[serde(default)]
    pub lock: Option<String>,
}

impl Desktop {
    /// Must the attach gate (the account password) pass before anything
    /// of this desktop is shown or any input reaches it?
    pub fn needs_gate(&self) -> bool {
        self.lock.as_deref() == Some("unverified")
    }
}

pub fn binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("NIRUREMOTE_DESKTOP_BIN") {
        return Some(PathBuf::from(path));
    }
    let exe = std::env::current_exe().ok()?;
    let sibling = exe.with_file_name("niruremote-desktop");
    sibling.is_file().then_some(sibling)
}

pub fn available() -> bool {
    binary().is_some()
}

fn call(args: &[&str], timeout: Duration) -> Result<Vec<u8>, String> {
    let binary = binary().ok_or_else(|| {
        "own desktops need niruremote-desktop next to niruremote on the host".to_string()
    })?;
    let output = run_capped(&binary.display().to_string(), args, timeout, 256 * 1024)
        .map_err(|error| format!("niruremote-desktop: {error}"))?;
    if output.timed_out {
        return Err("niruremote-desktop timed out".into());
    }
    if !output.success() {
        let message = output.stderr_text();
        let message = message
            .lines()
            .last()
            .unwrap_or("failed")
            .trim()
            .to_string();
        return Err(format!(
            "niruremote-desktop: {}",
            crate::util::sanitize(&message)
        ));
    }
    Ok(output.stdout)
}

pub fn list() -> Result<Vec<Desktop>, String> {
    if !available() {
        return Ok(Vec::new());
    }
    let bytes = call(&["list", "--json"], Duration::from_secs(5))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("niruremote-desktop list: {error}"))
}

fn size_arg(width: u32, height: u32) -> String {
    format!("{}x{}", width.clamp(320, 7680), height.clamp(200, 4320))
}

/// Start a desktop, or attach the existing one, held by this process.
pub fn start_or_attach(size: Option<(u32, u32)>) -> Result<Desktop, String> {
    let (width, height) = size.unwrap_or((1920, 1080));
    let size = size_arg(width, height);
    let bytes = call(
        &["start", "--attach", "--size", &size, "--json"],
        Duration::from_secs(30),
    )?;
    let desktop: Desktop = serde_json::from_slice(&bytes)
        .map_err(|error| format!("niruremote-desktop answered badly: {error}"))?;
    let valid = desktop
        .display
        .strip_prefix(':')
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()));
    if !valid {
        return Err(format!(
            "niruremote-desktop gave an invalid display {:?}",
            crate::util::sanitize(&desktop.display)
        ));
    }
    Ok(desktop)
}

/// Follow the viewer window (only for a resizable desktop).
pub fn resize(desktop: &Desktop, width: u32, height: u32) {
    if desktop.resizable {
        let _ = call(
            &["resize", &desktop.id, &size_arg(width, height), "--json"],
            Duration::from_secs(5),
        );
    }
}

pub fn detach(desktop: &Desktop) {
    let _ = call(&["detach", &desktop.id, "--json"], Duration::from_secs(5));
}

/// The attach gate: check the account password for a desktop whose lock
/// could not be confirmed. The password goes to `niruremote-desktop
/// unlock` on its standard input, never as an argument.
pub fn unlock(desktop: &Desktop, password: &str) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    let binary = binary().ok_or("niruremote-desktop is missing")?;
    let mut child = Command::new(binary)
        .args(["unlock", &desktop.id, "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("niruremote-desktop: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut line = Vec::with_capacity(password.len() + 1);
        line.extend_from_slice(password.as_bytes());
        line.push(b'\n');
        let _ = stdin.write_all(&line);
        line.fill(0);
    }
    let mut message = String::new();
    if let Some(stderr) = child.stderr.take() {
        let _ = stderr.take(4096).read_to_string(&mut message);
    }
    let status = child
        .wait()
        .map_err(|error| format!("niruremote-desktop: {error}"))?;
    if status.success() {
        return Ok(());
    }
    let message = message.lines().last().unwrap_or("").trim();
    let message = message
        .strip_prefix("niruremote-desktop: ")
        .unwrap_or(message);
    Err(if message.is_empty() {
        "the password was not accepted".into()
    } else {
        crate::util::sanitize(message)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_contract_answers() {
        let desktop: Desktop = serde_json::from_str(
            r#"{"id":"d1","display":":630","xauthority":"/run/user/1000/x","size":"1280x800"}"#,
        )
        .unwrap();
        assert_eq!(desktop.display, ":630");
        let full: Desktop = serde_json::from_str(
            r#"{"id":"a369baf2","size":"1920x1080","started":"2026-12-09T09:39:27Z","attached":true,
               "display":":100","xauthority":"/run/user/1000/x/Xauthority","backend":"xorg-dummy",
               "resizable":true,"audio":{"runtime_dir":"/run/user/1000/x/run","sink":"niruremote-desktop"},
               "keyring":"unlocked","persistent":true,"notes":[]}"#,
        )
        .unwrap();
        assert!(full.resizable);
        assert_eq!(
            full.audio.unwrap().runtime_dir.as_deref(),
            Some("/run/user/1000/x/run")
        );
        let listed: Vec<Desktop> =
            serde_json::from_str(r#"[{"id":"d1","size":"1920x1080","started":1,"attached":true}]"#)
                .unwrap();
        assert!(listed[0].attached);
    }
}
