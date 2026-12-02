#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Leaves a process in its own session holding all three pipes, then exits mid-event.
started
exec 3<&0
perl -MPOSIX -e 'POSIX::setsid(); sleep 600' <&3 3<&- &
echo "$!" >>"$D/escaped"
read -r _hello
echo '{"type":"ready"}'
read -r _event
exit 0
