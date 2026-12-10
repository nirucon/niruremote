//! The attach gate of an own desktop whose lock could not be confirmed.
//!
//! When a desktop is detached, `niruremote-desktop` locks it and checks that
//! the lock screen really holds the pointer and keyboard. If it cannot (an
//! application keeps a grab that NIRULOCK could not break), the desktop is
//! `unverified` and fails closed: before a single frame of it is captured or
//! any input reaches it, `serve` shows this gate instead, a picture it draws
//! itself, and reads the password from the client's key presses. The
//! password is checked by the desktop's supervisor with PAM (through
//! `nirulock --check-password`, the same service the lock screen uses).
//! Only when it is accepted does the normal session start; clipboard, files
//! and audio start after it too.
//!
//! Keys arrive as X keycodes; they are turned into characters with the
//! desktop's own keymap (Shift, AltGr and Caps Lock levels) and composed
//! like a normal X client: dead keys combine with the next key and Compose
//! (Multi_key) sequences work, with the locale's compose table
//! (`crate::compose`).

use crate::codec::VideoEncoder;
use crate::compose::{Compose, Composer};
use crate::convert::{Yuv420, bgrx_to_i420};
use crate::desktop::{self, Desktop};
use crate::link::LinkSender;
use crate::proto::{self, Channel, Frame, InputEvent, Rect, VideoFrame, kind};
use std::fs::File;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

/// Most characters a password may have at the gate.
const MAX_LEN: usize = 256;
/// Wrong passwords before the gate ends the session.
const MAX_FAILURES: u32 = 5;

const SHIFT_L: u32 = 0xffe1;
const SHIFT_R: u32 = 0xffe2;
const CAPS_LOCK: u32 = 0xffe5;
const LEVEL3: [u32; 2] = [0xfe03, 0xff7e]; // ISO_Level3_Shift, Mode_switch
const RETURN: [u32; 2] = [0xff0d, 0xff8d];
const BACKSPACE: u32 = 0xff08;
const ESCAPE: u32 = 0xff1b;

/// The core keymap of the desktop: keysyms per keycode.
pub struct Keymap {
    min: u8,
    per: usize,
    syms: Vec<u32>,
    shift: u8,
    level3: u8,
    caps: bool,
    compose: Composer,
}

/// What one key press means at the gate.
#[derive(Debug, PartialEq, Eq)]
pub enum Key {
    /// Text to add: one character, or what a compose sequence produced.
    Text(String),
    Enter,
    Backspace,
    Clear,
    None,
}

impl Keymap {
    pub fn load(c: &RustConnection) -> Result<Keymap, String> {
        let setup = c.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let map = c
            .get_keyboard_mapping(min, max - min + 1)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        Ok(Keymap::with_composer(
            min,
            map.keysyms_per_keycode as usize,
            map.keysyms,
            Composer::from_locale(),
        ))
    }

    /// A keymap with the built-in compose table.
    pub fn new(min: u8, per: usize, syms: Vec<u32>) -> Keymap {
        Keymap::with_composer(min, per, syms, Composer::builtin())
    }

    pub fn with_composer(min: u8, per: usize, syms: Vec<u32>, compose: Composer) -> Keymap {
        Keymap {
            min,
            per,
            syms,
            shift: 0,
            level3: 0,
            caps: false,
            compose,
        }
    }

    /// Forget a half-typed compose sequence.
    pub fn reset_compose(&mut self) {
        self.compose.reset();
    }

    fn row(&self, keycode: u8) -> &[u32] {
        if self.per == 0 || keycode < self.min {
            return &[];
        }
        let start = (keycode - self.min) as usize * self.per;
        self.syms.get(start..start + self.per).unwrap_or(&[])
    }

    /// Follow one key event; the meaning of a press.
    pub fn event(&mut self, keycode: u8, down: bool) -> Key {
        let row = self.row(keycode).to_vec();
        let base = row.first().copied().unwrap_or(0);
        if base == SHIFT_L || base == SHIFT_R {
            self.shift = if down {
                self.shift.saturating_add(1)
            } else {
                self.shift.saturating_sub(1)
            };
            return Key::None;
        }
        if LEVEL3.contains(&base) {
            self.level3 = if down {
                self.level3.saturating_add(1)
            } else {
                self.level3.saturating_sub(1)
            };
            return Key::None;
        }
        if !down {
            return Key::None;
        }
        if base == CAPS_LOCK {
            self.caps = !self.caps;
            return Key::None;
        }
        let (sym, c) = self.resolve(&row, base);
        // Every other key goes through the compose state first, as in an X
        // client: a dead key or Multi_key starts a sequence, the next keys
        // finish or cancel it (a cancelling key is discarded).
        match self.compose.feed(sym) {
            Compose::Composed(text) => return Key::Text(text),
            Compose::Composing | Compose::Cancelled => return Key::None,
            Compose::Pass => {}
        }
        if RETURN.contains(&base) {
            return Key::Enter;
        }
        if base == BACKSPACE {
            return Key::Backspace;
        }
        if base == ESCAPE {
            return Key::Clear;
        }
        match c {
            Some(c) => Key::Text(c.to_string()),
            None => Key::None,
        }
    }

    /// The keysym a key press produces with the current levels, and its
    /// character if it types one.
    fn resolve(&self, row: &[u32], base: u32) -> (u32, Option<char>) {
        if RETURN.contains(&base) || base == BACKSPACE || base == ESCAPE {
            return (base, None);
        }
        // Keypad digits whatever the Num Lock state of the client.
        if let Some((sym, c)) = row
            .iter()
            .find_map(|sym| keypad_char(*sym).map(|c| (*sym, c)))
        {
            return (sym, Some(c));
        }
        let shift = self.shift > 0;
        let index = if self.level3 > 0 { 4 } else { 0 } + usize::from(shift);
        let mut sym = row.get(index).copied().unwrap_or(0);
        let one_symbol = sym == 0 && shift;
        if one_symbol {
            // One-symbol rows: the shifted letter is the upper case.
            sym = row.get(index - 1).copied().unwrap_or(0);
        }
        let Some(mut c) = keysym_char(sym) else {
            // Dead keys, Multi_key and other keys without text.
            return (sym, None);
        };
        if one_symbol {
            c = c.to_uppercase().next().unwrap_or(c);
        }
        if self.caps && c.is_alphabetic() {
            c = if c.is_lowercase() {
                c.to_uppercase().next().unwrap_or(c)
            } else {
                c.to_lowercase().next().unwrap_or(c)
            };
        }
        (char_keysym(c), Some(c))
    }
}

/// The keysym of a character (Latin-1 directly, else the Unicode range).
fn char_keysym(c: char) -> u32 {
    match u32::from(c) {
        n @ (0x20..=0x7e | 0xa0..=0xff) => n,
        n => 0x0100_0000 + n,
    }
}

fn keypad_char(sym: u32) -> Option<char> {
    match sym {
        0xffb0..=0xffb9 => char::from_digit(sym - 0xffb0, 10),
        0xffaa => Some('*'),
        0xffab => Some('+'),
        0xffad => Some('-'),
        0xffae => Some('.'),
        0xffaf => Some('/'),
        _ => None,
    }
}

/// The character of a keysym (Latin-1 and the Unicode keysym range).
pub fn keysym_char(sym: u32) -> Option<char> {
    match sym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(sym),
        0x0100_0100..=0x0110_ffff => char::from_u32(sym - 0x0100_0000),
        _ => None,
    }
    .filter(|c| !c.is_control())
}

struct Screen {
    width: u32,
    height: u32,
    text: Option<nirukit::text::Text>,
    who: String,
}

impl Screen {
    fn draw(&mut self, typed: usize, status: Option<&str>, picture: &mut Yuv420) {
        let (w, h) = (self.width as i32, self.height as i32);
        let mut canvas = nirukit::canvas::Canvas::new(w, h);
        canvas.fill(nirukit::canvas::Rect::new(0, 0, w, h), 0x0b0b0f);
        if let Some(text) = self.text.as_mut() {
            let px = (h as f32 / 36.0).clamp(14.0, 40.0);
            let big = text.size(px * 1.5);
            let normal = text.size(px);
            let mut y = h / 2 - (px * 5.0) as i32;
            let line = |text: &mut nirukit::text::Text,
                        canvas: &mut nirukit::canvas::Canvas,
                        s: &str,
                        size: nirukit::text::Size,
                        color: u32,
                        y: &mut i32| {
                let width = text.width(s, size);
                text.draw(canvas, (w - width) / 2, *y, s, size, color);
                *y += (px * 2.0) as i32;
            };
            line(text, &mut canvas, "NIRUREMOTE", big, 0xe6e6e6, &mut y);
            line(
                text,
                &mut canvas,
                "This desktop could not be locked when it was left.",
                normal,
                0xc8c8c8,
                &mut y,
            );
            let ask = format!("Type the password of {} and press Enter.", self.who);
            line(text, &mut canvas, &ask, normal, 0xc8c8c8, &mut y);
            let dots = if typed == 0 {
                "_".to_string()
            } else {
                "*".repeat(typed.min(32))
            };
            line(text, &mut canvas, &dots, big, 0xe6e6e6, &mut y);
            if let Some(status) = status {
                line(text, &mut canvas, status, normal, 0xe06c75, &mut y);
            }
        }
        let full = Rect::new(0, 0, self.width, self.height);
        bgrx_to_i420(
            canvas.as_bytes(),
            self.width as usize * 4,
            self.width,
            self.height,
            full,
            picture,
        );
    }
}

/// Wipe a password buffer.
fn wipe(entry: &mut String) {
    // SAFETY: zeroes are valid UTF-8.
    unsafe { entry.as_bytes_mut().fill(0) };
    entry.clear();
}

/// Run the gate until the password is accepted (Ok: the next video frame
/// id) or the session ends (Err: why).
#[allow(clippy::too_many_arguments)]
pub fn run(
    input: &mut File,
    sender: &LinkSender,
    encoder: &mut dyn VideoEncoder,
    width: u32,
    height: u32,
    target: &Desktop,
    x: &RustConnection,
) -> Result<u32, String> {
    let mut keymap = Keymap::load(x)?;
    let who = format!(
        "{} on {}",
        std::env::var("USER").unwrap_or_else(|_| "this account".into()),
        crate::util::hostname()
    );
    let mut screen = Screen {
        width,
        height,
        text: nirukit::look::sans()
            .or_else(|_| nirukit::look::mono())
            .ok(),
        who,
    };
    let mut picture = Yuv420::new(width, height);
    let mut next_id = 1u32;
    let mut entry = String::new();
    let mut status: Option<String> = None;
    let mut failures = 0u32;
    let mut send = |picture: &Yuv420, encoder: &mut dyn VideoEncoder| -> Result<(), String> {
        let encoded = encoder.encode(picture, true)?;
        if encoded.data.is_empty() {
            return Ok(());
        }
        let frame = VideoFrame {
            id: next_id,
            flags: proto::FRAME_KEY,
            captured_ms: crate::util::monotonic_ms(),
            dirty: vec![Rect::new(0, 0, width, height)],
            data: encoded.data,
        };
        next_id = next_id.wrapping_add(1);
        sender.send(Frame::new(
            Channel::Video,
            kind::VIDEO_FRAME,
            frame.encode(),
        ));
        Ok(())
    };
    screen.draw(0, None, &mut picture);
    send(&picture, encoder)?;
    let result = loop {
        let frame = match proto::read_frame(input) {
            Ok(Some(frame)) => frame,
            Ok(None) => break Err("the viewer closed the connection at the password gate".into()),
            Err(error) => break Err(format!("connection lost at the password gate: {error}")),
        };
        let mut redraw = false;
        match (frame.channel, frame.kind) {
            (Channel::Input, _) => {
                if let Ok(InputEvent::Key { keycode, down }) = InputEvent::from_frame(&frame) {
                    match keymap.event(keycode, down) {
                        Key::Text(mut text) => {
                            if entry.chars().count() + text.chars().count() <= MAX_LEN {
                                entry.push_str(&text);
                                redraw = true;
                            }
                            wipe(&mut text);
                        }
                        Key::Backspace => {
                            entry.pop();
                            redraw = true;
                        }
                        Key::Clear => {
                            keymap.reset_compose();
                            wipe(&mut entry);
                            redraw = true;
                        }
                        Key::Enter if !entry.is_empty() => {
                            screen.draw(entry.chars().count(), Some("Checking..."), &mut picture);
                            send(&picture, encoder)?;
                            let checked = desktop::unlock(target, &entry);
                            wipe(&mut entry);
                            keymap.reset_compose();
                            match checked {
                                Ok(()) => break Ok(()),
                                Err(error) => {
                                    failures += 1;
                                    crate::agent::log_line(&format!(
                                        "desktop {} password gate: {error}",
                                        target.id
                                    ));
                                    if failures >= MAX_FAILURES || error.contains("too many") {
                                        break Err(format!("password gate: {error}"));
                                    }
                                    status = Some(error);
                                }
                            }
                            redraw = true;
                        }
                        _ => {}
                    }
                }
            }
            (Channel::Control, kind::PING) => {
                sender.send(Frame::new(Channel::Control, kind::PONG, frame.payload));
            }
            (Channel::Control, kind::BYE) => {
                break Err("the viewer disconnected at the password gate".into());
            }
            (Channel::Video, kind::VIDEO_KEY_REQUEST) => redraw = true,
            // Pointer, clipboard, files, resize: nothing reaches the
            // desktop before the gate is passed.
            _ => {}
        }
        if redraw {
            screen.draw(entry.chars().count(), status.as_deref(), &mut picture);
            send(&picture, encoder)?;
        }
    };
    wipe(&mut entry);
    result.map(|()| next_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Swedish-like core map: keycodes 10.. with 6 syms each.
    fn swedish() -> Keymap {
        let rows: Vec<[u32; 6]> = vec![
            [SHIFT_L, 0, 0, 0, 0, 0],                            // 10
            [0xfe03, 0, 0, 0, 0, 0],                             // 11 AltGr
            [b'a' as u32, b'A' as u32, 0, 0, 0, 0],              // 12
            [b'2' as u32, b'"' as u32, 0, 0, b'@' as u32, 0xbd], // 13
            [0xe5, 0xc5, 0, 0, 0, 0],                            // 14 aring
            [CAPS_LOCK, 0, 0, 0, 0, 0],                          // 15
            [0xff0d, 0, 0, 0, 0, 0],                             // 16 Return
            [0xff9c, 0xffb1, 0, 0, 0, 0],                        // 17 KP_End / KP_1
            [b'q' as u32, 0, 0, 0, 0, 0],                        // 18 one-symbol row
            [0xfe51, 0xfe50, 0, 0, 0, 0],                        // 19 dead keys
            [0xfe57, 0xfe52, 0, 0, 0xfe53, 0],                   // 20 ¨ ^ ~
            [0x20, 0, 0, 0, 0, 0],                               // 21 space
            [0xff1b, 0, 0, 0, 0, 0],                             // 22 Escape
        ];
        Keymap::new(10, 6, rows.into_iter().flatten().collect())
    }

    #[test]
    fn levels_shift_altgr_and_caps() {
        let mut k = swedish();
        assert_eq!(k.event(12, true), Key::Text("a".into()));
        assert_eq!(k.event(10, true), Key::None);
        assert_eq!(k.event(12, true), Key::Text("A".into()));
        assert_eq!(k.event(13, true), Key::Text("\"".into()));
        assert_eq!(k.event(10, false), Key::None);
        assert_eq!(k.event(11, true), Key::None);
        assert_eq!(k.event(13, true), Key::Text("@".into()));
        assert_eq!(k.event(11, false), Key::None);
        assert_eq!(k.event(14, true), Key::Text("å".into()));
        assert_eq!(k.event(15, true), Key::None);
        assert_eq!(k.event(14, true), Key::Text("Å".into()));
        assert_eq!(k.event(13, true), Key::Text("2".into()));
        assert_eq!(k.event(15, true), Key::None);
        assert_eq!(k.event(16, true), Key::Enter);
        assert_eq!(k.event(17, true), Key::Text("1".into()));
        assert_eq!(k.event(10, true), Key::None);
        assert_eq!(k.event(18, true), Key::Text("Q".into()));
        // Releases and dead keys produce nothing.
        assert_eq!(k.event(12, false), Key::None);
        assert_eq!(k.event(200, true), Key::None);
    }

    #[test]
    fn dead_keys_combine_with_the_next_key() {
        let mut k = swedish();
        // dead_acute, a: á; dead_acute twice: ´; Shift+dead key = dead_grave.
        assert_eq!(k.event(19, true), Key::None);
        assert_eq!(k.event(19, false), Key::None);
        assert_eq!(k.event(12, true), Key::Text("á".into()));
        assert_eq!(k.event(19, true), Key::None);
        assert_eq!(k.event(19, true), Key::Text("´".into()));
        assert_eq!(k.event(10, true), Key::None);
        assert_eq!(k.event(19, true), Key::None);
        assert_eq!(k.event(12, true), Key::Text("À".into()));
        assert_eq!(k.event(10, false), Key::None);
        // dead_diaeresis / dead_circumflex / AltGr dead_tilde, then space.
        assert_eq!(k.event(20, true), Key::None);
        assert_eq!(k.event(21, true), Key::Text("\"".into()));
        assert_eq!(k.event(10, true), Key::None);
        assert_eq!(k.event(20, true), Key::None);
        assert_eq!(k.event(10, false), Key::None);
        assert_eq!(k.event(21, true), Key::Text("^".into()));
        assert_eq!(k.event(11, true), Key::None);
        assert_eq!(k.event(20, true), Key::None);
        assert_eq!(k.event(11, false), Key::None);
        assert_eq!(k.event(21, true), Key::Text("~".into()));
        // Caps Lock composes the capital.
        assert_eq!(k.event(15, true), Key::None);
        assert_eq!(k.event(20, true), Key::None);
        assert_eq!(k.event(12, true), Key::Text("Ä".into()));
        assert_eq!(k.event(15, true), Key::None);
        // Escape cancels a pending dead key and is discarded, like X; the
        // next Escape clears.
        assert_eq!(k.event(19, true), Key::None);
        assert_eq!(k.event(22, true), Key::None);
        assert_eq!(k.event(12, true), Key::Text("a".into()));
        assert_eq!(k.event(22, true), Key::Clear);
        // A reset forgets a pending dead key.
        assert_eq!(k.event(19, true), Key::None);
        k.reset_compose();
        assert_eq!(k.event(12, true), Key::Text("a".into()));
    }

    #[test]
    fn keysyms_to_characters() {
        assert_eq!(keysym_char(0x41), Some('A'));
        assert_eq!(keysym_char(0xf6), Some('ö'));
        assert_eq!(keysym_char(0x0100_20ac), Some('€'));
        assert_eq!(keysym_char(0xff08), None);
        assert_eq!(keysym_char(0x1f), None);
    }

    #[test]
    fn the_gate_draws_without_a_font() {
        let mut screen = Screen {
            width: 64,
            height: 48,
            text: None,
            who: "x".into(),
        };
        let mut picture = Yuv420::new(64, 48);
        screen.draw(3, Some("Wrong password"), &mut picture);
    }
}
