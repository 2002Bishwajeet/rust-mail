# Spike: io-imap against the fixture (#5)

**Recommendation: keep `io-imap`.** It passed every acceptance check against the Stalwart fixture with small workarounds, all on our side. Switching to `async-imap` would cost QRESYNC and keep the same chrono advisory. ADR-0002 stands unchanged.

## Setup

- `io-imap` 0.12.0 (Apache-2.0/MIT) on `imap-codec` 2.0.0-alpha.10 / `imap-types` 2.0.0-alpha.8, with only the `std` feature. Its own TLS stack (`pimalaya-stream`) is not used.
- `crates/imap` drives the sans-I/O coroutines from a tokio `TcpStream` wrapped in `tokio-rustls`. The caller passes the rustls `ClientConfig`.
- Fixture: Stalwart v1.2.4 (`scripts/fixture/`), IMAPS on 127.0.0.1:31993. It advertises IMAP4rev2, CONDSTORE, QRESYNC, IDLE, MOVE, UIDPLUS, SPECIAL-USE and LITERAL+.
- Tests: `crates/imap/tests/fixture_imap.rs` (16 tests against the fixture) and `crates/imap/src/convert.rs` (23 unit tests that decode real wire lines with `imap-codec`).

## Results

| Acceptance check | Test | Result |
|---|---|---|
| Login | `wrong_password_is_an_auth_error`, and every other test | pass; a NO maps to `Error::Auth` |
| LIST with special-use | `list_reports_special_use_roles` | pass; all six roles found (`Sent Items`, `Deleted Items`, `Junk Mail` are Stalwart's names) |
| SELECT with CONDSTORE returns HIGHESTMODSEQ | `select_with_condstore_reports_highest_modseq` | pass |
| Envelopes for a UID range | `fetch_summaries_returns_envelopes_for_a_uid_range` | pass; RFC 2047 subjects and names decoded, References read |
| Flags changed since a modseq | `flags_changed_since_modseq_lists_only_the_stored_message` | pass (`UID FETCH 1:* … (CHANGEDSINCE n)`) |
| Streamed body | `body_streams_in_chunks_that_add_up_to_the_message` | pass; 256-byte `BODY.PEEK[]<offset.len>` chunks reassemble the corpus file byte for byte |
| STORE flags | `store_replace_and_remove_change_flags` | pass |
| MOVE | `move_takes_messages_out_of_the_mailbox` | pass (`UID MOVE`) |
| QRESYNC VANISHED on reconnect after a delete | `qresync_reports_vanished_uids_on_reconnect_after_a_delete` | pass; a fresh connection's `SELECT … (QRESYNC (v m))` reports the two UIDs another session expunged |
| IDLE wakes within 2 s of an append by another session | `idle_wakes_within_two_seconds_of_an_append_by_another_session` | pass; woke **~1 ms** after the APPEND completed |
| 1,000 envelopes: peak RSS growth < 20 MB | `fetching_1000_envelopes_grows_peak_rss_by_less_than_20_mb` | pass; **6.8 MB** (`VmHWM` after the fetch minus `VmRSS` before it, with `VmHWM` reset via `/proc/self/clear_refs`) |

Also covered: APPEND returns the APPENDUID, UID EXPUNGE removes only the named `\Deleted` messages, IDLE times out cleanly and the connection stays usable afterwards, and a missing mailbox or UID maps to `Error::NotFound`.

## What worked

- **One pump for everything.** `io-imap` exposes `ImapClientAsync`: implement `run` and you get about 40 commands. `Connection::drive` (about 60 lines) answers tag, read and write requests over the tokio socket. It also drives the IDLE coroutine, which has its own yield type.
- **CONDSTORE/QRESYNC are first class.** `SelectParameter::CondStore`, `FetchModifier::ChangedSince`, `select_qresync` and `ImapMailboxSelectData::vanished_earlier` cover the sync engine's needs without raw commands.
- **Mailbox names** are converted between modified UTF-7 and Unicode inside `io-imap`.
- **Response limits.** Each command's response is bounded (`ImapSendBudget`), and FETCH lines that fail to decode are dropped item by item rather than failing the whole command.

## What didn't, and the workarounds

1. **APPEND took ~44 ms each** (1,000 appends: 47 s). Cause: Nagle's algorithm. A synchronising literal is written in pieces after the `+` continuation, and the last piece waits for a delayed ACK. Fix: `set_nodelay(true)` on the socket, which brought it down to 4.7 s. This would affect any IMAP client, not only `io-imap`.
2. **IDLE timeout.** The IDLE coroutine only checks its timer when it is resumed, so a socket read that never returns never sees it. `drive` races the read against a tokio deadline. On timeout, or when mailbox data arrives, it raises the coroutine's `done` flag, and the coroutine then sends DONE and waits for the tagged OK. Untagged `OK` keep-alives do not count as changes; only data responses (EXISTS, EXPUNGE, FETCH, VANISHED) do.
3. **`ENABLE QRESYNC`** has no typed variant in `CapabilityEnable`, so it is sent as an `Atom`, the same way `io-imap`'s own watcher does it. If the server does not confirm it in ENABLED, QRESYNC is treated as absent.
4. **The engine trait has no QRESYNC select.** `ImapSession::select` returns only `SyncState`, so `Session::select_qresync` is an inherent method for now. When the sync engine is built it should be added to `ImapSession`, returning the vanished UIDs (and the changed flags `ImapMailboxSelectData::changed` already carries). `list_uids` stays the fallback for servers without QRESYNC.
5. **ENVELOPE has no References.** `fetch_summaries` also asks for `BODY.PEEK[HEADER.FIELDS (REFERENCES)]` in the same FETCH.
6. **ENVELOPE strings are raw.** Subjects and display names are RFC 2047-decoded with `mime-rs` and dates parsed with `chrono`. `io-imap` already depends on both, so the tree gains no crates. The weekday is stripped before parsing because chrono rejects a wrong weekday.
7. **chrono is flagged unmaintained** (RUSTSEC-2026-0543; not a vulnerability). `io-imap`, `imap-codec`, `imap-types` and `async-imap` all depend on it, so `deny.toml` ignores that one advisory, with the reason recorded. Remove the ignore when `io-imap` moves off chrono.
8. **Stalwart quirks** (server behaviour, not `io-imap` bugs): Stalwart manages the `$hasnoattachment` keyword itself, keeps it through a `FLAGS` replace, and returns keywords lowercased. `Flags` already compares keywords case-insensitively.

## Not covered (later issues)

- STARTTLS and SASL mechanisms other than LOGIN. `io-imap`'s `ImapSessionOpen` covers both and can be driven by the same pump.
- A MOVE fallback (COPY + STORE + UID EXPUNGE) for servers without MOVE.
- Streaming a whole body into a sink with `ImapMessageFetchStream` in one command. The trait asks for chunks, so each chunk costs a round trip; fine for opening a message, worth revisiting for large attachments.
- Reconnect with backoff (SPEC §3.2) belongs in the sync engine, not here.

## Why not async-imap

- No QRESYNC (ADR-0002). 0.12.0 has `select_condstore` but no QRESYNC SELECT or ENABLE helper. `imap-proto` can parse `VANISHED`, but we would have to send the command raw and pick the VANISHED lines out of the unsolicited-response channel ourselves, or fall back to diffing `list_uids`.
- It also depends on chrono, so the advisory remains.
- It is tied to its own async runtime features (`runtime-tokio` / `runtime-async-std`). `io-imap` is runtime-free, which also suits UniFFI later (ADR-0005).

The risk with `io-imap` remains its 0.x version: the API moves, and imap-codec is an alpha. Every use of it is in `crates/imap/src/`, behind `ImapSession`, so an upgrade or a swap stays local to this crate.
