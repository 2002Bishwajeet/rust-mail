# Prior art: what to copy, what to avoid

Reviewed on 2026-12-10. Local clones live in `~/agent-work/prior-art/` on the G14; run `git pull` first. Copy code and port it to **our** versions: the latest GPUI Kit, io-imap, SQLCipher. Never take their pinned or vendored dependencies. Credit every source in `THIRD_PARTY_NOTICES.md`. Never copy from meli (GPL).

**Clean room: [flectar/mail](https://github.com/flectar/mail)** (AGPL-3.0-only, Slint, Blitz, about 566k lines; studied 2026-12-10). The owner wants its good ideas, but its licence would end our dual licensing, so we use a clean room. Only the study agent reads its source, and it writes what it learned, in its own words and without code, to `docs/prior-art/flectar.md`. Implementers read those notes, **never Flectar's source**, and write our own code for our stack (GPUI Kit, io-imap, SQLCipher, rPGP). Take no code, tests, assets or translated snippets from it.

None of the three is a full model for us. All of them store mail unencrypted, two of the three mix sync code into the UI crate, and two of the three hold whole mailboxes in RAM. Copy pieces only.

## Copy (ranked)

| What | From | Files | Use in |
|---|---|---|---|
| Send reconciliation: mark Sent only after the provider accepts; an `Uncertain` state; `SendOutcome::{Delivered, NotDelivered, Unknown}` | Overlook (MIT) | `crates/overlook-provider/src/lib.rs`, `overlook-app/src/sync.rs` ~871-1020, `provider/src/imap/mod.rs` header | #8, #21 |
| CONDSTORE/QRESYNC per folder, `STATUS` skip, `CHANGEDSINCE … VANISHED`, UIDVALIDITY reset | Overlook | `provider/src/imap/mod.rs` (1-45, 166, 1239-1275) | #8. Rewrite on io-imap; keep cursors in tables, not JSON |
| IDLE watcher: own connection, re-IDLE every 25 min, backoff, pause after an auth failure; shared folder queue over 4 connections | Spool (MIT) | `crates/net/src/idle.rs`, `net/src/imap.rs` (`fetch_ranges`, `fill_backwards`) | #8 |
| Offline op queue: enqueue in the same transaction as the local edit, merge adjacent ops, count attempts on claim, cap each drain | Spool | `crates/store/src/outbox.rs`, `crates/net/src/outbox.rs` | #8 |
| Outbox ordering and retry: undo-send as a deferred deadline, no resend after a dropped connection, retry on SMTP 4xx, detached drains | Aviary (Apache-2.0) | `src/runtime/operation_store.rs`, `operations.rs`, `retry.rs` | #8, #21 |
| Two-way drafts sync: baseline to tell local and remote edits apart, stable Message-ID, keep both on conflict | Overlook | `overlook-app/src/draft_sync.rs`, `provider/src/imap/drafts.rs` | #20 |
| Large messages fetched part by part from BODYSTRUCTURE (over 2 MiB) | Overlook | `provider/src/imap/structure.rs` | #8, #24 |
| Scripted fake IMAP server (CONDSTORE, QRESYNC, IDLE, APPENDUID, dropped connections) | Overlook | `provider/src/imap/fake.rs` | #8 tests, alongside our Stalwart fixture |
| FTS5: contentless with `contentless_delete=1`, `remove_diacritics 2`, guarded triggers, 64 KB body cap; search-operator parser | Overlook V23 / Aviary | `overlook-store/src/schema.rs`; Aviary `runtime/mail_cache.rs`, `search_query.rs` | #6 |
| Migrations tied to `user_version`, one transaction each; separate read-only WAL connection | Overlook, Spool | `overlook-store/src/schema.rs`; Spool `store/src/lib.rs` ~2087 | #6 |
| Threading by References/In-Reply-To (Overlook); incremental JWZ with union-find (Spool) | Overlook, Spool | `overlook-core/src/threading.rs`; Spool `core/src/thread.rs` (don't load every message to build its maps) | #6, #55 |
| HTML reader via Blitz: document on its own thread, band rasteriser around the viewport, `cid:` images, gated remote fetch, Outlook HTML fixes, 74 tests | Aviary | `src/ui/blitz_body.rs`, `blitz_body/{bands,paint,net,outlook}.rs` | #12, #55. Use much smaller budgets (≈32 MB, 2 live docs) |
| Virtual message list with cached row sizes | Aviary | `src/ui/inbox/messages.rs` | #13 |
| Tray and notifications | Aviary | `src/tray.rs`, `src/notify.rs` | #22 |
| Keyring: oo7 on Linux, Security.framework on macOS, no plain-file fallback, audit log | Overlook | `overlook-app/src/credentials.rs` | #26, #53 |
| Account autoconfig: presets, then Thunderbird ISPDB, then guesses. Add the domain's own autoconfig URL, SRV (RFC 6186) and MX, which Overlook lacks | Overlook | `overlook-app/src/autoconfig.rs` | #26 |
| MCP: scopes per grant, a token per grant, `if_revision` on writes, receipts and undo | Overlook | `overlook-app/src/mcp/` | #14. Not its send approval (the agent passes `confirmed: true` itself). We need human approval (#27) and fenced untrusted content (mcp-gateway) |
| Memory: `mallopt` thresholds to return freed buffers to the OS; an in-app RSS report | Aviary | `src/main.rs` 112-140, `src/ui/memory.rs` | #28 |
| Benchmarks: headless regression harness (median, tail, noise-aware delta); external comparison method against Thunderbird and Apple Mail | Spool | `crates/bench/`, `bench/README.md` | #28. Add RSS, and don't trust their published memory numbers |

## Avoid

- **Overlook:**
  - HTML through sandboxed Chromium;
  - the whole account index held in memory and rebuilt after every sync;
  - syncing only a 100-message window;
  - the engine living in the app crate;
  - blocking `imap` alpha behind an async trait;
  - a vendored GPUI fork.
- **Aviary:**
  - IMAP sync (no IDLE, CONDSTORE or deletion detection; flags only for the visible page);
  - an unencrypted cache that is dropped on schema change;
  - the Notion-style composer (one entity per block);
  - error handling by string matching;
  - a 256 MB raster budget.
- **Spool:**
  - full-body download and a full flag rescan on every sync;
  - no raw message source kept (we need it for PGP verification);
  - up to 200k list rows held in RAM;
  - sync orchestration in the UI crate;
  - async-std mixed with smol;
  - no CI.
