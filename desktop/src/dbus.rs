//! A minimal D-Bus client: SASL EXTERNAL, message headers, and the few body
//! types this program needs. Bodies of forwarded messages are copied
//! verbatim, so only little-endian messages are accepted (every local client
//! on the supported hosts is little-endian).

use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

pub const METHOD_CALL: u8 = 1;
pub const METHOD_RETURN: u8 = 2;
pub const ERROR: u8 = 3;
pub const SIGNAL: u8 = 4;

pub const NO_REPLY_EXPECTED: u8 = 0x1;
pub const NO_AUTO_START: u8 = 0x2;

const MAX_MESSAGE: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct Message {
    pub kind: u8,
    pub flags: u8,
    pub serial: u32,
    pub reply_serial: Option<u32>,
    pub path: Option<String>,
    pub interface: Option<String>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub destination: Option<String>,
    pub sender: Option<String>,
    pub signature: String,
    pub body: Vec<u8>,
}

impl Message {
    pub fn call(destination: &str, path: &str, interface: &str, member: &str) -> Self {
        Self {
            kind: METHOD_CALL,
            destination: Some(destination.into()),
            path: Some(path.into()),
            interface: Some(interface.into()),
            member: Some(member.into()),
            ..Self::default()
        }
    }

    pub fn with_body(mut self, signature: &str, body: Vec<u8>) -> Self {
        self.signature = signature.into();
        self.body = body;
        self
    }

    pub fn error_reply(to: &Message, name: &str, text: &str) -> Self {
        let mut body = Writer::new();
        body.string(text);
        Self {
            kind: ERROR,
            flags: NO_REPLY_EXPECTED,
            reply_serial: Some(to.serial),
            error_name: Some(name.into()),
            destination: to.sender.clone(),
            signature: "s".into(),
            body: body.finish(),
            ..Self::default()
        }
    }

    /// Encode with the given serial.
    pub fn encode(&self, serial: u32) -> Vec<u8> {
        let mut w = Writer::new();
        w.bytes(&[b'l', self.kind, self.flags, 1]);
        w.u32(self.body.len() as u32);
        w.u32(serial);
        let length_at = w.buf.len();
        w.u32(0);
        let start = w.buf.len();
        let field = |w: &mut Writer, code: u8, sig: &str, value: &FieldValue| {
            w.align(8);
            w.byte(code);
            w.signature(sig);
            match value {
                FieldValue::Str(text) => w.string(text),
                FieldValue::Sig(text) => w.signature(text),
                FieldValue::U32(number) => w.u32(*number),
            }
        };
        if let Some(path) = &self.path {
            field(&mut w, 1, "o", &FieldValue::Str(path));
        }
        if let Some(interface) = &self.interface {
            field(&mut w, 2, "s", &FieldValue::Str(interface));
        }
        if let Some(member) = &self.member {
            field(&mut w, 3, "s", &FieldValue::Str(member));
        }
        if let Some(name) = &self.error_name {
            field(&mut w, 4, "s", &FieldValue::Str(name));
        }
        if let Some(reply) = self.reply_serial {
            field(&mut w, 5, "u", &FieldValue::U32(reply));
        }
        if let Some(destination) = &self.destination {
            field(&mut w, 6, "s", &FieldValue::Str(destination));
        }
        if !self.signature.is_empty() {
            field(&mut w, 8, "g", &FieldValue::Sig(&self.signature));
        }
        let fields_len = (w.buf.len() - start) as u32;
        w.buf[length_at..length_at + 4].copy_from_slice(&fields_len.to_le_bytes());
        w.align(8);
        w.buf.extend_from_slice(&self.body);
        w.buf
    }

    /// Decode one complete message (`data` holds exactly one).
    pub fn decode(data: &[u8]) -> Result<Self, String> {
        if data.len() < 16 || data[0] != b'l' {
            return Err("unsupported D-Bus message (not little-endian)".into());
        }
        let u32_at =
            |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        let body_len = u32_at(4) as usize;
        let fields_len = u32_at(12) as usize;
        let header_end = align_up(16 + fields_len, 8);
        if header_end + body_len != data.len() {
            return Err("truncated D-Bus message".into());
        }
        let mut message = Message {
            kind: data[1],
            flags: data[2],
            serial: u32_at(8),
            ..Message::default()
        };
        let mut r = Reader::new(&data[..16 + fields_len], 16);
        while r.pos < 16 + fields_len {
            r.align(8)?;
            let code = r.byte()?;
            let sig = r.signature()?;
            match sig.as_str() {
                "s" | "o" => {
                    let text = r.string()?;
                    match code {
                        1 => message.path = Some(text),
                        2 => message.interface = Some(text),
                        3 => message.member = Some(text),
                        4 => message.error_name = Some(text),
                        6 => message.destination = Some(text),
                        7 => message.sender = Some(text),
                        _ => {}
                    }
                }
                "g" => {
                    let text = r.signature()?;
                    if code == 8 {
                        message.signature = text;
                    }
                }
                "u" => {
                    let number = r.u32()?;
                    match code {
                        5 => message.reply_serial = Some(number),
                        9 if number > 0 => return Err("file descriptors are not supported".into()),
                        _ => {}
                    }
                }
                other => return Err(format!("unexpected header field type {other}")),
            }
        }
        message.body = data[header_end..].to_vec();
        Ok(message)
    }

    pub fn first_string(&self) -> Option<String> {
        if !self.signature.starts_with('s') && !self.signature.starts_with('o') {
            return None;
        }
        Reader::new(&self.body, 0).string().ok()
    }

    pub fn first_u32(&self) -> Option<u32> {
        if !self.signature.starts_with('u') && !self.signature.starts_with('b') {
            return None;
        }
        Reader::new(&self.body, 0).u32().ok()
    }

    /// A `v` reply holding a boolean (Properties.Get).
    pub fn variant_bool(&self) -> Option<bool> {
        if self.signature != "v" {
            return None;
        }
        let mut r = Reader::new(&self.body, 0);
        if r.signature().ok()? != "b" {
            return None;
        }
        Some(r.u32().ok()? != 0)
    }
}

enum FieldValue<'a> {
    Str(&'a str),
    Sig(&'a str),
    U32(u32),
}

fn align_up(value: usize, to: usize) -> usize {
    value.div_ceil(to) * to
}

/// Body writer (little-endian).
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }
    pub fn align(&mut self, to: usize) {
        let target = align_up(self.buf.len(), to);
        self.buf.resize(target, 0);
    }
    pub fn byte(&mut self, value: u8) {
        self.buf.push(value);
    }
    fn bytes(&mut self, value: &[u8]) {
        self.buf.extend_from_slice(value);
    }
    pub fn u32(&mut self, value: u32) {
        self.align(4);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }
    pub fn i32(&mut self, value: i32) {
        self.u32(value as u32);
    }
    pub fn string(&mut self, value: &str) {
        self.u32(value.len() as u32);
        self.buf.extend_from_slice(value.as_bytes());
        self.buf.push(0);
    }
    pub fn signature(&mut self, value: &str) {
        self.buf.push(value.len() as u8);
        self.buf.extend_from_slice(value.as_bytes());
        self.buf.push(0);
    }
    /// An empty array whose elements align to `element_align`.
    pub fn empty_array(&mut self, element_align: usize) {
        self.u32(0);
        self.align(element_align);
    }
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }
    fn align(&mut self, to: usize) -> Result<(), String> {
        self.pos = align_up(self.pos, to);
        if self.pos > self.data.len() {
            return Err("short D-Bus message".into());
        }
        Ok(())
    }
    fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(count)
            .filter(|end| *end <= self.data.len());
        let end = end.ok_or_else(|| "short D-Bus message".to_string())?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }
    fn byte(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32, String> {
        self.align(4)?;
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }
    fn string(&mut self) -> Result<String, String> {
        let len = self.u32()? as usize;
        let bytes = self.take(len + 1)?;
        String::from_utf8(bytes[..len].to_vec()).map_err(|_| "bad UTF-8 in D-Bus string".into())
    }
    fn signature(&mut self) -> Result<String, String> {
        let len = self.byte()? as usize;
        let bytes = self.take(len + 1)?;
        String::from_utf8(bytes[..len].to_vec()).map_err(|_| "bad D-Bus signature".into())
    }
}

/// One connection to a bus.
pub struct Connection {
    stream: UnixStream,
    serial: u32,
    buffer: Vec<u8>,
    /// Messages read while waiting for a reply, kept for `read_some`.
    queued: Vec<Message>,
    pub unique_name: String,
}

fn connect_address(address: &str) -> io::Result<UnixStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no usable D-Bus address");
    for part in address.split(';') {
        let Some(rest) = part.strip_prefix("unix:") else {
            continue;
        };
        for kv in rest.split(',') {
            let result = if let Some(path) = kv.strip_prefix("path=") {
                UnixStream::connect(unescape(path))
            } else if let Some(name) = kv.strip_prefix("abstract=") {
                connect_abstract(&unescape(name))
            } else {
                continue;
            };
            match result {
                Ok(stream) => return Ok(stream),
                Err(error) => last = error,
            }
        }
    }
    Err(last)
}

fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Some(value) = std::str::from_utf8(&bytes[index + 1..index + 3])
                .ok()
                .and_then(|digits| u8::from_str_radix(digits, 16).ok())
            {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn connect_abstract(name: &str) -> io::Result<UnixStream> {
    use std::os::linux::net::SocketAddrExt;
    let address = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
    UnixStream::connect_addr(&address)
}

impl Connection {
    /// Connect, authenticate as this uid and say Hello.
    pub fn open(address: &str, timeout: Duration) -> Result<Self, String> {
        let stream = connect_address(address).map_err(|error| format!("D-Bus connect: {error}"))?;
        stream.set_read_timeout(Some(timeout)).ok();
        stream.set_write_timeout(Some(timeout)).ok();
        let mut connection = Self {
            stream,
            serial: 0,
            buffer: Vec::new(),
            queued: Vec::new(),
            unique_name: String::new(),
        };
        connection.authenticate()?;
        let reply = connection.call(
            Message::call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "Hello",
            ),
            timeout,
        )?;
        connection.unique_name = reply.first_string().unwrap_or_default();
        Ok(connection)
    }

    fn authenticate(&mut self) -> Result<(), String> {
        let uid = crate::util::uid().to_string();
        let line = format!("\0AUTH EXTERNAL {}\r\n", crate::util::hex(uid.as_bytes()));
        self.stream
            .write_all(line.as_bytes())
            .map_err(|error| format!("D-Bus auth: {error}"))?;
        let mut reply = Vec::new();
        let mut byte = [0u8; 1];
        while !reply.ends_with(b"\r\n") {
            match self.stream.read(&mut byte) {
                Ok(1) => reply.push(byte[0]),
                Ok(_) => return Err("D-Bus auth: connection closed".into()),
                Err(error) => return Err(format!("D-Bus auth: {error}")),
            }
            if reply.len() > 512 {
                return Err("D-Bus auth: reply too long".into());
            }
        }
        if !reply.starts_with(b"OK ") {
            return Err("D-Bus auth was rejected".into());
        }
        self.stream
            .write_all(b"BEGIN\r\n")
            .map_err(|error| format!("D-Bus auth: {error}"))
    }

    pub fn fd(&self) -> i32 {
        self.stream.as_raw_fd()
    }

    pub fn set_timeout(&self, timeout: Option<Duration>) {
        self.stream.set_read_timeout(timeout).ok();
    }

    /// Send a message; returns the serial used.
    pub fn send(&mut self, message: &Message) -> Result<u32, String> {
        self.serial = self.serial.wrapping_add(1).max(1);
        let data = message.encode(self.serial);
        self.stream
            .write_all(&data)
            .map_err(|error| format!("D-Bus write: {error}"))?;
        Ok(self.serial)
    }

    /// Take one complete message from the buffer, if there is one.
    fn take_buffered(&mut self) -> Result<Option<Message>, String> {
        if self.buffer.len() < 16 {
            return Ok(None);
        }
        if self.buffer[0] != b'l' {
            return Err("big-endian D-Bus peers are not supported".into());
        }
        let u32_at = |b: &[u8], at: usize| {
            u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]) as usize
        };
        let total = align_up(16 + u32_at(&self.buffer, 12), 8) + u32_at(&self.buffer, 4);
        if total > MAX_MESSAGE {
            return Err("D-Bus message too large".into());
        }
        if self.buffer.len() < total {
            return Ok(None);
        }
        let rest = self.buffer.split_off(total);
        let data = std::mem::replace(&mut self.buffer, rest);
        Message::decode(&data).map(Some)
    }

    /// Read what is available (blocking once) and return complete messages.
    /// An empty vector with `Ok` means a read timeout; EOF is an error.
    pub fn read_some(&mut self) -> Result<Vec<Message>, String> {
        if !self.queued.is_empty() {
            return Ok(std::mem::take(&mut self.queued));
        }
        self.read_socket()
    }

    fn read_socket(&mut self) -> Result<Vec<Message>, String> {
        let mut out = Vec::new();
        while let Some(message) = self.take_buffered()? {
            out.push(message);
        }
        if !out.is_empty() {
            return Ok(out);
        }
        let mut chunk = [0u8; 16384];
        match self.stream.read(&mut chunk) {
            Ok(0) => return Err("D-Bus connection closed".into()),
            Ok(count) => self.buffer.extend_from_slice(&chunk[..count]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(out);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Ok(out),
            Err(error) => return Err(format!("D-Bus read: {error}")),
        }
        while let Some(message) = self.take_buffered()? {
            out.push(message);
        }
        Ok(out)
    }

    /// Messages are waiting that `read_some` returns without reading.
    pub fn has_queued(&self) -> bool {
        !self.queued.is_empty()
    }

    /// Call and wait for the reply; other messages read meanwhile are queued.
    pub fn call(&mut self, message: Message, timeout: Duration) -> Result<Message, String> {
        let serial = self.send(&message)?;
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("D-Bus call timed out".into());
            }
            self.stream.set_read_timeout(Some(left)).ok();
            let mut found = None;
            let mut others = Vec::new();
            for reply in self.read_socket()? {
                if found.is_none()
                    && reply.reply_serial == Some(serial)
                    && (reply.kind == METHOD_RETURN || reply.kind == ERROR)
                {
                    found = Some(reply);
                } else {
                    others.push(reply);
                }
            }
            self.queued.extend(others);
            if let Some(reply) = found {
                if reply.kind == ERROR {
                    let name = reply.error_name.clone().unwrap_or_default();
                    let text = reply.first_string().unwrap_or_default();
                    return Err(format!("{name}: {text}"));
                }
                return Ok(reply);
            }
        }
    }

    pub fn bus_call(
        &mut self,
        member: &str,
        signature: &str,
        body: Vec<u8>,
    ) -> Result<Message, String> {
        let message = Message::call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            member,
        )
        .with_body(signature, body);
        self.call(message, Duration::from_secs(3))
    }

    fn string_arg(text: &str) -> Vec<u8> {
        let mut w = Writer::new();
        w.string(text);
        w.finish()
    }

    /// The unique name owning `name`, without starting it.
    pub fn name_owner(&mut self, name: &str) -> Option<String> {
        let has = self
            .bus_call("NameHasOwner", "s", Self::string_arg(name))
            .ok()?
            .first_u32()?;
        if has == 0 {
            return None;
        }
        self.bus_call("GetNameOwner", "s", Self::string_arg(name))
            .ok()?
            .first_string()
    }

    pub fn add_match(&mut self, rule: &str) -> Result<(), String> {
        self.bus_call("AddMatch", "s", Self::string_arg(rule))
            .map(|_| ())
    }

    /// RequestName with DO_NOT_QUEUE; true when this connection owns it.
    pub fn request_name(&mut self, name: &str) -> Result<bool, String> {
        let mut w = Writer::new();
        w.string(name);
        w.u32(4);
        let reply = self.bus_call("RequestName", "su", w.finish())?;
        Ok(matches!(reply.first_u32(), Some(1) | Some(4)))
    }

    /// Properties.Get of a boolean property.
    pub fn get_bool(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        property: &str,
    ) -> Result<bool, String> {
        let mut w = Writer::new();
        w.string(interface);
        w.string(property);
        let message = Message::call(destination, path, "org.freedesktop.DBus.Properties", "Get")
            .with_body("ss", w.finish());
        let mut message = message;
        message.flags = NO_AUTO_START;
        self.call(message, Duration::from_secs(3))?
            .variant_bool()
            .ok_or_else(|| "unexpected property type".into())
    }

    /// org.freedesktop.Notifications.Notify, only if a server already runs.
    pub fn notify(
        &mut self,
        app: &str,
        icon: &str,
        summary: &str,
        body: &str,
    ) -> Result<(), String> {
        if self.name_owner("org.freedesktop.Notifications").is_none() {
            return Err("no notification server".into());
        }
        let mut w = Writer::new();
        w.string(app);
        w.u32(0);
        w.string(icon);
        w.string(summary);
        w.string(body);
        w.empty_array(4);
        w.empty_array(8);
        w.i32(-1);
        let mut message = Message::call(
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "Notify",
        )
        .with_body("susssasa{sv}i", w.finish());
        message.flags = NO_AUTO_START;
        self.call(message, Duration::from_secs(2)).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut w = Writer::new();
        w.string("hello");
        w.u32(7);
        let mut message = Message::call("a.b", "/a/b", "a.b.C", "Do").with_body("su", w.finish());
        message.flags = NO_AUTO_START;
        let data = message.encode(42);
        let back = Message::decode(&data).unwrap();
        assert_eq!(back.serial, 42);
        assert_eq!(back.kind, METHOD_CALL);
        assert_eq!(back.flags, NO_AUTO_START);
        assert_eq!(back.destination.as_deref(), Some("a.b"));
        assert_eq!(back.path.as_deref(), Some("/a/b"));
        assert_eq!(back.interface.as_deref(), Some("a.b.C"));
        assert_eq!(back.member.as_deref(), Some("Do"));
        assert_eq!(back.signature, "su");
        assert_eq!(back.first_string().as_deref(), Some("hello"));
        assert_eq!(back.body, message.body);
    }

    #[test]
    fn error_reply() {
        let mut call = Message::call("x.y", "/", "x.y", "Prompt");
        call.serial = 9;
        call.sender = Some(":1.5".into());
        let error = Message::error_reply(&call, "org.freedesktop.DBus.Error.AccessDenied", "no");
        let back = Message::decode(&error.encode(3)).unwrap();
        assert_eq!(back.kind, ERROR);
        assert_eq!(back.reply_serial, Some(9));
        assert_eq!(back.destination.as_deref(), Some(":1.5"));
        assert_eq!(back.first_string().as_deref(), Some("no"));
    }

    #[test]
    fn unescapes() {
        assert_eq!(unescape("/tmp/a%2cb"), "/tmp/a,b");
        assert_eq!(unescape("/run/user/1000/bus"), "/run/user/1000/bus");
    }
}
