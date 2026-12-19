#!/bin/bash
# Starts the desktop (TigerVNC display :0 with an XFCE session), noVNC and
# sshd, then waits. When any of them exits, the container exits: devices are
# disposable, and the farm ends the lease rather than restart a half-working
# desktop.
#
# Environment:
#   FARM_PASSWORD    password of the user `farm`. Defaults to NOMAD_ALLOC_ID,
#                    which Nomad makes random for each allocation and the
#                    broker hands to the lease holder as {alloc_id}: every
#                    lease has its own password, and none is built into the
#                    image.
#   SCREEN_GEOMETRY  desktop size, 1920x1080 by default.
set -euo pipefail

password="${FARM_PASSWORD:-${NOMAD_ALLOC_ID:-}}"
if [ -z "$password" ]; then
    echo "set FARM_PASSWORD (or run under Nomad, which sets NOMAD_ALLOC_ID)" >&2
    exit 1
fi
echo "farm:$password" | chpasswd
unset password FARM_PASSWORD

# Host keys of this container only.
ssh-keygen -A -q
mkdir -p /run/sshd

as_farm() {
    setpriv --reuid=farm --regid=farm --init-groups \
        env HOME=/home/farm USER=farm LOGNAME=farm SHELL=/bin/bash "$@"
}

pids=()
stop() {
    trap - TERM INT
    kill "${pids[@]}" 2>/dev/null || true
    wait || true
    exit "${1:-0}"
}
trap "stop 0" TERM INT

# VNC only on the loopback interface: agents reach it through noVNC.
as_farm Xvnc :0 -geometry "${SCREEN_GEOMETRY:-1920x1080}" -depth 24 \
    -SecurityTypes None -localhost -rfbport 5900 -AlwaysShared -nolisten tcp &
pids+=($!)
for _ in $(seq 50); do
    [ -e /tmp/.X11-unix/X0 ] && break
    sleep 0.1
done

as_farm env DISPLAY=:0 dbus-launch --exit-with-session startxfce4 &
pids+=($!)
as_farm websockify --web /usr/share/novnc 6080 localhost:5900 &
pids+=($!)
/usr/sbin/sshd -D -e &
pids+=($!)

wait -n "${pids[@]}" || true
echo "a desktop process exited; stopping" >&2
stop 1
