# ADR-0003: Encrypted SQLite store with FTS5

Status: accepted (2026-12-10)

## Decision
`rusqlite` with `bundled-sqlcipher-vendored-openssl` (or `bundled-sqlcipher` if the system OpenSSL is acceptable), one database per profile, FTS5 for search. The database key is random, stored in the OS keyring (`keyring` crate); tests use a fixed test key. Message bodies are stored compressed and fetched lazily; attachments are not stored until opened. Schema migrations are numbered SQL files applied at open.

## Why
Offline reading and instant search need a local index; the store holds private keys and plaintext of decrypted mail, so it must be encrypted at rest. Overlook's MIT `schema.rs` is a reference.
