# Research notes (2026-12-10)

## Existing Rust mail clients
| Project | Licence | Use |
|---|---|---|
| [Aviary](https://github.com/Catvert/aviary) | Apache-2.0 | GPUI Kit mail/calendar client; Blitz HTML rendering via vello_cpu; `ksni`, `notify-rust`, `keyring` 4. Copy patterns and code with attribution. |
| [Overlook](https://github.com/last-refuge/overlook) | MIT | GPUI Linux client; core/provider/store/app crate split; rusqlite + FTS5 schema; HTML via sandboxed Chromium (rejected for us). |
| [Spool](https://github.com/wes/spool) | MIT | GPUI macOS client; async-imap + smol; rusqlite store. |
| [Nimbra](https://github.com/nimbra-mail/desktop) | MIT | GPUI + wry webview; SQLCipher build setup worth copying. |
| [himalaya](https://github.com/pimalaya/himalaya) | Apache-2.0 | CLI; reference for using `io-imap`/`io-smtp`. |
| [meli](https://github.com/meli/meli) | GPL-3.0 | Mature TUI. Read only, copy nothing. |
| [chatmail/core](https://github.com/chatmail/core) | MPL-2.0 | async-imap + SQLite sync engine patterns. |

All the GPUI clients are weeks old; copy patterns, don't fork.

## GPUI
- GPUI Kit 0.13.0 (Apache-2.0) pins `gpui-pre`; official `gpui` 0.3.0 is a separate crate. Pick one: GPUI Kit.
- Headless testing: `#[gpui::test]`/`TestAppContext`/`VisualTestContext`; `HeadlessAppContext` + `capture_screenshot`; GPUI Kit `TestWindowExt` and the stdin driver (`GPUI_KIT_DRIVER=stdin cargo run --features driver < script.txt`, commands `click label:…`, `type …`, `key …`, `find role:…`, `screenshot out.png`; exits 1 on failure; debug builds only).
- `xvfb-run -a -s '-screen 0 1280x800x24'` + Mesa lavapipe (`vulkan-swrast`) works without a GPU.
- Baseline RSS for a small GPUI app reported ~60–100 MB (unverified); measure ourselves.

## Risks
1. HTML email rendering without a webview (ADR-0004, spike RM-010).
2. GPUI churn — exact pins, engine kept UI-free.
3. `io-imap` maturity — behind our own trait, spike RM-003.
