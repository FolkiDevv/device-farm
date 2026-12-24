# Functions images/macos/build.sh and images/ios/build.sh share: they run the VM being built and put
# it in place as a reference VM. Sourced, never run. The caller sets lume, storage, key (the node's
# private key) and build (the name of the VM being built).

running=
address=

log() { printf '==> %s\n' "$*"; }

# SSH goes through the system's OpenSSH, never `lume ssh`: Lume's app bundle declares no local
# network use, so macOS silently drops its connections to the VM (NECP, "local network" privacy).
ssh_farm() {
  /usr/bin/ssh -i "$key" -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=no \
    -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=5 -o ServerAliveInterval=15 \
    "farm@$address" "$@"
}

# One field of what Lume knows about the VM being built: vm_detail <key>.
vm_detail() {
  "$lume" get "$build" --storage "$storage" --format json 2>/dev/null |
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

start_vm() {
  "$lume" run "$build" --storage "$storage" --display none --vnc disabled \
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
  "$lume" stop "$build" --storage "$storage" >/dev/null 2>&1 || true
  wait "$running" 2>/dev/null || true
  running=
}

# After a shutdown in the VM: wait for Lume to exit, and stop the VM after two minutes.
wait_off() {
  for _ in $(seq 1 60); do
    kill -0 "$running" 2>/dev/null || break
    sleep 2
  done
  stop_vm
}

# Replaces the VM named $1 with the built one. The new VM is cloned under a temporary name, then
# renamed (a VM is its directory, named after it): a failed clone leaves the old one, and the build
# VM for a rerun, in place. The new VM stays the machine that was built (Lume gives a clone another
# machine identifier): an iOS runtime is signed for the machine it was downloaded on.
put_in_place() {
  machine=$(vm_detail machineIdentifier)
  [ -n "$machine" ] || { echo "lume gave no machine identifier for $build" >&2; exit 1; }
  if "$lume" get "$1" --storage "$storage" >/dev/null 2>&1; then
    log "replacing the earlier $1"
  fi
  "$lume" delete "$1-new" --storage "$storage" --force >/dev/null 2>&1 || true
  "$lume" clone "$build" "$1-new" --source-storage "$storage" --dest-storage "$storage"
  "$lume" set "$1-new" --storage "$storage" --machine-identifier "$machine"
  # The build scripts' marks for a rerun.
  rm -f "$storage/$1-new/.installed" "$storage/$1-new/.set-up" "$storage/$1-new/.xcode"
  rm -rf "$storage/$1-old"
  if [ -d "$storage/$1" ]; then
    mv "$storage/$1" "$storage/$1-old"
  fi
  mv "$storage/$1-new" "$storage/$1"
  rm -rf "$storage/$1-old"
  rm -f "$storage/.$1-new.resize.guard"
  "$lume" delete "$build" --storage "$storage" --force
  rm -f "$storage/$build.log"
}
