#!/bin/sh
# Builds the Android TV image on the node that runs it:
#
#   ACCEPT_ANDROID_SDK_LICENSE=yes images/android-tv/build.sh [TAG]
#
# TAG defaults to localhost/device-farm-android-tv:local, the template's
# default image. Keep the localhost/ prefix and a tag other than "latest":
# Nomad then uses the local image and never tries to pull it, and a node
# without it fails the lease at once instead of pulling a stranger's image.
#
# The image bundles the Android emulator, platform-tools and an Android TV
# system image, which Google licenses under the Android Software Development
# Kit License Agreement (https://developer.android.com/studio/terms). That
# license does not allow redistributing them, so the image is never
# published, and building it accepts the license on behalf of the node's
# operator: read it first.
#
# The build downloads about 1.5 GB and needs about 15 GB of free disk; the
# image takes about 10 GB.
set -eu

tag="${1:-localhost/device-farm-android-tv:local}"
if [ "${ACCEPT_ANDROID_SDK_LICENSE:-}" != yes ]; then
    echo "The image contains Android SDK components licensed under" >&2
    echo "https://developer.android.com/studio/terms. Read the license, then" >&2
    echo "run again with ACCEPT_ANDROID_SDK_LICENSE=yes." >&2
    exit 1
fi
docker build --pull --build-arg ACCEPT_ANDROID_SDK_LICENSE=yes \
    --tag "$tag" "$(dirname "$0")"
echo "built $tag"
