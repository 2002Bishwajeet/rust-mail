#!/usr/bin/env bash
# Starts a command, waits for it to settle, prints its resident memory, and fails over a budget.
# Reads RSS from smaps_rollup: VmRSS in /proc/<pid>/status is an estimate from per-CPU counters
# that newer kernels let drift by tens of MB. Of that RSS it also prints the graphics driver's
# code, which depends on the machine, not the app (docs/spikes/gpui-kit.md); it counts all the same.
#   scripts/rss.sh <budget-MB> <settle-seconds> <command...>
set -uo pipefail
budget=$1 settle=$2; shift 2
graphics='/(libLLVM|libgallium|libvulkan_|libnvidia-|lib(EGL|GLX)_(mesa|nvidia)|libGLdispatch|libdrm|libgbm)[^/]*$'
"$@" & pid=$!
sleep "$settle"
kill -0 $pid 2>/dev/null || { echo "rss: process exited early"; exit 2; }
rss_kb() { awk '$1 == "Rss:" {print $2}' "/proc/$1/smaps_rollup" 2>/dev/null || echo 0; }
# kB of the graphics driver's files resident in process $1, leaving out the pages it wrote.
driver_kb() {
  awk -v graphics="$graphics" '
    /^[0-9a-f]+-[0-9a-f]+ / { driver = $6 ~ graphics }
    driver && $1 == "Rss:" { kb += $2 }
    driver && $1 == "Anonymous:" { kb -= $2 }
    END { print kb + 0 }' "/proc/$1/smaps" 2>/dev/null || echo 0
}
rss=0 driver=0
for p in $pid $(pgrep -P $pid); do
  rss=$((rss + $(rss_kb "$p")))
  driver=$((driver + $(driver_kb "$p")))
done
kill $pid 2>/dev/null; wait $pid 2>/dev/null
mb=$((rss / 1024))
echo "rss: ${mb} MB (budget ${budget} MB), of which $((driver / 1024)) MB graphics driver code"
[ "$mb" -le "$budget" ]
