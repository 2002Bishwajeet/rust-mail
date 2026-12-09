use crate::imap::mailbox_with_role;
use crate::{Flags, ImapSession, MailboxRole, Result, StoreMode, Uid, UidValidity};

/// Where a saved draft lives on the server, so the next save can replace it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedDraft {
    pub uid_validity: UidValidity,
    pub uid: Uid,
}

/// Appends `message` to the Drafts mailbox and deletes `replaces`, its previous version.
/// Returns `None` when the server doesn't report the new UID (no RFC 4315 UIDPLUS); the next
/// save then can't replace this one.
pub async fn save_draft(
    imap: &mut impl ImapSession,
    message: &[u8],
    replaces: Option<SavedDraft>,
) -> Result<Option<SavedDraft>> {
    let drafts = mailbox_with_role(imap, MailboxRole::Drafts).await?;
    let uid_validity = imap.select(&drafts).await?.uid_validity;
    let flags = Flags {
        seen: true,
        draft: true,
        ..Flags::default()
    };
    let uid = imap.append(&drafts, message, &flags).await?;
    if let Some(old) = replaces {
        expunge_if_current(imap, uid_validity, old).await?;
    }
    Ok(uid.map(|uid| SavedDraft { uid_validity, uid }))
}

/// Deletes a saved draft, e.g. once it has been sent.
pub async fn delete_draft(imap: &mut impl ImapSession, draft: SavedDraft) -> Result<()> {
    let drafts = mailbox_with_role(imap, MailboxRole::Drafts).await?;
    let uid_validity = imap.select(&drafts).await?.uid_validity;
    expunge_if_current(imap, uid_validity, draft).await
}

/// Under a new UIDVALIDITY the draft's UID may name another message (RFC 9051 §2.3.1.1), so
/// it is left alone.
async fn expunge_if_current(
    imap: &mut impl ImapSession,
    uid_validity: UidValidity,
    draft: SavedDraft,
) -> Result<()> {
    if draft.uid_validity != uid_validity {
        return Ok(());
    }
    let deleted = Flags {
        deleted: true,
        ..Flags::default()
    };
    imap.store_flags(&[draft.uid], StoreMode::Add, &deleted).await?;
    imap.expunge(&[draft.uid]).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use crate::testing::{FakeServer, FakeSession};

    fn server() -> FakeServer {
        let server = FakeServer::new("ada", "secret");
        server.add_mailbox("Drafts", Some(MailboxRole::Drafts));
        server
    }

    async fn session(server: &FakeServer) -> FakeSession {
        let mut session = server.session();
        session.login("ada", "secret").await.unwrap();
        session
    }

    async fn drafts(session: &mut FakeSession) -> Vec<(u32, Vec<u8>)> {
        session.select("Drafts").await.unwrap();
        let mut drafts = Vec::new();
        for uid in session.list_uids().await.unwrap() {
            let raw = session.fetch_body_chunk(uid, 0, u32::MAX).await.unwrap();
            drafts.push((uid.get(), raw));
        }
        drafts
    }

    #[tokio::test]
    async fn saved_draft_lands_in_drafts() {
        let server = server();
        let mut imap = session(&server).await;
        let saved = save_draft(&mut imap, b"v1", None).await.unwrap().unwrap();
        assert_eq!(drafts(&mut imap).await, [(saved.uid.get(), b"v1".to_vec())]);
    }

    #[tokio::test]
    async fn saved_draft_is_flagged_draft_and_seen() {
        let server = server();
        let mut imap = session(&server).await;
        let saved = save_draft(&mut imap, b"v1", None).await.unwrap().unwrap();
        let all = crate::UidRange::new(saved.uid, saved.uid).unwrap();
        let flags = imap.fetch_summaries(all).await.unwrap()[0].flags.clone();
        assert_eq!(
            flags,
            Flags {
                seen: true,
                draft: true,
                ..Flags::default()
            }
        );
    }

    #[tokio::test]
    async fn saving_again_replaces_the_previous_version() {
        let server = server();
        let mut imap = session(&server).await;
        let v1 = save_draft(&mut imap, b"v1", None).await.unwrap();
        let v2 = save_draft(&mut imap, b"v2", v1).await.unwrap().unwrap();
        assert_eq!(drafts(&mut imap).await, [(v2.uid.get(), b"v2".to_vec())]);
    }

    #[tokio::test]
    async fn stale_uid_validity_leaves_other_drafts_alone() {
        let server = server();
        let mut imap = session(&server).await;
        let v1 = save_draft(&mut imap, b"v1", None).await.unwrap();
        server.change_uid_validity("Drafts").unwrap();
        save_draft(&mut imap, b"other", None).await.unwrap();
        save_draft(&mut imap, b"v2", v1).await.unwrap();
        assert_eq!(drafts(&mut imap).await.len(), 3);
    }

    #[tokio::test]
    async fn deleted_draft_leaves_drafts() {
        let server = server();
        let mut imap = session(&server).await;
        let saved = save_draft(&mut imap, b"v1", None).await.unwrap().unwrap();
        delete_draft(&mut imap, saved).await.unwrap();
        assert!(drafts(&mut imap).await.is_empty());
    }

    #[tokio::test]
    async fn saving_without_a_drafts_mailbox_is_not_found() {
        let server = FakeServer::new("ada", "secret");
        let err = save_draft(&mut session(&server).await, b"v1", None)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));
    }
}
