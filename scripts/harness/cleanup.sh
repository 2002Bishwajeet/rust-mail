#!/usr/bin/env bash
# Keeps the G14's disk in check. Runs hourly (systemd timer), at the start of every harness wave, and
# after every merge. Safe any time: it skips anything in use.
#   - worktrees under .claude/worktrees: removed when their branch has no open PR, nothing unpushed and no
#     change in 2 hours; a worktree kept alive still loses its own target/ after 60 idle minutes
#   - merged agent/* branches and stale worktree records
#   - per-worktree cargo target dirs (~/.cache/rust-mail-target-wt/<worktree>) whose worktree is gone or idle
#   - the shared cargo target dir, once it passes $TARGET_MAX_GB (default 30) or the disk has less than
#     $MIN_FREE_GB (default 40) free: waits up to 15 minutes for a gap between builds (the heavy lock), drops
#     artifacts untouched for 2 days, and empties it if it is still over the limit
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
# Per-worktree target dirs (scripts/harness/serial.sh): dropped with their worktree or after 60 idle minutes.
for t in ~/.cache/rust-mail-target-wt/*/; do
  [ -d "$t" ] || continue
  t=${t%/}
  wt=$(git worktree list --porcelain | sed -n 's/^worktree //p' | grep -m1 "/$(basename "$t")$")
  { [ -z "$wt" ] || idle "$wt" 60; } && rm -rf "$t" && echo "removed $t"
done
for br in $(git branch --format='%(if)%(worktreepath)%(then)%(else)%(refname:short)%(end)' --list 'agent/*' --merged origin/main); do
  git branch -D "$br" >/dev/null && echo "deleted merged branch $br"
done
target=${CARGO_TARGET_DIR:-$HOME/.cache/rust-mail-target}
max=${TARGET_MAX_GB:-30} min_free=${MIN_FREE_GB:-40}
free=$(df --output=avail --block-size=1G "$root" | tail -1 | tr -d ' ')
if [ -d "$target" ]; then
  gb=$(du -s --block-size=1G "$target" | cut -f1)
  if [ "$gb" -ge "$max" ] || [ "$free" -lt "$min_free" ]; then
    # Builds hold the heavy lock nearly back to back, so wait up to 15 minutes for a gap.
    got=; for _ in $(seq 90); do mkdir "$lock" 2>/dev/null && { got=1; break; }; sleep 10; done
    if [ -n "$got" ]; then
      echo $$ >"$lock/pid"; echo cleanup >"$lock/cmd"
      # Artifacts from old dependency versions and features pile up: drop what no build touched in 2 days.
      find "$target"/*/build "$target"/*/deps "$target"/*/incremental -mindepth 1 -maxdepth 1 -mtime +2 -exec rm -rf {} + 2>/dev/null
      after=$(du -s --block-size=1G "$target" | cut -f1)
      if [ "$after" -ge "$max" ]; then rm -rf "$target"; after=0; fi
      echo "target dir ${gb} GB -> ${after} GB (${free} GB free before)"
      rm -rf "$lock"
    else echo "target dir ${gb} GB over ${max} GB, but builds held the lock for 15 minutes"; fi
  else echo "target dir ${gb} GB (limit ${max} GB), ${free} GB free"; fi
fi
for d in ~/.cargo/registry/src ~/.cargo/registry/cache ~/.cargo/git/checkouts; do
  [ -d "$d" ] && find "$d" -mindepth 2 -maxdepth 2 -atime +14 -exec rm -rf {} + 2>/dev/null
done
find evidence .harness/gate -type f -mtime +7 -delete 2>/dev/null
df -h "$root" | tail -1
