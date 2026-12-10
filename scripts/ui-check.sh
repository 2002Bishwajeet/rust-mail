#!/usr/bin/env bash
# The UI checks CI's `ui` job runs (ADR-0007). Builds the app in release with its headless driver,
# plays every scripts/ui/*.txt flow through it under xvfb-run, writing screenshots into
# $EVIDENCE_DIR, then the scripts/ui/fixture/*.txt flows against the local mail fixture when podman
# can start it. Those share one profile, which holds a demo account of 10,000 messages next to the
# fixture's (a profile of just the demo account without podman). Last it measures the idle RSS of
# the real window under Xvfb with that profile (SPEC: < 100 MB): the 10,000-message Inbox open,
# and alice's account synced and in IDLE, since driver builds know the fixture's passwords.
# Renders with Mesa lavapipe when it is installed, so local and CI numbers compare. rss.sh holds
# the memory the app allocates to the SPEC's budget and its code to CODE_BUDGET_MB, and leaves
# the graphics driver's code out (docs/spikes/gpui-kit.md). Exits non-zero on any failure.
#   scripts/ui-check.sh
#   EVIDENCE_DIR=evidence/13 RSS_BUDGET_MB=100 CODE_BUDGET_MB=80 scripts/ui-check.sh
set -uo pipefail
cd "$(git rev-parse --show-toplevel)"
out=$(realpath -m "${EVIDENCE_DIR:-evidence}")
budget=${RSS_BUDGET_MB:-100}
export CODE_BUDGET_MB=${CODE_BUDGET_MB:-80}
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
if command -v podman >/dev/null && scripts/fixture/up.sh && scripts/fixture/seed.sh; then
  for flow in "$PWD"/scripts/ui/fixture/*.txt; do RUST_MAIL_HOME=$profile play "$flow"; done
else
  echo "ui-check: SKIP scripts/ui/fixture (podman or the mail fixture is unavailable)"
  echo "seed 10000" | RUST_MAIL_HOME=$profile GPUI_KIT_DRIVER=stdin "${xvfb[@]}" "$bin" >/dev/null ||
    { echo "FAIL seeding 10,000 messages"; fail=1; }
fi
RUST_MAIL_HOME=$profile "${xvfb[@]}" scripts/rss.sh "$budget" 10 "$bin" || { echo "FAIL idle RSS over budget"; fail=1; }
exit $fail
