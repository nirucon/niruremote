//! Dead keys and compose sequences for the attach gate.
//!
//! The gate reads the password from the client's key presses, so it must
//! compose them exactly as a normal X client on the desktop would: a dead key
//! (`´ ` ^ ~ ¨` on the Swedish layout) combines with the next key, and a
//! Compose (Multi_key) sequence produces its character. The same rules as
//! NIRULOCK apply (its `src/keyboard.rs`):
//!
//! * the locale's compose table through libxkbcommon, loaded at runtime with
//!   `dlopen`, which reads the same Compose files as libX11;
//! * when libxkbcommon or the table is missing, a built-in table with the
//!   results of libX11's `en_US.UTF-8` table for the five common dead keys.
//!
//! Nothing here logs or keeps key data; output buffers are wiped after use.

use std::ffi::{c_char, c_int, c_void};

/// Result of feeding one keysym.
#[derive(Debug, PartialEq, Eq)]
pub enum Compose {
    /// Not part of a sequence; handle the key normally.
    Pass,
    /// Started or continued a sequence; nothing is typed yet.
    Composing,
    /// A complete sequence produced this text.
    Composed(String),
    /// An invalid continuation: the sequence and the key are discarded, as
    /// libX11 and libxkbcommon do.
    Cancelled,
}

const XK_SPACE: u32 = 0x20;
const DEAD_GRAVE: u32 = 0xfe50;
const DEAD_ACUTE: u32 = 0xfe51;
const DEAD_CIRCUMFLEX: u32 = 0xfe52;
const DEAD_TILDE: u32 = 0xfe53;
const DEAD_DIAERESIS: u32 = 0xfe57;

fn is_modifier(sym: u32) -> bool {
    (0xffe1..=0xffee).contains(&sym)
        || (0xfe01..=0xfe13).contains(&sym)
        || sym == 0xff7e
        || sym == 0xff7f
}

fn is_dead(sym: u32) -> bool {
    (0xfe50..=0xfe8f).contains(&sym)
}

/// The compose state of the gate.
pub struct Composer {
    xkb: Option<XkbCompose>,
    pending: Option<u32>,
}

impl Composer {
    /// The locale's compose table (LC_ALL, LC_CTYPE, LANG, else C, which
    /// libxkbcommon reads as en_US.UTF-8), else en_US.UTF-8's, else the
    /// built-in table.
    pub fn from_locale() -> Composer {
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| "C".into());
        // A locale without a table (a bare SSH environment) still gets the
        // standard UTF-8 table rather than the small built-in one.
        let xkb = XkbCompose::new(&locale).or_else(|| XkbCompose::new("en_US.UTF-8"));
        Composer { xkb, pending: None }
    }

    /// Only the built-in table (tests, and hosts without libxkbcommon).
    pub fn builtin() -> Composer {
        Composer {
            xkb: None,
            pending: None,
        }
    }

    /// Whether the locale's table is in use.
    pub fn uses_locale_table(&self) -> bool {
        self.xkb.is_some()
    }

    pub fn reset(&mut self) {
        self.pending = None;
        if let Some(xkb) = self.xkb.as_mut() {
            xkb.reset();
        }
    }

    pub fn feed(&mut self, sym: u32) -> Compose {
        if let Some(xkb) = self.xkb.as_mut() {
            return xkb.feed(sym);
        }
        if is_modifier(sym) {
            return if self.pending.is_some() {
                Compose::Composing
            } else {
                Compose::Pass
            };
        }
        let Some(dead) = self.pending.take() else {
            if is_dead(sym) {
                self.pending = Some(sym);
                return Compose::Composing;
            }
            return Compose::Pass;
        };
        match builtin_sequence(dead, sym) {
            Some(c) => Compose::Composed(c.to_string()),
            None => Compose::Cancelled,
        }
    }
}

/// The built-in table: dead key + space gives the spacing character libX11
/// gives (`'` for acute, `"` for diaeresis, the literal `` ` ^ ~ `` for the
/// others); the same dead key twice gives the accent itself; dead key + a
/// vowel, `n` or `y` gives the composed Latin-1 letter in either case. Any
/// other key cancels and is discarded.
fn builtin_sequence(dead: u32, sym: u32) -> Option<char> {
    if sym == XK_SPACE {
        return match dead {
            DEAD_GRAVE => Some('`'),
            DEAD_ACUTE => Some('\''),
            DEAD_CIRCUMFLEX => Some('^'),
            DEAD_TILDE => Some('~'),
            DEAD_DIAERESIS => Some('"'),
            _ => None,
        };
    }
    if sym == dead {
        return match dead {
            DEAD_GRAVE => Some('`'),
            DEAD_ACUTE => Some('\u{b4}'),
            DEAD_CIRCUMFLEX => Some('^'),
            DEAD_TILDE => Some('~'),
            DEAD_DIAERESIS => Some('\u{a8}'),
            _ => None,
        };
    }
    let base = char::from_u32(sym).filter(char::is_ascii_alphabetic)?;
    let upper = base.is_ascii_uppercase();
    let composed = match (dead, base.to_ascii_lowercase()) {
        (DEAD_GRAVE, 'a') => 'à',
        (DEAD_GRAVE, 'e') => 'è',
        (DEAD_GRAVE, 'i') => 'ì',
        (DEAD_GRAVE, 'o') => 'ò',
        (DEAD_GRAVE, 'u') => 'ù',
        (DEAD_ACUTE, 'a') => 'á',
        (DEAD_ACUTE, 'e') => 'é',
        (DEAD_ACUTE, 'i') => 'í',
        (DEAD_ACUTE, 'o') => 'ó',
        (DEAD_ACUTE, 'u') => 'ú',
        (DEAD_ACUTE, 'y') => 'ý',
        (DEAD_CIRCUMFLEX, 'a') => 'â',
        (DEAD_CIRCUMFLEX, 'e') => 'ê',
        (DEAD_CIRCUMFLEX, 'i') => 'î',
        (DEAD_CIRCUMFLEX, 'o') => 'ô',
        (DEAD_CIRCUMFLEX, 'u') => 'û',
        (DEAD_TILDE, 'a') => 'ã',
        (DEAD_TILDE, 'n') => 'ñ',
        (DEAD_TILDE, 'o') => 'õ',
        (DEAD_DIAERESIS, 'a') => 'ä',
        (DEAD_DIAERESIS, 'e') => 'ë',
        (DEAD_DIAERESIS, 'i') => 'ï',
        (DEAD_DIAERESIS, 'o') => 'ö',
        (DEAD_DIAERESIS, 'u') => 'ü',
        (DEAD_DIAERESIS, 'y') => 'ÿ',
        _ => return None,
    };
    if !upper {
        return Some(composed);
    }
    // ÿ has no Latin-1 capital; libX11 composes U+0178.
    if composed == 'ÿ' {
        return Some('\u{178}');
    }
    composed.to_uppercase().next()
}

// --- libxkbcommon's compose module through dlopen ---------------------------

type Ptr = *mut c_void;

const XKB_COMPOSE_FEED_ACCEPTED: c_int = 1;
const XKB_COMPOSE_COMPOSING: c_int = 1;
const XKB_COMPOSE_COMPOSED: c_int = 2;
const XKB_COMPOSE_CANCELLED: c_int = 3;

struct XkbCompose {
    context_unref: unsafe extern "C" fn(Ptr),
    table_unref: unsafe extern "C" fn(Ptr),
    state_unref: unsafe extern "C" fn(Ptr),
    feed: unsafe extern "C" fn(Ptr, u32) -> c_int,
    reset: unsafe extern "C" fn(Ptr),
    status: unsafe extern "C" fn(Ptr) -> c_int,
    utf8: unsafe extern "C" fn(Ptr, *mut c_char, usize) -> c_int,
    context: Ptr,
    table: Ptr,
    state: Ptr,
}

fn symbol(handle: Ptr, name: &[u8]) -> Option<Ptr> {
    // SAFETY: a valid handle from dlopen and a NUL-terminated symbol name.
    let sym = unsafe { libc::dlsym(handle, name.as_ptr() as *const c_char) };
    (!sym.is_null()).then_some(sym)
}

/// Reinterpret a symbol address as the function pointer type `T`.
///
/// # Safety
/// `T` must be the C function pointer type of the symbol.
unsafe fn cast<T>(sym: Ptr) -> T {
    assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<Ptr>());
    // SAFETY: same size; the caller guarantees the type.
    unsafe { std::mem::transmute_copy(&sym) }
}

macro_rules! load {
    ($handle:expr, $name:literal) => {{
        let sym = symbol($handle, $name)?;
        // SAFETY: the symbol has the C signature of xkbcommon-compose.h.
        unsafe { cast(sym) }
    }};
}

impl XkbCompose {
    fn new(locale: &str) -> Option<XkbCompose> {
        let handle = [&b"libxkbcommon.so.0\0"[..], &b"libxkbcommon.so\0"[..]]
            .iter()
            .find_map(|name| {
                // SAFETY: a NUL-terminated library name; never closed.
                let h = unsafe {
                    libc::dlopen(
                        name.as_ptr() as *const c_char,
                        libc::RTLD_NOW | libc::RTLD_LOCAL,
                    )
                };
                (!h.is_null()).then_some(h)
            })?;
        let context_new: unsafe extern "C" fn(c_int) -> Ptr = load!(handle, b"xkb_context_new\0");
        let table_new: unsafe extern "C" fn(Ptr, *const c_char, c_int) -> Ptr =
            load!(handle, b"xkb_compose_table_new_from_locale\0");
        let state_new: unsafe extern "C" fn(Ptr, c_int) -> Ptr =
            load!(handle, b"xkb_compose_state_new\0");
        let locale = std::ffi::CString::new(locale).ok()?;
        let mut xkb = XkbCompose {
            context_unref: load!(handle, b"xkb_context_unref\0"),
            table_unref: load!(handle, b"xkb_compose_table_unref\0"),
            state_unref: load!(handle, b"xkb_compose_state_unref\0"),
            feed: load!(handle, b"xkb_compose_state_feed\0"),
            reset: load!(handle, b"xkb_compose_state_reset\0"),
            status: load!(handle, b"xkb_compose_state_get_status\0"),
            utf8: load!(handle, b"xkb_compose_state_get_utf8\0"),
            context: std::ptr::null_mut(),
            table: std::ptr::null_mut(),
            state: std::ptr::null_mut(),
        };
        // SAFETY: plain C calls; every pointer is checked and released in Drop.
        unsafe {
            xkb.context = context_new(0);
            if xkb.context.is_null() {
                return None;
            }
            xkb.table = table_new(xkb.context, locale.as_ptr(), 0);
            if xkb.table.is_null() {
                return None;
            }
            xkb.state = state_new(xkb.table, 0);
            if xkb.state.is_null() {
                return None;
            }
        }
        Some(xkb)
    }

    fn reset(&mut self) {
        // SAFETY: a valid compose state.
        unsafe { (self.reset)(self.state) }
    }

    fn feed(&mut self, sym: u32) -> Compose {
        // SAFETY: a valid compose state and a 64-byte output buffer.
        unsafe {
            if (self.feed)(self.state, sym) != XKB_COMPOSE_FEED_ACCEPTED {
                return Compose::Pass;
            }
            match (self.status)(self.state) {
                XKB_COMPOSE_COMPOSING => Compose::Composing,
                XKB_COMPOSE_CANCELLED => {
                    (self.reset)(self.state);
                    Compose::Cancelled
                }
                XKB_COMPOSE_COMPOSED => {
                    let mut buf = [0u8; 64];
                    let n = (self.utf8)(self.state, buf.as_mut_ptr() as *mut c_char, buf.len());
                    (self.reset)(self.state);
                    let text = usize::try_from(n)
                        .ok()
                        .filter(|n| *n > 0 && *n < buf.len())
                        .and_then(|n| std::str::from_utf8(&buf[..n]).ok())
                        .filter(|s| !s.chars().any(char::is_control))
                        .map(str::to_string);
                    buf.fill(0);
                    // A sequence that gives only a keysym or nothing
                    // printable counts as cancelled.
                    text.map_or(Compose::Cancelled, Compose::Composed)
                }
                _ => Compose::Pass,
            }
        }
    }
}

impl Drop for XkbCompose {
    fn drop(&mut self) {
        // SAFETY: each pointer is owned here and released once.
        unsafe {
            if !self.state.is_null() {
                (self.state_unref)(self.state);
            }
            if !self.table.is_null() {
                (self.table_unref)(self.table);
            }
            if !self.context.is_null() {
                (self.context_unref)(self.context);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(c: &mut Composer, syms: &[u32]) -> String {
        let mut out = String::new();
        for &sym in syms {
            match c.feed(sym) {
                Compose::Pass => out.extend(char::from_u32(sym).filter(|_| sym < 0x100)),
                Compose::Composed(s) => out.push_str(&s),
                Compose::Composing | Compose::Cancelled => {}
            }
        }
        out
    }

    fn cases(c: &mut Composer) {
        let e = u32::from(b'e');
        let big_e = u32::from(b'E');
        assert_eq!(run(c, &[DEAD_ACUTE, e]), "é");
        assert_eq!(run(c, &[DEAD_ACUTE, 0xffe1, big_e]), "É");
        assert_eq!(run(c, &[DEAD_ACUTE, DEAD_ACUTE]), "´");
        assert_eq!(run(c, &[DEAD_GRAVE, DEAD_GRAVE]), "`");
        assert_eq!(run(c, &[DEAD_CIRCUMFLEX, XK_SPACE]), "^");
        assert_eq!(run(c, &[DEAD_TILDE, XK_SPACE]), "~");
        assert_eq!(run(c, &[DEAD_DIAERESIS, DEAD_DIAERESIS]), "¨");
        assert_eq!(run(c, &[DEAD_TILDE, u32::from(b'n')]), "ñ");
        assert_eq!(run(c, &[DEAD_DIAERESIS, u32::from(b'u')]), "ü");
        assert_eq!(run(c, &[u32::from(b'a'), u32::from(b'b')]), "ab");
        // An invalid continuation discards the sequence and the key.
        assert_eq!(run(c, &[DEAD_ACUTE, u32::from(b'1'), u32::from(b'2')]), "2");
    }

    #[test]
    fn builtin_table() {
        cases(&mut Composer::builtin());
    }

    #[test]
    fn locale_table_matches_when_available() {
        let mut c = Composer {
            xkb: XkbCompose::new("en_US.UTF-8"),
            pending: None,
        };
        if !c.uses_locale_table() {
            eprintln!("skip: no libxkbcommon compose table");
            return;
        }
        cases(&mut c);
        // Multi_key sequences only exist in the locale's table.
        assert_eq!(
            run(&mut c, &[0xff20, u32::from(b'o'), u32::from(b'/')]),
            "ø"
        );
    }
}
