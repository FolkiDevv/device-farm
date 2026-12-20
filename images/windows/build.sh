#!/bin/bash
# Builds the Windows device image on a farm node; see "Windows" in README.md.
#
#   sudo NOMAD_TOKEN=<token> images/windows/build.sh [--namespace NS] [--tag TAG]
#       [--no-snapshot] [--resume]
#
# 1. Runs install.nomad.hcl: dockur/windows downloads Windows 11 from
#    Microsoft and installs it unattended, configured by oem/setup.ps1, which
#    reports success or failure on the job's log. The disk is copied out of
#    the still running job, which is then stopped.
# 2. Builds localhost/farm-windows:TAG from runtime/Dockerfile: dockur's
#    QEMU, the disk, its UEFI variables and a fresh SSH key that only the
#    image holds. Also tags it :current.
# 3. Unless --no-snapshot, runs capture.nomad.hcl: boots the image once, lets
#    Windows settle and saves the VM, which runtime/Dockerfile.snapshot adds
#    as a layer: leases then resume it instead of booting.
# 4. Prints the node metadata that lets jobs/windows.nomad.hcl run here.
#
# --resume skips the install and reuses the disk and key an earlier build
# left in WORK_DIR when it failed after the install.
#
# Run it as root on the node that will run the leases: the image stays in
# that node's Docker and is never pushed (it holds a Windows installation).
# The token needs submit-job and read-job in the namespace. The jobs reserve
# 5 GiB (install) and 4.5 GiB (capture) and wait in Nomad's queue while
# leases fill the node. One build runs at a time per namespace: the script
# refuses to start while an earlier build's job is still there, and stops
# and purges its own jobs however it ends.
#
# Environment: NOMAD_ADDR, NOMAD_CACERT and NOMAD_TOKEN as the nomad CLI takes
# them; NOMAD_DATA_DIR (default /opt/nomad/data); WORK_DIR (default
# /var/lib/farm-windows/build), a directory for this script alone.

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
resume=false

log() { printf '%s build: %s\n' "$(date +%H:%M:%S)" "$*" >&2; }
die() { log "$*"; exit 1; }

while [ $# -gt 0 ]; do
    case $1 in
        --namespace) namespace=$2; shift 2 ;;
        --tag) tag=$2; shift 2 ;;
        --no-snapshot) snapshot=false; shift ;;
        --resume) resume=true; shift ;;
        *)
            echo "usage: $0 [--namespace NS] [--tag TAG] [--no-snapshot] [--resume]" >&2
            exit 2
            ;;
    esac
done
[[ $tag =~ ^[A-Za-z0-9][A-Za-z0-9_.-]*$ ]] || die "--tag is not a Docker tag: $tag"
image=localhost/farm-windows:$tag

[ "$(id -u)" = 0 ] || die "run as root: the build reads Nomad's allocation directory"
command -v nomad >/dev/null || die "nomad CLI missing"
command -v docker >/dev/null || die "docker missing"
command -v jq >/dev/null || die "jq missing"
[ -n "${NOMAD_TOKEN:-}" ] || die "NOMAD_TOKEN is not set"
[ -c /dev/kvm ] || die "/dev/kvm missing: this node cannot run Windows"
# Both jobs run on this node: their results land in its allocation directory.
# Its ID from the client's own state, which needs no agent rights on the token.
node=$(cat "$data_dir/client/client-id") || die "no Nomad client in $data_dir"

# The build only ever deletes these files in WORK_DIR, never the directory.
[[ $work == /* && $work != / ]] || die "WORK_DIR must be an absolute path other than /: $work"
work_files=(admin_key admin_key.pub disk.qcow2 code.fd vars.fd mac farm-windows farm-windows-ready)
clear_work() { (cd "$work" && rm -f -- "${work_files[@]}"); }
install -d -m 0700 "$work"

# The ISO and the installed disk (in the allocation directory), its copy and
# the image layers: about 70 GiB at the peak; without the install (--resume)
# the image layers and the saved VM, about 25 GiB. The jobs keep running
# until their files are copied, so Nomad's garbage collector never takes them.
need=80
! $resume || need=30
for dir in "$data_dir" /var/lib/docker "$work"; do
    free=$(df -BG --output=avail "$dir" | tail -1 | tr -dc 0-9)
    ((free >= need)) || die "$dir has ${free}G free; the build needs about ${need}G"
done

# Jobs this run submitted: stopped and purged however the script ends, so a
# failed build neither holds the node's memory nor leaves its job behind.
started=()
cleanup() {
    local rc=$? job
    for job in "${started[@]}"; do
        nomad job stop -namespace "$namespace" -purge "$job" >/dev/null 2>&1 || :
    done
    if ((rc != 0)) && ((${#started[@]})); then
        log "stopped and purged ${started[*]}"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Submits a job file from images/windows (the install job reads oem/ with
# file(), which resolves against the working directory) and sets job_index
# to the new job's index: only allocations created after it are this run's.
start_job() {
    local job=$1 status
    shift
    if status=$(nomad job inspect -namespace "$namespace" -json "$job" 2>/dev/null | jq -r .Status); then
        [ "$status" = dead ] ||
            die "$job is $status in $namespace: another build is running, or one was killed;" \
                "stop it with: nomad job stop -namespace $namespace -purge $job"
        nomad job stop -namespace "$namespace" -purge "$job" >/dev/null
    fi
    started+=("$job")
    (cd "$here" && nomad job run -detach -var "namespace=$namespace" -var "node=$node" "$@" >/dev/null)
    job_index=$(nomad job inspect -namespace "$namespace" -json "$job" | jq -r .CreateIndex)
}

# Waits until this run's allocation of a job runs and `$3 ALLOC` succeeds,
# and prints the allocation's id. `$4 ALLOC`, if given, runs once when the
# allocation starts.
wait_alloc() {
    local job=$1 minutes=$2 ready=$3 started_hook=${4:-} alloc status seen=
    local deadline=$((SECONDS + minutes * 60))
    while :; do
        read -r alloc status < <(
            nomad job allocs -namespace "$namespace" -json "$job" |
                jq -r --argjson index "$job_index" '
                    [.[] | select(.CreateIndex > $index)] | sort_by(.CreateIndex) | last
                    | select(.) | "\(.ID) \(.ClientStatus)"'
        ) || status=queued
        case $status in
            running)
                [[ $alloc =~ ^[0-9a-f-]{36}$ ]] || die "unexpected allocation id: $alloc"
                if [ -z "$seen" ]; then
                    log "$job runs in allocation $alloc"
                    [ -z "$started_hook" ] || "$started_hook" "$alloc"
                    seen=1
                fi
                if "$ready" "$alloc"; then
                    echo "$alloc"
                    return 0
                fi
                ;;
            complete | failed | lost)
                die "$job ended ($status) without a result: nomad alloc status -namespace $namespace $alloc"
                ;;
        esac
        ((SECONDS < deadline)) || die "$job is not done after $minutes minutes ($status)"
        sleep 15
    done
}

install_done() { [ -f "$data_dir/alloc/$1/install/local/storage/farm-exit" ]; }
# A socket only the user who ran sudo can open, which ssh -L forwards: a TCP
# port on the node would show the screen to every local user.
install_screen() {
    local who=${SUDO_USER:-root} home
    home=$(getent passwd "$who" | cut -d: -f6) || home=/root
    log "to watch the screen, on the node: sudo socat" \
        "UNIX-LISTEN:$home/farm-windows-vnc.sock,mode=600,user=$who,fork" \
        "UNIX-CONNECT:$data_dir/alloc/$1/install/local/storage/vnc.sock;" \
        "then on your machine: ssh -L 5900:$home/farm-windows-vnc.sock $who@<node>" \
        "and VNC to 127.0.0.1:5900"
}
# The end of the install's log: the job, and its log with it, goes once the
# script exits.
install_tail() {
    local stream
    for stream in stdout stderr; do
        log "last lines of the install's $stream:"
        cat "$data_dir/alloc/$1/alloc/logs/install.$stream."* 2>/dev/null |
            sed 's/\x1b\[[0-9;]*m//g' | tr -d '\r' | tail -n 15 >&2 || :
    done
}
capture_done() { [ -f "$data_dir/alloc/$1/alloc/capture/done" ]; }

if $resume; then
    for file in admin_key disk.qcow2 code.fd vars.fd mac; do
        [ -f "$work/$file" ] || die "--resume: no $file in $work from an earlier build"
    done
    log "reusing the disk and key in $work"
else
    clear_work
    ssh-keygen -q -t ed25519 -N '' -C "farm-windows-$tag" -f "$work/admin_key"

    log "installing Windows: about 40 minutes once the job runs"
    start_job windows-image-install \
        -var "image=$DOCKUR_IMAGE" \
        -var "windows_version=$WINDOWS_VERSION" \
        -var "admin_public_key=$(cat "$work/admin_key.pub")" \
        -var "openssh_url=$OPENSSH_URL" \
        -var "openssh_sha256=$OPENSSH_SHA256" \
        install.nomad.hcl
    alloc=$(wait_alloc windows-image-install 180 install_done install_screen)
    storage=$data_dir/alloc/$alloc/install/local/storage

    code=$(cat "$storage/farm-exit")
    [ "$code" = 0 ] || { install_tail "$alloc"; die "dockur exited with code $code"; }
    # setup.ps1's line on the serial console, which is the task's stdout.
    status=$(cat "$data_dir/alloc/$alloc/alloc/logs/install.stdout."* | tr -d '\r' |
        grep -ao 'farm-setup: .*' | tail -n 1 || :)
    case $status in
        'farm-setup: ok') log "oem/setup.ps1 configured Windows" ;;
        'farm-setup: failed: '*) die "oem/setup.ps1 failed: ${status#farm-setup: failed: }" ;;
        *) install_tail "$alloc"; die "oem/setup.ps1 did not report" ;;
    esac
    for file in data.qcow2 windows.rom windows.vars windows.mac; do
        [ -f "$storage/$file" ] || die "no $file in $storage"
    done

    log "copying the disk out, compacted"
    docker run --rm --entrypoint qemu-img \
        -v "$storage:/in:ro" -v "$work:/out" "$DOCKUR_IMAGE" \
        convert -O qcow2 /in/data.qcow2 /out/disk.qcow2
    cp "$storage/windows.rom" "$work/code.fd"
    cp "$storage/windows.vars" "$work/vars.fd"
    cp "$storage/windows.mac" "$work/mac"
    nomad job stop -namespace "$namespace" -purge windows-image-install >/dev/null
    # The ISO and the installed disk, now rather than when Nomad collects them.
    rm -rf -- "$storage"
fi

log "building $image"
cp "$here/runtime/farm-windows" "$here/runtime/farm-windows-ready" "$work/"
docker build -q --build-arg "BASE=$DOCKUR_IMAGE" \
    -f "$here/runtime/Dockerfile" -t "$image" "$work" >/dev/null

if $snapshot; then
    log "booting the image once to save the running VM"
    docker tag "$image" "$image-boot"
    start_job windows-image-capture -var "image=$image-boot" capture.nomad.hcl
    alloc=$(wait_alloc windows-image-capture 120 capture_done)
    capture=$data_dir/alloc/$alloc/alloc/capture
    for file in snapshot.qcow2 state state.env; do
        [ -f "$capture/$file" ] || die "no $file in $capture"
    done
    docker build -q --build-arg "BASE=$image-boot" \
        -f "$here/runtime/Dockerfile.snapshot" -t "$image" "$capture" >/dev/null
    nomad job stop -namespace "$namespace" -purge windows-image-capture >/dev/null
    rm -rf -- "$capture"
    # Only the tag: its layers are the new image's lower ones. The job's
    # container holds it until Docker has removed the container.
    for _ in $(seq 30); do
        docker rmi "$image-boot" >/dev/null 2>&1 && break
        sleep 2
    done
    ! docker image inspect "$image-boot" >/dev/null 2>&1 ||
        log "$image-boot is still tagged; untag it with: docker rmi $image-boot"
fi

clear_work
docker tag "$image" localhost/farm-windows:current
log "done: $image, also tagged :current ($(docker image inspect -f '{{.Size}}' "$image" | numfmt --to=iec))"
# The template runs only on nodes that name their image and the CPU it was
# saved on; a token with node write rights sets both.
cpu=$(sed -n 's/^model name[[:space:]]*: //p' /proc/cpuinfo | head -n 1)
log "let leases use it:"
printf "nomad node meta apply -node-id %s farm_windows_image=%q farm_windows_cpu=%q\n" \
    "$node" "$image" "$cpu"
