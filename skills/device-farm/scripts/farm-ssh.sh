#!/bin/sh
# Runs ssh or scp against a farm lease, answering the password prompt with $FARM_SECRET:
#   FARM_SECRET='<lease secret>' farm-ssh.sh ssh -p <port> farm@<host> '<command>' < /dev/null
#   FARM_SECRET='<lease secret>' farm-ssh.sh scp -P <port> <from> <to>
# Each lease brings a new host key on a reused port: host keys are neither checked nor kept.
tool=$1
shift
SSH_ASKPASS="$(dirname "$0")/askpass.sh" SSH_ASKPASS_REQUIRE=force exec "$tool" \
  -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR "$@"
