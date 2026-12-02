#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Starts three children in its group that outlive any event.
started
for _ in 1 2 3; do
  sleep 600 &
  echo "$!" >>"$D/pids"
done
serve
