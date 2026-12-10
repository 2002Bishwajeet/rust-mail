#!/usr/bin/env bash
# Lands harness PRs so no agent sits waiting on CI. Run by a systemd timer every 2 minutes.
# For each open PR labelled agent-harness (not draft, hold, ci-failed or blocked):
#   checks still running        → leave it for the next tick
#   all green                   → squash-merge (or update the branch if it is behind), clean up its worktree
#   a check red or a conflict   → comment the failing job's log tail and label ci-failed, so the next
#                                 harness wave sends a fix agent; after MAX_CI_ROUNDS reds, label blocked
set -uo pipefail
cd "$(git -C "$(dirname "$0")/../.." rev-parse --show-toplevel)"
exec 9>/tmp/rust-mail-lander.lock
flock -n 9 || exit 0
REPO=2002Bishwajeet/rust-mail
MAX_CI_ROUNDS=2
MARK='<!-- lander:ci-failed -->'
mkdir -p .harness
note() { echo "$(date -Is) $*" >> .harness/lander.log; }

main_red=$(gh run list -R $REPO -b main -e push -w CI -L 1 --json conclusion -q '.[0].conclusion' 2>/dev/null)
if [ "$main_red" = failure ]; then
  [ -e .harness/main-red-reported ] || { touch .harness/main-red-reported; scripts/harness/report-problem.sh "CI is red on main; the lander has stopped merging until it is green again."; }
  note "main is red; not merging"; exit 0
fi
rm -f .harness/main-red-reported

fail() { # pr issue reason
  local pr=$1 issue=$2 reason=$3 rounds
  rounds=$(gh pr view "$pr" -R $REPO --json comments -q "[.comments[].body | select(contains(\"$MARK\"))] | length")
  if [ "$rounds" -ge "$MAX_CI_ROUNDS" ]; then
    gh pr edit "$pr" -R $REPO --add-label blocked >/dev/null
    [ -n "$issue" ] && gh issue edit "$issue" -R $REPO --add-label blocked >/dev/null
    scripts/harness/report-problem.sh "PR #$pr still fails after $rounds CI fix rounds: $(head -c 300 <<<"$reason")"
    note "#$pr blocked after $rounds rounds"
  else
    gh pr comment "$pr" -R $REPO --body "$MARK
CI fix round $((rounds + 1)) of $MAX_CI_ROUNDS needed.

$reason" >/dev/null
    gh pr edit "$pr" -R $REPO --add-label ci-failed >/dev/null
    note "#$pr ci-failed (round $((rounds + 1)))"
  fi
}

gh label create ci-failed --color D93F0B --description "CI failed; the next harness wave fixes it" -R $REPO 2>/dev/null || true
prs=$(gh pr list -R $REPO --state open --label agent-harness --json number,isDraft,labels \
  -q '.[] | select(.isDraft | not) | select([.labels[].name] | any(. == "hold" or . == "ci-failed" or . == "blocked") | not) | .number')
for pr in $prs; do
  info=$(gh pr view "$pr" -R $REPO --json headRefName,mergeable,mergeStateStatus,closingIssuesReferences,statusCheckRollup)
  branch=$(jq -r .headRefName <<<"$info")
  issue=$(jq -r '.closingIssuesReferences[0].number // empty' <<<"$info")
  rollup=$(jq -r '.statusCheckRollup[] | "\(.name)\t\(.status)\t\(.conclusion)\t\(.detailsUrl // "")"' <<<"$info")
  if [ "$(jq -r .mergeable <<<"$info")" = CONFLICTING ]; then
    fail "$pr" "$issue" "Merge conflict with main. Merge \`origin/main\` into \`$branch\`, keep both sides' intent, and push."; continue
  fi
  for need in gate ui; do cut -f1 <<<"$rollup" | grep -qxF $need || continue 2; done
  grep -qvP '\tCOMPLETED\t' <<<"$rollup" && continue
  red=$(grep -P '\tCOMPLETED\t' <<<"$rollup" | grep -vP '\t(SUCCESS|SKIPPED|NEUTRAL)\t' || true)
  if [ -n "$red" ]; then
    run=$(head -1 <<<"$red" | cut -f4 | sed -nE 's#.*/runs/([0-9]+).*#\1#p')
    logs=$( [ -n "$run" ] && gh run view "$run" -R $REPO --log-failed 2>/dev/null | cut -f2- | grep -vE '^\s*$' | tail -60)
    fail "$pr" "$issue" "Failed checks: $(cut -f1 <<<"$red" | tr '\n' ' ')
\`\`\`
${logs:-no log available; see the checks tab}
\`\`\`"; continue
  fi
  if [ "$(jq -r .mergeStateStatus <<<"$info")" = BEHIND ]; then gh pr update-branch "$pr" -R $REPO >/dev/null 2>&1; note "#$pr behind main; updated"; continue; fi
  if gh pr merge "$pr" -R $REPO --squash --delete-branch >/dev/null 2>&1; then
    note "#$pr merged (issue #${issue:-?})"
    printf '%s\t%s\t%s\n' "$(date -Is)" "$pr" "${issue:-}" >> .harness/landed.tsv
    wt=$(git worktree list --porcelain | awk -v b="refs/heads/$branch" '/^worktree /{w=$2} $0=="branch " b {print w}')
    [ -n "$wt" ] && git worktree remove -f -f "$wt" 2>/dev/null
    git branch -D "$branch" >/dev/null 2>&1; git worktree prune
    git pull -q --ff-only 2>/dev/null || true
    scripts/harness/cleanup.sh >/dev/null 2>&1 || true
  else
    note "#$pr merge refused; will retry"
  fi
done
