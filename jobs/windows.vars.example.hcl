# Example variable values for windows.nomad.hcl. The deployment keeps the
# real file as <FARM_TEMPLATE_VARS_DIR>/windows.vars.hcl, outside this
# repository. Every value here is illustrative.

# The tag images/windows/build.sh printed on the node.
image        = "localhost/farm-windows:20260101"
guest_memory = "4G"
guest_cpus   = 2
memory       = 4608
cpu          = 4000
boot_timeout = "5m"
node_class   = "farm-x86"
