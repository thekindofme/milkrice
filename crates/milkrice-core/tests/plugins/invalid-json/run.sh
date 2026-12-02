#!/bin/sh
# shellcheck source=../lib.sh
. "$(dirname "$0")/../lib.sh"
# Sends one line that isn't JSON with each event, and otherwise behaves.
started
garbage() { echo 'this is not json'; }
serve garbage
