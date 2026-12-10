use std::time::{Duration, SystemTime, UNIX_EPOCH};

use engine::{
    AccountId, Download, Flags, Listed, MailboxId, MailboxRole, MessageSummary, Pop3Store, SavedDraft, Uid,
    UidValidity,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::messages::{add_messages, non_zero, remove_copies, role_name, set_body};
use crate::outbox::{add_draft_versions, draft_versions};
use crate::{Error, Result, Store};

/// The mailboxes of a POP3 account (SPEC §3.2a). None is on a server, so each numbers its own
/// messages, under this UIDVALIDITY.
const LOCAL_MAILBOXES: [(&str, MailboxRole); 5] = [
    ("INBOX", MailboxRole::Inbox),
    ("Sent", MailboxRole::Sent),
    ("Drafts", MailboxRole::Drafts),
    ("Archive", MailboxRole::Archive),
    ("Trash", MailboxRole::Trash),
];
const LOCAL_UID_VALIDITY: UidValidity = UidValidity::new(1).unwrap();

impl Store {
    /// The messages downloaded for the POP3 `account` that the server still listed at the last
    /// poll.
    pub fn downloads(&self, account: AccountId) -> Result<Vec<Download>> {
        let mut stmt = self
            .conn
            .prepare("SELECT uidl, size, downloaded_at FROM pop3_downloads WHERE account_id = ?1")?;
        let rows = stmt.query_map([account.0], |row| {
            Ok(Download {
                uidl: row.get(0)?,
                size: row.get(1)?,
                at: UNIX_EPOCH + Duration::from_secs(row.get(2)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Stores a message downloaded from the POP3 server of `account` in its local Inbox, and
    /// records it as downloaded, in one transaction that is on disk, not only in the OS cache,
    /// when this returns: the server may delete its copy next.
    pub fn save_download(&mut self, account: AccountId, listed: &Listed, raw: &[u8]) -> Result<()> {
        self.conn.pragma_update(None, "synchronous", "FULL")?;
        let saved = self.save_download_now(account, listed, raw);
        self.conn.pragma_update(None, "synchronous", "NORMAL")?;
        saved
    }

    fn save_download_now(&mut self, account: AccountId, listed: &Listed, raw: &[u8]) -> Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let tx = self.write()?;
        let inbox = mailbox_with_role(&tx, account, MailboxRole::Inbox)?;
        append(&tx, inbox, raw, Flags::default())?;
        tx.execute(
            "INSERT OR REPLACE INTO pop3_downloads (account_id, uidl, size, downloaded_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![account.0, listed.uidl, listed.size, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Files `raw` in the local mailbox with `role` of `account` under its next UID. Only a POP3
    /// account has local mailboxes: the mailboxes of any other number their messages by the
    /// server's UIDs, so it is refused.
    pub fn append_local(
        &mut self,
        account: AccountId,
        role: MailboxRole,
        raw: &[u8],
        flags: Flags,
    ) -> Result<Uid> {
        let tx = self.write()?;
        if !is_local(&tx, account)? {
            return Err(Error::NoSuchMailbox(format!("local {role:?}")));
        }
        let mailbox = mailbox_with_role(&tx, account, role)?;
        let uid = append(&tx, mailbox, raw, flags)?;
        tx.commit()?;
        Ok(uid)
    }

    /// Drops the download records of `uidls`.
    pub fn forget_downloads(&mut self, account: AccountId, uidls: &[String]) -> Result<()> {
        let tx = self.write()?;
        let mut forget = tx.prepare("DELETE FROM pop3_downloads WHERE account_id = ?1 AND uidl = ?2")?;
        for uidl in uidls {
            forget.execute(params![account.0, uidl])?;
        }
        drop(forget);
        tx.commit()?;
        Ok(())
    }
}

impl Pop3Store for Store {
    fn downloads(&self, account: AccountId) -> engine::Result<Vec<Download>> {
        Ok(Store::downloads(self, account)?)
    }

    fn save_download(&mut self, account: AccountId, listed: &Listed, raw: &[u8]) -> engine::Result<()> {
        Ok(Store::save_download(self, account, listed, raw)?)
    }

    fn forget_downloads(&mut self, account: AccountId, uidls: &[String]) -> engine::Result<()> {
        Ok(Store::forget_downloads(self, account, uidls)?)
    }

    fn file_sent(&mut self, account: AccountId, message: &[u8]) -> engine::Result<()> {
        let seen = Flags {
            seen: true,
            ..Flags::default()
        };
        self.append_local(account, MailboxRole::Sent, message, seen)?;
        Ok(())
    }
}

pub(crate) fn create_local_mailboxes(tx: &Transaction, account: AccountId) -> Result<()> {
    let mut create = tx.prepare(
        "INSERT INTO mailboxes (account_id, name, role, uid_validity, uid_next, message_count)
         VALUES (?1, ?2, ?3, ?4, 1, 0) ON CONFLICT (account_id, name) DO NOTHING",
    )?;
    for (name, role) in LOCAL_MAILBOXES {
        create.execute(params![
            account.0,
            name,
            role_name(role),
            LOCAL_UID_VALIDITY.get()
        ])?;
    }
    Ok(())
}

/// Whether every mailbox of `account` is local, as a POP3 account's are.
pub(crate) fn is_local(conn: &Connection, account: AccountId) -> Result<bool> {
    let local = conn
        .query_row(
            "SELECT protocol = 'pop3' FROM accounts WHERE id = ?1",
            [account.0],
            |row| row.get(0),
        )
        .optional()?;
    Ok(local.unwrap_or(false))
}

/// Moves copies between local mailboxes, each to the next UID of `to`.
pub(crate) fn move_local(tx: &Transaction, from: MailboxId, to: MailboxId, uids: &[Uid]) -> Result<()> {
    for &uid in uids {
        let new = next_uid(tx, to)?;
        tx.prepare_cached(
            "UPDATE mailbox_messages SET mailbox_id = ?2, uid = ?4 WHERE mailbox_id = ?1 AND uid = ?3",
        )?
        .execute(params![from.0, to.0, uid.get(), new.get()])?;
    }
    Ok(())
}

/// Saves a version of `draft` in the local Drafts mailbox in place of its earlier versions there
/// and those in `replaces`.
pub(crate) fn save_draft_local(
    tx: &Transaction,
    account: AccountId,
    draft: u64,
    message: &[u8],
    replaces: &[SavedDraft],
) -> Result<()> {
    let drafts = mailbox_with_role(tx, account, MailboxRole::Drafts)?;
    let earlier: Vec<Uid> = draft_versions(tx, account, draft)?
        .iter()
        .chain(replaces)
        .filter(|v| v.uid_validity == LOCAL_UID_VALIDITY)
        .map(|v| v.uid)
        .collect();
    remove_copies(tx, drafts, &earlier)?;
    tx.execute(
        "DELETE FROM draft_versions WHERE account_id = ?1 AND draft = ?2",
        params![account.0, draft],
    )?;
    let flags = Flags {
        seen: true,
        draft: true,
        ..Flags::default()
    };
    let uid = append(tx, drafts, message, flags)?;
    let saved = SavedDraft {
        uid_validity: LOCAL_UID_VALIDITY,
        uid,
    };
    add_draft_versions(tx, account, draft, &[saved])
}

/// Adds the raw message to the local `mailbox` under its next UID, with its body and search
/// entry.
fn append(tx: &Transaction, mailbox: MailboxId, raw: &[u8], flags: Flags) -> Result<Uid> {
    let uid = next_uid(tx, mailbox)?;
    let parsed = mail_mime::parse(raw);
    let text = parsed.plain_text();
    let summary = MessageSummary {
        uid,
        flags,
        envelope: parsed.envelope,
        modseq: None,
    };
    for id in add_messages(tx, mailbox, &[summary])? {
        set_body(tx, id, raw, &text)?;
    }
    Ok(uid)
}

fn next_uid(tx: &Transaction, mailbox: MailboxId) -> Result<Uid> {
    Ok(tx
        .prepare_cached("UPDATE mailboxes SET uid_next = uid_next + 1 WHERE id = ?1 RETURNING uid_next - 1")?
        .query_row([mailbox.0], |row| non_zero(Uid::new(row.get(0)?)))?)
}

fn mailbox_with_role(conn: &Connection, account: AccountId, role: MailboxRole) -> Result<MailboxId> {
    conn.query_row(
        "SELECT id FROM mailboxes WHERE account_id = ?1 AND role = ?2",
        params![account.0, role_name(role)],
        |row| Ok(MailboxId(row.get(0)?)),
    )
    .optional()?
    .ok_or_else(|| Error::NoSuchMailbox(format!("{role:?}")))
}
