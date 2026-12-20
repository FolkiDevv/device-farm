# syntax=docker/dockerfile:1
#
# Linux desktop for the `linux-desktop` template: an XFCE session on a
# TigerVNC display, served over noVNC, and SSH for the agent. The user `farm`
# has passwordless sudo: the container is disposable, and agents install what
# their change needs.

# Pinned by digest: update the tag and the digest together.
ARG DEBIAN_IMAGE=debian:trixie-slim@sha256:353279db7fe205451ab3aaf24621c31ce51c344b72fc8a1e9e8003dc03833747

FROM ${DEBIAN_IMAGE}
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        xfce4-session xfwm4 xfce4-panel xfdesktop4 xfce4-settings \
        xfce4-terminal thunar mousepad adwaita-icon-theme fonts-dejavu-core \
        dbus-x11 x11-utils x11-xserver-utils xdotool scrot \
        tigervnc-standalone-server novnc python3-websockify \
        openssh-server sudo ca-certificates curl less nano procps \
    && rm -rf /var/lib/apt/lists/* \
    && ln -sf vnc.html /usr/share/novnc/index.html \
    && mkdir -m 1777 -p /tmp/.X11-unix \
    # Each container makes its own host keys at start.
    && rm -f /etc/ssh/ssh_host_*
RUN useradd --create-home --shell /bin/bash --uid 1000 --user-group farm \
    && echo 'farm ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/farm \
    && chmod 0440 /etc/sudoers.d/farm \
    # SSH sessions see the desktop's display.
    && echo 'DISPLAY=:0' >> /etc/environment
COPY sshd.conf /etc/ssh/sshd_config.d/farm.conf
COPY --chmod=755 start.sh /usr/local/bin/start-device
COPY --chmod=755 ready.sh /usr/local/bin/farm-ready
# 22: SSH; 6080: noVNC.
EXPOSE 22 6080
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/start-device"]
