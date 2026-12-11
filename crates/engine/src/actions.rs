use crate::imap::delete_messages;
use crate::sync::stored_mailbox;
use crate::{
    AccountId, DraftSave, Error, Flags, ImapSession, LocalStore, Mailbox, MailboxRole, Result, SavedDraft,
    StoreMode, SyncState, Uid, UidValidity, delete_draft, save_draft,
};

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
    /// Removes the messages for good: `\Deleted`, then UID EXPUNGE (RFC 4315). Use [`Action::Trash`]
    /// for a user's delete; this is for "delete forever".
    Delete {
        messages: Messages,
    },
    /// Moves the messages to the mailbox with the `\Trash` role, or to a "Trash" mailbox it
    /// creates when the server has none. Messages already in Trash are deleted for good.
    Trash {
        messages: Messages,
    },
    /// Moves the messages to the mailbox with the `\Archive` role, or to an "Archive" mailbox it
    /// creates when the server has none.
    Archive {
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
            Self::Flag { messages, .. }
            | Self::Move { messages, .. }
            | Self::Delete { messages }
            | Self::Trash { messages }
            | Self::Archive { messages } => Some(messages),
            Self::AppendDraft { .. } => None,
        }
    }
}

/// What [`replay`] did besides the actions it made.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Replay {
    /// Actions the server refused, dropped from the queue, each with its error.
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
}

impl Replay {
    fn note_moved_to(&mut self, mailbox: &str) {
        if !self.moved_to.iter().any(|m| m == mailbox) {
            self.moved_to.push(mailbox.to_owned());
        }
    }
}

/// Makes the actions queued for `account` on the server, oldest first, dequeuing each once
/// made. Stops at the first `Network`, `Auth`, `Busy` or `TooManyConnections` error, or store
/// error. An action the server refuses is dropped and reported. The store already shows the
/// action as made, so its mailbox needs a full compare: with CONDSTORE any later sync makes one, without it only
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
    while let Some((id, action)) = store.next_action(account)? {
        let saved = match perform(imap, &action, done).await {
            Ok(saved) => saved,
            Err(error) if error.ends_session() => return Err(error),
            Err(error) => {
                if let Some(messages) = action.messages() {
                    forget_sync_state(store, account, &messages.mailbox)?;
                }
                store.dequeue(id)?;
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

async fn perform(
    imap: &mut impl ImapSession,
    action: &Action,
    done: &mut Replay,
) -> Result<Option<DraftSave>> {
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
            imap.move_messages(&messages.uids, to).await?;
            done.note_moved_to(to);
            Ok(())
        }
        Action::Delete { messages } => {
            select(imap, messages).await?;
            delete_messages(imap, &messages.uids).await
        }
        Action::Trash { messages } => file_under(imap, messages, MailboxRole::Trash, done).await,
        Action::Archive { messages } => file_under(imap, messages, MailboxRole::Archive, done).await,
        Action::AppendDraft {
            message, replaces, ..
        } => return save_draft(imap, message, replaces).await.map(Some),
    };
    made.map(|()| None)
}

/// Moves `messages` to the mailbox with `role`, creating one named after it when the server has
/// none. Messages already in Trash are deleted for good; those already in `role`'s mailbox stay.
async fn file_under(
    imap: &mut impl ImapSession,
    messages: &Messages,
    role: MailboxRole,
    done: &mut Replay,
) -> Result<()> {
    select(imap, messages).await?;
    let mailboxes = imap.list_mailboxes().await?;
    let source_role = mailboxes
        .iter()
        .find(|m| m.name == messages.mailbox)
        .and_then(|m| m.role);
    if source_role == Some(role) {
        return if role == MailboxRole::Trash {
            delete_messages(imap, &messages.uids).await
        } else {
            Ok(())
        };
    }
    let target = match mailboxes.iter().find(|m| m.role == Some(role)) {
        Some(mailbox) => mailbox.name.clone(),
        None => {
            let name = format!("{role:?}");
            if !mailboxes.iter().any(|m| m.name.eq_ignore_ascii_case(&name)) {
                imap.create_mailbox(&name).await?;
            }
            name
        }
    };
    imap.move_messages(&messages.uids, &target).await?;
    done.note_moved_to(&target);
    Ok(())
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
