#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Reports a status before the handshake.
started
echo '{"type":"status","kind":"ok"}'
serve
