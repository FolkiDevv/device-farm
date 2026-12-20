# Windows 11 VM in a Docker container on a Linux x86_64 node with KVM.
#
# The image (images/windows/build.sh) holds QEMU, an installed and
# configured Windows disk, and farm-windows, which runs each lease on a
# qcow2 overlay in the container's writable layer: the reference disk is
# never written, and the overlay goes with the container when the lease
# ends. An image built with a saved VM (the default) resumes Windows from
# memory instead of booting it: a lease is ready in about 15 seconds, not 50.
# The image exists only in the Docker of the node that built it, and its
# saved VM resumes only on the CPU model it was saved on. So a node offers
# Windows only once it names both in its metadata, as build.sh prints:
# `farm_windows_image` (the image tag) and `farm_windows_cpu` (its CPU
# model). On other nodes a lease waits in the queue.
#
# Disk is not capped by Nomad: the overlay is on the node's disk, which
# Docker can cap only on XFS with project quotas. So farm-windows ends the
# lease once the overlay takes `disk` MiB (see README).
#
# Agents get SSH (PowerShell) and Remote Desktop, both signing in as `farm`
# with the lease secret as password: the allocation id, which Nomad makes
# random for each allocation. The broker fills it into the hints as
# {alloc_id}; the task hands NOMAD_ALLOC_ID to farm-windows, which sets it in
# Windows before the lease is ready, as the readiness check reports.
#
# Everything that depends on the installation is a variable: set real values
# in `<FARM_TEMPLATE_VARS_DIR>/windows.vars.hcl` (see
# windows.vars.example.hcl).

variable "windows_version" {
  type        = string
  description = "Shown to agents; keep it in step with the image."
  default     = "11"
}

variable "guest_memory" {
  type        = string
  description = "Memory of the Windows VM, as QEMU's -m takes it. An image with a saved VM uses the memory it was saved with."
  default     = "4G"
}

variable "guest_cpus" {
  type        = number
  description = "vCPUs of the Windows VM. An image with a saved VM uses the count it was saved with."
  default     = 2
}

variable "memory" {
  type        = number
  description = "Memory reserved per device, in MiB. A 4G VM takes about 4.1 GiB with QEMU; Nomad packs nodes by this."
  default     = 4608
}

variable "cpu" {
  type        = number
  description = "CPU reserved per device, in MHz."
  default     = 4000
}

variable "boot_timeout" {
  type        = string
  description = "Longest time from placement to a device that takes the lease password. Keep it over 4m: farm-windows waits that long for SSH and logs why it gave up."
  default     = "5m"
}

variable "disk" {
  type        = number
  description = "Most a lease's overlay may take on the node's disk, in MiB, before the lease ends; 0 for no limit."
  default     = 20480
}

variable "preference" {
  type        = number
  description = "Higher wins when several templates offer windows."
  default     = 10
}

job "windows" {
  type        = "batch"
  datacenters = ["*"]

  meta {
    farm_device        = "windows"
    farm_arch          = "x86_64"
    farm_gpu           = "false"
    farm_preference    = "${var.preference}"
    farm_description   = "Windows ${var.windows_version} VM (x86_64): SSH with PowerShell and Remote Desktop, user farm, password in the hints"
    farm_endpoints     = "ssh,rdp"
    farm_hint_ssh      = "ssh farm@{host} -p {port} (password {alloc_id}; the shell is PowerShell)"
    farm_hint_rdp      = "xfreerdp /v:{address} /u:farm /p:{alloc_id} /cert:ignore"
    farm_ready         = "exec"
    farm_ready_task    = "windows"
    farm_ready_command = jsonencode(["farm-windows-ready"])
    farm_ready_output  = "1"
    farm_boot_timeout  = var.boot_timeout
  }

  parameterized {
    payload       = "forbidden"
    meta_required = ["farm_holder", "farm_duration", "farm_max_total", "farm_wait_until"]
  }

  group "device" {
    # Devices are disposable: a failed VM is not restarted, and one whose
    # node is lost is not moved. The agent leases a new one.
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
      value     = "linux"
    }

    constraint {
      attribute = "${attr.cpu.arch}"
      value     = "amd64"
    }

    # A node with the image, still on the CPU its saved VM was saved on.
    constraint {
      attribute = "${meta.farm_windows_image}"
      operator  = "is_set"
    }

    constraint {
      attribute = "${meta.farm_windows_cpu}"
      value     = "${attr.cpu.modelname}"
    }

    network {
      port "ssh" {
        to = 22
      }
      port "rdp" {
        to = 3389
      }
    }

    task "windows" {
      driver = "docker"

      config {
        # The node's own build, never pulled.
        image      = "${meta.farm_windows_image}"
        ports      = ["ssh", "rdp"]
        force_pull = false
        # QEMU needs /dev/kvm, no capabilities.
        cap_drop = ["all"]
        devices = [
          {
            host_path      = "/dev/kvm"
            container_path = "/dev/kvm"
          },
        ]
      }

      env {
        FARM_PASSWORD = "${NOMAD_ALLOC_ID}"
        RAM_SIZE      = var.guest_memory
        CPU_CORES     = "${var.guest_cpus}"
        DISK_LIMIT_MB = "${var.disk}"
      }

      resources {
        cpu    = var.cpu
        memory = var.memory
      }

      # Nothing to save: the overlay is thrown away with the container.
      kill_timeout = "5s"
    }
  }
}
