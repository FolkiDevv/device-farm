# Android emulator as a plain process on a Windows x86_64 node with a GPU.
#
# The emulator renders with the node's own GPU (`-gpu host`), which a
# container on a Linux VM cannot do. It runs from the Android SDK installed on
# the node, under the Windows Hypervisor Platform (WHPX), so the node needs:
#
# - the Nomad client running in the signed-in user's session (a logon task,
#   not a service): a process in session 0 gets no GPU;
# - raw_exec enabled, and node meta `farm_gpu = "true"` and
#   `farm_android_sdk`, the SDK root with the emulator, platform-tools and the
#   system image this template names;
# - the Windows Hypervisor Platform feature on.
#
# Each lease gets its own AVD, adb key and data in the task directory, which
# Nomad deletes with the allocation, and boots it cold with wiped data.
#
# Ports: the emulator listens on 127.0.0.1 only, and on ports Nomad allocated
# (`console`, `adbd`), outside the 5555-5585 range a local adb server scans.
# The emulator serves one adb client at a time, and it registers itself with
# the adb server on ANDROID_ADB_SERVER_PORT (the node user's, 5037, by
# default), starting one there if none answers; that server would then hold
# the device. So run.ps1 points it at `adb_register`, where it only hangs up.
# After boot, run.ps1 relays the `adb` port, on the node's network interface
# (its `network_interface`), to the emulator: the agent's adb client is the
# only one.
#
# Readiness: run.ps1 waits for sys.boot_completed through an adb server of
# its own, stops that server, opens the relay and then writes local/ready,
# which the exec check reads. exec into a raw_exec task needs the broker's
# Nomad token to have `alloc-node-exec`.
#
# Access: like the `android` template, the adb endpoint has no password;
# whoever reaches the port controls the device. Bind the node's interface to
# the agents' network only.
#
# Everything that depends on the installation is a variable: set real values
# in `<FARM_TEMPLATE_VARS_DIR>/android-windows.vars.hcl` (see
# android-windows.vars.example.hcl).

variable "system_image" {
  type        = string
  description = "System image directory under the SDK root."
  default     = "system-images/android-34/google_apis/x86_64"
}

variable "android_version" {
  type        = string
  description = "Shown to agents; keep it in step with the system image."
  default     = "14"
}

variable "guest_memory" {
  type        = number
  description = "Memory of the Android guest, in MiB. The emulator raises less than its minimum for the image (4096 for Android 14 x86_64, measured with emulator 37.3) to that minimum."
  default     = 4096
}

variable "guest_cpus" {
  type        = number
  description = "vCPUs of the Android guest."
  default     = 2
}

variable "screen" {
  type        = string
  description = "Screen as WIDTHxHEIGHT@DENSITY."
  default     = "1080x2400@420"
}

variable "emulator_args" {
  type        = string
  description = "Extra emulator arguments."
  default     = ""
}

variable "memory" {
  type        = number
  description = "Memory reserved per device, in MiB. Nomad packs nodes by this number, but raw_exec does not cap it on Windows: measure the emulator on the node (see README)."
  default     = 5120
}

variable "cpu" {
  type        = number
  description = "CPU reserved per device, in MHz."
  default     = 4000
}

variable "disk" {
  type        = number
  description = "Disk reserved per device, in MiB: the AVD's data grows in the task directory."
  default     = 8192
}

variable "boot_timeout" {
  type        = string
  description = "Longest time from placement to a booted device."
  default     = "5m"
}

variable "preference" {
  type        = number
  description = "Higher wins when several templates offer android."
  default     = 10
}

job "android-windows" {
  type        = "batch"
  datacenters = ["*"]

  meta {
    farm_device        = "android"
    farm_arch          = "x86_64"
    farm_gpu           = "true"
    farm_preference    = "${var.preference}"
    farm_description   = "Android ${var.android_version} emulator (x86_64) with a real GPU; no network in the guest"
    farm_endpoints     = "adb"
    farm_hint_adb      = "adb connect {address}"
    farm_ready         = "exec"
    farm_ready_task    = "emulator"
    farm_ready_command = jsonencode(["cmd.exe", "/d", "/c", "type", "local\\ready"])
    farm_ready_output  = "1"
    farm_boot_timeout  = var.boot_timeout
  }

  parameterized {
    payload       = "forbidden"
    meta_required = ["farm_holder", "farm_duration", "farm_max_total", "farm_wait_until"]
  }

  group "device" {
    # Devices are disposable: a failed emulator is not restarted, and one
    # whose node is lost is not moved. The agent leases a new one.
    restart {
      attempts = 0
      mode     = "fail"
    }

    reschedule {
      attempts  = 0
      unlimited = false
    }

    constraint {
      attribute = "${attr.kernel.name}"
      value     = "windows"
    }

    constraint {
      attribute = "${attr.cpu.arch}"
      value     = "amd64"
    }

    constraint {
      attribute = "${meta.farm_gpu}"
      value     = "true"
    }

    constraint {
      attribute = "${meta.farm_android_sdk}"
      operator  = "is_set"
    }

    ephemeral_disk {
      size = var.disk
    }

    network {
      # Handed to agents: the relay to the emulator's adb.
      port "adb" {}
      # Used on 127.0.0.1 only; allocated so that leases never collide.
      port "console" {}
      port "adbd" {}
      port "adb_server" {}
      port "adb_register" {}
    }

    task "emulator" {
      driver = "raw_exec"

      config {
        command = "powershell.exe"
        args    = ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", "${NOMAD_TASK_DIR}\\run.ps1"]
      }

      env {
        FARM_ANDROID_SDK   = "${meta.farm_android_sdk}"
        FARM_SYSTEM_IMAGE  = var.system_image
        FARM_GUEST_MEMORY  = "${var.guest_memory}"
        FARM_GUEST_CPUS    = "${var.guest_cpus}"
        FARM_SCREEN        = var.screen
        FARM_EMULATOR_ARGS = var.emulator_args
      }

      template {
        destination     = "local/run.ps1"
        left_delimiter  = "[[["
        right_delimiter = "]]]"
        data            = <<-EOT
          # Boots one lease's Android emulator; see the comment at the top of
          # android-windows.nomad.hcl. Windows PowerShell 5.1, ASCII only.
          $ErrorActionPreference = 'Stop'
          $ProgressPreference = 'SilentlyContinue'

          $sdk = $env:FARM_ANDROID_SDK
          $taskDir = $env:NOMAD_TASK_DIR
          $userHome = Join-Path $taskDir 'android'
          $avdDir = Join-Path $userHome 'avd'
          $avdPath = Join-Path $avdDir 'lease.avd'
          $readyFile = Join-Path $taskDir 'ready'
          $emulatorLog = Join-Path $taskDir 'emulator.log'
          $consolePort = [int]$env:NOMAD_PORT_console
          $adbdPort = [int]$env:NOMAD_PORT_adbd
          $serverPort = [int]$env:NOMAD_PORT_adb_server
          $registerPort = [int]$env:NOMAD_PORT_adb_register
          $relayAddress = [System.Net.IPAddress]::Parse($env:NOMAD_IP_adb)
          $relayPort = [int]$env:NOMAD_PORT_adb
          $adb = Join-Path $sdk 'platform-tools\adb.exe'
          $serial = "127.0.0.1:$adbdPort"

          # A proxy in the node's environment would become the guest's proxy.
          foreach ($name in 'HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY', 'NO_PROXY') {
            Remove-Item -Path "Env:$name" -ErrorAction SilentlyContinue
          }
          # The lease's own AVD, adb key and settings, deleted with the allocation.
          $env:ANDROID_HOME = $sdk
          $env:ANDROID_SDK_ROOT = $sdk
          $env:ANDROID_USER_HOME = $userHome
          $env:ANDROID_EMULATOR_HOME = $userHome
          $env:ANDROID_AVD_HOME = $avdDir
          # The adb server below talks to this emulator only: it does not scan the
          # ports where the node user's own emulators listen (5555-5585).
          $env:ADB_LOCAL_TRANSPORT_MAX_PORT = '5553'
          # A starting emulator registers with the adb server on ANDROID_ADB_SERVER_PORT
          # (5037 by default), which then holds its only adb connection, and starts
          # that server when none answers. So it gets a port of its own, where a
          # listener below takes the call and hangs up: no adb server ever holds the
          # device but the agent's.
          $env:ANDROID_ADB_SERVER_PORT = "$registerPort"

          $register = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, $registerPort)
          $register.Start()
          function Close-Registrations {
            try {
              while ($register.Pending()) { $register.AcceptTcpClient().Dispose() }
            } catch {
              Write-Output "hanging up on a registration failed: $_"
            }
          }

          function Invoke-Adb {
            # adb writes progress to stderr, which Windows PowerShell turns into
            # terminating errors under 'Stop'.
            $ErrorActionPreference = 'Continue'
            $output = & $adb -P $serverPort @args 2>$null
            return ($output | Out-String).Trim()
          }

          $width, $rest = $env:FARM_SCREEN -split 'x', 2
          $height, $density = $rest -split '@', 2
          New-Item -ItemType Directory -Force -Path $avdPath | Out-Null
          $sysdir = $env:FARM_SYSTEM_IMAGE.Trim('/').Replace('/', '\') + '\'
          @(
            'avd.ini.encoding=UTF-8'
            'AvdId=lease'
            'avd.name=lease'
            'PlayStore.enabled=no'
            'abi.type=x86_64'
            'hw.cpu.arch=x86_64'
            "hw.cpu.ncore=$env:FARM_GUEST_CPUS"
            "hw.ramSize=$env:FARM_GUEST_MEMORY"
            "hw.lcd.width=$width"
            "hw.lcd.height=$height"
            "hw.lcd.density=$density"
            'hw.gpu.enabled=yes'
            'hw.gpu.mode=host'
            'hw.keyboard=yes'
            'hw.audioInput=no'
            'hw.audioOutput=no'
            "image.sysdir.1=$sysdir"
            'disk.dataPartition.size=6G'
            'fastboot.forceColdBoot=yes'
          ) | Set-Content -Encoding ascii -Path (Join-Path $avdPath 'config.ini')
          "path=$avdPath" | Set-Content -Encoding ascii -Path (Join-Path $avdDir 'lease.ini')

          # The guest gets no network: user-mode networking runs in this process, on the
          # node, where the guest's host alias is the node's loopback (adb, local services)
          # and every other address is the node's LAN and VPN. restrict=on drops all of
          # it; adb does not go through the guest network.
          $emulatorArgs = @(
            '-avd', 'lease', '-ports', "$consolePort,$adbdPort", '-no-window', '-gpu', 'host',
            '-no-snapshot', '-wipe-data', '-no-boot-anim', '-no-audio', '-no-metrics',
            '-wifi-user-mode-options', 'restrict=on', '-network-user-mode-options', 'restrict=on'
          ) + @($env:FARM_EMULATOR_ARGS -split '\s+' | Where-Object { $_ })
          Write-Output "starting the emulator: $($emulatorArgs -join ' ')"
          $emulator = Start-Process -FilePath (Join-Path $sdk 'emulator\emulator.exe') -ArgumentList $emulatorArgs `
            -NoNewWindow -PassThru -RedirectStandardOutput $emulatorLog -RedirectStandardError "$emulatorLog.err"

          function Stop-WithEmulatorLog([string]$message) {
            Write-Output $message
            Get-Content -Tail 40 -Path $emulatorLog, "$emulatorLog.err" -ErrorAction SilentlyContinue
            exit 1
          }

          # Wait for the boot through an adb server of our own, which reaches the
          # emulator by address, then stop it: the emulator serves one adb client at a
          # time, and that is the agent's.
          while ($true) {
            if ($emulator.HasExited) { Stop-WithEmulatorLog "the emulator exited with code $($emulator.ExitCode)" }
            Close-Registrations
            Invoke-Adb connect $serial | Out-Null
            if ((Invoke-Adb -s $serial shell getprop sys.boot_completed) -eq '1') { break }
            Start-Sleep -Seconds 2
          }
          $renderer = Invoke-Adb -s $serial shell 'dumpsys SurfaceFlinger | grep GLES'
          Write-Output "booted; $renderer"
          Invoke-Adb kill-server | Out-Null


          # Relay the adb port from the node's interface to the emulator. A peer that
          # resets mid-handshake costs its own connection, never the device. The
          # emulator serves one adb client, so a few connections are plenty.
          $listener = [System.Net.Sockets.TcpListener]::new($relayAddress, $relayPort)
          $listener.Start()
          Set-Content -Encoding ascii -NoNewline -Path $readyFile -Value '1'
          Write-Output "ready: adb on $($relayAddress):$relayPort"
          $pairs = [System.Collections.Generic.List[object]]::new()
          $accept = $listener.AcceptTcpClientAsync()
          while (-not $emulator.HasExited) {
            Close-Registrations
            $client = $null
            $upstream = $null
            try {
              if ($accept.Wait(500)) { $client = $accept.Result }
            } catch {
              Write-Output "accepting a connection failed: $_"
            }
            if ($accept.IsCompleted) { $accept = $listener.AcceptTcpClientAsync() }
            if ($client -and $pairs.Count -ge 4) {
              $client.Dispose()
            } elseif ($client) {
              try {
                $upstream = [System.Net.Sockets.TcpClient]::new()
                $upstream.Connect([System.Net.IPAddress]::Loopback, $adbdPort)
                $client.NoDelay = $true
                $upstream.NoDelay = $true
                $down = $client.GetStream()
                $up = $upstream.GetStream()
                $pairs.Add(@($client, $upstream, $down.CopyToAsync($up), $up.CopyToAsync($down)))
              } catch {
                Write-Output "relaying a connection failed: $_"
                $client.Dispose()
                if ($upstream) { $upstream.Dispose() }
              }
            }
            foreach ($pair in @($pairs)) {
              if ($pair[2].IsCompleted -or $pair[3].IsCompleted) {
                $pair[0].Dispose()
                $pair[1].Dispose()
                [void]$pairs.Remove($pair)
              }
            }
          }
          $listener.Stop()
          Stop-WithEmulatorLog "the emulator exited with code $($emulator.ExitCode)"
        EOT
      }

      resources {
        cpu    = var.cpu
        memory = var.memory
      }

      kill_timeout = "10s"
    }
  }
}
