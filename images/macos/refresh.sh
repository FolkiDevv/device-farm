#!/bin/sh
# Keeps the reference VM of the `macos` template able to capture its screen, on the node that runs it.
#
#   images/macos/refresh.sh --lume <lume binary> --storage <VM directory> --key <private key> \
#     [--name macos-base] [--wait 7200]
#
# macOS lets Cua Driver capture the screen for about 30 days after the owner's consent, and counts
# again from a capture. Leases are clones, so their captures do not count for the reference VM: this
# script boots a copy of it, runs the readiness check there, which captures, shuts the copy down and
# puts it in place of the reference VM in one step. On any failure the reference VM stays as it was.
#
# Made for a schedule: run it every two weeks as the node's user, in that user's session, as the
# Nomad client runs. It takes the node's VM lock, waiting up to --wait seconds for a running lease to
# end; a lease placed meanwhile waits for the script. It exits with 0 only when the VM was refreshed;
# run it again after a failure. When the consent has lapsed, only the owner can give it again:
# build.sh.
set -eu
# macOS tools only, as in build.sh.
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH

lume=
storage=
key=
name=macos-base
wait=7200
while [ $# -gt 0 ]; do
  case $1 in
    --lume) lume=$2; shift 2 ;;
    --storage) storage=$2; shift 2 ;;
    --key) key=$2; shift 2 ;;
    --name) name=$2; shift 2 ;;
    --wait) wait=$2; shift 2 ;;
    *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
done
[ -n "$lume" ] && [ -n "$storage" ] && [ -n "$key" ] ||
  { echo "usage: refresh.sh --lume <lume> --storage <dir> --key <private key> [--name N] [--wait SECONDS]" >&2; exit 2; }
[ -f "$storage/$name/config.json" ] || { echo "no VM $name in $storage" >&2; exit 1; }

build="$name-refresh"
. "$(dirname "$0")/vm.sh"

# The lock the templates' task holds while its VM exists. Lume inherits it, so a VM that outlives
# this script still keeps leases away.
exec 9>>"$storage/.farm-vm.lock"
lockf -s -t "$wait" 9 || { echo "REFRESH FAILED: a lease still holds the node's VM; $name is as it was" >&2; exit 1; }

cleanup() {
  status=$?
  stop_vm
  [ ! -d "$storage/$build" ] || "$lume" delete "$build" --storage "$storage" --force >/dev/null 2>&1 || true
  rm -f "${storage:?}/${build:?}.log" "${storage:?}/.${build:?}.resize.guard"
  [ "$status" = 0 ] ||
    echo "REFRESH FAILED: $name was not refreshed; once the consent to screen capture has lapsed, leases show its prompt until the owner builds the VM again (build.sh)" >&2
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

log "booting a copy of $name"
[ ! -d "$storage/$build" ] || "$lume" delete "$build" --storage "$storage" --force
"$lume" clone "$name" "$build" --source-storage "$storage" --dest-storage "$storage"
same_machine "$name" "$build"
start_vm
wait_farm
log "capturing the screen"
check_gui
ssh_farm 'sudo shutdown -h now' || true
wait_off
[ -z "$forced_off" ] || { echo "the VM did not shut down by itself" >&2; exit 1; }
put_in_place "$name"
log "done: $name can capture its screen for about 30 days more"
