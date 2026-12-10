# Own desktop: private headless NIRUX desktops

Back to the [README](../README.md).

A connection of kind **desktop** does not show the host's screen. It opens a
private NIRUX desktop (NIRUWM, NIRUBAR, the session helpers) that runs on its
own X server on the host, in the size of the viewer's window. Nobody sees it
on the host's monitors, it needs nobody to be logged in at the host, and it
keeps running when the connection ends, like a tmux session: the next
connection finds it again with its windows as they were.

The program is `niruremote-desktop`, a separate binary built from the
`desktop/` crate in this repository. NIRUREMOTE runs it on the host through the
same SSH command path as `niruremote serve`; it is not reachable in any other
way and listens on no port.

## Commands

```text
niruremote-desktop start [--size WxH] [--attach] [--pid PID] [--json]
niruremote-desktop attach [ID] [--size WxH] [--pid PID] [--json]
niruremote-desktop detach [ID] [--json]
niruremote-desktop resize [ID] WxH [--json]
niruremote-desktop stop ID|all [--json]
niruremote-desktop list [--json]
niruremote-desktop doctor [--json]
```

| Command | What it does |
|---|---|
| `start` | Starts a new desktop (at most `max_desktops`, default 1). With `--attach` it attaches at once, and when the limit is reached it attaches the newest existing desktop instead of failing. |
| `attach` | Marks the desktop in use by a process (`--pid`, default the calling process), resizes it to `--size`, notifies the host. When that process ends, the desktop detaches by itself (pidfd, no polling). `--pid 0` means no holder: detach explicitly. |
| `detach` | Marks it unused. It locks (NIRULOCK) when `lock_on_detach` is on and confirms the lock (`lock`: `pending`, then `locked` or `unverified`), and the idle timer starts. |
| `unlock` | The attach gate of an `unverified` desktop: reads the account password from standard input (never an argument) and checks it with `nirulock --check-password` (PAM). NIRUREMOTE calls it; five wrong passwords close the gate for a minute. |
| `resize` | Sets the screen size with RANDR (Xorg dummy only). Sizes are clamped to 320x200 to 7680x4320 and rounded to even numbers. |
| `stop` | Stops the desktop and waits until everything is gone. `all` stops every desktop of the user. |
| `list` | The user's desktops. |
| `doctor` | Checks the X server, D-Bus, xrandr, NIRUWM, audio, lock, keyring and linger. |

`ID` may be left out when the user has one desktop.

### JSON (contract with NIRUREMOTE)

`start`, `attach`, `detach` and `resize` print one desktop; `list` prints an
array of them. The contract fields are `id`, `size`, `started` and
`attached`; the others describe how to reach the desktop:

```json
{
  "id": "a369baf2",
  "size": "1920x1080",
  "started": "2026-12-09T09:39:27Z",
  "attached": true,
  "display": ":100",
  "xauthority": "/run/user/1000/niruremote-desktop/a369baf2/Xauthority",
  "backend": "xorg-dummy",
  "resizable": true,
  "locked_on_detach": true,
  "attached_since": "2026-12-09T09:41:26Z",
  "detached_since": null,
  "idle_stop_at": null,
  "holder_pid": 4242,
  "supervisor_pid": 4100,
  "runtime_dir": "/run/user/1000/niruremote-desktop/a369baf2/run",
  "audio": {
    "runtime_dir": "/run/user/1000/niruremote-desktop/a369baf2/run",
    "pipewire_remote": "/run/user/1000/niruremote-desktop/a369baf2/run/pipewire-0",
    "pulse_server": "unix:/run/user/1000/niruremote-desktop/a369baf2/run/pulse/native",
    "sink": "niruremote-desktop",
    "monitor": "niruremote-desktop.monitor"
  },
  "keyring": "unlocked",
  "persistent": true,
  "notes": []
}
```

- Capture and input: open `display` with `xauthority` (DAMAGE, MIT-SHM,
  XFIXES, XTEST and RANDR are available).
- Audio: connect a PipeWire client with `XDG_RUNTIME_DIR=audio.runtime_dir`
  (or `PIPEWIRE_REMOTE=audio.pipewire_remote`) and capture the sink
  `niruremote-desktop` with `stream.capture.sink = true`; a PulseAudio client
  uses `PULSE_SERVER=audio.pulse_server` and records
  `niruremote-desktop.monitor`. `audio` is `null` when the host has no
  PipeWire.
- `keyring`: `unlocked`, `locked` or `unavailable` (see below).
- `persistent`: false when the desktop stops with the user's last login
  (no lingering user).
- `notes`: human-readable limits to show the user (fixed size, no audio,
  keyring locked, not lingering).

Errors exit non-zero with one line on stderr.

## How it works

```text
niruremote serve (SSH, as the user)
   |
   +-- niruremote-desktop start --attach --size 1920x1080 --json
          |
          +-- supervisor (own session; systemd: own scope in the user manager)
                 +-- Xorg :100 (dummy driver, no devices)     or Xvfb
                 +-- dbus-daemon (private session bus)
                 |      +-- secrets-bridge (on demand) --> the user's unlocked login keyring
                 +-- pipewire + wireplumber + pipewire-pulse (private, one null sink)
                 +-- niruwm-session (NIRUWM, NIRUBAR, niru-sessiond, NIRUNOTIFY, ...)
```

- **One supervisor per desktop.** It is a child subreaper, so everything the
  desktop starts stays in its tree, and every process carries
  `NIRUREMOTE_DESKTOP=ID` in its environment, so even a process that leaves
  the tree is found. Its direct children have a parent-death signal: a
  supervisor killed with SIGKILL takes them along, and the next
  `niruremote-desktop` command removes what is left. When idle it sleeps in
  one `poll` without timeout (a detached desktop has its idle deadline as the
  only timeout); it wakes only for requests and to reap processes.
- **State** lives in `$XDG_RUNTIME_DIR/niruremote-desktop/ID/` (0700):
  `state.json`, the 0600 control socket (peer uid checked), the Xauthority
  file (the cookie never appears in argv), the X and D-Bus configuration and
  `run/`, the desktop's private runtime directory. Stop removes it all. The
  log of the last stopped desktop is kept in
  `~/.local/state/niruremote-desktop/last-desktop.log`.
- **Survives the SSH login.** On systemd hosts the supervisor runs in its own
  scope (`niruremote-desktop-ID.scope`) in the user manager; on Void it is in
  its own session. With a lingering user the desktop outlives every login. On
  a host without linger the user's runtime directory goes away with the last
  login; the supervisor watches its directory and then stops the desktop
  cleanly instead of leaving it behind.

### X server

The preferred server is the real Xorg binary (not the setuid wrapper) with the
**dummy** video driver, run as the user. It opens no device and no VT, reads
no input device (input comes only through XTEST from the viewer), listens on
no TCP or abstract socket (`-nolisten tcp -nolisten local`), and its RANDR
accepts any mode up to its 7680x4320 virtual screen, so the desktop follows
the viewer window. Xvfb has the same extensions but, in xorg-server 21.1, its
RANDR cannot change the screen size; it is used only when the dummy driver is
missing, at a fixed size (`resizable: false`, a note says so).

Install the dummy driver once per host:

| Distribution | Package |
|---|---|
| Debian, Ubuntu | `sudo apt-get install xserver-xorg-video-dummy` |
| Arch | `sudo pacman -S xf86-video-dummy` |
| Void | `sudo xbps-install xf86-video-dummy` |

### Kept apart from the real session

| Shared | Separate |
|---|---|
| Home, `~/.config` (NIRUWM, NIRUBAR and app settings), files | X display and Xauthority |
| The unlocked login keyring (through the bridge) | `XDG_RUNTIME_DIR` (every socket and lock of the session helpers) |
| The SSH agent (`gcr/ssh`, `openssh_agent`) | Session bus (notifications, tray, portals) |
| `systemctl --user` (the `systemd` link) | Audio server and its only output, the null sink |
| | NIRUWM state (`XDG_STATE_HOME=~/.local/state/niruremote-desktop`): saved session, logs, clipboard history |

The physical session's sound cards, default devices, volumes, notification
server, tray and saved NIRUWM session are never touched. NIRUWM's autostart
does not start a program that already runs for the user (in any session), so
the Nextcloud client or a mail bridge does not run twice.

With a NIRUWM whose `niruwm-session` knows private desktops (the release
after 0.43.0; branch `r3b-headless-session`), the session also knows it
runs in a private desktop (`NIRUREMOTE_DESKTOP`): it is not counted as a
login for the NIRUX rollback, it starts no Polkit agent (privilege prompts
stay with the physical session) and no touchpad gestures, skips the startup
display profile, battery limit and sound-card repair, and the session daemon
only locks before suspend. With an older `niruwm-session` the desktop still
works; the session then starts a Polkit agent that reports "an
authentication agent already exists", and NIRUREMOTE hands it the generation
NIRUX already marked good so the rollback count is not disturbed.

### Keyring: never a prompt

The private bus has its own service files, which take precedence over the
system's: `org.freedesktop.secrets` starts `niruremote-desktop
secrets-bridge`, and the keyring daemon and its prompters cannot start
there. The bridge looks for the user's login keyring on the systemd user bus
or on the bus of the graphical login (Void) without starting anything. When
the login keyring is unlocked it forwards Secret Service calls and signals,
and refuses every prompt. When it is locked or not running (nobody has
logged in since boot), the bridge does not take the name: applications see
no keyring and saved passwords are unavailable, and the desktop says so
(`keyring` and a note). Log in on the host once to unlock it.

### Lock and idle

- NIRULOCK works inside the desktop: NIRUIDLE locks it after the idle time of
  the user's NIRUX settings, and the lock before suspend locks it when the
  host suspends.
- `lock_on_detach` (default on) locks the desktop when the client leaves, so
  the next attach shows the lock screen and needs the account password.
- The lock is confirmed: the supervisor checks on the desktop's X server that
  the lock screen is ready (`_NIRU_LOCK_READY` names a live window) and holds
  the pointer and keyboard. `list --json` shows it as `lock`: `pending`
  while it is checked, `locked`, or `unverified`. An application with an
  open menu holds the grabs; NIRULOCK 0.39.2 breaks such grabs (releases
  buttons, presses Escape, unmaps popup menus). A grab it cannot break makes
  the desktop `unverified` after 15 s, and the desktop log says
  `LOCK NOT CONFIRMED`. Then nothing of the desktop is shown at the next
  attach: NIRUREMOTE shows a password gate first and starts the picture,
  input, clipboard, files and sound only after the account password was
  accepted (PAM, the same service as NIRULOCK). The gate reads the keys
  with the desktop's keymap and composes them like an X client: dead keys
  (`´ ` ^ ~ ¨` on the Swedish layout) combine with the next key and Compose
  sequences work, from the locale's compose table. The host gets a notification
  when a lock cannot be confirmed.
- A detached desktop stops after `idle_timeout` (default 24 h; `never` keeps
  it). An attached one never times out.

### Host notifications

The physical session gets a notification (NIRUNOTIFY) when a desktop is
started, attached (with the client's Tailscale address) and stopped. The
notification is sent only to a notification server that already runs; none is
started. `NIRUREMOTE_NOTIFY=off` turns them off.

## Configuration

`~/.config/niruremote/desktop.toml` (all keys optional):

```toml
max_desktops = 1           # desktops per user at the same time (1 to 16)
idle_timeout = "24h"       # stop a detached desktop after this; "never" keeps it
server = "auto"            # auto, xorg (dummy driver) or xvfb (fixed size)
size = "1920x1080"         # size when the client sends none
displays = "100-199"       # X display numbers to choose from
lock_on_detach = true      # lock with NIRULOCK when the client leaves
audio = true               # private PipeWire with a null sink
session = "niruwm-session" # the session program
```

## Security

- Runs only as the SSH user; refuses to run as root. The X server, bus and
  audio servers run as that user too.
- Reachable only through SSH: no TCP or abstract socket, the X socket is
  protected by a private cookie, the control socket is 0600 in a 0700
  directory and checks the peer uid.
- Listed in `niruremote host sessions`; the host is notified at start,
  attach and stop.
- The lock screen is respected: NIRUREMOTE never unlocks it. A detached
  desktop is locked by default.
- No secret in argv, logs or JSON: the X cookie is written to the 0600
  Xauthority file directly, and the keyring bridge never logs content.

## Measured (0.3.0, 2026-12-09)

| | othala (Debian 13) | void3 (Void) |
|---|---|---|
| `start` until the desktop answers | 0.21 to 0.26 s | 0.21 s |
| Stop, all processes and files gone | about 1 to 5 s | about 1 to 5 s |
| Supervisor wakeups, 10 idle seconds | 4 (reaping) | 14 (reaping) |

Memory of an idle desktop with the owner's full NIRUX autostart is in
[TESTING-STATUS.md](TESTING-STATUS.md).

## Testing

`desktop/tests/desktop-e2e.sh [BINARY] [DISPLAYS]` runs start, window manager
up, a test window, attach with a holder and a new size, automatic detach when
the holder ends, re-attach with the windows intact and another size, capture
(xwd), the desktop limit, stop cleanup (processes, runtime directory, X lock
and socket), the idle timeout, kill -9 of the supervisor, and the Xvfb
fallback. It uses only the display range it is given (default 630 to 659)
and turns host notifications off. `desktop/tests/fake-notifyd.py` is a
notification server for testing the host notifications on a private bus
(`NIRUREMOTE_DESKTOP_HOST_BUS`).
