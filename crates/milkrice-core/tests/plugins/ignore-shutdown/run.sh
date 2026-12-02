#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Ignores shutdown, end of input and SIGTERM.
trap '' TERM HUP INT
started
while IFS= read -r line; do
  case $line in
    *'"type":"hello"'*) echo '{"type":"ready"}' ;;
    *'"type":"meeting.changed"'*) finish "$line" ;;
  esac
done
while :; do sleep 1; done
