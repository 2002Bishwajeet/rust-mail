#!/usr/bin/env bash
# The UI checks CI's `ui` job runs (ADR-0007). Builds the app in release with its headless driver,
# plays every scripts/ui/*.txt flow through it under xvfb-run, writing screenshots into
# $EVIDENCE_DIR, then the scripts/ui/fixture/*.txt flows against the local mail fixture when podman
# is installed (a fixture that doesn't start fails the check). Those share one profile, which holds
# a demo account of 10,000 messages next to the fixture's (a profile of just the demo account
# without podman). Last it measures the idle RSS of the real window under Xvfb with that profile:
# the 10,000-message Inbox open, and alice's account synced and in IDLE, since driver builds know
# the fixture's passwords. From seeding the fixture to the end it holds the host-wide lock the
# fixture_* tests take (crates/fixture), so it never resets the server under another worktree's
# tests. Renders with Mesa lavapipe
# when it is installed, so local and CI numbers compare. The budget is about 15% over the baseline
# in docs/spikes/gpui-kit.md, so it catches regressions; it is not the SPEC's 100 MB, which the app
# doesn't meet yet (#107). Exits non-zero on any failure.
#   scripts/ui-check.sh
#   EVIDENCE_DIR=evidence/13 RSS_BUDGET_MB=320 scripts/ui-check.sh
set -uo pipefail
cd "$(git rev-parse --show-toplevel)"
out=$(realpath -m "${EVIDENCE_DIR:-evidence}")
budget=${RSS_BUDGET_MB:-290}
lavapipe=$(ls /usr/share/vulkan/icd.d/lvp_icd*.json 2>/dev/null | head -1)
[ -n "$lavapipe" ] && export VK_ICD_FILENAMES=$lavapipe
xvfb=(xvfb-run -a -s '-screen 0 1280x800x24')

bin=$(cargo build -p app --features driver --release --locked --message-format=json-render-diagnostics |
  jq -r 'select(.executable != null) | .executable' | tail -1)
[ -x "$bin" ] || { echo "ui-check: build failed"; exit 1; }
mkdir -p "$out"
profile=$(mktemp -d)
trap 'rm -rf "$profile"' EXIT

fail=0
play() {
  echo "ui-check: ${1#"$PWD"/}"
  (cd "$out" && GPUI_KIT_DRIVER=stdin "${xvfb[@]}" "$bin" <"$1") || { echo "FAIL ${1##*/}"; fail=1; }
}
for flow in "$PWD"/scripts/ui/*.txt; do play "$flow"; done
fixture=0
if ! command -v podman >/dev/null; then
  echo "ui-check: SKIP scripts/ui/fixture (podman is not installed)"
else
  exec 9>"${TMPDIR:-/tmp}/rust-mail-fixture.lock"
  flock 9
  # podman's conmon outlives the container start and keeps every fd it inherits: with the lock's,
  # it would hold the lock until the fixture stops.
  if scripts/fixture/up.sh 9>&- && scripts/fixture/seed.sh 9>&-; then fixture=1
  else echo "FAIL the mail fixture didn't start or seed"; fail=1; fi
fi
if [ $fixture = 1 ]; then
  for flow in "$PWD"/scripts/ui/fixture/*.txt; do RUST_MAIL_HOME=$profile play "$flow"; done
else
  echo "seed 10000" | RUST_MAIL_HOME=$profile GPUI_KIT_DRIVER=stdin "${xvfb[@]}" "$bin" >/dev/null ||
    { echo "FAIL seeding 10,000 messages"; fail=1; }
fi
RUST_MAIL_HOME=$profile "${xvfb[@]}" scripts/rss.sh "$budget" 10 "$bin" || { echo "FAIL idle RSS over budget"; fail=1; }
exit $fail
