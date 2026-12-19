# Example variable values for android.nomad.hcl. The deployment keeps the
# real file as <FARM_TEMPLATE_VARS_DIR>/android.vars.hcl, outside this
# repository. Every value here is illustrative.

image          = "budtmo/docker-android:emulator_14.0"
device_profile = "Samsung Galaxy S10"
memory         = 4096
cpu            = 4000
boot_timeout   = "10m"
node_class     = "farm-x86"
