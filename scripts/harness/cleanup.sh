#!/usr/bin/env bash
# Keeps the G14's disk in check. Runs hourly (systemd timer), at the start of every harness wave, and
# after every merge. Safe any time: it skips anything in use.
#   - worktrees under .claude/worktrees: removed when their branch has no open PR, nothing unpushed and no
#     change in 2 hours; a worktree kept alive still loses its own target/ after 60 idle minutes
#   - merged agent/* branches and stale worktree records
#   - the shared cargo target dir: `cargo sweep`-style age trim is not available, so it is emptied when it
#     passes $TARGET_MAX_GB (default 30) or the disk has less than $MIN_FREE_GB (default 40) free,
#     but only while no build holds the heavy lock
#   - cargo registry: unpacked sources and downloaded .crate files unused for 14 days; git checkouts for 14 days
#   - evidence/ screenshots and .harness/gate logs older than 7 days
set -uo pipefail
root=$(git -C "${1:-$(dirname "$0")/../..}" rev-parse --show-toplevel)
repo=2002Bishwajeet/rust-mail
lock=/tmp/journal-heavy.lock
cd "$root"
git fetch -q --prune origin
idle() { [ -z "$(find "$1" -path "$1/target" -prune -o -newermt "-$2 minutes" -print -quit 2>/dev/null)" ]; }
for wt in .claude/worktrees/*/; do
  [ -d "$wt" ] || continue
  wt=${wt%/}
  br=$(git -C "$wt" branch --show-current 2>/dev/null)
  pr=
  [ -n "$br" ] && pr=$(gh pr list -R $repo --state open --head "$br" --json number -q '.[].number' 2>/dev/null)
  if [ -z "$(git -C "$wt" status --porcelain 2>/dev/null)" ] \
     && { [ -z "$br" ] || [ -z "$(git -C "$wt" log "origin/$br..HEAD" --oneline 2>/dev/null || echo unpushed)" ]; } \
     && [ -z "$pr" ] && idle "$wt" 120; then
    git worktree remove --force "$wt" && echo "removed worktree $wt"
  elif [ -d "$wt/target" ] && idle "$wt" 60; then
    rm -rf "$wt/target" && echo "cleared idle $wt/target"
  fi
done
git worktree prune
for br in $(git branch --format='%(if)%(worktreepath)%(then)%(else)%(refname:short)%(end)' --list 'agent/*' --merged origin/main); do
  git branch -D "$br" >/dev/null && echo "deleted merged branch $br"
done
target=${CARGO_TARGET_DIR:-$HOME/.cache/rust-mail-target}
max=${TARGET_MAX_GB:-30} min_free=${MIN_FREE_GB:-40}
free=$(df --output=avail --block-size=1G "$root" | tail -1 | tr -d ' ')
if [ -d "$target" ]; then
  gb=$(du -s --block-size=1G "$target" | cut -f1)
  if { [ "$gb" -ge "$max" ] || [ "$free" -lt "$min_free" ]; } && mkdir "$lock" 2>/dev/null; then
    echo $$ >"$lock/pid"; echo cleanup >"$lock/cmd"
    rm -rf "$target" && echo "cleared $target (${gb} GB, ${free} GB free)"
    rm -rf "$lock"
  else echo "target dir ${gb} GB (limit ${max} GB), ${free} GB free"; fi
fi
for d in ~/.cargo/registry/src ~/.cargo/registry/cache ~/.cargo/git/checkouts; do
  [ -d "$d" ] && find "$d" -mindepth 2 -maxdepth 2 -atime +14 -exec rm -rf {} + 2>/dev/null
done
find evidence .harness/gate -type f -mtime +7 -delete 2>/dev/null
df -h "$root" | tail -1
