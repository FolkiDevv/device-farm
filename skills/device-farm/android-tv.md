# android-tv: Android TV emulator

The `adb` endpoint is the TV's own adb server, not a device port: skip `adb connect` and point each command at that server with `-H <host> -P <port>`, not the hint's exported `ADB_SERVER_SOCKET`, which would send every later adb command there too.

```sh
T="adb -H <host> -P <port>"
$T install -g app.apk
$T shell monkey -p <package> -c android.intent.category.LEANBACK_LAUNCHER 1   # TV apps; LAUNCHER for phone apps
$T shell input keyevent KEYCODE_DPAD_RIGHT   # TV input is the D-pad: DPAD_*, DPAD_CENTER, BACK, HOME
$T exec-out screencap -p > shot.png
```

Run it with platform-tools 37 (`adb version` says `Version 37…`). Another version, or `adb kill-server` / `start-server` against that server, restarts it and breaks commands in flight.

The `vnc` endpoint asks for user `android` and the lease secret.

From PowerShell, save binary output with `shell screencap -p /sdcard/shot.png` and `pull`, not `>`.

In Git Bash, prefix commands that name device paths (`/sdcard/...`) with `MSYS_NO_PATHCONV=1`, or Bash rewrites them into Windows paths.
