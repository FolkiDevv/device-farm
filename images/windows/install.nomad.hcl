# Step 1 of the Windows image build (build.sh): an unattended Windows 11
# install with dockur/windows, run as a Nomad job so that the scheduler
# counts its memory against the leases on the node.
#
# dockur downloads the ISO from Microsoft, installs Windows with its answer
# file and runs oem/install.bat at the first logon, which configures the
# image, reports on the serial console (the task's stdout) and shuts Windows
# down, whether it succeeded or not. The task then writes dockur's exit code
# to `local/storage/farm-exit` and keeps running, so that Nomad never
# collects the allocation directory, and the disk in it, before build.sh has
# copied the disk out and stopped the job.
#
# User-mode networking (passt) needs neither NET_ADMIN nor /dev/net/tun, so
# the job asks the node for nothing but /dev/kvm. No port is published: the
# screen is a VNC socket in `local/storage`, which only root on the node can
# open (build.sh prints how).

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

variable "node" {
  type        = string
  description = "ID of the node that runs build.sh: the disk must land on it."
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

    # build.sh reads the result from this node's allocation directory.
    constraint {
      attribute = "${node.unique.id}"
      value     = var.node
    }

    constraint {
      attribute = "${attr.kernel.name}"
      value     = "linux"
    }

    constraint {
      attribute = "${attr.cpu.arch}"
      value     = "amd64"
    }

    task "install" {
      driver = "docker"

      config {
        image = var.image
        # Keeps the task, and with it the allocation directory, after dockur.
        entrypoint = ["/usr/bin/tini", "-s", "--", "/bin/sh", "/local/farm-install.sh"]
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

      # The install account's password is made here and never leaves the
      # container: leases sign in with the image's key and set their own.
      template {
        destination     = "local/farm-install.sh"
        left_delimiter  = "<<<farm"
        right_delimiter = "farm>>>"
        data            = <<-EOF
          PASSWORD=$(tr -dc A-Za-z0-9 </dev/urandom | head -c 24)
          export PASSWORD
          /run/entry.sh
          echo "$?" >/storage/farm-exit.tmp
          mv /storage/farm-exit.tmp /storage/farm-exit
          exec sleep infinity
        EOF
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
        RAM_SIZE  = "4G"
        CPU_CORES = "4"
        DISK_SIZE = "64G"
        DISK_FMT  = "qcow2"
        NETWORK   = "user"
        SAMBA     = "N"
        WEB       = "N"
        DISPLAY   = "vnc=unix:/storage/vnc.sock"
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
