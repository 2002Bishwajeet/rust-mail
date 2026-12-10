# CLAUDE.md — rust-mail

An all-Rust desktop email client: GPUI (via GPUI Kit) for the UI, IMAP + SMTP for transport, OpenPGP with rPGP, an encrypted local store, and a built-in MCP server so agents can use mail too. The goal is the lowest memory use of any desktop mail client with a better experience than Thunderbird. `rust-mail` is a working name.

Read before you start: `docs/SPEC.md` (what to build and what not to), `docs/adr/` (decisions already made), `AGENTS.md` → this file.

## Layout

```
crates/
  engine/        domain types, traits, sync orchestration — no UI, no I/O framework leaks
  (more crates arrive through issues: store, imap, smtp, mime, pgp, mcp, app)
scripts/gate.sh  the one command that decides whether a change is good (fmt, clippy, nextest, deny, diff guard)
scripts/harness/ the agent harness helpers (select, serial lock, clock, merge guard, problem report)
docs/            SPEC, ADRs, spikes, research
```

The engine never depends on GPUI. The app depends on the engine. The MCP server depends on the engine, never on the app. Keep the engine API plain (owned types, no lifetimes or generics across the boundary) so UniFFI can expose it to mobile later (ADR-0005).

## How to work

- **Copy first, never reinvent.** Before writing anything a mail client already needs (IMAP sync, store schema, threading, account autoconfig, compose, MCP tools, tray, notifications), read how Overlook (MIT), Aviary (Apache-2.0) and Spool (MIT) do it. Local clones are in `~/agent-work/prior-art/` on the G14 (`git -C <dir> pull` first). Copy the code that fits and port it to **our** versions: always the latest GPUI Kit and crates. Never take their pinned or vendored versions (Overlook vendors its own GPUI; Aviary uses GPUI Kit 0.7). Credit each source in `THIRD_PARTY_NOTICES.md`. Never copy from meli (GPL).
- **Simplest thing that meets the spec.** No options, layers or abstractions an issue didn't ask for. If 200 lines could be 50, write 50.
- **Surgical.** Touch what the issue's Scope names, plus whatever the change forces (callers, tests, docs describing the changed behaviour).
- **Tests first** for logic. A bug fix comes with the test that would have caught it.
- **No narrating comments.** Keep only licence headers, public API doc comments, protocol/vendor quirks we can't change (cite the RFC), and issue links. Otherwise rename, extract or type the code until it reads without one. Rules: `.claude/agents/comment-sicko.md`.
- **Don't repeat yourself.** `rg` for an existing helper before writing one.
- **Licensing:** rust-mail is AGPL-3.0-or-later, and the owner keeps the right to sell commercial licences (dual licensing). That only works if we own or may relicense every line, so dependencies stay permissive (MIT, Apache-2.0, BSD, ISC, Zlib, Unicode, MPL-2.0; `deny.toml`) and no code is copied from GPL/AGPL/LGPL projects such as meli. Copying from Apache/MIT projects (Aviary, Overlook, himalaya) is fine with attribution in `THIRD_PARTY_NOTICES.md`.
- **Memory is a feature.** Stream bodies, lazy-load attachments, virtualise lists, no unbounded caches. A change that grows idle RSS needs a reason in the PR.
- **Secrets:** never commit credentials. Tests use the local mail fixture (`scripts/fixture/`), never a real mailbox.

## Checks

`scripts/gate.sh` is the definition of done. Locally, run `scripts/gate.sh --changed` (the crates your branch affects); CI on GitHub runs the same selection plus the UI checks when the app is affected, and its result is what merges. It runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo nextest run`, `cargo deny check` and the diff guard (no new `#[ignore]`, `todo!()`, `unimplemented!()`, `dbg!`, `allow(clippy::…)` or deleted tests without saying why in the PR). It writes its result to `.harness/gate.json`. CI runs the same script on GitHub-hosted runners: on PRs only for the crates `scripts/affected.sh` lists (touched crates and their dependents), on `main` for everything. Harness PRs are merged by `scripts/harness/lander.sh` (a timer) once CI is green; agents never wait on CI, they open the PR and move on to the next issue.

Run heavy commands (cargo build/test/clippy) through `scripts/harness/serial.sh <cmd>`: the G14 has 16 GB and parallel cargo builds will OOM it.

UI work is verified headlessly: GPUI test contexts for interaction, the GPUI Kit driver under `xvfb-run` for scripted flows that end in screenshots, and `scripts/rss.sh` for memory. Read the screenshots you produce.

## Unattended runs

You may be running overnight with no human watching. The clock and budget are real: `scripts/harness/clock.sh` tells you how much time the run has left. Plan your work to fit it.

Stops to avoid: asking whether to continue, stopping after the first passing test, stopping to write hand-off notes, stopping because a task is large. Keep going until the issue's acceptance criteria are met or a real STOP condition applies.

Licences and advisories are not a reason to stop when the answer is clear. A licence with no conditions beyond attribution (public domain, 0BSD, Unlicense, WTFPL, CC0 and the like) gets added to `deny.toml` in the same PR, scoped to the crate when only one crate needs it, with a one-line reason. An "unmaintained" advisory on a transitive crate with no fix gets an ignore entry with a reason. Say so in the PR body.

Real STOP conditions (stop and report, don't improvise): a dependency under a copyleft (GPL, AGPL, LGPL, EUPL, SSPL), proprietary or unknown licence, an unfixed security advisory that our use actually reaches, a change that contradicts an ADR, needing credentials or a real mailbox, scope that turns into a separate feature, or an environment problem you can't fix (missing system package, broken tool). For environment problems run `scripts/harness/report-problem.sh "<what is wrong>"` so the owner sees it in the morning.

## Rules

- No attribution anywhere: no `Co-Authored-By`, no "Generated with Claude Code", no session links in commits, PRs, issues or comments.
- Never push to `main`; work lands through PRs.
- Conventional commits referencing the issue (`feat(engine): … (#12)`).
