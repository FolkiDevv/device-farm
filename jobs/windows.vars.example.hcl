# Example variable values for windows.nomad.hcl. The deployment keeps the
# real file as <FARM_TEMPLATE_VARS_DIR>/windows.vars.hcl, outside this
# repository. Every value here is illustrative. The image is not one of
# them: each node names its own build in its metadata (see build.sh).

guest_memory = "4G"
guest_cpus   = 2
memory       = 4608
cpu          = 4000
boot_timeout = "5m"
disk         = 20480
