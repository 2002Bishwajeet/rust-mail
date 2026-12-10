# Third-party notices

Code adapted from other projects is listed here with its licence and source.

| Our file | Source | Licence |
|---|---|---|
| `crates/imap/src/lib.rs` (`Connection::drive`) | [io-imap](https://github.com/pimalaya/io-imap) 0.12.0, `ImapClientStd::run` and `examples/tokio_coroutine.rs` | MIT OR Apache-2.0 |
| `crates/render/src/lib.rs` (`render_page`, `paint_band`, `MAIL_CSS`) | [Aviary](https://github.com/Catvert/aviary) at 3e42bd6, Copyright 2026 Arno Dupont: `src/ui/blitz_body/paint.rs` (`paint_tiles`, `paint_tile_band`) and `theme.rs` (`MAIL_UA_CSS`), simplified to paint every band up front | Apache-2.0 |
| `crates/app/src/reader.rs` (the width probe, `render_image`) | Aviary at 3e42bd6: `src/ui/blitz_body/element.rs` (the `canvas` width probe) and `paint.rs` (`tile_image`) | Apache-2.0 |
