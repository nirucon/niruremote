# Security model

NIRUREMOTE is remote control. Treat it as an access service, not a convenience
feature. The default design keeps the network surface as small as possible.

## Trust boundaries

1. **Tailscale** decides which devices can reach each other and under which
   tailnet ACLs.
2. **SSH** authenticates the client and protects the control channel.
3. **The local user session** is the authority that starts x11vnc.
4. **The viewer** is the only process that receives screen content and sends
   input.

Since 0.2.0, `connect` gives x11vnc **no listening socket at all**. The
client runs the fixed command `ssh HOST niruremote stream`; the agent starts
`x11vnc -inetd` on a socketpair and relays it over that SSH channel. Nothing is
reachable from the LAN, the tailnet, or another local user on either machine.
On the client, the viewer connects through a Unix socket in a 0700 directory
that accepts exactly one connection from the same uid and is unlinked before
any desktop data flows.

`enable` (for manual Windows/macOS tunnels) is the only listener. It binds
`127.0.0.1` only (no IPv6, no `[::1]:5900`) and requires a random 8-character
VNC password generated per `enable`, handed to x11vnc in a 0600 `rm:` file and
shown once in the terminal. VNC authentication is weak (DES, 8 characters), so
`enable` is opt-in and documented as the weaker mode.

## Host keys

`ssh` runs with `StrictHostKeyChecking=yes` and `BatchMode=yes`, plus
`ClearAllForwardings=yes`, `ForwardAgent=no`, `ForwardX11=no`,
`ControlMaster=no`/`ControlPath=none` and `RemoteCommand=none`, so a user
`~/.ssh/config` cannot add listeners or keep a session alive after disconnect. A new or changed
host key fails closed. The UI must show `host-key-untrusted`; it must not offer a
one-click "accept anyway". The user verifies the fingerprint in a terminal.

## SSH keys

NIRUREMOTE never asks for or stores an SSH password. It relies on the user's
existing SSH agent/key configuration. A locked key or missing key is reported as
`ssh-denied`, with a terminal fallback.

## Agent privileges

The agent runs as the logged-in user. It does not use root, PolicyKit or a
setuid helper. `serve` (protocol v2) and, for 0.2 clients, x11vnc run as the
same user and use that user's Xauthority. Input is injected with XTEST into
that user's own display only.
The agent refuses to attach when it cannot prove the X display belongs to the
current user.

## Session privacy

- The lock screen is not bypassed. A remote viewer sees the lock screen if the
  session is locked.
- The agent never unlocks the session, logs keystrokes or stores screen
  content. Logs hold connection metadata and errors, never pixels, clipboard
  content, file names' contents or passwords.
- Clipboard: the host forwards a clipboard change only while the viewer has
  focus (a change while unfocused is sent at the next focus), and the viewer
  sends its own clipboard only when it gets focus. Content offered with a
  password manager hint (`x-kde-passwordManagerHint`, also `-secret`
  variants, as set by KeePassXC, Bitwarden and KDE Klipper aware apps) is
  never read or sent in either direction. `NIRUREMOTE_CLIPBOARD=off` turns
  sharing off on that end.
- Files: received files go only to `~/Downloads/niruremote/` (names are
  reduced to a safe base name, existing files are never overwritten, a
  partial file is removed on cancel or error) and the host gets a
  notification for each file.
- A desktop notification (notify-send/NIRUNOTIFY) announces session start and
  end; a NIRUBAR indicator is still planned.
- Verified natively on 0.2.0: connecting to a session locked by NIRULOCK shows
  the lock screen, pointer/key input reaches NIRULOCK, and the lock stays
  (same NIRULOCK process before and after).

## Own desktop

- `niruremote-desktop` runs as the SSH user and refuses root. Its X server is
  Xorg with the dummy driver (or Xvfb) run as that user: no device, no VT, no
  input device, no TCP or abstract socket; the cookie is written straight to
  a 0600 Xauthority file in a 0700 directory, never to argv.
- The desktop is reachable only through SSH and the user's own uid: its
  control socket checks the peer uid. It is listed in `niruremote host
  sessions`, and the host gets a notification at start, attach (with the
  client address) and stop.
- The login keyring is shared only while it is unlocked, through a bridge
  that forwards Secret Service calls and refuses every prompt. A locked
  keyring is never unlocked from a remote desktop.
- A detached desktop locks by default (`lock_on_detach`) and stops after
  `idle_timeout` (24 h). NIRUREMOTE never unlocks it.
- The lock is confirmed, not assumed: after a detach the supervisor checks on
  the desktop's X server that NIRULOCK published `_NIRU_LOCK_READY` with a
  live window and that the pointer and keyboard are both grabbed (a probe
  grab must fail). NIRULOCK 0.39.2 takes the grabs from a busy desktop (an
  open menu) by releasing held buttons, pressing Escape and unmapping popups;
  it never kills a program. If the lock is still not confirmed after 15 s the
  desktop is `unverified` and fails closed: the next attach shows only a
  password gate that `serve` draws itself. No frame of the desktop is
  captured and no input, clipboard, file or sound reaches it until the
  account password has been checked by PAM (`nirulock --check-password`,
  the nirulock service). Dead keys and Compose sequences are composed with
  the locale's compose table, so every password that can be typed in a
  normal X session passes. Five wrong passwords end the session; the
  supervisor then refuses for a minute. The password travels inside the SSH
  channel and over stdin and the 0600 control socket, never in argv or a
  log. A confirmed lock is checked again at attach: a lock screen that died
  while nobody watched counts as unverified.
- Nothing is left behind on stop: processes, sockets, the X lock and the
  runtime directory are removed. See [DESKTOP.md](DESKTOP.md).

## Enablement

- `connect` is temporary: `serve` (or x11vnc for 0.2 clients) lives inside
  the SSH channel and stops when the channel closes, the client is killed, or
  the path goes quiet for 30 s.
- `enable` is the explicit opt-in that leaves a password-protected loopback
  listener running.
- `disable` stops it and ends live sessions. Logout/reboot also stops it.
- The person at the machine gets a desktop notification when a session starts
  and ends, and `niruremote probe` shows live sessions.
- There is no default-on listener after installation.

## Saved connections and passwords

- `connections.toml` is 0600 and holds no secrets. Targets and options are
  validated (no option-looking hosts or users, no shell metacharacters).
- RDP and VNC passwords are stored only in the login keyring through the
  Secret Service, with the attributes `application=niruremote` and
  `connection=ID`. NIRUREMOTE never unlocks a keyring and never causes a
  prompt: a locked keyring is an error and the client asks for the password
  itself. The D-Bus client is a small built-in one using a plain session on
  the user's own bus.
- Passwords never appear in argv, the environment or logs: FreeRDP reads it on
  standard input (`/from-stdin`), TigerVNC from an obfuscated 0600 file in the
  runtime directory that is removed when the viewer has started or ended.
- `--password-stdin` is the only way to give a password on the command line.

## Restricted SSH key

`niruremote gate` is a forced command for a dedicated key:

```text
command="niruremote gate",restrict ssh-ed25519 AAAA... niruremote
```

It reads `SSH_ORIGINAL_COMMAND` and runs only `niruremote probe --json`,
`niruremote serve --stdio` or `niruremote stream`, matched word by word with
no shell, globbing or extra arguments. With `restrict` the key gets no PTY,
forwarding or agent.

## What is not exposed

- No Tailscale Funnel.
- No public HTTP, VNC or RDP port.
- No relay or rendezvous account.
- No remote package installation without a visible terminal and sudo prompt.
- No `curl | sh` bootstrap.

## Windows and macOS

For Windows, NIRUREMOTE checks port 3389 and starts FreeRDP. RDP security,
Network Level Authentication, account policy and firewall configuration remain
the responsibility of the Windows host. `/cert:tofu` is trust-on-first-use; a
managed environment should pin the certificate.

For macOS, NIRUREMOTE checks port 5900 and starts a VNC viewer. Screen Sharing
permissions and the macOS firewall remain the host's responsibility.

NIRUREMOTE does not enable, configure or weaken either service remotely.

## Threat notes

- **Stolen SSH key:** the attacker can start a session if the user is logged in
  to X11. This is the same blast radius as SSH access plus `DISPLAY`/Xauthority
  access. Use SSH key passphrases, an agent, and Tailscale ACLs.
- **Malicious tailnet member:** there is no VNC port to reach. They would need
  SSH access and a trusted host key.
- **Local multi-user host:** `connect` opens no port; another local user has
  nothing to connect to. The `enable` listener needs its password. (0.1.x used
  an unauthenticated `-nopw` loopback port that any local uid could use; see
  REVIEW-0.2 S1.)
- **Dropped network:** the agent ends a session 30 s after the viewer stops
  sending; x11vnc never outlives a dead path for long.
- **Compromised remote agent:** it can return false JSON, but it already runs
  as the user with access to the display. Do not execute probe output as
  commands.
- **Relay latency:** DERP-relayed Tailscale links are slower. This is a
  performance issue, not a confidentiality break; Tailscale transport is still
  encrypted.

## Reporting

Keep private hostnames, IPs, fingerprints and logs out of public issues. Use a
redacted `niruremote doctor` output when asking for help.
