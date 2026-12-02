#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Says ready without reading anything, then never reads stdin.
started
echo '{"type":"ready"}'
while :; do sleep 1; done
