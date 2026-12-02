#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Sends a 100 MiB line before finishing each event.
started
giant() { dd if=/dev/zero bs=1048576 count=100 2>/dev/null | tr '\0' x; echo; }
serve giant
