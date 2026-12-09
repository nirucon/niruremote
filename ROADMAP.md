# NIRUREMOTE roadmap

Status after **0.3.0** (in development, 2026-12-09). This is a working list, not a promise that
every item belongs in the next release. Security and access-affecting work comes
before cosmetics.

## Done in 0.3.0

- [x] Protocol v2 over `ssh HOST niruremote serve --stdio`: versioned framing,
  channels for video, input, cursor, sound, clipboard, files and stats; 0.2
  hosts fall back to x11vnc.
- [x] X11 streamer: XDamage + MIT-SHM capture of changed regions only (zero
  wake-ups on a still screen), monitor selection, H.264 with VA-API (Intel
  iHD, AMD radeonsi) or OpenH264, lossless refinement of still tiles.
- [x] Delay-based rate control tested with `tc netem` (600 ms round trip,
  1.5 Mbit/s) in a private namespace.
- [x] Native viewer `niruremote-viewer` (NIRUKIT): scaling, HiDPI, keyboard
  grab with Ctrl+Alt+Shift viewer keys, local cursor, link overlay.
- [x] Sound (PipeWire + Opus), clipboard both ways with the password manager
  rule, files by drag and drop and `niruremote send`.
- [x] Own desktops through `niruremote-desktop` (resize with the window,
  detach/attach, sound from the private PipeWire).
- [x] CLI contract for NIRU Launcher and NIRUBAR: `peers --json`,
  `connections`, `sessions [--watch] --json`, `disconnect`, `host sessions`,
  `host disconnect`.
- [x] Saved connections with Secret Service passwords; RDP (Windows, GNOME and
  KDE Wayland), VNC (macOS) and SSH (NIRUTERM) launchers.
- [x] `niruremote gate` forced command for a restricted key.

## Next after 0.3.0

- [ ] HEVC 4:4:4 on GPUs that have it (Arrow Lake): sharper colour edges while
  moving. H.264 4:4:4 does not exist in libva, so 0.3 refines losslessly.
- [ ] Keyboard layout independence (send keysyms when the layouts differ).
- [ ] Sound without the 50 reads per second of a silent `pw-cat`: a native
  PipeWire stream that pauses while the sink is idle.
- [ ] VA-API rate control on Intel low-power encoders without HuC firmware
  (constant QP steered by NIRUREMOTE today) overshoots on full-screen motion.
- [ ] Wayland host capture (PipeWire screencast portal).

## Done in 0.2.0

- [x] Bare-metal acceptance between Debian 13, Arch and Void (see
  [docs/REVIEW-0.2.md](docs/REVIEW-0.2.md)).
- [x] Session discovery verified on the real NIRUX session (`/proc` path,
  startx `serverauth` Xauthority).
- [x] No listening port for `connect` (x11vnc `-inetd` over SSH).
- [x] Per-enable VNC password for the manual-tunnel listener, never in argv.
- [x] Dead-path watchdog; `disable` ends live sessions.
- [x] Desktop notification on session start/end (NIRUNOTIFY via notify-send).
- [x] Builds and tests on rustc 1.85 in CI.

## Done in 0.1.6

- [x] Rust CLI with `probe`, `status`, `enable`, `disable`, `ensure`,
  `peers`, `connect`, `setup`, `doctor` and `version`.
- [x] Tailscale discovery with offline peers, OS, last seen, tags and user.
- [x] Read-only SSH capability probe with bounded timeout, host-key
  verification and a truthful state model.
- [x] x11vnc lifecycle on loopback, with `PR_SET_PDEATHSIG` and stdin-EOF
  cleanup.
- [x] SSH local-forward connection and TigerVNC/Remmina launch.
- [x] Peer cache with `--refresh` and bounded parallel probing.
- [x] Windows RDP and macOS VNC client paths.
- [x] `setup` with Debian/Ubuntu, Arch, Void, Fedora and openSUSE package hints.
- [x] `install.sh`, `uninstall.sh`, unit tests and a fake-backend smoke test.
- [x] README, specification, security and launcher integration docs.
- [x] Static x86_64 release `v0.1.6` with `SHA256SUMS`.
- [x] NIRUX extras row for 0.1.6 on `nirux` main.
- [x] Platform instructions for Debian/Ubuntu, Arch, Void, Windows RDP,
  macOS Screen Sharing and Windows/macOS clients to a NIRUX host.

## P0: before calling this a NIRUX extra

- [ ] Add a NIRUX launcher view (`nirulauncher --remote` or the Tailscale view)
      using `niruremote peers --json` and `niruremote connect`.
- [ ] Add NIRUBAR: a small screen indicator while a local remote session is
      active, and a "Remote desktop" action in the Tailscale detail.
- [ ] Verify `nirux extras install niruremote`, `extras update` and uninstall
      on a real NIRUX release that includes the 0.1.6 extras row.

## P1: security and lifecycle

- [ ] A user service (`systemd --user` and runit) so `enable` survives
      logout/reboot when explicitly requested. Default remains off.
- [ ] A NIRUBAR indicator while a session is active, and a Disconnect action
      on the notification.
- [ ] Reduce x11vnc's per-session polling cost (~600 wakeups/s, 1.5 % CPU on
      a laptop; `-xdamage`/cursor options made no difference).
- [ ] Windows/macOS real-target tests (no such machine online in 0.2.0).
- [ ] Bounded audit history: source Tailscale/SSH address, start/stop, errors.
      No screen content, keystrokes or secrets.
- [ ] Refuse to attach when the X server belongs to another user; test the
      `/proc` ownership check on multi-user machines.
- [ ] Add a `disconnect`/session list for the local supervisor (today `connect`
      is a foreground process).
- [ ] Make `enable` optionally auto-disable after a chosen idle time.

## P2: usability and performance

- [ ] Launcher: background `--refresh`, incremental "checking…" rows, cached
      results first, no UI freeze on a slow peer.
- [ ] Launcher: per-machine action sheet instead of one flat row per action.
- [ ] Launcher: search by machine name and recent connections; pin favourites.
- [ ] Viewer quality presets (LAN/direct vs DERP relay), fullscreen and
      keyboard-grab hints.
- [ ] Multi-monitor selection through XRandR/NIRUDISPLAY.
- [ ] Clipboard opt-in and a clear warning for secrets.
- [ ] Keep the host display awake while a client is attached; wake it on
      connect. Report "no active display" for a closed laptop.
- [ ] Direct-tailnet mode (no SSH tunnel) for clients that cannot tunnel,
      opt-in only, with Tailscale ACLs and a per-session credential.
- [ ] Optional browser mode: x11vnc + noVNC through a local tunnel, or
      Tailscale Serve with app-level authentication. Never Tailscale Funnel.
- [ ] Diagnose DERP relay vs direct path and show expected latency.

## P3: broader protocols

- [ ] Wayland host support through a portal/`wayvnc` backend. The state model
      already has `unsupported-wayland` as a distinct outcome.
- [ ] Optional xpra shadow backend for reconnect/HTML5. Evaluate against
      x11vnc before adding a second dependency.
- [ ] Optional RustDesk backend for cross-OS hosts, clearly labelled as a
      separate trust/relay model. Not a replacement for the SSH/Tailscale path.
- [ ] Audio, file transfer and printer/USB redirection. Files belong to
      NIRUSHARE; do not duplicate it here.
- [x] Headless virtual desktop: 0.3.0 `niruremote-desktop` (Xorg dummy, a
      NIRUWM session per user, detach/attach, lock on detach, idle stop). It
      runs only when a client asks for kind `desktop`; see
      [docs/DESKTOP.md](docs/DESKTOP.md).
- [ ] Own desktop: microphone from the client into the desktop (a PipeWire
      source next to the null sink), and per-client DPI for HiDPI viewers.
- [ ] Own desktop: a NIRUWM release with the `niruwm-session` change for
      private desktops (no Polkit agent, no rollback count).
- [ ] Wake-on-LAN through an always-on tailnet peer, with explicit limits.

## Release rules

- Do not claim Windows/macOS host control. 0.1.x is a client for targets whose
  RDP/VNC service is already enabled.
- Do not claim Wayland, audio or persistent service support until tested.
- Keep private hostnames, IPs and SSH fingerprints out of public issues and
  release assets.
- Keep the extra install path verifiable: SHA256, tag, source archive and a
  working `niruremote --version` (the last field is the version NIRUX extras
  reads).
