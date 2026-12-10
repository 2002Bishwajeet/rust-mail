use crate::imap::delete_messages;
use crate::{
    AccountId, Error, Flags, ImapSession, LocalStore, Mailbox, Result, StoreMode, SyncState, Uid,
    UidValidity, save_draft,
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
    /// Removes the messages for good: `\Deleted`, then UID EXPUNGE (RFC 4315).
    Delete {
        messages: Messages,
    },
    /// Appends the message to the Drafts mailbox.
    AppendDraft {
        message: Vec<u8>,
    },
}

/// Makes the actions queued for `account` on the server, oldest first, dequeuing each once
/// made. Stops at the first `Network` or `Auth` error, leaving that action and the later ones
/// queued. An action the server refuses is dropped and returned with its error, and its mailbox
/// is fully compared on the next sync, since the store already shows the action as made.
pub async fn replay(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    account: AccountId,
) -> Result<Vec<(Action, Error)>> {
    let mut refused = Vec::new();
    while let Some((id, action)) = store.next_action(account)? {
        match perform(imap, &action).await {
            Ok(()) => {}
            Err(error @ (Error::Network(_) | Error::Auth(_))) => return Err(error),
            Err(error) => {
                if let Action::Flag { messages, .. }
                | Action::Move { messages, .. }
                | Action::Delete { messages } = &action
                {
                    forget_sync_state(store, account, &messages.mailbox)?;
                }
                refused.push((action, error));
            }
        }
        store.dequeue(id)?;
    }
    Ok(refused)
}

async fn perform(imap: &mut impl ImapSession, action: &Action) -> Result<()> {
    match action {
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
        Action::AppendDraft { message } => save_draft(imap, message, &[]).await.map(drop),
    }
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
    let stored = store
        .mailboxes(account)?
        .into_iter()
        .find(|(_, m)| m.name == name);
    if let Some((_, mailbox)) = stored {
        let sync = mailbox.sync.map(|state| SyncState {
            highest_modseq: None,
            ..state
        });
        store.save_mailbox(account, &Mailbox { sync, ..mailbox })?;
    }
    Ok(())
}
