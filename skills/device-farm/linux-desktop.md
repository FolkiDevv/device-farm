# linux-desktop: Debian 13 with XFCE

SSH as `farm` with the lease secret; the session has passwordless sudo, Internet, and `DISPLAY=:0` (the desktop). Feed the password through the bundled askpass script (`scripts/` next to this file):

```sh
export FARM_SECRET=<lease secret> SSH_ASKPASS=<skill dir>/scripts/askpass.sh SSH_ASKPASS_REQUIRE=force
O="-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
ssh $O -p <port> farm@<host> '<command>' < /dev/null
scp $O -P <port> app.tar.gz farm@<host>:/tmp/
```

From Windows' own `ssh.exe` (PowerShell): `SSH_ASKPASS=<skill dir>\scripts\askpass.cmd` and `UserKnownHostsFile=NUL`.

- Start GUI programs detached, `nohup app >/dev/null 2>&1 &`: an attached one holds the SSH command open until the lease ends.
- Screenshot: `scrot -o /tmp/shot.png`, then `scp` it back. `xdotool` finds and drives windows.
- `sudo DEBIAN_FRONTEND=noninteractive apt-get install -y <pkg>` for tools; `git` is not installed.
