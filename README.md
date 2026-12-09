# rust-mail (working name)

A desktop email client written entirely in Rust: GPUI for the UI, IMAP/SMTP, OpenPGP, an encrypted local store with instant search, and a built-in MCP server so agents can use your mail with your permission. Goal: the lowest memory footprint of any desktop mail client, and a better experience than Thunderbird.

Status: pre-alpha. See `docs/SPEC.md` and `docs/adr/`.

```sh
scripts/gate.sh        # fmt, clippy, tests, licences, diff guard
```
