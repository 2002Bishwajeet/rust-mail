CREATE TABLE settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;

-- OpenPGP transferable secret keys, kept without a passphrase because the database is encrypted.
CREATE TABLE secret_keys (
    fingerprint TEXT PRIMARY KEY,
    key         BLOB NOT NULL
) WITHOUT ROWID;
