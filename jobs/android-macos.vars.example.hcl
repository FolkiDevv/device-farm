# Example variable values for android-macos.nomad.hcl. The deployment keeps
# the real file as <FARM_TEMPLATE_VARS_DIR>/android-macos.vars.hcl, outside
# this repository. Every value here is illustrative.

system_image    = "system-images/android-34/google_apis/arm64-v8a"
android_version = "14"
guest_memory    = 4096
guest_cpus      = 2
screen          = "1080x2400@420"
memory          = 6144
cpu             = 4000
disk            = 8192
boot_timeout    = "5m"
