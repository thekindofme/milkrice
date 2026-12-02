#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Stops on shutdown but not on end of input, so it outlives a host that dies.
trap '' TERM HUP INT
started
serve
while :; do sleep 1; done
