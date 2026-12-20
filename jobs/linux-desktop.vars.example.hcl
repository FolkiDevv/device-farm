# Example variable values for linux-desktop.nomad.hcl. The deployment keeps
# the real file as <FARM_TEMPLATE_VARS_DIR>/linux-desktop.vars.hcl, outside
# this repository. Every value here is illustrative.

image        = "ghcr.io/example/device-farm-linux-desktop:1.2.3"
memory       = 1024
cpu          = 2000
pids         = 2048
disk         = 8192
screen       = "1920x1080"
boot_timeout = "5m"
node_class   = "farm-x86"
