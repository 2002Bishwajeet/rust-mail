#!/usr/bin/env bash
# Exits 0 only when PR $1 may merge: every check finished, the required ones present, none red.
# With `--merge` it also squash-merges, so a pipe after the call can't turn a red guard into a merge.
#   merge-guard.sh <pr> [--merge]     waits up to 45 minutes for checks
set -euo pipefail
pr=$1
required=(gate)
gh pr view "$pr" --json files -q '.files[].path' | grep -qE '^crates/app/' && required+=(ui)
missing() { for need in "${required[@]}"; do cut -f1 <<<"$rollup" | grep -qxF "$need" || echo "$need"; done; }
for _ in $(seq 1 135); do
  rollup=$(gh pr view "$pr" --json statusCheckRollup -q '.statusCheckRollup[] | "\(.name)\t\(.status)\t\(.conclusion)"')
  grep -qvP '\tCOMPLETED\t' <<<"$rollup" || [ -n "$(missing)" ] || break
  sleep 20
done
fail=0
grep -vP '\tCOMPLETED\t' <<<"$rollup" && { echo "merge-guard: checks still running" >&2; fail=1; }
grep -P '\tCOMPLETED\t' <<<"$rollup" | grep -vP '\t(SUCCESS|SKIPPED|NEUTRAL)$' && { echo "merge-guard: a check is not green" >&2; fail=1; }
while read -r need; do [ -z "$need" ] || { echo "merge-guard: required check '$need' is missing" >&2; fail=1; }; done <<<"$(missing)"
[ $fail = 0 ] || exit 1
echo "merge-guard: green"
[ "${2:-}" = --merge ] && gh pr merge "$pr" --squash --delete-branch
exit 0
