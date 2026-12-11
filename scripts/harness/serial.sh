#!/usr/bin/env bash
# Runs a heavy command (cargo build/test/clippy) under the machine-wide lock shared with the
# other harnesses on this host, in a memory-capped scope so a runaway build can't take the box down.
# The main checkout builds in one shared target dir. Every other worktree gets its own, seeded once as
# a reflink copy of the shared one so dependencies (GPUI is a long cold build) stay compiled. A target
# dir can't be shared between checkouts: cargo hashes workspace crates by their path relative to the
# workspace root, so one checkout's artifacts look fresh to another and it links against stale code.
shared=$HOME/.cache/rust-mail-target
heavy=~/.claude/bin/heavy
top=$(git rev-parse --show-toplevel 2>/dev/null)
main=$(dirname "$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)")
if [ -z "${CARGO_TARGET_DIR:-}" ] && [ -n "$top" ] && [ "$top" != "$main" ]; then
  own=$HOME/.cache/rust-mail-target-wt/$(basename "$top")
  if [ ! -d "$own" ]; then
    seed() {
      mkdir -p "${own%/*}"
      [ -d "$shared" ] && cp -a --reflink=auto "$shared" "$own.tmp" 2>/dev/null && mv "$own.tmp" "$own"
      rm -rf "$own.tmp"; mkdir -p "$own"
      # The copied workspace-crate artifacts must look older than this checkout's sources.
      find "$top/crates" -type f -exec touch {} +
    }
    # Copy between builds, under the same lock, so no half-written artifact is copied.
    if [ -x "$heavy" ]; then "$heavy" bash -c "$(declare -f seed); own='$own' shared='$shared' top='$top' seed"
    else seed; fi
  fi
  export CARGO_TARGET_DIR=$own
fi
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$shared}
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
