use std::time::{Duration, SystemTime, UNIX_EPOCH};

use engine::{AccountId, Address, Mailbox, MailboxId, MessageId, ThreadId, Uid};
use rusqlite::params_from_iter;

use crate::messages::{FLAGGED, MAILBOX_COLUMNS, SEEN, decode_addresses, non_zero, stored_mailbox};
use crate::{Result, Store};

/// A thread as one mailbox lists it: its newest message there, and what its messages there are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRow {
    pub thread: ThreadId,
    pub mailbox: MailboxId,
    /// The newest message of the thread in the mailbox.
    pub message: MessageId,
    /// `None` while a queued move has yet to put the newest message in the mailbox on the server.
    pub uid: Option<Uid>,
    pub from: Vec<Address>,
    pub subject: Option<String>,
    pub date: Option<SystemTime>,
    /// Messages of the thread in the mailbox.
    pub count: usize,
    /// Whether any of them is unread.
    pub unread: bool,
    /// Whether any of them is flagged.
    pub flagged: bool,
}

impl Store {
    /// The threads with a message in `mailbox`, newest first by their newest message there;
    /// undated messages sort last.
    pub fn threads(&self, mailbox: MailboxId) -> Result<Vec<ThreadId>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.thread_id FROM mailbox_messages c JOIN messages m ON m.id = c.message_id
             WHERE c.mailbox_id = ?1 GROUP BY m.thread_id
             ORDER BY max(coalesce(m.date, -1)) DESC, max(m.id) DESC",
        )?;
        let rows = stmt.query_map([mailbox.0], |row| Ok(ThreadId(row.get(0)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The rows of `threads` in `mailbox`, in the order given. A thread with no message there is
    /// left out.
    pub fn thread_rows(&self, mailbox: MailboxId, threads: &[ThreadId]) -> Result<Vec<ThreadRow>> {
        if threads.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = vec!["?"; threads.len()].join(", ");
        // SQLite fills the bare columns of an aggregate query with exactly one max() from the row
        // that holds the max (https://sqlite.org/lang_select.html#bareagg): the newest message.
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT m.thread_id, m.id, c.uid, m.sender, m.subject, m.date, max(coalesce(m.date, -1)),
             count(*), sum(c.flags & {SEEN} = 0), sum(c.flags & {FLAGGED} != 0)
             FROM mailbox_messages c JOIN messages m ON m.id = c.message_id
             WHERE c.mailbox_id = ? AND m.thread_id IN ({placeholders}) GROUP BY m.thread_id"
        ))?;
        let arguments = std::iter::once(mailbox.0).chain(threads.iter().map(|thread| thread.0));
        let rows = stmt.query_map(params_from_iter(arguments), |row| {
            Ok(ThreadRow {
                thread: ThreadId(row.get(0)?),
                mailbox,
                message: MessageId(row.get(1)?),
                uid: row
                    .get::<_, Option<u32>>(2)?
                    .map(|uid| non_zero(Uid::new(uid)))
                    .transpose()?,
                from: decode_addresses(&row.get::<_, String>(3)?),
                subject: row.get(4)?,
                date: row
                    .get::<_, Option<u64>>(5)?
                    .map(|secs| UNIX_EPOCH + Duration::from_secs(secs)),
                count: row.get(7)?,
                unread: row.get::<_, usize>(8)? > 0,
                flagged: row.get::<_, usize>(9)? > 0,
            })
        })?;
        let mut found: Vec<ThreadRow> = rows.collect::<rusqlite::Result<_>>()?;
        found.sort_by_key(|row| threads.iter().position(|&thread| thread == row.thread));
        Ok(found)
    }

    /// The mailboxes of `account` by name, each with how many of its messages are unread.
    pub fn mailboxes_with_unread(&self, account: AccountId) -> Result<Vec<(MailboxId, Mailbox, usize)>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {MAILBOX_COLUMNS}, (SELECT count(*) FROM mailbox_messages c
                 WHERE c.mailbox_id = b.id AND c.flags & {SEEN} = 0)
             FROM mailboxes b WHERE b.account_id = ?1 ORDER BY b.name"
        ))?;
        let rows = stmt.query_map([account.0], |row| {
            let (id, mailbox) = stored_mailbox(row)?;
            Ok((id, mailbox, row.get(8)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
