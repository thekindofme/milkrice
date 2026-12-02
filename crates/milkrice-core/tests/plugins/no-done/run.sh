#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Reads every event and never finishes one.
started
while IFS= read -r line; do
  case $line in
    *'"type":"hello"'*) echo '{"type":"ready"}' ;;
  esac
done
