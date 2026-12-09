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
# desktop's windows intact. The desktop is stopped at the end.
set -euo pipefail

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

export NIRUREMOTE_DESKTOP_DISPLAYS=610-619 NIRUREMOTE_NOTIFY=off
export EXTRA_ENV="NIRUREMOTE_DESKTOP_DISPLAYS=610-619"
# shellcheck source=/dev/null
source "$HERE/e2e-lib.sh"
DESKTOP_BIN="$BIN/niruremote-desktop"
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
        DISPLAY=:601 "$BIN/niruremote-viewer" --host 127.0.0.1 --name e2e --kind desktop \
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

Xvfb :601 -screen 0 1600x1000x24 -nolisten tcp >/dev/null 2>&1 &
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
    WIN=$(DISPLAY=:601 xdotool search --class niruremote-viewer | head -1)
    DISPLAY=:601 xdotool windowsize "$WIN" 1280 720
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

kill "$VIEWER"
sleep 1
"$DESKTOP_BIN" stop "$ID" >/dev/null
echo "== desktop e2e passed"
