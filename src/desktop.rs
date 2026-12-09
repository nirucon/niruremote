//! `kind=desktop`: a private headless NIRUWM session on the host, managed
//! by `niruremote-desktop` (its own crate in `desktop/`). This module only
//! calls it through the agreed contract:
//!
//! ```text
//! niruremote-desktop start --size WxH --json   -> {"id","display","xauthority",...}
//! niruremote-desktop attach ID --json          -> same
//! niruremote-desktop detach ID
//! niruremote-desktop resize ID WxH
//! niruremote-desktop list --json               -> [{"id","size","started","attached"}]
//! ```
//!
//! A session that exists is re-attached (like tmux); a new one starts at
//! the viewer's size.

use crate::util::{find_in_path, run_capped};
use serde::Deserialize;
use std::time::Duration;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Desktop {
    pub id: String,
    pub display: String,
    #[serde(default, alias = "auth", alias = "auth_file", alias = "xauth")]
    pub xauthority: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Listed {
    pub id: String,
    #[serde(default)]
    pub size: String,
    #[serde(default)]
    pub attached: bool,
}

fn binary() -> Result<String, String> {
    if let Ok(path) = std::env::var("NIRUREMOTE_DESKTOP_BIN") {
        return Ok(path);
    }
    find_in_path("niruremote-desktop")
        .map(|path| path.display().to_string())
        .ok_or_else(|| {
            "own desktops need niruremote-desktop on the host, which is not installed".to_string()
        })
}

pub fn available() -> bool {
    binary().is_ok()
}

fn call(args: &[&str], timeout: Duration) -> Result<Vec<u8>, String> {
    let binary = binary()?;
    let output = run_capped(&binary, args, timeout, 256 * 1024)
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
        return Err(format!("niruremote-desktop: {message}"));
    }
    Ok(output.stdout)
}

pub fn list() -> Result<Vec<Listed>, String> {
    let bytes = call(&["list", "--json"], Duration::from_secs(5))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("niruremote-desktop list: {error}"))
}

pub fn start_or_attach(size: Option<(u32, u32)>) -> Result<Desktop, String> {
    let existing = list().unwrap_or_default();
    let bytes = if let Some(session) = existing.iter().find(|session| !session.attached) {
        call(&["attach", &session.id, "--json"], Duration::from_secs(20))?
    } else {
        let (width, height) = size.unwrap_or((1920, 1080));
        let size = format!("{}x{}", width.clamp(320, 7680), height.clamp(240, 4320));
        call(
            &["start", "--size", &size, "--json"],
            Duration::from_secs(30),
        )?
    };
    let desktop: Desktop = serde_json::from_slice(&bytes)
        .map_err(|error| format!("niruremote-desktop answered badly: {error}"))?;
    if !desktop.display.starts_with(':') {
        return Err(format!(
            "niruremote-desktop gave an invalid display {:?}",
            desktop.display
        ));
    }
    Ok(desktop)
}

pub fn resize(desktop: &Desktop, width: u32, height: u32) {
    let size = format!("{}x{}", width.clamp(320, 7680), height.clamp(240, 4320));
    let _ = call(&["resize", &desktop.id, &size], Duration::from_secs(5));
}

pub fn detach(desktop: &Desktop) {
    let _ = call(&["detach", &desktop.id], Duration::from_secs(5));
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
        let other: Desktop =
            serde_json::from_str(r#"{"id":"d1","display":":5","auth":"/tmp/a"}"#).unwrap();
        assert_eq!(other.xauthority.as_deref(), Some("/tmp/a"));
        let listed: Vec<Listed> =
            serde_json::from_str(r#"[{"id":"d1","size":"1920x1080","started":1,"attached":true}]"#)
                .unwrap();
        assert!(listed[0].attached);
    }
}
