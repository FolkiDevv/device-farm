# windows: clean Windows 11

SSH as `farm` (an administrator, elevated) with the lease secret; the shell is Windows PowerShell 5.1, with Internet. Connect through `scripts/farm-ssh.sh` next to this file: it answers the password prompt from `FARM_SECRET` and skips host keys, new on every lease. Set the secret for each command, never exported: a shell that keeps it would answer other SSH prompts with it.

```sh
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh ssh -p <port> farm@<host> '<one line of PowerShell>' < /dev/null
FARM_SECRET='<lease secret>' <skill dir>/scripts/farm-ssh.sh scp -O -P <port> setup.msi farm@<host>:setup.msi     # -O: SFTP fails here; lands in C:\Users\farm
```

Anything longer than a line: `scp -O` a `.ps1` and run `powershell -ExecutionPolicy Bypass -File x.ps1`, which spares two layers of quoting.

From Windows' own `ssh.exe` (PowerShell), set `FARM_SECRET`, `SSH_ASKPASS=<skill dir>\scripts\askpass.cmd` and `SSH_ASKPASS_REQUIRE=force`, pass the wrapper's three `-o` options with `UserKnownHostsFile=NUL`; remove the three variables (`Remove-Item Env:FARM_SECRET,Env:SSH_ASKPASS,Env:SSH_ASKPASS_REQUIRE`) right after the command.

- Silent install: `Start-Process msiexec -ArgumentList '/i','setup.msi','/qn','/l*v','setup.log' -Wait`, then check the log and the installed files.
- SSH has no desktop. Upload `scripts/desktop.ps1` and run GUI programs and screenshots through it; they land in `farm`'s signed-in session (1280x800):
  `powershell -ExecutionPolicy Bypass -File desktop.ps1 -Run 'C:\Program Files\App\app.exe' [-Arguments '...']`
  `powershell -ExecutionPolicy Bypass -File desktop.ps1 -Screenshot shot.png`, then `scp -O` it back.
