# Third-party notices

Code adapted from other projects is listed here with its licence and source.

| Our file | Source | Licence |
|---|---|---|
| `crates/imap/src/lib.rs` (`Connection::drive`) | [io-imap](https://github.com/pimalaya/io-imap) 0.12.0, `ImapClientStd::run` and `examples/tokio_coroutine.rs` | MIT OR Apache-2.0 |
| `crates/render/src/lib.rs` (`render_page`, `paint_band`, `MAIL_CSS`) | [Aviary](https://github.com/Catvert/aviary) at 3e42bd6, Copyright 2026 Arno Dupont: `src/ui/blitz_body/paint.rs` (`paint_tiles`, `paint_tile_band`) and `theme.rs` (`MAIL_UA_CSS`), simplified to paint every band up front | Apache-2.0 |
| `crates/app/src/reader.rs` (the width probe, `render_image`) | Aviary at 3e42bd6: `src/ui/blitz_body/element.rs` (the `canvas` width probe) and `paint.rs` (`tile_image`) | Apache-2.0 |
| `crates/engine/src/sync.rs` (`update`) | [Overlook](https://github.com/last-refuge/overlook) at 638f2bf, Copyright (c) 2026 Last Refuge: `crates/overlook-provider/src/imap/mod.rs` (the unchanged-mailbox skip, QRESYNC `VANISHED` versus a UID diff, the UIDVALIDITY reset), rewritten on our `ImapSession` | MIT |
| `crates/engine/src/bodies.rs` (`plan`, `readable`, `without_mime_fields`) | Overlook at 638f2bf: `crates/overlook-provider/src/imap/structure.rs` (text parts of a message over 2 MiB fetched by section with their MIME headers and put back together for the MIME parser, the framing fields left out of the header, a boundary that can't be spoofed), rewritten on our `BodyPart` and keeping the multipart nesting | MIT |
| `crates/engine/src/sync.rs` (`watch_inbox`) | [Spool](https://github.com/wes/spool) at 4d74a01, Copyright (c) 2026 Wes Edling: `crates/net/src/idle.rs` (its own connection, re-IDLE every 25 minutes, doubling backoff, stop on a refused login) | MIT |
| `crates/store/src/outbox.rs`, `crates/engine/src/actions.rs` | Spool at 4d74a01: `crates/store/src/outbox.rs` and `crates/net/src/outbox.rs` (the local edit and the queued action in one transaction, server coordinates, replay in order) | MIT |
| `crates/app/src/desktop/linux.rs` (`Tray`, `show`) | Aviary at 3e42bd6: `src/tray.rs` (the ksni tray, its Open and Quit items) and `src/notify.rs` (the declared `default` action that makes a click open the message, a thread waiting per notification) | Apache-2.0 |
| `crates/app/src/recipients.rs` (`RecipientInput`) | Aviary at 3e42bd6: `src/ui/addresses.rs` (`RecipientInput`: chips before the input, an address finished at a comma, a semicolon, Enter or blur, a chip clicked back into the input, Backspace in the empty input editing the last chip, the suggestions moved through with Up and Down, taken with Enter and closed with Escape), on our contact store | Apache-2.0 |
| `crates/app/src/mail.rs` (`content_type`), `crates/app/src/compose.rs` (`format_size`) | Aviary at 3e42bd6: `src/ui/attachments.rs` (`inferred_mime`, `format_size`) | Apache-2.0 |
