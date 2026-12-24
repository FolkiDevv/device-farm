# Example variable values for android-play.nomad.hcl. The deployment keeps the
# real file as <FARM_TEMPLATE_VARS_DIR>/android-play.vars.hcl, outside this
# repository. Every value here is illustrative. The image is built on the
# node with images/android-emulator/build.sh play.

image         = "localhost/device-farm-android-play:local"
vnc           = true
emulator_args = ""
memory        = 6144
cpu           = 4000
boot_timeout  = "5m"
node_class    = "farm-x86"
