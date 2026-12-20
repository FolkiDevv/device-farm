# linux-desktop: Debian 13 with XFCE

SSH as `farm` with the lease secret; the session has passwordless sudo, Internet, and `DISPLAY=:0` (the desktop). Connect through `scripts/farm-ssh.sh` next to this file: it answers the password prompt from `FARM_SECRET` and skips host keys, new on every lease. Set the secret for each command, never exported: a shell that keeps it would answer other SSH prompts with it.

```sh
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh ssh -p <port> farm@<host> '<command>' < /dev/null
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh scp -P <port> app.tar.gz farm@<host>:/tmp/
```

From Windows' own `ssh.exe` (PowerShell), set `FARM_SECRET`, `SSH_ASKPASS=<skill dir>\scripts\askpass.cmd` and `SSH_ASKPASS_REQUIRE=force`, pass the wrapper's three `-o` options with `UserKnownHostsFile=NUL`; remove the three variables (`Remove-Item Env:FARM_SECRET,Env:SSH_ASKPASS,Env:SSH_ASKPASS_REQUIRE`) right after the command.

- Start GUI programs detached, `nohup app >/dev/null 2>&1 &`: an attached one holds the SSH command open until the lease ends.
- Screenshot: `scrot -o /tmp/shot.png`, then `scp` it back. `xdotool` finds and drives windows.
- `sudo apt-get update && sudo DEBIAN_FRONTEND=noninteractive apt-get install -y <pkg>` for tools; `git` is not installed.
