# linux-desktop: Debian 13 with XFCE

SSH as `farm` with the lease secret; the session has passwordless sudo, Internet, and `DISPLAY=:0` (the desktop). Feed the password through the bundled askpass script (`scripts/` next to this file), set for each ssh and scp command, never exported: a shell that keeps it would answer other SSH prompts with the secret.

```sh
P="env FARM_SECRET=<lease secret> SSH_ASKPASS=<skill dir>/scripts/askpass.sh SSH_ASKPASS_REQUIRE=force"
O="-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
$P ssh $O -p <port> farm@<host> '<command>' < /dev/null
$P scp $O -P <port> app.tar.gz farm@<host>:/tmp/
```

From Windows' own `ssh.exe` (PowerShell): `SSH_ASKPASS=<skill dir>\scripts\askpass.cmd` and `UserKnownHostsFile=NUL`; remove the three variables (`Remove-Item Env:FARM_SECRET,Env:SSH_ASKPASS,Env:SSH_ASKPASS_REQUIRE`) right after the command.

- Start GUI programs detached, `nohup app >/dev/null 2>&1 &`: an attached one holds the SSH command open until the lease ends.
- Screenshot: `scrot -o /tmp/shot.png`, then `scp` it back. `xdotool` finds and drives windows.
- `sudo apt-get update && sudo DEBIAN_FRONTEND=noninteractive apt-get install -y <pkg>` for tools; `git` is not installed.
