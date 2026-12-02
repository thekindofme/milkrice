#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Records what it receives and the environment it got; asks for each meeting.
started
env >"$D/env"
while IFS= read -r line; do
  printf '%s\n' "$line" >>"$D/stdin"
  case $line in
    *'"type":"hello"'*) echo '{"type":"ready"}' ;;
    *'"type":"meeting.changed"'*)
      m=$(meeting_id "$line")
      printf '{"type":"meeting.get","id":%s,"meeting_id":"%s","with":["transcript","notes"]}\n' "$(event_id "$line")" "$m"
      printf '{"type":"file.written","meeting_id":"%s","path":"/vault/%s.md"}\n' "$m" "$m"
      printf '{"type":"log","level":"info","msg":"wrote %s"}\n' "$m"
      finish "$line" ;;
    *'"type":"shutdown"'*) exit 0 ;;
  esac
done
