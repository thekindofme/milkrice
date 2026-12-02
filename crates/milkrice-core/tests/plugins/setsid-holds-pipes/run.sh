#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Leaves a process in its own session holding all three pipes, then exits mid-event.
started
exec 3<&0
# It records itself only once in its new session, and ready waits for that: killing the group
# any earlier would take it along and leave nothing to test.
perl -MPOSIX -e 'POSIX::setsid(); open(my $f, ">>", "$ENV{MILKRICE_PLUGIN_DATA}/escaped") or die; print $f "$$\n"; close($f); sleep 600' <&3 3<&- &
read -r _hello
until [ -s "$D/escaped" ]; do sleep 0.05; done
echo '{"type":"ready"}'
read -r _event
exit 0
