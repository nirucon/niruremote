//! Saved connections: `~/.config/niruremote/connections.toml` (or
//! `$XDG_CONFIG_HOME/niruremote/connections.toml`), mode 0600, written
//! atomically (temporary file plus rename) under an advisory lock.
//!
//! ```toml
//! [[connection]]
//! id = "work-pc"
//! name = "Work PC"
//! group = "Work"
//! target = "workpc.tail1234.ts.net"
//! protocol = "rdp"
//! kind = "screen"
//! [connection.options]
//! user = "nicklas"
//! port = 3389
//! ```
//!
//! `target` is always a bare host name, IP address or Tailscale name, checked
//! like every other host NIRUREMOTE passes to a client. `user@host` is
//! accepted by `connections add/edit --target` and stored as
//! `target = "host"` plus `options.user = "user"`, so there is one place for
//! the user name whatever the protocol. Ports live in `options.port`.
//!
//! Option values may be strings, integers or booleans in the file; in the
//! API and in JSON they are strings. Known keys are validated (`port`,
//! `user`, `domain`, `gateway`, `monitor`, booleans such as `audio`,
//! `view_only`, `fullscreen`); unknown keys are kept as plain text.
//!
//! Passwords are never stored here. `--password-stdin` puts them in the
//! login keyring (see `secrets`), for RDP and VNC connections only.

use crate::util::{sanitize, write_private};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

pub const PROTOCOLS: &[&str] = &["nirux", "rdp", "vnc", "ssh"];
pub const KINDS: &[&str] = &["screen", "desktop"];
const BOOLEAN_OPTIONS: &[&str] = &["audio", "view_only", "fullscreen", "admin", "multimon"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub group: String,
    pub target: String,
    pub protocol: String,
    pub kind: String,
    pub options: BTreeMap<String, String>,
}

impl Connection {
    /// Whether a password for this connection can live in the keyring.
    pub fn uses_password(&self) -> bool {
        matches!(self.protocol.as_str(), "rdp" | "vnc")
    }

    /// The keyring label for this connection's password.
    pub fn secret_label(&self) -> String {
        format!("NIRUREMOTE {}", self.name)
    }

    pub fn option(&self, key: &str) -> Option<&str> {
        self.options
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    pub fn port(&self) -> Option<u16> {
        self.option("port").and_then(|value| value.parse().ok())
    }
}

#[derive(Default, Deserialize, Serialize)]
struct FileFormat {
    #[serde(default, rename = "connection")]
    connections: Vec<RawConnection>,
}

#[derive(Default, Deserialize, Serialize)]
struct RawConnection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    group: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(default)]
    options: BTreeMap<String, toml::Value>,
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| crate::util::home_dir().join(".config"));
    base.join("niruremote").join("connections.toml")
}

pub fn load() -> Result<Vec<Connection>, String> {
    load_from(&path())
}

/// A saved connection by id, or by name (case-insensitive).
pub fn find(key: &str) -> Option<Connection> {
    find_in(&load().ok()?, key)
}

pub fn save(connections: &[Connection]) -> Result<(), String> {
    save_to(&path(), connections)
}

fn find_in(connections: &[Connection], key: &str) -> Option<Connection> {
    connections
        .iter()
        .find(|connection| connection.id == key)
        .or_else(|| {
            connections
                .iter()
                .find(|connection| connection.name.to_lowercase() == key.to_lowercase())
        })
        .cloned()
}

pub(crate) fn load_from(path: &Path) -> Result<Vec<Connection>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    parse(&text).map_err(|error| format!("{}: {error}", path.display()))
}

fn parse(text: &str) -> Result<Vec<Connection>, String> {
    let file: FileFormat = toml::from_str(text).map_err(|error| {
        // toml errors are multi-line; keep the message to one line.
        error.message().replace('\n', " ")
    })?;
    let mut connections: Vec<Connection> = Vec::new();
    for (index, raw) in file.connections.into_iter().enumerate() {
        let label = if raw.name.is_empty() {
            format!("connection {}", index + 1)
        } else {
            format!("connection {:?}", sanitize(&raw.name))
        };
        let mut options = BTreeMap::new();
        for (key, value) in raw.options {
            let text = match value {
                toml::Value::String(text) => text,
                toml::Value::Integer(number) => number.to_string(),
                toml::Value::Boolean(flag) => flag.to_string(),
                toml::Value::Float(number) => number.to_string(),
                _ => {
                    return Err(format!(
                        "{label}: option {key:?} must be a string, number or boolean"
                    ));
                }
            };
            options.insert(key, text);
        }
        let id = match raw.id {
            Some(id) => id,
            None => unique_id(&derive_id(&raw.name), &connections),
        };
        let connection = Connection {
            id,
            name: raw.name,
            group: raw.group,
            target: raw.target,
            protocol: raw.protocol.to_lowercase(),
            kind: raw.kind.unwrap_or_else(|| "screen".into()).to_lowercase(),
            options,
        };
        validate(&connection).map_err(|error| format!("{label}: {error}"))?;
        check_unique(&connection, &connections, None)
            .map_err(|error| format!("{label}: {error}"))?;
        connections.push(connection);
    }
    Ok(connections)
}

fn render(connections: &[Connection]) -> Result<String, String> {
    let file = FileFormat {
        connections: connections
            .iter()
            .map(|connection| RawConnection {
                id: Some(connection.id.clone()),
                name: connection.name.clone(),
                group: connection.group.clone(),
                target: connection.target.clone(),
                protocol: connection.protocol.clone(),
                kind: Some(connection.kind.clone()),
                options: connection
                    .options
                    .iter()
                    .map(|(key, value)| (key.clone(), typed_value(value)))
                    .collect(),
            })
            .collect(),
    };
    let body = toml::to_string(&file).map_err(|error| error.to_string())?;
    Ok(format!(
        "# NIRUREMOTE saved connections. Edit with `niruremote connections`.\n\
         # Passwords are kept in the login keyring, never in this file.\n\n{body}"
    ))
}

/// Write booleans and plain integers back as TOML booleans and integers.
fn typed_value(value: &str) -> toml::Value {
    match value {
        "true" => toml::Value::Boolean(true),
        "false" => toml::Value::Boolean(false),
        _ => match value.parse::<i64>() {
            Ok(number) if number.to_string() == value => toml::Value::Integer(number),
            _ => toml::Value::String(value.to_string()),
        },
    }
}

pub(crate) fn save_to(path: &Path, connections: &[Connection]) -> Result<(), String> {
    for connection in connections {
        validate(connection).map_err(|error| format!("{}: {error}", connection.id))?;
    }
    let text = render(connections)?;
    write_private(path, text.as_bytes()).map_err(|error| format!("{}: {error}", path.display()))
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// A lower-case id from a display name: "Work PC" -> "work-pc".
pub fn derive_id(name: &str) -> String {
    let mut id = String::new();
    for character in name.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            id.push(character);
        } else if !id.ends_with('-') {
            id.push('-');
        }
    }
    let id: String = id.trim_matches('-').chars().take(48).collect();
    let id = id.trim_end_matches('-').to_string();
    if id.is_empty() {
        "connection".into()
    } else {
        id
    }
}

fn unique_id(base: &str, existing: &[Connection]) -> String {
    let taken = |candidate: &str| existing.iter().any(|connection| connection.id == candidate);
    if !taken(base) {
        return base.to_string();
    }
    (2..)
        .map(|number| format!("{base}-{number}"))
        .find(|candidate| !taken(candidate))
        .unwrap_or_else(|| base.to_string())
}

fn is_valid_text(text: &str, max: usize) -> bool {
    text.chars().count() <= max && !text.chars().any(char::is_control)
}

/// A user name safe to pass as one argv element (and after `ssh --`).
pub fn is_valid_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= 128
        && !user.starts_with('-')
        && user.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | '@' | '\\')
        })
}

fn is_valid_option_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 32
        && key.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
}

fn validate_option(key: &str, value: &str) -> Result<(), String> {
    if !is_valid_option_key(key) {
        return Err(format!("invalid option name {:?}", sanitize(key)));
    }
    if !is_valid_text(value, 512) {
        return Err(format!(
            "option {key} has control characters or is too long"
        ));
    }
    if value.is_empty() {
        return Ok(());
    }
    match key {
        "port" => match value.parse::<u16>() {
            Ok(port) if port > 0 => Ok(()),
            _ => Err(format!("invalid port {:?}", sanitize(value))),
        },
        "user" if !is_valid_user(value) => Err(format!("invalid user {:?}", sanitize(value))),
        "domain"
            if !value.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
            }) =>
        {
            Err(format!("invalid domain {:?}", sanitize(value)))
        }
        "gateway" if !crate::util::is_valid_host(value) => {
            Err(format!("invalid gateway host {:?}", sanitize(value)))
        }
        "monitor"
            if !value
                .chars()
                .all(|character| character.is_ascii_digit() || character == ',') =>
        {
            Err(format!("invalid monitor list {:?}", sanitize(value)))
        }
        key if BOOLEAN_OPTIONS.contains(&key) && value != "true" && value != "false" => {
            Err(format!("option {key} must be true or false"))
        }
        _ => Ok(()),
    }
}

pub fn validate(connection: &Connection) -> Result<(), String> {
    if !is_valid_id(&connection.id) {
        return Err(format!(
            "invalid id {:?} (use a-z, 0-9 and -)",
            sanitize(&connection.id)
        ));
    }
    if connection.name.trim().is_empty() || !is_valid_text(&connection.name, 100) {
        return Err("the name must be 1-100 characters without control characters".into());
    }
    if !is_valid_text(&connection.group, 100) {
        return Err("the group must be at most 100 characters without control characters".into());
    }
    if !crate::util::is_valid_host(&connection.target) {
        return Err(format!(
            "invalid target {:?} (a host name, IP address or Tailscale name)",
            sanitize(&connection.target)
        ));
    }
    if !PROTOCOLS.contains(&connection.protocol.as_str()) {
        return Err(format!(
            "unknown protocol {:?} (nirux, rdp, vnc or ssh)",
            sanitize(&connection.protocol)
        ));
    }
    if !KINDS.contains(&connection.kind.as_str()) {
        return Err(format!(
            "unknown kind {:?} (screen or desktop)",
            sanitize(&connection.kind)
        ));
    }
    if connection.kind == "desktop" && connection.protocol != "nirux" {
        return Err("kind desktop is only for nirux connections".into());
    }
    for (key, value) in &connection.options {
        validate_option(key, value)?;
    }
    Ok(())
}

fn check_unique(
    connection: &Connection,
    existing: &[Connection],
    skip: Option<usize>,
) -> Result<(), String> {
    for (index, other) in existing.iter().enumerate() {
        if Some(index) == skip {
            continue;
        }
        if other.id == connection.id {
            return Err(format!("the id {} is already used", connection.id));
        }
        if other.name.to_lowercase() == connection.name.to_lowercase() {
            return Err(format!(
                "the name {:?} is already used",
                sanitize(&connection.name)
            ));
        }
    }
    Ok(())
}

/// Split `user@host` into its parts; a bare host has no user.
fn split_target(target: &str) -> (Option<&str>, &str) {
    match target.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, target),
    }
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Flags {
    name: Option<String>,
    target: Option<String>,
    protocol: Option<String>,
    kind: Option<String>,
    group: Option<String>,
    id: Option<String>,
    options: Vec<(String, String)>,
    password_stdin: bool,
    forget_password: bool,
}

fn parse_flags(args: &[String], allow_forget: bool) -> Result<Flags, String> {
    let mut flags = Flags::default();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (arg, None),
        };
        let mut value = || -> Result<String, String> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--name" => flags.name = Some(value()?),
            "--target" => flags.target = Some(value()?),
            "--protocol" => flags.protocol = Some(value()?.to_lowercase()),
            "--kind" => flags.kind = Some(value()?.to_lowercase()),
            "--group" => flags.group = Some(value()?),
            "--id" => flags.id = Some(value()?),
            "--option" => {
                let pair = value()?;
                let Some((key, value)) = pair.split_once('=') else {
                    return Err(format!(
                        "--option needs key=value, got {:?}",
                        sanitize(&pair)
                    ));
                };
                flags
                    .options
                    .push((key.trim().to_lowercase(), value.to_string()));
            }
            "--password-stdin" if inline.is_none() => flags.password_stdin = true,
            "--forget-password" if allow_forget && inline.is_none() => flags.forget_password = true,
            "--password" | "-p" => {
                return Err(
                    "never pass a password on the command line; use --password-stdin".into(),
                );
            }
            _ => return Err(format!("unknown argument {:?}", sanitize(arg))),
        }
        index += 1;
    }
    if flags.password_stdin && flags.forget_password {
        return Err("use either --password-stdin or --forget-password".into());
    }
    Ok(flags)
}

/// Apply flags to a connection (new or existing). `--option key=` removes
/// the key.
fn apply(connection: &mut Connection, flags: &Flags) -> Result<(), String> {
    if let Some(name) = &flags.name {
        connection.name = name.trim().to_string();
    }
    if let Some(group) = &flags.group {
        connection.group = group.trim().to_string();
    }
    if let Some(protocol) = &flags.protocol {
        connection.protocol = protocol.clone();
    }
    if let Some(kind) = &flags.kind {
        connection.kind = kind.clone();
    }
    for (key, value) in &flags.options {
        if value.is_empty() {
            connection.options.remove(key);
        } else {
            connection.options.insert(key.clone(), value.clone());
        }
    }
    if let Some(target) = &flags.target {
        let (user, host) = split_target(target.trim());
        if let Some(user) = user {
            if !is_valid_user(user) {
                return Err(format!("invalid user {:?}", sanitize(user)));
            }
            let explicit = flags.options.iter().any(|(key, _)| key == "user");
            if !explicit {
                connection.options.insert("user".into(), user.to_string());
            }
        }
        connection.target = host.to_string();
    }
    Ok(())
}

pub fn cli(args: &[String]) -> Result<(), String> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    cli_at(&path(), args, &mut stdin.lock(), &mut stdout, &KeyringStore)
}

/// Where `cli` keeps passwords; the tests use an in-memory store.
pub(crate) trait SecretStore {
    fn available(&self) -> bool;
    fn store(&self, id: &str, label: &str, secret: &str) -> Result<(), String>;
    fn lookup(&self, id: &str) -> Result<Option<String>, String>;
    fn delete(&self, id: &str) -> Result<(), String>;
}

struct KeyringStore;

impl SecretStore for KeyringStore {
    fn available(&self) -> bool {
        crate::secrets::available()
    }
    fn store(&self, id: &str, label: &str, secret: &str) -> Result<(), String> {
        crate::secrets::store(id, label, secret)
    }
    fn lookup(&self, id: &str) -> Result<Option<String>, String> {
        crate::secrets::lookup(id)
    }
    fn delete(&self, id: &str) -> Result<(), String> {
        crate::secrets::delete(id)
    }
}

pub(crate) fn cli_at(
    path: &Path,
    args: &[String],
    input: &mut dyn BufRead,
    output: &mut dyn Write,
    secrets: &dyn SecretStore,
) -> Result<(), String> {
    let out = |output: &mut dyn Write, text: String| {
        writeln!(output, "{text}").map_err(|error| format!("stdout: {error}"))
    };
    match args.first().map(String::as_str) {
        None => {
            let connections = load_from(path)?;
            out(output, table(&connections))
        }
        Some("--json") if args.len() == 1 => {
            let connections = load_from(path)?;
            let json = serde_json::to_string(&connections).map_err(|error| error.to_string())?;
            out(output, json)
        }
        Some("add") => {
            let flags = parse_flags(&args[1..], false)?;
            let _lock = Lock::acquire(path)?;
            let mut connections = load_from(path)?;
            let mut connection = Connection {
                id: String::new(),
                name: String::new(),
                group: String::new(),
                target: String::new(),
                protocol: "nirux".into(),
                kind: "screen".into(),
                options: BTreeMap::new(),
            };
            if flags.name.is_none() || flags.target.is_none() {
                return Err("connections add needs --name and --target".into());
            }
            apply(&mut connection, &flags)?;
            connection.id = match &flags.id {
                Some(id) => id.clone(),
                None => unique_id(&derive_id(&connection.name), &connections),
            };
            validate(&connection)?;
            check_unique(&connection, &connections, None)?;
            let password = if flags.password_stdin {
                if !connection.uses_password() {
                    return Err("passwords are only stored for rdp and vnc connections".into());
                }
                Some(read_password(input)?)
            } else {
                None
            };
            if let Some(password) = &password {
                secrets.store(&connection.id, &connection.secret_label(), password)?;
            }
            connections.push(connection.clone());
            save_to(path, &connections)?;
            out(output, connection.id)
        }
        Some("edit") => {
            let Some(key) = args.get(1) else {
                return Err("usage: niruremote connections edit ID [flags]".into());
            };
            let flags = parse_flags(&args[2..], true)?;
            let _lock = Lock::acquire(path)?;
            let mut connections = load_from(path)?;
            let index = position(&connections, key)?;
            let before = connections[index].clone();
            let mut connection = before.clone();
            apply(&mut connection, &flags)?;
            if let Some(id) = &flags.id {
                connection.id = id.clone();
            }
            validate(&connection)?;
            check_unique(&connection, &connections, Some(index))?;
            if flags.password_stdin && !connection.uses_password() {
                return Err("passwords are only stored for rdp and vnc connections".into());
            }
            let password = if flags.password_stdin {
                Some(read_password(input)?)
            } else {
                None
            };
            let renamed = connection.id != before.id;
            let keep_secret = connection.uses_password() && !flags.forget_password;
            if let Some(password) = &password {
                secrets.store(&connection.id, &connection.secret_label(), password)?;
            } else if keep_secret
                && before.uses_password()
                && (renamed || connection.name != before.name)
            {
                // Move or relabel the stored password.
                if secrets.available() {
                    if let Some(old) = secrets.lookup(&before.id)? {
                        secrets.store(&connection.id, &connection.secret_label(), &old)?;
                    }
                }
            }
            let drop_old = renamed || !keep_secret;
            if drop_old && before.uses_password() && secrets.available() {
                secrets.delete(&before.id)?;
            }
            connections[index] = connection;
            save_to(path, &connections)
        }
        Some("remove") => {
            let (Some(key), None) = (args.get(1), args.get(2)) else {
                return Err("usage: niruremote connections remove ID".into());
            };
            let _lock = Lock::acquire(path)?;
            let mut connections = load_from(path)?;
            let index = position(&connections, key)?;
            let connection = connections.remove(index);
            save_to(path, &connections)?;
            if connection.uses_password() && secrets.available() {
                secrets.delete(&connection.id).map_err(|error| {
                    format!(
                        "removed {}, but its stored password could not be deleted: {error}",
                        connection.id
                    )
                })?;
            }
            Ok(())
        }
        Some(other) => Err(format!(
            "unknown connections command {:?} (add, edit, remove, --json)",
            sanitize(other)
        )),
    }
}

fn position(connections: &[Connection], key: &str) -> Result<usize, String> {
    let found = find_in(connections, key)
        .ok_or_else(|| format!("no saved connection {:?}", sanitize(key)))?;
    Ok(connections
        .iter()
        .position(|connection| connection.id == found.id)
        .unwrap_or(0))
}

fn table(connections: &[Connection]) -> String {
    if connections.is_empty() {
        return "No saved connections. Add one with: niruremote connections add --name NAME --target HOST --protocol rdp".into();
    }
    let rows: Vec<[String; 6]> = connections
        .iter()
        .map(|connection| {
            let mut target = connection.target.clone();
            if let Some(user) = connection.option("user") {
                target = format!("{user}@{target}");
            }
            if let Some(port) = connection.option("port") {
                target = format!("{target}:{port}");
            }
            [
                connection.id.clone(),
                sanitize(&connection.name),
                sanitize(&connection.group),
                connection.protocol.clone(),
                connection.kind.clone(),
                sanitize(&target),
            ]
        })
        .collect();
    let header = ["ID", "NAME", "GROUP", "PROTOCOL", "KIND", "TARGET"];
    let mut widths = header.map(|title| title.chars().count());
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        cells
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    let mut lines = vec![line(header.to_vec())];
    for row in &rows {
        lines.push(line(row.iter().map(String::as_str).collect()));
    }
    lines.join("\n")
}

/// Read one line (the password) from stdin. On a terminal, echo is turned
/// off while it is typed.
fn read_password(input: &mut dyn BufRead) -> Result<String, String> {
    let terminal = std::io::stdin().is_terminal();
    let saved = if terminal { disable_echo() } else { None };
    if terminal {
        eprint!("Password: ");
    }
    let mut line = String::new();
    let result = input.read_line(&mut line);
    if let Some(saved) = saved {
        restore_echo(&saved);
        eprintln!();
    }
    result.map_err(|error| format!("stdin: {error}"))?;
    let password = line.trim_end_matches(['\n', '\r']).to_string();
    line.clear();
    if password.is_empty() {
        return Err("no password on stdin".into());
    }
    if password.chars().any(|character| character == '\0') {
        return Err("the password contains a NUL character".into());
    }
    Ok(password)
}

fn disable_echo() -> Option<libc::termios> {
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(0, &mut saved) } != 0 {
        return None;
    }
    let mut quiet = saved;
    quiet.c_lflag &= !libc::ECHO;
    quiet.c_lflag |= libc::ECHONL;
    (unsafe { libc::tcsetattr(0, libc::TCSANOW, &quiet) } == 0).then_some(saved)
}

fn restore_echo(saved: &libc::termios) {
    unsafe {
        libc::tcsetattr(0, libc::TCSANOW, saved);
    }
}

/// An advisory lock next to the file so two `connections` commands do not
/// lose each other's edits.
struct Lock {
    _file: std::fs::File,
}

impl Lock {
    fn acquire(path: &Path) -> Result<Self, String> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let lock_path = path.with_extension("lock");
        if let Some(parent) = lock_path.parent() {
            crate::util::ensure_private_dir(parent)
                .map_err(|error| format!("{}: {error}", parent.display()))?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|error| format!("{}: {error}", lock_path.display()))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "{}: {}",
                lock_path.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;

    #[derive(Default)]
    struct MemoryStore {
        items: RefCell<BTreeMap<String, (String, String)>>,
    }

    impl SecretStore for MemoryStore {
        fn available(&self) -> bool {
            true
        }
        fn store(&self, id: &str, label: &str, secret: &str) -> Result<(), String> {
            self.items
                .borrow_mut()
                .insert(id.into(), (label.into(), secret.into()));
            Ok(())
        }
        fn lookup(&self, id: &str) -> Result<Option<String>, String> {
            Ok(self.items.borrow().get(id).map(|item| item.1.clone()))
        }
        fn delete(&self, id: &str) -> Result<(), String> {
            self.items.borrow_mut().remove(id);
            Ok(())
        }
    }

    struct TempConfig {
        root: PathBuf,
    }

    impl TempConfig {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "niruremote-connections-{tag}-{}-{}",
                std::process::id(),
                crate::util::random_secret(6).unwrap()
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn file(&self) -> PathBuf {
            self.root.join("niruremote").join("connections.toml")
        }
    }

    impl Drop for TempConfig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn run(path: &Path, args: &[&str], stdin: &str, store: &MemoryStore) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let mut input = std::io::Cursor::new(stdin.as_bytes().to_vec());
        let mut output = Vec::new();
        cli_at(path, &args, &mut input, &mut output, store)?;
        Ok(String::from_utf8(output).unwrap())
    }

    #[test]
    fn parses_typed_options_and_defaults() {
        let text = r#"
[[connection]]
id = "work-pc"
name = "Work PC"
group = "Work"
target = "workpc.tail1234.ts.net"
protocol = "rdp"
[connection.options]
user = "nicklas"
port = 3390
audio = true

[[connection]]
name = "Mac Mini"
target = "100.64.0.9"
protocol = "VNC"
"#;
        let connections = parse(text).unwrap();
        assert_eq!(connections.len(), 2);
        assert_eq!(connections[0].kind, "screen");
        assert_eq!(connections[0].options["port"], "3390");
        assert_eq!(connections[0].options["audio"], "true");
        assert_eq!(connections[0].port(), Some(3390));
        assert_eq!(connections[1].id, "mac-mini");
        assert_eq!(connections[1].protocol, "vnc");
        assert_eq!(connections[1].group, "");
        assert_eq!(find_in(&connections, "MAC MINI").unwrap().id, "mac-mini");
        assert_eq!(find_in(&connections, "work-pc").unwrap().name, "Work PC");
        assert!(find_in(&connections, "nope").is_none());
    }

    #[test]
    fn round_trip_keeps_everything_and_is_private() {
        let config = TempConfig::new("roundtrip");
        let file = config.file();
        let original = parse(
            r#"
[[connection]]
name = "Work PC"
target = "workpc.ts.net"
protocol = "rdp"
[connection.options]
port = 3389
domain = "CORP"
view_only = false
"#,
        )
        .unwrap();
        save_to(&file, &original).unwrap();
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("port = 3389"), "{text}");
        assert!(text.contains("view_only = false"), "{text}");
        assert!(text.contains("domain = \"CORP\""), "{text}");
        assert_eq!(load_from(&file).unwrap(), original);
        assert!(
            load_from(&config.root.join("missing.toml"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn path_honours_xdg_config_home() {
        // Only this test touches the variable.
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", "/tmp/niruremote-xdg-test") };
        assert_eq!(
            path(),
            PathBuf::from("/tmp/niruremote-xdg-test/niruremote/connections.toml")
        );
        unsafe { std::env::set_var("XDG_CONFIG_HOME", "relative/ignored") };
        assert!(path().ends_with(".config/niruremote/connections.toml"));
        match previous {
            Some(value) => unsafe { std::env::set_var("XDG_CONFIG_HOME", value) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }
    }

    #[test]
    fn ids_are_derived_and_unique() {
        assert_eq!(derive_id("Work PC"), "work-pc");
        assert_eq!(derive_id("  Ålands   Mac!! "), "lands-mac");
        assert_eq!(derive_id("***"), "connection");
        assert!(is_valid_id(&derive_id(&"x".repeat(200))));
        let config = TempConfig::new("ids");
        let file = config.file();
        let store = MemoryStore::default();
        let first = run(
            &file,
            &["add", "--name", "Work PC", "--target", "a.ts.net"],
            "",
            &store,
        )
        .unwrap();
        assert_eq!(first.trim(), "work-pc");
        let second = run(
            &file,
            &["add", "--name", "Work-PC!", "--target", "b.ts.net"],
            "",
            &store,
        )
        .unwrap();
        assert_eq!(second.trim(), "work-pc-2");
        // Same name (case-insensitive) or explicit duplicate id is refused.
        assert!(
            run(
                &file,
                &["add", "--name", "work pc", "--target", "c"],
                "",
                &store
            )
            .is_err()
        );
        assert!(
            run(
                &file,
                &["add", "--name", "Other", "--id", "work-pc", "--target", "c"],
                "",
                &store
            )
            .is_err()
        );
        assert!(
            run(
                &file,
                &["add", "--name", "Bad", "--id", "Bad_Id", "--target", "c"],
                "",
                &store
            )
            .is_err()
        );
    }

    #[test]
    fn hostile_targets_and_options_are_refused() {
        let config = TempConfig::new("hostile");
        let file = config.file();
        let store = MemoryStore::default();
        for target in [
            "-oProxyCommand=x",
            "a;b",
            "$(id)",
            "a b",
            "host`id`",
            "",
            "x@-oFoo",
            "-u@host",
        ] {
            assert!(
                run(
                    &file,
                    &["add", "--name", "X", "--target", target],
                    "",
                    &store
                )
                .is_err(),
                "{target}"
            );
        }
        for option in [
            "port=0",
            "port=70000",
            "user=-oX",
            "user=a b",
            "gateway=$(id)",
            "audio=yes",
            "Bad Key=1",
        ] {
            assert!(
                run(
                    &file,
                    &["add", "--name", "X", "--target", "h", "--option", option],
                    "",
                    &store
                )
                .is_err(),
                "{option}"
            );
        }
        assert!(
            run(
                &file,
                &[
                    "add",
                    "--name",
                    "X",
                    "--target",
                    "h",
                    "--protocol",
                    "telnet"
                ],
                "",
                &store
            )
            .is_err()
        );
        assert!(
            run(
                &file,
                &[
                    "add",
                    "--name",
                    "X",
                    "--target",
                    "h",
                    "--protocol",
                    "rdp",
                    "--kind",
                    "desktop"
                ],
                "",
                &store
            )
            .is_err()
        );
        assert!(
            run(
                &file,
                &["add", "--name", "X", "--target", "h", "--password", "pw"],
                "",
                &store
            )
            .is_err()
        );
        assert!(
            run(
                &file,
                &["add", "--name", "Bell\u{7}", "--target", "h"],
                "",
                &store
            )
            .is_err()
        );
        assert!(!file.exists());
        // A hostile hand-edited file is refused on load.
        crate::util::write_private(
            &file,
            b"[[connection]]\nname = \"x\"\ntarget = \"-oProxyCommand=x\"\nprotocol = \"ssh\"\n",
        )
        .unwrap();
        assert!(load_from(&file).unwrap_err().contains("invalid target"));
    }

    #[test]
    fn cli_add_edit_remove_with_passwords() {
        let config = TempConfig::new("cli");
        let file = config.file();
        let store = MemoryStore::default();
        let id = run(
            &file,
            &[
                "add",
                "--name",
                "Work PC",
                "--target",
                "nicklas@workpc.ts.net",
                "--protocol",
                "rdp",
                "--group",
                "Work",
                "--option",
                "domain=CORP",
                "--password-stdin",
            ],
            "s3cret pw\nignored\n",
            &store,
        )
        .unwrap();
        assert_eq!(id.trim(), "work-pc");
        let saved = load_from(&file).unwrap();
        assert_eq!(saved[0].target, "workpc.ts.net");
        assert_eq!(saved[0].options["user"], "nicklas");
        assert_eq!(
            store.lookup("work-pc").unwrap().as_deref(),
            Some("s3cret pw")
        );
        assert_eq!(store.items.borrow()["work-pc"].0, "NIRUREMOTE Work PC");
        // The password never reaches the file.
        assert!(!std::fs::read_to_string(&file).unwrap().contains("s3cret"));

        // JSON listing has string option values.
        let json = run(&file, &["--json"], "", &store).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value[0]["options"]["domain"], "CORP");
        assert_eq!(value[0]["kind"], "screen");
        let table = run(&file, &[], "", &store).unwrap();
        assert!(table.contains("nicklas@workpc.ts.net"), "{table}");

        // Edit: rename id moves the password; --option key= removes a key.
        run(
            &file,
            &[
                "edit",
                "work-pc",
                "--id",
                "office",
                "--option",
                "domain=",
                "--option",
                "port=3390",
            ],
            "",
            &store,
        )
        .unwrap();
        let saved = load_from(&file).unwrap();
        assert_eq!(saved[0].id, "office");
        assert!(!saved[0].options.contains_key("domain"));
        assert_eq!(saved[0].options["port"], "3390");
        assert_eq!(store.lookup("work-pc").unwrap(), None);
        assert_eq!(
            store.lookup("office").unwrap().as_deref(),
            Some("s3cret pw")
        );

        run(
            &file,
            &["edit", "Work PC", "--password-stdin"],
            "new\n",
            &store,
        )
        .unwrap();
        assert_eq!(store.lookup("office").unwrap().as_deref(), Some("new"));
        run(&file, &["edit", "office", "--forget-password"], "", &store).unwrap();
        assert_eq!(store.lookup("office").unwrap(), None);
        assert!(run(&file, &["edit", "office", "--password-stdin"], "", &store).is_err());

        // SSH and NIRUX connections take no password.
        assert!(
            run(
                &file,
                &[
                    "add",
                    "--name",
                    "Shell",
                    "--target",
                    "h",
                    "--protocol",
                    "ssh",
                    "--password-stdin"
                ],
                "pw\n",
                &store
            )
            .is_err()
        );
        run(
            &file,
            &["edit", "office", "--password-stdin"],
            "again\n",
            &store,
        )
        .unwrap();
        run(&file, &["edit", "office", "--protocol", "ssh"], "", &store).unwrap();
        assert_eq!(store.lookup("office").unwrap(), None);

        run(
            &file,
            &["edit", "office", "--protocol", "vnc", "--password-stdin"],
            "v\n",
            &store,
        )
        .unwrap();
        run(&file, &["remove", "office"], "", &store).unwrap();
        assert!(load_from(&file).unwrap().is_empty());
        assert_eq!(store.lookup("office").unwrap(), None);
        assert!(run(&file, &["remove", "office"], "", &store).is_err());
        assert!(run(&file, &["frobnicate"], "", &store).is_err());
    }
}
