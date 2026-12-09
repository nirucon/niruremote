//! Is a detached desktop really locked?
//!
//! Starting the lock screen is not the same as being locked: NIRULOCK fails
//! when another program keeps the pointer or keyboard grab (an application
//! with an open menu), and before 0.3.2 the supervisor still logged "locked
//! on detach". Now it checks, on the desktop's own X server:
//!
//! 1. `_NIRU_LOCK_READY` on the root names a window that exists and is
//!    viewable (NIRULOCK publishes it only after it holds both grabs), and
//! 2. the pointer and the keyboard are both grabbed by someone else: a probe
//!    grab fails with `AlreadyGrabbed`. A probe that succeeds is released at
//!    once and means the lock does not hold the input.
//!
//! The check runs only while a lock is being confirmed (after a detach and
//! at an attach), never while idle.

use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, EventMask, GrabMode, GrabStatus, MapState, Window,
};
use x11rb::rust_connection::{DefaultStream, RustConnection};

const COOKIE_NAME: &[u8] = b"MIT-MAGIC-COOKIE-1";

/// The first MIT-MAGIC-COOKIE-1 in an Xauthority file.
pub fn read_cookie(data: &[u8]) -> Option<Vec<u8>> {
    let mut at = 0usize;
    let field = |at: &mut usize| -> Option<Vec<u8>> {
        let len = u16::from_be_bytes([*data.get(*at)?, *data.get(*at + 1)?]) as usize;
        let start = *at + 2;
        let bytes = data.get(start..start + len)?.to_vec();
        *at = start + len;
        Some(bytes)
    };
    while at + 2 <= data.len() {
        at += 2; // family
        let _address = field(&mut at)?;
        let _number = field(&mut at)?;
        let name = field(&mut at)?;
        let cookie = field(&mut at)?;
        if name == COOKIE_NAME {
            return Some(cookie);
        }
    }
    None
}

/// Connect to the desktop's X server with its own cookie (not through the
/// environment: this runs in a thread of the supervisor).
pub fn connect(display: &str, xauthority: &Path) -> Result<RustConnection, String> {
    let number: u32 = display
        .strip_prefix(':')
        .and_then(|rest| rest.split('.').next())
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("bad display {display:?}"))?;
    let data = fs::read(xauthority).map_err(|error| format!("Xauthority: {error}"))?;
    let cookie = read_cookie(&data).ok_or("no cookie in the Xauthority file")?;
    let socket = UnixStream::connect(format!("/tmp/.X11-unix/X{number}"))
        .map_err(|error| format!("X server {display}: {error}"))?;
    let (stream, _) = DefaultStream::from_unix_stream(socket).map_err(|error| error.to_string())?;
    RustConnection::connect_to_stream_with_auth_info(stream, 0, COOKIE_NAME.to_vec(), cookie)
        .map_err(|error| format!("X server {display}: {error}"))
}

/// What the check saw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
    /// The lock screen is up and holds the pointer and the keyboard.
    Locked,
    NoLockScreen,
    /// The lock screen is ready but the pointer or keyboard is free.
    NotHolding(&'static str),
}

impl Seen {
    pub fn describe(&self) -> String {
        match self {
            Seen::Locked => "the lock screen is up and holds the input".into(),
            Seen::NoLockScreen => "no lock screen became ready".into(),
            Seen::NotHolding(what) => format!("the lock screen does not hold the {what}"),
        }
    }
}

fn ready_window(c: &RustConnection, root: Window) -> Result<Option<Window>, String> {
    let atom = c
        .intern_atom(true, b"_NIRU_LOCK_READY")
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .atom;
    if atom == x11rb::NONE {
        return Ok(None);
    }
    let window = c
        .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .value32()
        .and_then(|mut values| values.next());
    let Some(window) = window else {
        return Ok(None);
    };
    // A killed locker leaves the property behind, not its window.
    let viewable = c
        .get_window_attributes(window)
        .map_err(|e| e.to_string())?
        .reply()
        .is_ok_and(|attributes| attributes.map_state == MapState::VIEWABLE);
    Ok(viewable.then_some(window))
}

/// Look once.
pub fn check(c: &RustConnection) -> Result<Seen, String> {
    let root = c.setup().roots.first().ok_or("no X screen")?.root;
    if ready_window(c, root)?.is_none() {
        return Ok(Seen::NoLockScreen);
    }
    let pointer = c
        .grab_pointer(
            false,
            root,
            EventMask::NO_EVENT,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .status;
    if pointer == GrabStatus::SUCCESS {
        let _ = c.ungrab_pointer(x11rb::CURRENT_TIME);
        let _ = c.flush();
        return Ok(Seen::NotHolding("pointer"));
    }
    let keyboard = c
        .grab_keyboard(
            false,
            root,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?
        .status;
    if keyboard == GrabStatus::SUCCESS {
        let _ = c.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = c.flush();
        return Ok(Seen::NotHolding("keyboard"));
    }
    if pointer != GrabStatus::ALREADY_GRABBED || keyboard != GrabStatus::ALREADY_GRABBED {
        return Ok(Seen::NotHolding("input"));
    }
    Ok(Seen::Locked)
}

/// Look once on a fresh connection.
pub fn check_display(display: &str, xauthority: &Path) -> Result<Seen, String> {
    check(&connect(display, xauthority)?)
}

/// Wait up to `limit` for the desktop to be locked. Ok when it is; the
/// error says what was seen last.
pub fn wait_locked(display: &str, xauthority: &Path, limit: Duration) -> Result<(), String> {
    let deadline = Instant::now() + limit;
    let mut connection = None;
    let mut last = String::from("no lock screen became ready");
    loop {
        if connection.is_none() {
            match connect(display, xauthority) {
                Ok(c) => connection = Some(c),
                Err(error) => last = error,
            }
        }
        if let Some(c) = &connection {
            match check(c) {
                Ok(Seen::Locked) => return Ok(()),
                Ok(seen) => last = seen.describe(),
                Err(error) => {
                    last = error;
                    connection = None;
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(last);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(family: u16, number: &[u8], name: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = family.to_be_bytes().to_vec();
        for field in [&b"host"[..], number, name, data] {
            out.extend_from_slice(&(field.len() as u16).to_be_bytes());
            out.extend_from_slice(field);
        }
        out
    }

    #[test]
    fn the_cookie_is_read_from_an_xauthority_file() {
        let mut file = entry(256, b"5", b"XDM-AUTHORIZATION-1", b"nope");
        file.extend(entry(65535, b"5", COOKIE_NAME, &[1, 2, 3, 4]));
        assert_eq!(read_cookie(&file), Some(vec![1, 2, 3, 4]));
        assert_eq!(read_cookie(&file[..10]), None);
        assert_eq!(read_cookie(&[]), None);
    }

    #[test]
    fn what_was_seen_is_said_plainly() {
        assert!(Seen::NotHolding("pointer").describe().contains("pointer"));
        assert!(Seen::NoLockScreen.describe().contains("no lock screen"));
    }
}
