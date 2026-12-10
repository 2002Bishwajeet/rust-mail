#!/usr/bin/env bash
# The UI checks CI's `ui` job runs (ADR-0007). Builds the app in release with its headless driver,
# plays every scripts/ui/*.txt flow through it under xvfb-run, writing screenshots into
# $EVIDENCE_DIR, then measures the idle RSS of the real window under Xvfb against a budget.
# Renders with Mesa lavapipe when it is installed, so local and CI numbers compare; lavapipe's
# LLVM adds ~50 MB of mapped code a GPU driver would not (docs/spikes/gpui-kit.md).
# Exits non-zero on any failure.
#   scripts/ui-check.sh
#   EVIDENCE_DIR=evidence/11 RSS_BUDGET_MB=300 scripts/ui-check.sh
set -uo pipefail
cd "$(git rev-parse --show-toplevel)"
out=$(realpath -m "${EVIDENCE_DIR:-evidence}")
budget=${RSS_BUDGET_MB:-250}
lavapipe=$(ls /usr/share/vulkan/icd.d/lvp_icd*.json 2>/dev/null | head -1)
[ -n "$lavapipe" ] && export VK_ICD_FILENAMES=$lavapipe
xvfb=(xvfb-run -a -s '-screen 0 1280x800x24')

bin=$(cargo build -p app --features driver --release --locked --message-format=json-render-diagnostics |
  jq -r 'select(.executable != null) | .executable' | tail -1)
[ -x "$bin" ] || { echo "ui-check: build failed"; exit 1; }
mkdir -p "$out"

fail=0
for flow in "$PWD"/scripts/ui/*.txt; do
  echo "ui-check: ${flow#"$PWD"/}"
  (cd "$out" && GPUI_KIT_DRIVER=stdin "${xvfb[@]}" "$bin" <"$flow") || { echo "FAIL ${flow##*/}"; fail=1; }
done
"${xvfb[@]}" scripts/rss.sh "$budget" 5 "$bin" || { echo "FAIL idle RSS over ${budget} MB"; fail=1; }
exit $fail
