# Checks, CI and unattended runs

## Checks

`scripts/gate.sh` is the definition of done. It runs:
- `cargo fmt --check`;
- `cargo clippy --all-targets -- -D warnings`;
- `cargo nextest run`;
- `cargo deny check`;
- the diff guard: no new `#[ignore]`, `todo!()`, `unimplemented!()`, `dbg!`, `allow(clippy::…)` or deleted tests, unless the PR says why. The escape hatch is `// guard: <reason>`.

It writes its result to `.harness/gate.json`.

- Locally: `scripts/harness/serial.sh scripts/gate.sh --changed`. Use `-p <crate>` while iterating.
- `--changed` checks the crates `scripts/affected.sh` lists: the touched crates plus their dependents. It checks everything when a workspace-wide file changes, and runs no clippy or tests for docs-only changes.
- Locally the gate skips the tests of the GUI crates (`app`, `mail-render`); clippy still checks them. Linking their debug test binaries swapped the 16 GB G14 until the OOM killer took the desktop session (2026-12-10). The PR's CI runs those tests, and the lander reports failures. Don't run `cargo test`/`nextest` on those crates by hand.
- CI (GitHub-hosted, `.github/workflows/ci.yml`) runs the same selection on PRs, plus the `ui` job when the app is affected. On `main` it runs everything.
- Run heavy commands (cargo build, test, clippy) only through `scripts/harness/serial.sh <cmd>`. It's a machine-wide lock: the G14 has 16 GB, and parallel builds run out of memory.

## UI verification

UI changes are verified headlessly:
- GPUI test contexts for interaction;
- the app's driver under `xvfb-run` for scripted flows that end in screenshots (`scripts/ui-check.sh`, `scripts/ui/*.txt`);
- `scripts/rss.sh` for memory.

Open every screenshot you produce. Blank, clipped or overlapping output is a failure.

## Landing

Agents never wait on CI. They open the PR and move on to the next issue. `scripts/harness/lander.sh`, a systemd timer every 2 minutes:
- merges green harness PRs;
- updates branches that are behind main;
- labels red or conflicting PRs `ci-failed` and comments with the failing log, so the next wave sends a fix agent;
- labels a PR `blocked` after 2 fix rounds;
- stops merging while `main` is red.

`/implement --loop` waits on `scripts/harness/wait-prs.sh` when only in-flight PRs are holding things up.

## Fix rounds

After checks and review, an agent fixes what failed, and the round repeats while each round leaves fewer open problems. There are at most 5 rounds. If two rounds pass with no progress, or the cap is hit, the issue gets `needs-fix` (not `blocked`), and the next wave gives a fresh agent the pushed branch to continue from the listed problems. After three needs-fix attempts the issue is `blocked` for the owner.

## Unattended runs

Nobody may be watching. `scripts/harness/clock.sh` prints how much of the run is left, so size your work to fit it.

Don't stop for any of these reasons:
- to ask whether to continue;
- after the first passing test;
- to write hand-off notes;
- because the task is large.

Keep going until the acceptance criteria are met or a real STOP condition applies.

Real STOP conditions (stop and report, don't improvise):
- a licence `docs/LICENSING.md` says to stop on;
- an unfixed security advisory that our code actually reaches;
- a change that contradicts an ADR;
- needing credentials or a real mailbox;
- scope that turns into a separate feature;
- an environment problem you can't fix.

For environment problems, run `scripts/harness/report-problem.sh "<what is wrong>"`.

Helpers live in `scripts/harness/`:
- `select.mjs`: decides which issues are ready;
- `watchdog.sh`: restarts a dead run;
- `cleanup.sh`: removes worktrees, branches and caches;
- `overnight.sh`: starts a run.
