# Functions images/macos/build.sh, images/macos/refresh.sh and images/ios/build.sh share: they run the
# VM being built and put it in place as a reference VM. Sourced, never run. The caller sets lume,
# storage, key (the node's private key) and build (the name of the VM being built).

running=
forced_off=
address=
vm=$build

log() { printf '==> %s\n' "$*"; }

# SSH goes through the system's OpenSSH, never `lume ssh`: Lume's app bundle declares no local
# network use, so macOS silently drops its connections to the VM (NECP, "local network" privacy).
ssh_farm() {
  /usr/bin/ssh -i "$key" -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=no \
    -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=5 -o ServerAliveInterval=15 \
    "farm@$address" "$@"
}

# One field of what Lume knows about the VM last started: vm_detail <key>.
vm_detail() {
  "$lume" get "$vm" --storage "$storage" --format json 2>/dev/null |
    /usr/bin/python3 -I -c '
import json, sys
text = sys.stdin.read()
info = {}
for i, char in enumerate(text):
    if char in "[{":
        try:
            info = json.JSONDecoder().raw_decode(text, i)[0]
            break
        except ValueError:
            pass
if isinstance(info, list):
    info = info[0] if info else {}
print(info.get(sys.argv[1]) or "")
' "$1"
}

# start_vm [VM] [screen]: the VM being built by default, and without a screen unless asked for one
# (native viewer only, with VNC disabled).
start_vm() {
  vm=${1:-$build}
  if [ "${2:-}" = screen ]; then set -- --display native --vnc disabled; else set -- --display none --vnc disabled; fi
  "$lume" run "$vm" --storage "$storage" "$@" \
    --no-audio-device --no-clipboard-device >"$storage/$build.log" 2>&1 &
  running=$!
  address=
  for _ in $(seq 1 120); do
    address=$(vm_detail ipAddress)
    [ -n "$address" ] && break
    sleep 5
  done
  [ -n "$address" ] || { echo "the VM got no address" >&2; exit 1; }
}

# The first boot with farm signed in can take minutes.
wait_farm() {
  for _ in $(seq 1 120); do
    ssh_farm true 2>/dev/null && return 0
    sleep 5
  done
  echo "no SSH as farm at $address" >&2
  exit 1
}

stop_vm() {
  [ -n "$running" ] || return 0
  "$lume" stop "$vm" --storage "$storage" >/dev/null 2>&1 || true
  wait "$running" 2>/dev/null || true
  running=
}

# After a shutdown in the VM: wait for Lume to exit, and stop the VM after two minutes.
wait_off() {
  for _ in $(seq 1 60); do
    kill -0 "$running" 2>/dev/null || break
    sleep 2
  done
  ! kill -0 "$running" 2>/dev/null || forced_off=yes
  stop_vm
}

# The readiness check, as in a lease, but strict: a dialog left open, such as the consent to screen
# capture once it has lapsed, fails it, for every lease would show it.
check_gui() {
  checked=$(ssh_farm '/bin/sh /usr/local/libexec/farm/gui-check.sh') || exit 1
  printf '%s\n' "$checked"
  case $checked in
    *warning:*) echo "a system dialog is open on the VM's screen (see above)" >&2; exit 1 ;;
  esac
}

# same_machine <VM> <its clone>: Lume gives a clone another machine identifier; this gives it back.
# macOS keeps some settings per machine, one of them that Setup Assistant is finished, and an iOS
# runtime is signed for the machine it was downloaded on. Never run the two at the same time.
same_machine() {
  machine=$(vm=$1 && vm_detail machineIdentifier)
  [ -n "$machine" ] || { echo "lume gave no machine identifier for $1" >&2; exit 1; }
  "$lume" set "$2" --storage "$storage" --machine-identifier "$machine"
}

# Replaces the VM named $1 with the built one. The new VM is cloned under a temporary name, then
# swapped with the old one in one step (a VM is its directory, named after it): a failed clone leaves
# the old one, and the build VM for a rerun, in place. The new VM stays the machine that was built.
put_in_place() {
  if "$lume" get "$1" --storage "$storage" >/dev/null 2>&1; then
    log "replacing the earlier $1"
  fi
  "$lume" delete "$1-new" --storage "$storage" --force >/dev/null 2>&1 || true
  "$lume" clone "$build" "$1-new" --source-storage "$storage" --dest-storage "$storage"
  same_machine "$build" "$1-new"
  # The build scripts' marks for a rerun.
  rm -f "$storage/$1-new/.installed" "$storage/$1-new/.set-up" "$storage/$1-new/.xcode"
  if [ -d "$storage/$1" ]; then
    /usr/bin/python3 -I -c '
import ctypes, os, sys
RENAME_SWAP = 2
libc = ctypes.CDLL(None, use_errno=True)
if libc.renamex_np(os.fsencode(sys.argv[1]), os.fsencode(sys.argv[2]), RENAME_SWAP):
    sys.exit("cannot swap the VMs: " + os.strerror(ctypes.get_errno()))
' "$storage/$1-new" "$storage/$1"
    # Now the old one.
    rm -rf "${storage:?}/${1:?}-new"
  else
    mv "$storage/$1-new" "$storage/$1"
  fi
  rm -f "$storage/.$1-new.resize.guard"
  "$lume" delete "$build" --storage "$storage" --force
  rm -f "$storage/$build.log"
}
