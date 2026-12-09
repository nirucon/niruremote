//! The environment and files that keep a desktop apart from the user's real
//! session: its own display, runtime directory, session bus, audio server
//! and NIRUWM state directory, while sharing the user's home, configuration
//! and (when unlocked) login keyring.

use crate::util;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

/// Variables never passed from the SSH command into a desktop.
const DROP: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "DBUS_SESSION_BUS_ADDRESS",
    "DBUS_STARTER_ADDRESS",
    "DBUS_STARTER_BUS_TYPE",
    "XDG_SESSION_ID",
    "XDG_SESSION_TYPE",
    "XDG_SESSION_CLASS",
    "XDG_SESSION_DESKTOP",
    "XDG_CURRENT_DESKTOP",
    "XDG_SEAT",
    "XDG_VTNR",
    "XDG_RUNTIME_DIR",
    "XDG_STATE_HOME",
    "DESKTOP_SESSION",
    "SSH_CLIENT",
    "SSH_CONNECTION",
    "SSH_TTY",
    "SSH_ORIGINAL_COMMAND",
    "SSH_AUTH_SOCK",
    "PULSE_SERVER",
    "PULSE_SINK",
    "PIPEWIRE_REMOTE",
    "PIPEWIRE_RUNTIME_DIR",
    "GNOME_KEYRING_CONTROL",
    "NIRU_SESSION_LOG_READY",
    "NIRUX_SESSION_GEN",
    "MOTD_SHOWN",
    "SHLVL",
    "OLDPWD",
    "TERM",
];

const DROP_PREFIXES: &[&str] = &["NIRUWM_", "NIRUREMOTE_DESKTOP", "LC_TERMINAL"];

pub struct Paths {
    pub dir: PathBuf,
    pub run: PathBuf,
    pub real_runtime: PathBuf,
    pub display: String,
    pub xauthority: PathBuf,
}

impl Paths {
    pub fn bus_address(&self) -> String {
        format!("unix:path={}", self.run.join("bus").display())
    }
}

/// Base environment for everything the desktop starts.
pub fn base_env(id: &str, paths: &Paths) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(key, _)| {
            let Some(key) = key.to_str() else {
                return false;
            };
            !DROP.contains(&key) && !DROP_PREFIXES.iter().any(|prefix| key.starts_with(prefix))
        })
        .collect();
    let mut set = |key: &str, value: OsString| {
        env.retain(|(existing, _)| existing != key);
        env.push((key.into(), value));
    };
    set("NIRUREMOTE_DESKTOP", id.into());
    set(
        "NIRUREMOTE_REAL_RUNTIME_DIR",
        paths.real_runtime.clone().into_os_string(),
    );
    set("DISPLAY", paths.display.clone().into());
    set("XAUTHORITY", paths.xauthority.clone().into_os_string());
    set("XDG_RUNTIME_DIR", paths.run.clone().into_os_string());
    set("DBUS_SESSION_BUS_ADDRESS", paths.bus_address().into());
    set("XDG_SESSION_TYPE", "x11".into());
    set("XDG_SESSION_CLASS", "user".into());
    set("PATH", session_path().into());
    // No FUSE mount (gvfsd-fuse) inside the desktop's runtime directory: a
    // mount left by a killed process would keep the directory from going.
    set("GVFS_DISABLE_FUSE", "1".into());
    if std::env::var_os("LANG").is_none() {
        if let Some(lang) = system_lang() {
            set("LANG", lang.into());
        }
    }
    if let Some(agent) = ssh_agent(&paths.real_runtime) {
        set("SSH_AUTH_SOCK", agent.into_os_string());
    }
    env
}

/// Extra variables for the session program only.
pub fn session_env() -> Vec<(OsString, OsString)> {
    let home = util::home();
    let mut env: Vec<(OsString, OsString)> = vec![
        // NIRUWM state (saved session, logs, clipboard history) apart from
        // the physical session's, so neither overwrites the other.
        (
            "XDG_STATE_HOME".into(),
            home.join(".local/state/niruremote-desktop")
                .into_os_string(),
        ),
        // A compositor only costs CPU and bandwidth in a remote desktop;
        // session.conf can still turn it on.
        ("START_PICOM".into(), "0".into()),
        ("WELCOME_NOTIFICATION".into(), "off".into()),
    ];
    // NIRUX counts logins for its automatic rollback. A desktop is not a
    // login: hand the session the generation already marked good, so the
    // count is skipped and the "good" mark is rewritten with the same value.
    if let Some(generation) = nirux_good_generation(&home) {
        env.push(("NIRUX_SESSION_GEN".into(), generation.into()));
    }
    env
}

fn nirux_good_generation(home: &Path) -> Option<String> {
    let data = home.join(".local/share/nirux");
    let good = fs::read_to_string(data.join("session/good"))
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty() && !text.contains('/'));
    good.or_else(|| {
        fs::read_link(data.join("current"))
            .ok()?
            .file_name()?
            .to_str()
            .map(str::to_string)
    })
}

fn session_path() -> String {
    let home = util::home();
    let mut dirs: Vec<String> = vec![home.join(".local/bin").display().to_string()];
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            dirs.push(dir.display().to_string());
        }
    }
    for dir in [
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/local/sbin",
        "/usr/sbin",
        "/sbin",
    ] {
        dirs.push(dir.into());
    }
    let mut out: Vec<String> = Vec::new();
    for dir in dirs {
        if !dir.is_empty() && dir.starts_with('/') && !out.contains(&dir) {
            out.push(dir);
        }
    }
    out.join(":")
}

fn system_lang() -> Option<String> {
    for file in ["/etc/locale.conf", "/etc/default/locale"] {
        if let Ok(text) = fs::read_to_string(file) {
            for line in text.lines() {
                if let Some(value) = line.trim().strip_prefix("LANG=") {
                    let value = value.trim_matches('"');
                    if !value.is_empty() {
                        return Some(value.to_string());
                    }
                }
            }
        }
    }
    None
}

/// The user's SSH agent in the real runtime directory (GNOME Keyring/GCR or
/// OpenSSH agent), so git and ssh in the desktop use the unlocked keys.
fn ssh_agent(real_runtime: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    [
        "gcr/ssh",
        "keyring/ssh",
        "openssh_agent",
        "ssh-agent.socket",
        "ssh-agent",
    ]
    .iter()
    .map(|name| real_runtime.join(name))
    .find(|path| fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket()))
}

/// The private session bus: the standard session services, but the Secret
/// Service and keyring prompters come from this desktop's own service
/// directory, which takes precedence. `org.freedesktop.secrets` starts the
/// bridge to the user's unlocked login keyring; the prompters and a second
/// keyring daemon can never start, so no unlock dialog appears.
pub fn write_bus_config(dir: &Path, run: &Path, exe: &Path) -> Result<PathBuf, String> {
    let services = dir.join("dbus-services");
    fs::create_dir_all(&services).map_err(|error| error.to_string())?;
    let service = |name: &str, exec: &str| format!("[D-BUS Service]\nName={name}\nExec={exec}\n");
    let bridge = format!("{} secrets-bridge", exe.display());
    let files = [
        ("org.freedesktop.secrets", bridge.as_str()),
        ("org.gnome.keyring", "/bin/false"),
        ("org.gnome.keyring.SystemPrompter", "/bin/false"),
        ("org.gnome.keyring.PrivatePrompter", "/bin/false"),
        ("org.freedesktop.impl.portal.Secret", "/bin/false"),
    ];
    for (name, exec) in files {
        fs::write(
            services.join(format!("{name}.service")),
            service(name, exec),
        )
        .map_err(|error| error.to_string())?;
    }
    let config = format!(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<!-- Written by niruremote-desktop: the private session bus of one desktop. -->
<busconfig>
  <type>session</type>
  <keep_umask/>
  <listen>unix:path={run}/bus</listen>
  <auth>EXTERNAL</auth>
  <servicedir>{services}</servicedir>
  <standard_session_servicedirs/>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
  <limit name="max_incoming_bytes">133169152</limit>
  <limit name="max_outgoing_bytes">133169152</limit>
  <limit name="max_message_size">33554432</limit>
</busconfig>
"#,
        run = xml_escape(&run.display().to_string()),
        services = xml_escape(&services.display().to_string()),
    );
    let path = dir.join("bus.conf");
    fs::write(&path, config).map_err(|error| error.to_string())?;
    Ok(path)
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Links in the private runtime directory to the user's systemd manager, so
/// `systemctl --user` keeps working inside the desktop.
pub fn link_shared(run: &Path, real_runtime: &Path) {
    let target = real_runtime.join("systemd");
    if target.exists() {
        let _ = std::os::unix::fs::symlink(&target, run.join("systemd"));
    }
}

/// Is this desktop able to outlive the SSH login that started it?
/// True with a lingering user (systemd or elogind) or another login session.
pub fn persistent() -> bool {
    let user = std::env::var("USER").unwrap_or_default();
    if user.is_empty() {
        return false;
    }
    if std::path::Path::new(&format!("/var/lib/systemd/linger/{user}")).exists()
        || std::path::Path::new(&format!("/var/lib/elogind/linger/{user}")).exists()
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_ssh_and_session_variables() {
        let paths = Paths {
            dir: "/r/niruremote-desktop/0a1b2c3d".into(),
            run: "/r/niruremote-desktop/0a1b2c3d/run".into(),
            real_runtime: "/r".into(),
            display: ":640".into(),
            xauthority: "/r/niruremote-desktop/0a1b2c3d/Xauthority".into(),
        };
        let env = base_env("0a1b2c3d", &paths);
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        assert_eq!(get("DISPLAY").unwrap(), ":640");
        assert_eq!(
            get("XDG_RUNTIME_DIR").unwrap(),
            "/r/niruremote-desktop/0a1b2c3d/run"
        );
        assert_eq!(
            get("DBUS_SESSION_BUS_ADDRESS").unwrap(),
            "unix:path=/r/niruremote-desktop/0a1b2c3d/run/bus"
        );
        assert!(get("SSH_CONNECTION").is_none());
        assert!(get("XDG_SESSION_ID").is_none());
        assert_eq!(env.iter().filter(|(k, _)| k == "DISPLAY").count(), 1);
    }

    #[test]
    fn path_has_local_bin_first() {
        let path = session_path();
        assert!(path.starts_with(&util::home().join(".local/bin").display().to_string()));
        assert!(path.contains("/usr/bin"));
    }
}
