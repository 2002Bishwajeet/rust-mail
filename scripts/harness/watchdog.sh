#!/usr/bin/env bash
# Restarts an unattended run that died before its deadline. Run by a systemd timer every 10 minutes.
# It records why the run stopped (last log lines, OOM kills, memory, disk) in .harness/watchdog.log,
# pings the owner, and relaunches with the same arguments, unless:
#   - no run was started (.harness/run-args missing) or the deadline has passed
#   - the run finished on its own (log ends with EXIT= and nothing is ready or open); if that is
#     because issues are blocked, report it once so the owner isn't left with an idle night
#   - it already restarted 6 times since the run began (crash loop: report and stop)
#   - memory is low (< 2 GB available): wait for the next tick instead
set -uo pipefail
cd "$(git -C "$(dirname "$0")/../.." rev-parse --show-toplevel)"
export PATH=$HOME/.local/bin:$HOME/.cargo/bin:$PATH
args=.harness/run-args wlog=.harness/watchdog.log
[ -f $args ] || exit 0
{ read -r issues; read -r until; read -r log; } < $args
scripts/harness/clock.sh "$until" >/dev/null || exit 0
tmux has-session -t rm-overnight 2>/dev/null && pgrep -f "claude -p /implement" >/dev/null && exit 0

note() { printf '%s %s\n' "$(date -Iseconds)" "$*" >> $wlog; }
since=$(stat -c %Y $args)
restarts=$(awk -v s="$since" '$0 ~ / restarted / { cmd = "date -d " $1 " +%s"; cmd | getline t; close(cmd); if (t >= s) n++ } END { print n + 0 }' $wlog 2>/dev/null)
avail=$(awk '/MemAvailable/ {print int($2 / 1048576)}' /proc/meminfo)
free_gb=$(df --output=avail --block-size=1G . | tail -1 | tr -d ' ')
oom=$(journalctl --user --since "-30 min" --no-pager -o cat 2>/dev/null | grep -iE 'oom|out of memory|killed process' | tail -3 | tr '\n' ' ')
tail_log=$(tail -c 600 "$log" 2>/dev/null | tr '\n' ' ')

if tail -1 "$log" 2>/dev/null | grep -q '^EXIT='; then
  ready=$(node scripts/harness/select.mjs $issues --json 2>/dev/null | node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>{try{console.log(JSON.parse(s).ready.length)}catch{console.log(0)}})')
  open=$(gh pr list -R 2002Bishwajeet/rust-mail --state open --label agent-harness --json number -q length 2>/dev/null || echo 0)
  if [ "${ready:-0}" = 0 ] && [ "${open:-0}" = 0 ]; then
    blocked=$(gh issue list -R 2002Bishwajeet/rust-mail --state open --label blocked --json number -q 'map("#\(.number)")|join(" ")' 2>/dev/null)
    if [ -n "$blocked" ] && [ ! -e .harness/blocked-reported ]; then
      touch .harness/blocked-reported
      scripts/harness/report-problem.sh "Run stopped with work left: blocked on $blocked. Everything else waits on them; see the issue comments."
    fi
    note "run finished on its own; nothing ready or open${blocked:+ (blocked: $blocked)}"; exit 0
  fi
fi
if [ "$avail" -lt 2 ]; then note "run is down but only ${avail} GB available; waiting"; exit 0; fi
if [ "$restarts" -ge 6 ]; then
  note "run is down again after $restarts restarts; not restarting (crash loop)"
  scripts/harness/report-problem.sh "Harness keeps dying ($restarts restarts tonight). Last log: ${tail_log:0:300} OOM: ${oom:-none}" >/dev/null
  exit 0
fi
note "run was down: mem ${avail} GB free, disk ${free_gb} GB free, oom: ${oom:-none}, log tail: ${tail_log:0:400}"
scripts/harness/cleanup.sh >/dev/null 2>&1
for w in .claude/worktrees/*/; do [ -d "$w" ] && [ -z "$(git -C "$w" log "origin/main..HEAD" --oneline 2>/dev/null)" ] && git worktree remove --force "$w"; done
git worktree prune
git pull -q --ff-only origin main
scripts/harness/overnight.sh "$issues" "$until" >/dev/null && note "restarted (#$((restarts + 1)))"
command -v yantra >/dev/null && yantra notify "rust-mail harness was down; restarted (#$((restarts + 1))). See .harness/watchdog.log" >/dev/null 2>&1
exit 0
