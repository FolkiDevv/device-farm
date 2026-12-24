#!/bin/bash
# Readiness check for the broker: prints 1 once Android has booted.
#
# It runs as the user `android` and reaches the device's adb server over TCP:
# with a server address other than "localhost" the adb client never starts a
# server of its own. A server started here before start.sh starts the real
# one would listen on the loopback interface only, and the published adb port
# would stay dead.
set -eu
if [ "$(id -u)" = 0 ]; then
    exec setpriv --reuid=android --regid=android --init-groups \
        env HOME=/home/android USER=android "$0" "$@"
fi
ADB_SERVER_SOCKET=tcp:127.0.0.1:5037 exec adb -s emulator-5554 shell getprop sys.boot_completed
