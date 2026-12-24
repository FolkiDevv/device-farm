# Example variable values for ios.nomad.hcl. The deployment keeps the real
# file as <FARM_TEMPLATE_VARS_DIR>/ios.vars.hcl, outside this repository.
# Every value here is illustrative.

ios_version   = "27.3"
simulator     = "iPhone 17"
guest_memory  = 8192
guest_cpus    = 4
min_free_disk = 51200
memory        = 8704
cpu           = 4000
boot_timeout  = "10m"
