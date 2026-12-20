# Linux desktop in a Docker container on a Linux x86_64 node: an XFCE session
# on a VNC display, served over noVNC, and SSH. The image is built from
# images/linux-desktop.
#
# Access: the agent logs in over SSH, and over VNC, as `farm` with the lease
# secret: the allocation id, which Nomad makes random for each allocation.
# The container reads it from NOMAD_ALLOC_ID, and the broker fills it into the
# hints as {alloc_id}. No password is built into the image, and one lease's
# secret does not open another lease. The secret keeps out whoever can reach
# the ports without the farm's agent token; it does not separate agents that
# hold the token, since get_lease shows any lease's secret to them: they trust
# each other. `farm` has passwordless sudo, and SSH sessions get DISPLAY=:0,
# so a GUI program started over SSH shows up in VNC.
#
# Limits: memory and processes are capped by Nomad. Disk is not: the
# container's files are on the node's disk, which Docker can cap only on XFS
# with project quotas. So the desktop itself ends the lease once it has
# written `disk` MiB (see images/linux-desktop/start.sh and README).
#
# Everything that depends on the installation is a variable: set real values
# in `<FARM_TEMPLATE_VARS_DIR>/linux-desktop.vars.hcl` (see
# linux-desktop.vars.example.hcl).

variable "image" {
  type        = string
  description = "Desktop image built from images/linux-desktop. Pin a release tag or digest in the deployment."
  default     = "ghcr.io/folkidevv/device-farm-linux-desktop:latest"
}

variable "memory" {
  type        = number
  description = "Memory reserved per desktop, in MiB: the idle session plus room for the programs under test. Nomad packs nodes by this number."
  default     = 1024
}

variable "cpu" {
  type        = number
  description = "CPU reserved per desktop, in MHz."
  default     = 2000
}

variable "pids" {
  type        = number
  description = "Most processes and threads per desktop."
  default     = 2048
}

variable "disk" {
  type        = number
  description = "Most the desktop may write to its file system, in MiB, before the lease ends; 0 for no limit."
  default     = 8192
}

variable "screen" {
  type        = string
  description = "Desktop size, WIDTHxHEIGHT."
  default     = "1920x1080"
}

variable "boot_timeout" {
  type        = string
  description = "Longest time from placement (image pull included) to a ready desktop."
  default     = "5m"
}

variable "node_class" {
  type        = string
  description = "Run only on nodes of this class; empty for any Linux x86_64 node."
  default     = ""
}

variable "preference" {
  type        = number
  description = "Higher wins when several templates offer linux-desktop."
  default     = 10
}

job "linux-desktop" {
  type        = "batch"
  datacenters = ["*"]

  meta {
    farm_device        = "linux-desktop"
    farm_arch          = "x86_64"
    farm_gpu           = "false"
    farm_preference    = "${var.preference}"
    farm_description   = "Debian 13 with XFCE (x86_64, ${var.screen}); SSH as farm with sudo, DISPLAY=:0"
    farm_endpoints     = "ssh,vnc"
    farm_hint_ssh      = "ssh -p {port} farm@{host} with password {alloc_id}; sudo needs no password, DISPLAY=:0 is the desktop"
    farm_hint_vnc      = "open http://{address}/?autoconnect=true in a browser (noVNC); user farm, password {alloc_id}"
    farm_ready         = "exec"
    farm_ready_task    = "desktop"
    farm_ready_command = jsonencode(["/usr/local/bin/farm-ready"])
    farm_ready_output  = "1"
    farm_boot_timeout  = var.boot_timeout
  }

  parameterized {
    payload       = "forbidden"
    meta_required = ["farm_holder", "farm_duration", "farm_max_total", "farm_wait_until"]
  }

  group "device" {
    # Devices are disposable: a failed desktop is not restarted, and one whose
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

    dynamic "constraint" {
      for_each = var.node_class == "" ? [] : [var.node_class]
      content {
        attribute = "${node.class}"
        value     = constraint.value
      }
    }

    network {
      port "ssh" {
        to = 22
      }
      port "vnc" {
        to = 6080
      }
    }

    task "desktop" {
      driver = "docker"

      config {
        image = var.image
        ports = ["ssh", "vnc"]
        # Threads count too: Firefox with five tabs peaked at about 520.
        pids_limit = var.pids
      }

      env {
        SCREEN_GEOMETRY = var.screen
        DISK_LIMIT_MB   = var.disk
      }

      resources {
        cpu    = var.cpu
        memory = var.memory
      }

      kill_timeout = "10s"
    }
  }
}
