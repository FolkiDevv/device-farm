# android: phone emulator

No credentials. `A` is the `adb` endpoint's `address`.

```sh
adb connect $A
adb -s $A install -g app.apk        # -g grants runtime permissions: no permission dialogs
adb -s $A shell monkey -p <package> -c android.intent.category.LAUNCHER 1   # launch
adb -s $A exec-out screencap -p > shot.png
adb -s $A exec-out uiautomator dump /dev/tty   # UI tree: texts and bounds to tap
adb -s $A logcat -d
adb -s $A shell wm user-rotation lock 1        # landscape after a few seconds; 0 portrait, `free` to undo
adb disconnect $A                   # before release_device
```

From PowerShell, save binary output with `shell screencap -p /sdcard/shot.png` and `pull`, not `>`.

Name the device with `-s $A` in every command: your adb server may hold other devices.

In Git Bash, prefix commands that name device paths (`/sdcard/...`) with `MSYS_NO_PATHCONV=1`, or Bash rewrites them into Windows paths.

The arm64 emulator (`arch: "arm64"`) runs arm64-v8a code only: an APK whose native libraries are x86 or x86_64 alone fails with `INSTALL_FAILED_NO_MATCHING_ABIS`. Its guest has no network.
