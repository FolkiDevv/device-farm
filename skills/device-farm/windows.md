# windows: clean Windows 11

SSH as `farm` (an administrator, elevated) with the lease secret; the shell is Windows PowerShell 5.1, with Internet. Feed the password through the bundled askpass script (`scripts/` next to this file), set for each ssh and scp command, never exported: a shell that keeps it would answer other SSH prompts with the secret.

```sh
P="env FARM_SECRET=<lease secret> SSH_ASKPASS=<skill dir>/scripts/askpass.sh SSH_ASKPASS_REQUIRE=force"
O="-o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
$P ssh $O -p <port> farm@<host> '<one line of PowerShell>' < /dev/null
$P scp -O $O -P <port> setup.msi farm@<host>:setup.msi     # -O: SFTP fails here; lands in C:\Users\farm
```

Anything longer than a line: `scp -O` a `.ps1` and run `powershell -ExecutionPolicy Bypass -File x.ps1`, which spares two layers of quoting.

From Windows' own `ssh.exe` (PowerShell): `SSH_ASKPASS=<skill dir>\scripts\askpass.cmd` and `UserKnownHostsFile=NUL`; remove the three variables (`Remove-Item Env:FARM_SECRET,Env:SSH_ASKPASS,Env:SSH_ASKPASS_REQUIRE`) right after the command.

- Silent install: `Start-Process msiexec -ArgumentList '/i','setup.msi','/qn','/l*v','setup.log' -Wait`, then check the log and the installed files.
- SSH has no desktop. Upload `scripts/desktop.ps1` and run GUI programs and screenshots through it; they land in `farm`'s signed-in session (1280x800):
  `powershell -ExecutionPolicy Bypass -File desktop.ps1 -Run 'C:\Program Files\App\app.exe' [-Arguments '...']`
  `powershell -ExecutionPolicy Bypass -File desktop.ps1 -Screenshot shot.png`, then `scp -O` it back.
