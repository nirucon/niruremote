//! Passwords for saved RDP and VNC connections in the freedesktop Secret
//! Service (the login keyring that NIRUX unlocks at login).
//!
//! This is a small hand-written D-Bus client: a Unix socket, EXTERNAL
//! authentication and the handful of Secret Service calls NIRUREMOTE needs.
//! It avoids pulling an async runtime and a crypto stack (zbus,
//! secret-service) into a program that only stores and reads one short
//! string per connection.
//!
//! Rules:
//! - Never cause a prompt. A locked default collection is reported as
//!   `the login keyring is locked`; nothing calls `Unlock` or `Prompt`.
//! - Only items with the attributes `application=niruremote` and
//!   `connection=ID` are created, read or deleted, and only in the default
//!   collection.
//! - Secrets are never logged, printed or put in argv or the environment.
//!   The "plain" session algorithm is used: the secret crosses the user's own
//!   session bus socket unencrypted, exactly like `secret-tool`. Message
//!   buffers that held a secret are overwritten before they are freed (best
//!   effort; Rust strings handed to the caller are not).

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

const SECRETS: &str = "org.freedesktop.secrets";
const SERVICE_PATH: &str = "/org/freedesktop/secrets";
const SERVICE_IFACE: &str = "org.freedesktop.Secret.Service";
const COLLECTION_IFACE: &str = "org.freedesktop.Secret.Collection";
const ITEM_IFACE: &str = "org.freedesktop.Secret.Item";
const SESSION_IFACE: &str = "org.freedesktop.Secret.Session";
const APPLICATION: &str = "niruremote";
const LOCKED: &str = "the login keyring is locked";
const MAX_MESSAGE: usize = 8 * 1024 * 1024;

/// Store (or replace) the password for connection `id`.
pub fn store(id: &str, label: &str, secret: &str) -> Result<(), String> {
    store_at(&session_bus_address()?, id, label, secret)
}

/// The stored password for connection `id`, if there is one.
pub fn lookup(id: &str) -> Result<Option<String>, String> {
    lookup_at(&session_bus_address()?, id)
}

/// Delete the stored password for connection `id` (no error if none).
pub fn delete(id: &str) -> Result<(), String> {
    delete_at(&session_bus_address()?, id)
}

/// Whether a Secret Service is reachable on the session bus (running or
/// activatable). It says nothing about whether the keyring is unlocked.
pub fn available() -> bool {
    session_bus_address()
        .and_then(|address| available_at(&address))
        .unwrap_or(false)
}

fn session_bus_address() -> Result<String, String> {
    if let Ok(address) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        if !address.trim().is_empty() {
            return Ok(address);
        }
    }
    let path = format!("/run/user/{}/bus", crate::util::uid());
    if std::path::Path::new(&path).exists() {
        return Ok(format!("unix:path={path}"));
    }
    Err("no D-Bus session bus (is a desktop session running?)".into())
}

fn attributes(id: &str) -> Value {
    Value::dict_ss(&[("application", APPLICATION), ("connection", id)])
}

fn check_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(format!(
            "invalid connection id {:?}",
            crate::util::sanitize(id)
        ));
    }
    Ok(())
}

pub(crate) fn available_at(address: &str) -> Result<bool, String> {
    let mut bus = Bus::connect(address)?;
    let owned = bus.call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "NameHasOwner",
        vec![Value::Str(SECRETS.into())],
    )?;
    if matches!(owned.first(), Some(Value::Bool(true))) {
        return Ok(true);
    }
    let names = bus.call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "ListActivatableNames",
        vec![],
    )?;
    Ok(match names.first() {
        Some(Value::Array(_, items)) => items
            .iter()
            .any(|item| matches!(item, Value::Str(name) if name == SECRETS)),
        _ => false,
    })
}

pub(crate) fn store_at(address: &str, id: &str, label: &str, secret: &str) -> Result<(), String> {
    check_id(id)?;
    if secret.is_empty() {
        return Err("refusing to store an empty password".into());
    }
    let mut keyring = Keyring::open(address)?;
    let collection = keyring.default_collection()?;
    let properties = Value::Array(
        "{sv}".into(),
        vec![
            Value::Entry(
                Box::new(Value::Str(format!("{ITEM_IFACE}.Label"))),
                Box::new(Value::Variant(Box::new(Value::Str(label.to_string())))),
            ),
            Value::Entry(
                Box::new(Value::Str(format!("{ITEM_IFACE}.Attributes"))),
                Box::new(Value::Variant(Box::new(attributes(id)))),
            ),
        ],
    );
    let secret_struct = Value::Struct(vec![
        Value::Path(keyring.session.clone()),
        Value::bytes(Vec::new()),
        Value::bytes(secret.as_bytes().to_vec()),
        Value::Str("text/plain; charset=utf8".into()),
    ]);
    let reply = keyring.bus.call_secret(
        SECRETS,
        &collection,
        COLLECTION_IFACE,
        "CreateItem",
        vec![properties, secret_struct, Value::Bool(true)],
    )?;
    let prompt = match reply.get(1) {
        Some(Value::Path(path)) => path.clone(),
        _ => return Err("unexpected CreateItem reply from the keyring".into()),
    };
    keyring.close();
    if prompt != "/" {
        // A prompt would mean the keyring wants user interaction; never run it.
        return Err(LOCKED.into());
    }
    Ok(())
}

pub(crate) fn lookup_at(address: &str, id: &str) -> Result<Option<String>, String> {
    check_id(id)?;
    let mut keyring = Keyring::open(address)?;
    let collection = keyring.default_collection()?;
    let items = keyring.search(&collection, id)?;
    let Some(item) = items.first() else {
        keyring.close();
        return Ok(None);
    };
    let session = keyring.session.clone();
    let reply = keyring.bus.call(
        SECRETS,
        item,
        ITEM_IFACE,
        "GetSecret",
        vec![Value::Path(session)],
    );
    keyring.close();
    let mut reply = reply?;
    let Some(Value::Struct(fields)) = reply.get_mut(0) else {
        return Err("unexpected GetSecret reply from the keyring".into());
    };
    let Some(Value::Array(_, bytes)) = fields.get_mut(2) else {
        return Err("unexpected GetSecret reply from the keyring".into());
    };
    let raw: Vec<u8> = bytes
        .iter()
        .map(|value| match value {
            Value::Byte(byte) => *byte,
            _ => 0,
        })
        .collect();
    bytes.iter_mut().for_each(|value| *value = Value::Byte(0));
    String::from_utf8(raw)
        .map(Some)
        .map_err(|_| "the stored password is not valid UTF-8".into())
}

pub(crate) fn delete_at(address: &str, id: &str) -> Result<(), String> {
    check_id(id)?;
    let mut keyring = Keyring::open(address)?;
    let collection = keyring.default_collection()?;
    let items = keyring.search(&collection, id)?;
    for item in &items {
        let reply = keyring
            .bus
            .call(SECRETS, item, ITEM_IFACE, "Delete", vec![])?;
        if !matches!(reply.first(), Some(Value::Path(path)) if path == "/") {
            keyring.close();
            return Err(LOCKED.into());
        }
    }
    keyring.close();
    Ok(())
}

/// An open Secret Service session on a bus connection.
struct Keyring {
    bus: Bus,
    session: String,
}

impl Keyring {
    fn open(address: &str) -> Result<Self, String> {
        let mut bus = Bus::connect(address)?;
        let reply = bus
            .call(
                SECRETS,
                SERVICE_PATH,
                SERVICE_IFACE,
                "OpenSession",
                vec![
                    Value::Str("plain".into()),
                    Value::Variant(Box::new(Value::Str(String::new()))),
                ],
            )
            .map_err(|error| format!("Secret Service unavailable: {error}"))?;
        let session = match reply.get(1) {
            Some(Value::Path(path)) => path.clone(),
            _ => return Err("unexpected OpenSession reply from the keyring".into()),
        };
        Ok(Self { bus, session })
    }

    /// The default collection, refusing (never unlocking) when it is locked.
    fn default_collection(&mut self) -> Result<String, String> {
        let reply = self.bus.call(
            SECRETS,
            SERVICE_PATH,
            SERVICE_IFACE,
            "ReadAlias",
            vec![Value::Str("default".into())],
        )?;
        let path = match reply.first() {
            Some(Value::Path(path)) => path.clone(),
            _ => return Err("unexpected ReadAlias reply from the keyring".into()),
        };
        if path == "/" {
            return Err("there is no default keyring".into());
        }
        let reply = self.bus.call(
            SECRETS,
            &path,
            "org.freedesktop.DBus.Properties",
            "Get",
            vec![
                Value::Str(COLLECTION_IFACE.into()),
                Value::Str("Locked".into()),
            ],
        )?;
        match reply.first() {
            Some(Value::Variant(inner)) => match inner.as_ref() {
                Value::Bool(false) => Ok(path),
                Value::Bool(true) => Err(LOCKED.into()),
                _ => Err("unexpected Locked property from the keyring".into()),
            },
            _ => Err("unexpected Locked property from the keyring".into()),
        }
    }

    fn search(&mut self, collection: &str, id: &str) -> Result<Vec<String>, String> {
        let reply = self.bus.call(
            SECRETS,
            collection,
            COLLECTION_IFACE,
            "SearchItems",
            vec![attributes(id)],
        )?;
        match reply.first() {
            Some(Value::Array(_, items)) => Ok(items
                .iter()
                .filter_map(|item| match item {
                    Value::Path(path) => Some(path.clone()),
                    _ => None,
                })
                .collect()),
            _ => Err("unexpected SearchItems reply from the keyring".into()),
        }
    }

    fn close(&mut self) {
        let session = self.session.clone();
        let _ = self
            .bus
            .call(SECRETS, &session, SESSION_IFACE, "Close", vec![]);
    }
}

// ---------------------------------------------------------------------------
// Minimal D-Bus wire protocol.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Byte(u8),
    Bool(bool),
    U32(u32),
    /// Any other fixed-size number (n, q, i, x, t, d, h), kept as raw bits.
    Number(u64),
    Str(String),
    Path(String),
    Signature(String),
    /// Element signature and elements.
    Array(String, Vec<Value>),
    Struct(Vec<Value>),
    Entry(Box<Value>, Box<Value>),
    Variant(Box<Value>),
}

impl Value {
    fn bytes(bytes: Vec<u8>) -> Value {
        Value::Array("y".into(), bytes.into_iter().map(Value::Byte).collect())
    }

    fn dict_ss(pairs: &[(&str, &str)]) -> Value {
        Value::Array(
            "{ss}".into(),
            pairs
                .iter()
                .map(|(key, value)| {
                    Value::Entry(
                        Box::new(Value::Str((*key).into())),
                        Box::new(Value::Str((*value).into())),
                    )
                })
                .collect(),
        )
    }

    fn signature(&self) -> String {
        match self {
            Value::Byte(_) => "y".into(),
            Value::Bool(_) => "b".into(),
            Value::U32(_) => "u".into(),
            Value::Number(_) => "t".into(),
            Value::Str(_) => "s".into(),
            Value::Path(_) => "o".into(),
            Value::Signature(_) => "g".into(),
            Value::Array(element, _) => format!("a{element}"),
            Value::Struct(fields) => {
                let inner: String = fields.iter().map(Value::signature).collect();
                format!("({inner})")
            }
            Value::Entry(key, value) => format!("{{{}{}}}", key.signature(), value.signature()),
            Value::Variant(_) => "v".into(),
        }
    }
}

fn alignment(code: u8) -> usize {
    match code {
        b'y' | b'g' | b'v' => 1,
        b'n' | b'q' => 2,
        b'b' | b'i' | b'u' | b's' | b'o' | b'a' | b'h' => 4,
        _ => 8,
    }
}

/// Split the first complete type off a signature.
fn split_type(signature: &str) -> Result<(&str, &str), String> {
    let bytes = signature.as_bytes();
    let mut index = 0;
    let mut depth = 0i32;
    loop {
        let Some(&code) = bytes.get(index) else {
            return Err("truncated D-Bus signature".into());
        };
        index += 1;
        match code {
            b'a' => continue,
            b'(' | b'{' => depth += 1,
            b')' | b'}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Ok((&signature[..index], &signature[index..]));
        }
        if depth < 0 {
            return Err("bad D-Bus signature".into());
        }
    }
}

struct Encoder {
    buffer: Vec<u8>,
}

impl Encoder {
    fn pad(&mut self, align: usize) {
        while self.buffer.len() % align != 0 {
            self.buffer.push(0);
        }
    }

    fn u32(&mut self, value: u32) {
        self.pad(4);
        self.buffer.extend_from_slice(&value.to_le_bytes());
    }

    fn string(&mut self, value: &str) {
        self.u32(value.len() as u32);
        self.buffer.extend_from_slice(value.as_bytes());
        self.buffer.push(0);
    }

    fn signature(&mut self, value: &str) {
        self.buffer.push(value.len() as u8);
        self.buffer.extend_from_slice(value.as_bytes());
        self.buffer.push(0);
    }

    fn value(&mut self, value: &Value) {
        match value {
            Value::Byte(byte) => self.buffer.push(*byte),
            Value::Bool(flag) => self.u32(u32::from(*flag)),
            Value::U32(number) => self.u32(*number),
            Value::Number(number) => {
                self.pad(8);
                self.buffer.extend_from_slice(&number.to_le_bytes());
            }
            Value::Str(text) | Value::Path(text) => self.string(text),
            Value::Signature(text) => self.signature(text),
            Value::Array(element, items) => {
                self.pad(4);
                let length_at = self.buffer.len();
                self.buffer.extend_from_slice(&[0; 4]);
                self.pad(alignment(element.as_bytes()[0]));
                let start = self.buffer.len();
                for item in items {
                    self.value(item);
                }
                let length = (self.buffer.len() - start) as u32;
                self.buffer[length_at..length_at + 4].copy_from_slice(&length.to_le_bytes());
            }
            Value::Struct(fields) => {
                self.pad(8);
                for field in fields {
                    self.value(field);
                }
            }
            Value::Entry(key, value) => {
                self.pad(8);
                self.value(key);
                self.value(value);
            }
            Value::Variant(inner) => {
                self.signature(&inner.signature());
                self.value(inner);
            }
        }
    }
}

struct Decoder<'a> {
    data: &'a [u8],
    position: usize,
    big_endian: bool,
}

impl Decoder<'_> {
    fn align(&mut self, align: usize) -> Result<(), String> {
        let next = self.position.div_ceil(align) * align;
        if next > self.data.len() {
            return Err("truncated D-Bus message".into());
        }
        self.position = next;
        Ok(())
    }

    fn take(&mut self, count: usize) -> Result<&[u8], String> {
        let end = self
            .position
            .checked_add(count)
            .filter(|end| *end <= self.data.len())
            .ok_or("truncated D-Bus message")?;
        let slice = &self.data[self.position..end];
        self.position = end;
        Ok(slice)
    }

    fn u32(&mut self) -> Result<u32, String> {
        self.align(4)?;
        let big_endian = self.big_endian;
        let bytes: [u8; 4] = self.take(4)?.try_into().unwrap_or([0; 4]);
        Ok(if big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    fn string(&mut self, length: usize) -> Result<String, String> {
        let text = String::from_utf8(self.take(length)?.to_vec())
            .map_err(|_| "invalid UTF-8 in a D-Bus string")?;
        self.take(1)?;
        Ok(text)
    }

    fn values(&mut self, signature: &str) -> Result<Vec<Value>, String> {
        let mut rest = signature;
        let mut values = Vec::new();
        while !rest.is_empty() {
            let (first, tail) = split_type(rest)?;
            values.push(self.value(first, 0)?);
            rest = tail;
        }
        Ok(values)
    }

    fn value(&mut self, signature: &str, depth: usize) -> Result<Value, String> {
        if depth > 32 {
            return Err("D-Bus value nested too deeply".into());
        }
        let code = signature.as_bytes()[0];
        Ok(match code {
            b'y' => Value::Byte(self.take(1)?[0]),
            b'b' => Value::Bool(self.u32()? != 0),
            b'u' => Value::U32(self.u32()?),
            b'i' | b'h' => Value::Number(u64::from(self.u32()?)),
            b'n' | b'q' => {
                self.align(2)?;
                let bytes: [u8; 2] = self.take(2)?.try_into().unwrap_or([0; 2]);
                Value::Number(u64::from(if self.big_endian {
                    u16::from_be_bytes(bytes)
                } else {
                    u16::from_le_bytes(bytes)
                }))
            }
            b'x' | b't' | b'd' => {
                self.align(8)?;
                let bytes: [u8; 8] = self.take(8)?.try_into().unwrap_or([0; 8]);
                Value::Number(if self.big_endian {
                    u64::from_be_bytes(bytes)
                } else {
                    u64::from_le_bytes(bytes)
                })
            }
            b's' | b'o' => {
                let length = self.u32()? as usize;
                let text = self.string(length)?;
                if code == b's' {
                    Value::Str(text)
                } else {
                    Value::Path(text)
                }
            }
            b'g' => {
                let length = usize::from(self.take(1)?[0]);
                Value::Signature(self.string(length)?)
            }
            b'v' => {
                let length = usize::from(self.take(1)?[0]);
                let inner = self.string(length)?;
                let (first, rest) = split_type(&inner)?;
                if !rest.is_empty() {
                    return Err("bad D-Bus variant signature".into());
                }
                Value::Variant(Box::new(self.value(first, depth + 1)?))
            }
            b'a' => {
                let length = self.u32()? as usize;
                let element = &signature[1..];
                self.align(alignment(element.as_bytes()[0]))?;
                let end = self
                    .position
                    .checked_add(length)
                    .filter(|end| *end <= self.data.len())
                    .ok_or("truncated D-Bus array")?;
                let mut items = Vec::new();
                while self.position < end {
                    items.push(self.value(element, depth + 1)?);
                }
                Value::Array(element.to_string(), items)
            }
            b'(' | b'{' => {
                self.align(8)?;
                let inner = &signature[1..signature.len() - 1];
                let mut rest = inner;
                let mut fields = Vec::new();
                while !rest.is_empty() {
                    let (first, tail) = split_type(rest)?;
                    fields.push(self.value(first, depth + 1)?);
                    rest = tail;
                }
                if code == b'{' {
                    let mut fields = fields.into_iter();
                    match (fields.next(), fields.next(), fields.next()) {
                        (Some(key), Some(value), None) => {
                            Value::Entry(Box::new(key), Box::new(value))
                        }
                        _ => return Err("bad D-Bus dict entry".into()),
                    }
                } else {
                    Value::Struct(fields)
                }
            }
            _ => return Err(format!("unsupported D-Bus type {}", code as char)),
        })
    }
}

const METHOD_CALL: u8 = 1;
const METHOD_RETURN: u8 = 2;
const ERROR: u8 = 3;

struct Bus {
    stream: UnixStream,
    serial: u32,
}

impl Bus {
    fn connect(address: &str) -> Result<Self, String> {
        let mut last_error = String::from("unsupported D-Bus address");
        for entry in address.split(';') {
            match Self::connect_one(entry) {
                Ok(bus) => return Ok(bus),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    }

    fn connect_one(entry: &str) -> Result<Self, String> {
        let Some(params) = entry.strip_prefix("unix:") else {
            return Err("only unix: D-Bus addresses are supported".into());
        };
        let mut stream = None;
        for param in params.split(',') {
            if let Some(path) = param.strip_prefix("path=") {
                stream = Some(
                    UnixStream::connect(unescape(path))
                        .map_err(|error| format!("D-Bus session bus: {error}"))?,
                );
            } else if let Some(name) = param.strip_prefix("abstract=") {
                use std::os::linux::net::SocketAddrExt;
                let address = std::os::unix::net::SocketAddr::from_abstract_name(unescape(name))
                    .map_err(|error| format!("D-Bus session bus: {error}"))?;
                stream = Some(
                    UnixStream::connect_addr(&address)
                        .map_err(|error| format!("D-Bus session bus: {error}"))?,
                );
            }
        }
        let stream = stream.ok_or("unsupported D-Bus address")?;
        let timeout = Some(Duration::from_secs(15));
        stream
            .set_read_timeout(timeout)
            .and_then(|_| stream.set_write_timeout(timeout))
            .map_err(|error| format!("D-Bus session bus: {error}"))?;
        let mut bus = Self { stream, serial: 0 };
        bus.authenticate()?;
        bus.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
            vec![],
        )?;
        Ok(bus)
    }

    fn authenticate(&mut self) -> Result<(), String> {
        let uid: String = crate::util::uid()
            .to_string()
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let hello = format!("\0AUTH EXTERNAL {uid}\r\n");
        self.stream
            .write_all(hello.as_bytes())
            .map_err(|error| format!("D-Bus auth: {error}"))?;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while !line.ends_with(b"\r\n") {
            if line.len() > 512 {
                return Err("D-Bus auth: reply too long".into());
            }
            self.stream
                .read_exact(&mut byte)
                .map_err(|error| format!("D-Bus auth: {error}"))?;
            line.push(byte[0]);
        }
        if !line.starts_with(b"OK ") {
            return Err("D-Bus auth: the session bus refused EXTERNAL authentication".into());
        }
        self.stream
            .write_all(b"BEGIN\r\n")
            .map_err(|error| format!("D-Bus auth: {error}"))
    }

    fn call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        args: Vec<Value>,
    ) -> Result<Vec<Value>, String> {
        self.call_inner(destination, path, interface, member, args, false)
    }

    /// A call whose arguments contain a secret: the request buffer is
    /// overwritten after it is sent.
    fn call_secret(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        args: Vec<Value>,
    ) -> Result<Vec<Value>, String> {
        self.call_inner(destination, path, interface, member, args, true)
    }

    fn call_inner(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        mut args: Vec<Value>,
        secret: bool,
    ) -> Result<Vec<Value>, String> {
        self.serial = self.serial.wrapping_add(1).max(1);
        let serial = self.serial;
        let mut message = encode_call(serial, destination, path, interface, member, &args);
        if secret {
            wipe_values(&mut args);
        }
        let written = self.stream.write_all(&message);
        if secret {
            message.fill(0);
        }
        written.map_err(|error| format!("D-Bus write: {error}"))?;
        loop {
            let mut raw = self.read_message()?;
            let parsed = parse_message(&raw);
            raw.fill(0);
            let reply = parsed?;
            if reply.reply_serial != Some(serial) {
                continue;
            }
            match reply.kind {
                METHOD_RETURN => return Ok(reply.body),
                ERROR => {
                    let text = match reply.body.first() {
                        Some(Value::Str(text)) => format!(": {}", crate::util::sanitize(text)),
                        _ => String::new(),
                    };
                    return Err(format!(
                        "{}{text}",
                        crate::util::sanitize(&reply.error.unwrap_or_default())
                    ));
                }
                _ => continue,
            }
        }
    }

    fn read_message(&mut self) -> Result<Vec<u8>, String> {
        let mut fixed = [0u8; 16];
        self.stream
            .read_exact(&mut fixed)
            .map_err(|error| format!("D-Bus read: {error}"))?;
        let read_u32 = |bytes: &[u8]| -> u32 {
            let array: [u8; 4] = bytes.try_into().unwrap_or([0; 4]);
            if fixed[0] == b'B' {
                u32::from_be_bytes(array)
            } else {
                u32::from_le_bytes(array)
            }
        };
        let body_length = read_u32(&fixed[4..8]) as usize;
        let fields_length = read_u32(&fixed[12..16]) as usize;
        let header_length = (16 + fields_length).div_ceil(8) * 8;
        let total = header_length
            .checked_add(body_length)
            .filter(|total| *total <= MAX_MESSAGE)
            .ok_or("D-Bus message too large")?;
        let mut message = vec![0u8; total];
        message[..16].copy_from_slice(&fixed);
        self.stream
            .read_exact(&mut message[16..])
            .map_err(|error| format!("D-Bus read: {error}"))?;
        Ok(message)
    }
}

fn wipe_values(values: &mut [Value]) {
    for value in values {
        match value {
            Value::Byte(byte) => *byte = 0,
            Value::Array(_, items) | Value::Struct(items) => wipe_values(items),
            _ => {}
        }
    }
}

/// D-Bus addresses percent-escape bytes outside a safe set.
fn unescape(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if let Some(byte) = value
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn encode_call(
    serial: u32,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    args: &[Value],
) -> Vec<u8> {
    let mut body = Encoder { buffer: Vec::new() };
    for arg in args {
        body.value(arg);
    }
    let signature: String = args.iter().map(Value::signature).collect();
    let mut fields = vec![
        (1u8, Value::Path(path.into())),
        (2, Value::Str(interface.into())),
        (3, Value::Str(member.into())),
        (6, Value::Str(destination.into())),
    ];
    if !signature.is_empty() {
        fields.push((8, Value::Signature(signature)));
    }
    let header_fields = Value::Array(
        "(yv)".into(),
        fields
            .into_iter()
            .map(|(code, value)| {
                Value::Struct(vec![Value::Byte(code), Value::Variant(Box::new(value))])
            })
            .collect(),
    );
    let mut message = Encoder { buffer: Vec::new() };
    message.buffer.extend_from_slice(&[b'l', METHOD_CALL, 0, 1]);
    message
        .buffer
        .extend_from_slice(&(body.buffer.len() as u32).to_le_bytes());
    message.buffer.extend_from_slice(&serial.to_le_bytes());
    message.value(&header_fields);
    message.pad(8);
    message.buffer.extend_from_slice(&body.buffer);
    body.buffer.fill(0);
    message.buffer
}

struct Message {
    kind: u8,
    reply_serial: Option<u32>,
    error: Option<String>,
    body: Vec<Value>,
}

fn parse_message(raw: &[u8]) -> Result<Message, String> {
    if raw.len() < 16 || raw[3] != 1 {
        return Err("bad D-Bus message".into());
    }
    let big_endian = match raw[0] {
        b'l' => false,
        b'B' => true,
        _ => return Err("bad D-Bus endianness".into()),
    };
    let mut decoder = Decoder {
        data: raw,
        position: 12,
        big_endian,
    };
    let fields = decoder.value("a(yv)", 0)?;
    decoder.align(8)?;
    let mut message = Message {
        kind: raw[1],
        reply_serial: None,
        error: None,
        body: Vec::new(),
    };
    let mut signature = String::new();
    if let Value::Array(_, fields) = fields {
        for field in fields {
            let Value::Struct(parts) = field else {
                continue;
            };
            match (parts.first(), parts.get(1)) {
                (Some(Value::Byte(4)), Some(Value::Variant(value))) => {
                    if let Value::Str(name) = value.as_ref() {
                        message.error = Some(name.clone());
                    }
                }
                (Some(Value::Byte(5)), Some(Value::Variant(value))) => {
                    if let Value::U32(serial) = value.as_ref() {
                        message.reply_serial = Some(*serial);
                    }
                }
                (Some(Value::Byte(8)), Some(Value::Variant(value))) => {
                    if let Value::Signature(text) = value.as_ref() {
                        signature = text.clone();
                    }
                }
                _ => {}
            }
        }
    }
    // Only replies are decoded; signals and other traffic are skipped.
    if matches!(message.kind, METHOD_RETURN | ERROR) {
        message.body = decoder.values(&signature)?;
    }
    Ok(message)
}

/// Attributes of a stored item.
#[cfg(test)]
fn attribute_map(id: &str) -> std::collections::BTreeMap<String, String> {
    std::collections::BTreeMap::from([
        ("application".to_string(), APPLICATION.to_string()),
        ("connection".to_string(), id.to_string()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};

    #[test]
    fn signatures_split_and_round_trip() {
        assert_eq!(split_type("a{sv}b").unwrap(), ("a{sv}", "b"));
        assert_eq!(split_type("(oayays)").unwrap(), ("(oayays)", ""));
        assert!(split_type("a").is_err());
        let value = Value::Struct(vec![
            Value::Path("/a/b".into()),
            Value::bytes(vec![]),
            Value::bytes(b"pw".to_vec()),
            Value::Str("text/plain".into()),
        ]);
        assert_eq!(value.signature(), "(oayays)");
        let dict = Value::Array(
            "{sv}".into(),
            vec![Value::Entry(
                Box::new(Value::Str("k".into())),
                Box::new(Value::Variant(Box::new(attributes("x")))),
            )],
        );
        for original in [value, dict, Value::Bool(true), Value::U32(7)] {
            let mut encoder = Encoder { buffer: Vec::new() };
            encoder.value(&original);
            let mut decoder = Decoder {
                data: &encoder.buffer,
                position: 0,
                big_endian: false,
            };
            let decoded = decoder.value(&original.signature(), 0).unwrap();
            assert_eq!(decoded, original);
        }
    }

    #[test]
    fn call_messages_parse_back() {
        let raw = encode_call(
            9,
            SECRETS,
            SERVICE_PATH,
            SERVICE_IFACE,
            "ReadAlias",
            &[Value::Str("default".into())],
        );
        let message = parse_message(&raw).unwrap();
        assert_eq!(message.kind, METHOD_CALL);
        assert!(message.body.is_empty());
    }

    #[test]
    fn address_unescape() {
        assert_eq!(unescape("/run/user/1000/bus"), "/run/user/1000/bus");
        assert_eq!(unescape("/tmp/a%2cb"), "/tmp/a,b");
    }

    #[test]
    fn ids_are_checked() {
        assert!(check_id("work-pc").is_ok());
        assert!(check_id("").is_err());
        assert!(check_id("Work").is_err());
        assert!(check_id("a b").is_err());
        assert_eq!(attribute_map("x")["application"], "niruremote");
    }

    /// A private session bus with its own gnome-keyring in a temporary HOME.
    /// The owner's real keyring is never contacted.
    struct PrivateKeyring {
        root: PathBuf,
        children: Vec<Child>,
        address: String,
    }

    impl PrivateKeyring {
        fn start() -> Option<Self> {
            let dbus = crate::util::find_in_path("dbus-daemon")?;
            let keyring = crate::util::find_in_path("gnome-keyring-daemon")?;
            let root = std::env::temp_dir().join(format!(
                "niruremote-keyring-test-{}-{}",
                std::process::id(),
                crate::util::random_secret(6).ok()?
            ));
            let run = root.join("run");
            let home = root.join("home");
            crate::util::ensure_private_dir(&run).ok()?;
            crate::util::ensure_private_dir(&home).ok()?;
            let socket = run.join("bus");
            let address = format!("unix:path={}", socket.display());
            let env = |command: &mut Command| {
                command
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", &home)
                    .env("XDG_RUNTIME_DIR", &run)
                    .env("XDG_DATA_HOME", home.join(".local/share"))
                    .env("XDG_CONFIG_HOME", home.join(".config"))
                    .env("DBUS_SESSION_BUS_ADDRESS", &address)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
            };
            let mut guard = Self {
                root: root.clone(),
                children: Vec::new(),
                address: address.clone(),
            };
            let mut command = Command::new(dbus);
            command
                .arg("--session")
                .arg("--nofork")
                .arg(format!("--address={address}"));
            env(&mut command);
            guard.children.push(command.spawn().ok()?);
            wait_for(|| socket.exists())?;
            let mut command = Command::new(keyring);
            command
                .arg("--unlock")
                .arg("--components=secrets")
                .arg("--foreground")
                .arg(format!(
                    "--control-directory={}",
                    run.join("keyring").display()
                ));
            env(&mut command);
            command.stdin(Stdio::piped());
            let mut child = command.spawn().ok()?;
            {
                let mut stdin = child.stdin.take()?;
                stdin.write_all(b"selftest").ok()?;
            }
            guard.children.push(child);
            wait_for(|| {
                Bus::connect(&address)
                    .and_then(|mut bus| {
                        bus.call(
                            "org.freedesktop.DBus",
                            "/org/freedesktop/DBus",
                            "org.freedesktop.DBus",
                            "NameHasOwner",
                            vec![Value::Str(SECRETS.into())],
                        )
                    })
                    .is_ok_and(|reply| reply.first() == Some(&Value::Bool(true)))
            })?;
            Some(guard)
        }

        fn lock_default(&self) {
            let mut bus = Bus::connect(&self.address).unwrap();
            let reply = bus
                .call(
                    SECRETS,
                    SERVICE_PATH,
                    SERVICE_IFACE,
                    "ReadAlias",
                    vec![Value::Str("default".into())],
                )
                .unwrap();
            let Some(Value::Path(path)) = reply.first() else {
                panic!("no default collection");
            };
            bus.call(
                SECRETS,
                SERVICE_PATH,
                SERVICE_IFACE,
                "Lock",
                vec![Value::Array("o".into(), vec![Value::Path(path.clone())])],
            )
            .unwrap();
        }
    }

    impl Drop for PrivateKeyring {
        fn drop(&mut self) {
            for child in self.children.iter_mut().rev() {
                crate::util::stop_child(child, Duration::from_secs(2));
            }
            remove_tree(&self.root);
        }
    }

    fn remove_tree(path: &Path) {
        let _ = std::fs::remove_dir_all(path);
    }

    fn wait_for(mut ready: impl FnMut() -> bool) -> Option<()> {
        // Test-only startup wait for helper daemons.
        for _ in 0..100 {
            if ready() {
                return Some(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    #[test]
    fn private_keyring_store_lookup_delete_and_locked() {
        let Some(keyring) = PrivateKeyring::start() else {
            eprintln!("skipped: dbus-daemon or gnome-keyring-daemon not available");
            return;
        };
        let address = keyring.address.clone();
        assert!(available_at(&address).unwrap());
        assert_eq!(lookup_at(&address, "r3a-selftest").unwrap(), None);
        store_at(&address, "r3a-selftest", "NIRUREMOTE selftest", "first").unwrap();
        store_at(&address, "r3a-selftest", "NIRUREMOTE selftest", "sëcond pw").unwrap();
        assert_eq!(
            lookup_at(&address, "r3a-selftest").unwrap().as_deref(),
            Some("sëcond pw")
        );
        store_at(&address, "r3a-other", "NIRUREMOTE other", "other").unwrap();
        delete_at(&address, "r3a-selftest").unwrap();
        assert_eq!(lookup_at(&address, "r3a-selftest").unwrap(), None);
        assert_eq!(
            lookup_at(&address, "r3a-other").unwrap().as_deref(),
            Some("other")
        );
        delete_at(&address, "r3a-selftest").unwrap();
        keyring.lock_default();
        assert_eq!(lookup_at(&address, "r3a-other").unwrap_err(), LOCKED);
        assert_eq!(
            store_at(&address, "r3a-other", "x", "y").unwrap_err(),
            LOCKED
        );
        assert_eq!(delete_at(&address, "r3a-other").unwrap_err(), LOCKED);
    }
}
