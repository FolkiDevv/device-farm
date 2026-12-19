#!/bin/bash
# Readiness check for the broker: prints 1 once the desktop session runs and
# SSH and noVNC accept connections.
set -eu
DISPLAY=:0 xdpyinfo >/dev/null 2>&1
pgrep -x xfwm4 >/dev/null
for port in 22 6080; do
    exec 3<>"/dev/tcp/127.0.0.1/$port"
    exec 3>&-
done
echo 1
