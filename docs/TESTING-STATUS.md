# Testing status

Back to the [README](../README.md).

- **Debian 12** and **Arch Linux**: full headless X11 test passed in disposable
  containers with a real Xvfb server, real `x11vnc` and the real TigerVNC
  viewer. Arch was tested with a normal user PATH where `/usr/sbin` is absent.
- **Void Linux**: package names (`x11vnc`, `tigervnc`, `xorg-server-xvfb`,
  `xauth`, `freerdp`) were verified against the current void-packages
  templates. The official Void container image is too old to update xbps, so
  the full Void runtime test is part of the bare-metal acceptance.
- **Windows**: RDP client path and firewall/Remote Desktop instructions are
  documented; a real Windows target test is pending.
- **macOS**: Screen Sharing/VNC client path and instructions are documented; a
  real macOS target test is pending.
- **Bare metal, 0.2.0 (2026-11-05):** real TigerVNC connections over Tailscale
  between a Debian 13, an Arch and a Void machine in every direction
  that applies (Debian↔Void, Debian→Arch, Void→Arch), with
  `ss` showing no new listener, x11vnc gone after disconnect, `kill -9` of the
  client and a stalled network path, and NIRULOCK staying locked.
- **Own desktop, 0.3.0 (2026-12-09):** `desktop/tests/desktop-e2e.sh` on
  othala (Debian 13, 22 of 22) and void3 (Void, started over SSH in display
  630, never touching :0; 18 of 18, no Xvfb there). Covered: start in 0.2 s,
  NIRUWM up, attach with a holder and resize (1280x720, 1600x900, 1920x1080,
  odd sizes rounded), automatic detach when the holder ends, windows intact
  after detach and re-attach, xwd capture, the desktop limit, stop with no
  process/file left, idle timeout, kill -9 of the supervisor, Xvfb fallback.
  Also verified: the keyring bridge (unlocked login keyring readable, prompts
  refused), sound from the desktop on the null sink monitor and nothing new in
  the host's audio graph, host notifications on a test bus, NIRULOCK inside
  the desktop on detach, the desktop stopping when its runtime directory is
  removed. Idle desktop with the owner's full NIRUX autostart: 32 processes,
  PSS 174 MiB (Xorg 52 MiB of it); idle Xorg 0 wakeups/s once the owner's
  `niru-lower-autostart` script (about 58 wakeups/s) has ended.
- **Bare metal is still required.** Run [ACCEPTANCE.md](ACCEPTANCE.md)
  before relying on it for daily access.
