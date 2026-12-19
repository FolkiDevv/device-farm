# Example variable values for android-tv.nomad.hcl. The deployment keeps the
# real file as <FARM_TEMPLATE_VARS_DIR>/android-tv.vars.hcl, outside this
# repository. Every value here is illustrative.

image         = "ghcr.io/example/device-farm-android-tv:1.2.3"
vnc           = true
emulator_args = ""
memory        = 4096
cpu           = 4000
boot_timeout  = "15m"
node_class    = "farm-x86"
