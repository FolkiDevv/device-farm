#!/bin/bash
# Starts the Android emulator and everything around it, then waits. When
# the emulator or the screen exits, the container exits: devices are
# disposable, and the farm ends the lease rather than restart a half-working
# device.
#
# Environment:
#   DEVICE                    the AVD to run, `tv` or `play`; set by the image.
#   WEB_VNC                   "true" (default) for a screen served over noVNC
#                             on port 6080; "false" runs the emulator without
#                             a window, which saves memory.
#   FARM_PASSWORD             the lease secret: password of the user `android`
#                             for VNC. Defaults to NOMAD_ALLOC_ID, which Nomad
#                             makes random for each allocation and the broker
#                             hands to the lease holder as {alloc_id}.
#   EMULATOR_ADDITIONAL_ARGS  extra emulator arguments, such as
#                             "-memory 1536 -cores 4".
#
# Both system images are release builds that require adb authorization, and the
# emulator authorizes only the key of the adb server running next to it.
#
# tv: that server is what agents get. It listens on port 5037 on every
# interface, and clients reach the device through it
# (ADB_SERVER_SOCKET=tcp:<host>:<port>, or adb -H <host> -P <port>).
#
# play: agents get adb-relay on port 5556, which authorizes with that key for
# them, and use `adb connect`. `adb reverse`, which lets the phone reach a web
# server on the agent's machine, only works that way.
set -euo pipefail

if [ "$(id -u)" = 0 ]; then
    # The container's own /dev/kvm node; the host's stays as it is.
    chown android:android /dev/kvm
    if [ "${WEB_VNC:-true}" = true ]; then
        password="${FARM_PASSWORD:-${NOMAD_ALLOC_ID:-}}"
        if [ -z "$password" ]; then
            echo "set FARM_PASSWORD (or run under Nomad, which sets NOMAD_ALLOC_ID)" >&2
            exit 1
        fi
        echo "android:$password" | chpasswd
        unset password
    fi
    # Nothing started from here on sees the secret.
    exec env -u FARM_PASSWORD -u NOMAD_ALLOC_ID -u NOMAD_SHORT_ALLOC_ID \
        setpriv --reuid=android --regid=android --init-groups \
        env HOME=/home/android USER=android "$0" "$@"
fi

# adb commands in this script talk to the server over TCP. A server address
# other than "localhost" also keeps the client from starting a server of its
# own (which would listen on the loopback interface only) while the real one
# is down.
export ADB_SERVER_SOCKET=tcp:127.0.0.1:5037

pids=()
stop() {
    trap - TERM INT
    # Let the emulator close its disk images, then take the rest down.
    adb -s emulator-5554 emu kill >/dev/null 2>&1 || true
    sleep 3
    kill "${pids[@]}" "$adb_server" 2>/dev/null || true
    adb kill-server >/dev/null 2>&1 || true
    wait || true
    exit "${1:-0}"
}
trap "stop 0" TERM INT

# Any client can stop the server (adb kill-server, or an adb of another
# version, which replaces the server with its own). It comes back within a
# second, finds the running emulator, and the device still trusts it: the
# key in ~/.android stays the same.
(
    trap - TERM INT
    while :; do
        env -u ADB_SERVER_SOCKET adb -a nodaemon server || true
        echo "adb server exited; starting it again" >&2
        sleep 1
    done
) &
adb_server=$!
# The server makes its key on first start; the emulator hands that key to the
# device at boot, so the server has to come first.
for _ in $(seq 100); do
    adb version >/dev/null 2>&1 && adb devices >/dev/null 2>&1 && break
    sleep 0.1
done

window_args=(-no-window)
if [ "${WEB_VNC:-true}" = true ]; then
    export DISPLAY=:0
    # VNC listens only on the loopback interface (agents reach it through
    # noVNC) and asks for the user `android` and the lease secret, which PAM
    # checks. VeNCrypt Plain, unlike classic VNC authentication, takes the
    # whole secret rather than its first 8 characters; it sends it
    # unencrypted, as the noVNC page itself is. Every connection comes from
    # noVNC on 127.0.0.1, so the blacklist, which counts failures per client
    # address, would lock the lease holder out after a few wrong passwords
    # from anyone: the secret is far too long to guess, so the blacklist is
    # effectively off. The device's screen at 1:1 (-fixed-scale) plus the
    # emulator's toolbar.
    case "$DEVICE" in
        tv) geometry=1984x1080 ;;
        play) geometry=784x1600 ;;
    esac
    Xvnc :0 -geometry "$geometry" -depth 24 \
        -SecurityTypes Plain -PlainUsers android -PAMService tigervnc \
        -BlacklistThreshold 1000000 \
        -localhost -rfbport 5900 -AlwaysShared -nolisten tcp &
    pids+=($!)
    for _ in $(seq 50); do
        [ -e /tmp/.X11-unix/X0 ] && break
        sleep 0.1
    done
    websockify --web /usr/share/novnc 6080 127.0.0.1:5900 &
    pids+=($!)
    window_args=(-fixed-scale)
fi

if [ "$DEVICE" = play ]; then
    adb-relay 5556 5555 &
    pids+=($!)
fi

# shellcheck disable=SC2086 # extra arguments are split on purpose
emulator "@$DEVICE" "${window_args[@]}" -no-snapshot -no-boot-anim -no-audio \
    -gpu swiftshader_indirect -accel on ${EMULATOR_ADDITIONAL_ARGS:-} &
pids+=($!)

wait -n "${pids[@]}" || true
echo "a device process exited; stopping" >&2
stop 1
