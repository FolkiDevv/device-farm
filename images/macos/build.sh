#!/bin/sh
# Builds the reference VM of the `macos` template with Lume, on the macOS node that runs it.
#
#   images/macos/build.sh --lume <lume binary> --storage <VM directory> --key <private key> \
#     [--name macos-base] [--ipsw latest|<file.ipsw>] [--preset tahoe] [--disk 60] [--no-clt]
#
# Run it as the node's user (the one the Nomad client runs as), not with sudo, while no `macos`
# lease runs. It installs macOS from Apple's restore image (`latest` is the newest version this
# Mac can run as a guest; Lume downloads it, about 20 GB, and deletes it afterwards; or a file
# downloaded before), lets Lume's unattended setup create the user `lume` with SSH on (--preset
# names Lume's preset for that macOS: `tahoe` is macOS 26; the script stops before installing
# when the restore image's major version is not the preset's), then:
#
# - adds the user `farm`: an administrator with passwordless sudo, signed in at boot (autologin),
#   who accepts the node's key (--key; made here when missing, its public half goes into the VM);
# - disables `lume`, whose password is public (no login at all, not an administrator, no SSH,
#   hidden): macOS will not delete it, and Lume's record of it has no password to change;
# - turns off sleep, the screen saver, automatic updates and Spotlight indexing, sets UTC;
# - installs the Command Line Tools (git, clang, python3; skip with --no-clt);
# - installs Cua Driver (https://github.com/trycua/cua), with which agents see the screen and use apps
#   over SSH: pinned, its signature checked, telemetry off, started at farm's sign-in;
# - adds gui-check.sh, which says whether an app on farm's screen keeps the focus and the driver sees
#   and uses it; the template runs it in every lease.
#
# Two steps need you, one after the other, in the VM's screen that the build opens; it waits up to an
# hour for each, and passes at once what an earlier run has done:
#
# - macOS greets farm with Setup Assistant at the first sign-in, and until someone finishes it, it
#   starts again at every sign-in and takes the focus back from every app. Its questions are the
#   owner's to answer. Leave the Apple Account out: every lease gets a copy of this VM.
# - Cua Driver needs Accessibility, Screen Recording and the consent to capture the screen directly,
#   which macOS takes only from a person at the screen. That consent lapses after about 30 days
#   without a capture: refresh.sh keeps it alive.
#
# Last, it boots a throwaway clone, as a lease does, and runs gui-check.sh there: a VM whose screen
# apps cannot use never becomes the reference VM.
#
# Then it shuts the VM down and replaces the VM named --name with it; leases started before keep
# their clones. The template sets each lease's password and memory and vCPUs.
set -eu
driver_version=0.92.2
driver_sha256=db22ecf7a8be8673a0f424551b4dd25c359d5db4bfb9338bad8f52c29db25308
driver_team=YCK386LBJ7
# macOS tools only: GNU ones earlier in PATH differ (mktemp templates, base64 line wrapping).
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH

lume=
storage=
key=
name=macos-base
ipsw=latest
preset=tahoe
disk=60
clt=yes
while [ $# -gt 0 ]; do
  case $1 in
    --lume) lume=$2; shift 2 ;;
    --storage) storage=$2; shift 2 ;;
    --key) key=$2; shift 2 ;;
    --name) name=$2; shift 2 ;;
    --ipsw) ipsw=$2; shift 2 ;;
    --preset) preset=$2; shift 2 ;;
    --disk) disk=$2; shift 2 ;;
    --no-clt) clt=no; shift ;;
    *) echo "unknown argument $1" >&2; exit 2 ;;
  esac
done
[ -n "$lume" ] && [ -n "$storage" ] && [ -n "$key" ] ||
  { echo "usage: build.sh --lume <lume> --storage <dir> --key <private key> [--name N] [--ipsw latest|FILE] [--preset P] [--disk GB] [--no-clt]" >&2; exit 2; }
[ "$(uname -s)/$(uname -m)" = Darwin/arm64 ] || { echo "needs macOS on Apple silicon" >&2; exit 1; }
# Lume's unattended presets and the macOS major version each is written for.
case $preset in
  sequoia) preset_major=15 ;;
  tahoe) preset_major=26 ;;
  *) echo "unknown preset $preset (sequoia, tahoe)" >&2; exit 2 ;;
esac

build="$name-build"
here=$(cd "$(dirname "$0")" && pwd)
check=
mkdir -p "$storage"
. "$here/vm.sh"
askpass=$(mktemp -t farm-askpass)
printf '#!/bin/sh\necho lume\n' >"$askpass"
chmod 700 "$askpass"
ssh_lume() {
  SSH_ASKPASS="$askpass" SSH_ASKPASS_REQUIRE=force /usr/bin/ssh -o PubkeyAuthentication=no \
    -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
    -o ConnectTimeout=5 "lume@$address" "$@" </dev/null
}
in_vm() {
  for _ in $(seq 1 60); do
    ssh_lume true 2>/dev/null && break
    sleep 5
  done
  ssh_lume "$@"
}
trial="$name-check"
delete_trial() {
  [ ! -d "$storage/$trial" ] || "$lume" delete "$trial" --storage "$storage" --force >/dev/null 2>&1 || true
}
cleanup() {
  status=$?
  stop_vm
  delete_trial
  rm -f "$askpass"
  [ -z "$check" ] || rm -rf "$check"
  if [ "$status" != 0 ]; then
    echo "build failed; the half-built VM $build is left in $storage for a look (lume delete $build --storage $storage --force)" >&2
  fi
}
trap cleanup EXIT

# Compiled here, not in the VM, which may go without the Command Line Tools (--no-clt); this Mac has
# them for python3. First, so that a compiler problem shows before the long install.
check=$(mktemp -d -t farm-gui-check)
mkdir -p "$check/FarmGuiCheck.app/Contents/MacOS"
cp "$here/gui-check.sh" "$here/cua-driver.plist" "$check/"
cp "$here/gui-check.plist" "$check/FarmGuiCheck.app/Contents/Info.plist"
/usr/bin/clang -arch arm64 -mmacosx-version-min=15.0 -fobjc-arc -Wall -Wextra -Werror \
  -framework AppKit -o "$check/FarmGuiCheck.app/Contents/MacOS/FarmGuiCheck" "$here/gui-check.m"

if [ ! -f "$key" ]; then
  log "making the node's key $key"
  mkdir -p "$(dirname "$key")"
  ssh-keygen -q -t ed25519 -N '' -C farm-node -f "$key"
fi
# The key's type and body only: a comment could break the quoting below.
pubkey=$(ssh-keygen -y -f "$key" | cut -d' ' -f1,2)

# The preset must fit the macOS being installed: Apple names restore images UniversalMac_<version>_...
if [ "$ipsw" = latest ]; then
  source_name=$("$lume" ipsw 2>/dev/null | grep -o 'UniversalMac_[0-9][^/]*\.ipsw' | tail -1)
else
  source_name=$(basename "$ipsw")
fi
major=$(printf '%s' "$source_name" | sed -n 's/^UniversalMac_\([0-9]*\)\..*/\1/p')
if [ -z "$major" ]; then
  log "cannot tell the macOS version of $ipsw; assuming the preset $preset fits"
elif [ "$major" != "$preset_major" ]; then
  echo "$source_name is macOS $major, the preset $preset is for $preset_major: pass --preset" >&2
  exit 1
fi

# A half-built VM with macOS installed is reused: only the unattended setup runs again. Installing
# and setting up are separate steps because `create --unattended` deletes the VM when setup fails.
if [ -f "$storage/$build/config.json" ] && [ -f "$storage/$build/.installed" ]; then
  log "reusing the installed $build"
else
  if "$lume" get "$build" --storage "$storage" >/dev/null 2>&1; then
    log "deleting an earlier half-built $build"
    "$lume" delete "$build" --storage "$storage" --force
  fi
  log "installing macOS from $ipsw (tens of minutes)"
  "$lume" create "$build" --os macOS --ipsw "$ipsw" --cpu 4 --memory 6GB \
    --disk-size "${disk}GB" --storage "$storage"
  touch "$storage/$build/.installed"
fi
if [ -f "$storage/$build/.set-up" ]; then
  log "reusing the set-up $build"
else
  log "unattended setup: skipping Setup Assistant, user lume with SSH"
  # Lume patches the disk offline, then boots the VM and checks SSH itself, which fails for the
  # reason above; the patch is what counts, and the first boot below checks SSH with OpenSSH.
  setup_log="$storage/$build.setup.log"
  tries=1
  until "$lume" setup "$build" --unattended "$preset" --storage "$storage" >"$setup_log" 2>&1; do
    # Right after the install, its files may still be locked.
    if [ "$tries" -lt 6 ] && grep -q "Failed to lock auxiliary storage" "$setup_log"; then
      log "the VM's files are still locked; trying again in 10 seconds"
      tries=$((tries + 1))
      sleep 10
      continue
    fi
    if grep -q "Offline macOS unattended setup completed" "$setup_log" &&
      grep -q "Health check 'ssh' failed" "$setup_log"; then
      log "Lume could not reach the VM's SSH itself; checking it with OpenSSH"
      break
    fi
    cat "$setup_log" >&2
    exit 1
  done
  rm -f "$setup_log"
  touch "$storage/$build/.set-up"
fi

log "first boot as lume: adding farm"
start_vm "$build"
# Short and easy to read: the owner types it into System Settings below. Every lease replaces it.
farm_password=$(LC_ALL=C tr -dc 'a-hjkmnp-z2-9' </dev/urandom | head -c 12)
# Autologin reads the password from /etc/kcpassword, XORed with Apple's fixed key (sysadminctl
# -autologin fails over SSH, error 22).
kcpassword=$(printf '%s' "$farm_password" | /usr/bin/python3 -I -c '
import base64, sys
key = [0x7D, 0x89, 0x52, 0x23, 0xD2, 0xBC, 0xDD, 0xEA, 0xA3, 0xB9, 0x1F]
data = sys.stdin.buffer.read() + b"\0"
data += b"\0" * (-len(data) % 12)
print(base64.b64encode(bytes(b ^ key[i % len(key)] for i, b in enumerate(data))).decode())
')
# Runs as root in the VM; idempotent, so a build that failed after it can run it again.
setup=$(base64 <<EOF
set -e
if id farm >/dev/null 2>&1; then
  dscl . -passwd /Users/farm '$farm_password'
else
  sysadminctl -addUser farm -fullName Farm -shell /bin/zsh -password '$farm_password' -admin
fi
echo 'farm ALL=(ALL) NOPASSWD: ALL' >/etc/sudoers.d/farm
chmod 440 /etc/sudoers.d/farm
mkdir -p /Users/farm/.ssh
echo '$pubkey' >/Users/farm/.ssh/authorized_keys
chown farm:staff /Users/farm/.ssh /Users/farm/.ssh/authorized_keys
chmod 700 /Users/farm/.ssh
chmod 600 /Users/farm/.ssh/authorized_keys
echo '$kcpassword' | base64 -D >/etc/kcpassword
chown root:wheel /etc/kcpassword
chmod 600 /etc/kcpassword
defaults write /Library/Preferences/com.apple.loginwindow autoLoginUser farm
# SSH is for the members of com.apple.access_ssh, administrators among them. macOS saves the
# memberships it has looked up at shutdown and loads them at the next boot: one looked up before
# farm was an administrator would keep farm out.
dsmemberutil flushcache
if dscl . -read /Groups/com.apple.access_ssh >/dev/null 2>&1; then
  i=0
  until dsmemberutil checkmembership -U farm -G com.apple.access_ssh | grep -q 'is a member'; do
    i=\$((i + 1))
    [ \$i -lt 12 ] || { echo "macOS does not let farm use SSH" >&2; exit 1; }
    sleep 5
    dsmemberutil flushcache
  done
fi
EOF
)
# A run that failed later finds farm in place and lume disabled: it runs the script as farm.
farm_ready=
for _ in $(seq 1 60); do
  if ssh_farm true 2>/dev/null; then farm_ready=yes; break; fi
  ssh_lume true 2>/dev/null && break
  sleep 5
done
if [ -n "$farm_ready" ]; then
  ssh_farm "sudo /bin/sh -c 'echo $setup | base64 -D | /bin/sh'"
  ssh_farm 'sudo shutdown -h now' || true
else
  # Lume's user and password are lume/lume (public): sudo -S reads it once for the whole script.
  in_vm "echo lume | sudo -S -p '' /bin/sh -c 'echo $setup | base64 -D | /bin/sh'"
  in_vm "echo lume | sudo -S -p '' shutdown -h now" || true
fi
wait_off

log "second boot as farm: disabling lume, settings"
start_vm "$build" screen
wait_farm
# First: its password is public, and the wait below can be long.
ssh_farm "set -e
sudo pwpolicy -u lume disableuser >/dev/null
if dscl . -read /Groups/com.apple.access_ssh >/dev/null 2>&1; then
  sudo dseditgroup -o edit -a farm -t user com.apple.access_ssh
  sudo dseditgroup -o edit -d lume -t user com.apple.access_ssh 2>/dev/null || true
fi
sudo dseditgroup -o edit -d lume -t user admin 2>/dev/null || true
sudo dscl . -create /Users/lume IsHidden 1"
log "installing Cua Driver $driver_version"
tar -C "$check" -cf - cua-driver.plist | ssh_farm "set -e
dir=\$(mktemp -d)
trap 'rm -rf \"\${dir:?}\"' EXIT
tar -C \"\$dir\" -xf -
app=/Applications/CuaDriver.app
if [ \"\$(/usr/local/bin/cua-driver --version 2>/dev/null)\" != 'cua-driver $driver_version' ]; then
  curl -fsSLo \"\$dir/driver.tar.gz\" https://github.com/trycua/cua/releases/download/cua-driver-rs-v$driver_version/cua-driver-rs-$driver_version-darwin-arm64.tar.gz
  echo \"$driver_sha256  \$dir/driver.tar.gz\" | shasum -a 256 -c - >/dev/null
  tar -C \"\$dir\" --strip-components 1 -xzf \"\$dir/driver.tar.gz\"
  launchctl bootout gui/\$(id -u)/com.trycua.cua-driver 2>/dev/null || true
  sudo rm -rf /Applications/CuaDriver.app
  sudo ditto \"\$dir/CuaDriver.app\" \$app
fi
codesign --verify --deep --strict -R='anchor apple generic and identifier \"com.trycua.driver\" and certificate leaf[subject.OU] = \"$driver_team\"' \$app
spctl -a -t exec \$app
sudo mkdir -p /usr/local/bin
sudo ln -sf \$app/Contents/MacOS/cua-driver /usr/local/bin/cua-driver
/usr/local/bin/cua-driver telemetry disable >/dev/null
mkdir -p ~/Library/LaunchAgents
install -m 600 \"\$dir/cua-driver.plist\" ~/Library/LaunchAgents/com.trycua.cua-driver.plist"
# Before the settings: they turn automatic updates off, which Setup Assistant asks about.
log "your turn, 1 of 2: finish Setup Assistant in the VM's window on this Mac's screen, within an hour"
log "(no Apple Account; automatic updates go off afterwards, whatever you choose)"
ssh_farm 'i=0
while [ $i -lt 720 ]; do
  # It starts before the Dock does, so a Dock without it means that it is over.
  if [ "$(stat -f %Su /dev/console)" = farm ] && pgrep -u farm -x Dock >/dev/null &&
    ! pgrep -u farm -f "/Setup Assistant\.app/Contents/MacOS/" >/dev/null; then exit 0; fi
  sleep 5
  i=$((i + 1))
done
echo "Setup Assistant was not finished within an hour; run the build again to go on from here" >&2
exit 1'
# The driver starts at sign-in, so it runs already when an earlier run installed it.
ssh_farm 'launchctl print gui/$(id -u)/com.trycua.cua-driver >/dev/null 2>&1 ||
  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.trycua.cua-driver.plist
i=0
until /usr/local/bin/cua-driver status 2>/dev/null | grep -q "tool calls: open"; do
  i=$((i + 1))
  # Without the permissions it may not open before they are given: the next step says so.
  [ $i -lt 60 ] || break
  sleep 1
done'
if [ "$(ssh_farm '/usr/local/bin/cua-driver permissions status --json' |
  grep -cE '"(accessibility|screen_recording)": true|"verified_at": "')" != 3 ]; then
  cat <<EOF
==> your turn, 2 of 2: let Cua Driver see and use the VM's screen, in the same window, within an hour
    1. System Settings > Privacy & Security > Accessibility: turn on Cua Driver.
    2. System Settings > Privacy & Security > Screen & System Audio Recording: turn on Cua Driver.
       When it is missing from a list, add /Applications/CuaDriver.app with +; when macOS wants to
       quit and reopen it, let it.
    3. Then macOS says that CuaDriver "is requesting to bypass the system private window picker":
       click Allow.
    4. Close the notification "App Background Activity", or every lease shows it.
    When macOS asks for the password of Farm: $farm_password
    (it is for this step only: every lease gets a password of its own)
EOF
fi
# It waits three minutes for the switches, then takes a screenshot, which asks for the last consent.
ssh_farm 'end=$(($(date +%s) + 3600))
until /usr/local/bin/cua-driver permissions grant; do
  if [ "$(date +%s)" -ge $end ]; then
    echo "Cua Driver was not given its permissions within an hour; run the build again to go on from here" >&2
    exit 1
  fi
  sleep 5
done'
ssh_farm "set -e
sudo pmset -a sleep 0 displaysleep 0 disksleep 0
sudo defaults write /Library/Preferences/com.apple.screensaver loginWindowIdleTime 0
defaults -currentHost write com.apple.screensaver idleTime 0
sudo softwareupdate --schedule off >/dev/null
sudo defaults write /Library/Preferences/com.apple.SoftwareUpdate AutomaticCheckEnabled -bool false
sudo defaults write /Library/Preferences/com.apple.SoftwareUpdate AutomaticDownload -bool false
sudo defaults write /Library/Preferences/com.apple.SoftwareUpdate AutomaticallyInstallMacOSUpdates -bool false
sudo defaults write /Library/Preferences/com.apple.commerce AutoUpdate -bool false
sudo mdutil -a -i off >/dev/null
sudo ln -sf /usr/share/zoneinfo/UTC /etc/localtime"

if [ "$clt" = yes ]; then
  log "installing the Command Line Tools"
  ssh_farm 'set -e
sudo touch /tmp/.com.apple.dt.CommandLineTools.installondemand.in-progress
label=$(softwareupdate -l 2>/dev/null | sed -n "s/^\* Label: \(Command Line Tools for Xcode.*\)$/\1/p" | sort -V | tail -1)
[ -n "$label" ] || { echo "no Command Line Tools in softwareupdate" >&2; exit 1; }
sudo softwareupdate -i "$label" --verbose >/dev/null
sudo rm -f /tmp/.com.apple.dt.CommandLineTools.installondemand.in-progress
git --version'
fi

log "adding the GUI check"
COPYFILE_DISABLE=1 tar -C "$check" -cf - FarmGuiCheck.app gui-check.sh | ssh_farm 'set -e
sudo test ! -L /usr/local/libexec/farm
sudo install -d -o root -g wheel -m 755 /usr/local/libexec/farm
sudo tar -C /usr/local/libexec/farm --no-same-owner -xf -
sudo chown -R root:wheel /usr/local/libexec/farm/FarmGuiCheck.app /usr/local/libexec/farm/gui-check.sh
sudo chmod -R u=rwX,go=rX /usr/local/libexec/farm/FarmGuiCheck.app /usr/local/libexec/farm/gui-check.sh'
log "checking: SSH as farm, sudo, farm signed in, lume disabled"
ssh_farm 'set -e; sw_vers -productVersion; sudo -n true
[ "$(stat -f %Su /dev/console)" = farm ]
if dscl . -authonly lume lume >/dev/null 2>&1; then echo "lume still signs in" >&2; exit 1; fi
dsmemberutil checkmembership -U lume -G admin | grep -q "not a member"
echo ok'
ssh_farm 'sudo shutdown -h now' || true
wait_off

# On a clone, made as a lease's: the VM that becomes the reference one stays as it was shut down.
log "checking on a clone: an app on farm's screen keeps the focus, Cua Driver sees and uses it"
delete_trial
"$lume" clone "$build" "$trial" --source-storage "$storage" --dest-storage "$storage"
same_machine "$build" "$trial"
start_vm "$trial"
wait_farm
check_gui
stop_vm
delete_trial
vm=$build

put_in_place "$name"
log "done: $name in $storage"
