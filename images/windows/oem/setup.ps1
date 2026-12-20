# Configures the Windows reference image at the end of the unattended install.
#
# dockur/windows copies the OEM folder to C:\OEM and runs install.bat at the
# first logon of the install account (an administrator; UAC is off). This
# script turns the fresh install into a farm device: an OpenSSH server that
# lets the broker's per-lease password in, a key for the runtime container to
# set that password, Remote Desktop, and nothing that wakes up on its own
# during a lease.
#
# Whatever happens, it then writes one line to COM1, which dockur's QEMU
# sends to the install job's log: "farm-setup: ok" or "farm-setup: failed:
# <why>". And it shuts Windows down, so that a failed setup does not keep
# the job running; build.sh reads the line to tell the two apart.

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
# The log is a convenience: no failure of it may skip the report or the
# shutdown below.
try { Start-Transcript -Path "$PSScriptRoot\setup.log" -Append | Out-Null } catch { Write-Output "no transcript: $_" }

function Send-Status([string] $Line) {
    try {
        $port = New-Object System.IO.Ports.SerialPort 'COM1', 115200
        $port.Open()
        $port.WriteLine("farm-setup: $Line")
        $port.Close()
    } catch {
        # build.sh fails the build without the line, too.
        Write-Output "could not report on COM1: $_"
    }
}

function Set-Reg([string] $Path, [string] $Name, $Value, [string] $Type = 'DWord') {
    if (-not (Test-Path $Path)) { New-Item -Path $Path -Force | Out-Null }
    New-ItemProperty -Path $Path -Name $Name -Value $Value -PropertyType $Type -Force | Out-Null
}

function Disable-ServiceIfPresent([string] $Name) {
    $service = Get-Service -Name $Name -ErrorAction SilentlyContinue
    if ($service) {
        Stop-Service -Name $Name -Force -ErrorAction SilentlyContinue
        # Some services (UsoSvc) refuse Set-Service; the registry always works.
        Set-Reg "HKLM:\SYSTEM\CurrentControlSet\Services\$Name" 'Start' 4
    }
}

function Install-FarmDevice {
    # ---- OpenSSH server ----------------------------------------------------

    # The pinned MSI from the OEM folder, not the Windows capability: that one
    # downloads from Windows Update, which makes the build depend on it.
    $msi = Get-ChildItem -Path $PSScriptRoot -Filter 'OpenSSH-Win64-*.msi' | Select-Object -First 1
    if (-not $msi) { throw 'OpenSSH MSI missing from the OEM folder' }
    $install = Start-Process -FilePath msiexec.exe -Wait -PassThru `
        -ArgumentList @('/i', "`"$($msi.FullName)`"", '/qn', '/norestart', 'ADDLOCAL=Server')
    if ($install.ExitCode -ne 0) { throw "OpenSSH MSI failed with exit code $($install.ExitCode)" }

    Set-Service -Name sshd -StartupType Automatic
    # The first start generates the host keys and C:\ProgramData\ssh.
    Start-Service -Name sshd

    # Agents get PowerShell, not cmd.exe.
    Set-Reg 'HKLM:\SOFTWARE\OpenSSH' 'DefaultShell' `
        "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" 'String'

    # The runtime container's key. Its private half stays in the device image
    # on the node; the container uses it once per lease to set the lease
    # password. sshd reads administrators' keys only from this file, and only
    # when nobody but Administrators and SYSTEM can write it.
    $keys = "$env:ProgramData\ssh\administrators_authorized_keys"
    Copy-Item -Path "$PSScriptRoot\farm_admin.pub" -Destination $keys -Force
    & icacls.exe $keys /inheritance:r /grant '*S-1-5-32-544:F' /grant '*S-1-5-18:F' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "icacls failed on $keys" }

    New-NetFirewallRule -Name 'farm-sshd' -DisplayName 'OpenSSH Server (farm)' -Direction Inbound `
        -Protocol TCP -LocalPort 22 -Action Allow -Profile Any | Out-Null

    # ---- Remote Desktop ----------------------------------------------------

    Set-Reg 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server' 'fDenyTSConnections' 0
    # The rule group by resource id: display names depend on the language.
    Enable-NetFirewallRule -Group '@FirewallAPI.dll,-28752'

    # ---- Nothing starts on its own during a lease --------------------------

    # Windows Update: no automatic downloads or installs, and the service off.
    # dockur already pauses updates; the policy keeps them off past the pause.
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU' 'NoAutoUpdate' 1
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU' 'AUOptions' 1
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate' 'DisableOSUpgrade' 1
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\WindowsStore' 'AutoDownload' 2
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\DeliveryOptimization' 'DODownloadMode' 0
    Disable-ServiceIfPresent 'wuauserv'
    Disable-ServiceIfPresent 'UsoSvc'
    Disable-ServiceIfPresent 'edgeupdate'
    Disable-ServiceIfPresent 'edgeupdatem'

    # Background work that competes with tests for CPU and disk.
    Disable-ServiceIfPresent 'WSearch'
    Disable-ServiceIfPresent 'SysMain'
    Set-Reg 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Schedule\Maintenance' 'MaintenanceDisabled' 1
    Get-ScheduledTask -TaskPath '\Microsoft\Windows\Defrag\' -ErrorAction SilentlyContinue |
        Disable-ScheduledTask | Out-Null

    # No lock screen, no screen saver, no sleep: the console stays on the desktop.
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Personalization' 'NoLockScreen' 1
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Control Panel\Desktop' 'ScreenSaveActive' '0' 'String'
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\Power\PowerSettings\0e796bdb-100d-47d6-a2d5-f7d2daa51f51' 'ACSettingIndex' 0
    & powercfg.exe /change monitor-timeout-ac 0
    & powercfg.exe /change standby-timeout-ac 0
    & powercfg.exe /hibernate off

    # The VM's clock runs in UTC (the container's zone), and Windows reads it
    # as its own zone's time. farm-windows sets this again for each lease.
    Set-TimeZone -Id 'UTC'

    # No "finish setting up your device", tips or OneDrive backup offers.
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\CloudContent' 'DisableWindowsConsumerFeatures' 1
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\CloudContent' 'DisableSoftLanding' 1
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\OOBE' 'DisablePrivacyExperience' 1
    Set-Reg 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\OneDrive' 'DisableFileSyncNGSC' 1

    # ---- Leave a small disk ------------------------------------------------

    Remove-Item -Path "$PSScriptRoot\*.msi" -Force
    Remove-Item -Path "$env:TEMP\*" -Recurse -Force -ErrorAction SilentlyContinue
    Remove-Item -Path "$env:SystemRoot\Temp\*" -Recurse -Force -ErrorAction SilentlyContinue
    # The disk is attached with discard=unmap: trimmed blocks leave the image.
    Optimize-Volume -DriveLetter C -ReTrim
}

$status = 'ok'
try {
    Install-FarmDevice
} catch {
    Write-Output $_
    $status = 'failed: ' + ($_.Exception.Message -replace '\s+', ' ')
} finally {
    Write-Output "farm setup $status"
    Send-Status $status
    try { Stop-Transcript | Out-Null } catch { Write-Output "transcript: $_" }
    & shutdown.exe /s /t 5 /f /d p:4:1
}
