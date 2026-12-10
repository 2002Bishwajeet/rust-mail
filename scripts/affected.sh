#!/usr/bin/env bash
# Prints what a branch must check, relative to its merge base with origin/main:
#   ALL                    a workspace-wide file changed (Cargo.toml/lock, toolchain, deny.toml, CI, gate)
#   <pkg> <pkg> …          the crates touched plus every workspace crate that depends on them
#   (nothing)              no crate is affected (docs, scripts, issue templates)
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
base=$(git merge-base HEAD origin/main 2>/dev/null || echo HEAD)
files=$( { git diff --name-only "$base" HEAD; git diff --name-only HEAD; git ls-files -o --exclude-standard; } | sort -u)
if grep -qE '^(Cargo\.(toml|lock)|rust-toolchain\.toml|deny\.toml|\.github/workflows/ci\.yml|scripts/(gate|affected)\.sh)$' <<<"$files"; then
  echo ALL; exit 0
fi
dirs=$(sed -nE 's#^crates/([^/]+)/.*#\1#p' <<<"$files" | sort -u)
[ -n "$dirs" ] || exit 0
cargo metadata --format-version 1 --no-deps | python3 -c '
import json, os, sys
dirs = set(sys.argv[1].split())
pkgs = json.load(sys.stdin)["packages"]
dir_of = {p["name"]: os.path.basename(os.path.dirname(p["manifest_path"])) for p in pkgs}
users = {p["name"]: set() for p in pkgs}
for p in pkgs:
    for d in p["dependencies"]:
        if d["name"] in users:
            users[d["name"]].add(p["name"])
todo = [n for n, d in dir_of.items() if d in dirs]
seen = set(todo)
while todo:
    for u in users[todo.pop()] - seen:
        seen.add(u); todo.append(u)
print(" ".join(sorted(seen)))
' "$dirs"
