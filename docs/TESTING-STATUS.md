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
- **Protocol v2, 0.3.0 (2026-12-09), measured.** `tests/e2e-ssh.sh` on othala
  (Debian 13, Intel UHD P630 with iHD, host Xvfb 1920x1080, viewer Xvfb
  1600x1000) over a real SSH inside a private network namespace;
  `tests/procstat.py` gives CPU of one core and wake-ups (context switches)
  per second.

  | Case | serve CPU, wake-ups/s | viewer CPU, wake-ups/s | Video | Capture to screen |
  |---|---|---|---|---|
  | Still screen | 0.0 %, 0.2 | 0.0 %, 0.5 | nothing sent | |
  | Window moving at 30/s, local link | 29 %, 350 | 38 %, 310 | 24 to 30 fps, 45 kbit/s, VA-API | median 17 ms, p95 19 ms |
  | Same, netem 300 ms each way (600 ms round trip) | 11 %, 290 | 13 %, 270 | 26 fps, 45 kbit/s | median 306 ms, p95 311 ms |
  | Full-screen scrolling text, 600 ms round trip, 1.5 Mbit/s | 6 %, 63 | 7 %, 63 | 6 fps, 720 kbit/s | median 495 ms, p95 1.3 s (start) |
  | Same window, OpenH264 instead of VA-API (load from other builds) | 50 to 98 %, 180 to 330 | 4 to 10 % | 17 to 30 fps | median 4 to 6 ms |

  The idle numbers are the 10 s ping and nothing else. Capture-to-screen is
  measured with one clock (both ends on one machine): the host stamps the
  capture time, the viewer prints the time the pixels reached its window.
  At 1080p OpenH264 needs about 31 ms per frame, VA-API about 5 to 8 ms.
  Also verified there: clipboard both ways with focus, `niruremote send` of
  3 MB intact, `serve` ending with the viewer, the 0.2 fallback path
  (`tests/smoke-local.sh` with a fake 0.2 host), and `tests/e2e-desktop.sh`
  (own desktop picture in 0.4 s, `host sessions` lists it, sound from the
  desktop's PipeWire arrives at the viewer, resize to the viewer window,
  detach on close, re-attach with windows intact).
- **Cross-host, 0.3.0 (2026-12-09):** viewer on othala (private Xvfb :602),
  host void3 (Void, Intel Arrow Lake, iHD VBR) over Tailscale SSH, own
  desktop in display 620 (never :0), 1280x800, round trip 2 to 8 ms. Own
  desktop with NIRUBAR running: serve 1.1 % and 26 wake-ups/s, viewer 1.4 %
  and 32/s. A window moving at 30/s: 25 to 30 fps, serve 17 %, viewer 24 %,
  about 200 kbit/s video plus 1 to 2 Mbit/s lossless refinement. Found and
  fixed on the way: Xorg 21 with the dummy driver answers XFixes
  GetCursorImage with BadAccess while the session starts (now ignored), and
  refinement bursts made the rate control back off on a fast link (now
  paced to the target rate).
- **Bare metal is still required.** Run [ACCEPTANCE.md](ACCEPTANCE.md)
  before relying on it for daily access.
