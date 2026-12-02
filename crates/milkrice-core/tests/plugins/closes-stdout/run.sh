#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Closes stdout after the handshake and keeps running.
started
read -r _hello
echo '{"type":"ready"}'
exec 1>&-
while :; do sleep 1; done
