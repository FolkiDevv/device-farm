# macOS VM on a macOS node with Apple silicon, run by Lume
# (https://github.com/trycua/cua/tree/main/libs/lume) on Apple's
# Virtualization framework.
#
# Each lease clones the node's reference VM (an APFS clone: instant, and it
# takes only the blocks the lease writes), boots the clone, sets the password
# of `farm` to the lease secret and relays the `ssh` port, on the node's
# `network_interface`, to the VM's SSH. When the task stops, the clone is
# stopped and deleted. images/macos/build.sh builds the reference VM. A task
# that dies before deleting its clone leaves it behind; the next task on the
# node, once it holds the node's VM lock (a file in the VM storage), deletes
# every `lease-*` clone before it clones.
#
# The node needs:
#
# - the Nomad client running in the signed-in user's session (a LaunchAgent):
#   the Virtualization framework runs VMs for a user;
# - raw_exec enabled and `/usr/bin/python3` (the Command Line Tools);
# - node meta `farm_lume` (the lume binary), `farm_lume_storage` (the
#   directory with the reference VM, where the clones go), `farm_macos_base`
#   (the reference VM's name) and `farm_macos_key` (the private key whose
#   public half the reference VM's `farm` accepts; only the node has it);
# - `max_kill_timeout` of at least this task's `kill_timeout` in the client's
#   config (Nomad's default, 30s, would cut the clone's deletion short).
#
# One VM per node: the `vm_slot` port is static, so a node holds one lease of
# this template or of ios.nomad.hcl at a time and further leases queue (Apple's
# license allows two macOS VMs on a Mac besides the host; memory is the tighter
# limit).
#
# The guest reaches the Internet through the node (the Virtualization
# framework's NAT). Keep it off the node's own ports and private networks with
# the node's firewall (see README).
#
# Readiness: run.py writes local/ready once SSH answers with the lease secret
# set, an app on the VM's screen keeps the focus and Cua Driver sees and uses
# it (images/macos/gui-check.sh, in the reference VM) and the relay listens. A
# VM that fails the check fails the lease, and so does one built before the
# check existed. images/macos/refresh.sh, on a schedule, keeps the driver's
# consent to screen capture from lapsing. exec into a raw_exec
# task needs the broker's Nomad token to have `alloc-node-exec`.
#
# Everything that depends on the installation is a variable: set real values
# in `<FARM_TEMPLATE_VARS_DIR>/macos.vars.hcl` (see macos.vars.example.hcl).

variable "macos_version" {
  type        = string
  description = "Shown to agents; keep it in step with the reference VM."
  default     = "26"
}

variable "guest_memory" {
  type        = number
  description = "Memory of the VM, in MiB."
  default     = 6144
}

variable "guest_cpus" {
  type        = number
  description = "vCPUs of the VM."
  default     = 4
}

variable "min_free_disk" {
  type        = number
  description = "The lease ends when free space on the volume of the VM storage falls below this many MiB: the clone grows with what the lease writes, and Lume cannot cap it."
  default     = 51200
}

variable "memory" {
  type        = number
  description = "Memory reserved per device, in MiB. Nomad packs nodes by this number, but raw_exec does not cap it on macOS: measure the VM on the node (see README)."
  default     = 6656
}

variable "cpu" {
  type        = number
  description = "CPU reserved per device, in MHz."
  default     = 4000
}

variable "boot_timeout" {
  type        = string
  description = "Longest time from placement to a booted VM with SSH and a screen apps can use."
  default     = "5m"
}

variable "vm_slot_port" {
  type        = number
  description = "A static port nothing listens on, outside the dynamic range: holding it makes a lease the node's only macOS VM. The same as in ios.nomad.hcl."
  default     = 19999
}

variable "preference" {
  type        = number
  description = "Higher wins when several templates offer macos."
  default     = 10
}

job "macos" {
  type        = "batch"
  datacenters = ["*"]

  meta {
    farm_device        = "macos"
    farm_arch          = "arm64"
    farm_gpu           = "false"
    farm_preference    = "${var.preference}"
    farm_description   = "macOS ${var.macos_version} VM (arm64): SSH as farm (admin, passwordless sudo), password in the hint; screenshots, clicks and typing with cua-driver over SSH"
    farm_endpoints     = "ssh"
    farm_hint_ssh      = "ssh farm@{host} -p {port} (password {alloc_id}; the shell is zsh); to see and use the screen: /usr/local/bin/cua-driver --help"
    farm_ready         = "exec"
    farm_ready_task    = "vm"
    farm_ready_command = jsonencode(["/bin/sh", "-c", "cat \"$NOMAD_TASK_DIR/ready\""])
    farm_ready_output  = "1"
    farm_boot_timeout  = var.boot_timeout
  }

  parameterized {
    payload       = "forbidden"
    meta_required = ["farm_holder", "farm_duration", "farm_max_total", "farm_wait_until"]
  }

  group "device" {
    # Devices are disposable: a failed VM is not restarted, and one whose node
    # is lost is not moved. The agent leases a new one.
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
      attribute = "${meta.farm_macos_base}"
      operator  = "is_set"
    }

    constraint {
      attribute = "${meta.farm_macos_key}"
      operator  = "is_set"
    }

    constraint {
      attribute = "${meta.farm_lume}"
      operator  = "is_set"
    }

    constraint {
      attribute = "${meta.farm_lume_storage}"
      operator  = "is_set"
    }

    network {
      # Handed to agents: the relay to the VM's SSH.
      port "ssh" {}
      port "vm_slot" {
        static = var.vm_slot_port
      }
    }

    task "vm" {
      driver = "raw_exec"

      config {
        command = "/usr/bin/python3"
        args    = ["-I", "${NOMAD_TASK_DIR}/run.py"]
      }

      env {
        FARM_LUME          = "${meta.farm_lume}"
        FARM_LUME_STORAGE  = "${meta.farm_lume_storage}"
        FARM_VM_BASE       = "${meta.farm_macos_base}"
        FARM_MACOS_KEY     = "${meta.farm_macos_key}"
        FARM_GUEST_MEMORY  = "${var.guest_memory}"
        FARM_GUEST_CPUS    = "${var.guest_cpus}"
        FARM_MIN_FREE_DISK = "${var.min_free_disk}"
        # macOS keeps per machine that farm's Setup Assistant is finished: on another one it opens
        # again and takes the focus from every app.
        FARM_VM_SAME_MACHINE = "true"
        # The reference VM carries it: images/macos/gui-check.sh.
        FARM_GUEST_PREPARE = "/bin/sh /usr/local/libexec/farm/gui-check.sh"
      }

      template {
        destination     = "local/run.py"
        left_delimiter  = "[[["
        right_delimiter = "]]]"
        data            = <<-EOT
          # Runs one lease's macOS VM; see the comment at the top of the template.
          # macos.nomad.hcl and ios.nomad.hcl carry the same script, differing only in
          # the task's environment: a broker test fails when the copies drift apart.
          # Python 3.9 (the Command Line Tools'), standard library only.
          import asyncio
          import base64
          import fcntl
          import json
          import os
          import shutil
          import signal
          import socket
          import subprocess
          import sys

          env = os.environ
          lume = env["FARM_LUME"]
          storage = env["FARM_LUME_STORAGE"]
          base = env["FARM_VM_BASE"]
          key = env["FARM_MACOS_KEY"]
          # A command for the guest's shell, run as `farm`; the lease is ready once it succeeds.
          # It may run twice: a dropped connection (exit 255 of ssh) starts it again.
          guest_prepare = env.get("FARM_GUEST_PREPARE", "")
          # Lume makes every clone a machine of its own. "true" keeps the clone the same
          # machine as the reference VM, for what Apple signed for that machine alone.
          # Never two such VMs at once: the node's VM lock sees to that.
          same_machine = env.get("FARM_VM_SAME_MACHINE", "") == "true"
          task_dir = env["NOMAD_TASK_DIR"]
          secret = env["NOMAD_ALLOC_ID"]
          # The clone's name: Nomad's allocation id, so leftovers of a lease are
          # recognisable (`lease-`) and never collide.
          name = "lease-" + secret
          ready_file = os.path.join(task_dir, "ready")
          vm_log = os.path.join(task_dir, "vm.log")
          relay_host = env["NOMAD_IP_ssh"]
          relay_port = int(env["NOMAD_PORT_ssh"])
          min_free = int(env["FARM_MIN_FREE_DISK"]) * 1024 * 1024
          start_margin = 10 * 1024 * 1024 * 1024
          ssh_options = [
              "-i", key, "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes",
              "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null",
              "-o", "LogLevel=ERROR", "-o", "ConnectTimeout=5",
          ]

          for variable in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"):
              env.pop(variable, None)
              env.pop(variable.lower(), None)


          def log(message):
              print(message, flush=True)


          def kcpassword(password):
              """/etc/kcpassword for autologin: the password XORed with Apple's fixed key."""
              key = [0x7D, 0x89, 0x52, 0x23, 0xD2, 0xBC, 0xDD, 0xEA, 0xA3, 0xB9, 0x1F]
              data = password.encode() + b"\0"
              data += b"\0" * (-len(data) % 12)
              return base64.b64encode(bytes(b ^ key[i % len(key)] for i, b in enumerate(data))).decode()


          def run(args, stdin=None, timeout=120, stderr=subprocess.STDOUT):
              try:
                  done = subprocess.run(
                      args,
                      input=stdin,
                      stdout=subprocess.PIPE,
                      stderr=stderr,
                      timeout=timeout,
                  )
              except subprocess.TimeoutExpired:
                  return 124, "timed out"
              return done.returncode, done.stdout.decode(errors="replace").strip()


          def lume_run(*args, timeout=120):
              return run([lume] + list(args) + ["--storage", storage], timeout=timeout)


          def details(vm):
              """What Lume knows about a VM; `lume get` may log before its JSON."""
              code, out = run(
                  [lume, "get", vm, "--format", "json", "--storage", storage],
                  timeout=30,
                  stderr=subprocess.DEVNULL,
              )
              if code != 0:
                  return {}
              info = None
              for i, char in enumerate(out):
                  if char in "[{":
                      try:
                          info = json.JSONDecoder().raw_decode(out, i)[0]
                          break
                      except ValueError:
                          pass
              if isinstance(info, list):
                  info = info[0] if info else None
              return info if isinstance(info, dict) else {}


          def address():
              """The VM's address once it has one."""
              return details(name).get("ipAddress") or None


          def remove_clone(clone=name):
              lume_run("stop", clone, timeout=20)
              code, out = lume_run("delete", clone, "--force", timeout=60)
              path = os.path.join(storage, clone)
              if code != 0 and os.path.isdir(path):
                  # Lume deletes only a whole VM; a clone cut short is a plain directory.
                  log("lume could not delete the clone %s (%s); removing its directory" % (clone, out.strip()))
                  shutil.rmtree(path, ignore_errors=True)


          def remove_leftovers():
              """Every lease's clone: this task holds the node's VM lock."""
              for entry in sorted(os.listdir(storage)):
                  if entry.startswith("lease-") and os.path.isdir(os.path.join(storage, entry)):
                      if entry != name:
                          log("deleting the leftover clone %s" % entry)
                      remove_clone(entry)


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


          async def main():
              loop = asyncio.get_running_loop()
              stopping = asyncio.Event()
              for sig in (signal.SIGINT, signal.SIGTERM):
                  loop.add_signal_handler(sig, stopping.set)
              # No idle sleep while the VM runs.
              subprocess.Popen(["/usr/bin/caffeinate", "-i", "-w", str(os.getpid())])

              # Nomad frees a stopping allocation's vm_slot at once, while its
              # task may still be deleting its clone: the next task waits for
              # the lock, which the kernel drops when a task exits.
              lock = open(os.path.join(storage, ".farm-vm.lock"), "w")
              waiting = False
              while True:
                  try:
                      fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                      break
                  except BlockingIOError:
                      if stopping.is_set():
                          return 0
                      if not waiting:
                          log("waiting for the node's previous VM to be removed")
                          waiting = True
                      await asyncio.sleep(1)

              await loop.run_in_executor(None, remove_leftovers)
              free = shutil.disk_usage(storage).free
              # A margin over the floor the running VM is held to, so a lease does
              # not end as soon as it writes.
              if free < min_free + start_margin:
                  log("only %d MiB free, below min_free_disk (%d MiB) + %d MiB: no VM" % (free // 1048576, min_free // 1048576, start_margin // 1048576))
                  return 1
              try:
                  code, out = await loop.run_in_executor(
                      None, lambda: run([lume, "clone", base, name, "--source-storage", storage, "--dest-storage", storage], timeout=600)
                  )
                  if code != 0:
                      log("cloning %s failed: %s" % (base, out))
                      return 1
                  if stopping.is_set():
                      return 0
                  return await serve(loop, stopping)
              finally:
                  await loop.run_in_executor(None, remove_clone)


          async def prepare(guest, gave_up):
              """Runs guest_prepare in the guest: its exit code and output, or None
              when `gave_up` turned true first."""
              last_error = None
              while not gave_up():
                  # A guest that has just booted is busy, and its SSH may take longer
                  # than ssh_options allow; ssh keeps the first value of an option.
                  process = await asyncio.create_subprocess_exec(
                      "/usr/bin/ssh", "-o", "ConnectTimeout=30", *ssh_options, "-o", "ServerAliveInterval=15",
                      "farm@" + guest, guest_prepare,
                      stdin=asyncio.subprocess.DEVNULL,
                      stdout=asyncio.subprocess.PIPE,
                      stderr=asyncio.subprocess.STDOUT,
                  )
                  output = asyncio.ensure_future(process.communicate())
                  while not output.done():
                      if gave_up():
                          process.kill()
                          await output
                          return None
                      await asyncio.wait({output}, timeout=1)
                  out = output.result()[0].decode(errors="replace").strip()
                  # 255 is ssh's own failure: no connection, or a lost one.
                  if process.returncode != 255:
                      return process.returncode, out
                  if out != last_error:
                      log("reaching the guest to prepare it failed: %s" % out)
                      last_error = out
                  await asyncio.sleep(2)
              return None


          async def serve(loop, stopping):
              settings = ["--cpu", env["FARM_GUEST_CPUS"], "--memory", "%sMB" % env["FARM_GUEST_MEMORY"]]
              if same_machine:
                  identifier = (await loop.run_in_executor(None, details, base)).get("machineIdentifier")
                  if not identifier:
                      log("lume gave no machine identifier for %s" % base)
                      return 1
                  settings += ["--machine-identifier", identifier]
              code, out = await loop.run_in_executor(None, lambda: lume_run("set", name, *settings))
              if code != 0:
                  log("setting up the clone failed: %s" % out)
                  return 1
              if stopping.is_set():
                  return 0
              with open(vm_log, "wb") as out_file:
                  vm = subprocess.Popen(
                      [lume, "run", name, "--storage", storage, "--display", "none",
                       "--vnc", "disabled", "--no-audio-device", "--no-clipboard-device"],
                      stdout=out_file,
                      stderr=subprocess.STDOUT,
                      stdin=subprocess.DEVNULL,
                  )

              def stop_vm():
                  if vm.poll() is None:
                      vm.terminate()
                      try:
                          vm.wait(timeout=10)
                      except subprocess.TimeoutExpired:
                          vm.kill()
                          vm.wait()

              def failed(message):
                  log(message)
                  try:
                      with open(vm_log, errors="replace") as file:
                          for line in file.readlines()[-40:]:
                              log(line.rstrip())
                  except OSError:
                      pass
                  return 1

              # Every way out of here, an exception included, stops the VM
              # before main() deletes the clone.
              async def boot_and_relay():
                  # Wait for SSH, then set the lease secret as the password of `farm`.
                  # SSH answers before the login window signs `farm` in with the
                  # reference VM's password (/etc/kcpassword), so the change waits
                  # for that sign-in, up to 30s; /etc/kcpassword then gets the
                  # secret too, so `farm` signs in again after a reboot. The guest
                  # also tries a port the task listens on at the node, on vmnet's
                  # gateway and on the address agents use: the node's packet filter
                  # must keep guests off the node (see README).
                  probe = socket.socket(socket.AF_INET6)
                  probe.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
                  probe.bind(("::", 0))
                  probe.listen(1)
                  set_password = (
                      "read -r pw; read -r kc; "
                      "i=0; while [ \"$(stat -f %Su /dev/console)\" != farm ] && [ $i -lt 30 ]; do sleep 1; i=$((i+1)); done; "
                      'c=$(stat -f %Su /dev/console); echo "console=$c"; [ "$c" = farm ] || exit 5; '
                      "gw=$(route -n get default 2>/dev/null | awk '/gateway:/ {print $2}'); "
                      'if [ -z "$gw" ]; then echo "node=unknown: no default route"; exit 3; fi; '
                      'probe=$( (nc -z -G 2 "$gw" PROBE_PORT >/dev/null 2>&1 && echo open) & '
                      '(nc -z -G 2 RELAY_HOST PROBE_PORT >/dev/null 2>&1 && echo open) & wait ); '
                      'case "$probe" in *open*) echo node=open; exit 4;; esac; '
                      "echo node=closed; "
                      'sudo -n /usr/bin/dscl . -passwd /Users/farm "$pw" && '
                      'echo "$kc" | /usr/bin/base64 -D | sudo -n /usr/bin/tee /etc/kcpassword >/dev/null && '
                      # Host keys of its own: an earlier lease could have copied the reference VM's.
                      "sudo -n /bin/sh -c 'rm -f /etc/ssh/ssh_host_*; ssh-keygen -A >/dev/null'"
                  ).replace("PROBE_PORT", str(probe.getsockname()[1])).replace("RELAY_HOST", relay_host)
                  lines = "%s\n%s\n" % (secret, kcpassword(secret))
                  guest = None
                  last_error = None
                  while True:
                      if stopping.is_set():
                          stop_vm()
                          return 0
                      if vm.poll() is not None:
                          return failed("the VM exited with code %d" % vm.returncode)
                      guest = guest or await loop.run_in_executor(None, address)
                      if guest:
                          code, out = await loop.run_in_executor(
                              None,
                              lambda: run(
                                  ["/usr/bin/ssh"] + ssh_options + ["farm@" + guest, set_password],
                                  stdin=lines.encode(),
                                  timeout=45,
                              ),
                          )
                          lines_out = out.splitlines()
                          if "node=open" in lines_out:
                              stop_vm()
                              log("the VM reaches the node's own ports: the node's packet filter must keep guests off the node")
                              return 1
                          if code == 0 and "node=closed" in lines_out:
                              probe.close()
                              break
                          # Each new reason once: a key or sudo problem shows in the task log.
                          if out != last_error:
                              log("setting the password at %s failed: %s" % (guest, out or "exit %d" % code))
                              last_error = out
                          # The address may be stale (a lease of an earlier VM): look it up again.
                          guest = None
                      await asyncio.sleep(2)
                  log("booted at %s; the lease secret is farm's password" % guest)

                  if guest_prepare:
                      done = await prepare(guest, lambda: stopping.is_set() or vm.poll() is not None)
                      if stopping.is_set():
                          stop_vm()
                          return 0
                      if done is None:
                          return failed("the VM exited with code %d" % vm.returncode)
                      code, out = done
                      if code != 0:
                          return failed("preparing the guest failed with exit %d: %s" % (code, out))
                      log("prepared the guest: %s" % out)

                  pairs = []

                  async def relay(reader, writer):
                      if len(pairs) >= 16:
                          writer.close()
                          return
                      pairs.append(writer)
                      nonlocal guest
                      try:
                          up_reader, up_writer = await asyncio.wait_for(asyncio.open_connection(guest, 22), 5)
                      except (OSError, asyncio.TimeoutError):
                          # A reboot inside the lease may have brought a new address.
                          guest = await loop.run_in_executor(None, address) or guest
                          try:
                              up_reader, up_writer = await asyncio.wait_for(asyncio.open_connection(guest, 22), 5)
                          except (OSError, asyncio.TimeoutError) as error:
                              log("relaying a connection failed: %s" % error)
                              writer.close()
                              pairs.remove(writer)
                              return
                      try:
                          await asyncio.gather(pipe(reader, up_writer), pipe(up_reader, writer))
                      finally:
                          pairs.remove(writer)

                  server = await asyncio.start_server(relay, relay_host, relay_port)
                  with open(ready_file, "w") as file:
                      file.write("1")
                  log("ready: ssh on %s:%d" % (relay_host, relay_port))
                  while not stopping.is_set() and vm.poll() is None:
                      if shutil.disk_usage(storage).free < min_free:
                          server.close()
                          stop_vm()
                          return failed("free disk fell below %d MiB: stopping the VM" % (min_free // 1048576))
                      try:
                          await asyncio.wait_for(stopping.wait(), 5)
                      except asyncio.TimeoutError:
                          pass
                  server.close()
                  if stopping.is_set():
                      stop_vm()
                      return 0
                  return failed("the VM exited with code %d" % vm.returncode)

              try:
                  return await boot_and_relay()
              finally:
                  stop_vm()


          sys.exit(asyncio.run(main()))
        EOT
      }

      resources {
        cpu    = var.cpu
        memory = var.memory
      }

      # Stopping the VM and deleting the clone take seconds; a stop that comes
      # during boot waits for an SSH attempt (45s) and Lume's timeouts (90s).
      # Needs the client's max_kill_timeout.
      kill_timeout = "3m"
    }
  }
}
