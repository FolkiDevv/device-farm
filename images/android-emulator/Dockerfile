# syntax=docker/dockerfile:1
#
# Android emulator with a system image of our choice, adb, and a screen served
# over noVNC. DEVICE picks the device:
#
#   tv    Android TV, for the `android-tv` template
#   play  a phone with Google Play, for the `android-play` template
#
# Build it with build.sh on the node that runs it. The emulator,
# platform-tools and the system images come under the Android Software
# Development Kit License Agreement, which does not allow redistributing
# them, so this image is never published: whoever builds it downloads them
# from Google and accepts that license (ACCEPT_ANDROID_SDK_LICENSE=yes).
#
# Every download is pinned by version and SHA-256. To update, take the new
# archive names from Google's repository manifests
# (https://dl.google.com/android/repository/repository2-3.xml for the emulator
# and platform-tools, .../sys-img/android-tv/sys-img2-3.xml and
# .../sys-img/google_apis_playstore/sys-img2-3.xml for the system images),
# check the SHA-1 they list, and record the SHA-256 here.

ARG DEVICE=tv

# Pinned by digest: update the tag and the digest together.
ARG DEBIAN_IMAGE=debian:trixie-slim@sha256:353279db7fe205451ab3aaf24621c31ce51c344b72fc8a1e9e8003dc03833747

FROM ${DEBIAN_IMAGE} AS sdk
ARG ACCEPT_ANDROID_SDK_LICENSE=no
RUN if [ "$ACCEPT_ANDROID_SDK_LICENSE" != yes ]; then \
        echo "The Android SDK components are licensed under" \
            "https://developer.android.com/studio/terms; read it, then build" \
            "with --build-arg ACCEPT_ANDROID_SDK_LICENSE=yes (build.sh does)." >&2; \
        exit 1; \
    fi
# Emulator 37.3.10 (stable channel).
ARG EMULATOR_ZIP=emulator-linux_x64-16970787.zip
ARG EMULATOR_SHA256=a4405349d8a9c52136ab7861e5331dc40e85574bd91cb8889a298a2ff4c52e26
# platform-tools 37.0.3 (stable channel).
ARG PLATFORM_TOOLS_ZIP=platform-tools_r37.0.3-linux.zip
ARG PLATFORM_TOOLS_SHA256=214548146cadb2ca3508143d8a1d4be4c59de5bb837253e3ede89ed74cf450d1
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl unzip \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /download
RUN set -eu; \
    repo=https://dl.google.com/android/repository; \
    curl -fsSLo emulator.zip "$repo/$EMULATOR_ZIP"; \
    curl -fsSLo platform-tools.zip "$repo/$PLATFORM_TOOLS_ZIP"; \
    printf '%s  %s\n' \
        "$EMULATOR_SHA256" emulator.zip \
        "$PLATFORM_TOOLS_SHA256" platform-tools.zip \
        | sha256sum -c -; \
    mkdir -p /opt/android; \
    unzip -q emulator.zip -d /opt/android; \
    unzip -q platform-tools.zip -d /opt/android; \
    rm -f ./*.zip

FROM sdk AS sdk-tv
# system-images;android-34;android-tv;x86, revision 3: Android 14 TV, the
# newest Android TV image Google publishes for x86 hosts.
ENV SYSTEM_IMAGE_TAG=android-tv \
    SYSTEM_IMAGE_API=android-34 \
    SYSTEM_IMAGE_ZIP=x86-34_r03.zip \
    SYSTEM_IMAGE_SHA256=7c5850e93e565dacdaed6107c56e468c715ff4cad200f4aa0a9c4e182d46dcc4

FROM sdk AS sdk-play
# system-images;android-37.0;google_apis_playstore;x86_64, revision 8: Android
# 17 with the Play Store and Chrome 145.
ENV SYSTEM_IMAGE_TAG=google_apis_playstore \
    SYSTEM_IMAGE_API=android-37.0 \
    SYSTEM_IMAGE_ZIP=x86_64-37.0_r08.zip \
    SYSTEM_IMAGE_SHA256=3886378ca65f04cf2b05bd0e53fb83b74ae0aa674e7da612c21461136051e926

FROM sdk-${DEVICE} AS sdk-device
RUN set -eu; \
    curl -fsSLo system-image.zip \
        "https://dl.google.com/android/repository/sys-img/$SYSTEM_IMAGE_TAG/$SYSTEM_IMAGE_ZIP"; \
    echo "$SYSTEM_IMAGE_SHA256  system-image.zip" | sha256sum -c -; \
    target="/opt/android/system-images/$SYSTEM_IMAGE_API/$SYSTEM_IMAGE_TAG"; \
    mkdir -p "$target"; \
    unzip -q system-image.zip -d "$target"; \
    rm -f system-image.zip

FROM ${DEBIAN_IMAGE}
ARG DEVICE
# Libraries the emulator loads from the system (it bundles the rest), the
# screen: a TigerVNC X server (it serves VNC itself, without polling the
# screen like x11vnc, which could not keep up with the emulator) and noVNC;
# python3 and openssl also run adb-relay.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        libasound2t64 libdbus-1-3 libegl1 libfontconfig1 libgl1 libnss3 \
        libpulse0 libx11-xcb1 libxcb-cursor0 libxcb-icccm4 libxcb-image0 \
        libxcb-keysyms1 libxcb-randr0 libxcb-render-util0 libxcb-shape0 \
        libxcb-xfixes0 libxcb-xinerama0 libxcb-xkb1 libxcomposite1 \
        libxcursor1 libxdamage1 libxi6 libxkbcommon-x11-0 libxkbfile1 \
        libxrandr2 libxtst6 \
        novnc openssl python3 python3-websockify tigervnc-standalone-server \
    && rm -rf /var/lib/apt/lists/* \
    && ln -sf vnc.html /usr/share/novnc/index.html \
    && mkdir -m 1777 -p /tmp/.X11-unix
COPY --from=sdk-device /opt/android /opt/android
ENV ANDROID_HOME=/opt/android \
    ANDROID_SDK_ROOT=/opt/android \
    PATH=/opt/android/platform-tools:/opt/android/emulator:$PATH
# Fail the build, not the first lease, when the emulator misses a library.
RUN cd /opt/android/emulator \
    && missing="$(LD_LIBRARY_PATH=lib64:lib64/qt/lib ldd qemu/linux-x86_64/qemu-system-* \
        | grep 'not found' || true)" \
    && if [ -n "$missing" ]; then echo "$missing" >&2; exit 1; fi

RUN useradd --create-home --uid 1000 --user-group android
COPY --chown=android:android avd/${DEVICE}.ini /home/android/.android/avd/
COPY --chown=android:android avd/${DEVICE}.avd /home/android/.android/avd/${DEVICE}.avd
# Without this the emulator covers the screen with a warning about nested
# virtualization, which is how farm nodes in VMs run it.
COPY --chown=android:android \
    ["config/Emulator.conf", "/home/android/.config/Android Open Source Project/"]
COPY --chmod=755 start.sh /usr/local/bin/start-device
COPY --chmod=755 ready.sh /usr/local/bin/farm-ready
COPY --chmod=755 adb-relay.py /usr/local/bin/adb-relay
ENV DEVICE=${DEVICE} \
    EMULATOR_ADDITIONAL_ARGS="" \
    WEB_VNC=true
# adb for agents: 5037, the adb server (tv), or 5556, the relay (play); see
# start.sh. 6080: noVNC.
EXPOSE 5037 5556 6080
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/start-device"]
