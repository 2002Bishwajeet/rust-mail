# ADR-0006: Built-in MCP server for agents

Status: accepted (2026-12-10)

## Decision
A `mcp` crate uses `rmcp` (the official Rust MCP SDK) to serve the engine over stdio (`rust-mail mcp`), optionally streamable HTTP on localhost. It reads the same local store as the app (search is local FTS5, so it is fast and works offline).

- Tools: `list_mailboxes`, `search`, `read_message`, `read_thread`, `create_draft`. `send` is off unless enabled, and even then a send becomes a draft awaiting approval in the app.
- No delete/move tools in the MVP.
- Content that came from an email is wrapped in `<untrusted-email-content id="…">` tags with a random id per result.
- Decrypted PGP content is returned only for accounts/folders the user allowed.
- Every call is appended to an agent activity log shown in the app.

## Why
The client is designed for humans and agents. The harness also uses MCP calls to test the engine end to end.
