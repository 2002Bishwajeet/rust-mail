use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use engine::{
    Account, AccountId, Action, Address, Envelope, FlagUpdate, Flags, Identities, Identity, Mailbox,
    MailboxId, MailboxRole, MessageId, MessageSummary, ModSeq, Protocol, StoreMode, SyncState, ThreadId,
    TlsMode, Uid, UidValidity, WantedBody,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::outbox::queued_on;
use crate::{Error, Result, Store, contacts, pop3, thread};

/// A stored message with one of its mailbox copies: the first one stored. `uid`, `flags` and
/// `modseq` are that copy's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    pub id: MessageId,
    pub mailbox: MailboxId,
    /// `None` while a queued move has yet to put the message in `mailbox` on the server.
    pub uid: Option<Uid>,
    pub thread: ThreadId,
    pub body_fetched: bool,
    pub flags: Flags,
    pub modseq: Option<ModSeq>,
    pub envelope: Envelope,
}

const MESSAGE_COLUMNS: &str = "m.id, c.mailbox_id, m.thread_id, m.body_fetched, c.uid, c.modseq, \
    c.flags, c.keywords, m.sender, m.recipients, m.cc, m.subject, m.date, m.message_id, \
    m.in_reply_to, m.refs";

const FIRST_COPY: &str = "JOIN mailbox_messages c ON c.rowid = \
    (SELECT min(rowid) FROM mailbox_messages WHERE message_id = m.id)";

const MAILBOX_COLUMNS: &str = "b.id, b.name, b.delimiter, b.role, b.uid_validity, b.uid_next, \
    IIF((SELECT protocol FROM accounts WHERE id = b.account_id) = 'pop3', \
        (SELECT count(*) FROM mailbox_messages WHERE mailbox_id = b.id), b.message_count), \
    b.highest_modseq";

impl Store {
    /// Inserts or replaces the account and its identities. A POP3 account gets its local
    /// mailboxes.
    pub fn save_account(&mut self, account: &Account) -> Result<()> {
        let tx = self.write()?;
        let (protocol, delete_after_days) = match account.protocol {
            Protocol::Imap => ("imap", None),
            Protocol::Pop3 { delete_after_days } => ("pop3", delete_after_days),
        };
        tx.execute(
            "INSERT INTO accounts (id, host, port, tls, username, protocol, pop3_delete_after_days)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (id) DO UPDATE SET host = ?2, port = ?3, tls = ?4, username = ?5,
             protocol = ?6, pop3_delete_after_days = ?7",
            params![
                account.id.0,
                account.host,
                account.port,
                tls_name(account.tls),
                account.username,
                protocol,
                delete_after_days,
            ],
        )?;
        if matches!(account.protocol, Protocol::Pop3 { .. }) {
            pop3::create_local_mailboxes(&tx, account.id)?;
        }
        tx.execute("DELETE FROM identities WHERE account_id = ?1", [account.id.0])?;
        let default = account.identities.default_identity();
        for (position, identity) in account.identities.all().iter().enumerate() {
            let reply_to = identity.reply_to.as_ref();
            tx.execute(
                "INSERT INTO identities (account_id, position, name, email, reply_to_name,
                 reply_to_email, signature, is_default) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    account.id.0,
                    position,
                    identity.name,
                    identity.email,
                    reply_to.and_then(|a| a.name.as_deref()),
                    reply_to.map(|a| &a.email),
                    identity.signature,
                    *identity == default,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn accounts(&self) -> Result<Vec<Account>> {
        let mut identities = self.conn.prepare(
            "SELECT name, email, reply_to_name, reply_to_email, signature, is_default
             FROM identities WHERE account_id = ?1 ORDER BY position",
        )?;
        let mut accounts = self.conn.prepare(
            "SELECT id, host, port, tls, username, protocol, pop3_delete_after_days FROM accounts
             ORDER BY id",
        )?;
        let rows = accounts.query_map([], |row| {
            let protocol = match row.get_ref(5)?.as_str()? {
                "pop3" => Protocol::Pop3 {
                    delete_after_days: row.get(6)?,
                },
                _ => Protocol::Imap,
            };
            Ok((
                AccountId(row.get(0)?),
                protocol,
                row.get::<_, String>(1)?,
                row.get(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut result = Vec::new();
        for row in rows {
            let (id, protocol, host, port, tls, username) = row?;
            let mut list = identities.query_map([id.0], |row| {
                let reply_to = match row.get::<_, Option<String>>(3)? {
                    Some(email) => Some(Address {
                        name: row.get(2)?,
                        email,
                    }),
                    None => None,
                };
                let identity = Identity {
                    name: row.get(0)?,
                    email: row.get(1)?,
                    reply_to,
                    signature: row.get(4)?,
                };
                Ok((identity, row.get::<_, bool>(5)?))
            })?;
            let Some((first, _)) = list.next().transpose()? else {
                return Err(Error::Database(format!("account {} has no identity", id.0)));
            };
            let mut all = Identities::new(first);
            let mut default = None;
            for entry in list {
                let (identity, is_default) = entry?;
                if is_default {
                    default = Some(identity.email.clone());
                }
                all.add(identity);
            }
            if let Some(email) = default {
                all.set_default(&email);
            }
            result.push(Account {
                id,
                protocol,
                host,
                port,
                tls: parse_tls(&tls)?,
                username,
                identities: all,
            });
        }
        Ok(result)
    }

    /// Inserts the mailbox, or updates the one with the same name in `account`. A mailbox with no
    /// sync state (as LIST reports it) keeps the stored one. A new
    /// UIDVALIDITY drops every stored copy in the mailbox, since its old UIDs no longer name the
    /// same messages (RFC 9051 §2.3.1.1), and every message left with no copy.
    pub fn save_mailbox(&mut self, account: AccountId, mailbox: &Mailbox) -> Result<MailboxId> {
        let sync = mailbox.sync.as_ref();
        let tx = self.write()?;
        let stored: Option<(u64, Option<u32>)> = tx
            .query_row(
                "SELECT id, uid_validity FROM mailboxes WHERE account_id = ?1 AND name = ?2",
                params![account.0, mailbox.name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let (Some((id, Some(old))), Some(new)) = (stored, sync)
            && old != new.uid_validity.get()
        {
            empty_mailbox(&tx, MailboxId(id))?;
        }
        let id = tx.query_row(
            "INSERT INTO mailboxes (account_id, name, delimiter, role, uid_validity, uid_next,
             message_count, highest_modseq) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (account_id, name) DO UPDATE SET delimiter = ?3, role = ?4,
             uid_validity = IIF(?9, ?5, uid_validity), uid_next = IIF(?9, ?6, uid_next),
             message_count = IIF(?9, ?7, message_count),
             highest_modseq = IIF(?9, ?8, highest_modseq)
             RETURNING id",
            params![
                account.0,
                mailbox.name,
                mailbox.delimiter.map(String::from),
                mailbox.role.map(role_name),
                sync.map(|s| s.uid_validity.get()),
                sync.map(|s| s.uid_next.get()),
                sync.map(|s| s.message_count),
                sync.and_then(|s| s.highest_modseq).map(ModSeq::get),
                sync.is_some(),
            ],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(MailboxId(id))
    }

    /// Deletes the mailbox with its copies, and every message left with no copy.
    pub fn remove_mailbox(&mut self, mailbox: MailboxId) -> Result<()> {
        let tx = self.write()?;
        empty_mailbox(&tx, mailbox)?;
        tx.execute("DELETE FROM mailboxes WHERE id = ?1", [mailbox.0])?;
        tx.commit()?;
        Ok(())
    }

    pub fn mailboxes(&self, account: AccountId) -> Result<Vec<(MailboxId, Mailbox)>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {MAILBOX_COLUMNS} FROM mailboxes b WHERE b.account_id = ?1 ORDER BY b.name"
        ))?;
        let rows = stmt.query_map([account.0], stored_mailbox)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The UIDs stored in `mailbox`, ascending.
    pub fn uids(&self, mailbox: MailboxId) -> Result<Vec<Uid>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT uid FROM mailbox_messages WHERE mailbox_id = ?1 AND uid IS NOT NULL ORDER BY uid",
        )?;
        let rows = stmt.query_map([mailbox.0], |row| non_zero(Uid::new(row.get(0)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn known_uids(&self, mailbox: MailboxId) -> Result<Vec<Uid>> {
        let mut uids = self.uids(mailbox)?;
        for action in queued_on(&self.conn, mailbox)? {
            if let Action::Move { messages, .. } | Action::Delete { messages } = action {
                uids.extend(messages.uids);
            }
        }
        uids.sort_unstable();
        uids.dedup();
        Ok(uids)
    }

    /// Sets the flags of the stored copies among `updates`, with the flag changes still queued
    /// for them made again on top; other UIDs are skipped.
    pub fn update_flags(&mut self, mailbox: MailboxId, updates: &[FlagUpdate]) -> Result<()> {
        let tx = self.write()?;
        let queued = queued_on(&tx, mailbox)?;
        let mut changes: HashMap<Uid, Vec<(StoreMode, &Flags)>> = HashMap::new();
        for action in &queued {
            if let Action::Flag {
                messages,
                mode,
                flags,
            } = action
            {
                for &uid in &messages.uids {
                    changes.entry(uid).or_default().push((*mode, flags));
                }
            }
        }
        for update in updates {
            let mut flags = update.flags.clone();
            for &(mode, change) in changes.get(&update.uid).into_iter().flatten() {
                flags.apply(mode, change);
            }
            set_flags(&tx, mailbox, update.uid, &flags, update.modseq)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Takes `uids` out of `mailbox`, and deletes every message left in no mailbox.
    pub fn remove_messages(&mut self, mailbox: MailboxId, uids: &[Uid]) -> Result<()> {
        let tx = self.write()?;
        remove_copies(&tx, mailbox, uids)?;
        tx.commit()?;
        Ok(())
    }

    /// The mailbox of the first stored copy of `message` that has a UID, and that UID.
    pub fn copy_of(&self, message: MessageId) -> Result<Option<(Mailbox, Uid)>> {
        let sql = format!(
            "SELECT {MAILBOX_COLUMNS}, c.uid FROM mailbox_messages c
             JOIN mailboxes b ON b.id = c.mailbox_id WHERE c.message_id = ?1 AND c.uid IS NOT NULL
             ORDER BY c.rowid LIMIT 1"
        );
        let copy = self.conn.query_row(&sql, [message.0], |row| {
            Ok((stored_mailbox(row)?.1, non_zero(Uid::new(row.get(8)?))?))
        });
        Ok(copy.optional()?)
    }

    /// Stores new messages of one mailbox. A message whose Message-ID the account already has
    /// becomes another copy of that message and keeps its id, replacing the copy a queued move put
    /// in the mailbox; any other is threaded and added to the search index.
    pub fn add_messages(
        &mut self,
        mailbox: MailboxId,
        messages: &[MessageSummary],
    ) -> Result<Vec<MessageId>> {
        let tx = self.write()?;
        let ids = add_messages(&tx, mailbox, messages)?;
        tx.commit()?;
        Ok(ids)
    }

    pub fn message(&self, id: MessageId) -> Result<Option<StoredMessage>> {
        load(&self.conn, id)
    }

    /// The message stored as `uid` in `mailbox`, with that copy's flags and modseq.
    pub fn message_at(&self, mailbox: MailboxId, uid: Uid) -> Result<Option<StoredMessage>> {
        let sql = format!(
            "SELECT {MESSAGE_COLUMNS} FROM mailbox_messages c JOIN messages m ON m.id = c.message_id
             WHERE c.mailbox_id = ?1 AND c.uid = ?2"
        );
        let message = self
            .conn
            .query_row(&sql, params![mailbox.0, uid.get()], stored_message);
        Ok(message.optional()?)
    }

    /// The messages of a thread, oldest first.
    pub fn thread(&self, thread: ThreadId) -> Result<Vec<StoredMessage>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages m {FIRST_COPY}
             WHERE m.thread_id = ?1 ORDER BY m.date, m.id"
        ))?;
        let rows = stmt.query_map([thread.0], stored_message)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Deletes the message with every mailbox copy, its body, attachments and search entry.
    pub fn remove_message(&mut self, id: MessageId) -> Result<()> {
        self.conn.execute("DELETE FROM messages WHERE id = ?1", [id.0])?;
        Ok(())
    }

    /// Stores the raw message compressed and indexes `text`, its readable body.
    pub fn set_body(&mut self, id: MessageId, raw: &[u8], text: &str) -> Result<()> {
        self.write_body(id, raw, text, true)
    }

    /// Stores the raw message compressed and indexes its readable text.
    pub fn save_body(&mut self, id: MessageId, raw: &[u8]) -> Result<()> {
        self.set_body(id, raw, &mail_mime::parse(raw).plain_text())
    }

    /// Stores `readable`, the message without its attachments, and indexes its text, unless the
    /// raw message is stored already.
    pub fn save_text_parts(&mut self, id: MessageId, readable: &[u8]) -> Result<()> {
        self.write_body(id, readable, &mail_mime::parse(readable).plain_text(), false)
    }

    fn write_body(&mut self, id: MessageId, body: &[u8], text: &str, complete: bool) -> Result<()> {
        let tx = self.write()?;
        write_body(&tx, id, body, text, complete)?;
        tx.commit()?;
        Ok(())
    }

    /// The stored message to read: the raw message, or the message without its attachments.
    pub fn body(&self, id: MessageId) -> Result<Option<Vec<u8>>> {
        self.stored_body(id, "SELECT raw FROM bodies WHERE message_id = ?1")
    }

    /// The raw message, if it is stored whole.
    pub fn source(&self, id: MessageId) -> Result<Option<Vec<u8>>> {
        self.stored_body(id, "SELECT raw FROM bodies WHERE message_id = ?1 AND complete")
    }

    fn stored_body(&self, id: MessageId, sql: &str) -> Result<Option<Vec<u8>>> {
        let compressed: Option<Vec<u8>> = self.conn.query_row(sql, [id.0], |row| row.get(0)).optional()?;
        compressed
            .map(|data| {
                miniz_oxide::inflate::decompress_to_vec(&data)
                    .map_err(|e| Error::Database(format!("corrupt body of message {}: {e}", id.0)))
            })
            .transpose()
    }

    /// Up to `limit` messages of `mailbox` without a body whose next background fetch is due at
    /// `now`, the highest UID first.
    pub fn bodies_wanted(
        &self,
        mailbox: MailboxId,
        now: SystemTime,
        limit: usize,
    ) -> Result<Vec<WantedBody>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.id, c.uid, m.body_failures FROM mailbox_messages c
             JOIN messages m ON m.id = c.message_id
             WHERE c.mailbox_id = ?1 AND c.uid IS NOT NULL AND NOT m.body_fetched
             AND (m.body_retry_at IS NULL OR m.body_retry_at <= ?2)
             ORDER BY c.uid DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![mailbox.0, unix_seconds(now), limit], |row| {
            Ok(WantedBody {
                message: MessageId(row.get(0)?),
                uid: non_zero(Uid::new(row.get(1)?))?,
                failures: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Records `failures` failed background fetches of the body, the next not before `retry_at`.
    pub fn body_failed(&mut self, id: MessageId, failures: u32, retry_at: SystemTime) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET body_failures = ?2, body_retry_at = ?3 WHERE id = ?1",
            params![id.0, failures, unix_seconds(retry_at)],
        )?;
        Ok(())
    }

    /// Messages whose sender, recipients, subject or body have a word starting with each word
    /// of `query`, best match first. A one-letter word matches only itself: as a prefix it
    /// would match nearly every message.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<StoredMessage>> {
        let Some(expression) = match_expression(query) else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM search JOIN messages m ON m.id = search.rowid
             {FIRST_COPY} WHERE search MATCH ?1 ORDER BY search.rank LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![expression, limit], stored_message)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

pub(crate) fn add_messages(
    tx: &Transaction,
    mailbox: MailboxId,
    messages: &[MessageSummary],
) -> Result<Vec<MessageId>> {
    let (account, role) = owner(tx, mailbox)?;
    let mut ids = Vec::with_capacity(messages.len());
    for message in messages {
        let envelope = &message.envelope;
        let id = match existing(tx, account, envelope)? {
            Some(id) => {
                tx.prepare_cached(
                    "DELETE FROM mailbox_messages WHERE mailbox_id = ?1 AND message_id = ?2
                     AND uid IS NULL",
                )?
                .execute(params![mailbox.0, id])?;
                id
            }
            None => new_message(tx, account, envelope)?,
        };
        contacts::record_envelope(tx, role, envelope)?;
        insert_copy(tx, id, mailbox, message)?;
        ids.push(MessageId(id));
    }
    Ok(ids)
}

/// Stores `message` in `mailbox` as a message of its own, even when the account has another with
/// its Message-ID: a local copy is all there is of it, so it must not replace another's body.
pub(crate) fn add_own_message(
    tx: &Transaction,
    mailbox: MailboxId,
    message: &MessageSummary,
) -> Result<MessageId> {
    let (account, role) = owner(tx, mailbox)?;
    let id = new_message(tx, account, &message.envelope)?;
    contacts::record_envelope(tx, role, &message.envelope)?;
    insert_copy(tx, id, mailbox, message)?;
    Ok(MessageId(id))
}

fn owner(tx: &Transaction, mailbox: MailboxId) -> Result<(AccountId, Option<MailboxRole>)> {
    Ok(tx.query_row(
        "SELECT account_id, role FROM mailboxes WHERE id = ?1",
        [mailbox.0],
        |row| {
            let role: Option<String> = row.get(1)?;
            Ok((AccountId(row.get(0)?), role.as_deref().and_then(parse_role)))
        },
    )?)
}

fn new_message(tx: &Transaction, account: AccountId, envelope: &Envelope) -> Result<u64> {
    let id = insert_message(tx, account, envelope)?;
    thread::assign(tx, account, id, envelope)?;
    let mut add_ref = tx.prepare_cached("INSERT INTO message_refs (message_id, ref) VALUES (?1, ?2)")?;
    for reference in envelope.in_reply_to.iter().chain(&envelope.references) {
        add_ref.execute(params![id, reference])?;
    }
    index(tx, id, envelope, "")?;
    Ok(id)
}

pub(crate) fn write_body(
    tx: &Transaction,
    id: MessageId,
    body: &[u8],
    text: &str,
    complete: bool,
) -> Result<()> {
    let message = load(tx, id)?.ok_or(Error::NoSuchMessage(id.0))?;
    let written = tx.execute(
        "INSERT INTO bodies (message_id, raw, complete) VALUES (?1, ?2, ?3)
         ON CONFLICT (message_id) DO UPDATE SET raw = ?2, complete = ?3 WHERE ?3 OR NOT complete",
        params![id.0, miniz_oxide::deflate::compress_to_vec(body, 6), complete],
    )?;
    if written > 0 {
        tx.execute(
            "UPDATE messages SET body_fetched = 1, body_failures = 0, body_retry_at = NULL
             WHERE id = ?1",
            [id.0],
        )?;
        index(tx, id.0, &message.envelope, text)?;
    }
    Ok(())
}

fn load(conn: &Connection, id: MessageId) -> Result<Option<StoredMessage>> {
    Ok(conn
        .query_row(
            &format!("SELECT {MESSAGE_COLUMNS} FROM messages m {FIRST_COPY} WHERE m.id = ?1"),
            [id.0],
            stored_message,
        )
        .optional()?)
}

fn existing(tx: &Transaction, account: AccountId, envelope: &Envelope) -> Result<Option<u64>> {
    let Some(message_id) = &envelope.message_id else {
        return Ok(None);
    };
    Ok(tx
        .prepare_cached("SELECT id FROM messages WHERE account_id = ?1 AND message_id = ?2")?
        .query_row(params![account.0, message_id], |row| row.get(0))
        .optional()?)
}

fn insert_copy(tx: &Transaction, id: u64, mailbox: MailboxId, message: &MessageSummary) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO mailbox_messages (message_id, mailbox_id, uid, modseq, flags, keywords)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        id,
        mailbox.0,
        message.uid.get(),
        message.modseq.map(ModSeq::get),
        flag_bits(&message.flags),
        message.flags.keywords.join(" "),
    ])?;
    Ok(())
}

pub(crate) fn set_flags(
    tx: &Transaction,
    mailbox: MailboxId,
    uid: Uid,
    flags: &Flags,
    modseq: Option<ModSeq>,
) -> Result<()> {
    tx.prepare_cached(
        "UPDATE mailbox_messages SET flags = ?3, keywords = ?4, modseq = coalesce(?5, modseq)
         WHERE mailbox_id = ?1 AND uid = ?2
         AND (flags != ?3 OR keywords != ?4 OR modseq IS NOT coalesce(?5, modseq))",
    )?
    .execute(params![
        mailbox.0,
        uid.get(),
        flag_bits(flags),
        flags.keywords.join(" "),
        modseq.map(ModSeq::get),
    ])?;
    Ok(())
}

pub(crate) fn flags_of(tx: &Transaction, mailbox: MailboxId, uid: Uid) -> Result<Option<Flags>> {
    Ok(tx
        .prepare_cached("SELECT flags, keywords FROM mailbox_messages WHERE mailbox_id = ?1 AND uid = ?2")?
        .query_row(params![mailbox.0, uid.get()], |row| {
            Ok(flags_from(row.get(0)?, &row.get::<_, String>(1)?))
        })
        .optional()?)
}

fn empty_mailbox(tx: &Transaction, mailbox: MailboxId) -> Result<()> {
    tx.execute(
        "DELETE FROM messages WHERE id IN
         (SELECT message_id FROM mailbox_messages WHERE mailbox_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM mailbox_messages c
             WHERE c.message_id = messages.id AND c.mailbox_id != ?1)",
        [mailbox.0],
    )?;
    tx.execute("DELETE FROM mailbox_messages WHERE mailbox_id = ?1", [mailbox.0])?;
    Ok(())
}

pub(crate) fn remove_copies(tx: &Transaction, mailbox: MailboxId, uids: &[Uid]) -> Result<()> {
    let mut remove = tx.prepare_cached(
        "DELETE FROM mailbox_messages WHERE mailbox_id = ?1 AND uid = ?2 RETURNING message_id",
    )?;
    for uid in uids {
        let message: Option<u64> = remove
            .query_row(params![mailbox.0, uid.get()], |row| row.get(0))
            .optional()?;
        if let Some(message) = message {
            remove_orphan(tx, message)?;
        }
    }
    Ok(())
}

pub(crate) fn move_copies(tx: &Transaction, from: MailboxId, to: MailboxId, uids: &[Uid]) -> Result<()> {
    let mut move_copy = tx.prepare_cached(
        "UPDATE mailbox_messages SET mailbox_id = ?2, uid = NULL, modseq = NULL
         WHERE mailbox_id = ?1 AND uid = ?3 AND NOT EXISTS (SELECT 1 FROM mailbox_messages c
             WHERE c.mailbox_id = ?2 AND c.message_id = mailbox_messages.message_id
             AND c.rowid != mailbox_messages.rowid)",
    )?;
    for uid in uids {
        move_copy.execute(params![from.0, to.0, uid.get()])?;
    }
    remove_copies(tx, from, uids)
}

pub(crate) fn remove_orphan(tx: &Transaction, message: u64) -> Result<()> {
    tx.prepare_cached(
        "DELETE FROM messages WHERE id = ?1
         AND NOT EXISTS (SELECT 1 FROM mailbox_messages WHERE message_id = ?1)",
    )?
    .execute([message])?;
    Ok(())
}

fn insert_message(tx: &Transaction, account: AccountId, envelope: &Envelope) -> Result<u64> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO messages (account_id, sender, recipients, cc, subject, date, message_id,
         in_reply_to, refs) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) RETURNING id",
    )?;
    Ok(stmt.query_row(
        params![
            account.0,
            encode_addresses(&envelope.from),
            encode_addresses(&envelope.to),
            encode_addresses(&envelope.cc),
            envelope.subject,
            envelope
                .date
                .and_then(|d| d.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs()),
            envelope.message_id,
            envelope.in_reply_to,
            envelope.references.join(" "),
        ],
        |row| row.get(0),
    )?)
}

fn index(tx: &Transaction, id: u64, envelope: &Envelope, body: &str) -> Result<()> {
    let recipients: Vec<Address> = envelope.to.iter().chain(&envelope.cc).cloned().collect();
    tx.prepare_cached(
        "INSERT OR REPLACE INTO search (rowid, sender, recipients, subject, body)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        id,
        address_text(&envelope.from),
        address_text(&recipients),
        envelope.subject.as_deref().unwrap_or(""),
        body,
    ])?;
    Ok(())
}

/// Every word of `query` as a quoted FTS5 term, so user input never parses as FTS5 syntax.
/// `None` when there is nothing to search for.
fn match_expression(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .map(|word| {
            let prefix = if word.chars().nth(1).is_some() { "*" } else { "" };
            format!("\"{}\"{prefix}", word.replace('"', "\"\""))
        })
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

fn stored_mailbox(row: &Row) -> rusqlite::Result<(MailboxId, Mailbox)> {
    let sync = match (row.get(4)?, row.get(5)?) {
        (Some(validity), Some(next)) => Some(SyncState {
            uid_validity: non_zero(UidValidity::new(validity))?,
            uid_next: non_zero(Uid::new(next))?,
            message_count: row.get(6)?,
            highest_modseq: row.get::<_, Option<u64>>(7)?.and_then(ModSeq::new),
        }),
        _ => None,
    };
    let mailbox = Mailbox {
        name: row.get(1)?,
        delimiter: row.get::<_, Option<String>>(2)?.and_then(|d| d.chars().next()),
        role: row.get::<_, Option<String>>(3)?.as_deref().and_then(parse_role),
        sync,
    };
    Ok((MailboxId(row.get(0)?), mailbox))
}

fn stored_message(row: &Row) -> rusqlite::Result<StoredMessage> {
    let refs: String = row.get(15)?;
    Ok(StoredMessage {
        id: MessageId(row.get(0)?),
        mailbox: MailboxId(row.get(1)?),
        uid: row
            .get::<_, Option<u32>>(4)?
            .map(|uid| non_zero(Uid::new(uid)))
            .transpose()?,
        thread: ThreadId(row.get(2)?),
        body_fetched: row.get(3)?,
        flags: flags_from(row.get(6)?, &row.get::<_, String>(7)?),
        modseq: row.get::<_, Option<u64>>(5)?.and_then(ModSeq::new),
        envelope: Envelope {
            from: decode_addresses(&row.get::<_, String>(8)?),
            to: decode_addresses(&row.get::<_, String>(9)?),
            cc: decode_addresses(&row.get::<_, String>(10)?),
            subject: row.get(11)?,
            date: row
                .get::<_, Option<u64>>(12)?
                .map(|secs| UNIX_EPOCH + Duration::from_secs(secs)),
            message_id: row.get(13)?,
            in_reply_to: row.get(14)?,
            references: refs.split_whitespace().map(String::from).collect(),
        },
    })
}

const SEEN: u8 = 1;
const ANSWERED: u8 = 2;
const FLAGGED: u8 = 4;
const DELETED: u8 = 8;
const DRAFT: u8 = 16;

pub(crate) fn flags_from(bits: u8, keywords: &str) -> Flags {
    Flags {
        seen: bits & SEEN != 0,
        answered: bits & ANSWERED != 0,
        flagged: bits & FLAGGED != 0,
        deleted: bits & DELETED != 0,
        draft: bits & DRAFT != 0,
        keywords: keywords.split_whitespace().map(String::from).collect(),
    }
}

pub(crate) fn flag_bits(flags: &Flags) -> u8 {
    [
        (flags.seen, SEEN),
        (flags.answered, ANSWERED),
        (flags.flagged, FLAGGED),
        (flags.deleted, DELETED),
        (flags.draft, DRAFT),
    ]
    .into_iter()
    .filter(|&(set, _)| set)
    .fold(0, |bits, (_, bit)| bits | bit)
}

const FIELD: char = '\u{1f}';
const RECORD: char = '\u{1e}';

fn encode_addresses(list: &[Address]) -> String {
    let records: Vec<String> = list
        .iter()
        .map(|a| format!("{}{FIELD}{}", a.name.as_deref().unwrap_or(""), a.email))
        .collect();
    records.join(&RECORD.to_string())
}

fn decode_addresses(text: &str) -> Vec<Address> {
    text.split(RECORD)
        .filter_map(|record| record.split_once(FIELD))
        .map(|(name, email)| Address {
            name: (!name.is_empty()).then(|| name.to_owned()),
            email: email.to_owned(),
        })
        .collect()
}

fn address_text(list: &[Address]) -> String {
    let words: Vec<&str> = list
        .iter()
        .flat_map(|a| a.name.as_deref().into_iter().chain([a.email.as_str()]))
        .collect();
    words.join(" ")
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub(crate) fn non_zero<T>(value: Option<T>) -> rusqlite::Result<T> {
    value.ok_or_else(|| rusqlite::Error::IntegralValueOutOfRange(0, 0))
}

const TLS_MODES: [(TlsMode, &str); 3] = [
    (TlsMode::Implicit, "implicit"),
    (TlsMode::StartTls, "starttls"),
    (TlsMode::Plain, "plain"),
];

const ROLES: [(MailboxRole, &str); 6] = [
    (MailboxRole::Inbox, "inbox"),
    (MailboxRole::Sent, "sent"),
    (MailboxRole::Drafts, "drafts"),
    (MailboxRole::Trash, "trash"),
    (MailboxRole::Archive, "archive"),
    (MailboxRole::Junk, "junk"),
];

fn tls_name(tls: TlsMode) -> &'static str {
    TLS_MODES
        .iter()
        .find(|(t, _)| *t == tls)
        .map_or("", |(_, name)| name)
}

fn parse_tls(name: &str) -> Result<TlsMode> {
    TLS_MODES
        .iter()
        .find(|(_, n)| *n == name)
        .map(|(t, _)| *t)
        .ok_or_else(|| Error::Database(format!("unknown TLS mode {name:?}")))
}

pub(crate) fn role_name(role: MailboxRole) -> &'static str {
    ROLES
        .iter()
        .find(|(r, _)| *r == role)
        .map_or("", |(_, name)| name)
}

fn parse_role(name: &str) -> Option<MailboxRole> {
    ROLES.iter().find(|(_, n)| *n == name).map(|(r, _)| *r)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::{KeySource, TestKey};

    fn store_with_one_message() -> (TempDir, Store, MailboxId, MessageId) {
        let dir = TempDir::new().unwrap();
        let mut store = Store::open(&dir.path().join("mail.db"), &TestKey.key().unwrap()).unwrap();
        let identity = Identity {
            name: None,
            email: "a@example.com".into(),
            reply_to: None,
            signature: String::new(),
        };
        let account = Account {
            id: AccountId(1),
            protocol: Protocol::Imap,
            host: "localhost".into(),
            port: 993,
            tls: TlsMode::Implicit,
            username: "a".into(),
            identities: Identities::new(identity),
        };
        store.save_account(&account).unwrap();
        let inbox = Mailbox {
            name: "INBOX".into(),
            delimiter: None,
            role: None,
            sync: None,
        };
        let inbox = store.save_mailbox(account.id, &inbox).unwrap();
        let summary = MessageSummary {
            uid: Uid::new(1).unwrap(),
            flags: Flags::default(),
            envelope: Envelope::default(),
            modseq: None,
        };
        let id = store.add_messages(inbox, &[summary]).unwrap()[0];
        (dir, store, inbox, id)
    }

    #[test]
    fn bodies_are_stored_compressed() {
        let (_dir, mut store, _, id) = store_with_one_message();
        let raw = b"All work and no play makes Jack a dull boy.\r\n".repeat(100);
        store.set_body(id, &raw, "").unwrap();
        let stored: usize = store
            .conn
            .query_row(
                "SELECT length(raw) FROM bodies WHERE message_id = ?1",
                [id.0],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored < raw.len() / 10, "{stored} of {}", raw.len());
    }

    #[test]
    fn unchanged_flags_are_not_written_again() {
        let (_dir, mut store, inbox, _) = store_with_one_message();
        let unchanged = FlagUpdate {
            uid: Uid::new(1).unwrap(),
            flags: Flags::default(),
            modseq: None,
        };
        let before = store.conn.total_changes();
        store.update_flags(inbox, &[unchanged]).unwrap();
        assert_eq!(store.conn.total_changes(), before);
    }
}
