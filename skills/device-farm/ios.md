# ios: iPhone simulator in a macOS VM

SSH as `farm` (an administrator, passwordless `sudo`) with the lease secret; the shell is zsh, with Internet. The VM holds one booted simulator, named `farm` (its type and iOS version are in `farm_status`), Xcode, Node.js and `agent-device`, which reads and drives the simulator's screen. Everything runs over SSH, in the VM. Connect through `scripts/farm-ssh.sh` next to this file: it answers the password prompt from `FARM_SECRET` and skips host keys, new on every lease. Set the secret for each command, never exported: a shell that keeps it would answer other SSH prompts with it.

```sh
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh ssh -p <port> farm@<host> '<command>' < /dev/null
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh scp -P <port> farm@<host>:shot.png .
```

## The screen

Commands to run in the VM:

```sh
agent-device open <url> --platform ios                 # Safari; the first one takes up to a minute
agent-device snapshot -i                               # the elements again: @e12 [button] "Share"
agent-device press @e12 --settle                       # tap; prints what changed
agent-device fill @e7 'text' --settle
agent-device help workflow                             # the rest; also help gestures, debugging, ios-system-ui
xcrun simctl io farm screenshot shot.png               # then scp it back
xcrun simctl ui farm appearance dark
```

A ref is good only for the latest output. When a page shows few elements, take a screenshot and press by coordinates.

## Your dev server

The VM reaches the Internet but not your machine, so bring the server to it: keep a connection with a reverse tunnel running in the background.

```sh
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh ssh -N -R 8080:127.0.0.1:<dev server port> -p <port> farm@<host> < /dev/null
```

The simulator then opens `http://localhost:8080`. Use `localhost`, not another name: it is a secure context without a certificate, so service workers run. For HTTPS with a CA of your own, copy its certificate over and run `xcrun simctl keychain farm add-root-cert ca.pem`.

## Web apps on the home screen (PWA)

With the page open in Safari, in the VM (labels of iOS 27.3; when one is not found, `snapshot -i` shows today's):

```sh
agent-device press 'role=button label="Page Menu"' --settle
agent-device press 'role=cell label=Share' --settle
agent-device press 'role=image label="go down"' --settle              # "View More"
agent-device press 'role=image label="Add to home screen"' --settle   # the image: its cell counts as covered
agent-device press 'role=button label=Add' --settle                   # "Open as Web App" is on already
agent-device open com.apple.springboard --platform ios                # the home screen
agent-device press 'label="<app name>"' --settle                      # starts the web app
xcrun simctl terminate farm com.apple.webapp                          # ends it, so that the next start is a cold one
```

- The installed app keeps its storage apart from Safari's: it signs in and installs its service worker anew. Let it load once with the server up before an offline test.
- Offline: end the tunnel's connection, terminate the web app, start it from its icon. Requests fail, but `navigator.onLine` stays `true`. Start the tunnel again to test coming back online.
- "not settled" after "Add", and a warning about the first snapshot of the home screen, are no failures. agent-device calls the running web app a "system web sign-in sheet": ignore its advice to dismiss it.
- A permission dialog: `agent-device alert accept` (or `dismiss`).
- Web Push does not work here: with permission granted, `pushManager.subscribe()` stays pending. A push that never comes says nothing about the app.

## Apps

A simulator build for arm64 (`-sdk iphonesimulator`), not an `.ipa`: `xcrun simctl install farm App.app`, `xcrun simctl launch --console-pty farm <bundle id>`. To build in the VM, clone the project there: Xcode is ready.

## Limits

- It shows layout, Safari's behaviour and logic, not a real iPhone's speed, memory limits, camera or push messages.
- Another model or an iPad: first `agent-device close` (its session holds `farm` and boots it again), then `xcrun simctl shutdown farm` (memory fits one), `xcrun simctl create <name> '<type from simctl list devicetypes>'`, `xcrun simctl bootstatus <name> -b`, and `--device <name>` for `agent-device`.
- `sudo reboot` keeps the lease and its port, but the simulator is off afterwards: `xcrun simctl bootstatus farm -b`. `shutdown -h` ends the lease and deletes the VM.
- DNS goes through the node's resolver, which may block some domains (they resolve to `0.0.0.0`).
