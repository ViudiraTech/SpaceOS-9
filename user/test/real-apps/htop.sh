#!/bin/sh
# Wait for htop to draw the process list and exit via its normal quit key.
set -eu
screen=$(mktemp)
trap 'rm -f "$screen"' EXIT
if ! (sleep 1; printf q) | TERM=xterm LC_ALL=C timeout 10 htop >"$screen" 2>&1; then
    cat "$screen" >&2
    exit 1
fi
grep -q 'PID' "$screen"
grep -q 'Quit' "$screen"
echo HTOP_START_OK
