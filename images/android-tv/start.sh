#!/bin/bash
# Starts the Android TV emulator and everything around it, then waits. When
# any part exits, the container exits: devices are disposable, and the farm
# ends the lease rather than restart a half-working device.
#
# Environment:
#   WEB_VNC                   "true" (default) for a screen served over noVNC
#                             on port 6080; "false" runs the emulator without
#                             a window, which saves memory.
#   EMULATOR_ADDITIONAL_ARGS  extra emulator arguments, such as
#                             "-memory 3072 -cores 4".
#
# The TV system image is a release build that requires adb authorization, and
# the emulator authorizes only the key of the adb server running next to it.
# So that server is what agents get: it listens on port 5037 on every
# interface, and clients reach the device through it
# (ADB_SERVER_SOCKET=tcp:<host>:<port>, or adb -H <host> -P <port>).
set -euo pipefail

if [ "$(id -u)" = 0 ]; then
    # The container's own /dev/kvm node; the host's stays as it is.
    chown android:android /dev/kvm
    exec setpriv --reuid=android --regid=android --init-groups \
        env HOME=/home/android USER=android "$0" "$@"
fi

pids=()
stop() {
    trap - TERM INT
    # Let the emulator close its disk images, then take the rest down.
    adb -s emulator-5554 emu kill >/dev/null 2>&1 || true
    sleep 3
    kill "${pids[@]}" 2>/dev/null || true
    wait || true
    exit "${1:-0}"
}
trap "stop 0" TERM INT

# The server makes its key on first start; the emulator hands that key to
# the device at boot, so the server has to come first.
adb -a start-server

window_args=(-no-window)
if [ "${WEB_VNC:-true}" = true ]; then
    export DISPLAY=:0
    # VNC only on the loopback interface: agents reach it through noVNC.
    # The TV screen at 1:1 (-fixed-scale) plus the emulator's toolbar.
    Xvnc :0 -geometry 1984x1080 -depth 24 -SecurityTypes None -localhost \
        -rfbport 5900 -AlwaysShared -nolisten tcp &
    pids+=($!)
    for _ in $(seq 50); do
        [ -e /tmp/.X11-unix/X0 ] && break
        sleep 0.1
    done
    websockify --web /usr/share/novnc 6080 127.0.0.1:5900 &
    pids+=($!)
    window_args=(-fixed-scale)
fi

# shellcheck disable=SC2086 # extra arguments are split on purpose
emulator @tv "${window_args[@]}" -no-snapshot -no-boot-anim -no-audio \
    -gpu swiftshader_indirect -accel on ${EMULATOR_ADDITIONAL_ARGS:-} &
pids+=($!)

wait -n "${pids[@]}" || true
echo "a device process exited; stopping" >&2
stop 1
