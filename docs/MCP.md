# Using rust-mail from an agent (MCP)

`rust-mail mcp` serves the built-in MCP server (ADR-0006, SPEC 3.7) over stdio. It opens the
same encrypted store as the app (`$XDG_DATA_HOME/rust-mail/mail.db`, default
`~/.local/share/rust-mail/mail.db`) with the key from the OS keyring, and exits when the client
closes stdin. Start the app and add an account first: the server refuses to create a store.

Tools: `list_mailboxes`, `search`, `read_message`, `read_thread`, `create_draft`. Everything that
came from an email is fenced in `<untrusted-email-content id="...">` tags. A message whose body
is not downloaded yet is fetched on demand (up to 5 MiB; a message over that, gone from the server, or whose mailbox was rebuilt comes back
with an empty body and a `body_skipped` reason). A refused sign-in is remembered until the server
exits, so a stale password is tried once. `create_draft` signs in with the
account's password from the keyring and saves to the Drafts mailbox; nothing is ever sent.

Encrypted (OpenPGP) messages are shown as a placeholder. To let agents read an account's, set the
store setting `mcp_decrypt_accounts` to a comma-separated list of account ids (default: unset, off). The server also needs the OpenPGP secret keys in the store's `secret_keys`
table; the app does not write the setting or the keys yet.

## Claude Code

```sh
claude mcp add rust-mail -- rust-mail mcp
```

## Claude Desktop

In `claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "rust-mail": { "command": "rust-mail", "args": ["mcp"] }
  }
}
```

Use the full path to the binary as `command` when `rust-mail` is not on `PATH`.
