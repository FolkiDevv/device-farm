# macos: clean macOS VM

SSH as `farm` (an administrator, passwordless `sudo`) with the lease secret; the shell is zsh, with Internet. The VM has the Command Line Tools (`git`, `clang`, `python3`), no Xcode and no Homebrew. Connect through `scripts/farm-ssh.sh` next to this file: it answers the password prompt from `FARM_SECRET` and skips host keys, new on every lease. Set the secret for each command, never exported: a shell that keeps it would answer other SSH prompts with it.

```sh
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh ssh -p <port> farm@<host> '<command>' < /dev/null
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh scp -P <port> app.zip farm@<host>:     # lands in /Users/farm
```

- Install: `sudo installer -pkg app.pkg -target /`; for a `.dmg`, `hdiutil attach -nobrowse app.dmg`, copy the `.app` to `/Applications`, `hdiutil detach`.
- Files copied over SSH carry no quarantine, so Gatekeeper does not stop them; `spctl -a -vv App.app` and `codesign -dv App.app` show what a downloaded copy would face.
- `farm` is signed in on the VM's screen: `open -a /Applications/App.app` starts an app there, and it gets the focus (a lease is ready only after an app has kept it). There are no screenshots (`screencapture` fails over SSH), and `osascript` that talks to an app hangs on a consent dialog: check GUI apps by processes, logs and files (`pgrep -fl App`, `log show --last 5m --predicate 'process == "App"'`).
- `sudo reboot` (or an installer that restarts) keeps the lease: the VM comes back in about a minute with the same address and password, `farm` signed in again (a keychain dialog may wait on the screen). `shutdown -h` ends the lease and deletes the VM.
- DNS goes through the node's resolver, which may block some domains (they resolve to `0.0.0.0`).
- The macOS version is the one in `farm_status`; a lease cannot pick another.
