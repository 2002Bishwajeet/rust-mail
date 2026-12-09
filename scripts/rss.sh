#!/usr/bin/env bash
# Starts a command, waits for it to settle, prints its resident memory, and fails over a budget.
#   scripts/rss.sh <budget-MB> <settle-seconds> <command...>
set -uo pipefail
budget=$1 settle=$2; shift 2
"$@" & pid=$!
sleep "$settle"
kill -0 $pid 2>/dev/null || { echo "rss: process exited early"; exit 2; }
kb=$(awk '/VmRSS/ {print $2}' /proc/$pid/status)
for c in $(pgrep -P $pid); do kb=$((kb + $(awk '/VmRSS/ {print $2}' /proc/$c/status 2>/dev/null || echo 0))); done
kill $pid 2>/dev/null; wait $pid 2>/dev/null
mb=$((kb / 1024))
echo "rss: ${mb} MB (budget ${budget} MB)"
[ "$mb" -le "$budget" ]
