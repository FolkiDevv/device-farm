# Runs a program on the signed-in desktop of a farm Windows lease, or saves a screenshot of it.
# An SSH session has no desktop; a scheduled task with an interactive principal runs in it.
#   powershell -ExecutionPolicy Bypass -File desktop.ps1 -Run 'C:\Program Files\App\app.exe' [-Arguments '...']
#   powershell -ExecutionPolicy Bypass -File desktop.ps1 -Screenshot C:\Users\farm\shot.png
param([string]$Run, [string]$Arguments, [string]$Screenshot)
$ErrorActionPreference = 'Stop'

function Invoke-OnDesktop([string]$Exe, [string]$ArgLine) {
    $name = "farm-desktop-$([guid]::NewGuid().ToString('N'))"
    $action = if ($ArgLine) { New-ScheduledTaskAction -Execute $Exe -Argument $ArgLine } else { New-ScheduledTaskAction -Execute $Exe }
    $principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive
    Register-ScheduledTask -TaskName $name -Action $action -Principal $principal | Out-Null
    Start-ScheduledTask -TaskName $name
    $name
}

if ($Run) {
    $task = Invoke-OnDesktop $Run $Arguments
    Start-Sleep 2
    Unregister-ScheduledTask -TaskName $task -Confirm:$false
}

if ($Screenshot) {
    $out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Screenshot)
    Remove-Item -LiteralPath $out -ErrorAction SilentlyContinue
    $code = @"
Add-Type -AssemblyName System.Windows.Forms,System.Drawing
`$b=[System.Windows.Forms.Screen]::PrimaryScreen.Bounds
`$bmp=New-Object System.Drawing.Bitmap `$b.Width,`$b.Height
[System.Drawing.Graphics]::FromImage(`$bmp).CopyFromScreen(`$b.Location,[System.Drawing.Point]::Empty,`$b.Size)
`$bmp.Save('$($out.Replace("'", "''"))')
"@
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($code))
    $task = Invoke-OnDesktop 'powershell.exe' "-NoProfile -WindowStyle Hidden -EncodedCommand $encoded"
    $deadline = (Get-Date).AddSeconds(30)
    while (-not (Test-Path -LiteralPath $out) -and (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 500 }
    Start-Sleep 1
    Unregister-ScheduledTask -TaskName $task -Confirm:$false
    if (-not (Test-Path -LiteralPath $out)) { throw "No screenshot after 30 s: is a desktop session signed in (query user)?" }
    $out
}
