#!/bin/sh
# SSH_ASKPASS helper: answers the password prompt with $FARM_SECRET.
printf '%s\n' "$FARM_SECRET"
