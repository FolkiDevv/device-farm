# Android phone with Google Play in a Docker container on a Linux x86_64 node
# with KVM: Android 17, Chrome 145, the Play Store, and the internet.
#
# Image: built on each node with `images/android-emulator/build.sh play`, never
# pulled. The Android SDK license does not allow publishing it (see README).
# With a localhost/ name and a tag other than "latest", Nomad's Docker driver
# uses the local image as it is; a node without it fails the lease at once.
# Keep Nomad's image garbage collection off on such nodes, or it deletes the
# image after the last lease.
#
# Google account: Play installs nothing without one, and Chrome installs a web
# app as a real app (a WebAPK) only through Play. The operator signs an account
# in once, with images/android-emulator/sign-in.sh, and every lease then starts
# signed in. Without that step the device works, and web apps install as
# shortcuts.
#
# Access: whoever reaches the device's ports controls it, the account included.
# The adb endpoint has no password; VNC asks for the user `android` and the
# lease secret (the allocation id, filled into the VNC hint as {alloc_id}).
# Agents holding the farm's agent token can read every lease's secret: they
# trust each other.
#
# adb: the system image is a release build whose adb trusts only the
# container's key. A relay in the container authorizes with that key, so
# agents use `adb connect` with an adb and a key of their own.
#
# Everything that depends on the installation is a variable: set real values
# in `<FARM_TEMPLATE_VARS_DIR>/android-play.vars.hcl` (see
# android-play.vars.example.hcl).

variable "image" {
  type        = string
  description = "Emulator image built on the node with images/android-emulator/build.sh: a localhost/ name, never a \"latest\" tag."
  default     = "localhost/device-farm-android-play:local"
}

variable "vnc" {
  type        = bool
  description = "Serve the screen over noVNC."
  default     = true
}

variable "emulator_args" {
  type        = string
  description = "Extra emulator arguments, such as \"-cores 2\". A larger guest (-memory) needs memory raised by as much."
  default     = ""
}

variable "memory" {
  type        = number
  description = "Memory reserved per device, in MiB. Nomad packs nodes by this number (measurements: see README)."
  default     = 6144
}

variable "cpu" {
  type        = number
  description = "CPU reserved per device, in MHz."
  default     = 4000
}

variable "boot_timeout" {
  type        = string
  description = "Longest time from placement to a booted device."
  default     = "5m"
}

variable "node_class" {
  type        = string
  description = "Run only on nodes of this class; empty for any Linux x86_64 node."
  default     = ""
}

variable "preference" {
  type        = number
  description = "Higher wins when several templates offer android-play."
  default     = 10
}

job "android-play" {
  type        = "batch"
  datacenters = ["*"]

  meta {
    farm_device        = "android-play"
    farm_arch          = "x86_64"
    farm_gpu           = "false"
    farm_preference    = "${var.preference}"
    farm_description   = "Android 17 phone emulator (x86_64) with Google Play, Chrome 145 and the internet${var.vnc ? "" : ", no screen"}"
    farm_endpoints     = var.vnc ? "adb,vnc" : "adb"
    farm_hint_adb      = "adb connect {address}"
    farm_hint_vnc      = "open http://{address}/?autoconnect=true in a browser (noVNC); user android, password {alloc_id}"
    farm_ready         = "exec"
    farm_ready_task    = "emulator"
    farm_ready_command = jsonencode(["/usr/local/bin/farm-ready"])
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
        to = 5556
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
        # Built on the node: never pulled (see the top of this file).
        image = var.image
        ports = var.vnc ? ["adb", "vnc"] : ["adb"]
        devices = [
          {
            host_path      = "/dev/kvm"
            container_path = "/dev/kvm"
          },
        ]
      }

      env {
        WEB_VNC                  = var.vnc ? "true" : "false"
        EMULATOR_ADDITIONAL_ARGS = var.emulator_args
      }

      resources {
        cpu    = var.cpu
        memory = var.memory
      }

      # The image stops the emulator on SIGTERM or SIGINT in about 4 s.
      kill_signal  = "SIGTERM"
      kill_timeout = "10s"
    }
  }
}
