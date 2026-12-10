#!/usr/bin/env bash
# Blocks until the set of open harness PRs changes (one merged, closed or labelled ci-failed),
# or up to $1 minutes (default 20). Lets /implement wait for the lander without an agent polling CI.
set -uo pipefail
snap() { gh pr list -R 2002Bishwajeet/rust-mail --state open --label agent-harness --json number,labels -q '[.[] | "\(.number):\([.labels[].name] | sort | join(","))"] | sort | join(" ")'; }
start=$(snap)
for _ in $(seq 1 $(( ${1:-20} * 2 ))); do
  sleep 30
  now=$(snap) || continue
  [ "$now" != "$start" ] && { echo "harness PRs changed: [$start] -> [$now]"; exit 0; }
done
echo "no change in ${1:-20} minutes"
