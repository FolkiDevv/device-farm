# macos: clean macOS VM

SSH as `farm` (an administrator, passwordless `sudo`) with the lease secret; the shell is zsh, with Internet. The VM has the Command Line Tools (`git`, `clang`, `python3`), no Xcode and no Homebrew. Connect through `scripts/farm-ssh.sh` next to this file: it answers the password prompt from `FARM_SECRET` and skips host keys, new on every lease. Set the secret for each command, never exported: a shell that keeps it would answer other SSH prompts with it.

```sh
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh ssh -p <port> farm@<host> '<command>' < /dev/null
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh scp -P <port> app.zip farm@<host>:     # lands in /Users/farm
```

- Install: `sudo installer -pkg app.pkg -target /`; for a `.dmg`, `hdiutil attach -nobrowse app.dmg`, copy the `.app` to `/Applications`, `hdiutil detach`.
- Files copied over SSH carry no quarantine, so Gatekeeper does not stop them; `spctl -a -vv App.app` and `codesign -dv App.app` show what a downloaded copy would face.
- `farm` is signed in on the VM's screen: `open -a /Applications/App.app` starts an app there, and it gets the focus. See and use it with Cua Driver (below), not with `screencapture`, which fails over SSH, or `osascript`, which hangs on a consent dialog. Processes and logs help too (`pgrep -fl App`, `log show --last 5m --predicate 'process == "App"'`).
- `sudo reboot` (or an installer that restarts) keeps the lease: the VM comes back in about a minute with the same address and password, `farm` signed in again (a keychain dialog may wait on the screen); Cua Driver answers up to 35 s after that. `shutdown -h` ends the lease and deletes the VM.
- DNS goes through the node's resolver, which may block some domains (they resolve to `0.0.0.0`).
- The macOS version is the one in `farm_status`; a lease cannot pick another.

## See and use the screen

`/usr/local/bin/cua-driver` (not in the `PATH` of SSH commands) takes screenshots, lists a window's elements, clicks and types. A script on stdin saves quoting its JSON; `--text` prints a short answer instead of JSON.

```sh
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh ssh -p <port> farm@<host> zsh -s <<'EOF'
cua=/usr/local/bin/cua-driver
touch ~/note.txt; open -a TextEdit ~/note.txt
# Prints pid and window_id; an app's first window in a lease takes 10 s or more.
for i in {1..30}; do $cua call --text list_windows '{"app":"TextEdit","on_screen_only":true}' | grep window_id && break; sleep 1; done
$cua call get_desktop_state '{}' --session me --screenshot-out-file /tmp/screen.png >/dev/null
EOF
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh scp -P <port> farm@<host>:/tmp/screen.png .   # then look at it
```

Then, with that pid and window id, in the same kind of script:

```sh
$cua call --text get_window_state '{"pid":695,"window_id":47}' --session me --screenshot-out-file /tmp/window.png   # elements as [N], snapshot_id
$cua call --text click '{"element_token":"s00000002:6"}' --session me                                               # <snapshot_id>:<N>
$cua call --text type_text '{"pid":695,"window_id":47,"text":"Hello"}' --session me
$cua call --text press_key '{"pid":695,"window_id":47,"key":"s","modifiers":["cmd"]}' --session me
$cua call --text invoke_menu '{"pid":695,"window_id":47,"path":["File","New"]}' --session me
```

`$cua list-tools` names the rest (`scroll`, `drag`, `set_value`, `set_window_frame`...), `$cua describe <tool>` gives a tool's input.

- Tokens go stale: each `get_window_state` of a window replaces its earlier ones, so read the window again after it changes and use the new `snapshot_id`.
- Pass the same `--session` on every call: tokens belong to it, and without one the session ends with the call. A name ended with `sessions end` is refused afterwards.
- Check the result, by another `get_window_state`, a screenshot or the app's files: "effect not verified" in an answer is common, and exit code 0 only says that the input was sent.
- Input goes to the window in the background. Typing and scrolling in Electron apps need `"delivery_mode":"foreground"` in the input, with `pid` and `window_id`; so may selecting text with `drag`.
- `drag` on a title bar does not move a window; `set_window_frame` does.
- `~/Documents` and `~/Desktop` cannot be read over SSH ("Operation not permitted"), though apps can save there: save test files elsewhere, such as `/Users/farm/out`.
- A prompt that CuaDriver "is requesting to bypass the system private window picker" means that the farm's owner should refresh the VM; the driver works all the same. Leave it alone and tell the user.
