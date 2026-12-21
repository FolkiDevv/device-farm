# Example variable values for macos.nomad.hcl. The deployment keeps the real
# file as <FARM_TEMPLATE_VARS_DIR>/macos.vars.hcl, outside this repository.
# Every value here is illustrative.

macos_version = "26"
guest_memory  = 6144
guest_cpus    = 4
min_free_disk = 51200
memory        = 6656
cpu           = 4000
boot_timeout  = "5m"
