# Prior art: Flectar Mail (clean-room notes)

Studied 2026-12-10 from a read-only clone of flectar/mail (AGPL-3.0-only). These notes are design-level and written in our own words. They contain no code, no pseudo-code, no tests or test data, and none of Flectar's identifiers or comments. File paths are given for provenance only. **Implementers must not open Flectar's source.** Work from these notes and write our own code on our stack (GPUI Kit, io-imap, SQLCipher, rPGP).

## 1. Architecture overview

**Shape.** There is one large core crate (mail, calendar, contacts, files, JMAP, Gmail and Graph APIs, CalDAV/CardDAV, AI, device sync) and an app crate with a Slint UI. The app crate also holds controllers, the composer, the Blitz-based reader and the MCP bridge. Patched forks of Blitz, Vello, Slint internals, fontique and a spell checker are vendored. In total that is roughly 590k lines. The core exposes one façade object with async methods and a broadcast stream of events. The UI calls the methods and turns events into view-model updates. Core never emits user-visible strings; translation happens in the app.

**Async/threading.** It uses one Tokio runtime with only **two worker threads**, because sync is I/O-bound and the UI and renderer need the cores. Blocking-pool threads are created on demand and exit after about 10 s idle, so an idle app has none. SQLite runs on **dedicated threads**: one writer and one read-only reader for mail. Async callers submit closures to them and await the result, so repository code stays synchronous rusqlite. That queue has backpressure. The runtime is owned by the UI thread and shut down there, with a bounded wait for in-flight blocking work. This avoids exit-time crashes on Windows.

**Per-account actors.** Each IMAP account gets a long-lived actor task with a command channel. It owns one "live" connection that runs short cycles and then IDLEs. Separate connections handle (a) on-demand body reads when the user opens a message, (b) a pool of 2 bulk body downloaders and (c) one history backfill connection that walks older UIDs. SMTP has its own durable worker, so a send never waits behind a mailbox cycle. That is up to about 5 connections per account. The number shrinks automatically when a server complains about too many connections.

**Storage.** Plain (unencrypted) SQLite in WAL mode, with about 80 numbered SQL migrations. Decoded text and sanitised HTML bodies live in a body table; the **raw RFC 5322 source is not kept** for IMAP. POP3 originals are kept as files on disk, written durably before the DB row. FTS5 is contentless with contentless-delete and diacritic folding. There are separate FTS tables for attachment names and extracted attachment text. Defensive SQLite settings treat the DB file as untrusted. The page cache is bounded per connection, smaller on the reader. The cache is released after bursts and an optimise pass runs at open. A full integrity scan runs only after a dirty shutdown, detected by leftover WAL files.

**Compared with rust-mail.** Our split (engine/store/imap/smtp/mime/pgp/render crates, GPUI-free engine per ADR-0005) is cleaner than theirs. Their UI controllers own much orchestration. Their concurrency model is worth copying: actor per account, dedicated connections by job type, dedicated DB threads, a tiny runtime. Their storage is weaker than ours (no encryption, no raw source). They use async-imap with **no CONDSTORE/QRESYNC**. Our io-imap plan is ahead here, but their fallback path is very robust and we need one anyway.

## 2. Areas mapped to our work

### 2.1 IMAP sync engine → #8

**Cycle design.** The live connection does only cheap, latency-sensitive work, in this order:
1. Drain user commands.
2. Give queued offline actions one bounded time slice, so a big Inbox catch-up can't starve moves.
3. Check folders: Inbox first, then Sent, Drafts, Archive, then the rest.

Everything heavy (first-time header backfill, body downloads) happens on other connections. A cycle therefore takes seconds and the actor returns to IDLE quickly, even during a multi-hour initial sync.

**Change detection without CONDSTORE.** Each cycle starts with one LIST-STATUS (or per-folder STATUS) and opens only folders whose counts changed. Every 5th cycle opens all of them anyway, because STATUS can't see flag-only changes (stars, read in one place and unread in another). A STATUS change that new arrivals fully explain needs no flag recheck. Within an opened folder:
- **New mail** comes from UIDs above the last seen.
- **Flags** are reconciled only for a window of the most recent ~1,000 UIDs.
- **Deletions** come from a UID SEARCH of undeleted messages compared with the local set, across the whole scanned range.
- **Restoration:** UIDs present remotely but missing locally are re-imported in bounded batches, as a list update and never as a notification. Another client can clear `\Deleted` without a new UID.
- **A local pending action always wins** over remote state. Rows with queued, unconfirmed intent are skipped in both flag and deletion reconciliation.

UIDNEXT is trusted as a high-water mark only when it is consistent. Some servers (Courier) give sparse or absent UIDNEXT.

**Initial sync split.** When a folder is first seen, the engine snapshots the server's highest UID. The live actor owns everything above it. A separate history worker walks downward from it in 500-UID chunks, bounded by a user "mail history" date window (UID SEARCH SINCE). This keeps live mail from being swallowed by, or gapped by, a long backfill. Only a few accounts backfill history at once, and accounts starting together are staggered: a few at once, then 2 s apart, at most 30 s.

**New-mail baseline.** On first contact with an Inbox they record the first "live" UID. Anything at or below it is history and never notifies. The same applies to mail that arrived while the app was closed, which is sorted silently.

**Bodies.** They fetch BODYSTRUCTURE first, plan which text sections are needed, and fetch only those. Attachments wait unless the account opts into "download everything", which takes them one at a time, up to 25 MB, newest first. Background body fetches group UIDs whose section layouts match into one multi-UID FETCH. That covers hundreds of small messages per second, capped at about 8 MiB per batch (4 MiB for Microsoft). There is a shared, account-wide byte budget (about 16 MiB of estimated encoded size) and a cap on how many planning pages are in memory. An oversized single message runs alone. Small read receipts (RFC 8098) are fetched whole. Opening a message takes a separate priority path, with small chunks on its own connection and no shared budget.

**MIME/fetch recovery** (their tests make this a first-class concern; see `sync/mime_recovery_tests.rs`):
- Headers are stored even if the body fails to parse.
- A failing batch is **bisected** to isolate the bad UID, and its siblings still get cached.
- A parser error that may leave unread bytes on the socket means dropping the connection without LOGOUT. The replacement checks UIDVALIDITY before reusing any UID.
- A refused FETCH (tagged NO) is not treated as a parser incompatibility.
- An auth failure on reconnect is surfaced without retrying the fetch.
- The fallback of fetching the whole message is blocked if UIDVALIDITY changed.
- Failed content retries escalate in tiers: about 1 min for the first few, 15 min up to ~20 failures, then daily. Opening the message bypasses the tiers.
- A background job re-derives stored bodies from stored HTML whenever the HTML-to-text logic changes. It is resumable, newest first and yields to sync. That is a cheap answer to "we improved the parser, re-index old mail".

**IDLE.** Inbox only. Before each IDLE the actor reselects the Inbox, because a cycle may have left another folder selected. IDLE is capped at both the next scheduled cycle (the correctness backstop) and 25 min (RFC 2177 / NAT). Any command on the channel interrupts it at once. A connection that has been idle for more than about 60 s gets a NOOP before use. Without IDLE or push, a poll whose wait would exceed ~10 min closes the connection between checks. The folder list is re-read every 30 min, or immediately when a SELECT is refused, and a vanished folder doesn't abort the cycle.

**Pacing and reconnect** (`sync/pacing.rs`; this is the part to copy most closely in spirit):
- Network failures: fast exponential backoff from 1 s to 5 min, ±25 % jitter.
- Server asked to wait without a duration (`[LIMIT]`, `[UNAVAILABLE]`, "too many connections", POP3 `[IN-USE]`/`LOGIN-DELAY`): 1 min growing to 1 h. A named wait (Exchange's "Suggested Backoff Time", Gmail suspensions up to 24 h) is honoured exactly plus a little jitter. **A manual "check now" does not cut a server-named wait short.**
- Auth refused: background work retries only after 5 min, doubling to 5 h, on one connection. The reasoning is fail2ban defaults and RFC 9051's "same credentials won't start working". Re-entering the password or opening a message retries immediately.
- Too many connections: from then on the account opens one fewer background connection.
- Interval checks get ±5 % jitter (1–30 s) so accounts on the same server don't align.
- Sign-in error classification follows RFC 5530. Only uncoded NO, AUTHENTICATIONFAILED, AUTHORIZATIONFAILED or EXPIRED mean "wrong password"; UNAVAILABLE means "try later". If AUTHENTICATE PLAIN fails without a credentials-specific code, LOGIN is tried, because some servers advertise PLAIN and then refuse it.
- UI states per account are "syncing", "idle", "needs sign-in", "waiting for server until T" and "failing for more than a minute". Each has a sidebar marker with the server's own words.

**Folder roles** (`sync/folder_map.rs`): RFC 6154 attributes first, then Gmail-style names, then common-name heuristics across languages. The user can override each role per account, with "Automatic" meaning the server's choice. A folder holds at most one role, and overrides survive relisting. Optionally only subscribed folders are shown (LSUB, falling back to LIST-SUBSCRIBED). Hidden folders still sync and are searchable.

**Threading** (`sync/threading.rs`): a reduced JWZ over References/In-Reply-To, with a reference table indexed by referenced Message-ID. Next comes a normalised-subject fallback, used only when the subject had a reply prefix or the references matched nothing yet, limited to a 14-day window. Otherwise the message starts a new thread. Thread aggregates are recomputed in the same transaction as each flag or delete change.

**Adopt for rust-mail:**
- #8: one live connection per account for cycle+IDLE; separate connections for on-demand reads, a 2-connection body pool and a history walker. Budget about 5 per account and shrink on "too many connections".
- #8: snapshot the high-water mark on first sight. Live work goes upward and history work downward, within a date window. Record a notification baseline UID.
- #8: a QRESYNC path when advertised. As the fallback (it will be needed for Courier and similar servers): STATUS-gated folder opens, a full sweep every Nth cycle, a 1,000-UID flag window, UID SEARCH deletion diff, re-import of reappearing UIDs, and pending intent winning over remote state.
- #8: BODYSTRUCTURE-planned partial fetch, layout-grouped multi-UID batches and global byte budgets. Bisect failing batches; tiered retry with an "open bypasses" rule.
- #8: a pacing module with the error classes above (network, server-asks-wait, named wait, auth refused, too many connections) and jitter everywhere. Make "check now" respect named waits.
- #8/#26: per-account check interval, "push on/off" and a server timeout setting.
- #55/#6: thread resolution with a 14-day subject fallback gated on a reply prefix.

### 2.2 POP3 → #77

Design (`sync/pop3.rs`, `pop3/mod.rs`):
- **Short sessions.** POP3 holds a maildrop lock, so each session is capped at roughly 90 s, 250 downloads, and 500 removals or 30 s of removals. Leftover work continues in a new session about 15 s later.
- **QUIT only after durability.** Retrieved originals go to stable storage first (a file, then one DB transaction). If anything fails earlier, the connection is dropped without QUIT. This leaves the maildrop untouched, which matters with `EXPIRE 0` servers that delete retrieved mail at QUIT. Removal marks are also committed only at QUIT.
- **Identity.** Known messages are keyed by UIDL *and* the size recorded at download. A UIDL listed with a different size, or repeated in one listing, is treated as untrustworthy. It is never removed from the server, and only the newest message under a repeated UIDL is downloaded. Local file names don't derive from the UIDL, since servers reuse them.
- **Planning.** Newest first. TOP (in pipelined batches of ~32) reads Date headers so the mail-history window can skip old mail without retrieving it. Without TOP the window can't apply, because anything retrieved must be kept. Per-message refusals back off from 15 min, doubling to a day, without blocking the rest. Header sections and messages have size caps; an oversized message ends the session without QUIT.
- **Leave on server.** The default is to keep mail on the server. Options are to delete after 7/14/30 days, when deleted locally, or immediately once stored. Mail is never removed before its original is on disk, and never if the local original is missing. A missing local original is re-downloaded while the server still has it.
- **Notifications and rules.** The first complete download is history (silent, rules not applied). Later mail notifies and is rule-sorted, and blocked senders go to Junk silently. Mail sent to yourself stays in Sent instead of being duplicated into the Inbox.
- **Auth.** CAPA, STLS (never falls back to plaintext and rejects data pipelined before the handshake), SASL PLAIN with long-credential continuation, USER/PASS, and LOGIN-DELAY honoured before the next sign-in. "Too many connections" is never classified as a bad password. An unexplained refusal is retried once after a minute before the password is doubted.
- Their client is fuzzed for panics, hangs and limit overruns.

**Adopt for rust-mail (#77):** session budgets; QUIT-after-durable as an invariant with a test; (UIDL, size) identity with a reuse guard; TOP-based date planning; the removal policy matrix; first-download-is-silent; LOGIN-DELAY and IN-USE wired into the pacing module; a fuzz target for the POP3 response parser. Also: on account removal, offer an mbox export, since POP3 mail exists only locally.

### 2.3 Outbox, undo, undo send, send later, snooze → #21, #23

- **One action queue.** Every user mutation is applied optimistically to the local DB and enqueued **in the same transaction**. Executors replay actions in order per account. Each action is claimed atomically before it runs, so undo or cancel either wins the claim or is too late. Each slice of work has a cooperative time budget. Exhausted retries roll back the optimistic change only if no newer intent for that message exists.
- **Moves without COPYUID** clear the UID; later actions find the message by Message-ID in the target folder, comparing the whole header because SEARCH HEADER can match substrings. Undo can therefore find a moved message before its new folder has synced.
- **Undo** groups the actions of one gesture: same kind, created within ~150 ms. A toast offers Undo or Ctrl+Z. A pending action is simply cancelled; one already on the server is reversed. Permanent delete, labels and cross-account moves are not undoable.
- **Undo send** is a send action with a not-before time 5–30 s ahead (configurable or off). Undo reopens it as a draft with its attachments. **Quitting during the window sends immediately** rather than at next launch. With undo send off, the composer stays open until delivery, so failures can be fixed in place.
- **SMTP point of no return** (`smtp/mod.rs`; important). The message is streamed in chunks under an overall deadline, so before the final end-of-data marker the send can still be aborted with no delivery. Immediately before that marker a durable note records "the server may now have it". If the reply is then lost or times out (they wait the RFC 5321 §4.5.3.2.6 duration), the send becomes **uncertain**. It is never auto-retried and shows "may have gone out; check Sent". 5xx is permanent, 4xx or connect failure keeps the full retry budget, and 535 is the only "bad password" reply (with an Exchange "SMTP AUTH disabled for tenant" special case).
- **Sent copy.** A separate IMAP action appends to Sent after SMTP accepts. Its intent is persisted *before* APPEND, and a retry first searches for an existing copy by Message-ID or a submission marker, so a lost APPEND reply never produces two copies. Tagged OK is enough without UIDPLUS. A copy of a message that requests a read receipt is flagged as already answered.
- **Send later** uses the same action with a user-chosen time and a "Scheduled" virtual folder. It is sent by whichever device is running; when the app is closed it goes out at next start. Moving a scheduled message to Trash cancels it, after asking.
- **Snooze** is purely local: a table of thread and wake time, with no server move. Archiving clears it. One scheduler task wakes snoozes and reply reminders and nudges actors when timed actions come due. It asks "anything due since the last tick", so one stuck action can't block later ones. Overdue timers fire at launch.
- **Reply reminders** ("bring back if no reply by T") come from the same scheduler.

**Adopt for rust-mail:**
- #21: same-transaction optimistic apply and enqueue; atomic claim; gesture grouping; newest-intent-wins rollback; Message-ID relink after moves.
- #21: undo send as a deferred action that flushes immediately on quit.
- #21/#8: the end-of-data durable marker and the uncertain state. This matches Overlook's Unknown outcome but is more precise about *when* uncertainty starts.
- #21: Sent append with persisted intent and dedupe by Message-ID.
- #23: local snooze table; one scheduler with "due since last tick" semantics; send-later folder; reply reminders as a cheap extension.

### 2.4 Search → extends #6 (store) and #13

- A Gmail-style parser: words and phrases match as FTS5 prefixes. Operators are `from: to: subject: body: is: has: filename: in: before: after: older_than: newer_than: larger: smaller:`, with `OR` binding tighter than juxtaposition, parentheses, and negation with `-`. Trash and Spam are excluded unless named.
- **If nothing matches all terms, results fall back to any term**, with no extra syntax.
- **Server search:** "Search on server" at the end of local results translates the query to UID SEARCH. Criteria the server can't express *widen* the result (never wrongly narrow it), including under negation. It pages 25 per account, newest first; results are session-only, header-only, and the body loads on open.
- Saved searches appear in the sidebar with unread counts.
- Attachment file names and extracted attachment text are indexed in their own FTS tables.

**Adopt:** the operator grammar and any-term fallback (new search issue); server search with widening semantics; saved searches (M2).

### 2.5 HTML rendering with Blitz → mail-render crate (#55, ADR-0004)

- Blitz plus Vello: the CPU renderer is the default and the GPU one optional, with automatic fallback. Bodies are painted in **tiles about 512 device pixels tall with one tile of overscan above and below**. Painting happens only when the viewport enters an unpainted tile. Tiles are stored as **RGB without alpha**, which roughly halved the scale-2 cost. Compare our ADR-0004, which paints every band up front, up to 64 MiB.
- User-agent stylesheets are parsed once and shared across documents.
- After painting stops, the painter's scratch buffers are released, while decoded images and glyphs are kept.
- When the window goes to the tray, pixels and scratch are dropped but the DOM, selection and scroll position are kept.
- Under memory pressure: overscan tiles, the image cache and the paint cache are dropped, and no overscan is painted for a while.
- **Selection and keyboard copy go through Blitz's own DOM.** Pointer and key events are forwarded into it, which addresses our "page is pixels, no selection" gap.
- **Pre-sanitiser guard:** a parser-only pass measures maximum nesting depth and refuses pathological HTML. Deep nesting made the sanitiser quadratic and took minutes.
- **Resource limits:** `data:`/`cid:` images up to 8 MiB each, always allowed. Remote images up to 5 MiB, at most 4096 px per side, and decoded to at most ~2048×2048 pixel-equivalents. Large JPEGs are decoded with IDCT downscaling. Each document has caps on total bytes (~20 MiB), total pixels and number of requests (~64).
- **Remote content:** off by default; it is a build feature and is per-message consent. Remote fetches resolve DNS and **pin public addresses only**, so loopback, LAN, link-local and metadata IPs are blocked, which defeats DNS rebinding. They go through the app's proxy if one is set. A CSS scanner detects `url()`, `@import` and `image-set` so "load remote content" is offered only when needed.
- "Show HTML source" and "Show message source" are provided for bug reports.
- Quoting for replies keeps only the body, inlines the stylesheet's rules onto elements (skipped for very large messages) and wraps the result in a div carrying the body's colours and fonts.

**Adopt (#55, ADR-0004 follow-up):** viewport tiles plus one overscan tile instead of all bands; RGB tile storage; release on idle and tray; a nesting-depth guard before sanitising; image and document budgets as above; public-IP pinning for remote fetch; event forwarding into Blitz for selection; CSS remote-reference detection to drive the "load remote content" affordance.

### 2.6 MCP agent tools and permission model → #14, #27

- **Architecture.** The `mcp` subcommand is a thin stdio bridge built on rmcp. It lists tools itself, so the host connects even while the app is closed. It forwards each call over a per-user local endpoint: a Unix socket in a private runtime dir, or a named pipe on Windows. Each side verifies the peer's user identity. The endpoint exists only while "agent access" is on. **There is one engine and one DB writer; the running app decides everything.** The protocol is one JSON line each way with size caps and a version field.
- **Tools.** Read: list accounts, folders and labels; list and search messages; read a message or conversation; search contacts; list events. Write, each behind its own switch: create and update draft, mark, move, label. Send is "ask to send".
- **Scope.** The user picks accounts and, per account, folders. Spam and Trash are excluded by default (junk is where injection hides). **A message is visible only if every folder or label it is in is visible**, so a Gmail All Mail copy can't leak a hidden label. Encrypted messages are withheld; secrets never go out. Tool descriptions never include account or folder names, since those could carry injected text.
- **Limits.** 120 calls per minute across all agents; 100 changed messages per minute and per call. Content caps are 20k characters per message and 40k per conversation. Moves only between an account's own folders, never into shared ones, and nothing is ever hard-deleted.
- **Drafts.** An agent can edit only drafts it created, and only until the user touches them.
- **Send.** "Ask to send" opens the draft in its own window, labelled with the agent's name; only the human sends it. Only one review window is open at a time, so an agent can't flood the screen.
- **Untrusted content:** randomised markers, plus single-line fields with control characters and newlines folded so they can't imitate app lines. MCP annotations (destructive or idempotent) are set per tool.
- **Activity log:** no message content; changes can be undone from it for a week.
- **Hidden-text stripping** for AI: text hidden by inline styles (display none, zero or tiny font sizes, off-screen offsets) is removed before a model sees it.
- Setup snippets and deep links are provided for common MCP hosts.

**Adopt:** #14: the bridge-to-running-app design (or document why ours differs), folder-scope "all memberships must be visible", Spam/Trash off by default, rate and size caps, single-line sanitising, tool annotations, and hidden-text stripping before content reaches the agent. #27: a single review window with the agent's name; undo from the activity log; agent-owned drafts.

### 2.7 Memory and performance (their ~20 MiB private) → #28

- **Measure private memory (RssAnon) and PSS, not RSS.** Most of their ~105 MiB RSS is clean, file-backed code. Their method is published (`docs/performance.md`): a generated Maildir served by Dovecot, Xvfb at a fixed size, a 60 s idle sample, two runs, all child processes summed. They also note that font count changes the result.
- **Return memory at idle boundaries, not on a timer.** malloc_trim after a sync goes quiet (10 s), after UI input and painting stop for a few seconds, when leaving a product view and when going to the tray. Release the SQLite page cache at the same points. On Windows the working set is emptied in the tray.
- **Memory-pressure listener:** the XDG MemoryMonitor portal on Linux and libdispatch on macOS. It drops caches and overscan, then purges the allocator. Repeated signals are merged.
- A small runtime (2 workers); the tray's D-Bus no longer spins up a runtime per core (that halved the thread count).
- Bounded SQLite page caches (the reader smaller than the writer), temp_store set to file, and mmap considered as file-backed but still counted in RSS.
- Presentation state needed for the first frame is read with a zero-wait read-only query before the window shows.
- A UI list loader keeps one in-flight read plus one replaceable pending request, which coalesces bursts.
- The spell checker indexes Hunspell dictionaries to an on-disk cache in a short-lived child process and reads from that file, so no dictionary is resident.

**Adopt (#28):** a private/PSS/RSS triple in `scripts/rss.sh`; their benchmark protocol shape with our own corpus; idle-boundary trimming plus SQLCipher cache release; the pressure listener; a Tokio worker cap.

### 2.8 Compose → #20, #56

- Reply quoting strips the signature (lines after `-- `), adds one `>` per level, and outputs format=flowed (RFC 3676) at 72 columns with a minimum width for deep quotes. There is an option to reply below the quote. Replies to plain-text mail start as plain text.
- The quote is a read-only block below the editor, not editable text.
- Text goes out as 8-bit, or every non-ASCII part is converted to base64 for servers without 8BITMIME. Headers that would need SMTPUTF8, and embedded message/rfc822 parts, are refused.
- **Attachment reminder:** keyword and filename detection (per language, English always on) only in text the user wrote, excluding quotes, signature and links. It offers "Attach files…" or "Send anyway". There is also a no-subject prompt.
- **Paste with formatting** works like "merge formatting": semantic marks are kept (bold, links, lists, headings, colours) and the source font, size, default colour and page backgrounds are dropped. Ctrl+Shift+V pastes plain text.
- A "shrink photos" toggle for JPEGs over 1600 px strips EXIF/GPS and fixes orientation. The total size budget is 25 MB.
- Forward as attachment, templates with placeholders, and a check for unfilled placeholders before sending.

**Adopt:** #20 — signature-stripping quote, flowed output, attachment reminder, no-subject prompt, 8BITMIME fallback. #56 — merge-formatting paste and shrink photos.

### 2.9 Notifications and tray → #22

- A **durable notification outbox** in the DB: core decides, the app displays. The default scope is "Important" (no newsletters or automated mail).
- No notification for mail landing in the list being viewed.
- One per message, or one summary per account when more than 3 arrive.
- A sound only for mail from people, once per burst, using the system sound and Do Not Disturb.
- Actions: open, mark read, archive (Trash if there is no archive).
- **Notifications are withdrawn** when the mail is read, moved, snoozed or deleted anywhere.
- Rules run before notifying; a body rule holds the notification until the body arrives.
- The unread badge counts the same scope; it appears on the dock or taskbar and the tray icon.
- Minimise to tray on close.

### 2.10 Account autodiscovery → #26

They follow the IETF mailmaint autoconfig draft order:
- The provider's own config over HTTPS, then HTTP.
- Thunderbird's ISPDB.
- MX lookup, then the provider of the MX host.
- Lookups run in parallel, and a lower-ranked result is used only once every higher-ranked one has failed.
- Only the domain is sent, never the full address. The DNS step is skipped behind a proxy.
- **Results from HTTP or DNS are marked untrusted** and need a "I checked these servers" tick before connecting.
- Other accounts on the same domain prefill the form without a lookup. Prefill happens only while the form is untouched.
- An account can be receive-only. SMTP can have a separate username and password. The sign-in method can be forced (PLAIN, LOGIN, USER/PASS, none). Over plaintext, a password is sent only by a mechanism the server advertised.

### 2.11 OpenPGP → #52

They drive installed **GnuPG 2.x**, with keys and passphrases in gpg-agent and pinentry. Desktop only; no S/MIME. Settings per account:
- Signing key fingerprint (full 40 or 64 hex digits only)
- Sign by default
- Require encryption
- An explicit map of verified email to fingerprint

**Required encryption blocks delivery** if a recipient key is missing, expired or revoked, or lacks a matching UID. Policy is captured at queue time and enforced right before upload, so changing a setting can't downgrade a queued message. **Encrypted drafts stay local until sent.** Signatures with weak hashes (per RFC 9580) are treated as absent, not as a failure. Unverifiable signatures carry a reason (missing key, unsupported algorithm, weak hash). Encrypted mail is hidden from agents and AI.

## 3. What not to copy, and where we can do better

**Don't:**
- **Unencrypted store and no raw source.** We need SQLCipher (ADR-0003) and the raw message, for PGP re-verification, "view source" and reprocessing.
- **No CONDSTORE/QRESYNC.** Their fallback is good engineering, but on modern servers a full sweep every 5th cycle and a 1,000-UID flag window are slower and blind to older flag changes. Use QRESYNC first.
- **GnuPG dependency.** Subprocess plumbing, no mobile, user-visible pinentry. We have rPGP natively.
- **A monolithic core plus orchestration in UI controllers,** and a ~21k-line façade file. Keep our crate split.
- **Scope sprawl** (calendar, files, JMAP, Graph, Gmail API, AI, paid device sync, translation) before the mail core is finished.
- **Vendored, patched forks** of Blitz, Vello and Slint internals. We decided on crates.io Blitz (ADR-0004); upstream fixes instead.
- **Per-device-only rules plus pushing rules into Gmail and Outlook filters.** Too complex for M2. Start with Sieve or local rules.
- **Polling-only Inbox IDLE.** Other folders wait up to a full cycle. With QRESYNC we can afford NOTIFY or multi-folder checks.

**Where rust-mail can be better:**
- **Encryption at rest** for bodies, keys and the FTS index, with the key in the keyring.
- **Native PGP** (rPGP): WKD lookup, Autocrypt (M2), encrypted drafts synced as PGP-encrypted to the server instead of local-only, and mobile-ready.
- **A first-class QRESYNC/VANISHED path** with the fallback as backup.
- **MCP as a differentiator:** in-app approval plus the activity log already planned, and we can expose decrypted content per explicit grant (they simply withhold it).
- **Accessibility:** forward events into Blitz's DOM and bridge its AccessKit tree rather than pixels only.
- **Their published memory figure is the bar to beat.** Our spike's RSS (~240 MB with a newsletter) is far from their ~20 MiB private / ~105 MiB PSS. Measure the same metric before claiming anything, and expect GPUI's GPU surfaces to cost more than Slint's CPU renderer.

## 4. Top-15 improvements to file (ranked, function first)

1. **Pacing and backoff module for IMAP/POP3/SMTP** (extends #8). Acceptance: classified waits (network, server-asked, named, auth-refused, too-many-connections) with jitter; a manual check respects named waits; auth retries back off from 5 min to 5 h; fixture tests for each class.
2. **SMTP point-of-no-return and the uncertain send state** (extends #21). Acceptance: a crash or lost reply after end-of-data leaves the send "may have gone out" with no auto-retry; an abort before end-of-data delivers nothing; both cases tested with a fake SMTP server.
3. **Live/history split with notification baseline** (extends #8). Acceptance: initial sync of 10k messages leaves IDLE latency for new mail under 5 s; mail present before first sync never notifies.
4. **Non-QRESYNC fallback reconciliation** (extends #8). Acceptance: STATUS-gated opens, a periodic full sweep, a 1,000-UID flag window, deletion diff and re-import of restored UIDs, with pending local intent winning; runs against a server without CONDSTORE.
5. **BODYSTRUCTURE-planned partial body fetch with batch bisection** (extends #8/#24). Acceptance: one malformed message never blocks its batch; tiered retry; opening a message bypasses the tiers; global byte budget enforced.
6. **POP3 durability invariants** (extends #77). Acceptance: QUIT only after originals are durable; (UIDL, size) identity; the removal policy matrix; session budgets; LOGIN-DELAY/IN-USE handled; a parser fuzz target.
7. **Optimistic queue with gesture undo** (extends #21). Acceptance: mutation and enqueue in one transaction; atomic claim; Ctrl+Z undoes a multi-message gesture as a whole, including after it reached the server; failed actions roll back only if they are the newest intent.
8. **Undo send and send later on that queue** (extends #23/#21). Acceptance: a 5–30 s window; quitting during the window sends immediately; a Scheduled folder; trashing a scheduled message cancels it after confirmation; overdue sends go at launch.
9. **Tiled Blitz painting** (extends #55, ADR-0004). Acceptance: only viewport ±1 tile is painted; RGB storage; tiles freed on tray or idle; a long newsletter's reader memory stays under 16 MiB at scale 2.
10. **HTML hardening before render** (extends #55/#7). Acceptance: a nesting-depth guard rejects deep-nesting bombs in under 100 ms; image and document byte, pixel and request caps; remote fetch pinned to public IPs through the proxy.
11. **Idle-boundary memory release plus pressure listener** (extends #28). Acceptance: trim after sync quiet, UI idle and tray; SQLCipher cache release; XDG MemoryMonitor handled; `rss.sh` reports private, PSS and RSS.
12. **MCP scope and safety rules** (extends #14/#27). Acceptance: a message is visible only if all its folders are allowed; Spam/Trash off by default; per-minute call and change caps; hidden-text stripping; single-line field sanitising; agent-owned drafts; one review window at a time.
13. **Search operators, any-term fallback and server search** (new). Acceptance: the Gmail-style grammar parses with OR/parentheses/negation; zero all-term hits fall back to any-term; "Search on server" pages 25 per account with widening semantics.
14. **Notification outbox and withdrawal** (extends #22). Acceptance: durable outbox; no notification for the visible list; a summary when more than 3 arrive; notifications withdrawn on read/move/delete from any device; sound only for mail from people.
15. **Autoconfig per the mailmaint draft with a trust gate** (extends #26). Acceptance: HTTPS config, then ISPDB, then MX-provider, in parallel with rank ordering; HTTP and DNS results need explicit user confirmation; only the domain leaves the device.

Close runners-up: an attachment reminder plus no-subject prompt (#20), compose quoting with format=flowed (#20), a reprocess-bodies background job on parser change (#8), and folder role overrides (#54/#26).
