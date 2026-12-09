# shellcheck shell=bash
# Shared setup for the end-to-end tests, sourced inside the private user
# and network namespace. Needs DELAY, RATE, BIN; uses EXTRA_ENV (extra
# VAR=value words for the host side; @WORK@ becomes $WORK). Sets WORK, PIDS and the ssh wrapper
# $WORK/ssh (used through NIRUREMOTE_SSH).

# Displays (override to keep parallel test runs apart).
HOST_DISPLAY=${HOST_DISPLAY:-600}
VIEW_DISPLAY=${VIEW_DISPLAY:-601}
DESKTOP_DISPLAYS=${DESKTOP_DISPLAYS:-610-619}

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
# netem on the namespace's loopback: DELAY each way, RATE kbit/s each way.
NETEM=()
[ "$DELAY" -gt 0 ] && NETEM+=(delay "${DELAY}ms")
[ "$RATE" -gt 0 ] && NETEM+=(rate "${RATE}kbit" limit 1000)
if [ ${#NETEM[@]} -gt 0 ]; then
    tc qdisc add dev lo root netem "${NETEM[@]}"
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
printf 'command="env NIRUREMOTE_DISPLAY=:%s NIRUREMOTE_NOTIFY=off NIRUREMOTE_TRACE_FILE=%s/serve.trace %s %s/niruremote gate",restrict %s\n' \
    "$HOST_DISPLAY" "$WORK" "${EXTRA_ENV//@WORK@/$WORK}" "$BIN" "$(cat "$WORK/client_key.pub")" >"$WORK/authorized_keys"
printf '[127.0.0.1]:%s %s\n' "$PORT" "$(cut -d' ' -f1,2 "$WORK/host_key.pub")" >"$WORK/known_hosts"
/usr/sbin/sshd -D -e -f "$WORK/sshd_config" 2>"$WORK/sshd.log" &
PIDS+=($!)
cat >"$WORK/ssh" <<EOF
#!/bin/sh
exec ssh -F /dev/null -i $WORK/client_key -o IdentitiesOnly=yes -o IdentityAgent=none \
    -o UserKnownHostsFile=$WORK/known_hosts -p $PORT "\$@"
EOF
chmod +x "$WORK/ssh"
