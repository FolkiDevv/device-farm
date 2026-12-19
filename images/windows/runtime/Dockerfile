# syntax=docker/dockerfile:1
#
# The Windows device image that jobs/windows.nomad.hcl runs: QEMU and the
# UEFI firmware of the dockur/windows image that installed Windows, the
# installed disk and its UEFI variables, and farm-windows to run one lease.
#
# build.sh builds it on the node, from a context it assembles; it is never
# pushed anywhere (the disk holds a Windows installation).

ARG BASE
FROM ${BASE} AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends openssh-client \
    && rm -rf /var/lib/apt/lists/*
COPY --chmod=0755 farm-windows farm-windows-ready /usr/local/bin/
COPY --chmod=0600 admin_key /opt/farm/windows/admin_key
# The UEFI firmware, its variables and the network card's address from the
# install.
COPY --chmod=0444 code.fd vars.fd mac /opt/farm/windows/
# The reference disk: the largest layer, and the one leases only read.
COPY --chmod=0444 disk.qcow2 /opt/farm/windows/disk.qcow2
EXPOSE 22 3389
ENTRYPOINT ["/usr/bin/tini", "-s", "--", "/usr/local/bin/farm-windows"]

# Optional second stage (build.sh --snapshot): the disk after one boot and
# the VM's memory at the moment SSH answered, so that leases resume instead
# of booting.
FROM runtime AS snapshot
COPY --chmod=0444 snapshot.qcow2 state state.env /opt/farm/windows/
