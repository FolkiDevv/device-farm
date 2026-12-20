# Example variable values for android-tv.nomad.hcl. The deployment keeps the
# real file as <FARM_TEMPLATE_VARS_DIR>/android-tv.vars.hcl, outside this
# repository. Every value here is illustrative. The image is built on the
# node with images/android-tv/build.sh.

image         = "localhost/device-farm-android-tv:local"
vnc           = true
emulator_args = ""
memory        = 4096
cpu           = 4000
boot_timeout  = "5m"
node_class    = "farm-x86"
