#!/usr/bin/env bash
# End-to-end test of niruremote-desktop on a real host, in private displays.
#
#   desktop/tests/desktop-e2e.sh [path/to/niruremote-desktop] [DISPLAYS]
#
# DISPLAYS is the X display range the test may use (default 630-659). The test
# never touches any other display. It needs the Xorg dummy driver (or Xvfb
# for the fixed-size part), dbus-daemon and xrandr; NIRUWM is used when
# installed, otherwise the session is a plain test window.
# Host notifications are off (NIRUREMOTE_NOTIFY=off) so the owner's screen
# is never disturbed.
set -uo pipefail

BIN=${1:-$(dirname "$0")/../../target/release/niruremote-desktop}
RANGE=${2:-630-659}
BIN=$(readlink -f "$BIN")
WORK=$(mktemp -d "${TMPDIR:-/tmp}/nrd-e2e.XXXXXX")
export NIRUREMOTE_DESKTOP_DISPLAYS=$RANGE NIRUREMOTE_NOTIFY=off
export NIRUREMOTE_DESKTOP_CONFIG=$WORK/desktop.toml
PASS=0
FAIL=0
HOLDERS=()

ok() { PASS=$((PASS + 1)); printf 'ok    %s\n' "$*"; }
bad() { FAIL=$((FAIL + 1)); printf 'FAIL  %s\n' "$*"; }
check() { local what=$1; shift; if "$@"; then ok "$what"; else bad "$what"; fi; }
json() { python3 -c 'import json,sys; d=json.load(sys.stdin); print(eval(sys.argv[1], {}, {"d": d}))' "$1"; }

cleanup() {
    for pid in "${HOLDERS[@]}"; do kill "$pid" 2>/dev/null; done
    "$BIN" stop all >/dev/null 2>&1
    rm -rf "$WORK"
}
trap cleanup EXIT

# NRD_SESSION=/path/to/niruwm-session tests another session script.
config() {
    printf '%s\n' "$@" > "$NIRUREMOTE_DESKTOP_CONFIG"
    [ -z "${NRD_SESSION:-}" ] || printf 'session = "%s"\n' "$NRD_SESSION" >> "$NIRUREMOTE_DESKTOP_CONFIG"
}

marked_left() {
    local id=$1 n=0 pid
    for pid in $(pgrep -u "$(id -u)"); do
        tr '\0' '\n' 2>/dev/null < "/proc/$pid/environ" | grep -qx "NIRUREMOTE_DESKTOP=$id" && n=$((n + 1))
    done
    echo "$n"
}

cleaned_up() {
    local id=$1 display=$2
    [ "$(marked_left "$id")" = 0 ] &&
        [ ! -e "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/niruremote-desktop/$id" ] &&
        [ ! -e "/tmp/.X${display#:}-lock" ] && [ ! -e "/tmp/.X11-unix/X${display#:}" ]
}

xenv() { DISPLAY=$DISPLAY_T XAUTHORITY=$XAUTH_T "$@"; }

wait_wm() {
    local i
    for i in $(seq 1 100); do
        xenv xprop -root _NET_SUPPORTING_WM_CHECK 2>/dev/null | grep -q 'window id' && return 0
        sleep 0.2
    done
    return 1
}

window_exists() { xenv xwininfo -id "$1" >/dev/null 2>&1; }

session=niruwm-session
command -v niruwm-session >/dev/null 2>&1 || [ -x "$HOME/.local/bin/niruwm-session" ] || session=
TESTWIN=
for candidate in xlogo xclock xmessage xterm niruterm kitty; do
    command -v "$candidate" >/dev/null 2>&1 && { TESTWIN=$candidate; break; }
done

echo "== niruremote-desktop e2e: $("$BIN" --version), displays $RANGE, session ${session:-none}, test window ${TESTWIN:-none}"

# 1. start, wait for the window manager
config 'idle_timeout = "never"' 'lock_on_detach = false' 'max_desktops = 1'
START=$(date +%s.%N)
OUT=$("$BIN" start --size 1280x720 --json) || { bad "start"; exit 1; }
END=$(date +%s.%N)
ID=$(json 'd["id"]' <<<"$OUT")
DISPLAY_T=$(json 'd["display"]' <<<"$OUT")
XAUTH_T=$(json 'd["xauthority"]' <<<"$OUT")
ok "start $ID on $DISPLAY_T ($(json 'd["backend"]' <<<"$OUT")) in $(python3 -c "print(round($END-$START,2))") s"
check "size 1280x720" test "$(xenv xdpyinfo | awk '/dimensions/{print $2}')" = 1280x720
check "audio sink reported" test "$(json 'd["audio"]["sink"] if d["audio"] else ""' <<<"$OUT")" = niruremote-desktop
if [ -n "$session" ]; then
    check "window manager up" wait_wm
fi
check "listed" grep -q "$ID" <<<"$("$BIN" list --json)"

# 2. a window, then attach with a holder and a new size
WIN=
if [ -n "$TESTWIN" ]; then
    xenv "$TESTWIN" >/dev/null 2>&1 &
    for _ in $(seq 1 50); do
        WIN=$(xenv xwininfo -root -tree 2>/dev/null | awk -v n="$TESTWIN" 'tolower($0) ~ tolower(n) {print $1; exit}')
        [ -n "$WIN" ] && break
        sleep 0.2
    done
    check "test window $TESTWIN mapped ($WIN)" test -n "$WIN"
fi
sleep 600 & HOLDER=$!; HOLDERS+=("$HOLDER")
OUT=$("$BIN" attach "$ID" --pid "$HOLDER" --size 1600x900 --json)
check "attach marks attached" test "$(json 'd["attached"]' <<<"$OUT")" = True
check "attach resizes to 1600x900" test "$(xenv xdpyinfo | awk '/dimensions/{print $2}')" = 1600x900

# 3. the holder ends: detach by itself; windows stay
kill "$HOLDER"; sleep 1
check "holder exit detaches" test "$("$BIN" list --json | json 'd[0]["attached"]')" = False
[ -n "$WIN" ] && check "window intact after detach" window_exists "$WIN"

# 4. re-attach at another size; windows still there
sleep 600 & HOLDER=$!; HOLDERS+=("$HOLDER")
"$BIN" attach --pid "$HOLDER" --size 1920x1080 --json >/dev/null
check "re-attach resizes to 1920x1080" test "$(xenv xdpyinfo | awk '/dimensions/{print $2}')" = 1920x1080
[ -n "$WIN" ] && check "window intact after re-attach" window_exists "$WIN"
if command -v xwd >/dev/null 2>&1; then
    xenv xwd -root -silent > "$WORK/shot.xwd"
    check "capture (xwd) is $(stat -c %s "$WORK/shot.xwd") bytes" test "$(stat -c %s "$WORK/shot.xwd")" -gt 8000000
fi
check "odd size is rounded to even" bash -c "'$BIN' resize 1367x769 >/dev/null && test \"\$(DISPLAY=$DISPLAY_T XAUTHORITY=$XAUTH_T xdpyinfo | awk '/dimensions/{print \$2}')\" = 1366x768"

# 5. the limit: start refuses, start --attach attaches the existing one
check "second start refused at max_desktops=1" bash -c "! '$BIN' start --json >/dev/null 2>&1"
check "start --attach reuses $ID" test "$("$BIN" start --attach --pid 0 --json | json 'd["id"]')" = "$ID"

# 6. resource use while idle
SUP=$("$BIN" list --json | json 'd[0]["supervisor_pid"]')
PIDS=$( { echo "$SUP"; for pid in $(pgrep -u "$(id -u)"); do
    tr '\0' '\n' 2>/dev/null < "/proc/$pid/environ" | grep -qx "NIRUREMOTE_DESKTOP=$ID" && echo "$pid"
done; } | sort -u)
RSS=0; PSS=0
for pid in $PIDS; do
    RSS=$((RSS + $(awk '/^VmRSS/{print $2}' "/proc/$pid/status" 2>/dev/null || echo 0)))
    PSS=$((PSS + $(awk '/^Pss:/{print $2}' "/proc/$pid/smaps_rollup" 2>/dev/null || echo 0)))
done
echo "info  idle desktop, $(echo "$PIDS" | wc -l) processes: PSS $((PSS / 1024)) MiB (RSS sum $((RSS / 1024)) MiB)"
W1=$(awk '/voluntary_ctxt_switches/{s+=$2} END{print s}' "/proc/$SUP/status")
sleep 10
W2=$(awk '/voluntary_ctxt_switches/{s+=$2} END{print s}' "/proc/$SUP/status")
# The supervisor sleeps in poll(-1); it wakes only to reap processes the
# session leaves behind (it is their subreaper) and for requests.
echo "info  supervisor wakeups in 10 idle s: $((W2 - W1))"
echo "info  per process:"
for pid in $PIDS; do
    printf '        %6s KiB PSS  %s\n' "$(awk '/^Pss:/{print $2}' "/proc/$pid/smaps_rollup" 2>/dev/null)" \
        "$(tr '\0\n' '  ' 2>/dev/null < "/proc/$pid/cmdline" | cut -c1-70)"
done | sort -k1 -n -r

# 7. stop: everything gone
"$BIN" stop "$ID" >/dev/null
check "stop cleans up (processes, runtime dir, X lock/socket)" cleaned_up "$ID" "$DISPLAY_T"

# 8. idle timeout
config 'idle_timeout = "8s"' 'lock_on_detach = false'
OUT=$("$BIN" start --size 800x600 --json)
ID=$(json 'd["id"]' <<<"$OUT"); D2=$(json 'd["display"]' <<<"$OUT")
for _ in $(seq 1 60); do cleaned_up "$ID" "$D2" 2>/dev/null && break; sleep 0.5; done
check "idle timeout (8 s) stops a detached desktop" cleaned_up "$ID" "$D2"

# 9. kill -9 of the supervisor: nothing survives, list cleans up
config 'idle_timeout = "never"' 'lock_on_detach = false'
OUT=$("$BIN" start --size 800x600 --json)
ID=$(json 'd["id"]' <<<"$OUT"); D3=$(json 'd["display"]' <<<"$OUT")
SUP=$(json 'd["supervisor_pid"]' <<<"$OUT")
sleep 3
kill -9 "$SUP"; sleep 2
"$BIN" list >/dev/null
check "kill -9 of the supervisor leaves nothing after list" cleaned_up "$ID" "$D3"

# 10. Xvfb fallback: fixed size, resize refused with a hint
if command -v Xvfb >/dev/null 2>&1; then
    config 'idle_timeout = "never"' 'server = "xvfb"' 'audio = false'
    OUT=$("$BIN" start --size 1024x768 --json)
    ID=$(json 'd["id"]' <<<"$OUT"); D4=$(json 'd["display"]' <<<"$OUT")
    check "xvfb backend" test "$(json 'd["backend"]' <<<"$OUT")" = xvfb
    check "xvfb refuses resize" bash -c "! '$BIN' resize $ID 1280x720 2>/dev/null"
    "$BIN" stop "$ID" >/dev/null
    check "xvfb stop cleans up" cleaned_up "$ID" "$D4"
fi

echo "== $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
