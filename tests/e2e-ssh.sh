#!/bin/bash
# End-to-end test of protocol v2 over a real SSH connection.
#
#   tests/e2e-ssh.sh [--delay MS] [--bin DIR] [--seconds N]
#
# Everything runs inside a private user and network namespace: a private
# sshd on the namespace's loopback (key-only, forced `niruremote gate`
# command), two private Xvfb displays (:600 host, :601 viewer by default), and with
# --delay a netem qdisc on that loopback (MS each way, so the RTT is 2*MS).
# No real interface, display or SSH configuration is touched.
#
# Prints idle and streaming CPU/wake-ups for serve and viewer, kbps, fps,
# RTT and capture-to-screen latency (both ends share the monotonic clock).
set -euo pipefail

# Displays; E2E_HOST_DISPLAY, E2E_VIEW_DISPLAY and E2E_DESKTOP_DISPLAYS override them.
export HOST_DISPLAY=${E2E_HOST_DISPLAY:-600}
export VIEW_DISPLAY=${E2E_VIEW_DISPLAY:-601}
export DESKTOP_DISPLAYS=${E2E_DESKTOP_DISPLAYS:-610-619}

DELAY=0
export RATE=0
WORKLOAD=move
SECONDS_PHASE=10
BIN="$(cd "$(dirname "$0")/.." && pwd)/target/release"
HERE="$(cd "$(dirname "$0")" && pwd)"
while [ $# -gt 0 ]; do
    case "$1" in
        --delay) DELAY="$2"; shift 2 ;;
        --rate) RATE="$2"; shift 2 ;;
        --workload) WORKLOAD="$2"; shift 2 ;;
        --bin) BIN="$2"; shift 2 ;;
        --seconds) SECONDS_PHASE="$2"; shift 2 ;;
        --inside) shift; INSIDE=1 ;;
        *) echo "unknown argument $1" >&2; exit 2 ;;
    esac
done

if [ -z "${INSIDE:-}" ]; then
    exec unshare --user --map-current-user --net --keep-caps \
        "$0" --inside --delay "$DELAY" --rate "$RATE" --workload "$WORKLOAD" \
        --bin "$BIN" --seconds "$SECONDS_PHASE"
fi

export EXTRA_ENV="XDG_DOWNLOAD_DIR=@WORK@/dl"
# shellcheck source=/dev/null
source "$HERE/e2e-lib.sh"
EXTRA_DL="$WORK/dl"

Xvfb ":${HOST_DISPLAY}" -screen 0 1920x1080x24 -nolisten tcp >/dev/null 2>&1 &
PIDS+=($!)
Xvfb ":${VIEW_DISPLAY}" -screen 0 1600x1000x24 -nolisten tcp >/dev/null 2>&1 &
PIDS+=($!)
sleep 1
# A still terminal with some text, the window that will move later.
DISPLAY=:${HOST_DISPLAY} xterm -geometry 90x30+100+100 -title e2e-moving \
    -e sh -c 'ls -la /usr/bin | head -28; exec sleep 3600' &
PIDS+=($!)
sleep 1
WINDOW=$(DISPLAY=:${HOST_DISPLAY} xdotool search --name e2e-moving | head -1)

NIRUREMOTE_SSH="$WORK/ssh" NIRUREMOTE_TRACE=1 DISPLAY=:${VIEW_DISPLAY} \
    "$BIN/niruremote-viewer" --host 127.0.0.1 --name e2e --kind screen --timeout 10 \
    >"$WORK/viewer.log" 2>&1 &
VIEWER=$!
PIDS+=("$VIEWER")

SERVE=""
for _ in $(seq 1 100); do
    SERVE=$(pgrep -f "^[^ ]*/niruremote serve --stdio" | head -1 || true)
    [ -n "$SERVE" ] && grep -q latency_ms "$WORK/viewer.log" && break
    sleep 0.2
done
[ -n "$SERVE" ] || { echo "serve did not start"; cat "$WORK/viewer.log" "$WORK/sshd.log"; exit 1; }

record() { cat "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/niruremote/client-$VIEWER.json" 2>/dev/null; }

# Let the first frame and the lossless refinement settle.
sleep 4
echo "== idle (${SECONDS_PHASE}s, still screen, RTT $((DELAY * 2)) ms netem)"
python3 "$HERE/procstat.py" "$SECONDS_PHASE" "$SERVE:serve" "$VIEWER:viewer"

echo "== $WORKLOAD (${SECONDS_PHASE}s, rate ${RATE:-0} kbit/s)"
: >"$WORK/stats"
if [ "$WORKLOAD" = scroll ]; then
    # Full-screen scrolling text: the worst case for a screen codec.
    DISPLAY=:${HOST_DISPLAY} timeout "$((SECONDS_PHASE + 1))" xterm -geometry 237x75+0+0 \
        -e sh -c 'while :; do ls -la /usr/lib; done' &
else
    DISPLAY=:${HOST_DISPLAY} python3 "$HERE/xmove.py" "$WINDOW" "$((SECONDS_PHASE + 1))" &
fi
MOVER=$!
: >"$WORK/lat.before"
LINES_BEFORE=$(wc -l <"$WORK/viewer.log")
( for _ in $(seq 1 "$SECONDS_PHASE"); do sleep 1; record; echo; done >"$WORK/stats" ) &
SAMPLER=$!
python3 "$HERE/procstat.py" "$SECONDS_PHASE" "$SERVE:serve" "$VIEWER:viewer"
wait $SAMPLER; kill $MOVER 2>/dev/null || true; wait $MOVER 2>/dev/null || true
tail -n +"$((LINES_BEFORE + 1))" "$WORK/viewer.log" | grep -o 'latency_ms=[0-9]*' | cut -d= -f2 >"$WORK/lat"
python3 - "$WORK/stats" "$WORK/lat" <<'EOF'
import json, sys
stats = []
text, decoder, index = open(sys.argv[1]).read(), json.JSONDecoder(), 0
while True:
    while index < len(text) and text[index].isspace():
        index += 1
    if index >= len(text):
        break
    try:
        value, index = decoder.raw_decode(text, index)
        stats.append(value["stats"])
    except Exception:
        break
lat = sorted(int(x) for x in open(sys.argv[2]) if x.strip())
def avg(key):
    values = [s.get(key, 0) for s in stats]
    return sum(values) / len(values) if values else 0
codec = stats[-1].get("codec", "?") if stats else "?"
print(f"stream: kbps={avg('kbps'):.0f} fps={avg('fps'):.1f} rtt_ms={avg('rtt_ms'):.0f} codec={codec}")
if lat:
    print(f"capture-to-screen latency: median={lat[len(lat)//2]} ms p95={lat[int(len(lat)*0.95)]} ms frames={len(lat)}")
EOF

[ -n "${TRACE:-}" ] && cat "$WORK/serve.trace"
echo "== idle again after movement (${SECONDS_PHASE}s)"
sleep 3
python3 "$HERE/procstat.py" "$SECONDS_PHASE" "$SERVE:serve" "$VIEWER:viewer"

echo "== clipboard and files"
WAIT_CLIP=$(python3 -c "print(1.5 + $DELAY * 4 / 1000)")
set +e
VIEWER_WIN=$(DISPLAY=:${VIEW_DISPLAY} xdotool search --class niruremote-viewer 2>/dev/null | head -1)
[ -n "$VIEWER_WIN" ] || echo "FAIL  no viewer window found"
printf 'from-the-viewer' | DISPLAY=:${VIEW_DISPLAY} xclip -selection clipboard
DISPLAY=:${VIEW_DISPLAY} xdotool windowfocus "$VIEWER_WIN"
sleep "$WAIT_CLIP"
[ "$(DISPLAY=:${HOST_DISPLAY} timeout 5 xclip -o -selection clipboard 2>/dev/null)" = from-the-viewer ] \
    && echo "ok    viewer clipboard reaches the host on focus" || echo "FAIL  viewer clipboard did not reach the host"
printf 'from-the-host' | DISPLAY=:${HOST_DISPLAY} xclip -selection clipboard
sleep "$WAIT_CLIP"
[ "$(DISPLAY=:${VIEW_DISPLAY} timeout 5 xclip -o -selection clipboard 2>/dev/null)" = from-the-host ] \
    && echo "ok    host clipboard reaches the focused viewer" || echo "FAIL  host clipboard did not reach the viewer"
# A copy made on the client while the viewer already has focus.
printf 'copied-while-focused' | DISPLAY=:${VIEW_DISPLAY} xclip -selection clipboard
sleep "$WAIT_CLIP"
[ "$(DISPLAY=:${HOST_DISPLAY} timeout 5 xclip -o -selection clipboard 2>/dev/null)" = copied-while-focused ] \
    && echo "ok    a copy on the client while the viewer has focus reaches the host" \
    || echo "FAIL  a copy on the client while the viewer has focus did not reach the host"
head -c 3000000 /dev/urandom >"$WORK/payload.bin"
SEND_START=$(date +%s.%N)
if NIRUREMOTE_SSH="$WORK/ssh" "$BIN/niruremote" send 127.0.0.1 "$WORK/payload.bin" 2>"$WORK/send.log" \
    && cmp -s "$WORK/payload.bin" "$EXTRA_DL/niruremote/payload.bin"; then
    echo "ok    niruremote send: 3 MB arrived intact in Downloads/niruremote ($(python3 -c "print(round($(date +%s.%N)-$SEND_START,1))") s)"
else
    echo "FAIL  niruremote send"; cat "$WORK/send.log"; ls -la "$EXTRA_DL" "$EXTRA_DL/niruremote" 2>&1
fi
set -e

kill "$VIEWER" 2>/dev/null || true
for _ in $(seq 1 50); do kill -0 "$SERVE" 2>/dev/null || break; sleep 0.1; done
if kill -0 "$SERVE" 2>/dev/null; then echo "FAIL: serve still running after the viewer quit"; exit 1; fi
echo "serve ended with the viewer: ok"
