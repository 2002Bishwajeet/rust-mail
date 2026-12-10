#!/usr/bin/env bash
# Starts a command, waits for it to settle, prints its resident memory, and fails over a budget.
# The budget is for the memory the app allocates itself (RssAnon + RssShmem). Total RSS also
# counts mapped code: under Xvfb with Mesa lavapipe that includes ~100 MB of graphics-driver
# libraries a GPU driver wouldn't load (docs/spikes/gpui-kit.md), so it gets its own, looser
# budget, RSS_TOTAL_BUDGET_MB, when set.
#   scripts/rss.sh <budget-MB> <settle-seconds> <command...>
set -uo pipefail
budget=$1 settle=$2; shift 2
"$@" & pid=$!
sleep "$settle"
kill -0 $pid 2>/dev/null || { echo "rss: process exited early"; exit 2; }
field() { awk -v name="$1:" '$1 == name {print $2}' "/proc/$2/status" 2>/dev/null || echo 0; }
total=0 own=0
for p in $pid $(pgrep -P $pid); do
  total=$((total + $(field VmRSS "$p")))
  own=$((own + $(field RssAnon "$p") + $(field RssShmem "$p")))
done
kill $pid 2>/dev/null; wait $pid 2>/dev/null
own_mb=$((own / 1024)) total_mb=$((total / 1024))
echo "rss: ${own_mb} MB own (budget ${budget} MB), ${total_mb} MB total (budget ${RSS_TOTAL_BUDGET_MB:-none})"
[ "$own_mb" -le "$budget" ] && [ "$total_mb" -le "${RSS_TOTAL_BUDGET_MB:-$total_mb}" ]
