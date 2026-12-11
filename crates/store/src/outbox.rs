use std::time::{SystemTime, UNIX_EPOCH};

use engine::{AccountId, Action, MailboxId, MailboxRole, Messages, SavedDraft, StoreMode, Uid, UidValidity};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::messages::{
    flag_bits, flags_from, flags_of, move_copies, non_zero, parse_role, remove_copies, remove_orphan,
    role_name, set_flags,
};
use crate::{Error, Result, Store};

const MODES: [(StoreMode, &str); 3] = [
    (StoreMode::Add, "add"),
    (StoreMode::Remove, "remove"),
    (StoreMode::Replace, "replace"),
];

const ACTION_COLUMNS: &str = "o.id, o.action, o.mailbox, o.uid_validity, o.uids, o.mode, o.flags, o.keywords, o.target, o.draft, o.message";

impl Store {
    /// Applies `action` to the stored messages and queues it for the server, in one transaction,
    /// so the local change and the promise to make it on the server can't part. A draft save
    /// takes the place of a save of the same draft still queued.
    pub fn queue(&mut self, account: AccountId, action: &Action) -> Result<()> {
        let tx = self.write()?;
        let mut filed_under = None;
        match action {
            Action::Flag {
                messages,
                mode,
                flags,
            } => {
                let mailbox = current_mailbox(&tx, account, messages)?;
                for &uid in &messages.uids {
                    if let Some(mut stored) = flags_of(&tx, mailbox, uid)?
                        && stored.apply(*mode, flags)
                    {
                        set_flags(&tx, mailbox, uid, &stored, None)?;
                    }
                }
            }
            Action::Move { messages, to } => {
                let from = current_mailbox(&tx, account, messages)?;
                let to = mailbox_id(&tx, account, to)?;
                move_copies(&tx, from, to, &messages.uids)?;
            }
            Action::Delete { messages } => {
                let mailbox = current_mailbox(&tx, account, messages)?;
                remove_copies(&tx, mailbox, &messages.uids)?;
            }
            Action::Trash { messages } => {
                filed_under = file_locally(&tx, account, messages, MailboxRole::Trash)?;
            }
            Action::Archive { messages } => {
                filed_under = file_locally(&tx, account, messages, MailboxRole::Archive)?;
            }
            Action::AppendDraft { draft, replaces, .. } => {
                tx.execute(
                    "DELETE FROM outbox WHERE account_id = ?1 AND action = 'draft' AND draft = ?2",
                    params![account.0, draft],
                )?;
                tx.execute(
                    "DELETE FROM draft_cancelled WHERE account_id = ?1 AND draft = ?2",
                    params![account.0, draft],
                )?;
                add_draft_versions(&tx, account, *draft, replaces)?;
            }
        }
        insert(&tx, account, action, filed_under.as_deref())?;
        tx.commit()?;
        Ok(())
    }

    /// Drops the draft saves queued for `draft`, e.g. once it has been sent, and returns the
    /// versions of it known to be on the server, which the caller should delete from Drafts.
    /// They stay recorded until [`Store::forget_draft`], so a delete that fails can be retried.
    pub fn cancel_draft(&mut self, account: AccountId, draft: u64) -> Result<Vec<SavedDraft>> {
        let tx = self.write()?;
        tx.execute(
            "DELETE FROM outbox WHERE account_id = ?1 AND action = 'draft' AND draft = ?2",
            params![account.0, draft],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO draft_cancelled (account_id, draft) VALUES (?1, ?2)",
            params![account.0, draft],
        )?;
        let versions = draft_versions(&tx, account, draft)?;
        tx.commit()?;
        Ok(versions)
    }

    /// Forgets the versions of `draft`, once they are deleted from Drafts.
    pub fn forget_draft(&mut self, account: AccountId, draft: u64) -> Result<()> {
        let tx = self.write()?;
        tx.execute(
            "DELETE FROM draft_versions WHERE account_id = ?1 AND draft = ?2",
            params![account.0, draft],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// A draft id above every one this store still tracks, never handed out before by this
    /// handle. Use it for [`Action::AppendDraft`] ids instead of numbering from 1 on each run, so
    /// a draft never takes over the saves or Drafts copies an earlier run left. Only the app's
    /// one handle should allocate.
    pub fn next_draft_id(&mut self) -> u64 {
        let id = self.next_draft;
        self.next_draft += 1;
        id
    }

    /// The oldest action queued for `account`, with its queue id. A draft save replaces every
    /// version of the draft known to be on the server.
    pub fn next_action(&self, account: AccountId) -> Result<Option<(u64, Action)>> {
        let next = self
            .conn
            .query_row(
                &format!(
                    "SELECT {ACTION_COLUMNS} FROM outbox o WHERE o.account_id = ?1 ORDER BY o.id LIMIT 1"
                ),
                [account.0],
                |row| Ok((row.get(0)?, queued(row)?)),
            )
            .optional()?;
        let Some((id, mut action)) = next else {
            return Ok(None);
        };
        if let Action::AppendDraft { draft, replaces, .. } = &mut action {
            *replaces = draft_versions(&self.conn, account, *draft)?;
        }
        Ok(Some((id, action)))
    }

    pub fn dequeue(&mut self, id: u64) -> Result<()> {
        self.conn.execute("DELETE FROM outbox WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Dequeues `id`, a save of `draft` that left `versions` in the Drafts mailbox, and records
    /// them as the versions the next save of `draft` replaces. When the draft was cancelled
    /// meanwhile, `versions` come back for the caller to delete, then [`Store::forget_draft`].
    pub fn draft_saved(
        &mut self,
        account: AccountId,
        id: u64,
        draft: u64,
        versions: &[SavedDraft],
    ) -> Result<Vec<SavedDraft>> {
        let tx = self.write()?;
        tx.execute("DELETE FROM outbox WHERE id = ?1", [id])?;
        let cancelled = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM draft_cancelled WHERE account_id = ?1 AND draft = ?2)",
            params![account.0, draft],
            |row| row.get::<_, bool>(0),
        )?;
        tx.execute(
            "DELETE FROM draft_versions WHERE account_id = ?1 AND draft = ?2",
            params![account.0, draft],
        )?;
        add_draft_versions(&tx, account, draft, versions)?;
        tx.commit()?;
        Ok(if cancelled { versions.to_vec() } else { Vec::new() })
    }

    /// Drops the copies that queued moves put in `mailbox` ahead of the server, unless a move to
    /// it is still queued, along with any message then in no mailbox. Meant for when `mailbox` is
    /// in step with the server: its sync has then stored the copies the moves made. Notes the
    /// time as the mailbox's last sync ([`Store::synced_at`]).
    pub fn settle_moves(&mut self, mailbox: MailboxId) -> Result<()> {
        let tx = self.write()?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        tx.execute(
            "UPDATE mailboxes SET synced_at = ?2 WHERE id = ?1",
            params![mailbox.0, now],
        )?;
        let settled: Vec<u64> = tx
            .prepare(
                "DELETE FROM mailbox_messages WHERE mailbox_id = ?1 AND uid IS NULL
                 AND NOT EXISTS (SELECT 1 FROM outbox o JOIN mailboxes b
                     ON b.account_id = o.account_id AND b.name = o.target WHERE b.id = ?1)
                 RETURNING message_id",
            )?
            .query_map([mailbox.0], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for message in settled {
            remove_orphan(&tx, message)?;
        }
        tx.commit()?;
        Ok(())
    }
}

pub(crate) fn first_free_draft_id(conn: &Connection) -> Result<u64> {
    Ok(conn.query_row(
        "SELECT 1 + MAX(0, COALESCE((SELECT MAX(draft) FROM outbox WHERE action = 'draft'), 0),
                          COALESCE((SELECT MAX(draft) FROM draft_versions), 0),
                          COALESCE((SELECT MAX(draft) FROM draft_cancelled), 0))",
        [],
        |row| row.get(0),
    )?)
}

pub(crate) fn queued_on(conn: &Connection, mailbox: MailboxId) -> Result<Vec<Action>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {ACTION_COLUMNS} FROM outbox o JOIN mailboxes b ON b.account_id = o.account_id
         AND b.name = o.mailbox AND b.uid_validity = o.uid_validity WHERE b.id = ?1 ORDER BY o.id"
    ))?;
    let actions = stmt.query_map([mailbox.0], queued)?;
    Ok(actions.collect::<rusqlite::Result<_>>()?)
}

fn add_draft_versions(
    tx: &Transaction,
    account: AccountId,
    draft: u64,
    versions: &[SavedDraft],
) -> Result<()> {
    let mut add = tx.prepare_cached(
        "INSERT OR IGNORE INTO draft_versions (account_id, draft, uid_validity, uid) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for version in versions {
        add.execute(params![
            account.0,
            draft,
            version.uid_validity.get(),
            version.uid.get()
        ])?;
    }
    Ok(())
}

fn draft_versions(conn: &Connection, account: AccountId, draft: u64) -> Result<Vec<SavedDraft>> {
    let mut stmt = conn.prepare_cached(
        "SELECT uid_validity, uid FROM draft_versions WHERE account_id = ?1 AND draft = ?2
         ORDER BY uid_validity, uid",
    )?;
    let versions = stmt.query_map(params![account.0, draft], |row| {
        Ok(SavedDraft {
            uid_validity: non_zero(UidValidity::new(row.get(0)?))?,
            uid: non_zero(Uid::new(row.get(1)?))?,
        })
    })?;
    Ok(versions.collect::<rusqlite::Result<_>>()?)
}

/// The stored mailbox `messages` name, unless its UIDVALIDITY is no longer the one the UIDs
/// were taken under.
fn current_mailbox(tx: &Transaction, account: AccountId, messages: &Messages) -> Result<MailboxId> {
    let (id, validity): (u64, Option<u32>) = tx
        .query_row(
            "SELECT id, uid_validity FROM mailboxes WHERE account_id = ?1 AND name = ?2",
            params![account.0, messages.mailbox],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| Error::NoSuchMailbox(messages.mailbox.clone()))?;
    if validity != Some(messages.uid_validity.get()) {
        return Err(Error::StaleUidValidity(messages.mailbox.clone()));
    }
    Ok(MailboxId(id))
}

fn mailbox_id(tx: &Transaction, account: AccountId, name: &str) -> Result<MailboxId> {
    tx.query_row(
        "SELECT id FROM mailboxes WHERE account_id = ?1 AND name = ?2",
        params![account.0, name],
        |row| Ok(MailboxId(row.get(0)?)),
    )
    .optional()?
    .ok_or_else(|| Error::NoSuchMailbox(name.to_owned()))
}

/// Shows `messages` as the server will file them: moved to the mailbox with `role`, or gone when
/// they are deleted from Trash, or when there is no such mailbox here yet. Returns the mailbox
/// moved to.
fn file_locally(
    tx: &Transaction,
    account: AccountId,
    messages: &Messages,
    role: MailboxRole,
) -> Result<Option<String>> {
    let from = current_mailbox(tx, account, messages)?;
    let from_role: Option<String> =
        tx.query_row("SELECT role FROM mailboxes WHERE id = ?1", [from.0], |row| {
            row.get(0)
        })?;
    if from_role.as_deref().and_then(parse_role) == Some(role) {
        if role == MailboxRole::Trash {
            remove_copies(tx, from, &messages.uids)?;
        }
        return Ok(None);
    }
    let target: Option<(MailboxId, String)> = tx
        .query_row(
            "SELECT id, name FROM mailboxes WHERE account_id = ?1 AND role = ?2",
            params![account.0, role_name(role)],
            |row| Ok((MailboxId(row.get(0)?), row.get(1)?)),
        )
        .optional()?;
    match target {
        Some((to, name)) => {
            move_copies(tx, from, to, &messages.uids)?;
            Ok(Some(name))
        }
        None => {
            remove_copies(tx, from, &messages.uids)?;
            Ok(None)
        }
    }
}

fn insert(tx: &Transaction, account: AccountId, action: &Action, filed_under: Option<&str>) -> Result<()> {
    let (kind, messages, mode, flags, target, draft, message) = match action {
        Action::Flag {
            messages,
            mode,
            flags,
        } => ("flag", Some(messages), Some(*mode), Some(flags), None, None, None),
        Action::Move { messages, to } => ("move", Some(messages), None, None, Some(to.as_str()), None, None),
        Action::Delete { messages } => ("delete", Some(messages), None, None, None, None, None),
        Action::Trash { messages } => ("trash", Some(messages), None, None, filed_under, None, None),
        Action::Archive { messages } => ("archive", Some(messages), None, None, filed_under, None, None),
        Action::AppendDraft { draft, message, .. } => {
            ("draft", None, None, None, None, Some(draft), Some(message))
        }
    };
    let uids = messages.map(|m| {
        let uids: Vec<String> = m.uids.iter().map(|uid| uid.get().to_string()).collect();
        uids.join(" ")
    });
    tx.execute(
        "INSERT INTO outbox (account_id, action, mailbox, uid_validity, uids, mode, flags, keywords,
         target, draft, message) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            account.0,
            kind,
            messages.map(|m| &m.mailbox),
            messages.map(|m| m.uid_validity.get()),
            uids,
            mode.and_then(|mode| MODES.iter().find(|(m, _)| *m == mode).map(|(_, name)| *name)),
            flags.map(flag_bits),
            flags.map(|f| f.keywords.join(" ")),
            target,
            draft,
            message,
        ],
    )?;
    Ok(())
}

fn queued(row: &Row) -> rusqlite::Result<Action> {
    let kind: String = row.get(1)?;
    if kind == "draft" {
        return Ok(Action::AppendDraft {
            draft: row.get(9)?,
            message: row.get(10)?,
            replaces: Vec::new(),
        });
    }
    let uids: String = row.get(4)?;
    let messages = Messages {
        mailbox: row.get(2)?,
        uid_validity: non_zero(UidValidity::new(row.get(3)?))?,
        uids: uids
            .split_whitespace()
            .map(|n| non_zero(n.parse().ok().and_then(Uid::new)))
            .collect::<rusqlite::Result<_>>()?,
    };
    match kind.as_str() {
        "flag" => {
            let mode: String = row.get(5)?;
            Ok(Action::Flag {
                messages,
                mode: MODES
                    .iter()
                    .find(|(_, name)| *name == mode)
                    .map(|(m, _)| *m)
                    .ok_or_else(|| unknown(5, &mode))?,
                flags: flags_from(row.get(6)?, &row.get::<_, String>(7)?),
            })
        }
        "move" => Ok(Action::Move {
            messages,
            to: row.get(8)?,
        }),
        "delete" => Ok(Action::Delete { messages }),
        "trash" => Ok(Action::Trash { messages }),
        "archive" => Ok(Action::Archive { messages }),
        _ => Err(unknown(1, &kind)),
    }
}

fn unknown(column: usize, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, Type::Text, format!("unknown {value:?}").into())
}
