#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Writes 10 MiB to stderr with each event.
started
flood() { dd if=/dev/zero bs=65536 count=160 2>/dev/null | tr '\0' e >&2; }
serve flood
