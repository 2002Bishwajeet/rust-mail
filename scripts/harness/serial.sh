#!/usr/bin/env bash
# Runs a heavy command (cargo build/test/clippy) under the machine-wide lock shared with the
# other harnesses on this host, in a memory-capped scope so a runaway build can't take the box down.
# One shared target dir: worktrees and CI reuse compiled dependencies (GPUI is a long cold build).
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$HOME/.cache/rust-mail-target}
heavy=~/.claude/bin/heavy
[ -x "$heavy" ] && exec "$heavy" "$@"
LOCK=/tmp/rust-mail-heavy.lock
until mkdir "$LOCK" 2>/dev/null; do
  pid=$(cat "$LOCK/pid" 2>/dev/null)
  [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null && rm -rf "$LOCK"
  sleep 5
done
echo $$ >"$LOCK/pid"
trap 'rm -rf "$LOCK"' EXIT INT TERM
"$@"
