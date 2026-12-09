//! The 0.3 client commands: the peer list in the launcher contract,
//! `connect` dispatch (NIRUX protocol v2 with x11vnc fallback, RDP, VNC,
//! SSH), local session listing and control, and `send`.

use crate::client;
use crate::events::{self, Event};
use crate::files::Outgoing;
use crate::json::{CachedPeer, LocalState, Peer};
use crate::link;
use crate::proto::{self, Channel, Frame, kind};
use crate::ssh;
use crate::tailscale;
use crate::util::{human_size, process_matches, runtime_dir, sanitize};
use crate::viewer_app::{ClientSession, client_record_path};
use serde::Serialize;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const MODE_V2: &str = "v2";
pub const MODE_DESKTOP: &str = "desktop";
pub const MIN_V2_AGENT: &str = "0.3.0";

// ---------------------------------------------------------------------------
// peers

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct PeerEntry {
    pub name: String,
    pub host: String,
    pub ip: Option<String>,
    pub os: String,
    pub online: bool,
    pub state: String,
    pub detail: String,
    pub last_seen: Option<String>,
    pub kinds: Vec<String>,
    /// How many monitors the host's screen has, when its probe said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitors: Option<u32>,
    /// Their RandR names, in `--monitor N` order (N counts from 0).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub monitor_names: Vec<String>,
    pub version: Option<String>,
    pub checked_at: Option<u64>,
}

/// Map the detailed probe state to the launcher contract's vocabulary.
pub fn contract_state(os: &str, online: bool, cached: Option<&CachedPeer>) -> String {
    if !online {
        return "offline".into();
    }
    match os {
        "windows" => return "rdp".into(),
        "macOS" | "macos" => return "vnc".into(),
        "linux" => {}
        _ => return "unsupported".into(),
    }
    let Some(cached) = cached else {
        return "unknown".into();
    };
    match cached.state.as_str() {
        "ready" if cached.locked => "locked",
        "ready" => "ready",
        "no-session" => "no-session",
        "not-installed" => "not-installed",
        "update-needed" | "backend-missing" => "update-needed",
        "unsupported-wayland" => "unsupported-wayland",
        "host-key-untrusted" | "ssh-denied" | "ssh-timeout" | "ssh-unavailable" | "unreachable"
        | "invalid-host" | "protocol-error" => "ssh-denied",
        "offline" => "unknown",
        _ => "unknown",
    }
    .into()
}

pub fn contract_kinds(os: &str, cached: Option<&CachedPeer>) -> Vec<String> {
    match os {
        "windows" => return vec!["rdp".into()],
        "macOS" | "macos" => return vec!["vnc".into()],
        "linux" => {}
        _ => return Vec::new(),
    }
    let Some(cached) = cached else {
        return vec!["ssh".into()];
    };
    if !cached.kinds.is_empty() {
        return cached.kinds.clone();
    }
    match cached.state.as_str() {
        "ready" => vec!["screen".into(), "ssh".into()],
        "host-key-untrusted" | "ssh-denied" | "ssh-timeout" | "ssh-unavailable" | "unreachable" => {
            Vec::new()
        }
        _ => vec!["ssh".into()],
    }
}

/// Kinds a 0.3 agent offers, from its probe.
pub fn kinds_from_probe(local: &LocalState) -> Vec<String> {
    let mut kinds = Vec::new();
    let screen_ready = matches!(local.state.as_str(), "ready" | "inactive" | "starting");
    if screen_ready {
        kinds.push("screen".to_string());
    }
    if local
        .supported_modes
        .iter()
        .any(|mode| mode == MODE_DESKTOP)
    {
        kinds.push("desktop".to_string());
    }
    kinds.push("ssh".to_string());
    kinds
}

pub fn peers(refresh: bool, timeout: Duration) -> Result<Vec<PeerEntry>, String> {
    crate::util::ensure_ssh_agent_env();
    let snapshot = tailscale::status()?;
    let mut cache = crate::state::read_cache();
    let all = tailscale::all_peers(&snapshot, false);
    // Probe what was never checked (or came back online) even without
    // --refresh, so the list never says "unknown" for long.
    let to_probe: Vec<Peer> = all
        .iter()
        .filter(|peer| peer.online)
        .filter(|peer| {
            refresh
                || match cache.peers.get(&peer.id) {
                    None => true,
                    Some(cached) => cached.state == "offline",
                }
        })
        .cloned()
        .collect();
    if !to_probe.is_empty() {
        for (id, cached) in client::probe_all(&to_probe, timeout) {
            cache.peers.insert(id, cached);
        }
        let _ = crate::state::write_cache(&cache);
    }
    let mut entries: Vec<PeerEntry> = all
        .iter()
        .map(|peer| {
            let cached = cache.peers.get(&peer.id);
            let short = peer
                .host
                .split('.')
                .next()
                .unwrap_or(&peer.host)
                .to_string();
            let host = peer
                .dns_name
                .as_deref()
                .map(crate::util::trim_dot)
                .filter(|name| !name.is_empty())
                .or_else(|| peer.ip.clone())
                .unwrap_or_else(|| peer.host.clone());
            let state = contract_state(&peer.os, peer.online, cached);
            let detail = match (peer.online, cached) {
                (false, _) => match peer.last_seen_epoch {
                    Some(seen) => format!("offline, last seen {}", crate::util::human_age(seen)),
                    None => "offline".into(),
                },
                (true, Some(cached)) => cached.detail.clone(),
                (true, None) => "not checked yet".into(),
            };
            PeerEntry {
                name: sanitize(&short),
                host: sanitize(&host),
                ip: peer.ip.clone(),
                os: sanitize(&peer.os),
                online: peer.online,
                state,
                detail: sanitize(&detail),
                last_seen: peer.last_seen.clone(),
                kinds: contract_kinds(&peer.os, cached),
                monitors: cached
                    .filter(|cached| !cached.monitors.is_empty())
                    .map(|cached| cached.monitors.len() as u32),
                monitor_names: cached
                    .map(|cached| cached.monitors.iter().map(|name| sanitize(name)).collect())
                    .unwrap_or_default(),
                version: cached.and_then(|cached| cached.version.clone()),
                checked_at: cached.map(|cached| cached.checked_at),
            }
        })
        .collect();
    entries.sort_by(|left, right| {
        right
            .online
            .cmp(&left.online)
            .then_with(|| rank(&left.state).cmp(&rank(&right.state)))
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(entries)
}

fn rank(state: &str) -> u8 {
    match state {
        "ready" => 0,
        "locked" => 1,
        "no-session" => 2,
        "rdp" | "vnc" => 3,
        "update-needed" | "not-installed" => 4,
        _ => 5,
    }
}

pub fn print_peers(entries: &[PeerEntry]) {
    if entries.is_empty() {
        println!("No Tailscale peers found.");
        return;
    }
    let width = entries
        .iter()
        .map(|entry| entry.name.len())
        .max()
        .unwrap_or(4)
        .clamp(4, 28);
    println!(
        "{:<width$} {:<8} {:<20} {:<22} DETAIL",
        "NAME", "OS", "STATE", "KINDS"
    );
    for entry in entries {
        let detail: String = entry.detail.chars().take(80).collect();
        println!(
            "{:<width$} {:<8} {:<20} {:<22} {}",
            entry.name,
            entry.os,
            entry.state,
            entry.kinds.join(","),
            detail
        );
    }
}

// ---------------------------------------------------------------------------
// connect

#[derive(Clone, Debug, Default)]
pub struct ConnectRequest {
    pub target: String,
    pub kind: Option<String>,
    pub monitor: Option<String>,
    pub protocol: Option<String>,
    pub audio: Option<bool>,
    pub view_only: bool,
    pub print: bool,
    pub timeout: Duration,
}

fn viewer_binary() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let sibling = exe.with_file_name("niruremote-viewer");
    if sibling.exists() {
        return Ok(sibling);
    }
    crate::util::find_in_path("niruremote-viewer")
        .ok_or_else(|| "niruremote-viewer is not installed next to niruremote".to_string())
}

fn protocol_for_os(os: &str) -> &'static str {
    match os {
        "windows" => "rdp",
        "macOS" | "macos" => "vnc",
        _ => "nirux",
    }
}

pub fn connect(request: &ConnectRequest) -> Result<(), String> {
    crate::util::ensure_ssh_agent_env();
    let saved = crate::connections::find(&request.target);
    let target = saved
        .as_ref()
        .map(|connection| connection.target.clone())
        .unwrap_or_else(|| request.target.clone());
    let snapshot = tailscale::status().ok();
    let peer = snapshot
        .as_ref()
        .and_then(|snapshot| client::find_peer(snapshot, &target));
    let protocol = request
        .protocol
        .clone()
        .or_else(|| saved.as_ref().map(|connection| connection.protocol.clone()))
        .unwrap_or_else(|| {
            protocol_for_os(
                peer.as_ref()
                    .map(|peer| peer.os.as_str())
                    .unwrap_or("linux"),
            )
            .into()
        });
    let option = |key: &str| {
        saved
            .as_ref()
            .and_then(|connection| connection.options.get(key).cloned())
    };
    let kind = request
        .kind
        .clone()
        .or_else(|| saved.as_ref().map(|connection| connection.kind.clone()))
        .unwrap_or_else(|| "screen".into());
    let name = saved
        .as_ref()
        .map(|connection| connection.name.clone())
        .or_else(|| {
            peer.as_ref().map(|peer| {
                peer.host
                    .split('.')
                    .next()
                    .unwrap_or(&peer.host)
                    .to_string()
            })
        })
        .unwrap_or_else(|| target.split('.').next().unwrap_or(&target).to_string());
    if let Some(peer) = &peer {
        if !peer.online {
            return Err(format!("{} is offline", sanitize(&name)));
        }
    }
    // Connect to the Tailscale DNS name when we know it.
    let host = peer
        .as_ref()
        .filter(|peer| !peer.is_self)
        .and_then(|peer| peer.dns_name.as_deref().map(crate::util::trim_dot))
        .filter(|dns| !dns.is_empty())
        .unwrap_or_else(|| target.clone());
    let is_self = peer.as_ref().is_some_and(|peer| peer.is_self);

    match protocol.as_str() {
        "nirux" => {
            let monitor = request.monitor.clone().or_else(|| option("monitor"));
            let audio = request
                .audio
                .or_else(|| option("audio").map(|value| value == "on" || value == "true"));
            let view_only =
                request.view_only || option("view_only").is_some_and(|value| value == "true");
            connect_nirux(
                &name,
                &host,
                is_self,
                &kind,
                monitor,
                audio,
                view_only,
                request,
                peer.as_ref(),
            )
        }
        "rdp" | "vnc" | "ssh" => {
            if kind == "desktop" {
                return Err("own desktops (--kind desktop) need a NIRUX host".into());
            }
            let spec = crate::targets::Spec {
                name: name.clone(),
                host: peer
                    .as_ref()
                    .and_then(|peer| peer.ip.clone())
                    .filter(|_| protocol != "ssh")
                    .unwrap_or(host.clone()),
                port: saved.as_ref().and_then(|connection| connection.port()),
                user: option("user"),
                domain: option("domain"),
                password: match &saved {
                    Some(connection) if connection.uses_password() => {
                        match crate::secrets::lookup(&connection.id) {
                            Ok(password) => password,
                            Err(error) => {
                                eprintln!("no saved password: {}", sanitize(&error));
                                None
                            }
                        }
                    }
                    _ => None,
                },
                options: saved
                    .as_ref()
                    .map(|connection| connection.options.clone())
                    .unwrap_or_default(),
            };
            if request.print {
                println!("{}", crate::targets::plan(&protocol, &spec));
                return Ok(());
            }
            match protocol.as_str() {
                "rdp" => crate::targets::rdp(&spec),
                "vnc" => crate::targets::vnc(&spec),
                _ => crate::targets::ssh(&spec),
            }
        }
        other => Err(format!("unknown protocol {}", sanitize(other))),
    }
}

#[allow(clippy::too_many_arguments)]
fn connect_nirux(
    name: &str,
    host: &str,
    is_self: bool,
    kind: &str,
    monitor: Option<String>,
    audio: Option<bool>,
    view_only: bool,
    request: &ConnectRequest,
    peer: Option<&Peer>,
) -> Result<(), String> {
    let shown = sanitize(name);
    let local = if is_self {
        crate::agent::probe()
    } else {
        ssh::probe(host, request.timeout)
            .map_err(|error| client::format_connect_error(error, &shown))?
    };
    let v2 = local.supported_modes.iter().any(|mode| mode == MODE_V2);
    if kind == "desktop"
        && !local
            .supported_modes
            .iter()
            .any(|mode| mode == MODE_DESKTOP)
    {
        return Err(if v2 {
            format!(
                "{shown} cannot start an own desktop: niruremote-desktop is not installed there"
            )
        } else {
            format!(
                "{shown} runs NIRUREMOTE {}; own desktops need 0.3.0 or newer",
                sanitize(&local.agent_version)
            )
        });
    }
    if kind == "screen" {
        match local.state.as_str() {
            "ready" | "inactive" | "starting" => {}
            "no-session" => {
                let hint = if local
                    .supported_modes
                    .iter()
                    .any(|mode| mode == MODE_DESKTOP)
                {
                    " Use an own desktop instead: niruremote connect HOST --kind desktop"
                } else {
                    " Log in at the machine first."
                };
                return Err(format!("{shown} has no active X11 desktop session.{hint}"));
            }
            "unsupported-wayland" => {
                return Err(format!(
                    "{shown} runs Wayland. Use its built-in RDP (GNOME/KDE remote desktop) with --protocol rdp."
                ));
            }
            "backend-missing" if !v2 => {
                return Err(format!(
                    "{shown} runs NIRUREMOTE {} without x11vnc; update it to 0.3 (no x11vnc needed).",
                    sanitize(&local.agent_version)
                ));
            }
            "backend-missing" => {}
            other => {
                return Err(format!(
                    "{shown} is not ready: {} ({})",
                    sanitize(other),
                    sanitize(local.last_error.as_deref().unwrap_or(""))
                ));
            }
        }
    }
    // Only the shared screen shows the host's lock; an own desktop has its own.
    if let (Some(locker), "screen") = (&local.locker, kind) {
        eprintln!(
            "{shown}: the screen is locked ({}). You will see the lock screen; only the account password unlocks it.",
            sanitize(locker)
        );
    }
    if !v2 {
        // A 0.2 host: the x11vnc path, unchanged.
        eprintln!(
            "{shown} runs NIRUREMOTE {}: using the VNC fallback (update it for the native viewer)",
            sanitize(&local.agent_version)
        );
        let peer = peer
            .cloned()
            .ok_or("the VNC fallback needs a Tailscale peer")?;
        let (sender, receiver) = std::sync::mpsc::channel();
        events::watch_signals(sender.clone())?;
        return client::connect_linux(
            &peer,
            &client::ConnectOptions {
                print: request.print,
                timeout: request.timeout,
            },
            sender,
            receiver,
        );
    }
    let viewer = viewer_binary()?;
    let mut command = Command::new(&viewer);
    command.arg0("niruremote-viewer");
    if is_self {
        command.arg("--local");
    } else {
        command.args(["--host", host]);
    }
    command.args([
        "--name",
        name,
        "--kind",
        kind,
        "--timeout",
        &request.timeout.as_secs().to_string(),
    ]);
    if let Some(monitor) = &monitor {
        command.args(["--monitor", monitor]);
    }
    if let Some(audio) = audio {
        command.args(["--audio", if audio { "on" } else { "off" }]);
    }
    if view_only {
        command.arg("--view-only");
    }
    if request.print {
        println!("host:   {}", sanitize(host));
        println!(
            "agent:  NIRUREMOTE {} (protocol v2)",
            sanitize(&local.agent_version)
        );
        println!("plan:   ssh {} niruremote serve --stdio", sanitize(host));
        println!(
            "viewer: niruremote-viewer (kind {kind}, monitor {})",
            monitor.as_deref().unwrap_or("all")
        );
        return Ok(());
    }
    // The viewer becomes this process: `connect` lives exactly as long as
    // the session, like before.
    let error = command.exec();
    Err(format!("could not start the viewer: {error}"))
}

// ---------------------------------------------------------------------------
// gate: a forced command for a dedicated SSH key

/// The only remote commands NIRUREMOTE ever runs.
pub const GATE_ALLOWED: &[&[&str]] = &[
    &["niruremote", "probe", "--json"],
    &["niruremote", "serve", "--stdio"],
    &["niruremote", "stream"],
];

/// Which allowed command `original` is, if any (exact match after
/// splitting on whitespace; no shell, no globbing, no extra arguments).
pub fn gate_match(original: &str) -> Option<&'static [&'static str]> {
    let words: Vec<&str> = original.split_whitespace().collect();
    GATE_ALLOWED.iter().copied().find(|allowed| {
        allowed.len() == words.len()
            && allowed.iter().zip(&words).all(|(want, got)| {
                want == got
                    || (*want == "niruremote" && got.rsplit('/').next() == Some("niruremote"))
            })
    })
}

/// `niruremote gate`, for `command="niruremote gate",restrict` in
/// authorized_keys: the key can run NIRUREMOTE's fixed commands and
/// nothing else.
pub fn gate() -> Result<(), String> {
    let original = std::env::var("SSH_ORIGINAL_COMMAND").unwrap_or_default();
    let Some(allowed) = gate_match(&original) else {
        return Err("this key may only run NIRUREMOTE (probe, serve, stream)".into());
    };
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let error = Command::new(exe).args(&allowed[1..]).exec();
    Err(format!("gate: {error}"))
}

// ---------------------------------------------------------------------------
// sessions

pub fn client_sessions() -> Vec<ClientSession> {
    let mut sessions = Vec::new();
    let Ok(entries) = std::fs::read_dir(runtime_dir()) else {
        return sessions;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_record = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("client-") && name.ends_with(".json"));
        if !is_record {
            continue;
        }
        match crate::util::read_json::<ClientSession>(&path) {
            Some(session) if process_matches(session.pid, "niruremote") => sessions.push(session),
            Some(session) if !crate::util::is_pid_alive(session.pid) => {
                let _ = std::fs::remove_file(&path);
            }
            _ => {}
        }
    }
    sessions.sort_by_key(|session| session.started);
    sessions
}

pub fn print_sessions(sessions: &[ClientSession]) {
    if sessions.is_empty() {
        println!("No remote sessions.");
        return;
    }
    println!(
        "{:<22} {:<16} {:<8} {:<7} {:>6} {:>5} {:>7}",
        "ID", "TARGET", "KIND", "PROTO", "RTT", "FPS", "KBIT/S"
    );
    for session in sessions {
        println!(
            "{:<22} {:<16} {:<8} {:<7} {:>6} {:>5.0} {:>7}",
            session.id,
            sanitize(&session.name),
            session.kind,
            session.protocol,
            session.stats.rtt_ms,
            session.stats.fps,
            session.stats.kbps
        );
    }
}

/// `sessions --watch --json`: one line per change, at most one per second,
/// nothing at all while nothing changes. Blocks on inotify and on pidfds of
/// the live viewers (a viewer killed with SIGKILL is noticed too).
pub fn watch_sessions() -> Result<(), String> {
    let dir = runtime_dir();
    crate::util::ensure_private_dir(&dir).map_err(|error| error.to_string())?;
    let inotify = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if inotify < 0 {
        return Err("inotify is not available".into());
    }
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes())
        .map_err(|error| error.to_string())?;
    let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_DELETE | libc::IN_CREATE;
    if unsafe { libc::inotify_add_watch(inotify, path.as_ptr(), mask) } < 0 {
        return Err("cannot watch the runtime directory".into());
    }
    let mut last: Option<String> = None;
    let mut last_emit: Option<Instant> = None;
    let mut pending = true;
    loop {
        let sessions = client_sessions();
        if pending {
            let now = Instant::now();
            let due = last_emit
                .map(|at| at + Duration::from_secs(1))
                .filter(|due| *due > now);
            if due.is_none() {
                pending = false;
                let line = serde_json::to_string(&sessions).map_err(|error| error.to_string())?;
                if last.as_deref() != Some(line.as_str()) {
                    println!("{line}");
                    use std::io::Write;
                    if std::io::stdout().flush().is_err() {
                        return Ok(());
                    }
                    last = Some(line);
                    last_emit = Some(now);
                }
            }
        }
        // pidfds for live viewers: exit wakes us even without a file change.
        let pidfds: Vec<i32> = sessions
            .iter()
            .filter_map(|session| {
                let fd =
                    unsafe { libc::syscall(libc::SYS_pidfd_open, session.pid as libc::c_int, 0) }
                        as i32;
                (fd >= 0).then_some(fd)
            })
            .collect();
        let mut fds = vec![inotify];
        fds.extend(&pidfds);
        let deadline =
            pending.then(|| last_emit.unwrap_or_else(Instant::now) + Duration::from_secs(1));
        let ready = crate::wake::wait(&fds, deadline);
        for fd in &pidfds {
            unsafe {
                libc::close(*fd);
            }
        }
        if ready.iter().any(|ready| *ready) {
            pending = true;
            let mut buffer = [0u8; 4096];
            while unsafe { libc::read(inotify, buffer.as_mut_ptr().cast(), buffer.len()) } > 0 {}
        }
    }
}

pub fn disconnect(which: &str) -> Result<usize, String> {
    let sessions = client_sessions();
    let chosen: Vec<&ClientSession> = sessions
        .iter()
        .filter(|session| which == "all" || session.id == which || session.pid.to_string() == which)
        .collect();
    if chosen.is_empty() {
        return Err(format!("no session {}", sanitize(which)));
    }
    for session in &chosen {
        unsafe {
            libc::kill(session.pid as i32, libc::SIGTERM);
        }
        let _ = std::fs::remove_file(client_record_path(session.pid));
    }
    Ok(chosen.len())
}

// ---------------------------------------------------------------------------
// send

/// `niruremote send TARGET FILE...`: files to the host's
/// ~/Downloads/niruremote, over its own SSH channel (no viewer needed).
pub fn send(target: &str, paths: &[PathBuf], timeout: Duration) -> Result<(), String> {
    crate::util::ensure_ssh_agent_env();
    if paths.is_empty() {
        return Err("send needs at least one file".into());
    }
    let mut files = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        files.push(Outgoing::open(index as u32 + 1, path)?);
    }
    let saved = crate::connections::find(target);
    let target = saved
        .map(|connection| connection.target)
        .unwrap_or_else(|| target.to_string());
    let snapshot = tailscale::status().ok();
    let peer = snapshot
        .as_ref()
        .and_then(|snapshot| client::find_peer(snapshot, &target));
    let is_self = peer.as_ref().is_some_and(|peer| peer.is_self);
    let host = peer
        .as_ref()
        .and_then(|peer| peer.dns_name.as_deref().map(crate::util::trim_dot))
        .filter(|dns| !dns.is_empty())
        .unwrap_or(target.clone());
    let mut command = if is_self {
        let mut command = Command::new(std::env::current_exe().map_err(|error| error.to_string())?);
        command.args(["serve", "--stdio"]);
        command
    } else {
        ssh::serve_command(&host, timeout).map_err(|error| error.detail)?
    };
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::util::configure_child(&mut command, false, true);
    let mut child = command.spawn().map_err(|error| format!("ssh: {error}"))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    use std::io::Write;
    stdin
        .write_all(&proto::client_preamble())
        .map_err(|error| error.to_string())?;
    let (sender, writer) = link::spawn_writer(stdin, || {});
    sender.send(Frame::json(
        Channel::Control,
        kind::HELLO,
        &proto::Hello {
            client_version: env!("CARGO_PKG_VERSION").into(),
            kind: "files".into(),
            mode: Some("files".into()),
            codecs: Vec::new(),
            client_name: crate::util::hostname(),
            ..Default::default()
        },
    ));
    match proto::read_host_preamble(&mut stdout) {
        Ok((0, _)) => return Err("the host does not speak protocol v2".into()),
        Ok(_) => {}
        Err(error) => {
            let mut text = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                use std::io::Read;
                let _ = stderr.read_to_string(&mut text);
            }
            let detail = if text.trim().is_empty() {
                error.to_string()
            } else {
                text.trim().to_string()
            };
            return Err(format!(
                "{} cannot receive files (needs NIRUREMOTE 0.3): {}",
                sanitize(&host),
                sanitize(&detail)
            ));
        }
    }
    // Reader: progress and results.
    let (events_tx, events_rx) = std::sync::mpsc::channel::<Frame>();
    std::thread::spawn(move || {
        while let Ok(Some(frame)) = proto::read_frame(&mut stdout) {
            if events_tx.send(frame).is_err() {
                break;
            }
        }
    });
    let (signal_tx, signal_rx) = std::sync::mpsc::channel::<Event>();
    events::watch_signals(signal_tx)?;
    for file in &files {
        sender.send(file.offer());
        eprintln!(
            "sending {} ({})",
            sanitize(&file.name),
            human_size(file.size)
        );
    }
    let mut failures = 0;
    let mut remaining = files.len();
    let mut last_print = Instant::now();
    while remaining > 0 {
        for file in files.iter_mut().filter(|file| file.done.is_none()) {
            file.pump(&sender)?;
        }
        if signal_rx.try_recv().is_ok() {
            for file in files.iter_mut() {
                file.cancel(&sender);
            }
            eprintln!("cancelled");
            sender.send(Frame::new(Channel::Control, kind::BYE, Vec::new()));
            sender.close();
            let _ = writer.join();
            crate::util::stop_child(&mut child, Duration::from_secs(2));
            return Err("cancelled".into());
        }
        let frame = match events_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(frame) => frame,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => return Err("the connection closed during the transfer".into()),
        };
        match (frame.channel, frame.kind) {
            (Channel::Files, kind::FILE_PROGRESS) => {
                if let Some((id, bytes)) = crate::files::parse_progress(&frame.payload) {
                    if let Some(file) = files.iter_mut().find(|file| file.id == id) {
                        file.acked = bytes;
                        if last_print.elapsed() > Duration::from_millis(500) {
                            last_print = Instant::now();
                            eprintln!(
                                "  {} {} of {} ({:.0} %)",
                                sanitize(&file.name),
                                human_size(bytes),
                                human_size(file.size),
                                file.progress() * 100.0
                            );
                        }
                    }
                }
            }
            (Channel::Files, kind::FILE_RESULT) => {
                if let Ok(result) = frame.parse_json::<proto::FileResult>() {
                    if let Some(file) = files.iter_mut().find(|file| file.id == result.id) {
                        remaining -= 1;
                        if result.ok {
                            eprintln!(
                                "sent {} to {}",
                                sanitize(&file.name),
                                sanitize(
                                    result.path.as_deref().unwrap_or("~/Downloads/niruremote")
                                )
                            );
                            file.done = Some(Ok(String::new()));
                        } else {
                            failures += 1;
                            eprintln!(
                                "{} failed: {}",
                                sanitize(&file.name),
                                sanitize(result.error.as_deref().unwrap_or("unknown error"))
                            );
                            file.done = Some(Err(String::new()));
                        }
                    }
                }
            }
            (Channel::Control, kind::ERROR) => {
                return Err(sanitize(&String::from_utf8_lossy(&frame.payload)));
            }
            _ => {}
        }
    }
    sender.send(Frame::new(Channel::Control, kind::BYE, Vec::new()));
    sender.close();
    let _ = writer.join();
    crate::util::stop_child(&mut child, Duration::from_secs(2));
    if failures > 0 {
        Err(format!("{failures} file(s) failed"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached(state: &str, locked: bool, kinds: &[&str]) -> CachedPeer {
        CachedPeer {
            state: state.into(),
            locked,
            kinds: kinds.iter().map(|kind| kind.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn gate_allows_only_the_fixed_commands() {
        assert!(gate_match("niruremote serve --stdio").is_some());
        assert!(gate_match("/usr/local/bin/niruremote probe --json").is_some());
        assert!(gate_match("niruremote stream").is_some());
        assert!(gate_match("niruremote serve --stdio; rm -rf ~").is_none());
        assert!(gate_match("niruremote serve").is_none());
        assert!(gate_match("sh -c id").is_none());
        assert!(gate_match("evil/niruremotex probe --json").is_none());
        assert!(gate_match("").is_none());
    }

    #[test]
    fn contract_states() {
        assert_eq!(contract_state("linux", false, None), "offline");
        assert_eq!(contract_state("windows", true, None), "rdp");
        assert_eq!(contract_state("macOS", true, None), "vnc");
        assert_eq!(contract_state("iOS", true, None), "unsupported");
        assert_eq!(
            contract_state("linux", true, Some(&cached("ready", false, &[]))),
            "ready"
        );
        assert_eq!(
            contract_state("linux", true, Some(&cached("ready", true, &[]))),
            "locked"
        );
        assert_eq!(
            contract_state(
                "linux",
                true,
                Some(&cached("host-key-untrusted", false, &[]))
            ),
            "ssh-denied"
        );
        assert_eq!(
            contract_state("linux", true, Some(&cached("backend-missing", false, &[]))),
            "update-needed"
        );
        assert_eq!(
            contract_state("linux", true, Some(&cached("no-session", false, &[]))),
            "no-session"
        );
    }

    #[test]
    fn contract_kinds_follow_the_probe() {
        assert_eq!(contract_kinds("windows", None), vec!["rdp"]);
        assert_eq!(
            contract_kinds(
                "linux",
                Some(&cached("no-session", false, &["desktop", "ssh"]))
            ),
            vec!["desktop", "ssh"]
        );
        assert_eq!(
            contract_kinds("linux", Some(&cached("ready", false, &[]))),
            vec!["screen", "ssh"]
        );
        assert!(contract_kinds("linux", Some(&cached("ssh-denied", false, &[]))).is_empty());
        let mut local = LocalState::new();
        local.state = "no-session".into();
        local.supported_modes = vec![MODE_DESKTOP.into()];
        assert_eq!(kinds_from_probe(&local), vec!["desktop", "ssh"]);
        local.state = "inactive".into();
        assert_eq!(kinds_from_probe(&local), vec!["screen", "desktop", "ssh"]);
    }

    #[test]
    fn peer_entries_serialize_with_the_contract_keys() {
        let entry = PeerEntry {
            name: "void3".into(),
            host: "void3.example.ts.net".into(),
            ip: Some("100.64.0.3".into()),
            os: "linux".into(),
            online: true,
            state: "ready".into(),
            detail: "X11 :0".into(),
            last_seen: None,
            kinds: vec!["screen".into(), "ssh".into()],
            monitors: Some(2),
            monitor_names: vec!["DP-1".into(), "HDMI-1".into()],
            version: Some("0.3.0".into()),
            checked_at: Some(1),
        };
        let value = serde_json::to_value(vec![entry]).unwrap();
        assert_eq!(value[0]["monitors"], 2);
        assert_eq!(value[0]["monitor_names"][1], "HDMI-1");
        for key in [
            "name",
            "host",
            "os",
            "online",
            "state",
            "last_seen",
            "kinds",
        ] {
            assert!(value[0].get(key).is_some(), "{key}");
        }
    }
}
