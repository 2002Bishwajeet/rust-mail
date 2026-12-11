use std::time::{Duration, SystemTime};

use crate::imap::delete_messages;
use crate::sync::stored_mailbox;
use crate::{
    AccountId, DraftSave, Error, Flags, ImapSession, LocalStore, Mailbox, Result, SavedDraft, StoreMode,
    SyncState, Uid, UidValidity, delete_draft, save_draft,
};

const FIRST_RETRY: Duration = Duration::from_secs(60);
const MAX_DEFERRALS: u32 = 6;

/// Messages of one mailbox, by their UIDs under its UIDVALIDITY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Messages {
    pub mailbox: String,
    pub uid_validity: UidValidity,
    pub uids: Vec<Uid>,
}

/// A change to make on the server. The store applies it locally and queues it at once, and
/// [`replay`] makes it on the server, so it survives being offline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Flag {
        messages: Messages,
        mode: StoreMode,
        flags: Flags,
    },
    Move {
        messages: Messages,
        to: String,
    },
    /// Removes the messages for good: `\Deleted`, then UID EXPUNGE (RFC 4315).
    Delete {
        messages: Messages,
    },
    /// Saves a version of a draft in the Drafts mailbox and deletes the versions it supersedes,
    /// as [`save_draft`] does.
    AppendDraft {
        /// Names the draft across its versions, e.g. by its compose window. A version queued
        /// while an earlier one still waits takes its place, and each version replaces the ones
        /// saved before it.
        draft: u64,
        /// Each version needs its own Message-ID: a replayed save recognises the copy it
        /// appended before the connection dropped by that header.
        message: Vec<u8>,
        /// Versions saved some other way that this one supersedes, such as the draft being
        /// edited.
        replaces: Vec<SavedDraft>,
    },
}

impl Action {
    /// The messages the action changes; `None` for a draft save.
    pub fn messages(&self) -> Option<&Messages> {
        match self {
            Self::Flag { messages, .. } | Self::Move { messages, .. } | Self::Delete { messages } => {
                Some(messages)
            }
            Self::AppendDraft { .. } => None,
        }
    }

    /// What to tell the user when the server refused the action for `error`, such as
    /// "Couldn't move 3 messages to Archive: mailbox is over quota".
    pub fn refusal(&self, error: &Error) -> String {
        let what = match self {
            Self::Flag {
                messages,
                mode,
                flags,
            } => {
                let n = count(messages);
                match (mode, flags.seen, flags.flagged) {
                    (StoreMode::Add, true, false) => format!("mark {n} as read"),
                    (StoreMode::Remove, true, false) => format!("mark {n} as unread"),
                    (StoreMode::Add, false, true) => format!("star {n}"),
                    (StoreMode::Remove, false, true) => format!("unstar {n}"),
                    _ => format!("change the flags of {n}"),
                }
            }
            Self::Move { messages, to } => format!("move {} to {to}", count(messages)),
            Self::Delete { messages } => format!("delete {}", count(messages)),
            Self::AppendDraft { .. } => "save the draft".to_owned(),
        };
        format!("Couldn't {what}: {}", reason(error))
    }
}

fn count(messages: &Messages) -> String {
    match messages.uids.len() {
        1 => "1 message".to_owned(),
        n => format!("{n} messages"),
    }
}

/// The RFC 5530 response codes a refusal names, in words.
const REASONS: [(&str, &str); 7] = [
    ("[OVERQUOTA]", "mailbox is over quota"),
    ("[NOPERM]", "no permission"),
    ("[INUSE]", "mailbox is in use"),
    ("[UNAVAILABLE]", "mailbox is unavailable"),
    ("[TRYCREATE]", "mailbox doesn't exist"),
    ("[NONEXISTENT]", "mailbox doesn't exist"),
    ("[LIMIT]", "a server limit was reached"),
];

fn reason(error: &Error) -> &'static str {
    let text = error.to_string().to_ascii_uppercase();
    if let Some((_, reason)) = REASONS.iter().find(|(code, _)| text.contains(code)) {
        return reason;
    }
    match error {
        Error::UidValidityChanged { .. } => "the mailbox changed on the server",
        Error::NotFound(_) => "mailbox not found",
        _ => "the server refused",
    }
}

/// An action waiting in the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub id: u64,
    pub action: Action,
    /// How many times the server turned it away for now ([`Error::Deferred`]).
    pub deferrals: u32,
    /// Not to be tried again before then.
    pub retry_at: Option<SystemTime>,
}

/// What [`replay`] did besides the actions it made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Replay {
    /// Actions the server refused, or turned away for now too often, each with its error. They
    /// left the queue, except draft saves, which the store keeps as failed with their message.
    pub refused: Vec<(Action, Error)>,
    /// The mailboxes moves put messages in. Until synced, e.g. with
    /// [`sync_mailbox`](crate::sync_mailbox), they hold those messages without a UID, so a body
    /// not yet stored can't be fetched.
    pub moved_to: Vec<String>,
    /// Cancelled drafts whose saved versions could not be deleted from Drafts, still recorded:
    /// call [`cancel_draft`] with each to retry.
    pub undeleted: Vec<u64>,
    /// The error that stopped the replay, leaving the action it hit and the later ones queued.
    pub stopped: Option<Error>,
    /// When the action holding back the queue, turned away for now, is due to be tried again.
    pub retry_at: Option<SystemTime>,
}

/// Makes the actions queued for `account` on the server, oldest first, dequeuing each once
/// made. Stops at the first `Network`, `Auth`, `Busy` or `TooManyConnections` error, or store
/// error.
///
/// An action the server turns away for now ([`Error::Deferred`]) stays queued, and holds back
/// the later ones, until a replay after its retry time ([`Replay::retry_at`]), which doubles
/// from one minute. The
/// sixth time it is turned away, it counts as refused. A refused action is reported and given up
/// ([`LocalStore::give_up`]): a draft save is kept as failed, and a move's messages return to
/// their mailbox. The store still shows the effect a refused action had there, so the mailbox
/// needs a full compare: with CONDSTORE any later sync makes one, without it only
/// [`sync_account`](crate::sync_account) and the next pass of
/// [`watch_inbox`](crate::watch_inbox) do.
///
/// Two replays of one account at once would both make its oldest action, so only one task may
/// call this. [`watch_inbox`](crate::watch_inbox) replays whenever it is woken: an app running
/// it wakes it instead.
pub async fn replay(imap: &mut impl ImapSession, store: &mut impl LocalStore, account: AccountId) -> Replay {
    let mut done = Replay::default();
    let stopped = replay_into(imap, store, account, &mut done).await.err();
    Replay { stopped, ..done }
}

async fn replay_into(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    done: &mut Replay,
) -> Result<()> {
    let now = SystemTime::now();
    while let Some(queued) = store.next_action(account)? {
        if let Some(at) = queued.retry_at.filter(|&at| at > now) {
            done.retry_at = Some(at);
            return Ok(());
        }
        let Queued {
            id,
            action,
            deferrals,
            ..
        } = queued;
        let saved = match perform(imap, &action).await {
            Ok(saved) => saved,
            Err(error) if error.ends_session() => return Err(error),
            Err(Error::Deferred(_)) if deferrals + 1 < MAX_DEFERRALS => {
                let retry_at = SystemTime::now() + FIRST_RETRY.saturating_mul(1 << deferrals);
                done.retry_at = Some(retry_at);
                return store.defer(id, deferrals + 1, retry_at);
            }
            Err(error) => {
                if let Some(messages) = action.messages() {
                    forget_sync_state(store, account, &messages.mailbox)?;
                }
                store.give_up(id, &error)?;
                done.refused.push((action, error));
                continue;
            }
        };
        match (action, saved) {
            (Action::AppendDraft { draft, .. }, Some(saved)) => {
                let orphans = store.draft_saved(account, id, draft, &saved.versions())?;
                if let Err(error) = delete_all(imap, store, account, draft, orphans).await {
                    done.undeleted.push(draft);
                    if matches!(error, Error::Network(_) | Error::Auth(_)) {
                        return Err(error);
                    }
                }
            }
            (Action::Move { to, .. }, _) => {
                store.dequeue(id)?;
                if !done.moved_to.contains(&to) {
                    done.moved_to.push(to);
                }
            }
            _ => store.dequeue(id)?,
        }
    }
    Ok(())
}

/// Cancels the saves of `draft` still queued, e.g. once it has been sent, and deletes the
/// versions of it already in the Drafts mailbox. If a delete fails the versions stay recorded:
/// call it again to retry.
pub async fn cancel_draft(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    draft: u64,
) -> Result<()> {
    let versions = store.cancel_draft(account, draft)?;
    delete_all(imap, store, account, draft, versions).await
}

async fn delete_all(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
    draft: u64,
    versions: Vec<SavedDraft>,
) -> Result<()> {
    if versions.is_empty() {
        return Ok(());
    }
    for version in versions {
        delete_draft(imap, version).await?;
    }
    store.forget_draft(account, draft)
}

async fn perform(imap: &mut impl ImapSession, action: &Action) -> Result<Option<DraftSave>> {
    let made = match action {
        Action::Flag {
            messages,
            mode,
            flags,
        } => {
            select(imap, messages).await?;
            imap.store_flags(&messages.uids, *mode, flags).await
        }
        Action::Move { messages, to } => {
            select(imap, messages).await?;
            imap.move_messages(&messages.uids, to).await
        }
        Action::Delete { messages } => {
            select(imap, messages).await?;
            delete_messages(imap, &messages.uids).await
        }
        Action::AppendDraft {
            message, replaces, ..
        } => return save_draft(imap, message, replaces).await.map(Some),
    };
    made.map(|()| None)
}

/// After a UIDVALIDITY change the UIDs of `messages` name other messages, or none.
async fn select(imap: &mut impl ImapSession, messages: &Messages) -> Result<()> {
    if imap.select(&messages.mailbox).await?.uid_validity != messages.uid_validity {
        return Err(Error::UidValidityChanged {
            mailbox: messages.mailbox.clone(),
        });
    }
    Ok(())
}

fn forget_sync_state(store: &mut impl LocalStore, account: AccountId, name: &str) -> Result<()> {
    if let Some((_, mailbox)) = stored_mailbox(store, account, name)? {
        let sync = mailbox.sync.map(|state| SyncState {
            highest_modseq: None,
            ..state
        });
        store.save_mailbox(account, &Mailbox { sync, ..mailbox })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inbox(uids: &[u32]) -> Messages {
        Messages {
            mailbox: "INBOX".into(),
            uid_validity: UidValidity::new(1).unwrap(),
            uids: uids.iter().filter_map(|&n| Uid::new(n)).collect(),
        }
    }

    #[test]
    fn refused_archive_says_how_many_messages_and_why() {
        let archive = Action::Move {
            messages: inbox(&[1, 2, 3]),
            to: "Archive".into(),
        };
        let over_quota = Error::Deferred("[OVERQUOTA] IMAP MOVE failed: NO mailbox full".into());
        assert_eq!(
            archive.refusal(&over_quota),
            "Couldn't move 3 messages to Archive: mailbox is over quota"
        );
    }

    #[test]
    fn refused_mark_as_read_of_one_message_says_so() {
        let read = Action::Flag {
            messages: inbox(&[1]),
            mode: StoreMode::Add,
            flags: Flags {
                seen: true,
                ..Flags::default()
            },
        };
        let refused = Error::Protocol("[NOPERM] IMAP STORE failed: NO read-only".into());
        assert_eq!(
            read.refusal(&refused),
            "Couldn't mark 1 message as read: no permission"
        );
    }

    #[test]
    fn refused_draft_save_without_a_known_code_says_the_server_refused() {
        let save = Action::AppendDraft {
            draft: 1,
            message: Vec::new(),
            replaces: Vec::new(),
        };
        let refused = Error::Protocol("IMAP APPEND failed: NO nope".into());
        assert_eq!(
            save.refusal(&refused),
            "Couldn't save the draft: the server refused"
        );
    }
}
