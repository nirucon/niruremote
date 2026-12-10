#!/bin/bash
# End-to-end test of kind=desktop over a real SSH connection:
#
#   tests/e2e-desktop.sh [--delay MS] [--bin DIR]
#
# Same private namespace, sshd and viewer display (:601) as e2e-ssh.sh. The
# viewer opens an own desktop (niruremote-desktop, displays 610-619), then
# the test checks host sessions, audio from the desktop's private PipeWire
# (written to a file on the viewer side, never played), resizing with the
# viewer window, detach when the viewer quits, and re-attach with the
# desktop's windows intact, then lock on detach while an application holds
# the grabs (unverified + password gate; popup menu broken + confirmed).
# The desktop is stopped at the end.
set -euo pipefail

# Displays; E2E_HOST_DISPLAY, E2E_VIEW_DISPLAY and E2E_DESKTOP_DISPLAYS override them.
export HOST_DISPLAY=${E2E_HOST_DISPLAY:-600}
export VIEW_DISPLAY=${E2E_VIEW_DISPLAY:-601}
export DESKTOP_DISPLAYS=${E2E_DESKTOP_DISPLAYS:-610-619}

DELAY=0
export RATE=0
BIN="$(cd "$(dirname "$0")/.." && pwd)/target/release"
HERE="$(cd "$(dirname "$0")" && pwd)"
while [ $# -gt 0 ]; do
    case "$1" in
        --delay) DELAY="$2"; shift 2 ;;
        --bin) BIN="$2"; shift 2 ;;
        --inside) shift; INSIDE=1 ;;
        *) echo "unknown argument $1" >&2; exit 2 ;;
    esac
done
if [ -z "${INSIDE:-}" ]; then
    exec unshare --user --map-current-user --net --keep-caps \
        "$0" --inside --delay "$DELAY" --bin "$BIN"
fi

export NIRUREMOTE_DESKTOP_DISPLAYS=${DESKTOP_DISPLAYS} NIRUREMOTE_NOTIFY=off
# Lock on detach: the supervisor finds niructl/nirulock in PATH. A fake
# niructl runs the NIRULOCK under test (E2E_NIRULOCK, else the installed
# one) and a fake `nirulock --check-password` accepts only the password in
# fakebin/secret, so the attach gate can be tested without the account
# password. It needs dead keys and Compose on the Swedish layout:
# "e2e-sécret´^~¨`ø" (é ´ ^ ~ ¨ ` from dead keys, ø from Multi_key o /).
FAKEBIN_REL=fakebin
export EXTRA_ENV="NIRUREMOTE_DESKTOP_DISPLAYS=${DESKTOP_DISPLAYS} PATH=@WORK@/$FAKEBIN_REL:/usr/local/bin:/usr/bin:/bin"
# shellcheck source=/dev/null
source "$HERE/e2e-lib.sh"
DESKTOP_BIN="$BIN/niruremote-desktop"
REAL_LOCK="${E2E_NIRULOCK:-$(command -v nirulock || true)}"
mkdir -p "$WORK/$FAKEBIN_REL"
cat >"$WORK/$FAKEBIN_REL/niructl" <<FAKE
#!/bin/sh
[ "\$1" = lock ] || exit 2
exec "$WORK/$FAKEBIN_REL/nirulock" --lock --reason session
FAKE
cat >"$WORK/$FAKEBIN_REL/nirulock" <<FAKE
#!/bin/sh
if [ "\$1" = --check-password ]; then
    IFS= read -r pw
    [ "\$pw" = "\$(cat "$WORK/$FAKEBIN_REL/secret")" ] && exit 0
    exit 1
fi
exec "$REAL_LOCK" "\$@"
FAKE
printf '%s' 'e2e-sécret´^~¨`ø' >"$WORK/$FAKEBIN_REL/secret"
chmod +x "$WORK/$FAKEBIN_REL/niructl" "$WORK/$FAKEBIN_REL/nirulock"
fail() {
    echo "FAIL: $*"
    [ -n "${DEBUG:-}" ] && { cat "$WORK/authorized_keys" "$WORK/sshd.log"; NIRUREMOTE_SSH='' "$WORK/ssh" -- 127.0.0.1 niruremote probe --json </dev/null 2>&1 | head -c 800; }
    "$DESKTOP_BIN" stop all >/dev/null 2>&1 || true
    exit 1
}
"$DESKTOP_BIN" stop all >/dev/null 2>&1 || true
field() { python3 -c "import json,sys; d=json.load(sys.stdin); d=d[0] if isinstance(d,list) else d; print(eval(sys.argv[1]))" "$1"; }

start_viewer() {
    NIRUREMOTE_SSH="$WORK/ssh" NIRUREMOTE_TRACE=1 NIRUREMOTE_AUDIO_OUT="$WORK/audio-$1.raw" \
        DISPLAY=:${VIEW_DISPLAY} "$BIN/niruremote-viewer" --host 127.0.0.1 --name e2e --kind desktop \
        --timeout 10 >"$WORK/viewer-$1.log" 2>&1 &
    VIEWER=$!
    PIDS+=("$VIEWER")
    for _ in $(seq 1 150); do
        grep -q latency_ms "$WORK/viewer-$1.log" && return 0
        kill -0 "$VIEWER" 2>/dev/null || break
        sleep 0.2
    done
    cat "$WORK/viewer-$1.log"; fail "viewer $1 showed no picture"
}

Xvfb ":${VIEW_DISPLAY}" -screen 0 1600x1000x24 -nolisten tcp >/dev/null 2>&1 &
PIDS+=($!)
sleep 1

T0=$(date +%s.%N)
start_viewer 1
echo "ok    desktop picture after $(python3 -c "print(round($(date +%s.%N)-$T0,2))") s"
LIST=$("$DESKTOP_BIN" list --json)
ID=$(echo "$LIST" | field 'd["id"]')
[ "$(echo "$LIST" | field 'd["attached"]')" = True ] || fail "desktop not attached"
DISP=$(echo "$LIST" | field 'd["display"]')
XAUTH=$(echo "$LIST" | field 'd["xauthority"]')
if [ "$(echo "$LIST" | field 'd.get("backend")')" = xorg-dummy ]; then
    DISPLAY=$DISP XAUTHORITY=$XAUTH setxkbmap -query | grep -q '^rules: *evdev$' \
        || fail "the Xorg dummy desktop does not use evdev keycodes"
    echo "ok    the Xorg dummy desktop uses evdev keycodes, like the viewer"
fi
echo "ok    desktop $ID on $DISP attached ($(echo "$LIST" | field 'd["size"]'), backend $(echo "$LIST" | field 'd.get("backend")'))"

"$BIN/niruremote" host sessions --json | python3 -c '
import json,sys
s=json.load(sys.stdin)
assert any(x["kind"]=="desktop" and x.get("desktop") and x["pid"]>0 for x in s), s
' || fail "host sessions does not show the desktop session"
echo "ok    host sessions lists the desktop session"

# Audio: a 440 Hz tone into the desktop's private PipeWire.
AUDIO_DIR=$(echo "$LIST" | field '(d.get("audio") or {}).get("runtime_dir") or ""')
if [ -n "$AUDIO_DIR" ] && command -v pw-cat >/dev/null; then
    python3 -c '
import math,struct,sys
sys.stdout.buffer.write(b"".join(struct.pack("<hh",int(8000*math.sin(2*math.pi*440*i/48000)),int(8000*math.sin(2*math.pi*440*i/48000))) for i in range(48000*2)))' >"$WORK/tone.raw"
    sleep 1
    XDG_RUNTIME_DIR="$AUDIO_DIR" timeout 10 pw-cat --playback --raw --rate 48000 --channels 2 \
        --format s16 --latency 20ms - <"$WORK/tone.raw" || true
    sleep 1
    python3 - "$WORK/audio-1.raw" <<'PY' || fail "no audio from the desktop"
import struct, sys
data = open(sys.argv[1], "rb").read()
samples = struct.unpack("<%dh" % (len(data) // 2), data[: len(data) // 2 * 2])
peak = max((abs(s) for s in samples), default=0)
print(f"ok    audio: {len(data)} bytes PCM received, peak {peak}")
assert peak > 2000
PY
else
    echo "skip  audio (no PipeWire in the desktop)"
fi

# A window in the desktop that must survive detach.
DISPLAY=$DISP XAUTHORITY=$XAUTH xterm -title e2e-keep -geometry 60x10+20+20 -e sleep 600 &
sleep 1

# Resize: the desktop follows the viewer window.
if [ "$(echo "$LIST" | field 'd.get("resizable")')" = True ]; then
    WIN=$(DISPLAY=:${VIEW_DISPLAY} xdotool search --class niruremote-viewer | head -1)
    DISPLAY=:${VIEW_DISPLAY} xdotool windowsize "$WIN" 1280 720
    for _ in $(seq 1 30); do
        SIZE=$("$DESKTOP_BIN" list --json | field 'd["size"]')
        [ "$SIZE" = 1280x720 ] && break
        sleep 0.2
    done
    [ "$SIZE" = 1280x720 ] || fail "desktop size $SIZE after resizing the viewer to 1280x720"
    echo "ok    resize follows the viewer (1280x720)"
else
    echo "skip  resize (fixed-size backend)"
fi

echo "== idle in the desktop session (10 s)"
SERVE=$(pgrep -f "^[^ ]*/niruremote serve --stdio" | head -1)
python3 "$HERE/procstat.py" 10 "$SERVE:serve" "$VIEWER:viewer"

# Detach: closing the viewer leaves the desktop running, detached.
kill "$VIEWER"
for _ in $(seq 1 50); do
    [ "$("$DESKTOP_BIN" list --json | field 'd["attached"]')" = False ] && break
    sleep 0.2
done
[ "$("$DESKTOP_BIN" list --json | field 'd["attached"]')" = False ] || fail "desktop still attached after the viewer quit"
echo "ok    detached when the viewer quit"

start_viewer 2
LIST=$("$DESKTOP_BIN" list --json)
[ "$(echo "$LIST" | field 'd["id"]')" = "$ID" ] || fail "re-attach started a new desktop"
[ "$(echo "$LIST" | field 'd["attached"]')" = True ] || fail "not attached again"
DISPLAY=$DISP XAUTHORITY=$XAUTH xdotool search --name e2e-keep >/dev/null || fail "window lost across detach"
echo "ok    re-attached to $ID with its windows intact"

echo "== lock on detach while an application holds the grabs"
HOLD="$BIN/examples/hold_grab"
SERVE_LOG="${XDG_STATE_HOME:-$HOME/.local/state}/niruremote/x11vnc.log"
# Only this run's lines: the log is shared with earlier runs.
SERVE_AT=$(wc -l <"$SERVE_LOG" 2>/dev/null || echo 0)
lockstate() { "$DESKTOP_BIN" list --json | field 'd.get("lock")'; }
wait_lock() {
    for _ in $(seq 1 100); do [ "$(lockstate)" = "$1" ] && return 0; sleep 0.25; done
    return 1
}
hold() {
    DISPLAY=$DISP XAUTHORITY=$XAUTH "$HOLD" "$1" >"$WORK/hold-$1.log" 2>&1 &
    HOLDER=$!
    PIDS+=("$HOLDER")
    for _ in $(seq 1 50); do grep -q grabbed "$WORK/hold-$1.log" && return 0; sleep 0.1; done
    fail "the $1 grab helper did not grab"
}
type_viewer() {
    local win
    win=$(DISPLAY=:${VIEW_DISPLAY} xdotool search --class niruremote-viewer | head -1)
    DISPLAY=:${VIEW_DISPLAY} xdotool windowfocus "$win"
    sleep 0.3
    DISPLAY=:${VIEW_DISPLAY} xdotool type --delay 30 "$1"
    DISPLAY=:${VIEW_DISPLAY} xdotool key Return
}
key_viewer() {
    local win
    win=$(DISPLAY=:${VIEW_DISPLAY} xdotool search --class niruremote-viewer | head -1)
    DISPLAY=:${VIEW_DISPLAY} xdotool windowfocus "$win"
    sleep 0.3
    DISPLAY=:${VIEW_DISPLAY} xdotool key --delay 40 "$@"
}
serve_said() {
    for _ in $(seq 1 40); do
        tail -n +"$((SERVE_AT + 1))" "$SERVE_LOG" 2>/dev/null | tail -n 30 | grep -q "$1" && return 0
        sleep 0.25
    done
    return 1
}
if [ ! -x "$HOLD" ] || [ -z "$REAL_LOCK" ]; then
    echo "skip  lock on detach (build the examples; needs NIRULOCK 0.39.2)"
else
    DESKTOP_LOG="$(dirname "$(echo "$LIST" | field 'd["runtime_dir"]')")/desktop.log"
    grep -q "locked on detach (confirmed" "$DESKTOP_LOG" \
        || fail "the plain detach above was not confirmed locked"
    echo "ok    the plain detach was confirmed locked"
    # End that lock screen (only the one on this desktop's display).
    for pid in $(pgrep -x nirulock || true); do
        { tr '\0' '\n' <"/proc/$pid/environ"; } 2>/dev/null | grep -qx "DISPLAY=$DISP" && kill "$pid"
    done
    sleep 1
    # A: a grab NIRULOCK cannot break (root window, Escape ignored). The
    # lock must not be reported as done and the desktop must fail closed.
    hold root
    T0=$(date +%s.%N)
    LOG_AT=$(wc -l <"$DESKTOP_LOG")
    kill "$VIEWER"
    wait_lock unverified || fail "lock state $(lockstate), not unverified, with an unbreakable grab"
    echo "ok    unbreakable grab: lock reported unverified after $(python3 -c "print(round($(date +%s.%N)-$T0,1))") s, never as locked"
    tail -n +"$((LOG_AT + 1))" "$DESKTOP_LOG" | grep -q "LOCK NOT CONFIRMED" \
        || fail "the desktop log does not say the lock was not confirmed"
    if tail -n +"$((LOG_AT + 1))" "$DESKTOP_LOG" | grep -q "locked on detach (confirmed"; then
        fail "the desktop log claims a confirmed lock"
    fi
    echo "ok    the desktop log says LOCK NOT CONFIRMED"
    # The gate maps keys with the desktop's keymap and composes like an X
    # client: Swedish layout on both sides, Compose on the Menu key. The
    # viewer's Xvfb resets its keymap when its last client leaves, so its
    # layout is set while the viewer runs.
    DISPLAY=$DISP XAUTHORITY=$XAUTH setxkbmap se -option compose:menu || fail "setxkbmap on the desktop"
    start_viewer 3
    DISPLAY=:${VIEW_DISPLAY} setxkbmap se -option compose:menu || fail "setxkbmap on the viewer display"
    [ "$(lockstate)" = unverified ] || fail "attach cleared the unverified lock without a password"
    serve_said "password gate" || fail "serve did not start the password gate"
    echo "ok    re-attach shows the password gate; the desktop stays unverified"
    if [ -n "${E2E_SHOTS:-}" ]; then
        sleep 1
        xwd -root -display ":${VIEW_DISPLAY}" -out "$E2E_SHOTS/gate.xwd" 2>/dev/null || true
    fi
    type_viewer wrong-password
    sleep 1.5
    [ "$(lockstate)" = unverified ] || fail "a wrong password opened the gate"
    serve_said "gate passed" && fail "a wrong password passed the gate"
    echo "ok    a wrong password keeps the gate closed"
    # Without composing, the same letters are wrong.
    type_viewer "e2e-secret"
    sleep 1.5
    [ "$(lockstate)" = unverified ] || fail "an uncomposed password opened the gate"
    echo "ok    the password without its dead-key letters keeps the gate closed"
    # A dead key cancelled by Escape must not leak into the password.
    key_viewer dead_acute Escape
    key_viewer e 2 e minus s dead_acute e c r e t dead_acute dead_acute \
        dead_circumflex space dead_tilde space dead_diaeresis dead_diaeresis \
        dead_grave dead_grave Multi_key o slash Return
    for _ in $(seq 1 40); do [ "$(lockstate)" = None ] && break; sleep 0.25; done
    [ "$(lockstate)" = None ] || fail "the right password did not open the gate (state $(lockstate))"
    serve_said "password gate passed" || fail "serve did not pass the gate"
    echo "ok    the password typed with dead keys and Compose opens the gate; the session continues"
    kill "$HOLDER"
    # B: an open menu holds the grabs. NIRULOCK breaks it and the lock is
    # confirmed: the lock screen holds the pointer and keyboard.
    hold popup
    T0=$(date +%s.%N)
    kill "$VIEWER"
    wait_lock locked || fail "lock state $(lockstate), not locked, with a popup menu holding the grabs"
    echo "ok    popup menu grab: lock confirmed after $(python3 -c "print(round($(date +%s.%N)-$T0,1))") s"
    kill "$HOLDER" 2>/dev/null || true
fi

kill "$VIEWER" 2>/dev/null || true
sleep 1
"$DESKTOP_BIN" stop "$ID" >/dev/null
echo "== desktop e2e passed"
