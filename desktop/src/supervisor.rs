//! One supervisor process per desktop (`niruremote-desktop __supervise ID`).
//!
//! It starts the X server, the private session bus, the private audio
//! servers and the session, answers the control socket, and stops it all.
//! It is a child subreaper, so every process the desktop starts stays in its
//! tree; anything that escapes still carries `NIRUREMOTE_DESKTOP=ID` and is
//! found by that. When idle it sleeps in one `poll` with no timeout (only a
//! detached desktop has one: its idle deadline), so it costs no wakeups.

use crate::config::{self, Config};
use crate::state::{self, Record, Reply, Request};
use crate::xserver::{self, Backend};
use crate::{audio, hostbus, proc, session, util};
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Desktop {
    id: String,
    config: Config,
    paths: session::Paths,
    env: Vec<(OsString, OsString)>,
    record: Record,
    backend: Backend,
    xserver: i32,
    bus: i32,
    audio: Vec<i32>,
    session: i32,
    holder: Option<(i32, RawFd)>,
    detached_at: Option<Instant>,
    log: fs::File,
}

macro_rules! logln {
    ($desktop:expr, $($arg:tt)*) => {{
        let _ = writeln!($desktop.log, "[{}] {}", util::rfc3339(util::now_secs()), format!($($arg)*));
    }};
}

fn pipe() -> Result<(RawFd, RawFd), String> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("pipe: {}", std::io::Error::last_os_error()));
    }
    Ok((fds[0], fds[1]))
}

/// Read one line from `fd` within `limit`; None on EOF or timeout.
fn read_line_fd(fd: RawFd, limit: Duration) -> Option<String> {
    let deadline = Instant::now() + limit;
    let mut data = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready =
            unsafe { libc::poll(&mut pfd, 1, left.as_millis().min(i32::MAX as u128) as i32) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if ready == 0 {
            return None;
        }
        let mut byte = [0u8; 256];
        let count = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), byte.len()) };
        if count <= 0 {
            return (!data.is_empty()).then(|| String::from_utf8_lossy(&data).trim().to_string());
        }
        data.extend_from_slice(&byte[..count as usize]);
        if data.contains(&b'\n') {
            let text = String::from_utf8_lossy(&data);
            return Some(text.lines().next().unwrap_or("").trim().to_string());
        }
    }
}

fn close(fd: RawFd) {
    unsafe {
        libc::close(fd);
    }
}

/// Wait (startup only) until `path` exists.
fn wait_for_path(path: &Path, limit: Duration, alive_pid: i32) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        if !util::alive(alive_pid) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    path.exists()
}

impl Desktop {
    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .envs(self.env.iter().map(|(k, v)| (k, v)));
        command.current_dir(util::home());
        command.stdin(Stdio::null());
        let log = self.log.try_clone().ok();
        let log2 = self.log.try_clone().ok();
        command.stdout(log.map(Stdio::from).unwrap_or_else(Stdio::null));
        command.stderr(log2.map(Stdio::from).unwrap_or_else(Stdio::null));
        command
    }

    fn save(&mut self) {
        self.record.idle_stop_at = match (self.record.attached, self.detached_at) {
            (false, Some(at)) if self.config.idle_timeout > 0 => {
                let left = (at + Duration::from_secs(self.config.idle_timeout))
                    .saturating_duration_since(Instant::now());
                Some(util::rfc3339(util::now_secs() + left.as_secs()))
            }
            _ => None,
        };
        if let Err(error) = state::write_record(&self.paths.dir, &self.record) {
            logln!(self, "cannot write state: {error}");
        }
    }

    fn start_xserver(&mut self, program: &Path, size: (u32, u32)) -> Result<(), String> {
        let (low, high) = self.config.displays;
        let mut tried = 0;
        for number in low..=high {
            if !xserver::display_free(number) {
                continue;
            }
            tried += 1;
            if tried > 4 {
                break;
            }
            xserver::write_xauthority(&self.paths.xauthority, number)?;
            let (read, write) = pipe()?;
            let mut command = self.command(program);
            command.args(xserver::server_args(
                self.backend,
                number,
                &self.paths.dir,
                size,
                3,
            ));
            let child = proc::spawn(&mut command, &[(write, 3)]);
            close(write);
            let child = match child {
                Ok(child) => child,
                Err(error) => {
                    close(read);
                    return Err(format!("cannot start {}: {error}", program.display()));
                }
            };
            let pid = child.id() as i32;
            let line = read_line_fd(read, Duration::from_secs(20));
            close(read);
            if let Some(line) = line.filter(|line| line.parse::<u32>().is_ok()) {
                self.paths.display = format!(":{line}");
                self.xserver = pid;
                logln!(
                    self,
                    "X server {} on :{line} (pid {pid})",
                    self.backend.as_str()
                );
                return Ok(());
            }
            logln!(
                self,
                "X server did not start on :{number}; trying the next display"
            );
            proc::terminate_all(&[pid], Duration::from_secs(2));
            xserver::remove_stale_display_files(number);
        }
        let hint = match self.backend {
            Backend::XorgDummy => format!(" (see {})", self.paths.dir.join("xorg.log").display()),
            Backend::Xvfb => String::new(),
        };
        Err(format!("the X server did not start{hint}"))
    }

    fn start_bus(&mut self) -> Result<(), String> {
        let program = util::find_program("dbus-daemon").ok_or("dbus-daemon is not installed")?;
        let exe = std::env::current_exe().map_err(|error| error.to_string())?;
        let config = session::write_bus_config(&self.paths.dir, &self.paths.run, &exe)?;
        let (read, write) = pipe()?;
        let mut command = self.command(&program);
        command.arg(format!("--config-file={}", config.display()));
        command.args(["--nofork", "--nopidfile", "--print-address=3"]);
        let child = proc::spawn(&mut command, &[(write, 3)]);
        close(write);
        let child = child.map_err(|error| format!("cannot start dbus-daemon: {error}"))?;
        self.bus = child.id() as i32;
        let line = read_line_fd(read, Duration::from_secs(10));
        close(read);
        if line.is_none_or(|line| line.is_empty()) {
            return Err("the private session bus did not start".into());
        }
        Ok(())
    }

    fn start_audio(&mut self) -> Result<(), String> {
        let [pipewire, wireplumber, pulse] =
            audio::programs().ok_or("PipeWire, WirePlumber or pipewire-pulse is not installed")?;
        audio::prepare(&self.paths.dir)?;
        let config_home = self.paths.dir.join("audio/config");
        let state_home = self.paths.dir.join("audio/state");
        let spawn = |desktop: &mut Desktop, program: &Path| -> Result<i32, String> {
            let mut command = desktop.command(program);
            command
                .env("XDG_CONFIG_HOME", &config_home)
                .env("XDG_STATE_HOME", &state_home)
                .env_remove("DISPLAY");
            let child = proc::spawn(&mut command, &[])
                .map_err(|error| format!("cannot start {}: {error}", program.display()))?;
            let pid = child.id() as i32;
            desktop.audio.push(pid);
            Ok(pid)
        };
        let pid = spawn(self, &pipewire)?;
        if !wait_for_path(
            &self.paths.run.join("pipewire-0"),
            Duration::from_secs(5),
            pid,
        ) {
            return Err("PipeWire did not start".into());
        }
        spawn(self, &wireplumber)?;
        let pid = spawn(self, &pulse)?;
        if !wait_for_path(
            &self.paths.run.join("pulse/native"),
            Duration::from_secs(5),
            pid,
        ) {
            return Err("pipewire-pulse did not start".into());
        }
        Ok(())
    }

    fn start_session(&mut self) -> Result<(), String> {
        let program = util::find_program(&self.config.session).ok_or_else(|| {
            format!(
                "{} not found: install NIRUX (NIRUWM) or set session in {}",
                self.config.session,
                config::path().display()
            )
        })?;
        let mut command = self.command(&program);
        command.envs(session::session_env());
        command.process_group(0);
        let child = proc::spawn(&mut command, &[])
            .map_err(|error| format!("cannot start {}: {error}", program.display()))?;
        self.session = child.id() as i32;
        logln!(self, "session {} (pid {})", program.display(), self.session);
        Ok(())
    }

    fn resize(&mut self, size: (u32, u32)) -> Result<(), String> {
        let size = util::clamp_size(size);
        let text = format!("{}x{}", size.0, size.1);
        if text == self.record.size {
            return Ok(());
        }
        if !self.backend.resizable() {
            return Err(format!(
                "this desktop runs on Xvfb and keeps its size ({}); install the Xorg dummy driver to resize ({})",
                self.record.size,
                xserver::install_hint()
            ));
        }
        xserver::resize(&self.paths.display, &self.record.xauthority, size)?;
        self.record.size = text;
        logln!(self, "resized to {}", self.record.size);
        Ok(())
    }

    fn lock(&mut self) {
        let (program, args): (Option<PathBuf>, &[&str]) = match util::find_program("niructl") {
            Some(path) => (Some(path), &["lock", "--reason", "session"]),
            None => (
                util::find_program("nirulock"),
                &["--lock", "--reason", "session"],
            ),
        };
        let Some(program) = program else {
            logln!(
                self,
                "no niructl or nirulock: the detached desktop is not locked"
            );
            return;
        };
        let mut command = self.command(&program);
        command.args(args);
        match proc::spawn(&mut command, &[]) {
            Ok(_) => logln!(self, "locked on detach"),
            Err(error) => logln!(self, "lock on detach failed: {error}"),
        }
    }

    fn attach(
        &mut self,
        holder: Option<i32>,
        size: Option<&str>,
        client: Option<&str>,
    ) -> Result<(), String> {
        if let Some(size) = size {
            if let Err(error) = self.resize(util::parse_size(size)?) {
                self.record
                    .notes
                    .retain(|note| !note.starts_with("resize: "));
                self.record.notes.push(format!("resize: {error}"));
            }
        }
        self.drop_holder();
        if let Some(pid) = holder.filter(|pid| *pid > 1) {
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
            if fd >= 0 {
                self.holder = Some((pid, fd));
                self.record.holder_pid = Some(pid);
            }
        }
        self.record.attached = true;
        self.record.attached_since = Some(util::rfc3339(util::now_secs()));
        self.record.detached_since = None;
        self.detached_at = None;
        self.save();
        let from = client
            .map(|text| format!(" from {}", util::clean_text(text)))
            .unwrap_or_default();
        logln!(self, "attached{from}");
        hostbus::notify_host(
            "Remote desktop attached",
            &format!(
                "Your private desktop {} ({}) was opened{from}.",
                self.paths.display, self.id
            ),
        );
        Ok(())
    }

    fn drop_holder(&mut self) {
        if let Some((_, fd)) = self.holder.take() {
            close(fd);
        }
        self.record.holder_pid = None;
    }

    fn detach(&mut self, why: &str) {
        self.drop_holder();
        if !self.record.attached {
            return;
        }
        self.record.attached = false;
        self.record.detached_since = Some(util::rfc3339(util::now_secs()));
        self.detached_at = Some(Instant::now());
        logln!(self, "detached ({why})");
        if self.config.lock_on_detach {
            self.lock();
        }
        self.save();
    }

    fn stop(&mut self, why: &str) {
        logln!(self, "stopping ({why})");
        let mut killed = 0;
        if self.session > 0 && util::alive(self.session) {
            // The session script ends its helpers on SIGTERM. Its own
            // shutdown-cue marker tells it the cue was just played, so it
            // does not play (and wait for) the shutdown sound into a
            // desktop nobody hears.
            let _ = fs::write(
                self.paths.run.join("niruwm-shutdown-cue"),
                util::now_secs().to_string(),
            );
            util::kill(self.session, libc::SIGTERM);
            proc::wait_gone(&[self.session], Duration::from_secs(5));
        }
        let me = std::process::id() as i32;
        let rest: Vec<i32> = util::descendants(me)
            .into_iter()
            .filter(|pid| *pid != self.xserver)
            .collect();
        killed += proc::terminate_all(&rest, Duration::from_secs(3));
        let escaped: Vec<i32> = util::marked_processes(&self.id)
            .into_iter()
            .filter(|pid| *pid != self.xserver && *pid != me)
            .collect();
        if !escaped.is_empty() {
            logln!(
                self,
                "stopping {} process(es) outside the desktop tree",
                escaped.len()
            );
        }
        killed += proc::terminate_all(&escaped, Duration::from_secs(3));
        killed += proc::terminate_all(&[self.xserver], Duration::from_secs(3));
        proc::reap_all();
        if let Some(number) = self
            .paths
            .display
            .strip_prefix(':')
            .and_then(|n| n.parse().ok())
        {
            xserver::remove_stale_display_files(number);
        }
        if killed > 0 {
            logln!(self, "{killed} process(es) needed SIGKILL");
        }
        self.drop_holder();
        hostbus::notify_host(
            "Remote desktop stopped",
            &format!(
                "Your private desktop {} ({}) was stopped: {why}.",
                self.paths.display, self.id
            ),
        );
        keep_last_log(&self.paths.dir.join("desktop.log"));
        util::unmount_below(&self.paths.dir);
        let _ = fs::remove_dir_all(&self.paths.dir);
    }

    fn handle(&mut self, stream: UnixStream) -> Option<String> {
        if !peer_is_me(&stream) {
            return None;
        }
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
        let mut line = String::new();
        let mut reader = BufReader::new(stream.try_clone().ok()?).take(64 * 1024);
        reader.read_line(&mut line).ok()?;
        let request: Request = match serde_json::from_str(line.trim()) {
            Ok(request) => request,
            Err(_) => {
                reply(&stream, Err("bad request".into()), None);
                return None;
            }
        };
        let mut stop = None;
        let result = match request.cmd.as_str() {
            "status" => Ok(()),
            "attach" => self.attach(
                request.pid,
                request.size.as_deref(),
                request.client.as_deref(),
            ),
            "detach" => {
                self.detach("detach command");
                Ok(())
            }
            "resize" => match request.size.as_deref().map(util::parse_size) {
                Some(Ok(size)) => {
                    let result = self.resize(size);
                    self.save();
                    result
                }
                Some(Err(error)) => Err(error),
                None => Err("resize needs a size".into()),
            },
            "stop" => {
                stop = Some("stop command".to_string());
                Ok(())
            }
            other => Err(format!("unknown command {other}")),
        };
        reply(&stream, result, Some(&self.record));
        stop
    }
}

/// Keep the log of the last stopped desktop (its end, at most 256 KiB) in
/// `~/.local/state/niruremote-desktop/last-desktop.log` for diagnostics.
fn keep_last_log(log: &Path) {
    let Ok(data) = fs::read(log) else {
        return;
    };
    let tail = &data[data.len().saturating_sub(256 * 1024)..];
    let dir = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| util::home().join(".local/state"))
        .join("niruremote-desktop");
    if fs::create_dir_all(&dir).is_ok() {
        let _ = util::write_private(&dir.join("last-desktop.log"), tail, 0o600);
    }
}

fn peer_is_me(stream: &UnixStream) -> bool {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    result == 0 && cred.uid == util::uid()
}

fn reply(mut stream: &UnixStream, result: Result<(), String>, record: Option<&Record>) {
    let reply = match result {
        Ok(()) => Reply {
            ok: true,
            error: None,
            record: record.cloned(),
        },
        Err(error) => Reply {
            ok: false,
            error: Some(error),
            record: None,
        },
    };
    if let Ok(mut text) = serde_json::to_string(&reply) {
        text.push('\n');
        let _ = stream.write_all(text.as_bytes());
    }
}

fn signal_fd() -> Result<RawFd, String> {
    unsafe {
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        for signal in [
            libc::SIGCHLD,
            libc::SIGTERM,
            libc::SIGINT,
            libc::SIGHUP,
            libc::SIGQUIT,
        ] {
            libc::sigaddset(&mut mask, signal);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut());
        let fd = libc::signalfd(-1, &mask, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            return Err(format!("signalfd: {}", std::io::Error::last_os_error()));
        }
        Ok(fd)
    }
}

fn watch_dir(dir: &Path) -> RawFd {
    use std::os::unix::ffi::OsStrExt;
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if fd < 0 {
        return -1;
    }
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return fd;
    };
    unsafe {
        libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_DELETE_SELF | libc::IN_MOVE_SELF);
    }
    fd
}

fn report(ready: Option<RawFd>, text: &str) {
    if let Some(fd) = ready {
        let line = format!("{}\n", text.replace('\n', " "));
        unsafe {
            libc::write(fd, line.as_ptr().cast(), line.len());
        }
    }
}

/// Entry point of `__supervise ID --size WxH [--ready-fd N]`.
pub fn run(id: &str, size: (u32, u32), ready: Option<RawFd>) -> Result<(), String> {
    if !state::valid_id(id) {
        return Err("bad desktop id".into());
    }
    let dir = state::desktop_dir(id)?;
    if !util::is_private_dir(&dir) {
        report(ready, "ERR desktop directory is missing");
        return Err("desktop directory is missing".into());
    }
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("desktop.log"))
        .map_err(|error| error.to_string())?;
    let _ = fs::set_permissions(dir.join("desktop.log"), fs::Permissions::from_mode(0o600));
    unsafe {
        libc::dup2(log.as_raw_fd(), 1);
        libc::dup2(log.as_raw_fd(), 2);
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
        if null >= 0 {
            libc::dup2(null, 0);
            libc::close(null);
        }
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }
    let signals = signal_fd()?;
    let result = start(id, dir, size, log);
    match result {
        Ok(mut desktop) => {
            // The control socket listens before the caller hears "OK": the
            // attach that follows connects to it at once.
            let listener = match UnixListener::bind(state::control_path(&desktop.paths.dir)) {
                Ok(listener) => listener,
                Err(error) => {
                    let error = format!("control socket: {error}");
                    report(ready, &format!("ERR {error}"));
                    desktop.stop("control socket failed");
                    return Err(error);
                }
            };
            report(ready, "OK");
            if let Some(fd) = ready {
                close(fd);
            }
            hostbus::notify_host(
                "Remote desktop started",
                &format!(
                    "A private desktop {} ({}) was started for a remote connection.",
                    desktop.paths.display, desktop.id
                ),
            );
            event_loop(&mut desktop, signals, listener);
            Ok(())
        }
        Err((error, desktop)) => {
            report(ready, &format!("ERR {error}"));
            if let Some(mut desktop) = desktop {
                desktop.stop("start failed");
            }
            Err(error)
        }
    }
}

type StartError = (String, Option<Box<Desktop>>);

fn start(id: &str, dir: PathBuf, size: (u32, u32), log: fs::File) -> Result<Desktop, StartError> {
    let fail = |error: String| (error, None);
    let config = config::load().map_err(fail)?;
    let (backend, program) = xserver::choose(config.server).map_err(fail)?;
    let real_runtime = util::real_runtime_dir().map_err(fail)?;
    let run = dir.join("run");
    util::ensure_private_dir(&run).map_err(fail)?;
    session::link_shared(&run, &real_runtime);
    fs::create_dir_all(dir.join("xorg.conf.d")).map_err(|error| fail(error.to_string()))?;
    fs::write(dir.join("xorg.conf"), xserver::xorg_conf())
        .map_err(|error| fail(error.to_string()))?;
    let paths = session::Paths {
        dir: dir.clone(),
        run: run.clone(),
        real_runtime,
        display: String::new(),
        xauthority: dir.join("Xauthority"),
    };
    let now = util::now_secs();
    let record = Record {
        id: id.to_string(),
        size: format!("{}x{}", size.0, size.1),
        started: util::rfc3339(now),
        attached: false,
        display: String::new(),
        xauthority: paths.xauthority.display().to_string(),
        backend: backend.as_str().into(),
        resizable: backend.resizable(),
        locked_on_detach: config.lock_on_detach,
        supervisor_pid: std::process::id() as i32,
        runtime_dir: run.display().to_string(),
        keyring: String::new(),
        persistent: session::persistent(),
        ..Record::default()
    };
    let mut desktop = Desktop {
        id: id.to_string(),
        config,
        env: Vec::new(),
        paths,
        record,
        backend,
        xserver: 0,
        bus: 0,
        audio: Vec::new(),
        session: 0,
        holder: None,
        detached_at: Some(Instant::now()),
        log,
    };
    desktop.env = session::base_env(id, &desktop.paths);
    macro_rules! tryd {
        ($e:expr) => {
            match $e {
                Ok(value) => value,
                Err(error) => return Err((error, Some(Box::new(desktop)))),
            }
        };
    }
    tryd!(desktop.start_xserver(&program, size));
    desktop.env = session::base_env(id, &desktop.paths);
    desktop.record.display = desktop.paths.display.clone();
    if backend.resizable() {
        let wanted = util::clamp_size(size);
        desktop.record.size = String::new();
        if let Err(error) = desktop.resize(wanted) {
            logln!(desktop, "initial size: {error}");
            desktop.record.notes.push(format!("resize: {error}"));
            desktop.record.size = "2048x1536".into();
        }
    } else {
        desktop
            .record
            .notes
            .push("fixed size: Xvfb cannot resize; install the Xorg dummy driver".into());
    }
    tryd!(desktop.start_bus());
    if desktop.config.audio {
        match desktop.start_audio() {
            Ok(()) => desktop.record.audio = Some(audio::describe(&desktop.paths.run)),
            Err(error) => {
                logln!(desktop, "audio: {error}");
                let pids = std::mem::take(&mut desktop.audio);
                proc::terminate_all(&pids, Duration::from_secs(2));
                desktop.record.notes.push(format!("no audio: {error}"));
            }
        }
    }
    let (keyring, _) = hostbus::find_keyring();
    desktop.record.keyring = keyring.as_str().into();
    if keyring != hostbus::Keyring::Unlocked {
        desktop.record.notes.push(format!(
            "login keyring {}: saved passwords are not available in this desktop until you log in on the host",
            keyring.as_str()
        ));
    }
    if !desktop.record.persistent {
        desktop.record.notes.push(
            "not lingering: the desktop stops when your last login on the host ends (sudo loginctl enable-linger USER keeps it)"
                .into(),
        );
    }
    tryd!(desktop.start_session());
    desktop.save();
    Ok(desktop)
}

fn event_loop(desktop: &mut Desktop, signals: RawFd, listener: UnixListener) {
    let _ = fs::set_permissions(
        state::control_path(&desktop.paths.dir),
        fs::Permissions::from_mode(0o600),
    );
    listener.set_nonblocking(true).ok();
    let watch = watch_dir(&desktop.paths.dir);
    let why = loop {
        let holder_fd = desktop.holder.map(|(_, fd)| fd).unwrap_or(-1);
        let mut fds = [
            libc::pollfd {
                fd: signals,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: watch,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: holder_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout = match (desktop.record.attached, desktop.detached_at) {
            (false, Some(at)) if desktop.config.idle_timeout > 0 => {
                let deadline = at + Duration::from_secs(desktop.config.idle_timeout);
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break "idle timeout".to_string();
                }
                left.as_millis().min(i32::MAX as u128) as i32
            }
            _ => -1,
        };
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break "poll failed".to_string();
        }
        if fds[0].revents != 0 {
            let mut info = [0u8; 128];
            let mut stop = None;
            while unsafe { libc::read(signals, info.as_mut_ptr().cast(), info.len()) } == 128 {
                let signal = u32::from_ne_bytes([info[0], info[1], info[2], info[3]]) as i32;
                if signal != libc::SIGCHLD {
                    stop = Some(format!("signal {signal}"));
                }
            }
            if let Some(why) = stop {
                break why;
            }
            let reaped = proc::reap_all();
            if reaped.contains(&desktop.session) {
                break "the session ended".to_string();
            }
            if reaped.contains(&desktop.xserver) {
                break "the X server ended".to_string();
            }
            if reaped.contains(&desktop.bus) {
                break "the session bus ended".to_string();
            }
            for pid in &reaped {
                if desktop.audio.contains(pid) {
                    logln!(desktop, "audio server {pid} ended");
                    desktop.audio.retain(|p| p != pid);
                    desktop.record.audio = None;
                    desktop.save();
                }
            }
        }
        if fds[1].revents != 0 {
            let mut stop = None;
            while let Ok((stream, _)) = listener.accept() {
                stream.set_nonblocking(false).ok();
                if let Some(why) = desktop.handle(stream) {
                    stop = Some(why);
                }
            }
            if let Some(why) = stop {
                break why;
            }
        }
        if watch >= 0 && fds[2].revents != 0 {
            let mut buffer = [0u8; 4096];
            let count = unsafe { libc::read(watch, buffer.as_mut_ptr().cast(), buffer.len()) };
            if count > 0 && !desktop.paths.dir.exists() {
                break "the runtime directory was removed (logout)".to_string();
            }
        }
        if holder_fd >= 0 && fds[3].revents != 0 {
            desktop.detach("the client went away");
        }
    };
    drop(listener);
    if watch >= 0 {
        close(watch);
    }
    desktop.stop(&why);
}

/// Start the supervisor for a new desktop, detached from the caller (its own
/// session, and on systemd hosts its own scope in the user manager so the
/// end of the SSH login does not end it). Waits for it to report.
pub fn launch(id: &str, size: (u32, u32)) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let dir = state::desktop_dir(id)?;
    let runtime = util::real_runtime_dir()?;
    let systemd_run = util::find_program("systemd-run")
        .filter(|_| runtime.join("systemd/private").exists() || runtime.join("bus").exists());
    let attempts: Vec<Option<PathBuf>> = match systemd_run {
        Some(path) => vec![Some(path), None],
        None => vec![None],
    };
    let mut last = String::from("the desktop supervisor did not start");
    for wrapper in attempts {
        let (read, write) = pipe()?;
        let size_text = format!("{}x{}", size.0, size.1);
        let mut command = match &wrapper {
            Some(systemd_run) => {
                let mut command = Command::new(systemd_run);
                command
                    .args(["--user", "--scope", "--quiet", "--collect"])
                    .arg(format!("--unit=niruremote-desktop-{id}"))
                    .arg("--description=NIRUREMOTE private desktop")
                    .arg("--")
                    .arg(&exe);
                command
            }
            None => Command::new(&exe),
        };
        command
            .args([
                "__supervise",
                id,
                "--size",
                &size_text,
                "--ready-fd",
                &write.to_string(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        let launch_log = fs::File::create(dir.join("launch.log")).ok();
        command.stderr(launch_log.map(Stdio::from).unwrap_or_else(Stdio::null));
        unsafe {
            use std::os::unix::process::CommandExt;
            command.pre_exec(move || {
                libc::setsid();
                let flags = libc::fcntl(write, libc::F_GETFD);
                libc::fcntl(write, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                Ok(())
            });
        }
        let spawned = command.spawn();
        close(write);
        if let Err(error) = spawned {
            close(read);
            last = format!("cannot start the supervisor: {error}");
            continue;
        }
        let line = read_line_fd(read, Duration::from_secs(60));
        close(read);
        match line {
            Some(line) if line == "OK" => {
                let _ = fs::remove_file(dir.join("launch.log"));
                return Ok(());
            }
            Some(line) => {
                let error = line.strip_prefix("ERR ").unwrap_or(&line).to_string();
                return Err(error);
            }
            None => {
                let text = fs::read_to_string(dir.join("launch.log")).unwrap_or_default();
                if !text.trim().is_empty() {
                    last = util::clean_text(text.lines().last().unwrap_or(""));
                }
                // Try again without the wrapper (no user manager reachable).
            }
        }
    }
    Err(last)
}
