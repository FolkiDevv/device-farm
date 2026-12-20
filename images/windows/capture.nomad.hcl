# Last step of the Windows image build (build.sh skips it with
# --no-snapshot): boots the freshly built device image once, lets Windows
# settle, then saves its disk changes and its memory into the allocation
# directory, and keeps running until build.sh has added them to the image
# as a second layer and stopped the job: a running allocation is never
# garbage collected. Leases then resume that VM instead of booting Windows.

variable "image" {
  type        = string
  description = "The device image build.sh just built."
}

variable "settle" {
  type        = number
  description = "Seconds Windows idles after SSH answers, before it is saved."
  default     = 180
}

variable "guest_memory" {
  type    = string
  default = "4G"
}

variable "guest_cpus" {
  type    = number
  default = 2
}

variable "memory" {
  type        = number
  description = "MiB for the container: as the template's, since it runs the same VM."
  default     = 4608
}

variable "namespace" {
  type    = string
  default = "default"
}

variable "node" {
  type        = string
  description = "ID of the node that runs build.sh."
}

job "windows-image-capture" {
  type        = "batch"
  namespace   = var.namespace
  datacenters = ["*"]

  group "capture" {
    restart {
      attempts = 0
      mode     = "fail"
    }

    reschedule {
      attempts  = 0
      unlimited = false
    }

    # The image exists only on the node that built it, and build.sh reads
    # the result from that node's allocation directory.
    constraint {
      attribute = "${node.unique.id}"
      value     = var.node
    }

    task "capture" {
      driver = "docker"

      config {
        image      = var.image
        force_pull = false
        args       = ["capture", "/alloc/capture"]
        cap_drop   = ["all"]
        devices = [
          {
            host_path      = "/dev/kvm"
            container_path = "/dev/kvm"
          },
        ]
      }

      env {
        RAM_SIZE  = var.guest_memory
        CPU_CORES = "${var.guest_cpus}"
        SETTLE    = "${var.settle}"
      }

      resources {
        cpu    = 4000
        memory = var.memory
      }
    }
  }
}
