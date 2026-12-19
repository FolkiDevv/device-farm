#!/bin/bash
# Builds the Windows device image on a farm node; see "Windows" in README.md.
#
#   sudo NOMAD_TOKEN=<token> images/windows/build.sh [--namespace NS] [--tag TAG]
#       [--resume ALLOC]
#
# 1. Runs install.nomad.hcl: dockur/windows downloads Windows 11 from
#    Microsoft and installs it unattended, configured by oem/setup.ps1.
#    About 30 to 60 minutes; the job's `web` port shows the install.
# 2. Compacts the disk and builds localhost/farm-windows:TAG from
#    runtime/Dockerfile: dockur's QEMU, the disk, its UEFI variables and a
#    fresh SSH key that only the image holds.
#
# --resume ALLOC skips the install and continues from a finished install
# allocation (its full id) of an earlier run, whose key is still in WORK_DIR.
#
# Run it as root on the node that will run the leases: the image stays in
# that node's Docker and is never pushed (it holds a Windows installation).
# The token needs submit-job and read-job in the namespace. The install job
# reserves 5 GiB and waits in Nomad's queue while leases fill the node.
#
# Environment: NOMAD_ADDR, NOMAD_CACERT and NOMAD_TOKEN as the nomad CLI takes
# them; NOMAD_DATA_DIR (default /opt/nomad/data); WORK_DIR (default
# /var/lib/farm-windows/build).

set -euo pipefail

# Pinned inputs. A new dockur release changes the QEMU and firmware that
# leases run with: rebuild the image after changing it.
DOCKUR_IMAGE=dockurr/windows:6.06@sha256:16fd7c39a3e48bb946d29c59dc6015942e5b900a1fa5d7e5552053bfc48ee2ea
OPENSSH_URL=https://github.com/PowerShell/Win32-OpenSSH/releases/download/10.4.0.0p1-Preview/OpenSSH-Win64-v10.4.0.0.msi
OPENSSH_SHA256=788d8643464a01eb63640a2fd746f9ed23d106b5a901a35f88dc8cd40e446ac9
WINDOWS_VERSION=11

here=$(cd "$(dirname "$0")" && pwd)
namespace=${NOMAD_NAMESPACE:-default}
tag=$(date -u +%Y%m%d)
data_dir=${NOMAD_DATA_DIR:-/opt/nomad/data}
work=${WORK_DIR:-/var/lib/farm-windows/build}
job=windows-image-install
timeout_minutes=180
resume=

while [ $# -gt 0 ]; do
    case $1 in
        --namespace) namespace=$2; shift 2 ;;
        --tag) tag=$2; shift 2 ;;
        --resume) resume=$2; shift 2 ;;
        *) echo "usage: $0 [--namespace NS] [--tag TAG] [--resume ALLOC]" >&2; exit 2 ;;
    esac
done
image=localhost/farm-windows:$tag

log() { printf '%s build: %s\n' "$(date +%H:%M:%S)" "$*"; }
die() { log "$*" >&2; exit 1; }

[ "$(id -u)" = 0 ] || die "run as root: the build reads Nomad's allocation directory"
command -v nomad >/dev/null || die "nomad CLI missing"
command -v docker >/dev/null || die "docker missing"
[ -n "${NOMAD_TOKEN:-}" ] || die "NOMAD_TOKEN is not set"
[ -c /dev/kvm ] || die "/dev/kvm missing: this node cannot run Windows"

install -d -m 0700 "$work"

# The ISO and the installed disk (in the allocation directory), the compacted
# copy and the image layer: about 70 GiB at the peak.
for dir in "$data_dir" /var/lib/docker "$work"; do
    free=$(df -BG --output=avail "$dir" | tail -1 | tr -dc 0-9)
    ((free >= 80)) || die "$dir has ${free}G free; the build needs about 80G"
done

# The newest allocation of the job, as "id status".
alloc_state() {
    nomad job allocs -namespace "$namespace" -json "$job" |
        jq -r 'sort_by(.CreateTime) | last | select(.) | "\(.ID) \(.ClientStatus)"'
}

if [ -n "$resume" ]; then
    [ -f "$work/admin_key" ] || die "no key from the earlier run in $work"
    alloc=$resume
    log "continuing from allocation $alloc"
else
    rm -rf "${work:?}"/*
    ssh-keygen -q -t ed25519 -N '' -C "farm-windows-$tag" -f "$work/admin_key"
    # Only for the install: every lease sets its own password.
    password=$(tr -dc A-Za-z0-9 </dev/urandom | head -c 24)

    log "installing Windows (job $job in namespace $namespace)"
    nomad job run -detach \
        -var "namespace=$namespace" \
        -var "image=$DOCKUR_IMAGE" \
        -var "windows_version=$WINDOWS_VERSION" \
        -var "password=$password" \
        -var "admin_public_key=$(cat "$work/admin_key.pub")" \
        -var "openssh_url=$OPENSSH_URL" \
        -var "openssh_sha256=$OPENSSH_SHA256" \
        "$here/install.nomad.hcl" >/dev/null

    alloc=
    deadline=$((SECONDS + timeout_minutes * 60))
    while :; do
        read -r alloc status < <(alloc_state) || status=queued
        case $status in
            complete) break ;;
            failed | lost) die "the install failed: nomad alloc status -namespace $namespace $alloc" ;;
        esac
        ((SECONDS < deadline)) || die "no finished install after $timeout_minutes minutes ($status)"
        if [ -n "$alloc" ] && [ -z "${shown:-}" ] && [ "$status" = running ]; then
            port=$(nomad alloc status -namespace "$namespace" -json "$alloc" |
                jq -r '.AllocatedResources.Shared.Ports[] | select(.Label == "web") | "\(.HostIP):\(.Value)"')
            log "install running in allocation $alloc; watch it at http://$port/"
            shown=1
        fi
        sleep 30
    done
fi

storage=$data_dir/alloc/$alloc/install/local/storage
[ -f "$storage/data.qcow2" ] || die "no disk in $storage"
for file in windows.rom windows.vars windows.mac; do
    [ -f "$storage/$file" ] || die "no $file in $storage"
done

log "compacting the disk"
docker run --rm --entrypoint qemu-img \
    -v "$storage:/in:ro" -v "$work:/out" "$DOCKUR_IMAGE" \
    convert -O qcow2 -o cluster_size=65536 /in/data.qcow2 /out/disk.qcow2
cp "$storage/windows.rom" "$work/code.fd"
cp "$storage/windows.vars" "$work/vars.fd"
cp "$storage/windows.mac" "$work/mac"
cp "$here/runtime/farm-windows" "$here/runtime/farm-windows-ready" "$work/"

log "building $image"
docker build -q --build-arg "BASE=$DOCKUR_IMAGE" --target runtime \
    -f "$here/runtime/Dockerfile" -t "$image" -t localhost/farm-windows:current "$work" >/dev/null

# The image has them now. The allocation directory goes when Nomad collects
# the job; the ISO and the raw install go now.
nomad job stop -namespace "$namespace" -purge "$job" >/dev/null || :
rm -rf "${storage:?}"/* "${work:?}"/*
log "done: $image ($(docker image inspect -f '{{.Size}}' "$image" | numfmt --to=iec))"
log "also tagged localhost/farm-windows:current, the template's default; pin \"$image\" in windows.vars.hcl to keep it"
