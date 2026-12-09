//! The host's half of the shared clipboard (text and PNG images).
//!
//! - Host to viewer: only while the viewer window has focus. A copy made on
//!   the host while nobody looks at the viewer is sent when the viewer gets
//!   focus again, never in the background.
//! - Viewer to host: what the viewer sends becomes the host's CLIPBOARD,
//!   served by a hidden window of this process.
//! - Password managers mark their copies with `x-kde-passwordManagerHint`
//!   (KeePassXC, KDE) or `CLIPBOARD_MANAGER`-excluded hints; such content is
//!   never sent. The same check runs in the viewer for the other direction.
//!
//! The worker sleeps in `poll` on its X connection and an eventfd.

use crate::link::LinkSender;
use crate::proto;
use crate::wake::{self, Waker};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _, PropMode, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

pub const MAX_BYTES: usize = 16 * 1024 * 1024;
pub const MIME_TEXT: &str = "text/plain;charset=utf-8";
pub const MIME_PNG: &str = "image/png";

/// Targets that mark a copy as secret.
pub const SECRET_HINTS: &[&str] = &[
    "x-kde-passwordManagerHint",
    "x-kde-passwordmanagerhint",
    "application/x-kde-passwordManagerHint",
];

pub fn is_secret(targets: &[String]) -> bool {
    targets.iter().any(|target| {
        SECRET_HINTS
            .iter()
            .any(|hint| target.eq_ignore_ascii_case(hint))
    })
}

/// Pick what to transfer from the offered targets: text first, then PNG.
pub fn choose(targets: &[String]) -> Option<(&'static str, &'static str)> {
    if is_secret(targets) {
        return None;
    }
    for (target, mime) in [
        ("UTF8_STRING", MIME_TEXT),
        ("text/plain;charset=utf-8", MIME_TEXT),
        ("image/png", MIME_PNG),
    ] {
        if targets.iter().any(|offered| offered == target) {
            return Some((target, mime));
        }
    }
    None
}

#[derive(Default)]
struct Shared {
    /// Content from the viewer to put on the host clipboard.
    incoming: Option<(String, Vec<u8>)>,
    focus: Option<bool>,
    stop: bool,
}

#[derive(Clone)]
pub struct HostClipboard {
    shared: Arc<Mutex<Shared>>,
    waker: Waker,
}

impl HostClipboard {
    /// Start the worker; `None` if the display cannot be opened (the
    /// session then runs without a shared clipboard).
    pub fn start(
        display: &str,
        sender: LinkSender,
        focused: Arc<AtomicBool>,
    ) -> Option<HostClipboard> {
        if std::env::var("NIRUREMOTE_CLIPBOARD").is_ok_and(|value| value == "off") {
            return None;
        }
        let waker = Waker::new().ok()?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (conn, screen) = x11rb::connect(Some(display)).ok()?;
        let worker = Worker::new(conn, screen, sender, focused).ok()?;
        let handle = HostClipboard {
            shared: Arc::clone(&shared),
            waker: waker.clone(),
        };
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || worker.run(shared, waker))
            .ok()?;
        Some(handle)
    }

    pub fn set(&self, mime: String, data: Vec<u8>) {
        if data.len() > MAX_BYTES {
            return;
        }
        self.shared.lock().unwrap().incoming = Some((mime, data));
        self.waker.wake();
    }

    pub fn focus_changed(&self, focused: bool) {
        self.shared.lock().unwrap().focus = Some(focused);
        self.waker.wake();
    }

    pub fn stop(&self) {
        self.shared.lock().unwrap().stop = true;
        self.waker.wake();
    }
}

struct Atoms {
    clipboard: u32,
    targets: u32,
    utf8: u32,
    png: u32,
    incr: u32,
    timestamp: u32,
    property: u32,
    text: u32,
    string: u32,
    plain_utf8: u32,
}

struct Reading {
    target: u32,
    mime: &'static str,
    data: Vec<u8>,
    incr: bool,
}

struct Worker {
    conn: RustConnection,
    window: Window,
    atoms: Atoms,
    sender: LinkSender,
    focused: Arc<AtomicBool>,
    /// Our offer when we own CLIPBOARD.
    offer: Option<(String, Vec<u8>)>,
    /// The host's clipboard changed while the viewer had no focus.
    pending: bool,
    reading: Option<Reading>,
    last_sent: u64,
    atom_names: HashMap<u32, String>,
}

fn hash(data: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut hasher);
    hasher.finish()
}

impl Worker {
    fn new(
        conn: RustConnection,
        screen: usize,
        sender: LinkSender,
        focused: Arc<AtomicBool>,
    ) -> Result<Worker, String> {
        let root = conn.setup().roots[screen].root;
        conn.extension_information(xfixes::X11_EXTENSION_NAME)
            .map_err(|error| error.to_string())?
            .ok_or("no XFIXES")?;
        conn.xfixes_query_version(5, 0)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        let window = conn.generate_id().map_err(|error| error.to_string())?;
        conn.create_window(
            0,
            window,
            root,
            -10,
            -10,
            1,
            1,
            0,
            xproto::WindowClass::INPUT_ONLY,
            0,
            &xproto::CreateWindowAux::new().event_mask(xproto::EventMask::PROPERTY_CHANGE),
        )
        .map_err(|error| error.to_string())?;
        let intern = |name: &str| -> Result<u32, String> {
            Ok(conn
                .intern_atom(false, name.as_bytes())
                .map_err(|error| error.to_string())?
                .reply()
                .map_err(|error| error.to_string())?
                .atom)
        };
        let atoms = Atoms {
            clipboard: intern("CLIPBOARD")?,
            targets: intern("TARGETS")?,
            utf8: intern("UTF8_STRING")?,
            png: intern("image/png")?,
            incr: intern("INCR")?,
            timestamp: intern("TIMESTAMP")?,
            property: intern("_NIRUREMOTE_CLIP")?,
            text: intern("TEXT")?,
            string: u32::from(xproto::AtomEnum::STRING),
            plain_utf8: intern("text/plain;charset=utf-8")?,
        };
        conn.xfixes_select_selection_input(
            window,
            atoms.clipboard,
            xfixes::SelectionEventMask::SET_SELECTION_OWNER,
        )
        .map_err(|error| error.to_string())?;
        conn.flush().map_err(|error| error.to_string())?;
        Ok(Worker {
            conn,
            window,
            atoms,
            sender,
            focused,
            offer: None,
            pending: false,
            reading: None,
            last_sent: 0,
            atom_names: HashMap::new(),
        })
    }

    fn run(mut self, shared: Arc<Mutex<Shared>>, waker: Waker) {
        use std::os::fd::AsRawFd;
        loop {
            {
                let mut state = shared.lock().unwrap();
                if state.stop {
                    return;
                }
                if let Some((mime, data)) = state.incoming.take() {
                    self.own(mime, data);
                }
                if let Some(focus) = state.focus.take() {
                    if focus && self.pending {
                        self.pending = false;
                        self.request_targets();
                    }
                }
            }
            loop {
                match self.conn.poll_for_event() {
                    Ok(Some(event)) => self.event(event),
                    Ok(None) => break,
                    Err(_) => return,
                }
            }
            let _ = self.conn.flush();
            let fd = self.conn.stream().as_raw_fd();
            wake::wait(&[fd, waker.fd()], None);
            waker.drain();
        }
    }

    fn atom_name(&mut self, atom: u32) -> String {
        if let Some(name) = self.atom_names.get(&atom) {
            return name.clone();
        }
        let name = self
            .conn
            .get_atom_name(atom)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| String::from_utf8_lossy(&reply.name).into_owned())
            .unwrap_or_default();
        self.atom_names.insert(atom, name.clone());
        name
    }

    fn own(&mut self, mime: String, data: Vec<u8>) {
        self.last_sent = hash(&data);
        self.offer = Some((mime, data));
        let _ =
            self.conn
                .set_selection_owner(self.window, self.atoms.clipboard, x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
    }

    fn request_targets(&mut self) {
        let _ = self.conn.delete_property(self.window, self.atoms.property);
        let _ = self.conn.convert_selection(
            self.window,
            self.atoms.clipboard,
            self.atoms.targets,
            self.atoms.property,
            x11rb::CURRENT_TIME,
        );
        let _ = self.conn.flush();
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::XfixesSelectionNotify(notify) => {
                if notify.owner == self.window || notify.owner == x11rb::NONE {
                    return;
                }
                // Someone on the host copied something new.
                self.offer = None;
                if self.focused.load(Ordering::SeqCst) {
                    self.request_targets();
                } else {
                    self.pending = true;
                }
            }
            Event::SelectionNotify(notify) => {
                if notify.requestor != self.window || notify.property == x11rb::NONE {
                    self.reading = None;
                    return;
                }
                if notify.target == self.atoms.targets {
                    let Some((_, data)) = self.read_property() else {
                        return;
                    };
                    let atoms: Vec<u32> = data
                        .chunks_exact(4)
                        .map(|chunk| u32::from_ne_bytes(chunk.try_into().unwrap()))
                        .collect();
                    let names: Vec<String> =
                        atoms.iter().map(|atom| self.atom_name(*atom)).collect();
                    if let Some((target, mime)) = choose(&names) {
                        let target_atom =
                            atoms[names.iter().position(|name| name == target).unwrap()];
                        self.reading = Some(Reading {
                            target: target_atom,
                            mime,
                            data: Vec::new(),
                            incr: false,
                        });
                        let _ = self.conn.convert_selection(
                            self.window,
                            self.atoms.clipboard,
                            target_atom,
                            self.atoms.property,
                            x11rb::CURRENT_TIME,
                        );
                        let _ = self.conn.flush();
                    }
                    return;
                }
                let Some(reading) = self.reading.as_ref() else {
                    return;
                };
                if notify.target != reading.target {
                    return;
                }
                let Some((kind, data)) = self.read_property() else {
                    self.reading = None;
                    return;
                };
                if kind == self.atoms.incr {
                    if let Some(reading) = self.reading.as_mut() {
                        reading.incr = true;
                    }
                    return;
                }
                let reading = self.reading.take().unwrap();
                self.forward(reading.mime, data);
            }
            Event::PropertyNotify(notify) => {
                if notify.window != self.window
                    || notify.atom != self.atoms.property
                    || notify.state != xproto::Property::NEW_VALUE
                {
                    return;
                }
                let incr = self.reading.as_ref().is_some_and(|reading| reading.incr);
                if !incr {
                    return;
                }
                let Some((_, chunk)) = self.read_property() else {
                    self.reading = None;
                    return;
                };
                let reading = self.reading.as_mut().unwrap();
                if chunk.is_empty() {
                    let reading = self.reading.take().unwrap();
                    self.forward(reading.mime, reading.data);
                } else if reading.data.len() + chunk.len() > MAX_BYTES {
                    self.reading = None;
                } else {
                    reading.data.extend_from_slice(&chunk);
                }
            }
            Event::SelectionRequest(request) => self.serve(request),
            Event::SelectionClear(_) => self.offer = None,
            _ => {}
        }
    }

    /// Read and delete our property (deleting asks an INCR owner for more).
    fn read_property(&self) -> Option<(u32, Vec<u8>)> {
        let reply = self
            .conn
            .get_property(
                true,
                self.window,
                self.atoms.property,
                xproto::AtomEnum::ANY,
                0,
                (MAX_BYTES / 4) as u32,
            )
            .ok()?
            .reply()
            .ok()?;
        let _ = self.conn.flush();
        Some((reply.type_, reply.value))
    }

    fn forward(&mut self, mime: &str, data: Vec<u8>) {
        if data.is_empty() || data.len() > MAX_BYTES || !self.focused.load(Ordering::SeqCst) {
            return;
        }
        let digest = hash(&data);
        if digest == self.last_sent {
            return;
        }
        self.last_sent = digest;
        self.sender.send(proto::clip_frame(mime, &data));
    }

    fn serve(&mut self, request: xproto::SelectionRequestEvent) {
        let property = if request.property == x11rb::NONE {
            request.target
        } else {
            request.property
        };
        let mut answered = false;
        if let Some((mime, data)) = &self.offer {
            let is_text = mime == MIME_TEXT;
            if request.target == self.atoms.targets {
                let mut targets = vec![self.atoms.targets, self.atoms.timestamp];
                if is_text {
                    targets.extend([
                        self.atoms.utf8,
                        self.atoms.plain_utf8,
                        self.atoms.text,
                        self.atoms.string,
                    ]);
                } else {
                    targets.push(self.atoms.png);
                }
                answered = self
                    .conn
                    .change_property32(
                        PropMode::REPLACE,
                        request.requestor,
                        property,
                        xproto::AtomEnum::ATOM,
                        &targets,
                    )
                    .is_ok();
            } else if request.target == self.atoms.timestamp {
                answered = self
                    .conn
                    .change_property32(
                        PropMode::REPLACE,
                        request.requestor,
                        property,
                        xproto::AtomEnum::INTEGER,
                        &[0],
                    )
                    .is_ok();
            } else {
                let fits = data.len() + 1024 < self.conn.maximum_request_bytes();
                let kind = if is_text
                    && [
                        self.atoms.utf8,
                        self.atoms.plain_utf8,
                        self.atoms.text,
                        self.atoms.string,
                    ]
                    .contains(&request.target)
                {
                    Some(if request.target == self.atoms.string {
                        self.atoms.string
                    } else {
                        self.atoms.utf8
                    })
                } else if !is_text && request.target == self.atoms.png {
                    Some(self.atoms.png)
                } else {
                    None
                };
                if let (Some(kind), true) = (kind, fits) {
                    answered = self
                        .conn
                        .change_property8(
                            PropMode::REPLACE,
                            request.requestor,
                            property,
                            kind,
                            data,
                        )
                        .is_ok();
                }
            }
        }
        let notify = xproto::SelectionNotifyEvent {
            response_type: xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if answered { property } else { x11rb::NONE },
        };
        let _ = self.conn.send_event(
            false,
            request.requestor,
            xproto::EventMask::NO_EVENT,
            notify,
        );
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn password_manager_copies_are_never_chosen() {
        assert_eq!(
            choose(&names(&["TARGETS", "UTF8_STRING"])),
            Some(("UTF8_STRING", MIME_TEXT))
        );
        assert_eq!(
            choose(&names(&["UTF8_STRING", "x-kde-passwordManagerHint"])),
            None
        );
        assert_eq!(
            choose(&names(&["image/png", "TARGETS"])),
            Some(("image/png", MIME_PNG))
        );
        assert_eq!(choose(&names(&["TARGETS", "application/x-foo"])), None);
        assert!(is_secret(&names(&["X-KDE-PASSWORDMANAGERHINT"])));
    }
}
