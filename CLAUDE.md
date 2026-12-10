# CLAUDE.md — rust-mail

An all-Rust desktop email client: GPUI Kit (shadcn style) for the UI, IMAP and SMTP, OpenPGP with rPGP, an encrypted local store, and a built-in MCP server for agents. The goal is the lowest memory use of any desktop mail client and a better experience than Thunderbird.

Read as needed:
- `docs/SPEC.md`: what to build and what not to.
- `docs/adr/`: decisions already made.
- `docs/DESIGN.md`: UI direction.
- `docs/PRIOR-ART.md`: what to copy, and from where.
- `docs/HARNESS.md`: checks, CI, landing and unattended runs.
- `docs/LICENSING.md`: dependencies and copying.

## Layout

`crates/`:
- `engine`: types, traits, sync
- `imap`, `smtp`, `mime`, `pgp`, `store`: one protocol or job each
- `app`: the GPUI Kit UI
- `fixture`: the test mail server

`scripts/gate.sh` decides whether a change is done.

The engine never depends on GPUI. The app and the MCP server depend on the engine, never on each other. Keep the engine API plain (owned types, no lifetimes or generics across the boundary) for UniFFI (ADR-0005).

## How to work

- **Copy first.** Check `docs/PRIOR-ART.md` before writing anything a mail client already has. Port it to our latest GPUI Kit and crates. Never take their pinned or vendored versions.
- **Simplest thing that meets the spec.** Add no options or layers the issue didn't ask for.
- **Surgical.** Touch the issue's Scope and whatever the change forces.
- **Tests first** for logic. A bug fix comes with the test that would have caught it.
- **Simplify every change** with the simplify skill before review (the harness does this per PR).
- **No narrating comments** (`.claude/agents/comment-sicko.md`). `rg` for an existing helper before writing one.
- **Memory is a feature.** Stream bodies, virtualise lists, no unbounded caches. Growing idle RSS needs a reason in the PR.
- **Secrets:** never commit credentials. Tests use the fixture, never a real mailbox.

## Done

`scripts/harness/serial.sh scripts/gate.sh --changed` passes. For UI work, also read the screenshots you produce. Run heavy cargo commands only through `scripts/harness/serial.sh`. Details: `docs/HARNESS.md`.

## Rules

- No attribution anywhere: no `Co-Authored-By`, no "Generated with Claude Code", no session links.
- Never push to `main`. Work lands through PRs. Agents don't wait on CI.
- Conventional commits referencing the issue (`feat(engine): … (#12)`).
