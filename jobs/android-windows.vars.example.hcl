# Example variable values for android-windows.nomad.hcl. The deployment keeps
# the real file as <FARM_TEMPLATE_VARS_DIR>/android-windows.vars.hcl, outside
# this repository. Every value here is illustrative.

system_image    = "system-images/android-34/google_apis/x86_64"
android_version = "14"
guest_memory    = 4096
guest_cpus      = 2
screen          = "1080x2400@420"
memory          = 5120
cpu             = 4000
disk            = 8192
boot_timeout    = "5m"
