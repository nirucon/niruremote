//! `niruremote-desktop`: private headless NIRUX desktops for NIRUREMOTE.
//!
//! A desktop is a NIRUWM session on its own X server (Xorg with the dummy
//! driver, or Xvfb), invisible on the host's screens, in the size of the
//! viewer's window. It survives a disconnect (detach) and is found again by
//! the next connection (attach), like a tmux session. NIRUREMOTE runs this
//! program on the host through its SSH command path; see docs/DESKTOP.md.

mod audio;
mod config;
mod dbus;
mod hostbus;
mod lockcheck;
mod proc;
mod session;
mod state;
mod supervisor;
mod util;
mod xserver;

use state::{Record, Request};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("niruremote-desktop: {}", error.replace('\n', " "));
            ExitCode::FAILURE
        }
    }
}

struct Args {
    rest: Vec<String>,
}

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        let before = self.rest.len();
        self.rest.retain(|arg| arg != name);
        before != self.rest.len()
    }
    fn value(&mut self, name: &str) -> Result<Option<String>, String> {
        let Some(index) = self.rest.iter().position(|arg| arg == name) else {
            let prefix = format!("{name}=");
            if let Some(index) = self.rest.iter().position(|arg| arg.starts_with(&prefix)) {
                let value = self.rest.remove(index)[prefix.len()..].to_string();
                return Ok(Some(value));
            }
            return Ok(None);
        };
        if index + 1 >= self.rest.len() {
            return Err(format!("{name} needs a value"));
        }
        let value = self.rest.remove(index + 1);
        self.rest.remove(index);
        Ok(Some(value))
    }
    fn positional(&mut self) -> Option<String> {
        let index = self.rest.iter().position(|arg| !arg.starts_with("--"))?;
        Some(self.rest.remove(index))
    }
    fn done(&self) -> Result<(), String> {
        match self.rest.first() {
            Some(arg) => Err(format!(
                "unexpected argument {arg:?}; see niruremote-desktop help"
            )),
            None => Ok(()),
        }
    }
}

fn run() -> Result<(), String> {
    let mut all: Vec<String> = std::env::args().skip(1).collect();
    if all.is_empty() {
        print_help();
        return Ok(());
    }
    let command = all.remove(0);
    let mut args = Args { rest: all };
    if util::euid() == 0 || util::uid() == 0 {
        return Err("never runs as root; connect as your own user".into());
    }
    match command.as_str() {
        "--version" | "-V" | "version" => {
            println!("niruremote-desktop {VERSION}");
            Ok(())
        }
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        "start" => cmd_start(args),
        "attach" => cmd_attach(args),
        "detach" => cmd_simple(args, "detach"),
        "unlock" => cmd_unlock(args),
        "resize" => cmd_resize(args),
        "stop" => cmd_stop(args),
        "list" => cmd_list(args),
        "doctor" => cmd_doctor(args),
        "secrets-bridge" => hostbus::run_bridge(),
        "__supervise" => {
            let id = args.positional().ok_or("missing id")?;
            let size = util::parse_size(&args.value("--size")?.ok_or("missing --size")?)?;
            let ready = match args.value("--ready-fd")? {
                Some(text) => Some(text.parse::<i32>().map_err(|_| "bad --ready-fd")?),
                None => None,
            };
            supervisor::run(&id, size, ready)
        }
        other => Err(format!(
            "unknown command {other:?}; see niruremote-desktop help"
        )),
    }
}

fn print_help() {
    println!(
        "niruremote-desktop {VERSION}: private headless NIRUX desktops for NIRUREMOTE

Usage:
  niruremote-desktop start [--size WxH] [--attach] [--pid PID] [--json]
  niruremote-desktop attach [ID] [--size WxH] [--pid PID] [--json]
  niruremote-desktop detach [ID] [--json]
  niruremote-desktop unlock [ID] [--json]   (password on standard input)
  niruremote-desktop resize [ID] WxH [--json]
  niruremote-desktop stop ID|all [--json]
  niruremote-desktop list [--json]
  niruremote-desktop doctor [--json]

A desktop runs NIRUWM on its own X server that no screen shows. It keeps
running when the client leaves (detach) and stops after the idle timeout
(default 24 h) or with stop. A detach locks it (lock_on_detach) and
confirms that the lock screen holds the input; when it cannot (an
application keeps a grab), the desktop is \"unverified\" and NIRUREMOTE
shows nothing of it until unlock has checked the account password. attach marks it in use by PID (default: the
calling process) and detaches by itself when that process ends.
start --attach attaches the existing desktop when the limit is reached.

Config: ~/.config/niruremote/desktop.toml (max_desktops, idle_timeout,
server, size, displays, lock_on_detach, audio, session)."
    );
}

fn print_record(record: &Record, json: bool) -> Result<(), String> {
    if json {
        let text = serde_json::to_string_pretty(record).map_err(|error| error.to_string())?;
        println!("{text}");
    } else {
        println!(
            "{}  {}  {}  {}  {}",
            record.id,
            record.display,
            record.size,
            if record.attached {
                "attached"
            } else {
                "detached"
            },
            record.started
        );
        for note in &record.notes {
            println!("  note: {note}");
        }
    }
    Ok(())
}

fn client_text() -> Option<String> {
    std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|text| text.split_whitespace().next().map(str::to_string))
}

fn holder(args: &mut Args) -> Result<i32, String> {
    match args.value("--pid")? {
        Some(text) => text
            .parse::<i32>()
            .map_err(|_| "--pid needs a process id".into()),
        None => Ok(unsafe { libc::getppid() }),
    }
}

fn attach_request(id: &str, size: Option<String>, pid: i32) -> Result<Record, String> {
    let reply = state::request(
        id,
        &Request {
            cmd: "attach".into(),
            pid: Some(pid),
            size,
            client: client_text(),
            ..Default::default()
        },
        Duration::from_secs(20),
    )?;
    reply
        .record
        .ok_or_else(|| "no desktop state in the reply".into())
}

fn cmd_start(mut args: Args) -> Result<(), String> {
    let json = args.flag("--json");
    let and_attach = args.flag("--attach");
    let size_arg = args.value("--size")?;
    let pid = holder(&mut args)?;
    args.done()?;
    let config = config::load()?;
    let size = match &size_arg {
        Some(text) => util::clamp_size(util::parse_size(text)?),
        None => config.size,
    };
    let running = state::list()?;
    if running.len() >= config.max_desktops {
        if and_attach {
            let latest = running.last().expect("at least one desktop");
            let record = attach_request(&latest.id, size_arg, pid)?;
            return print_record(&record, json);
        }
        let ids: Vec<&str> = running.iter().map(|record| record.id.as_str()).collect();
        return Err(format!(
            "{} desktop(s) already running (max_desktops = {}): attach {} or stop it",
            running.len(),
            config.max_desktops,
            ids.join(", ")
        ));
    }
    let base = state::ensure_base_dir()?;
    let id = state::new_id()?;
    let dir = base.join(&id);
    util::ensure_private_dir(&dir)?;
    if let Err(error) = supervisor::launch(&id, size) {
        if dir.exists()
            && !util::all_pids()
                .into_iter()
                .any(|p| state::supervisor_alive(p, &id))
        {
            state::clean_stale(&id, &dir, state::read_record(&dir).as_ref());
        }
        return Err(error);
    }
    let record = if and_attach {
        attach_request(&id, None, pid)?
    } else {
        state::read_record(&dir).ok_or("the desktop started but wrote no state")?
    };
    print_record(&record, json)
}

fn cmd_attach(mut args: Args) -> Result<(), String> {
    let json = args.flag("--json");
    let size = args.value("--size")?;
    let pid = holder(&mut args)?;
    let id = args.positional();
    args.done()?;
    let target = state::find(id.as_deref())?;
    let record = attach_request(&target.id, size, pid)?;
    print_record(&record, json)
}

fn cmd_simple(mut args: Args, cmd: &str) -> Result<(), String> {
    let json = args.flag("--json");
    let id = args.positional();
    args.done()?;
    let target = state::find(id.as_deref())?;
    let reply = state::request(
        &target.id,
        &Request {
            cmd: cmd.into(),
            pid: None,
            size: None,
            client: None,
            ..Default::default()
        },
        Duration::from_secs(10),
    )?;
    print_record(&reply.record.unwrap_or(target), json)
}

/// `unlock [ID]`: the attach gate of a desktop whose lock could not be
/// confirmed. The password is read from standard input (one line), never
/// from the command line.
fn cmd_unlock(mut args: Args) -> Result<(), String> {
    use std::io::Read;
    let json = args.flag("--json");
    let id = args.positional();
    args.done()?;
    let target = state::find(id.as_deref())?;
    let mut raw = Vec::new();
    std::io::stdin()
        .take(4096)
        .read_to_end(&mut raw)
        .map_err(|error| format!("cannot read the password: {error}"))?;
    let end = raw.iter().position(|b| *b == b'\n').unwrap_or(raw.len());
    let password = String::from_utf8(raw[..end].to_vec()).unwrap_or_default();
    raw.fill(0);
    let result = state::request(
        &target.id,
        &Request {
            cmd: "unlock".into(),
            password: Some(password),
            ..Default::default()
        },
        Duration::from_secs(40),
    );
    let reply = result?;
    print_record(&reply.record.unwrap_or(target), json)
}

fn cmd_resize(mut args: Args) -> Result<(), String> {
    let json = args.flag("--json");
    let first = args.positional().ok_or("resize needs a size (WxH)")?;
    let (id, size) = match args.positional() {
        Some(size) => (Some(first), size),
        None => (None, first),
    };
    args.done()?;
    util::parse_size(&size)?;
    let target = state::find(id.as_deref())?;
    let reply = state::request(
        &target.id,
        &Request {
            cmd: "resize".into(),
            pid: None,
            size: Some(size),
            client: None,
            ..Default::default()
        },
        Duration::from_secs(20),
    )?;
    print_record(&reply.record.unwrap_or(target), json)
}

fn cmd_stop(mut args: Args) -> Result<(), String> {
    let json = args.flag("--json");
    let id = args.positional();
    args.done()?;
    let targets: Vec<Record> = match id.as_deref() {
        Some("all") => state::list()?,
        other => vec![state::find(other)?],
    };
    let mut stopped = Vec::new();
    for target in targets {
        let request = Request {
            cmd: "stop".into(),
            pid: None,
            size: None,
            client: None,
            ..Default::default()
        };
        if let Err(error) = state::request(&target.id, &request, Duration::from_secs(10)) {
            // A supervisor that does not answer is stopped by signal.
            eprintln!("niruremote-desktop: {error}; stopping it by signal");
            util::kill(target.supervisor_pid, libc::SIGTERM);
        }
        // Stop is synchronous: wait until the supervisor has cleaned up.
        let deadline = Instant::now() + Duration::from_secs(30);
        while state::supervisor_alive(target.supervisor_pid, &target.id)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        if state::supervisor_alive(target.supervisor_pid, &target.id) {
            util::kill(target.supervisor_pid, libc::SIGKILL);
        }
        let dir = state::desktop_dir(&target.id)?;
        if dir.exists() || !util::marked_processes(&target.id).is_empty() {
            state::clean_stale(&target.id, &dir, Some(&target));
        }
        stopped.push(target.id);
    }
    if json {
        println!("{}", serde_json::json!({ "stopped": stopped }));
    } else if stopped.is_empty() {
        println!("no desktop was running");
    } else {
        println!("stopped {}", stopped.join(", "));
    }
    Ok(())
}

fn cmd_list(mut args: Args) -> Result<(), String> {
    let json = args.flag("--json");
    args.done()?;
    let records = state::list()?;
    if json {
        let text = serde_json::to_string_pretty(&records).map_err(|error| error.to_string())?;
        println!("{text}");
    } else if records.is_empty() {
        println!("no private desktops");
    } else {
        for record in &records {
            print_record(record, false)?;
        }
    }
    Ok(())
}

fn cmd_doctor(mut args: Args) -> Result<(), String> {
    let json = args.flag("--json");
    args.done()?;
    let config = config::load();
    let mut checks: Vec<(String, bool, String)> = Vec::new();
    let mut check = |name: &str, ok: bool, detail: String| checks.push((name.into(), ok, detail));
    match &config {
        Ok(_) => check("config", true, config::path().display().to_string()),
        Err(error) => check("config", false, error.clone()),
    }
    let config = config.unwrap_or_default();
    match xserver::xorg_dummy() {
        Some(path) => check(
            "xorg-dummy",
            true,
            format!("{} (resizable)", path.display()),
        ),
        None => check(
            "xorg-dummy",
            false,
            format!("missing: {}", xserver::install_hint()),
        ),
    }
    match xserver::xvfb() {
        Some(path) => check(
            "xvfb",
            true,
            format!("{} (fallback, fixed size)", path.display()),
        ),
        None => check("xvfb", false, "not installed (optional fallback)".into()),
    }
    check(
        "server",
        xserver::choose(config.server).is_ok(),
        xserver::choose(config.server)
            .map(|(backend, _)| backend.as_str().to_string())
            .unwrap_or_else(|error| error),
    );
    for program in ["dbus-daemon", "xrandr", &config.session] {
        let found = util::find_program(program);
        check(
            program,
            found.is_some(),
            found
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "not found".into()),
        );
    }
    check(
        "audio",
        audio::programs().is_some(),
        if audio::programs().is_some() {
            "PipeWire, WirePlumber and pipewire-pulse found".into()
        } else {
            "PipeWire/WirePlumber/pipewire-pulse missing: desktops have no sound".into()
        },
    );
    let lockers = util::find_program("niructl").or_else(|| util::find_program("nirulock"));
    check(
        "lock",
        lockers.is_some() || !config.lock_on_detach,
        lockers
            .map(|path| format!("{} locks a detached desktop", path.display()))
            .unwrap_or_else(|| "no niructl/nirulock: a detached desktop is not locked".into()),
    );
    let (keyring, _) = hostbus::find_keyring();
    check(
        "keyring",
        keyring == hostbus::Keyring::Unlocked,
        format!("login keyring {}", keyring.as_str()),
    );
    let persistent = session::persistent();
    check(
        "linger",
        persistent,
        if persistent {
            "desktops outlive the SSH login".into()
        } else {
            "not lingering: a desktop stops with your last login (sudo loginctl enable-linger $USER)".into()
        },
    );
    match util::real_runtime_dir() {
        Ok(path) => check("runtime", true, path.display().to_string()),
        Err(error) => check("runtime", false, error),
    }
    if json {
        let list: Vec<serde_json::Value> = checks
            .iter()
            .map(
                |(name, ok, detail)| serde_json::json!({"check": name, "ok": ok, "detail": detail}),
            )
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&list).map_err(|error| error.to_string())?
        );
    } else {
        for (name, ok, detail) in &checks {
            println!("{} {name:<12} {detail}", if *ok { "ok  " } else { "warn" });
        }
    }
    Ok(())
}
