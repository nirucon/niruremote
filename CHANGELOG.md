# Changelog

## 0.4.0 (2026-12-12)

Nirufont via NIRUKIT 0.11.0; old fonts remain the fallback. The text is
drawn in Nirufont Mono (NIRUKIT's font pattern: Nirufont Mono,
JetBrainsMono Nerd Font, JetBrains Mono, DejaVu Sans Mono) when Nirufont
is installed; without it the app looks as before. A `font_path` the user
set still wins.

- The gate and the viewer use Nirufont Sans (NIRUKIT's sans pattern), else
  Inter, Noto Sans or DejaVu Sans as before.

## 0.3.3 (2026-12-10)

- **The password gate types dead keys and Compose.** The attach gate of an
  `unverified` desktop dropped dead keys, so a password with `´ ` ^ ~ ¨` or a
  composed letter (`é`) could not pass it and the desktop had to be
  stopped. The gate now feeds every key through the locale's compose table
  (libxkbcommon, loaded at runtime, which reads the same Compose files as
  libX11; a built-in Latin-1 table when it is missing): dead keys combine
  with the next key, Compose (Multi_key) sequences work, and a key that
  cancels a sequence is discarded, as in an X client. Escape and a check
  also clear a pending dead key.
- **Own desktops on the Xorg dummy driver use evdev keycodes.** Without
  input devices Xorg used the `base` rules, whose keycodes differ from those
  of every real session for AltGr, the arrows, Home/End, Super and Menu, so
  those keys did something else in the desktop and at the gate. The
  supervisor now sets `-rules evdev` right after the server starts; the
  session's own `setxkbmap -layout` keeps them.
- Tests: `compose` and `gate` unit tests (built-in and locale tables);
  `tests/e2e-desktop.sh` sets the Swedish layout with Compose on Menu on
  both ends and types a password with dead-key letters (é, ´, ^, ~, ¨
  and the backtick) and a composed ø at the gate (the same letters
  uncomposed are refused), checks that the Xorg dummy desktop
  has evdev keycodes, and reads only its own run's lines of the shared
  serve log.

## 0.3.2 (2026-12-09)

- **Security: lock on detach fails closed.** An application in an own
  desktop that held the pointer or keyboard grab (Thunderbird with a menu
  open) made NIRULOCK fail with "cannot grab pointer: ALREADY_GRABBED",
  while the supervisor still logged "locked on detach" and the desktop
  stayed open. Now:
  - NIRULOCK 0.39.2 retries for 5 s and breaks such grabs (releases held
    buttons, presses Escape, unmaps popup menus; it never kills a program);
  - the supervisor confirms the lock on the desktop's X server (lock screen
    ready and holding pointer and keyboard) and logs the truth: "locked on
    detach (confirmed ...)" or "LOCK NOT CONFIRMED", with a host
    notification; `list --json` shows `lock`;
  - a desktop whose lock is not confirmed is `unverified`: the next attach
    shows a password gate drawn by `serve`, and nothing of the desktop
    (picture, input, clipboard, files, sound) is sent until the account
    password is accepted by PAM (`niruremote-desktop unlock`, through
    `nirulock --check-password`). Five wrong passwords end the session.
  - Tests: tests/e2e-desktop.sh holds an unbreakable grab (root, Escape
    ignored) and a popup-menu grab in the desktop (`hold_grab` example):
    the first is reported unverified and the gate refuses a wrong and
    accepts the right password, the second is confirmed locked.
- **Clipboard from the client while the viewer has focus.** A copy made on
  the client while the viewer already had focus never reached the host
  (only focusing the viewer offered it). The viewer now watches the
  CLIPBOARD owner with XFixes and offers each new copy while focused.
  tests/e2e-ssh.sh checks it (it failed with 0.3.1).
- The end-to-end tests take their displays from `E2E_HOST_DISPLAY`,
  `E2E_VIEW_DISPLAY` and `E2E_DESKTOP_DISPLAYS`.

## 0.3.1 (2026-12-09)

- **First connection to a new own desktop failed** with "desktop ... does
  not answer": the desktop said it was ready before its control socket
  listened, and the attach that follows came too early (seen on a real
  host, where the start notification takes a moment). The socket now
  listens before the desktop reports ready.
- `connect --kind desktop` no longer says "the screen is locked" when only
  the host's own screen is locked; an own desktop has its own lock.

## 0.3.0 (2026-12-09)

- **Protocol v2 and the native viewer.** Between NIRUX machines `connect`
  now opens `niruremote-viewer`, which runs `ssh HOST niruremote serve
  --stdio`: one SSH channel carries video, input, cursor, sound, clipboard,
  files and statistics. No x11vnc and no VNC viewer are needed; a host that
  still runs 0.2 is reached through the old x11vnc path automatically.
- **Video**: XDamage + MIT-SHM capture of changed regions only (a still screen
  costs no CPU and almost no wake-ups), H.264 with VA-API on Intel and AMD GPUs
  or OpenH264 in software, lossless refinement of areas that stop changing,
  one monitor or all (`--monitor`), rate and frame rate adapted to the measured
  round trip and delivery rate.
- **Viewer**: scales to the window and HiDPI, grabs the keyboard while focused
  (Ctrl+Alt+Shift+Escape releases it; Ctrl+Alt+Shift+S/F/A/X/Q for overlay,
  full screen, sound, cancel files, disconnect; Super+Escape always locks this
  machine), draws the remote cursor locally.
- **Sound** (PipeWire, Opus), **clipboard** both ways while focused (never
  content marked by a password manager), **files** by drag and drop or
  `niruremote send` into `~/Downloads/niruremote/`.
- **CLI contract** for NIRU Launcher and NIRUBAR: `peers --json` in the new
  format (states `ready`, `locked`, `no-session`, `ssh-denied`, `rdp`, `vnc`,
  and more; `kinds` and `monitors` per peer), `connections`, `sessions [--watch] --json`,
  `disconnect`, `host sessions --json` (with own desktops), `host disconnect`.
- **Saved connections** in `connections.toml`, RDP/VNC passwords in the login
  keyring (Secret Service, never a prompt, never in argv); RDP for Windows and
  GNOME/KDE Wayland hosts, VNC for macOS, SSH opens NIRUTERM.
- `niruremote gate`: forced command for a key that may only run NIRUREMOTE.
- `setup` installs the Xorg dummy driver, PipeWire tools, libopus, FreeRDP and
  TigerVNC as needed; `doctor` shows GPU codecs, sound and own desktops.
- Releases are now glibc builds (Ubuntu 22.04) with three programs
  (`niruremote`, `niruremote-viewer`, `niruremote-desktop`), all in
  `SHA256SUMS`; libva and libopus are loaded at run time.

- **Own desktop** (`niruremote-desktop`, crate `desktop/`): a private
  headless NIRUX desktop on the host for kind `desktop` connections. Xorg
  with the dummy driver (RANDR resize to the viewer, Xvfb fixed-size
  fallback), its own runtime directory, session bus and PipeWire null sink,
  the unlocked login keyring through a prompt-free bridge, detach/attach like
  tmux, NIRULOCK on detach, idle stop after 24 h, host notifications, and a
  stop that leaves nothing behind. See [docs/DESKTOP.md](docs/DESKTOP.md).

## 0.2.0: 2026-11-05

Security and reliability release after the [0.2 review](docs/REVIEW-0.2.md).
Both ends must run 0.2.0: a 0.1.x host shows `update-needed`, and a 0.1.x
client is told to update.

- **No listening port for `connect` (S1, S2).** 0.1.x ran
  `x11vnc -nopw -forever -shared` on a loopback port (plus an unadvertised
  `[::1]:5900`) and forwarded it with `ssh -L`; any local user on the host or
  the client could take full control of the desktop without a password. Now
  the client runs `ssh HOST niruremote stream`, the agent starts
  `x11vnc -inetd` on a socketpair and relays it over the SSH channel, and the
  viewer connects through a one-shot, same-uid Unix socket. Nothing listens.
- **Dropped networks end the session (C1).** The agent stops x11vnc 30 s after
  the viewer goes silent (x11vnc pings every 5 s). 0.1.x kept x11vnc running as
  long as sshd kept the dead connection (hours).
- **`enable` needs a password (S3).** Random 8-character VNC password per
  `enable`, passed through a 0600 `rm:` file, printed once; loopback only,
  one viewer at a time, no IPv6 listener.
- **Hardened SSH (S4).** `ClearAllForwardings`, `ForwardAgent=no`,
  `ForwardX11=no`, `ControlMaster=no`/`ControlPath=none`, `RemoteCommand=none`,
  `EscapeChar=none`; host after `--`. Host-key checking stays strict.
- **x11vnc hardening (S5).** `-nocmds -noremote -norc -noipv6`.
- **Terminal-escape sanitising (S6)** of tailnet names and remote-agent text.
- **Locked screens (L1).** `probe` reports the locker; `connect` says the screen
  is locked. Verified natively that NIRULOCK stays locked.
- **Session visibility (U2).** Desktop notification on start/end, live session
  count in `probe`, `disable` ends live sessions.
- **States (U1).** A host is `ready` whenever a connection is possible (no
  `enable` needed); new `update-needed`; clearer connect progress messages.
- **Energy (E1).** No polling while a session runs: the client went from 5 to 0
  wakeups/s and the host agent from 10 to 0.6 wakeups/s (blocking events, one
  watchdog deadline). Probes no longer open VNC connections to check a port.
- **Builds on rustc 1.85 (B1).** Let-chains removed; `rust-version = "1.85"`;
  CI builds and tests on 1.85 and runs the smoke test.
- Stale runtime files of a killed client are removed on the next `connect`.
- `ensure` remains only to answer 0.1.x clients with `upgrade-required`.

## 0.1.6: 2026-11-03

- Removed personal host names, Tailscale names, IPs and user identifiers from
  the public README, launcher examples, specification and tests.
- The public docs now use generic `HOST`, `desktop`, `winhost` and `machost`
  examples. The live-verification note names only Debian 13.
- No functional change to the agent, SSH tunnel or viewer.

## 0.1.5: 2026-11-03

- Detect a working SSH agent automatically. If `SSH_AUTH_SOCK` points at an
  empty agent, try `gcr/ssh`, `openssh_agent`, `keyring/ssh` and `ssh-agent`,
  and use the first socket that actually has identities.
- This fixes the common NIRUX/GNOME Keyring case where the session environment
  points at an empty `openssh_agent` while the unlocked key is in `gcr/ssh`.

## 0.1.4: 2026-11-02

- Find `x11vnc` and the VNC viewer in `/usr/sbin` even when it is not in the
  user PATH. This is required on Arch Linux, where both live in `/usr/sbin`.
- Exit cleanly instead of panicking when stdout is a closed pipe.

## 0.1.3: 2026-11-02

- Debian, Arch and Void package plans are tested explicitly.
- `setup --run` and the installers fall back to `doas` when `sudo` is absent.
- Detect `wlfreerdp3` on FreeRDP 3 systems.
- README now has step-by-step Debian/Ubuntu, Arch, Void, Windows RDP and macOS
  Screen Sharing instructions, plus Windows/macOS clients to a NIRUX host.

## 0.1.2: 2026-11-02

- Require a Running Tailscale backend before listing or connecting.
- Treat an online peer with a cached offline state as "not checked yet".
- Add `-T` to SSH probe/tunnel and drain capped command output safely.
- Use `/cert:tofu` only for FreeRDP 3; older FreeRDP keeps its certificate
  prompt.
- Verify `who` displays against an existing X socket.
- Add `rust-version` metadata and a root security policy.

## 0.1.1: 2026-11-02

- The installer now prefers the verified static release binary on source
  installs, so a target does not need Rust. `--build` still forces a local
  build.
- Release assets are statically linked x86_64 Linux binaries.

## 0.1.0: 2026-11-02

First working core.

- Tailscale peer discovery with offline peers, OS, last seen and identity.
- Read-only SSH capability probe with a truthful state model.
- Linux/X11 host agent using x11vnc on loopback.
- SSH local-forward connection with TigerVNC/Remmina.
- Temporary `connect` and explicit `enable`/`disable`.
- Windows RDP and macOS VNC client paths.
- Peer cache, bounded parallel refresh and JSON output.
- `setup`, `doctor`, install/uninstall scripts and local smoke tests.
- Documentation for the NIRUX launcher integration and bare-metal acceptance.

Known limits: X11 only, no audio/file transfer, no persistent user service, no
Wayland, no remote Windows/macOS configuration, and no NIRULAUNCHER view yet.
