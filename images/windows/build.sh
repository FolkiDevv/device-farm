#!/bin/bash
# Builds the Windows device image on a farm node; see "Windows" in README.md.
#
#   sudo NOMAD_TOKEN=<token> images/windows/build.sh [--namespace NS] [--tag TAG]
#       [--no-snapshot] [--resume ALLOC]
#
# 1. Runs install.nomad.hcl: dockur/windows downloads Windows 11 from
#    Microsoft and installs it unattended, configured by oem/setup.ps1. The
#    job's `web` port shows the install.
# 2. Compacts the disk and builds localhost/farm-windows:TAG from
#    runtime/Dockerfile: dockur's QEMU, the disk, its UEFI variables and a
#    fresh SSH key that only the image holds. Also tags it :current, the
#    template's default.
# 3. Unless --no-snapshot, runs capture.nomad.hcl: boots the image once, lets
#    Windows settle and saves the VM, which runtime/Dockerfile.snapshot adds
#    as a layer: leases then resume it instead of booting.
#
# --resume ALLOC skips the install and continues from a finished install
# allocation (its full id) of an earlier run, whose key is still in WORK_DIR.
#
# Run it as root on the node that will run the leases: the image stays in
# that node's Docker and is never pushed (it holds a Windows installation).
# The token needs submit-job and read-job in the namespace. The jobs reserve
# 5 GiB (install) and 4.5 GiB (capture) and wait in Nomad's queue while
# leases fill the node.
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
snapshot=true
resume=

while [ $# -gt 0 ]; do
    case $1 in
        --namespace) namespace=$2; shift 2 ;;
        --tag) tag=$2; shift 2 ;;
        --no-snapshot) snapshot=false; shift ;;
        --resume) resume=$2; shift 2 ;;
        *)
            echo "usage: $0 [--namespace NS] [--tag TAG] [--no-snapshot] [--resume ALLOC]" >&2
            exit 2
            ;;
    esac
done
image=localhost/farm-windows:$tag

log() { printf '%s build: %s\n' "$(date +%H:%M:%S)" "$*"; }
die() { log "$*" >&2; exit 1; }

[ "$(id -u)" = 0 ] || die "run as root: the build reads Nomad's allocation directory"
command -v nomad >/dev/null || die "nomad CLI missing"
command -v docker >/dev/null || die "docker missing"
command -v jq >/dev/null || die "jq missing"
[ -n "${NOMAD_TOKEN:-}" ] || die "NOMAD_TOKEN is not set"
[ -c /dev/kvm ] || die "/dev/kvm missing: this node cannot run Windows"
# Both jobs run on this node: their results land in its allocation directory.
# Its ID from the client's own state, which needs no agent rights on the token.
node=$(cat "$data_dir/client/client-id") || die "no Nomad client in $data_dir"

install -d -m 0700 "$work"

# The ISO and the installed disk (in the allocation directory), the compacted
# copy and the image layer: about 70 GiB at the peak.
for dir in "$data_dir" /var/lib/docker "$work"; do
    free=$(df -BG --output=avail "$dir" | tail -1 | tr -dc 0-9)
    ((free >= 80)) || die "$dir has ${free}G free; the build needs about 80G"
done

# Waits until the newest allocation of a job has finished, and prints its id.
# Logs the address of the port labelled `web` once, if the job has one.
wait_job() {
    local job=$1 minutes=$2 alloc status shown= port
    local deadline=$((SECONDS + minutes * 60))
    while :; do
        read -r alloc status < <(
            nomad job allocs -namespace "$namespace" -json "$job" |
                jq -r 'sort_by(.CreateTime) | last | select(.) | "\(.ID) \(.ClientStatus)"'
        ) || status=queued
        case $status in
            complete) echo "$alloc"; return 0 ;;
            failed | lost) die "$job failed: nomad alloc status -namespace $namespace $alloc" ;;
        esac
        ((SECONDS < deadline)) || die "$job has not finished after $minutes minutes ($status)"
        if [ "$status" = running ] && [ -z "$shown" ]; then
            port=$(nomad alloc status -namespace "$namespace" -json "$alloc" |
                jq -r '.AllocatedResources.Shared.Ports[]? | select(.Label == "web") | "\(.HostIP):\(.Value)"')
            [ -n "$port" ] && log "$job runs in allocation $alloc; the screen is at http://$port/" >&2
            shown=1
        fi
        sleep 30
    done
}

if [ -n "$resume" ]; then
    [ -f "$work/admin_key" ] || die "no key from the earlier run in $work"
    alloc=$resume
    log "continuing from allocation $alloc"
else
    rm -rf "${work:?}"/*
    ssh-keygen -q -t ed25519 -N '' -C "farm-windows-$tag" -f "$work/admin_key"
    # Only for the install: every lease sets its own password.
    # tr dies of SIGPIPE when head has enough, which pipefail would report.
    password=$(LC_ALL=C tr -dc A-Za-z0-9 </dev/urandom | head -c 24 || :)
    ((${#password} == 24)) || die "could not generate the install password"

    log "installing Windows: about 30 to 60 minutes"
    # The job reads oem/ with file(), which resolves against the working
    # directory.
    (cd "$here" && nomad job run -detach \
        -var "namespace=$namespace" \
        -var "node=$node" \
        -var "image=$DOCKUR_IMAGE" \
        -var "windows_version=$WINDOWS_VERSION" \
        -var "password=$password" \
        -var "admin_public_key=$(cat "$work/admin_key.pub")" \
        -var "openssh_url=$OPENSSH_URL" \
        -var "openssh_sha256=$OPENSSH_SHA256" \
        install.nomad.hcl >/dev/null)
    alloc=$(wait_job windows-image-install 180)
fi

storage=$data_dir/alloc/$alloc/install/local/storage
for file in data.qcow2 windows.rom windows.vars windows.mac; do
    [ -f "$storage/$file" ] || die "no $file in $storage"
done

log "compacting the disk"
docker run --rm --entrypoint qemu-img \
    -v "$storage:/in:ro" -v "$work:/out" "$DOCKUR_IMAGE" \
    convert -O qcow2 /in/data.qcow2 /out/disk.qcow2
cp "$storage/windows.rom" "$work/code.fd"
cp "$storage/windows.vars" "$work/vars.fd"
cp "$storage/windows.mac" "$work/mac"
cp "$here/runtime/farm-windows" "$here/runtime/farm-windows-ready" "$work/"

log "building $image"
docker build -q --build-arg "BASE=$DOCKUR_IMAGE" \
    -f "$here/runtime/Dockerfile" -t "$image" "$work" >/dev/null
# The image has them now. The allocation directory goes when Nomad collects
# the job; the ISO and the installed disk go now.
nomad job stop -namespace "$namespace" -purge windows-image-install >/dev/null 2>&1 || :
rm -rf "${storage:?}"/* "${work:?}"/*

if $snapshot; then
    log "booting the image once to save the running VM"
    docker tag "$image" "$image-boot"
    nomad job run -detach \
        -var "namespace=$namespace" \
        -var "node=$node" \
        -var "image=$image-boot" \
        "$here/capture.nomad.hcl" >/dev/null
    alloc=$(wait_job windows-image-capture 120)
    capture=$data_dir/alloc/$alloc/alloc/capture
    for file in snapshot.qcow2 state state.env; do
        [ -f "$capture/$file" ] || die "no $file in $capture"
    done
    docker build -q --build-arg "BASE=$image-boot" \
        -f "$here/runtime/Dockerfile.snapshot" -t "$image" "$capture" >/dev/null
    # Only the tag: its layers are the new image's lower ones.
    docker rmi "$image-boot" >/dev/null
    nomad job stop -namespace "$namespace" -purge windows-image-capture >/dev/null 2>&1 || :
    rm -rf "${capture:?}"
fi

docker tag "$image" localhost/farm-windows:current
log "done: $image, also tagged :current ($(docker image inspect -f '{{.Size}}' "$image" | numfmt --to=iec))"
log "pin \"$image\" in windows.vars.hcl to keep it when the next build moves :current"
