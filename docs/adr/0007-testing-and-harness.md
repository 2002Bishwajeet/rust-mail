# ADR-0007: Testing strategy and agent harness

Status: accepted (2026-12-10)

## Decision
- `scripts/gate.sh` is the single definition of done (fmt, clippy -D warnings, nextest, cargo-deny, diff guard). CI runs the same script on a self-hosted runner on the G14 (label `g14`). Merge only through `scripts/harness/merge-guard.sh`, which requires the `gate` check (and `ui` once the app exists) to be present and green.
- Mail e2e tests run against a local IMAP/SMTP fixture in podman (`scripts/fixture/`), seeded idempotently. Never a real mailbox.
- UI: GPUI/GPUI Kit test contexts for interaction; the GPUI Kit driver under `xvfb-run` with lavapipe for scripted flows ending in screenshots; `scripts/rss.sh` as a memory gate. CI uploads screenshots as the `evidence` artifact and the land agent reads every one.
- The harness follows Anthropic's "unhobbling agent harnesses" guidance: completion criteria checked by scripts not by agents' word, specific failures fed back with capped retries, real time budget shown to agents (`clock.sh`), named stops-to-avoid, a problem-report tool, no forced review stages for small changes.
