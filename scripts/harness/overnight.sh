#!/usr/bin/env bash
# Starts an unattended harness run in a tmux session on this machine.
#   scripts/harness/overnight.sh <issue|epic#…> <until, e.g. 2026-12-10T10:00+05:30>
# Print mode stops background work 10 minutes after the last turn unless the ceiling is lifted,
# which would kill the implement-epic workflow mid-wave.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
issues=$1 until=$2
log=~/agent-work/rust-mail-run-$(date +%Y%m%d-%H%M).log
mkdir -p ~/agent-work
tmux kill-session -t rm-overnight 2>/dev/null || true
tmux new-session -d -s rm-overnight -c "$PWD" \
  "env CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS=0 claude -p '/implement $issues --loop --until $until' --dangerously-skip-permissions > $log 2>&1; echo EXIT=\$? >> $log"
echo "started rm-overnight, log $log"
