//! Small helpers: identity, private directories, time, /proc scans, signals.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn euid() -> u32 {
    unsafe { libc::geteuid() }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// A directory is private when it is a real directory (not a link), owned by
/// this user and mode 0700.
pub fn is_private_dir(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            meta.is_dir() && meta.uid() == uid() && meta.permissions().mode() & 0o777 == 0o700
        }
        Err(_) => false,
    }
}

/// The login runtime directory of this user (`$XDG_RUNTIME_DIR` or
/// `/run/user/UID`). Inside a desktop the variable points at the desktop's
/// private runtime directory; `NIRUREMOTE_REAL_RUNTIME_DIR` then names the
/// real one, so commands run inside a desktop still find the others.
pub fn real_runtime_dir() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("NIRUREMOTE_REAL_RUNTIME_DIR") {
        candidates.push(PathBuf::from(path));
    }
    if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR") {
        candidates.push(PathBuf::from(path));
    }
    candidates.push(PathBuf::from(format!("/run/user/{}", uid())));
    for candidate in candidates {
        if candidate.is_absolute() && is_private_dir(&candidate) {
            return Ok(candidate);
        }
    }
    Err(format!(
        "no private runtime directory (XDG_RUNTIME_DIR or /run/user/{}); log in through SSH or a display manager",
        uid()
    ))
}

/// Create `path` as a private 0700 directory, or verify an existing one.
pub fn ensure_private_dir(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            if is_private_dir(path) {
                Ok(())
            } else {
                Err(format!(
                    "{} must be a directory owned by you with mode 0700",
                    path.display()
                ))
            }
        }
        Err(_) => fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|error| format!("cannot create {}: {error}", path.display())),
    }
}

/// Write a file atomically with the given mode (write beside, then rename).
pub fn write_private(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, path)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {error}", path.display()));
    }
    Ok(())
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// RFC 3339 in UTC, e.g. `2026-12-09T10:20:30Z`.
pub fn rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Random bytes from the kernel.
pub fn random_bytes(count: usize) -> Result<Vec<u8>, String> {
    let mut buffer = vec![0u8; count];
    let mut file =
        fs::File::open("/dev/urandom").map_err(|error| format!("/dev/urandom: {error}"))?;
    file.read_exact(&mut buffer)
        .map_err(|error| format!("/dev/urandom: {error}"))?;
    Ok(buffer)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Find a program: an absolute path is used as is, otherwise `PATH` plus the
/// usual user and system directories (an SSH command may have a short PATH).
pub fn find_program(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let path = PathBuf::from(name);
        return is_executable(&path).then_some(path);
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    dirs.push(home().join(".local/bin"));
    for dir in [
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/local/sbin",
        "/usr/sbin",
    ] {
        dirs.push(PathBuf::from(dir));
    }
    dirs.into_iter()
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| is_executable(path))
}

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Process information from /proc that the cleanup needs.
pub struct ProcInfo {
    pub pid: i32,
    pub ppid: i32,
    pub uid: u32,
    pub comm: String,
}

pub fn proc_info(pid: i32) -> Option<ProcInfo> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = stat[open + 1..close].to_string();
    let rest: Vec<&str> = stat[close + 2..].split_whitespace().collect();
    let ppid = rest.get(1)?.parse().ok()?;
    let uid = fs::metadata(format!("/proc/{pid}")).ok()?.uid();
    Some(ProcInfo {
        pid,
        ppid,
        uid,
        comm,
    })
}

pub fn all_pids() -> Vec<i32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .collect()
}

/// All processes of this user whose ancestry leads to `root` (not `root`).
pub fn descendants(root: i32) -> Vec<i32> {
    let me = uid();
    let infos: Vec<ProcInfo> = all_pids()
        .into_iter()
        .filter_map(proc_info)
        .filter(|info| info.uid == me)
        .collect();
    let mut found = Vec::new();
    let mut queue = vec![root];
    while let Some(parent) = queue.pop() {
        for info in &infos {
            if info.ppid == parent && info.pid != root && !found.contains(&info.pid) {
                found.push(info.pid);
                queue.push(info.pid);
            }
        }
    }
    found
}

/// The value of one variable in another process's environment.
pub fn proc_env(pid: i32, key: &str) -> Option<OsString> {
    let data = fs::read(format!("/proc/{pid}/environ")).ok()?;
    let prefix = format!("{key}=");
    data.split(|byte| *byte == 0)
        .find(|entry| entry.starts_with(prefix.as_bytes()))
        .map(|entry| OsString::from_vec(entry[prefix.len()..].to_vec()))
}

/// Processes of this user that carry `NIRUREMOTE_DESKTOP=id` in their
/// environment: everything a desktop started, even what escaped its tree.
pub fn marked_processes(id: &str) -> Vec<i32> {
    let me = uid();
    let own = std::process::id() as i32;
    all_pids()
        .into_iter()
        .filter(|pid| *pid != own)
        .filter(|pid| {
            fs::metadata(format!("/proc/{pid}"))
                .map(|meta| meta.uid() == me)
                .unwrap_or(false)
        })
        .filter(|pid| {
            proc_env(*pid, "NIRUREMOTE_DESKTOP")
                .is_some_and(|value| value.as_encoded_bytes() == id.as_bytes())
        })
        .collect()
}

pub fn alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    // A zombie is not alive.
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let close = stat.rfind(')')?;
            stat[close + 2..].chars().next()
        })
        .is_some_and(|state| state != 'Z' && state != 'X')
}

pub fn kill(pid: i32, signal: i32) {
    if pid > 0 {
        unsafe {
            libc::kill(pid, signal);
        }
    }
}

/// Lazily unmount FUSE mounts below `dir` (a desktop's runtime directory),
/// so removing the directory cannot fail on a stale mount.
pub fn unmount_below(dir: &Path) {
    let Ok(text) = fs::read_to_string("/proc/self/mountinfo") else {
        return;
    };
    let prefix = format!("{}/", dir.display());
    for line in text.lines() {
        let Some(point) = line.split(' ').nth(4) else {
            continue;
        };
        let point = point.replace("\\040", " ");
        if !point.starts_with(&prefix) {
            continue;
        }
        for tool in ["fusermount3", "fusermount"] {
            if let Some(binary) = find_program(tool) {
                let _ = std::process::Command::new(binary)
                    .args(["-u", "-z", &point])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
                break;
            }
        }
    }
}

/// Text from other programs is printed without control characters.
pub fn clean_text(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Parse `WxH` (e.g. `1920x1080`).
pub fn parse_size(text: &str) -> Result<(u32, u32), String> {
    let (w, h) = text
        .trim()
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("size must be WIDTHxHEIGHT, got {text:?}"))?;
    let w: u32 = w.parse().map_err(|_| format!("bad width in {text:?}"))?;
    let h: u32 = h.parse().map_err(|_| format!("bad height in {text:?}"))?;
    Ok((w, h))
}

/// Sizes are clamped to what the virtual screen holds and rounded down to
/// even numbers (video encoders want even sizes).
pub const MIN_W: u32 = 320;
pub const MIN_H: u32 = 200;
pub const MAX_W: u32 = 7680;
pub const MAX_H: u32 = 4320;

pub fn clamp_size((w, h): (u32, u32)) -> (u32, u32) {
    (w.clamp(MIN_W, MAX_W) & !1, h.clamp(MIN_H, MAX_H) & !1)
}

/// Parse a duration: `24h`, `90m`, `30s`, `2d`, a plain number of minutes,
/// or `0`/`never`/`off` for no limit (returns 0).
pub fn parse_duration(text: &str) -> Result<u64, String> {
    let text = text.trim().to_ascii_lowercase();
    if matches!(text.as_str(), "0" | "never" | "off" | "none") {
        return Ok(0);
    }
    let (number, unit) = match text.find(|c: char| !c.is_ascii_digit()) {
        Some(index) => text.split_at(index),
        None => (text.as_str(), "m"),
    };
    let number: u64 = number
        .parse()
        .map_err(|_| format!("bad duration {text:?} (use e.g. 24h, 90m, 30s)"))?;
    let factor = match unit.trim() {
        "s" | "sec" | "secs" => 1,
        "m" | "min" | "mins" => 60,
        "h" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86_400,
        _ => return Err(format!("bad duration unit in {text:?} (s, m, h or d)")),
    };
    Ok(number * factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("24h").unwrap(), 86_400);
        assert_eq!(parse_duration("90").unwrap(), 5400);
        assert_eq!(parse_duration("30s").unwrap(), 30);
        assert_eq!(parse_duration("never").unwrap(), 0);
        assert!(parse_duration("3w").is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1920x1080").unwrap(), (1920, 1080));
        assert_eq!(clamp_size((1367, 769)), (1366, 768));
        assert_eq!(clamp_size((10, 10)), (320, 200));
        assert_eq!(clamp_size((9000, 9000)), (7680, 4320));
        assert!(parse_size("big").is_err());
    }

    #[test]
    fn time() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_765_275_630), "2025-12-09T10:20:30Z");
    }
}
