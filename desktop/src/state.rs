//! Desktop records under `$XDG_RUNTIME_DIR/niruremote-desktop/ID/` (0700) and
//! the control socket each supervisor listens on.

use crate::util;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Audio {
    /// The desktop's private runtime directory; PipeWire clients set
    /// `XDG_RUNTIME_DIR` (or `PIPEWIRE_REMOTE`) to reach its server.
    pub runtime_dir: String,
    pub pipewire_remote: String,
    pub pulse_server: String,
    /// Node name of the null sink every desktop application plays to.
    pub sink: String,
    /// PulseAudio name of its monitor source (PipeWire: capture the sink
    /// with `stream.capture.sink = true`).
    pub monitor: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub size: String,
    pub started: String,
    pub attached: bool,
    pub display: String,
    pub xauthority: String,
    pub backend: String,
    pub resizable: bool,
    pub locked_on_detach: bool,
    #[serde(default)]
    pub attached_since: Option<String>,
    #[serde(default)]
    pub detached_since: Option<String>,
    #[serde(default)]
    pub idle_stop_at: Option<String>,
    #[serde(default)]
    pub holder_pid: Option<i32>,
    pub supervisor_pid: i32,
    pub runtime_dir: String,
    #[serde(default)]
    pub audio: Option<Audio>,
    pub keyring: String,
    /// False when the desktop cannot outlive this login (no lingering user
    /// and no other session): it then stops when the runtime directory goes.
    pub persistent: bool,
    #[serde(default)]
    pub notes: Vec<String>,
    /// The lock on detach: `pending` while it is being confirmed, `locked`
    /// when the lock screen holds the input, `unverified` when it could
    /// not be confirmed (an attach then needs the account password before
    /// anything is shown). None: not locked by a detach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
}

pub fn base_dir() -> Result<PathBuf, String> {
    Ok(util::real_runtime_dir()?.join("niruremote-desktop"))
}

pub fn ensure_base_dir() -> Result<PathBuf, String> {
    let base = base_dir()?;
    util::ensure_private_dir(&base)?;
    Ok(base)
}

pub fn desktop_dir(id: &str) -> Result<PathBuf, String> {
    Ok(base_dir()?.join(id))
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 8
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub fn new_id() -> Result<String, String> {
    Ok(util::hex(&util::random_bytes(4)?))
}

pub fn record_path(dir: &Path) -> PathBuf {
    dir.join("state.json")
}

pub fn control_path(dir: &Path) -> PathBuf {
    dir.join("control.sock")
}

pub fn read_record(dir: &Path) -> Option<Record> {
    let text = fs::read_to_string(record_path(dir)).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn write_record(dir: &Path, record: &Record) -> Result<(), String> {
    let text = serde_json::to_string_pretty(record).map_err(|error| error.to_string())?;
    util::write_private(&record_path(dir), text.as_bytes(), 0o600)
}

/// Is the supervisor of desktop `id` the process `pid`?
pub fn supervisor_alive(pid: i32, id: &str) -> bool {
    if !util::alive(pid) {
        return false;
    }
    let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let args: Vec<&[u8]> = cmdline.split(|byte| *byte == 0).collect();
    args.contains(&&b"__supervise"[..]) && args.contains(&id.as_bytes())
}

/// Every desktop directory with a live supervisor. Directories whose
/// supervisor died are cleaned up on the way (processes, X files, the dir).
pub fn list() -> Result<Vec<Record>, String> {
    let base = base_dir()?;
    let Ok(entries) = fs::read_dir(&base) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Some(id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !valid_id(&id) {
            continue;
        }
        let dir = entry.path();
        match read_record(&dir) {
            Some(record) if supervisor_alive(record.supervisor_pid, &id) => out.push(record),
            Some(record) => clean_stale(&id, &dir, Some(&record)),
            None => {
                // Starting (no record yet) or a leftover. A starting desktop
                // has a supervisor that carries its id; leave that alone.
                let starting = util::all_pids()
                    .into_iter()
                    .any(|pid| supervisor_alive(pid, &id));
                if !starting {
                    clean_stale(&id, &dir, None);
                }
            }
        }
    }
    out.sort_by(|a, b| a.started.cmp(&b.started));
    Ok(out)
}

/// Remove what a dead supervisor left: marked processes, the X server's lock
/// and socket, the desktop directory.
pub fn clean_stale(id: &str, dir: &Path, record: Option<&Record>) {
    crate::proc::terminate_all(&util::marked_processes(id), Duration::from_secs(3));
    if let Some(record) = record {
        if let Some(number) = record
            .display
            .strip_prefix(':')
            .and_then(|n| n.parse::<u32>().ok())
        {
            crate::xserver::remove_stale_display_files(number);
        }
    }
    util::unmount_below(dir);
    let _ = fs::remove_dir_all(dir);
}

/// Find one desktop: by id, or the only/most recent one when `id` is None.
pub fn find(id: Option<&str>) -> Result<Record, String> {
    let all = list()?;
    match id {
        Some(id) => all
            .into_iter()
            .find(|record| record.id == id)
            .ok_or_else(|| format!("no desktop {id}; see niruremote-desktop list")),
        None => all
            .into_iter()
            .next_back()
            .ok_or_else(|| "no desktop is running; start one with niruremote-desktop start".into()),
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Request {
    pub cmd: String,
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub client: Option<String>,
    /// `unlock` only: the account password for the attach gate. Never
    /// logged; this type has no Debug on purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub record: Option<Record>,
}

/// Send one request to a desktop's supervisor and read its reply.
pub fn request(id: &str, request: &Request, timeout: Duration) -> Result<Reply, String> {
    let dir = desktop_dir(id)?;
    let mut stream = UnixStream::connect(control_path(&dir))
        .map_err(|error| format!("desktop {id} does not answer: {error}"))?;
    stream.set_read_timeout(Some(timeout)).ok();
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok();
    let mut line = serde_json::to_string(request).map_err(|error| error.to_string())?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|error| format!("desktop {id}: {error}"))?;
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .map_err(|error| format!("desktop {id} did not reply: {error}"))?;
    let reply: Reply = serde_json::from_str(reply.trim())
        .map_err(|_| format!("desktop {id} sent an unreadable reply"))?;
    if !reply.ok {
        return Err(reply.error.unwrap_or_else(|| "request failed".into()));
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert!(valid_id("0a1b2c3d"));
        assert!(!valid_id("0A1B2C3D"));
        assert!(!valid_id("../etc"));
        assert!(!valid_id("0a1b2c3"));
        assert!(valid_id(&new_id().unwrap()));
    }
}
