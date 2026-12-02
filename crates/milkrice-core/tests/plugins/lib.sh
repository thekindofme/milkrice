# shellcheck shell=sh
# Sourced by the fixture plugins: the pid list the tests check, and a well-behaved event loop.
D=$MILKRICE_PLUGIN_DATA

# Every process a fixture starts in its group goes in `pids`, so a test can check none is left.
started() { echo "$$" >>"$D/pids"; }

event_id() { printf '%s' "$1" | sed 's/.*"id":\([0-9]*\).*/\1/'; }
meeting_id() { printf '%s' "$1" | sed 's/.*"meeting_id":"\([^"]*\)".*/\1/'; }

finish() {
  printf '{"type":"status","kind":"wrote","meeting_id":"%s"}\n' "$(meeting_id "$1")"
  printf '{"type":"done","id":%s}\n' "$(event_id "$1")"
}

# Ready after hello, done after each event (running "$1" first, if given), exit on shutdown.
serve() {
  while IFS= read -r line; do
    case $line in
      *'"type":"hello"'*) echo '{"type":"ready"}' ;;
      *'"type":"meeting.changed"'*) ${1:-:} "$line"; finish "$line" ;;
      *'"type":"shutdown"'*) exit 0 ;;
    esac
  done
}
