//! The user's real session buses: where the login keyring and the host's
//! notification server live. A desktop has its own private bus; these are the
//! buses outside it.
//!
//! * Debian and Arch: the systemd user bus `$XDG_RUNTIME_DIR/bus`.
//! * Void (no user manager): the bus the graphical login started, read from
//!   the environment of the user's `gnome-keyring-daemon`, `nirunotify` or
//!   `niruwm` processes that do not belong to a NIRUREMOTE desktop.

use crate::dbus::{self, Connection, Message};
use crate::util;
use std::time::Duration;

const SECRETS: &str = "org.freedesktop.secrets";
const DEFAULT_COLLECTION: &str = "/org/freedesktop/secrets/aliases/default";
const COLLECTION_IFACE: &str = "org.freedesktop.Secret.Collection";

/// Candidate bus addresses, most likely first, without duplicates.
pub fn candidate_buses() -> Vec<String> {
    // Tests point this at a private bus so the owner's screen is not used.
    if let Ok(address) = std::env::var("NIRUREMOTE_DESKTOP_HOST_BUS") {
        return vec![address];
    }
    let mut out: Vec<String> = Vec::new();
    if let Ok(runtime) = util::real_runtime_dir() {
        let bus = runtime.join("bus");
        if bus.exists() {
            out.push(format!("unix:path={}", bus.display()));
        }
    }
    let me = util::uid();
    let wanted = ["gnome-keyring-d", "nirunotify", "niruwm", "nirubar"];
    for pid in util::all_pids() {
        let Some(info) = util::proc_info(pid) else {
            continue;
        };
        if info.uid != me || !wanted.contains(&info.comm.as_str()) {
            continue;
        }
        if util::proc_env(pid, "NIRUREMOTE_DESKTOP").is_some() {
            continue;
        }
        for key in ["DBUS_SESSION_BUS_ADDRESS", "DBUS_STARTER_ADDRESS"] {
            if let Some(address) =
                util::proc_env(pid, key).and_then(|value| value.into_string().ok())
            {
                if address.contains("/niruremote-desktop/") {
                    continue;
                }
                if !out.contains(&address) {
                    out.push(address);
                }
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keyring {
    /// The login keyring runs and is unlocked: the desktop shares it.
    Unlocked,
    /// It runs but is locked (nobody logged in with a password since boot).
    Locked,
    /// No Secret Service runs on any of the user's buses.
    Unavailable,
}

impl Keyring {
    pub fn as_str(self) -> &'static str {
        match self {
            Keyring::Unlocked => "unlocked",
            Keyring::Locked => "locked",
            Keyring::Unavailable => "unavailable",
        }
    }
}

/// Find the bus with a running, unlocked Secret Service. Never starts one.
pub fn find_keyring() -> (Keyring, Option<(Connection, String)>) {
    let mut state = Keyring::Unavailable;
    for address in candidate_buses() {
        let Ok(mut connection) = Connection::open(&address, Duration::from_secs(2)) else {
            continue;
        };
        let Some(owner) = connection.name_owner(SECRETS) else {
            continue;
        };
        match connection.get_bool(&owner, DEFAULT_COLLECTION, COLLECTION_IFACE, "Locked") {
            Ok(false) => return (Keyring::Unlocked, Some((connection, owner))),
            _ => state = Keyring::Locked,
        }
    }
    (state, None)
}

/// Show a notification in the user's physical sessions (best effort, never
/// starts a notification server). `NIRUREMOTE_NOTIFY=off` turns it off.
pub fn notify_host(summary: &str, body: &str) {
    if std::env::var("NIRUREMOTE_NOTIFY").is_ok_and(|value| value == "off") {
        return;
    }
    for address in candidate_buses() {
        if let Ok(mut connection) = Connection::open(&address, Duration::from_secs(2)) {
            let _ = connection.notify(
                "NIRUREMOTE",
                "preferences-desktop-remote-desktop",
                summary,
                body,
            );
        }
    }
}

/// `niruremote-desktop secrets-bridge`: started by the desktop's private bus
/// when an application there asks for `org.freedesktop.secrets`. It forwards
/// Secret Service calls to the user's unlocked login keyring, and signals
/// back. It refuses prompts (no unlock dialog ever appears), and when the
/// keyring is locked or absent it does not take the name at all, so
/// applications see "no keyring" instead of a prompt.
pub fn run_bridge() -> Result<(), String> {
    let private_address = std::env::var("DBUS_STARTER_ADDRESS")
        .or_else(|_| std::env::var("DBUS_SESSION_BUS_ADDRESS"))
        .map_err(|_| "secrets-bridge runs from a desktop's private bus".to_string())?;
    if !private_address.contains("/niruremote-desktop/") {
        return Err("secrets-bridge runs only on a NIRUREMOTE desktop bus".into());
    }
    let (state, found) = find_keyring();
    let Some((mut user, owner)) = found else {
        return Err(format!(
            "login keyring is {}; secrets are not available in this desktop",
            state.as_str()
        ));
    };
    let mut private = Connection::open(&private_address, Duration::from_secs(3))?;
    user.add_match(&format!("type='signal',sender='{owner}'"))?;
    user.add_match(&format!(
        "type='signal',sender='org.freedesktop.DBus',member='NameOwnerChanged',arg0='{SECRETS}'"
    ))?;
    if !private.request_name(SECRETS)? {
        return Err("org.freedesktop.secrets is already owned on this bus".into());
    }
    user.set_timeout(None);
    private.set_timeout(None);

    // user-bus serial -> (private sender, private serial)
    let mut pending: std::collections::HashMap<u32, (String, u32)> = Default::default();
    loop {
        let mut fds = [
            libc::pollfd {
                fd: private.fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: user.fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let queued = private.has_queued() || user.has_queued();
        let ready = if queued {
            0
        } else {
            unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) }
        };
        if queued {
            fds[0].revents = i16::from(private.has_queued());
            fds[1].revents = i16::from(user.has_queued());
        }
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err("poll failed".into());
        }
        if fds[0].revents != 0 {
            for message in private.read_some()? {
                if message.kind != dbus::METHOD_CALL {
                    continue;
                }
                let to_us = message.destination.as_deref() == Some(SECRETS)
                    || message.destination.as_deref() == Some(private.unique_name.as_str());
                if !to_us {
                    continue;
                }
                if message.interface.as_deref() == Some("org.freedesktop.Secret.Prompt") {
                    if message.flags & dbus::NO_REPLY_EXPECTED == 0 {
                        let reply = Message::error_reply(
                            &message,
                            "org.freedesktop.DBus.Error.AccessDenied",
                            "keyring prompts are not shown in a NIRUREMOTE desktop",
                        );
                        private.send(&reply)?;
                    }
                    continue;
                }
                let mut forward = message.clone();
                forward.destination = Some(owner.clone());
                forward.sender = None;
                forward.flags = (message.flags & dbus::NO_REPLY_EXPECTED) | dbus::NO_AUTO_START;
                let serial = user.send(&forward)?;
                if message.flags & dbus::NO_REPLY_EXPECTED == 0 {
                    if let Some(sender) = message.sender.clone() {
                        pending.insert(serial, (sender, message.serial));
                    }
                }
            }
        }
        if fds[1].revents != 0 {
            for message in user.read_some()? {
                match message.kind {
                    dbus::METHOD_RETURN | dbus::ERROR => {
                        let Some((sender, serial)) = message
                            .reply_serial
                            .and_then(|reply| pending.remove(&reply))
                        else {
                            continue;
                        };
                        let mut back = message.clone();
                        back.destination = Some(sender);
                        back.reply_serial = Some(serial);
                        back.sender = None;
                        private.send(&back)?;
                    }
                    dbus::SIGNAL => {
                        if message.member.as_deref() == Some("NameOwnerChanged")
                            && message.sender.as_deref() == Some("org.freedesktop.DBus")
                        {
                            // The keyring went away: end; the next request
                            // starts a new bridge that checks again.
                            return Ok(());
                        }
                        if message.sender.as_deref() == Some(owner.as_str()) {
                            let mut signal = message.clone();
                            signal.destination = None;
                            signal.sender = None;
                            private.send(&signal)?;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}
