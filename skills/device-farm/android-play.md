# android-play: phone with Google Play and a current Chrome

Android 17, Chrome 145, the Internet, no root. Take it for web apps installed as real apps (WebAPK), Play services and new browser features; software rendering makes it slower than the GPU `android`, so measure speed there.

`adb connect` and every command in [android.md](android.md) work as written. The `vnc` endpoint asks for user `android` and the lease secret.

## Web apps

```sh
adb -s $A reverse tcp:8080 tcp:8080     # http://localhost:8080 on the phone is your machine's server
adb -s $A shell am set-debug-app --persistent com.android.chrome   # lets Chrome read the flags file
adb -s $A shell 'echo "chrome --disable-fre" > /data/local/tmp/chrome-command-line'
adb -s $A shell am start -a android.intent.action.VIEW -d http://localhost:8080/ com.android.chrome
adb -s $A forward tcp:9222 localabstract:chrome_devtools_remote    # DevTools protocol, Playwright connectOverCDP
```

`http://localhost` is a secure context: a web app installs from it without a certificate or a public address. Dismiss Chrome's notification prompt ("No thanks") before driving the page.

To install, use Chrome's menu, "Add to Home screen", "Install". A WebAPK has a package of its own:

```sh
adb -s $A shell pm list packages org.chromium.webapk   # empty: Chrome made a shortcut instead
adb -s $A shell dumpsys account | grep -c 'Account {.*type=com.google}'   # 0: no Google account on the device
```

Play installs a WebAPK only for a signed-in account (`WebAPK service unknown_account` in logcat without one). With no account on the device, tell the user the farm's owner has to sign one in; an account of the user's is not yours to add. A signed-in account belongs to the farm: use it to install apps, change nothing in it.
