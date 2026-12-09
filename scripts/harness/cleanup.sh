#!/usr/bin/env bash
# Keeps the G14's disk in check between and during runs. Safe to run any time; skips anything in use.
#   - removes worktrees under .claude/worktrees whose branch has no open PR and nothing unpushed
#   - prunes merged agent/* branches and stale worktree records
#   - empties the shared cargo target dir when it passes $TARGET_MAX_GB (default 40), unless a build holds the lock
#   - deletes evidence/ screenshots and .harness/gate logs older than 7 days
#   - trims the cargo registry cache when cargo-cache style tooling isn't available: removes src/ checkouts (rebuilt on demand)
set -uo pipefail
root=$(git -C "${1:-$(dirname "$0")/../..}" rev-parse --show-toplevel)
repo=2002Bishwajeet/rust-mail
cd "$root"
git fetch -q --prune origin
for wt in .claude/worktrees/*/; do
  [ -d "$wt" ] || continue
  br=$(git -C "$wt" branch --show-current 2>/dev/null)
  [ -n "$(git -C "$wt" status --porcelain 2>/dev/null)" ] && continue
  [ -n "$br" ] && [ -n "$(git -C "$wt" log "origin/$br..HEAD" --oneline 2>/dev/null || echo unpushed)" ] && continue
  [ -n "$br" ] && [ -n "$(gh pr list -R $repo --state open --head "$br" --json number -q '.[].number' 2>/dev/null)" ] && continue
  find "$wt" -maxdepth 0 -mmin -120 | grep -q . && continue
  git worktree remove --force "$wt" && echo "removed worktree $wt"
done
git worktree prune
for br in $(git branch --format='%(refname:short)' --list 'agent/*' --merged origin/main); do git branch -D "$br" >/dev/null && echo "deleted merged branch $br"; done
target=${CARGO_TARGET_DIR:-$HOME/.cache/rust-mail-target}
max=${TARGET_MAX_GB:-40}
if [ -d "$target" ]; then
  gb=$(du -s --block-size=1G "$target" | cut -f1)
  if [ "$gb" -ge "$max" ] && mkdir /tmp/journal-heavy.lock 2>/dev/null; then
    echo $$ > /tmp/journal-heavy.lock/pid; echo cleanup > /tmp/journal-heavy.lock/cmd
    rm -rf "$target" && echo "cleared $target (${gb} GB)"
    rm -rf /tmp/journal-heavy.lock
  else echo "target dir ${gb} GB (limit ${max} GB)"; fi
fi
find evidence .harness/gate -type f -mtime +7 -delete 2>/dev/null
[ -d ~/.cargo/registry/src ] && find ~/.cargo/registry/src -mindepth 1 -maxdepth 1 -mtime +14 -exec rm -rf {} + 2>/dev/null
df -h "$root" | tail -1
