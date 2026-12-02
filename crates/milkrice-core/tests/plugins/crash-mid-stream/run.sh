#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Handles one event, then exits outside any event.
started
while IFS= read -r line; do
  printf '%s\n' "$line" >>"$D/stdin"
  case $line in
    *'"type":"hello"'*) echo '{"type":"ready"}' ;;
    *'"type":"meeting.changed"'*) finish "$line"; sleep 1; exit 3 ;;
  esac
done
