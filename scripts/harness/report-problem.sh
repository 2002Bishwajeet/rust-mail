#!/usr/bin/env bash
# For problems with the task or environment that the owner must fix (missing package, broken tool,
# bad credentials, contradictory issue). Logs it, comments on the owner checklist issue, and pings the owner.
#   report-problem.sh "<what is wrong and what you need>" [issue#]
set -uo pipefail
msg=$1 issue=${2:-}
repo=2002Bishwajeet/rust-mail
root=$(git worktree list --porcelain 2>/dev/null | awk 'NR==1{print $2}')
mkdir -p "$root/.harness"
printf '%s\t%s\t%s\n' "$(date -Iseconds)" "${issue:-run}" "$msg" >>"$root/.harness/problems.tsv"
owner=$(cat "$root/.harness/owner-issue" 2>/dev/null)
[ -n "$owner" ] && gh issue comment "$owner" -R "$repo" --body "Harness problem${issue:+ on #$issue}: $msg" >/dev/null
command -v yantra >/dev/null && yantra notify "rust-mail harness: $msg" >/dev/null 2>&1
echo "reported"
