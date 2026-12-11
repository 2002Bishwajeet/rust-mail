use std::time::{Duration, SystemTime, UNIX_EPOCH};

use engine::{AccountId, Action, MailboxId, Messages, Queued, SavedDraft, StoreMode, Uid, UidValidity};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::messages::{
    flag_bits, flags_from, flags_of, move_copies, non_zero, remove_copies, remove_orphan, set_flags,
    unix_seconds,
};
use crate::{Error, Result, Store};

/// A draft save the server refused, kept so the draft isn't lost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedDraft {
    pub draft: u64,
    pub message: Vec<u8>,
    /// Why the server refused it.
    pub error: String,
}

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
        let mut moved = None;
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
                moved = Some(messages_at(&tx, from, &messages.uids)?);
                move_copies(&tx, from, to, &messages.uids)?;
            }
            Action::Delete { messages } => {
                let mailbox = current_mailbox(&tx, account, messages)?;
                remove_copies(&tx, mailbox, &messages.uids)?;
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
        insert(&tx, account, action, moved)?;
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

    /// The oldest action queued for `account`, leaving out the draft saves kept as failed
    /// ([`Store::failed_drafts`]). A draft save replaces every version of the draft known to be
    /// on the server.
    pub fn next_action(&self, account: AccountId) -> Result<Option<Queued>> {
        let next = self
            .conn
            .query_row(
                &format!(
                    "SELECT {ACTION_COLUMNS}, o.deferrals, o.retry_at FROM outbox o
                     WHERE o.account_id = ?1 AND o.failed IS NULL ORDER BY o.id LIMIT 1"
                ),
                [account.0],
                |row| {
                    let retry_at: Option<u64> = row.get(12)?;
                    Ok(Queued {
                        id: row.get(0)?,
                        action: queued(row)?,
                        deferrals: row.get(11)?,
                        retry_at: retry_at.map(|secs| UNIX_EPOCH + Duration::from_secs(secs)),
                    })
                },
            )
            .optional()?;
        let Some(mut next) = next else {
            return Ok(None);
        };
        if let Action::AppendDraft { draft, replaces, .. } = &mut next.action {
            *replaces = draft_versions(&self.conn, account, *draft)?;
        }
        Ok(Some(next))
    }

    pub fn dequeue(&mut self, id: u64) -> Result<()> {
        self.conn.execute("DELETE FROM outbox WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Records that the server turned `id` away for now `deferrals` times, and holds it back
    /// until `retry_at`.
    pub fn defer(&mut self, id: u64, deferrals: u32, retry_at: SystemTime) -> Result<()> {
        self.conn.execute(
            "UPDATE outbox SET deferrals = ?2, retry_at = ?3 WHERE id = ?1",
            params![id, deferrals, unix_seconds(retry_at)],
        )?;
        Ok(())
    }

    /// Takes `id`, which the server refused for `error`, off the queue. A draft save stays, kept
    /// with its message for [`Store::failed_drafts`]. A move's messages go back from its target
    /// to their UIDs in the mailbox they left, unless it was renumbered or holds such a UID
    /// again; then their copies in the target are dropped, and the mailbox's sync fetches them.
    pub fn give_up(&mut self, id: u64, error: &str) -> Result<()> {
        let tx = self.write()?;
        let kept = tx.execute(
            "UPDATE outbox SET failed = ?2 WHERE id = ?1 AND action = 'draft'",
            params![id, error],
        )?;
        if kept == 0 {
            let move_of = tx
                .query_row(
                    "DELETE FROM outbox WHERE id = ?1
                     RETURNING account_id, mailbox, uid_validity, target, moved",
                    [id],
                    |row| {
                        Ok((
                            AccountId(row.get(0)?),
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<u32>>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((account, Some(from), Some(uid_validity), Some(to), Some(moved))) = move_of {
                put_back(&tx, account, (&from, uid_validity), &to, &moved)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The draft saves of `account` the server refused, oldest first, each with its message.
    /// Queuing the draft again replaces its failed save, and [`Store::cancel_draft`] drops it.
    pub fn failed_drafts(&self, account: AccountId) -> Result<Vec<FailedDraft>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT draft, message, failed FROM outbox
             WHERE account_id = ?1 AND failed IS NOT NULL ORDER BY id",
        )?;
        let failed = stmt.query_map([account.0], |row| {
            Ok(FailedDraft {
                draft: row.get(0)?,
                message: row.get(1)?,
                error: row.get(2)?,
            })
        })?;
        Ok(failed.collect::<rusqlite::Result<_>>()?)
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
                          COALESCE((SELECT MAX(draft) FROM draft_cancelled), 0),
                          COALESCE((SELECT MAX(id) FROM drafts), 0))",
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

/// The stored message at each of `uids` in `mailbox`, as the `moved` column holds them.
fn messages_at(tx: &Transaction, mailbox: MailboxId, uids: &[Uid]) -> Result<String> {
    let mut at =
        tx.prepare_cached("SELECT message_id FROM mailbox_messages WHERE mailbox_id = ?1 AND uid = ?2")?;
    let mut pairs = Vec::new();
    for uid in uids {
        let message: Option<u64> = at
            .query_row(params![mailbox.0, uid.get()], |row| row.get(0))
            .optional()?;
        pairs.extend(message.map(|message| format!("{}:{message}", uid.get())));
    }
    Ok(pairs.join(" "))
}

/// Puts the messages of a refused move, `moved` as [`messages_at`] wrote it, back from `to`
/// into `from`, a mailbox name and the UIDVALIDITY the move was made under.
fn put_back(tx: &Transaction, account: AccountId, from: (&str, u32), to: &str, moved: &str) -> Result<()> {
    let id_of = |name: &str| {
        tx.query_row(
            "SELECT id, uid_validity FROM mailboxes WHERE account_id = ?1 AND name = ?2",
            params![account.0, name],
            |row| Ok((row.get::<_, u64>(0)?, row.get::<_, Option<u32>>(1)?)),
        )
        .optional()
    };
    let Some((to, _)) = id_of(to)? else {
        return Ok(());
    };
    let from = id_of(from.0)?.filter(|(_, validity)| *validity == Some(from.1));
    let mut back = tx.prepare_cached(
        "UPDATE OR IGNORE mailbox_messages SET mailbox_id = ?1, uid = ?2
         WHERE mailbox_id = ?3 AND uid IS NULL AND message_id = ?4",
    )?;
    let mut left = tx.prepare_cached(
        "DELETE FROM mailbox_messages WHERE mailbox_id = ?1 AND uid IS NULL AND message_id = ?2",
    )?;
    let pairs = moved.split_whitespace().filter_map(|pair| {
        let (uid, message) = pair.split_once(':')?;
        Some((uid.parse::<u32>().ok()?, message.parse::<u64>().ok()?))
    });
    for (uid, message) in pairs {
        if let Some((from, _)) = from {
            back.execute(params![from, uid, to, message])?;
        }
        if left.execute(params![to, message])? > 0 {
            remove_orphan(tx, message)?;
        }
    }
    Ok(())
}

fn insert(tx: &Transaction, account: AccountId, action: &Action, moved: Option<String>) -> Result<()> {
    let (kind, messages, mode, flags, target, draft, message) = match action {
        Action::Flag {
            messages,
            mode,
            flags,
        } => ("flag", Some(messages), Some(*mode), Some(flags), None, None, None),
        Action::Move { messages, to } => ("move", Some(messages), None, None, Some(to), None, None),
        Action::Delete { messages } => ("delete", Some(messages), None, None, None, None, None),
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
         target, draft, message, moved) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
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
            moved,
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
        _ => Err(unknown(1, &kind)),
    }
}

fn unknown(column: usize, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, Type::Text, format!("unknown {value:?}").into())
}
