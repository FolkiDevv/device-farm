# Android emulator (arm64) as a plain process on a macOS node with Apple
# silicon.
#
# The emulator runs the arm64 system image natively under Hypervisor.framework
# and renders with the node's GPU (`-gpu host`). It runs from the Android SDK
# installed on the node, so the node needs:
#
# - the Nomad client running in the signed-in user's session (a LaunchAgent,
#   not a LaunchDaemon): outside the user's session there is no GPU;
# - raw_exec enabled, `/usr/bin/python3` (the Command Line Tools), and node
#   meta `farm_android_sdk`, the SDK root with the emulator, platform-tools
#   and the system image this template names.
#
# Requests get this template only when they ask for `arch = "arm64"`
# (`farm_arch_required`): an app built for x86_64 alone does not run on it, so
# a request that names no architecture keeps the x86_64 emulators.
#
# Each lease gets its own AVD, adb key and data in the task directory, which
# Nomad deletes with the allocation, and boots it cold with wiped data.
#
# Ports, adb and readiness work as in android-windows.nomad.hcl: the emulator
# listens on 127.0.0.1 on ports Nomad allocated, outside the 5555-5585 range a
# local adb server scans; it registers on a port of the lease's own where a
# listener only hangs up; after boot, run.py relays the `adb` port, on the
# node's `network_interface`, to it, so the agent's adb client is the only one.
# The exec readiness check reads local/ready, and needs the broker's Nomad
# token to have `alloc-node-exec`.
#
# Access: the adb endpoint has no password; whoever reaches the port controls
# the device. Bind the node's interface to the agents' network only.
#
# Everything that depends on the installation is a variable: set real values
# in `<FARM_TEMPLATE_VARS_DIR>/android-macos.vars.hcl` (see
# android-macos.vars.example.hcl).

variable "system_image" {
  type        = string
  description = "System image directory under the SDK root."
  default     = "system-images/android-34/google_apis/arm64-v8a"
}

variable "android_version" {
  type        = string
  description = "Shown to agents; keep it in step with the system image."
  default     = "14"
}

variable "guest_memory" {
  type        = number
  description = "Memory of the Android guest, in MiB. The emulator raises less than its minimum for the image (4096 for Android 14 arm64, measured with emulator 37.3) to that minimum."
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
  description = "Memory reserved per device, in MiB. Nomad packs nodes by this number, but raw_exec does not cap it on macOS: measure the emulator on the node (see README)."
  default     = 6144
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
  description = "Higher wins when several templates offer android for arm64."
  default     = 10
}

job "android-macos" {
  type        = "batch"
  datacenters = ["*"]

  meta {
    farm_device        = "android"
    farm_arch          = "arm64"
    farm_arch_required = "true"
    farm_gpu           = "true"
    farm_preference    = "${var.preference}"
    farm_description   = "Android ${var.android_version} emulator (arm64, only with arch: arm64) with a real GPU; no network in the guest"
    farm_endpoints     = "adb"
    farm_hint_adb      = "adb connect {address}"
    farm_ready         = "exec"
    farm_ready_task    = "emulator"
    farm_ready_command = jsonencode(["/bin/sh", "-c", "cat \"$NOMAD_TASK_DIR/ready\""])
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
      value     = "darwin"
    }

    constraint {
      attribute = "${attr.cpu.arch}"
      value     = "arm64"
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
        command = "/usr/bin/python3"
        args    = ["-I", "${NOMAD_TASK_DIR}/run.py"]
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
        destination     = "local/run.py"
        left_delimiter  = "[[["
        right_delimiter = "]]]"
        data            = <<-EOT
          # Boots one lease's Android emulator; see the comment at the top of
          # android-macos.nomad.hcl. Python 3.9 (the Command Line Tools'), standard
          # library only.
          import asyncio
          import os
          import signal
          import subprocess
          import sys
          import time

          env = os.environ
          sdk = env["FARM_ANDROID_SDK"]
          task_dir = env["NOMAD_TASK_DIR"]
          user_home = os.path.join(task_dir, "android")
          avd_dir = os.path.join(user_home, "avd")
          avd_path = os.path.join(avd_dir, "lease.avd")
          ready_file = os.path.join(task_dir, "ready")
          emulator_log = os.path.join(task_dir, "emulator.log")
          console_port = int(env["NOMAD_PORT_console"])
          adbd_port = int(env["NOMAD_PORT_adbd"])
          server_port = int(env["NOMAD_PORT_adb_server"])
          register_port = int(env["NOMAD_PORT_adb_register"])
          relay_host = env["NOMAD_IP_adb"]
          relay_port = int(env["NOMAD_PORT_adb"])
          adb = os.path.join(sdk, "platform-tools", "adb")
          serial = "127.0.0.1:%d" % adbd_port


          def log(message):
              print(message, flush=True)


          # A proxy in the node's environment would become the guest's proxy.
          for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"):
              env.pop(name, None)
              env.pop(name.lower(), None)
          # The lease's own AVD, adb key and settings, deleted with the allocation.
          env["ANDROID_HOME"] = sdk
          env["ANDROID_SDK_ROOT"] = sdk
          env["ANDROID_USER_HOME"] = user_home
          env["ANDROID_EMULATOR_HOME"] = user_home
          env["ANDROID_AVD_HOME"] = avd_dir
          # The adb server below talks to this emulator only: it does not scan the
          # ports where the node user's own emulators listen (5555-5585).
          env["ADB_LOCAL_TRANSPORT_MAX_PORT"] = "5553"
          # A starting emulator registers with the adb server on
          # ANDROID_ADB_SERVER_PORT (5037 by default), which then holds its only adb
          # connection, and starts that server when none answers. So it gets a port
          # of its own, where a listener below takes the call and hangs up.
          env["ANDROID_ADB_SERVER_PORT"] = str(register_port)


          def adb_run(*args):
              try:
                  done = subprocess.run(
                      [adb, "-P", str(server_port)] + list(args),
                      stdout=subprocess.PIPE,
                      stderr=subprocess.DEVNULL,
                      timeout=10,
                  )
              except subprocess.TimeoutExpired:
                  return ""
              return done.stdout.decode(errors="replace").strip()


          def write_avd():
              width, rest = env["FARM_SCREEN"].split("x", 1)
              height, density = rest.split("@", 1)
              os.makedirs(avd_path, exist_ok=True)
              sysdir = env["FARM_SYSTEM_IMAGE"].strip("/") + "/"
              config = [
                  "avd.ini.encoding=UTF-8",
                  "AvdId=lease",
                  "avd.name=lease",
                  "PlayStore.enabled=no",
                  "abi.type=arm64-v8a",
                  "hw.cpu.arch=arm64",
                  "hw.cpu.ncore=%s" % env["FARM_GUEST_CPUS"],
                  "hw.ramSize=%s" % env["FARM_GUEST_MEMORY"],
                  "hw.lcd.width=%s" % width,
                  "hw.lcd.height=%s" % height,
                  "hw.lcd.density=%s" % density,
                  "hw.gpu.enabled=yes",
                  "hw.gpu.mode=host",
                  "hw.keyboard=yes",
                  "hw.audioInput=no",
                  "hw.audioOutput=no",
                  "image.sysdir.1=%s" % sysdir,
                  "disk.dataPartition.size=6G",
                  "fastboot.forceColdBoot=yes",
              ]
              with open(os.path.join(avd_path, "config.ini"), "w") as file:
                  file.write("\n".join(config) + "\n")
              with open(os.path.join(avd_dir, "lease.ini"), "w") as file:
                  file.write("path=%s\n" % avd_path)


          async def hang_up(reader, writer):
              writer.close()


          async def pipe(reader, writer):
              try:
                  while True:
                      data = await reader.read(65536)
                      if not data:
                          break
                      writer.write(data)
                      await writer.drain()
              except (ConnectionError, OSError):
                  pass
              finally:
                  writer.close()


          # The emulator serves one adb client, so a few connections are plenty.
          pairs = []


          async def relay(reader, writer):
              if len(pairs) >= 4:
                  writer.close()
                  return
              pairs.append(writer)
              try:
                  up_reader, up_writer = await asyncio.open_connection("127.0.0.1", adbd_port)
              except OSError as error:
                  log("relaying a connection failed: %s" % error)
                  writer.close()
                  pairs.remove(writer)
                  return
              try:
                  await asyncio.gather(pipe(reader, up_writer), pipe(up_reader, writer))
              finally:
                  pairs.remove(writer)


          def tail_log():
              for path in (emulator_log,):
                  try:
                      with open(path, errors="replace") as file:
                          for line in file.readlines()[-40:]:
                              log(line.rstrip())
                  except OSError:
                      pass


          async def main():
              loop = asyncio.get_running_loop()
              stopping = asyncio.Event()
              for sig in (signal.SIGINT, signal.SIGTERM):
                  loop.add_signal_handler(sig, stopping.set)
              # No idle sleep while the device runs.
              subprocess.Popen(["/usr/bin/caffeinate", "-i", "-w", str(os.getpid())])

              register = await asyncio.start_server(hang_up, "127.0.0.1", register_port)
              write_avd()
              # The guest gets no network: user-mode networking runs on the node, where
              # the guest's host alias is the node's loopback and every other address
              # is the node's LAN and VPN. restrict=on drops all of it; adb does not go
              # through the guest network. On macOS the emulator hands Wi-Fi to netsimd
              # (WiFiPacketStream), which ignores restrict=on, so Wi-Fi goes back to
              # the emulator's own user-mode network.
              args = [
                  "-avd", "lease", "-ports", "%d,%d" % (console_port, adbd_port),
                  "-no-window", "-gpu", "host", "-no-snapshot", "-wipe-data",
                  "-no-boot-anim", "-no-audio", "-no-metrics",
                  "-feature", "-WiFiPacketStream",
                  "-wifi-user-mode-options", "restrict=on",
                  "-network-user-mode-options", "restrict=on",
              ] + env["FARM_EMULATOR_ARGS"].split()
              log("starting the emulator: %s" % " ".join(args))
              with open(emulator_log, "wb") as out:
                  emulator = subprocess.Popen(
                      [os.path.join(sdk, "emulator", "emulator")] + args,
                      stdout=out,
                      stderr=subprocess.STDOUT,
                      stdin=subprocess.DEVNULL,
                  )

              def stop_emulator():
                  if emulator.poll() is None:
                      emulator.terminate()
                      try:
                          emulator.wait(timeout=5)
                      except subprocess.TimeoutExpired:
                          emulator.kill()
                          emulator.wait()

              # Every way out of here, an exception included, stops the emulator.
              async def boot_and_relay():
                  # Wait for the boot through an adb server of our own, which reaches the
                  # emulator by address, then stop it: the emulator serves one adb client
                  # at a time, and that is the agent's. The server runs in the foreground,
                  # a child of this task: a daemon would leave the task's process tree and
                  # outlive the lease.
                  adb_server = subprocess.Popen(
                      [adb, "-P", str(server_port), "nodaemon", "server"],
                      stdout=subprocess.DEVNULL,
                      stderr=subprocess.DEVNULL,
                      stdin=subprocess.DEVNULL,
                  )
                  try:
                      while True:
                          if stopping.is_set():
                              stop_emulator()
                              return 0
                          if emulator.poll() is not None:
                              log("the emulator exited with code %d" % emulator.returncode)
                              tail_log()
                              return 1
                          await loop.run_in_executor(None, adb_run, "connect", serial)
                          booted = await loop.run_in_executor(
                              None, adb_run, "-s", serial, "shell", "getprop", "sys.boot_completed"
                          )
                          if booted == "1":
                              break
                          await asyncio.sleep(2)
                      renderer = await loop.run_in_executor(
                          None, adb_run, "-s", serial, "shell", "dumpsys SurfaceFlinger | grep GLES"
                      )
                      log("booted; %s" % renderer)
                  finally:
                      # adb ignores SIGTERM; kill-server asks it to exit.
                      await loop.run_in_executor(None, adb_run, "kill-server")
                      try:
                          adb_server.wait(timeout=5)
                      except subprocess.TimeoutExpired:
                          adb_server.kill()
                          adb_server.wait()

                  # Relay the adb port from the node's interface to the emulator.
                  server = await asyncio.start_server(relay, relay_host, relay_port)
                  with open(ready_file, "w") as file:
                      file.write("1")
                  log("ready: adb on %s:%d" % (relay_host, relay_port))
                  while not stopping.is_set() and emulator.poll() is None:
                      try:
                          await asyncio.wait_for(stopping.wait(), 1)
                      except asyncio.TimeoutError:
                          pass
                  server.close()
                  register.close()
                  if stopping.is_set():
                      stop_emulator()
                      return 0
                  log("the emulator exited with code %d" % emulator.returncode)
                  tail_log()
                  return 1

              try:
                  return await boot_and_relay()
              finally:
                  stop_emulator()
                  register.close()


          try:
              code = asyncio.run(main())
          finally:
              # A booted emulator starts an adb server of its own on the register port, a
              # daemon that leaves this task's process tree: end it with the lease.
              subprocess.run(
                  ["/usr/bin/pkill", "-KILL", "-f", "adb -L tcp:%d " % register_port],
                  stdout=subprocess.DEVNULL,
                  stderr=subprocess.DEVNULL,
              )
          sys.exit(code)
        EOT
      }

      resources {
        cpu    = var.cpu
        memory = var.memory
      }

      kill_timeout = "30s"
    }
  }
}
