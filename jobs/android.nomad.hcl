# Android emulator in a Docker container on a Linux x86_64 node with KVM.
#
# The emulator image ships adb, so the broker checks readiness by running
# `adb shell getprop sys.boot_completed` inside the container. Agents get the
# adb port and a browser VNC (noVNC) port.
#
# Everything that depends on the installation is a variable: set real values
# in `<FARM_TEMPLATE_VARS_DIR>/android.vars.hcl` (see
# android.vars.example.hcl). Memory and boot time are first estimates; tune
# them from measurements on the real nodes.

variable "image" {
  type        = string
  description = "Emulator image. Pin a release tag or digest in the deployment."
  default     = "budtmo/docker-android:emulator_14.0"
}

variable "device_profile" {
  type        = string
  description = "Emulated hardware profile, as the image names it."
  default     = "Samsung Galaxy S10"
}

variable "android_version" {
  type        = string
  description = "Shown to agents; keep it in step with the image."
  default     = "14"
}

variable "vnc" {
  type        = bool
  description = "Serve the screen over noVNC. Without a screen the emulator needs noticeably less memory."
  default     = true
}

variable "emulator_args" {
  type        = string
  description = "Extra emulator arguments (the image's EMULATOR_ADDITIONAL_ARGS), such as \"-cores 4\". A larger guest (-memory) needs memory raised by as much."
  default     = ""
}

variable "memory" {
  type        = number
  description = "Memory reserved per device, in MiB. Nomad packs nodes by this number."
  default     = 4096
}

variable "cpu" {
  type        = number
  description = "CPU reserved per device, in MHz."
  default     = 4000
}

variable "boot_timeout" {
  type        = string
  description = "Longest time from placement (image pull included) to a booted device."
  default     = "10m"
}

variable "node_class" {
  type        = string
  description = "Run only on nodes of this class; empty for any Linux x86_64 node."
  default     = ""
}

variable "preference" {
  type        = number
  description = "Higher wins when several templates offer android."
  default     = 10
}

job "android" {
  type        = "batch"
  datacenters = ["*"]

  meta {
    farm_device        = "android"
    farm_arch          = "x86_64"
    farm_gpu           = "false"
    farm_preference    = "${var.preference}"
    farm_description   = "Android ${var.android_version} emulator (x86_64, ${var.device_profile})${var.vnc ? "" : ", no screen"}"
    farm_endpoints     = var.vnc ? "adb,vnc" : "adb"
    farm_hint_adb      = "adb connect {address}"
    farm_hint_vnc      = "open http://{address}/?autoconnect=true in a browser (noVNC)"
    farm_ready         = "exec"
    farm_ready_task    = "emulator"
    farm_ready_command = jsonencode(["adb", "shell", "getprop", "sys.boot_completed"])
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
      port "adb" {
        to = 5555
      }
      dynamic "port" {
        for_each = var.vnc ? ["vnc"] : []
        labels   = [port.value]
        content {
          to = 6080
        }
      }
    }

    task "emulator" {
      driver = "docker"

      config {
        image = var.image
        # Several GB: Docker's default of 5 minutes fails the first lease on a
        # node without the image. boot_timeout bounds the whole start anyway.
        image_pull_timeout = "30m"
        ports              = var.vnc ? ["adb", "vnc"] : ["adb"]
        devices = [
          {
            host_path      = "/dev/kvm"
            container_path = "/dev/kvm"
          },
        ]
      }

      env {
        EMULATOR_DEVICE = var.device_profile
        WEB_VNC         = var.vnc ? "true" : "false"
        # Without a screen there is no X display: the image skips its virtual
        # screen and the emulator must run without a window.
        EMULATOR_HEADLESS        = var.vnc ? "false" : "true"
        EMULATOR_ADDITIONAL_ARGS = trimspace("${var.vnc ? "" : "-no-window"} ${var.emulator_args}")
      }

      resources {
        cpu    = var.cpu
        memory = var.memory
      }

      # The image's entrypoint exits on neither SIGINT nor SIGTERM (measured:
      # Nomad always had to kill it), and a disposable device has nothing to
      # save. Kill it quickly so that its memory is free for the next lease.
      kill_timeout = "2s"
    }
  }
}
