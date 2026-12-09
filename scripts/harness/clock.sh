#!/usr/bin/env bash
# Prints the run's time budget: now, the deadline, and minutes left. Exits 3 once the deadline has passed.
# The deadline comes from $1, else .harness/deadline in the main checkout (written by /implement).
root=$(git worktree list --porcelain 2>/dev/null | awk 'NR==1{print $2}')
deadline=${1:-$(cat "$root/.harness/deadline" 2>/dev/null)}
now=$(date +%s)
if [ -z "$deadline" ]; then echo "now $(date -Iminutes); no deadline set"; exit 0; fi
end=$(date -d "$deadline" +%s)
left=$(( (end - now) / 60 ))
echo "now $(date -Iminutes); deadline $deadline; ${left} min left"
[ "$left" -gt 0 ] || exit 3
