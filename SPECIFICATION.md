# NIRUREMOTE specification

This document is the behavior contract for 0.3.x (sections 1 to 11 describe
the 0.2 paths that stay as the fallback; 12 to 14 are new in 0.3.0). UI labels and exact CLI
arguments may evolve, but the safety and truthfulness rules must not.

## 1. Scope

Deliver:

1. Tailscale peer discovery on the client, including offline peers and OS.
2. A read-only remote capability probe that distinguishes installed, inactive,
   ready, missing backend, no X11 session, Wayland, SSH failure and unknown.
3. A Linux/X11 host agent that serves x11vnc over the SSH channel itself
   (`stream`, no listening port) and stops cleanly.
4. An SSH-carried graphical connection from the client.
5. Client-only RDP/VNC paths for Windows and macOS targets.
6. Temporary `connect`, plus an explicit password-protected `enable` listener
   for manual Windows/macOS tunnels, and `disable`.
7. Machine-readable JSON for NIRULAUNCHER and future NIRUBAR integration.
8. A peer cache with timestamps and bounded parallel refresh.
9. Install, diagnostics, documentation and local smoke tests.

Added in 0.3.x: protocol v2 with the native viewer (section 13), own
desktops (section 12), monitor selection, sound, clipboard and file
transfer, saved connections and the client CLI contract (section 14).

Not in 0.3.x:

- Wayland host capture (Wayland hosts are reached with their built-in RDP).
- Printer/USB redirection.
- Remote installation on Windows or macOS.
- A persistent user service across reboot/logout.
- Public exposure, Tailscale Funnel, or any relay.
- Automatic host-key acceptance.

## 2. Peer discovery

`tailscale status --json` is the only discovery source. The client must:

- include offline peers, with `online=false` and last-seen information;
- expose hostname, DNS name, IPv4 Tailscale address, OS, user and tags;
- exclude the local machine from the normal peer list, but allow `connect` to
  resolve the local machine by short name, DNS name or IP;
- tolerate missing fields and unexpected OS values;
- bound the command with a timeout and an output cap.

Being online is never sufficient evidence that remote desktop is ready.

## 3. Remote probe

The client runs, over SSH:

```text
ssh [bounded options] HOST niruremote probe --json
```

Requirements:

- `BatchMode=yes`, `ConnectTimeout`, server-alive bounds, output cap.
- `StrictHostKeyChecking=yes`. No `StrictHostKeyChecking=no`, no automatic
  `known_hosts` modification.
- The host name is validated and passed as one argv element. No shell string.
- The remote command is fixed. Probe output is parsed as data, never executed.
- A schema version mismatch is an explicit `protocol-error`, not a guess.

The probe response contains:

```json
{
  "schema": 1,
  "agent_version": "0.1.6",
  "hostname": "desktop",
  "user": "niru",
  "os": "linux",
  "session": {
    "type": "x11",
    "display": ":0",
    "active": true,
    "source": "logind",
    "auth_file": "/home/niru/.Xauthority"
  },
  "backend": {
    "name": "x11vnc",
    "installed": true,
    "path": "/usr/bin/x11vnc",
    "version": "x11vnc: 0.9.16",
    "install_hint": "sudo apt-get install -y x11vnc tigervnc-viewer"
  },
  "state": "inactive",
  "running": false,
  "enabled": false,
  "port": null,
  "pid": null,
  "since": null,
  "mode": "loopback",
  "owner": null,
  "last_error": null,
  "supported_modes": ["ssh-tunnel"]
}
```

## 4. Local state vocabulary

| State | Contract |
|---|---|
| `ready` | the `enable` listener is running and its loopback port is open |
| `starting` | a PID exists but the port is not open yet |
| `inactive` | X11 session and backend exist; no `enable` listener (connect still works) |
| `backend-missing` | X11 session exists, x11vnc is absent |
| `no-session` | no active X11 session for this user |
| `unsupported-wayland` | a Wayland session was found |
| `error` | unexpected failure; `last_error` explains |

`enabled` means a runtime state record exists. `running` means the loopback port
is actually open (read from `/proc/net/tcp`; the probe never connects to it).
`supported_modes` contains `ssh-stdio` when `connect` can be served.
`locker` names a running screen locker; `sessions` counts live `stream`s. An offline/stale PID must be cleaned up, not displayed as
ready.

## 5. Session discovery

Order:

1. An explicit `NIRUREMOTE_DISPLAY` or `DISPLAY` with an existing X socket.
2. `loginctl` sessions for this UID with an X11 display.
3. `who` entries for this user with `:N`.
4. A `/proc` scan for an X server owned by this user.

The agent must never attach to another user's display or to a login greeter.
The Xauthority candidates are `NIRUREMOTE_XAUTHORITY`, `XAUTHORITY`,
`~/.Xauthority`, and common display-manager paths under `/run/user/UID/`.

## 6. Host agent lifecycle

### `stream` (the `connect` path, 0.2.0+)

- Run by the client as the fixed remote command `niruremote stream`.
- Refuses without an X11 session or x11vnc (message on stderr, exit 1).
- Starts `x11vnc -inetd` on one end of a socketpair: **no TCP or Unix
  listener exists**. `-rfbport 0 -noipv6 -nocmds -noremote -norc -ping 5`.
- Relays bytes between its stdin/stdout (the SSH channel) and x11vnc.
- Ends the session, stops x11vnc and removes its record when: the viewer side
  reaches EOF, x11vnc exits, SIGINT/SIGTERM/SIGHUP arrive, or no byte has come
  from the viewer for 30 s (x11vnc pings every 5 s, so a live viewer always
  answers; this catches a silently dropped network path).
- x11vnc has `PR_SET_PDEATHSIG`, so killing the agent kills it too.
- Records itself in `$XDG_RUNTIME_DIR/niruremote/session-PID.json` and sends a
  desktop notification at start and end (best effort).

### `enable`

- Acquires the state lock; refuses without an X11 session or x11vnc.
- Chooses a free loopback port, generates an 8-character random VNC password,
  writes it to a 0600 file and passes `-passwdfile rm:FILE` (x11vnc reads and
  deletes it). The password is printed once to the terminal; never in argv,
  JSON or logs.
- x11vnc: `-localhost -rfbport PORT -rfbportv6 -1 -noipv6 -forever
  -nevershared -dontdisconnect`. Only `127.0.0.1:PORT` listens.
- Writes runtime state (`owner=enable`). Does not survive logout/reboot.

### `disable`

- Acquires the state lock, stops the `enable` listener (SIGTERM, then SIGKILL)
  and ends every live `stream` session.
- Never removes the log or peer cache.

### `ensure`

- Kept only to answer 0.1.x clients: returns `state: upgrade-required` and
  exits 1. 0.2.0 never starts an unauthenticated listener.

## 7. Connection flow (Linux/X11, 0.2 hosts)

Since 0.3.0 this path is used only when the probe shows a host without
protocol v2 (`supported_modes` lacks `v2`); see section 13.

1. Resolve the peer by Tailscale host, short name, DNS name or IP.
2. Probe the remote agent. Refuse with a specific error for `backend-missing`,
   `no-session`, `unsupported-wayland`, `host-key-untrusted`, `ssh-denied`,
   `not-installed`, and for agents older than 0.2.0 (`update-needed`).
3. If the probe reports a screen locker, say so: the viewer will show the lock
   screen and only the account password unlocks it.
4. Bind a private endpoint for the viewer: a Unix socket
   `$XDG_RUNTIME_DIR/niruremote/view-PID.sock` (0600 in a 0700 directory) for
   TigerVNC, or a loopback TCP port for Remmina/old viewers. It accepts exactly
   one connection, verifies the peer uid (`SO_PEERCRED` or `/proc/net/tcp`),
   then closes and unlinks the listener.
5. Start `ssh … -- HOST niruremote stream` with that connection as its stdin
   and stdout. `connect` itself copies no bytes.
6. Wait (blocking, no polling) for the viewer to exit, the SSH child to exit,
   or SIGINT/SIGTERM/SIGHUP; then stop the other side. PDEATHSIG covers SIGKILL
   of `connect`; SSH keepalives (5 s × 3) end a dead path on the client side.
7. No orphan ssh, x11vnc or viewer process may remain.

If the peer is the local machine, run `niruremote stream` locally instead of
SSH.

## 8. Windows and macOS

Windows:

- Check TCP 3389 over Tailscale (2-second bound).
- `client-ready` only if the port is reachable and a local RDP client exists.
- Spawn FreeRDP with `/v:HOST /dynamic-resolution +clipboard /cert:tofu`, or
  Remmina with `rdp://HOST`.
- Never modify Windows settings or firewall rules.

macOS:

- Check TCP 5900.
- `client-ready` only if the port is reachable and a local VNC viewer exists.
- Spawn TigerVNC against `HOST::5900` or Remmina with `vnc://HOST:5900`.
- Never enable Screen Sharing remotely.

## 9. Cache and refresh

- Cache path: `$XDG_CACHE_HOME/niruremote/peers.json` (0600).
- Every cached entry has `checked_at`.
- Normal `peers` reads the cache and current Tailscale state. It does not run
  SSH probes.
- `peers --refresh` probes online Linux/Windows/macOS peers in parallel, writes
  the cache atomically, and returns the merged result.
- Offline peers are never probed. Their last-known state remains visible with
  an `offline` override and age.
- A failed probe is cached as its explicit failure state, not as "unknown
  success". A later `--refresh` replaces it.

## 10. Security requirements

- x11vnc runs as the session user and never as root. For `connect` it has no
  listening socket at all (`-inetd` over the authenticated SSH channel); the
  `enable` listener binds `127.0.0.1` only and requires a per-enable password.
- SSH host keys fail closed.
- No public listener, no Funnel, no ACL changes, no firewall changes.
- No secret in argv, logs or JSON. The `enable` password reaches x11vnc via a
  0600 `rm:` file and is printed only to the terminal that ran `enable`.
- SSH runs with `ClearAllForwardings`, `ForwardAgent=no`, `ForwardX11=no`,
  `ControlPath=none`, `RemoteCommand=none` so user configuration cannot add
  listeners or keep a session alive.
- Text from the tailnet or a remote agent is stripped of control characters
  before it is printed.
- The lock screen is never bypassed or unlocked; viewer input reaches the
  locker like local input.
- The local user must be able to see that a remote session is possible
  (`enabled`) and active (`ready`). A NIRUBAR indicator is planned.
- `setup --run` is explicit and visible. No `curl | sh` bootstrap.

## 11. Acceptance for 0.2.0

- Unit tests for Tailscale parsing, RFC3339 parsing, host validation and
  distribution hints.
- Local smoke test with fake x11vnc/SSH/viewer covering enable (password file),
  probe, ensure refusal, connect, idle watchdog, kill -9 and disable.
- On bare metal, two NIRUX/X11 machines:
  - `probe` finds `:0` and the right Xauthority;
  - `connect` creates no listener on either end; `enable` listens only on
    `127.0.0.1` and refuses unauthenticated viewers;
  - `connect` shows the real desktop;
  - closing the viewer, Ctrl+C, kill -9 of the client or a dropped path
    leaves no x11vnc/ssh process;
  - a locked screen stays locked;
  - `disable` stops the listener;
  - an untrusted host key fails closed;
  - an offline peer shows `offline`;
  - Windows RDP and macOS VNC show `client-ready` only when reachable.

## 12. Own desktop (0.3.0)

`niruremote-desktop` (crate `desktop/`) runs private headless desktops on the
host; NIRUREMOTE calls it through the SSH command path of `niruremote serve`.
The full description is [docs/DESKTOP.md](docs/DESKTOP.md). Requirements:

- Commands `start|attach|detach|resize|stop|list|doctor`, `--json` prints one
  document; errors exit non-zero with one line on stderr. `list --json` is an
  array of `{"id","size","started","attached", ...}` with `display`,
  `xauthority`, `backend`, `resizable`, `audio` (sink `niruremote-desktop`,
  PulseAudio monitor `niruremote-desktop.monitor`), `keyring`, `persistent`
  and `notes`.
- At most `max_desktops` (default 1) per user. `start --attach` attaches the
  newest one at the limit.
- Runs as the SSH user, never root. No TCP or abstract X socket; the X cookie
  is written to a 0600 file, never to argv. The control socket is 0600 in a
  0700 directory under `$XDG_RUNTIME_DIR/niruremote-desktop/` and checks the
  peer uid.
- X server: Xorg with the dummy driver (RANDR resize to the viewer size,
  320x200 to 7680x4320, even sizes); Xvfb at a fixed size as fallback.
- Separate display, runtime directory, session bus, audio server (null sink,
  no devices) and NIRUWM state from the physical session. The login keyring
  is shared only when unlocked, through a bridge that refuses prompts; when it
  is locked or absent no keyring is offered and the desktop says so.
- `attach` records a holder process (pidfd); its end detaches. Detach locks
  when `lock_on_detach` is on and confirms it on the desktop's X server
  (`_NIRU_LOCK_READY` names a viewable window, and probe grabs of pointer and
  keyboard fail with AlreadyGrabbed) within 15 s; the record's `lock` is
  `pending`, `locked` or `unverified`. An `unverified` desktop fails closed:
  `serve` sends no frame of it and injects nothing until `niruremote-desktop
  unlock` (password on stdin, checked by `nirulock --check-password`) has
  succeeded; until then it encodes a gate picture of its own and reads key
  presses as the password (desktop keymap: Shift, AltGr, Caps Lock; no dead
  keys). Clipboard, files and sound start after the gate. A detached desktop stops after `idle_timeout`
  (default 24 h). The supervisor sleeps without timeout otherwise.
- Stop leaves no process, socket, X lock or directory. Every process carries
  `NIRUREMOTE_DESKTOP=ID`; the supervisor is a subreaper and its children have
  a parent-death signal, so a killed supervisor is cleaned up by the next
  command. A removed runtime directory (logout without linger) stops the
  desktop.
- The host is notified at start, attach and stop.

## 13. Protocol v2 (0.3.0)

### Transport

The viewer starts exactly `ssh [hardened options] -- HOST niruremote serve
--stdio` (keepalive 5 s x 3). The host side's standard input and output are
the link; its standard error goes to the SSH channel's stderr and is shown as
the error text. `serve` refuses to run without `--stdio`. Nothing listens.

### Version negotiation

- Client to host: `"NRP\x02"` + min version (u16 LE) + max version (u16 LE).
- Host to client: `"NRP\x02"` + chosen version (u16 LE), 0 when there is no
  common version (then the host closes).
- The client skips up to 64 KiB of noise (for example a login banner) before
  the host's magic.
- Version 2 is the only one so far. A 0.2 host has no `serve`; the client
  never sends the preamble to it because the probe (`supported_modes` without
  `v2`) already chose the x11vnc path.

### Framing

Every message is `channel:u8 kind:u8 length:u32 LE payload` with at most
32 MiB of payload. Control messages are JSON; hot paths are binary (little
endian).

| Channel | Number | Content | Send priority |
|---|---|---|---|
| control | 0 | hello, welcome, status, settings, error, bye, ping/pong, resize, focus, key request | 0 (first) |
| video | 1 | config, H.264 frame, lossless refine, ack | 3 |
| input | 2 | key (X keycode), button, motion, release-all | 0 |
| cursor | 3 | shape (ARGB), position | 0 |
| audio | 4 | config, Opus packet | 1 |
| clipboard | 5 | offer, data (text or PNG) | 2 |
| files | 6 | offer, chunk, progress, result, cancel | 4 (last) |
| stats | 7 | host statistics once per second while active | 2 |

One writer thread per side sends the most urgent queued frame first, so input
and cursor never wait behind video or files.

### Session start

1. Client: `hello` {client_version, kind (`screen`, `desktop` or `files`),
   monitor, codecs, size (window size in pixels), audio, client_name}.
2. Host: opens the target (the logged-in X11 session, or for `desktop` an own
   desktop through `niruremote-desktop start --attach`), then `welcome`
   {host_version, hostname, kind, width, height, monitors, codec, encoder,
   audio, locker, session_id, resizable} and a video `config`.
3. A `hello` of kind `files` gets no video: it is the channel used by
   `niruremote send`.

### Video

- Capture: XDamage (ReportLevel NonEmpty) tells which regions changed; the
  host copies only those with MIT-SHM. No damage means no capture, no encode
  and no wake-up.
- Every frame carries {id, flags (key), captured_ms, dirty rectangles, H.264
  access unit}. The encoder is VA-API (first render node with H.264 encode)
  or OpenH264; the decoder likewise, falling back to software for the rest of
  the session on a decode error (the viewer then asks for a key frame).
- Refinement: the screen is a grid of 64x64 tiles. A tile that has not
  changed for 350 ms after a lossy frame is sent again losslessly (left delta
  filter, zstd) and the viewer overwrites those pixels exactly.
- 4:4:4: no fleet GPU encodes H.264 4:4:4 (libva has no such profile), so the
  lossless refinement provides exact colour on still content instead.
- The viewer acknowledges every frame and refine id with the bytes and the
  time it waited in the viewer (`hold_us`).

### Rate control

The host keeps the bytes in flight within about one bandwidth-delay product
(`base_rtt * target * 1.2 + 1.5 frames`). Base RTT is the smallest frame
round trip of the last 10 s (minus viewer hold time). When round trips grow
by more than `0.15 * base + 30 ms` plus the frame's serialization time, the
target drops to 85 % (and to 90 % of the measured delivery rate when the
window was full). When there is demand and no queueing it grows by 5 % +
10 kbit/s at most once per `max(base RTT, 250 ms)`. Frame rate follows the
target (about 40 kbit per frame, more frames when they are small), 4 to 30
fps. Frames that cannot be sent are not queued: damage accumulates and the
next frame carries the newest picture.

### Input, cursor, lock

- Input is injected with XTEST as X keycodes and buttons; keys the session
  pressed are released when it ends. `--view-only` sends none.
- The cursor is not in the video: the host sends its shape (XFixes) and
  position (XInput2 raw motion, then QueryPointer); the viewer draws it.
- A locked screen stays locked: the stream shows NIRULOCK and only the account
  password typed in the viewer unlocks it. `status` messages tell the viewer
  when the lock state changes.

### Sound, clipboard, files

- Sound: `pw-cat --record` of the default sink's monitor (an own desktop's
  private PipeWire for `desktop`), Opus 96 kbit/s in 20 ms packets, silence
  skipped; played with `pw-cat --playback`, at most 250 ms buffered.
- Clipboard: a host change is offered only while the viewer has focus (or on
  the next focus); the viewer sends its clipboard on focus and, while focused,
  whenever this machine's CLIPBOARD gets a new owner (XFixes). Text and PNG, up
  to 16 MiB. Content whose targets include `x-kde-passwordManagerHint` (or
  the other password manager hints) is never sent in either direction.
- Files: `offer` {id, name, size}, 64 KiB chunks within a 512 KiB window,
  `progress` and `result`. The host writes `NAME.part` in
  `~/Downloads/niruremote/` (or `XDG_DOWNLOAD_DIR/niruremote`), checks free
  space, never overwrites (`NAME (2)`), renames when complete and notifies.
  Cancel removes the partial file.

### End of session

The session ends on `bye`, when the viewer closes, on SIGTERM
(`host disconnect`), when the link fails, or after `NIRUREMOTE_IDLE_SECS`
(default 30 s) without any byte from the viewer (it pings every 10 s). The
host then releases input, stops sound and clipboard, detaches an own desktop,
removes its session record and notifies.

## 14. Client CLI contract (0.3.0)

All `--json` output is one JSON document on stdout; errors exit non-zero with
one line on stderr.

- `peers [--refresh] --json`: `[{"name","host","os","online","state",
  "last_seen","kinds"}]` plus `ip`, `detail`, `version`, `checked_at`, and for a
  0.3 host with an X11 screen `monitors` (count) and `monitor_names` (RandR
  names in `--monitor N` order, N from 0), taken from `probe --json`.
  `state` is one of `ready`, `locked`, `no-session`, `not-installed`,
  `update-needed`, `ssh-denied`, `offline`, `unsupported-wayland`, `rdp`,
  `vnc`, and also `unsupported` (phones) and `unknown` (online, not checked
  yet). Peers never checked or back online are probed even without
  `--refresh`.
- `connections --json`: `[{"id","name","group","target","protocol","kind",
  "options"}]` from `~/.config/niruremote/connections.toml` (0600);
  `connections add|edit|remove` for scripts.
- `connect TARGET [--kind screen|desktop] [--monitor N|all]
  [--protocol nirux|rdp|vnc|ssh]` starts a session window. For NIRUX the
  process becomes the viewer (`niruremote-viewer`, class `niruremote-viewer`,
  title `NAME (kind)`).
- `sessions --json`: `[{"id","target","kind","protocol","started","stats":
  {"rtt_ms","fps","kbps","codec","loss"}}]` (plus `pid`, `name`).
  `sessions --watch --json` prints one line per change, at most one per
  second, nothing while nothing changes (inotify on the runtime directory and
  pidfds of the viewers, no polling).
- `disconnect ID|all`.
- `host sessions --json`: sessions served by this machine
  `[{"id","pid","from","client","kind","protocol","started","monitor",
  "desktop","size","attached"}]`, including own desktops that are detached
  (`pid` 0, `attached` false).
- `host disconnect ID|all` ends client connections (own desktops keep running).
