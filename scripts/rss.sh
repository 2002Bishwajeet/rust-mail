#!/usr/bin/env bash
# Starts a command, waits for it to settle, prints its resident memory in three parts, and fails
# over a budget. SPEC §1's budget is for the memory the app allocates: anonymous and shared pages
# (RssAnon + RssShmem), its heap, caches and GPU buffers. The files it maps, its own code first,
# have a budget of their own, CODE_BUDGET_MB, so a regression there fails too. The graphics
# driver's code is reported but not budgeted: it depends on the machine, not the app, and under
# Xvfb Mesa lavapipe alone maps ~50 MB of LLVM (docs/spikes/gpui-kit.md).
#   scripts/rss.sh <budget-MB> <settle-seconds> <command...>
#   CODE_BUDGET_MB=80 scripts/rss.sh 100 10 target/release/app
set -uo pipefail
budget=$1 settle=$2; shift 2
graphics='/(libLLVM|libgallium|libvulkan_|libnvidia-|lib(EGL|GLX)_(mesa|nvidia)|libGLdispatch|libdrm|libgbm)[^/]*$'
"$@" & pid=$!
sleep "$settle"
kill -0 $pid 2>/dev/null || { echo "rss: process exited early"; exit 2; }
field() { awk -v name="$1:" '$1 == name {print $2}' "/proc/$2/status" 2>/dev/null || echo 0; }
# kB of the graphics driver's files resident in process $1; pages it wrote count as allocated.
driver_kb() {
  awk -v graphics="$graphics" '
    /^[0-9a-f]+-[0-9a-f]+ / { driver = $6 ~ graphics }
    driver && $1 == "Rss:" { kb += $2 }
    driver && $1 == "Anonymous:" { kb -= $2 }
    END { print kb + 0 }' "/proc/$1/smaps" 2>/dev/null || echo 0
}
own=0 files=0 driver=0
for p in $pid $(pgrep -P $pid); do
  d=$(driver_kb "$p")
  own=$((own + $(field RssAnon "$p") + $(field RssShmem "$p")))
  files=$((files + $(field RssFile "$p") - d))
  driver=$((driver + d))
done
kill $pid 2>/dev/null; wait $pid 2>/dev/null
own_mb=$((own / 1024)) files_mb=$((files / 1024))
echo "rss: ${own_mb} MB allocated (budget ${budget} MB), ${files_mb} MB code and other files" \
  "(budget ${CODE_BUDGET_MB:-none}), $((driver / 1024)) MB graphics driver code (not budgeted)"
[ "$own_mb" -le "$budget" ] && [ "$files_mb" -le "${CODE_BUDGET_MB:-$files_mb}" ]
