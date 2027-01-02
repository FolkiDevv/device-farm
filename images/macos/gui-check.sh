#!/bin/sh
# Says whether the user who runs it has a session on this Mac's screen that GUI apps can work in and
# Cua Driver can see and use: exit 0 and a line starting with `ok`, or exit 1 and the reason, within
# about two minutes.
#
# Being signed in is not enough: Setup Assistant may cover the session and take the focus back from
# every app, and macOS may refuse the driver. So after the cheap checks an ordinary app (gui-check.m,
# FarmGuiCheck.app next to this file) opens a window, must keep the focus, and has the driver take a
# screenshot of the window and press its button. This script only looks: it ends, hides and
# dismisses nothing. A system dialog on the screen, such as the consent to screen capture once it has
# lapsed, is a second line starting with `warning`, not a failure, as long as the driver works.
# images/macos/build.sh puts both into the reference VM and runs this at the end
# of a build; the `macos` template runs it in every lease before the lease is ready.
set -u
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH

app=$(dirname "$0")/FarmGuiCheck.app
user=$(id -u)
[ -d "$app" ] || { echo "failed: no $app" >&2; exit 1; }
driver=/usr/local/bin/cua-driver
[ -x "$driver" ] || { echo "failed: no Cua Driver at $driver" >&2; exit 1; }
dir=$(mktemp -d) || exit 1
trap 'rm -rf "$dir"' EXIT

# Empty when nothing stands in the way, else the reason.
obstacle() {
  if [ "$(stat -f %u /dev/console)" != "$user" ]; then
    echo "the screen belongs to $(stat -f %Su /dev/console), not to $(id -un)"
  elif pgrep -u "$user" -f '/Setup Assistant\.app/Contents/MacOS/' >/dev/null; then
    echo "Setup Assistant is open"
  elif ! pgrep -u "$user" -x Dock >/dev/null || ! pgrep -u "$user" -x Finder >/dev/null; then
    echo "the Dock or the Finder is not running yet"
  fi
}

start=$(date +%s)
# A screen still starting gets 45 seconds; Setup Assistant 15, for it does not leave on its own.
limit=45
tries=0
reason=
while :; do
  reason=$(obstacle)
  [ "$reason" != "Setup Assistant is open" ] || limit=15
  if [ -z "$reason" ]; then
    rm -f "$dir/result"
    tries=$((tries + 1))
    # -n -W: a new copy, and wait for it to quit, which it does within 90 seconds.
    open -n -W "$app" --args "$dir/result" 2>"$dir/open" || true
    result=$(cat "$dir/result" 2>/dev/null)
    reason=$(obstacle)
    case $result in
      ok*)
        if [ -z "$reason" ]; then
          echo "$result tries=$tries"
          case $result in
            *dialog=1*) echo "warning: a system dialog is open on the screen; if it asks for screen capture, the consent has lapsed: renew it in the reference VM" ;;
          esac
          exit 0
        fi ;;
      "failed focus"*) reason="an app cannot keep the focus: $result" ;;
      # The app has given the driver its time already.
      "failed driver"*) reason="Cua Driver cannot see or use an app: $result"; break ;;
      *) reason="the check app gave no result: $(head -c 300 "$dir/open")" ;;
    esac
  fi
  [ $(($(date +%s) - start)) -lt $limit ] || break
  sleep 1
done
echo "failed: $reason" >&2
exit 1
