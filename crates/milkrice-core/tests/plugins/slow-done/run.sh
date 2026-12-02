#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Finishes each event, but only after a second.
started
slow() { sleep 1; }
serve slow
