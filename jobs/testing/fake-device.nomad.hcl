# Fake device: a process that listens on one TCP port.
#
# Used by the broker's integration tests; it exercises the whole lease cycle
# without emulators. Keep it out of a real farm's template directory.
#
# The task runs `farm-fake-device` (built from crates/farm-broker) with the
# raw_exec driver, so the binary must exist on the node at `var.command`.

variable "command" {
  type        = string
  description = "Path of the farm-fake-device binary on the node."
}

variable "boot_delay" {
  type        = string
  description = "How long the fake device pretends to boot before it listens."
  default     = "2s"
}

variable "lifetime" {
  type        = string
  description = "The process exits after this long, so a test can never leak it."
  default     = "10m"
}

variable "memory" {
  type        = number
  description = "Memory the device reserves, in MiB; tests size node capacity around it."
  default     = 200
}

variable "ready_check" {
  type        = string
  description = "\"tcp\" checks the port from the broker; \"exec\" runs a probe inside the task."
  default     = "tcp"
}

variable "node_class" {
  type        = string
  description = "Run only on nodes of this class; empty for any node."
  default     = ""
}

job "fake-device" {
  type        = "batch"
  datacenters = ["*"]

  meta {
    farm_device        = "fake"
    farm_description   = "Test device: a process listening on one TCP port"
    farm_endpoints     = "main"
    farm_hint_main     = "nc {host} {port}, lease secret {alloc_id}"
    farm_ready         = var.ready_check
    farm_ready_port    = "main"
    farm_ready_task    = "device"
    farm_ready_command = jsonencode([var.command, "--probe"])
    farm_ready_output  = "1"
    farm_boot_timeout  = "1m"
  }

  parameterized {
    payload       = "forbidden"
    meta_required = ["farm_holder", "farm_duration", "farm_max_total", "farm_wait_until"]
  }

  group "device" {
    # Devices are disposable: a failed device is not restarted, and a device
    # whose node is lost is not moved. The agent leases a new one.
    restart {
      attempts = 0
      mode     = "fail"
    }

    reschedule {
      attempts  = 0
      unlimited = false
    }

    dynamic "constraint" {
      for_each = var.node_class == "" ? [] : [var.node_class]
      content {
        attribute = "${node.class}"
        value     = constraint.value
      }
    }

    network {
      port "main" {}
    }

    task "device" {
      driver = "raw_exec"

      config {
        command = var.command
        args = [
          "--host", "${NOMAD_IP_main}",
          "--port", "${NOMAD_PORT_main}",
          "--boot-delay", var.boot_delay,
          "--lifetime", var.lifetime,
        ]
      }

      resources {
        cpu    = 50
        memory = var.memory
      }
    }
  }
}
