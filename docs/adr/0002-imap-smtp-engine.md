# ADR-0002: IMAP + SMTP engine crates

Status: accepted (2026-12-10). Supersedes the earlier JMAP-only plan: Homebase mail does not expose JMAP and there is no plan to.

## Decision
| Job | Crate | Licence |
|---|---|---|
| IMAP | `io-imap` (Pimalaya, on `imap-codec`): IDLE, CONDSTORE/QRESYNC, MOVE, UIDPLUS, streamed bodies | Apache-2.0 |
| IMAP fallback | `async-imap` (no QRESYNC) | Apache-2.0 |
| SMTP | `lettre` (rustls) | MIT |
| MIME | `mail-parser` (read), `mail-builder` (write) | MIT/Apache-2.0 |

IMAP sits behind our own `ImapSession` trait in `engine`, so the implementation can be swapped if `io-imap` (0.x, fast-moving) lets us down. Sync state per mailbox: UIDVALIDITY, UIDNEXT, HIGHESTMODSEQ. One connection per account for IDLE, one for commands.

Spike RM-003 confirms `io-imap` against the local fixture before the sync engine is built on it.

## Rejected
`email-lib`/pimalaya core (superseded by `io-*`), melib (GPL), `imap` 3.0-alpha (stalled).
