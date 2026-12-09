use niruremote::agent;
use std::process::ExitCode;
use std::time::Duration;

fn main() -> ExitCode {
    std::panic::set_hook(Box::new(|info| {
        let message = if let Some(message) = info.payload().downcast_ref::<&str>() {
            *message
        } else if let Some(message) = info.payload().downcast_ref::<String>() {
            message.as_str()
        } else {
            ""
        };
        if message.contains("Broken pipe") || message.contains("os error 32") {
            std::process::exit(0);
        }
        eprintln!("niruremote: internal error: {info}");
        std::process::exit(101);
    }));
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("niruremote: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let command = std::env::args().nth(1);
    let Some(command) = command else {
        print_help();
        return Ok(());
    };
    let rest: Vec<String> = std::env::args().skip(2).collect();

    match command.as_str() {
        "probe" => {
            let local = agent::probe_with_monitors();
            agent::print_local(&local, has_flag(&rest, "--json"))
        }
        "status" => {
            let local = agent::probe_with_monitors();
            agent::print_local(&local, has_flag(&rest, "--json"))
        }
        "enable" => agent::enable(),
        "disable" => agent::disable(),
        "ensure" => agent::ensure(has_flag(&rest, "--json")),
        "stream" => agent::stream(),
        "gate" => niruremote::remote::gate(),
        "serve" => {
            if !has_flag(&rest, "--stdio") {
                return Err("serve needs --stdio (it is run by connect over SSH)".into());
            }
            niruremote::serve::serve_stdio()
        }
        "peers" => {
            let entries =
                niruremote::remote::peers(has_flag(&rest, "--refresh"), timeout_from(&rest, 3)?)?;
            if has_flag(&rest, "--json") {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&entries).map_err(|error| error.to_string())?
                );
            } else {
                niruremote::remote::print_peers(&entries);
            }
            Ok(())
        }
        "connections" => niruremote::connections::cli(&rest),
        "connect" => {
            let target = positional(&rest).ok_or_else(|| {
                "connect needs a machine name, IP or saved connection".to_string()
            })?;
            let kind = value_of(&rest, "--kind");
            if let Some(kind) = &kind
                && kind != "screen"
                && kind != "desktop"
            {
                return Err("--kind is screen or desktop".into());
            }
            let protocol = value_of(&rest, "--protocol");
            if let Some(protocol) = &protocol
                && !["nirux", "rdp", "vnc", "ssh"].contains(&protocol.as_str())
            {
                return Err("--protocol is nirux, rdp, vnc or ssh".into());
            }
            let audio = match value_of(&rest, "--audio").as_deref() {
                None => None,
                Some("on") => Some(true),
                Some("off") => Some(false),
                Some(_) => return Err("--audio is on or off".into()),
            };
            niruremote::remote::connect(&niruremote::remote::ConnectRequest {
                target,
                kind,
                monitor: value_of(&rest, "--monitor"),
                protocol,
                audio,
                view_only: has_flag(&rest, "--view-only"),
                print: has_flag(&rest, "--print"),
                timeout: timeout_from(&rest, 5)?,
            })
        }
        "sessions" => {
            if has_flag(&rest, "--watch") {
                return niruremote::remote::watch_sessions();
            }
            let sessions = niruremote::remote::client_sessions();
            if has_flag(&rest, "--json") {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&sessions).map_err(|error| error.to_string())?
                );
            } else {
                niruremote::remote::print_sessions(&sessions);
            }
            Ok(())
        }
        "disconnect" => {
            let which = positional(&rest).ok_or("disconnect needs a session id or all")?;
            let count = niruremote::remote::disconnect(&which)?;
            eprintln!("disconnected {count} session(s)");
            Ok(())
        }
        "host" => match rest.first().map(String::as_str) {
            Some("sessions") => {
                let sessions = niruremote::serve::host_sessions();
                if has_flag(&rest, "--json") {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&sessions)
                            .map_err(|error| error.to_string())?
                    );
                } else if sessions.is_empty() {
                    println!("No one is connected to this machine.");
                } else {
                    for session in &sessions {
                        println!(
                            "{:<24} {:<8} {:<4} from {} {}",
                            session.id,
                            session.kind,
                            session.protocol,
                            session.from,
                            session.client
                        );
                    }
                }
                Ok(())
            }
            Some("disconnect") => {
                let which = rest
                    .get(1)
                    .ok_or("host disconnect needs a session id or all")?;
                let count = niruremote::serve::host_disconnect(which)?;
                eprintln!("ended {count} session(s)");
                Ok(())
            }
            _ => Err("usage: niruremote host sessions [--json] | host disconnect ID|all".into()),
        },
        "send" => {
            let mut positionals = positionals(&rest);
            if positionals.len() < 2 {
                return Err("usage: niruremote send TARGET FILE...".into());
            }
            let target = positionals.remove(0);
            let files: Vec<std::path::PathBuf> = positionals
                .into_iter()
                .map(std::path::PathBuf::from)
                .collect();
            niruremote::remote::send(&target, &files, timeout_from(&rest, 5)?)
        }
        "setup" => agent::setup(has_flag(&rest, "--run")),
        "doctor" => agent::doctor(),
        "version" | "--version" | "-V" => {
            println!("niruremote {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        other => Err(format!(
            "unknown command: {other}\nRun `niruremote help` for usage."
        )),
    }
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|argument| argument == flag)
}

const VALUE_FLAGS: &[&str] = &["--timeout", "--kind", "--monitor", "--protocol", "--audio"];

fn positionals(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        if VALUE_FLAGS.contains(&argument.as_str()) {
            index += 2;
            continue;
        }
        if !argument.starts_with('-') || argument == "-" {
            out.push(argument.clone());
        }
        index += 1;
    }
    out
}

fn positional(args: &[String]) -> Option<String> {
    positionals(args).into_iter().next()
}

fn value_of(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|argument| argument == flag)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn timeout_from(args: &[String], default: u64) -> Result<Duration, String> {
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--timeout" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| "--timeout needs a number of seconds".to_string())?;
            let seconds: u64 = value
                .parse()
                .map_err(|_| format!("invalid timeout: {value}"))?;
            if !(1..=30).contains(&seconds) {
                return Err("timeout must be between 1 and 30 seconds".into());
            }
            return Ok(Duration::from_secs(seconds));
        }
        index += 1;
    }
    Ok(Duration::from_secs(default))
}

fn print_help() {
    println!(
        "niruremote {version}

Graphical remote desktop for the NIRUX suite over Tailscale and SSH.

USAGE:
    niruremote <COMMAND> [OPTIONS]

AGENT (run on the machine that is shared):
    probe [--json]              Inspect the local X11 session and x11vnc
    status [--json]             Alias for probe
    enable                      Password-protected loopback listener for manual
                                Windows/macOS tunnels (until disable/logout)
    disable                     Stop the listener and end every remote session
    stream                      Serve one session on stdin/stdout (used by connect)
    setup [--run]               Check/install x11vnc and a VNC viewer
    doctor                      Print diagnostics

CLIENT (run on the machine you sit at):
    peers [--json] [--refresh] [--timeout N]
                                List Tailscale machines and remote readiness
    connect <MACHINE> [--print] [--timeout N]
                                Connect to a Linux host over SSH + VNC,
                                a Windows host over RDP, or a macOS host over VNC

    version                     Print version
    help                        Print this help

EXAMPLES:
    niruremote setup --run
    niruremote probe --json
    niruremote peers --refresh
    niruremote connect desktop
    niruremote connect laptop --print

A Linux connection runs x11vnc in -inetd mode on the SSH channel itself: no
port is opened on the host, the tailnet or the LAN, and the session ends with
the channel. Screen locks are never bypassed.",
        version = env!("CARGO_PKG_VERSION")
    );
}
