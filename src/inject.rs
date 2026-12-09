//! Input from the viewer, played into the X session with XTEST on its own
//! connection, so a key press is injected as soon as it is read and never
//! waits for the capture loop.
//!
//! Keys travel as X keycodes (evdev + 8): the same physical key on both
//! ends, interpreted by the host's own keyboard layout. This keeps dead
//! keys, AltGr and modifiers exact when both machines use the same layout
//! (the normal case in one person's fleet). Everything pressed is released
//! when the session ends, so no key or button can stay stuck.
//!
//! A locked screen gets the input like local input: the locker decides.

use crate::proto::InputEvent;
use std::collections::BTreeSet;
use x11rb::connection::Connection;
use x11rb::protocol::xproto;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const BUTTON_PRESS: u8 = 4;
const BUTTON_RELEASE: u8 = 5;
const MOTION_NOTIFY: u8 = 6;

pub struct Injector {
    conn: RustConnection,
    root: xproto::Window,
    origin: (i32, i32),
    keys: BTreeSet<u8>,
    buttons: BTreeSet<u8>,
    enabled: bool,
}

impl Injector {
    pub fn open(display: &str, origin: (i32, i32)) -> Result<Injector, String> {
        let (conn, screen) =
            x11rb::connect(Some(display)).map_err(|error| format!("X11 {display}: {error}"))?;
        let root = conn.setup().roots[screen].root;
        conn.xtest_get_version(2, 2)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| format!("the X server has no XTEST extension: {error}"))?;
        Ok(Injector {
            conn,
            root,
            origin,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            enabled: true,
        })
    }

    /// View-only sessions ignore input.
    pub fn set_enabled(&mut self, enabled: bool) {
        if !enabled {
            self.release_all();
        }
        self.enabled = enabled;
    }

    pub fn set_origin(&mut self, origin: (i32, i32)) {
        self.origin = origin;
    }

    pub fn apply(&mut self, event: InputEvent) {
        if !self.enabled {
            return;
        }
        match event {
            InputEvent::Key { keycode, down } => {
                if keycode < 8 {
                    return;
                }
                if down {
                    self.keys.insert(keycode);
                } else if !self.keys.remove(&keycode) {
                    // Never release what we did not press (a key held on the
                    // host's own keyboard).
                    return;
                }
                self.fake(if down { KEY_PRESS } else { KEY_RELEASE }, keycode, 0, 0);
            }
            InputEvent::Button { button, down } => {
                if button == 0 || button > 32 {
                    return;
                }
                if down {
                    self.buttons.insert(button);
                } else if !self.buttons.remove(&button) {
                    return;
                }
                self.fake(
                    if down { BUTTON_PRESS } else { BUTTON_RELEASE },
                    button,
                    0,
                    0,
                );
            }
            InputEvent::Motion { x, y } => {
                let x = (x + self.origin.0).clamp(0, i16::MAX as i32) as i16;
                let y = (y + self.origin.1).clamp(0, i16::MAX as i32) as i16;
                self.fake(MOTION_NOTIFY, 0, x, y);
            }
            InputEvent::ReleaseAll => self.release_all(),
        }
        let _ = self.conn.flush();
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) {
        let _ = self
            .conn
            .xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, self.root, x, y, 0);
    }

    pub fn release_all(&mut self) {
        for key in std::mem::take(&mut self.keys) {
            self.fake(KEY_RELEASE, key, 0, 0);
        }
        for button in std::mem::take(&mut self.buttons) {
            self.fake(BUTTON_RELEASE, button, 0, 0);
        }
        let _ = self.conn.flush();
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}
