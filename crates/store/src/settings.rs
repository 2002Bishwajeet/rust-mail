use rusqlite::{OptionalExtension, params};

use crate::{Result, Store};

impl Store {
    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Keeps an OpenPGP secret key, replacing one with the same fingerprint.
    pub fn save_secret_key(&mut self, fingerprint: &str, key: &[u8]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO secret_keys (fingerprint, key) VALUES (?1, ?2)
             ON CONFLICT (fingerprint) DO UPDATE SET key = excluded.key",
            params![fingerprint, key],
        )?;
        Ok(())
    }

    pub fn secret_keys(&self) -> Result<Vec<Vec<u8>>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key FROM secret_keys ORDER BY fingerprint")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
