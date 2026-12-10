#!/usr/bin/env bash
# The definition of done. Runs every check, records each exit code in .harness/gate.json,
# prints a one-line verdict per check and the tail of each failure, and exits non-zero if any failed.
#   scripts/gate.sh            all checks
#   scripts/gate.sh -p <crate> clippy/tests for one crate only (fmt, deny and diff guard still run)
#   scripts/gate.sh --changed  clippy/tests only for the crates scripts/affected.sh lists (touched crates and
#                              their dependents; all on workspace-wide changes; none for docs/scripts).
#                              PR CI and the local default; pushes to main run everything.
set -uo pipefail
cd "$(git rev-parse --show-toplevel)"
scope=(--workspace)
[ "${1:-}" = -p ] && scope=(-p "$2")
if [ "${1:-}" = --changed ]; then
  affected=$(scripts/affected.sh)
  case $affected in
    ALL) ;;
    "") scope=() ;;
    *) scope=(); for p in $affected; do scope+=(-p "$p"); done ;;
  esac
fi
mkdir -p .harness/gate
sha=$(git rev-parse --short HEAD)
results=()
fail=0
check() {
  local name=$1; shift
  local log=.harness/gate/$name.log
  "$@" >"$log" 2>&1
  local code=$?
  results+=("{\"check\":\"$name\",\"exit\":$code}")
  if [ $code = 0 ]; then echo "PASS $name"; else
    echo "FAIL $name (exit $code) — last lines of $log:"; tail -25 "$log" | sed 's/^/    /'; fail=1
  fi
}
check fmt cargo fmt --all -- --check
if [ ${#scope[@]} = 0 ]; then echo "SKIP clippy, test (no crate affected)"; else
  check clippy cargo clippy "${scope[@]}" --all-targets --locked -- -D warnings
  # Off CI, skip the GUI crates' tests: linking their debug test binaries swaps a 16 GB machine
  # until the OOM killer takes the desktop. The PR's CI runs them; clippy still checks them here.
  tests=("${scope[@]}")
  if [ -z "${CI:-}" ]; then
    gui=(app mail-render)
    if [ "${tests[0]}" = --workspace ]; then for g in "${gui[@]}"; do tests+=(--exclude "$g"); done
    else
      kept=(); for ((i = 0; i < ${#tests[@]}; i += 2)); do
        [[ " ${gui[*]} " = *" ${tests[i+1]} "* ]] || kept+=(-p "${tests[i+1]}")
      done; tests=("${kept[@]}")
    fi
  fi
  if [ ${#tests[@]} = 0 ]; then echo "SKIP test (GUI crates only; CI runs them)"
  else check test cargo nextest run "${tests[@]}" --locked --no-tests=warn; fi
fi
check deny cargo deny --log-level error check
check diff-guard scripts/harness/diff-guard.sh
printf '{"sha":"%s","pass":%s,"checks":[%s]}\n' "$sha" "$([ $fail = 0 ] && echo true || echo false)" "$(IFS=,; echo "${results[*]}")" > .harness/gate.json
cat .harness/gate.json
exit $fail
