# NIRUREMOTE

Graphical remote desktop between your own machines, over Tailscale and SSH, with no open port.

**Status: alpha** · Part of the [NIRUX](https://github.com/nirucon/nirux) suite · [MIT License](LICENSE)

## About

NIRUREMOTE lists every machine in your Tailscale tailnet, shows whether remote
desktop is actually installed and ready on it, and opens a real graphical
session in its own window. Between NIRUX machines it uses its own protocol
(**protocol v2**) carried **inside one SSH connection**: no port exists on the
host, the client, the LAN or the tailnet. Windows and GNOME/KDE Wayland hosts
open with RDP, macOS hosts with VNC, and any host can open a terminal with SSH.

Why it is built this way:

- **Tailscale is the network.** No relay, account, cloud inbox or public port.
- **SSH is the transport.** The client runs exactly
  `ssh HOST niruremote serve --stdio` (or `probe --json`), never a shell
  string; video, input, cursor, sound, clipboard and files are channels of
  that one connection.
- **No port at all.** Nothing listens anywhere, on either end.
- **Frugal.** A still screen costs nothing: the host captures only what X
  reports as changed (XDamage), so an idle session has no frames, no timers
  and close to zero wake-ups on both ends.
- **Truthful states.** "Online" is not "ready"; every peer gets a precise state
  and NIRUREMOTE says when the remote screen is locked.

Release 0.3.0 replaces x11vnc and the external VNC viewer between NIRUX
machines with protocol v2 and the native `niruremote-viewer`. A host that
still runs 0.2 is reached through the old x11vnc path automatically.

## Features

- **Native viewer** (`niruremote-viewer`): NIRUKIT look, scales to the window
  and HiDPI, full keyboard (shortcuts go to the host while it has focus), local
  cursor, a link-health overlay (round trip, frames per second, kbit/s, codec).
- **H.264 video** with VA-API on the GPU when there is one (Intel and AMD,
  probed at run time) and OpenH264 in software otherwise; regions that stop
  changing are sent again **losslessly**, so text is sharp once it stands
  still.
- **Adaptive** to the link: bitrate and frame rate follow the measured round
  trip and delivery rate, so input stays responsive on mobile broadband
  (tested at 600 ms round trip).
- **Monitor selection**: one monitor or all (`--monitor N|NAME|primary|all`).
- **Own desktops** (`--kind desktop`): a private NIRUX desktop on the host in
  the size of your window that keeps running when you leave, like tmux.
- **Sound** from the host's default output (PipeWire, Opus): on by default for
  own desktops, a toggle for screens.
- **Clipboard** both ways (text and images), only while the viewer has focus;
  content marked by password managers is never sent.
- **Files**: drop files on the viewer or run `niruremote send HOST FILE...`;
  they land in `~/Downloads/niruremote/` on the host with a notification.
- **Saved connections** (`connections.toml`) with passwords for RDP/VNC in the
  login keyring (Secret Service, never a prompt).
- The lock screen is respected: a locked host shows NIRULOCK in the stream and
  NIRUREMOTE never unlocks it. The host gets a notification when a session
  starts and ends.
- An own desktop locks when you leave it, and the lock is confirmed. If it
  cannot be (an application keeps a grab NIRULOCK cannot break), nothing of the
  desktop is shown at the next attach until your account password passes a
  gate (PAM).
- Hardened SSH (`BatchMode=yes`, `StrictHostKeyChecking=yes`, no forwarding or
  connection sharing from user config); everything runs as the logged-in user,
  never root. Threat model: [docs/SECURITY.md](docs/SECURITY.md).

| Role | Platform | Status in 0.3.0 |
|---|---|---|
| Host (share a screen, own desktops) | Debian / Ubuntu, Arch, Void (X11) | **supported** |
| Client | Debian / Ubuntu, Arch, Void | **supported** |
| Host | Windows with Remote Desktop | **supported** (RDP, FreeRDP) |
| Host | GNOME or KDE on Wayland with their built-in remote desktop | **supported** (RDP) |
| Host | macOS with Screen Sharing | **supported** (VNC, TigerVNC) |
| Host | NIRUREMOTE 0.2 | **supported** (x11vnc fallback) |
| Client | Windows / macOS | no NIRUREMOTE build |

## Requirements

- **Tailscale** on both ends. NIRUREMOTE only reads the local Tailscale daemon.
- **An OpenSSH server on every Linux host** and **key-based SSH login** from the
  client; password-only SSH shows `ssh-denied`.
- Host: an X11 session for kind `screen`, the Xorg dummy driver for own
  desktops, PipeWire (`pw-cat`) for sound, and `niruremote` in a
  non-interactive SSH `PATH` (`/usr/local/bin`, the default install, works).
- Client: `ssh`; FreeRDP for RDP hosts and a TigerVNC viewer for macOS and 0.2
  hosts.
- Optional on both: VA-API drivers (`intel-media-driver`/`iHD`, Mesa
  `radeonsi`) for H.264 on the GPU, and `libopus` for sound.
- x86_64 Linux with glibc 2.35 or newer (the release is built on Ubuntu
  22.04). libva and libopus are loaded at run time when present, so the
  programs start without them.

| Distribution | Own desktops | Sound | RDP client | VNC viewer |
|---|---|---|---|---|
| Debian / Ubuntu | `xserver-xorg-video-dummy` | `pipewire-bin`, `libopus0` | `freerdp3-x11` | `tigervnc-viewer` |
| Arch Linux | `xf86-video-dummy` | `pipewire`, `opus` | `freerdp` | `tigervnc` |
| Void Linux | `xf86-video-dummy` | `pipewire`, `opus` | `freerdp` | `tigervnc` |

`niruremote setup --run` installs whatever is missing with a visible sudo
prompt. Per-distribution commands, including SSH server and Tailscale, are in
[docs/INSTALL-DISTROS.md](docs/INSTALL-DISTROS.md); test status in
[docs/TESTING-STATUS.md](docs/TESTING-STATUS.md).

## Installation

### With NIRUX

```sh
nirux extras install niruremote
niruremote setup --run
nirux extras update            # later, for the extras you selected
```

In NIRUX, `nirux manual niruremote` opens the chapter in the NIRUX manual.

### Standalone

```sh
git clone https://github.com/nirucon/niruremote
cd niruremote
./install.sh              # verified release programs into /usr/local/bin (uses sudo or doas)
./install.sh --user       # into ~/.local/bin instead
./install.sh --prefix DIR # into DIR
./install.sh --build      # force a local cargo build
niruremote setup --run    # install the system parts with a visible sudo/doas prompt
```

The installer puts three programs in one directory: `niruremote`,
`niruremote-viewer` and `niruremote-desktop`, each checked against the
release's `SHA256SUMS`, plus `~/.local/bin` symlinks so NIRUX can detect them.
It never pipes `curl` into a shell, changes Tailscale ACLs, opens a firewall
port or installs anything silently. Install it on **every** machine.

## Usage

```sh
niruremote peers --refresh          # Tailscale machines + verified readiness
niruremote connect desktop          # the screen of the machine "desktop"
niruremote connect desktop --kind desktop   # an own desktop there
niruremote connect desktop --monitor 1      # only its second monitor
niruremote send desktop report.pdf  # into ~/Downloads/niruremote on desktop
```

`connect` checks the host over SSH (`niruremote probe --json`), then the viewer
window runs `ssh HOST niruremote serve --stdio` and shows the stream. Closing
the window ends the session. Details:
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

### Viewer keys

While the viewer has focus it grabs the keyboard, so shortcuts such as
Super+Enter or Alt+Tab act on the remote desktop. The viewer's own keys all
use **Ctrl+Alt+Shift**, which no NIRUX binding uses:

| Key | Action |
|---|---|
| Ctrl+Alt+Shift+Escape | Release the keyboard to the local desktop (press again to grab) |
| Ctrl+Alt+Shift+S | Link-health overlay: round trip, fps, kbit/s, codec |
| Ctrl+Alt+Shift+F | Full screen |
| Ctrl+Alt+Shift+A | Sound on or off |
| Ctrl+Alt+Shift+X | Cancel file transfers |
| Ctrl+Alt+Shift+Q | Disconnect |
| Super+Escape | Lock **this** machine (never sent to the host) |

Keys are sent as key positions (X keycodes): both machines should use the same
keyboard layout, which is the case across a NIRUX fleet.

### Commands

```text
niruremote peers [--json] [--refresh] [--timeout N]
niruremote connect TARGET [--kind screen|desktop] [--monitor N|NAME|all]
                   [--protocol nirux|rdp|vnc|ssh] [--audio on|off]
                   [--view-only] [--print] [--timeout N]
niruremote connections [--json]
niruremote connections add --name N --target HOST [--protocol P] [--kind K]
                   [--group G] [--option key=value]... [--password-stdin]
niruremote connections edit ID [...] [--password-stdin | --forget-password]
niruremote connections remove ID
niruremote sessions [--json] [--watch --json]
niruremote disconnect ID|all
niruremote send TARGET FILE...
niruremote host sessions [--json]       who is connected to this machine
niruremote host disconnect ID|all
niruremote setup [--run]                check/install the system parts
niruremote doctor                       local diagnostics (GPU codecs, sound, desktops)
niruremote probe [--json]               inspect the local agent
niruremote serve --stdio                serve one session (run by the viewer over SSH)
niruremote gate                         forced command for a dedicated SSH key
niruremote stream                       0.2 compatibility: x11vnc on stdin/stdout
niruremote enable | disable             0.2 manual-tunnel listener
niruremote version
```

`TARGET` is a Tailscale machine name or IP, or the id or name of a saved
connection. Without `--protocol` the protocol follows the machine: NIRUX for
Linux, RDP for Windows, VNC for macOS. `--print` shows the plan without
connecting. All `--json` output is one JSON document on stdout; errors exit
non-zero with one line on stderr. `sessions --watch --json` prints one JSON
line per change (at most one per second, nothing while nothing changes).

### Peer states

`peers --json` gives `[{"name","host","os","online","state","last_seen","kinds"}]`
(plus `ip`, `detail`, `version`, `checked_at`). `kinds` lists what you can open:
`screen`, `desktop`, `rdp`, `vnc`, `ssh`. A 0.3 host also reports `monitors` (how many)
and `monitor_names` (RandR names in `--monitor N` order, N counts from 0).

| State | Meaning |
|---|---|
| `ready` | NIRUREMOTE is installed and an X11 session is shared on request |
| `locked` | Ready, but the screen is locked (you will see NIRULOCK) |
| `no-session` | Nobody is logged in; an own desktop still works if `kinds` has `desktop` |
| `not-installed` | SSH works but `niruremote` was not found remotely |
| `update-needed` | The host runs a NIRUREMOTE that is too old |
| `ssh-denied` | SSH failed: host key not trusted, key refused or no route (see `detail`) |
| `offline` | Tailscale reports the peer offline |
| `unsupported-wayland` | The session is Wayland; use its built-in RDP with `--protocol rdp` |
| `rdp` / `vnc` | Windows / macOS host, opened with RDP / VNC |
| `unsupported` | A phone or other non-desktop peer |
| `unknown` | Online but not checked yet |

### Saved connections

`~/.config/niruremote/connections.toml` (0600) holds named targets for every
protocol:

```toml
[[connection]]
id = "work-pc"
name = "Work PC"
group = "Work"
target = "workpc.tailnet.ts.net"
protocol = "rdp"          # nirux | rdp | vnc | ssh
kind = "screen"           # screen | desktop (desktop only for nirux)
[connection.options]
user = "nicklas"
domain = "OFFICE"
```

Passwords for RDP and VNC are stored only in the login keyring through the
Secret Service (`niruremote connections add ... --password-stdin`). NIRUREMOTE
never unlocks the keyring and never causes a prompt: when it is locked the
client asks for the password itself. Passwords never appear in a command line:
FreeRDP reads it on standard input and TigerVNC from a 0600 file that is
removed again.

### Own desktop

A connection of kind `desktop` opens a private NIRUX desktop on the host
instead of its screen: NIRUWM on its own headless X server, in the size of
your viewer window (it follows when you resize), invisible on the host's
monitors and available when nobody is logged in there. It keeps running when
you disconnect and you get it back with its windows on the next connection,
like tmux. It locks when you leave (NIRULOCK) and stops after 24 idle hours.
Sound is on by default. Details: [docs/DESKTOP.md](docs/DESKTOP.md).

### Windows, macOS and Wayland hosts

Windows (Remote Desktop), GNOME/KDE on Wayland (their built-in remote desktop)
and macOS (Screen Sharing) are reached with RDP and VNC when those services are
enabled; NIRUREMOTE never configures them. Setup:
[docs/WINDOWS-MACOS.md](docs/WINDOWS-MACOS.md).

## Configuration

What matters is SSH: set up key-based login from the client to every Linux
host, against the Tailscale DNS name that `niruremote peers` shows, and verify
the host key once in a terminal:

```sh
ssh-copy-id user@desktop.tailnet.ts.net
ssh user@desktop.tailnet.ts.net niruremote probe --json
```

A passphrase-protected key must be loaded in an agent; NIRUREMOTE finds a
working one itself. To give NIRUREMOTE a key that can do nothing else, add it
on the host with a forced command:

```text
command="niruremote gate",restrict ssh-ed25519 AAAA... niruremote
```

`niruremote gate` runs only `probe --json`, `serve --stdio` and `stream`. The
full guide is in [docs/SSH.md](docs/SSH.md).

## Files and paths

| Path | Purpose |
|---|---|
| `/usr/local/bin/niruremote`, `niruremote-viewer`, `niruremote-desktop` | Programs (default install) |
| `~/.local/bin/niruremote*` | Symlinks for NIRUX, or the programs with `--user` |
| `~/.config/niruremote/connections.toml` | Saved connections (0600) |
| `~/.config/niruremote/desktop.toml` | Own desktop settings (optional) |
| `${XDG_CACHE_HOME:-~/.cache}/niruremote/peers.json` | Peer cache |
| `${XDG_STATE_HOME:-~/.local/state}/niruremote/` | State and log |
| `$XDG_RUNTIME_DIR/niruremote/` | Session records (`session-PID.json` host, `client-PID.json` viewer) |
| `~/Downloads/niruremote/` | Files received on a host |

Directories are `0700`, files `0600`.

## Troubleshooting

```sh
niruremote doctor
niruremote probe --json
niruremote peers --refresh --timeout 5
niruremote connect HOST --print
```

- **`no-session`**: nobody is logged in to an X11 desktop on the host. Log in
  there, or use `--kind desktop`.
- **`ssh-denied`**: see `detail`. For an untrusted host key run `ssh HOST` once
  in a terminal and verify the fingerprint; NIRUREMOTE never accepts a new key
  automatically. Otherwise unlock the SSH key or add it on the host.
- **`not-installed`**: install NIRUREMOTE in `/usr/local/bin` on the host.
- **Locked screen**: you see NIRULOCK; type the account password in the viewer.
- **"This desktop could not be locked when it was left"**: the own desktop's
  lock was not confirmed. Type the account password and press Enter; the
  desktop appears after PAM accepts it. The desktop log says why
  (`LOCK NOT CONFIRMED`).
- **Choppy or blurry picture**: open the overlay (Ctrl+Alt+Shift+S). A thin or
  slow link lowers frame rate and quality first; text sharpens when it stops
  moving. `niruremote doctor` shows whether the GPU codec is used.
- **No sound**: install `pw-cat` and `libopus` on the host (`niruremote setup`),
  and press Ctrl+Alt+Shift+A for screens.
- **Black screen**: the host display may be off or the session on another VT.

## Uninstall

With NIRUX: `nirux extras uninstall niruremote` runs the uninstaller below from
the pinned release (add `--purge` to pass it on).

```sh
./uninstall.sh            # stop own desktops, remove the three programs and symlinks
./uninstall.sh --user     # remove them from ~/.local/bin
./uninstall.sh --purge    # also remove the state and cache directories
```

## Building from source

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --locked --workspace
./tests/smoke-local.sh    # 0.2 path with fake x11vnc, SSH and viewer
./tests/e2e-ssh.sh        # protocol v2 over a real SSH in a private namespace
./tests/e2e-ssh.sh --delay 300 --rate 1500   # with 600 ms round trip, 1.5 Mbit/s
./tests/e2e-desktop.sh    # own desktop: sound, resize, detach, re-attach
```

The end-to-end tests run a private sshd, Xvfb displays (:600, :601) and a
`tc netem` qdisc inside a user and network namespace (`unshare`), so they
touch no real interface, display or SSH setup, and print CPU, wake-ups,
kbit/s and latency. `rust-version` is 1.89 (OpenH264 0.9 needs it; Debian 13 ships 1.85, so build with rustup or use the release programs). Environment overrides for tests
and debugging:

```text
NIRUREMOTE_STATE_DIR      state directory
NIRUREMOTE_CACHE_DIR      peer cache directory
NIRUREMOTE_RUNTIME_DIR    runtime directory (session records)
NIRUREMOTE_DISPLAY        force an X11 display on the host
NIRUREMOTE_XAUTHORITY     force an Xauthority file
NIRUREMOTE_SSH            force the ssh binary
NIRUREMOTE_TAILSCALE      force the tailscale binary
NIRUREMOTE_ENCODER=software / NIRUREMOTE_DECODER=software   never use VA-API
NIRUREMOTE_VAAPI_DEVICE   VA-API render node (name or path)
NIRUREMOTE_MAX_KBPS       upper bound for the video bitrate
NIRUREMOTE_CLIPBOARD=off  no clipboard sharing
NIRUREMOTE_IDLE_SECS      dead-path watchdog, 2-600 s (default 30)
NIRUREMOTE_NOTIFY=off     no desktop notifications on the host
NIRUREMOTE_TRACE=1        viewer: print capture-to-screen latency per frame
NIRUREMOTE_TRACE_FILE     host: append rate-control statistics to this file
NIRUREMOTE_AUDIO_OUT      viewer: write received sound to a file (tests)
NIRUREMOTE_DESKTOP_BIN    force the niruremote-desktop binary
```

More: [specification](SPECIFICATION.md), [security policy](SECURITY.md),
[release checklist](docs/RELEASE.md), [acceptance](docs/ACCEPTANCE.md),
[changelog](CHANGELOG.md).

## Status, disclaimer and how it's made

**Status: alpha.** Protocol v2 sessions are tested between real Debian and Void machines over Tailscale and in private test sessions; Windows, macOS and Wayland hosts are documented but not yet tested against real machines.

NIRUX and every niru* project are made by me, Nicklas Rudolfsson
([@nirucon](https://github.com/nirucon)), for me. They are tailored to my own
needs, preferences and workflows, on my own machines. If they fit yours too,
that's a nice bonus.

- **Free and open source.** Anyone is free to use, study, change and share
  it under the [MIT License](LICENSE).
- **No guarantees.** There is no warranty of any kind. Use it at your own
  risk, read what you install and keep backups of anything that matters.
- **How it's made.** Some of these projects I built from scratch by hand. In
  more recent releases I have used Claude, Anthropic's AI, to do much of the
  heavy lifting under my direction: I decide what to build and how it should
  behave, and I test it on my own machines. It saves me a lot of time, and
  the result is quite OK.
- **Alpha, beta, dev, and maybe forever.** Most things here are alpha, beta
  or dev, and may stay that way. Maybe one day there will be a real stable
  release, but given how fast development moves, and how I am as a person,
  maybe never :)

| Label | Meaning |
|---|---|
| dev | Under active construction; may not build, install or work yet. |
| alpha | Works on my machines, but incomplete or rough; expect breaking changes. |
| beta | In daily use on my machines and mostly complete; rough edges remain. |

## License

MIT License, see [LICENSE](LICENSE). Copyright (c) 2026 Nicklas Rudolfsson.
