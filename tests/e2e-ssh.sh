#!/bin/bash
# End-to-end test of protocol v2 over a real SSH connection.
#
#   tests/e2e-ssh.sh [--delay MS] [--bin DIR] [--seconds N]
#
# Everything runs inside a private user and network namespace: a private
# sshd on the namespace's loopback (key-only, forced `niruremote gate`
# command), two private Xvfb displays (:600 host, :601 viewer), and with
# --delay a netem qdisc on that loopback (MS each way, so the RTT is 2*MS).
# No real interface, display or SSH configuration is touched.
#
# Prints idle and streaming CPU/wake-ups for serve and viewer, kbps, fps,
# RTT and capture-to-screen latency (both ends share the monotonic clock).
set -euo pipefail

DELAY=0
SECONDS_PHASE=10
BIN="$(cd "$(dirname "$0")/.." && pwd)/target/release"
HERE="$(cd "$(dirname "$0")" && pwd)"
while [ $# -gt 0 ]; do
    case "$1" in
        --delay) DELAY="$2"; shift 2 ;;
        --bin) BIN="$2"; shift 2 ;;
        --seconds) SECONDS_PHASE="$2"; shift 2 ;;
        --inside) shift; INSIDE=1 ;;
        *) echo "unknown argument $1" >&2; exit 2 ;;
    esac
done

if [ -z "${INSIDE:-}" ]; then
    exec unshare --user --map-current-user --net --keep-caps \
        "$0" --inside --delay "$DELAY" --bin "$BIN" --seconds "$SECONDS_PHASE"
fi

for tool in Xvfb xterm xdotool /usr/sbin/sshd ssh-keygen python3; do
    command -v "$tool" >/dev/null || { echo "missing $tool" >&2; exit 2; }
done

WORK="$(mktemp -d /tmp/niruremote-e2e.XXXXXX)"
PIDS=()
cleanup() {
    for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
    wait 2>/dev/null || true
    rm -rf "$WORK"
}
trap cleanup EXIT

ip link set lo up
if [ "$DELAY" -gt 0 ]; then
    tc qdisc add dev lo root netem delay "${DELAY}ms"
fi

# Private sshd: key only, forced gate command, loopback of this namespace.
ssh-keygen -q -t ed25519 -N '' -f "$WORK/host_key"
ssh-keygen -q -t ed25519 -N '' -f "$WORK/client_key"
PORT=2222
cat >"$WORK/sshd_config" <<EOF
Port $PORT
ListenAddress 127.0.0.1
HostKey $WORK/host_key
AuthorizedKeysFile $WORK/authorized_keys
PidFile $WORK/sshd.pid
UsePAM no
StrictModes no
PasswordAuthentication no
KbdInteractiveAuthentication no
AllowTcpForwarding no
X11Forwarding no
EOF
printf 'command="env NIRUREMOTE_DISPLAY=:600 NIRUREMOTE_NOTIFY=off NIRUREMOTE_TRACE_FILE=%s/serve.trace %s/niruremote gate",restrict %s\n' \
    "$WORK" "$BIN" "$(cat "$WORK/client_key.pub")" >"$WORK/authorized_keys"
printf '[127.0.0.1]:%s %s\n' "$PORT" "$(cut -d' ' -f1,2 "$WORK/host_key.pub")" >"$WORK/known_hosts"
/usr/sbin/sshd -D -e -f "$WORK/sshd_config" 2>"$WORK/sshd.log" &
PIDS+=($!)
cat >"$WORK/ssh" <<EOF
#!/bin/sh
exec ssh -F /dev/null -i $WORK/client_key -o IdentitiesOnly=yes -o IdentityAgent=none \
    -o UserKnownHostsFile=$WORK/known_hosts -p $PORT "\$@"
EOF
chmod +x "$WORK/ssh"

Xvfb :600 -screen 0 1920x1080x24 -nolisten tcp >/dev/null 2>&1 &
PIDS+=($!)
Xvfb :601 -screen 0 1600x1000x24 -nolisten tcp >/dev/null 2>&1 &
PIDS+=($!)
sleep 1
# A still terminal with some text, the window that will move later.
DISPLAY=:600 xterm -geometry 90x30+100+100 -title e2e-moving \
    -e sh -c 'ls -la /usr/bin | head -28; exec sleep 3600' &
PIDS+=($!)
sleep 1
WINDOW=$(DISPLAY=:600 xdotool search --name e2e-moving | head -1)

NIRUREMOTE_SSH="$WORK/ssh" NIRUREMOTE_TRACE=1 DISPLAY=:601 \
    "$BIN/niruremote-viewer" --host 127.0.0.1 --name e2e --kind screen --timeout 10 \
    >"$WORK/viewer.log" 2>&1 &
VIEWER=$!
PIDS+=($VIEWER)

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

echo "== moving window (${SECONDS_PHASE}s)"
: >"$WORK/stats"
DISPLAY=:600 python3 "$HERE/xmove.py" "$WINDOW" "$((SECONDS_PHASE + 1))" &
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

kill "$VIEWER" 2>/dev/null || true
for _ in $(seq 1 50); do kill -0 "$SERVE" 2>/dev/null || break; sleep 0.1; done
if kill -0 "$SERVE" 2>/dev/null; then echo "FAIL: serve still running after the viewer quit"; exit 1; fi
echo "serve ended with the viewer: ok"
