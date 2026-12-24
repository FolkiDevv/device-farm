#!/bin/sh
# Builds an Android emulator image on the node that runs it:
#
#   ACCEPT_ANDROID_SDK_LICENSE=yes images/android-emulator/build.sh tv|play [TAG]
#
# TAG defaults to localhost/device-farm-android-<device>:local, the default
# image of the template `android-<device>`. Keep the localhost/ prefix and a
# tag other than "latest": Nomad then uses the local image and never tries to
# pull it, and a node without it fails the lease at once instead of pulling a
# stranger's image.
#
# The image bundles the Android emulator, platform-tools and an Android system
# image, which Google licenses under the Android Software Development Kit
# License Agreement (https://developer.android.com/studio/terms). That license
# does not allow redistributing them, so the image is never published, and
# building it accepts the license on behalf of the node's operator: read it
# first.
#
# The build downloads 1.5 GB (tv) or 2.8 GB (play) and needs about 15 GB of
# free disk; the image takes about 10 GB.
set -eu

device="${1:-}"
case "$device" in
    tv | play) ;;
    *)
        echo "usage: $0 tv|play [TAG]" >&2
        exit 2
        ;;
esac
tag="${2:-localhost/device-farm-android-$device:local}"
if [ "${ACCEPT_ANDROID_SDK_LICENSE:-}" != yes ]; then
    echo "The image contains Android SDK components licensed under" >&2
    echo "https://developer.android.com/studio/terms. Read the license, then" >&2
    echo "run again with ACCEPT_ANDROID_SDK_LICENSE=yes." >&2
    exit 1
fi
docker build --pull --build-arg ACCEPT_ANDROID_SDK_LICENSE=yes \
    --build-arg "DEVICE=$device" --tag "$tag" "$(dirname "$0")"
echo "built $tag"
