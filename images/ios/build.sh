#!/bin/sh
# Builds the reference VM of the `ios` template, on the macOS node that runs it: the reference VM of
# the `macos` template (images/macos/build.sh) plus Xcode and a booted-once iOS Simulator.
#
#   images/ios/build.sh --lume <lume binary> --storage <VM directory> --key <private key> \
#     --xcode <Xcode_NN_Apple_silicon.xip> [--from macos-base] [--name ios-base] [--disk 110] \
#     [--device "iPhone 17"]
#
# Xcode comes from https://developer.apple.com/download/all/, which asks for an Apple Account:
# download it yourself (version 26 or newer, one that runs on the reference VM's macOS). Building
# accepts the Xcode license in your name, and the VM holds Apple's software: never publish it.
#
# Run it as the node's user (the one the Nomad client runs as), not with sudo, while no `macos` or
# `ios` lease runs. It clones the `macos` reference VM (--from), grows the clone's disk to --disk GB
# (the file takes only what is written) and boots it. Signed in as `farm` with the node's key, it:
#
# - installs Xcode (xip checks Apple's signature), accepts its license and downloads the iOS runtime
#   that Xcode names;
# - installs Node.js and agent-device, which reads and drives the simulator's screen;
# - replaces Xcode's simulators with one, `farm`, of the type --device, boots it once, so that
#   leases skip iOS's first-boot work, and builds agent-device's test runner for it.
#
# Then it shuts the VM down and replaces the VM named --name with it; leases started before keep
# their clones. The template sets each lease's password, memory and vCPUs.
set -eu
# macOS tools only, as in images/macos/build.sh.
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH

node_version=26.15.1
node_sha256=61736b6519adcc3142aba5a7cffe0763cd750f96b58a27ea4c95f109d9fe6515
agent_device_version=0.22.12

lume=
storage=
key=
xcode=
from=macos-base
name=ios-base
disk=110
device="iPhone 17"
while [ $# -gt 0 ]; do
  case $1 in
    --lume) lume=$2; shift 2 ;;
    --storage) storage=$2; shift 2 ;;
    --key) key=$2; shift 2 ;;
    --xcode) xcode=$2; shift 2 ;;
    --from) from=$2; shift 2 ;;
    --name) name=$2; shift 2 ;;
    --disk) disk=$2; shift 2 ;;
    --device) device=$2; shift 2 ;;
    *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
done
[ -n "$lume" ] && [ -n "$storage" ] && [ -n "$key" ] && [ -n "$xcode" ] ||
  { echo "usage: build.sh --lume <lume> --storage <dir> --key <private key> --xcode <Xcode.xip> [--from N] [--name N] [--disk GB] [--device TYPE]" >&2; exit 2; }
[ "$(uname -s)/$(uname -m)" = Darwin/arm64 ] || { echo "needs macOS on Apple silicon" >&2; exit 1; }
[ -f "$xcode" ] || { echo "no Xcode archive at $xcode" >&2; exit 1; }
[ -f "$key" ] || { echo "no key at $key; images/macos/build.sh makes it" >&2; exit 1; }
[ -f "$storage/$from/config.json" ] ||
  { echo "no VM $from in $storage; build it with images/macos/build.sh" >&2; exit 1; }

build="$name-build"
. "$(dirname "$0")/../macos/vm.sh"
cleanup() {
  status=$?
  stop_vm
  if [ "$status" != 0 ]; then
    echo "build failed; the half-built VM $build is left in $storage for a look or a rerun (lume delete $build --storage $storage --force)" >&2
  fi
}
trap cleanup EXIT

# A half-built VM is reused when it was made for the same archive: Xcode is not copied again.
if [ "$(cat "$storage/$build/.xcode" 2>/dev/null)" = "$(basename "$xcode")" ]; then
  log "reusing the half-built $build"
else
  if "$lume" get "$build" --storage "$storage" >/dev/null 2>&1; then
    log "deleting an earlier half-built $build"
    # Lume refuses to delete a VM whose disk resize was cut short.
    rm -f "$storage/$build/resize.lock.json"
    "$lume" delete "$build" --storage "$storage" --force
  fi
  log "cloning $from, growing the disk to ${disk}GB"
  "$lume" clone "$from" "$build" --source-storage "$storage" --dest-storage "$storage"
  same_machine "$from" "$build"
  # No backup: the original is the reference VM this one was cloned from.
  "$lume" set "$build" --storage "$storage" --cpu 4 --memory 8GB
  "$lume" set "$build" --storage "$storage" --disk-size "${disk}GB" --no-backup
  basename "$xcode" >"$storage/$build/.xcode"
fi

log "booting $build"
start_vm
wait_farm

if ssh_farm '[ -d /Applications/Xcode.app ]'; then
  log "Xcode is already in the VM"
else
  log "copying and expanding $(basename "$xcode") (minutes)"
  ssh_farm 'rm -rf ~/xcode && mkdir ~/xcode && cat >~/xcode/Xcode.xip' <"$xcode"
  # xip refuses an archive whose signature does not verify.
  ssh_farm 'set -e
cd ~/xcode
xip --expand Xcode.xip >/dev/null
rm Xcode.xip
sudo mv Xcode*.app /Applications/Xcode.app
cd && rm -rf ~/xcode'
fi

log "setting up Xcode, downloading the iOS runtime (about 8 GB)"
ssh_farm 'set -e
sudo xcode-select -s /Applications/Xcode.app
sudo xcodebuild -license accept
sudo xcodebuild -runFirstLaunch >/dev/null
# Else running tests asks for a password on the screen.
sudo DevToolsSecurity -enable >/dev/null
xcodebuild -version
# On a rerun the runtime is there already, and downloading it again is an error.
xcrun simctl runtime list | grep -q "^iOS .*(Ready)" ||
  xcodebuild -downloadPlatform iOS -architectureVariant arm64 >/tmp/platform.log 2>&1 ||
  { tail -c 2000 /tmp/platform.log >&2; exit 1; }'

log "installing Node.js $node_version and agent-device $agent_device_version"
ssh_farm "set -e
cd /tmp
curl -fsSo node.tar.gz https://nodejs.org/dist/v$node_version/node-v$node_version-darwin-arm64.tar.gz
echo '$node_sha256  node.tar.gz' | shasum -a 256 -c - >/dev/null
sudo mkdir -p /usr/local
sudo tar -xzf node.tar.gz -C /usr/local --strip-components 1 --no-same-owner
rm node.tar.gz
# SSH commands get no /usr/local/bin otherwise: zsh reads this file in every session.
echo 'export PATH=/usr/local/bin:\$PATH' | sudo tee /etc/zshenv >/dev/null
sudo env PATH=/usr/local/bin:\$PATH npm install -g --no-fund --no-audit agent-device@$agent_device_version >/dev/null"

log "making the simulator: $device"
# agent-device writes to files here, so that its daemon cannot hold the SSH session open.
ssh_farm "set -e
xcrun simctl shutdown all
xcrun simctl delete all
xcrun simctl create farm '$device'
xcrun simctl runtime dyld_shared_cache update --all || echo 'the runtime cache was not updated; first starts of apps are slower' >&2
xcrun simctl bootstatus farm -b
agent-device prepare ios-runner --platform ios --timeout 900000 </dev/null >/tmp/runner.log 2>&1 ||
  { cat /tmp/runner.log >&2; exit 1; }
xcrun simctl shutdown farm"

log "checking: the simulator boots again, Safari starts, the screen can be read"
ssh_farm 'set -e
xcrun simctl bootstatus farm -b >/dev/null
xcrun simctl launch farm com.apple.mobilesafari
agent-device open com.apple.mobilesafari --platform ios </dev/null >/tmp/check.log 2>&1 ||
  { cat /tmp/check.log >&2; exit 1; }
agent-device screenshot /tmp/check.png --platform ios </dev/null >/tmp/check.log 2>&1 ||
  { cat /tmp/check.log >&2; exit 1; }
[ -s /tmp/check.png ]
agent-device close </dev/null >/dev/null 2>&1 || true
rm -f /tmp/check.png /tmp/check.log
xcrun simctl shutdown farm'
ios_version=$(ssh_farm "xcrun simctl list runtimes | sed -n 's/^iOS \([0-9.]*\) .*/\1/p' | tail -1")
ssh_farm 'sudo shutdown -h now' || true
wait_off

put_in_place "$name"
log "done: $name in $storage; for ios.vars.hcl: ios_version = \"$ios_version\", simulator = \"$device\""
