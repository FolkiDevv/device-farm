# Step 1 of the Windows image build (build.sh): an unattended Windows 11
# install with dockur/windows, run as a Nomad job so that the scheduler
# counts its memory against the leases on the node.
#
# dockur downloads the ISO from Microsoft, installs Windows with its answer
# file and runs oem/install.bat at the first logon, which configures the
# image and shuts Windows down; the container then exits. The disk stays in
# the task's `local/storage`, where build.sh picks it up.
#
# User-mode networking (passt) needs neither NET_ADMIN nor /dev/net/tun, so
# the job asks the node for nothing but /dev/kvm. The `web` port shows the
# install in a browser (dockur's noVNC viewer).

variable "image" {
  type        = string
  description = "dockur/windows image; build.sh pins it."
}

variable "windows_version" {
  type        = string
  description = "dockur VERSION: which Windows to download and install."
  default     = "11"
}

variable "username" {
  type        = string
  description = "The Windows account agents sign in with."
  default     = "farm"
}

variable "password" {
  type        = string
  description = "Install-time password; every lease replaces it."
}

variable "admin_public_key" {
  type        = string
  description = "OpenSSH public key of the runtime container (administrators_authorized_keys)."
}

variable "openssh_url" {
  type        = string
  description = "Win32-OpenSSH MSI."
}

variable "openssh_sha256" {
  type        = string
  description = "SHA-256 of that MSI."
}

variable "namespace" {
  type    = string
  default = "default"
}

variable "node_class" {
  type        = string
  description = "Build on a node of this class; empty for any Linux x86_64 node."
  default     = ""
}

job "windows-image-install" {
  type        = "batch"
  namespace   = var.namespace
  datacenters = ["*"]

  group "install" {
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
      port "web" {
        to = 8006
      }
    }

    task "install" {
      driver = "docker"

      config {
        image = var.image
        ports = ["web"]
        devices = [
          {
            host_path      = "/dev/kvm"
            container_path = "/dev/kvm"
          },
        ]
        # Relative paths stay inside the allocation directory, which the
        # node allows without enabling Docker volumes.
        volumes = [
          "local/storage:/storage",
          "local/oem:/oem",
        ]
      }

      artifact {
        source      = var.openssh_url
        destination = "local/oem"
        options {
          checksum = "sha256:${var.openssh_sha256}"
        }
      }

      # Delimiters that the scripts never contain: Nomad renders templates.
      template {
        data            = file("oem/install.bat")
        destination     = "local/oem/install.bat"
        left_delimiter  = "<<<farm"
        right_delimiter = "farm>>>"
      }

      template {
        data            = file("oem/setup.ps1")
        destination     = "local/oem/setup.ps1"
        left_delimiter  = "<<<farm"
        right_delimiter = "farm>>>"
      }

      template {
        data            = var.admin_public_key
        destination     = "local/oem/farm_admin.pub"
        left_delimiter  = "<<<farm"
        right_delimiter = "farm>>>"
      }

      env {
        VERSION   = var.windows_version
        USERNAME  = var.username
        PASSWORD  = var.password
        RAM_SIZE  = "4G"
        CPU_CORES = "4"
        DISK_SIZE = "64G"
        DISK_FMT  = "qcow2"
        NETWORK   = "user"
        SAMBA     = "N"
        # Nomad reserves the memory. dockur's own check counts the page cache
        # of the downloaded ISO against the container and refuses to start.
        RAM_CHECK = "N"
      }

      resources {
        cpu    = 4000
        memory = 5120
      }

      kill_timeout = "2m"
    }
  }
}
