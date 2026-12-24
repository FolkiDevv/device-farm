#!/bin/sh
# Saves a signed-in Google account in the node's `android-play` image, so that
# every lease starts with it. Chrome installs a web app as a real app (a
# WebAPK) only through Google Play, and Play installs nothing without an
# account.
#
#   LISTEN=<address>:<port> images/android-emulator/sign-in.sh start [TAG]
#   images/android-emulator/sign-in.sh save [TAG]
#
# `start` boots the image and prints an address and a password for its screen
# (noVNC, unencrypted: LISTEN, 127.0.0.1:6080 by default, belongs on a trusted
# network only). Sign in there, in the Play Store; let Play update Chrome and
# turn off its automatic updates, or every lease starts with downloads. Then
# `save` shuts the device down and puts it into TAG.
#
# Use an account made for this and nothing else: whoever leases the device
# holds it. The image now contains the account's credentials: like any image
# with Android SDK components, never push it.
#
# TAG defaults to localhost/device-farm-android-play:local. The image as
# build.sh made it stays as <TAG>-unsigned, and `start` always begins from it,
# so signing in again replaces the account.
set -eu

action="${1:-}"
tag="${2:-localhost/device-farm-android-play:local}"
unsigned="$tag-unsigned"
name=farm-android-play-sign-in

device() {
    docker exec -u android -e ADB_SERVER_SOCKET=tcp:127.0.0.1:5037 "$name" \
        adb -s emulator-5554 "$@"
}

case "$action" in
    start)
        # build.sh leaves an image without the label under TAG: that is the
        # new base. A signed-in TAG has the label, and its base is kept.
        signed="$(docker image inspect --format '{{index .Config.Labels "farm.signed-in"}}' "$tag")"
        [ "$signed" = true ] || docker tag "$tag" "$unsigned"
        FARM_PASSWORD="$(cat /proc/sys/kernel/random/uuid)"
        export FARM_PASSWORD
        # A sign-in that was never saved.
        docker rm --force "$name" >/dev/null 2>&1 || true
        docker run --detach --name "$name" --device /dev/kvm \
            --env FARM_PASSWORD --env WEB_VNC=true \
            --publish "${LISTEN:-127.0.0.1:6080}:6080" "$unsigned" >/dev/null
        echo "open http://${LISTEN:-127.0.0.1:6080}/?autoconnect=true"
        echo "user android, password $FARM_PASSWORD"
        echo "sign in, then run: $0 save $tag"
        ;;
    save)
        if ! device shell dumpsys account | grep -q 'Account {.*type=com.google}'; then
            echo "no Google account on the device yet; nothing saved" >&2
            exit 1
        fi
        # The device writes its data out as it shuts down, and the container
        # ends with the emulator. adb fails when the device goes away under
        # it; whether it did is what `docker wait` tells.
        device shell svc power shutdown || true
        if ! timeout 90 docker wait "$name" >/dev/null; then
            echo "the device did not shut down; nothing saved" >&2
            exit 1
        fi
        docker commit --change 'ENV FARM_PASSWORD=' --change 'LABEL farm.signed-in=true' \
            "$name" "$tag" >/dev/null
        docker rm "$name" >/dev/null
        echo "saved $tag"
        ;;
    *)
        echo "usage: $0 start|save [TAG]" >&2
        exit 2
        ;;
esac
