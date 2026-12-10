use crate::imap::{delete_messages, mailbox_with_role};
use crate::{Flags, ImapSession, MailboxRole, Result, Uid, UidValidity};

/// Where a saved draft lives on the server, so the next save can replace it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedDraft {
    pub uid_validity: UidValidity,
    pub uid: Uid,
}

/// What a save left in the Drafts mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSave {
    /// The new version, or `None` when the server doesn't report its UID (no RFC 4315
    /// UIDPLUS); the next save then can't replace it.
    pub saved: Option<SavedDraft>,
    /// Earlier versions that are still there because deleting them failed. The next save
    /// should replace them along with `saved`.
    pub stale: Vec<SavedDraft>,
}

impl DraftSave {
    /// Every version the save left in the Drafts mailbox: the next save should replace them.
    pub fn versions(&self) -> Vec<SavedDraft> {
        self.saved.iter().chain(&self.stale).copied().collect()
    }
}

/// Appends `message` to the Drafts mailbox and deletes `replaces`, its earlier versions. Once
/// the append succeeded, a failed delete only shows up in [`DraftSave::stale`].
pub async fn save_draft(
    imap: &mut impl ImapSession,
    message: &[u8],
    replaces: &[SavedDraft],
) -> Result<DraftSave> {
    let drafts = mailbox_with_role(imap, MailboxRole::Drafts).await?;
    let uid_validity = imap.select(&drafts).await?.uid_validity;
    let flags = Flags {
        seen: true,
        draft: true,
        ..Flags::default()
    };
    let uid = imap.append(&drafts, message, &flags).await?;
    let current = current_versions(uid_validity, replaces);
    let stale = match expunge(imap, &current).await {
        Ok(()) => Vec::new(),
        Err(_) => current,
    };
    Ok(DraftSave {
        saved: uid.map(|uid| SavedDraft { uid_validity, uid }),
        stale,
    })
}

/// Deletes a saved draft, e.g. once it has been sent.
pub async fn delete_draft(imap: &mut impl ImapSession, draft: SavedDraft) -> Result<()> {
    let drafts = mailbox_with_role(imap, MailboxRole::Drafts).await?;
    let uid_validity = imap.select(&drafts).await?.uid_validity;
    expunge(imap, &current_versions(uid_validity, &[draft])).await
}

/// Under a new UIDVALIDITY a draft's UID may name another message (RFC 9051 §2.3.1.1), so
/// such drafts are left alone.
fn current_versions(uid_validity: UidValidity, drafts: &[SavedDraft]) -> Vec<SavedDraft> {
    drafts
        .iter()
        .filter(|d| d.uid_validity == uid_validity)
        .copied()
        .collect()
}

async fn expunge(imap: &mut impl ImapSession, drafts: &[SavedDraft]) -> Result<()> {
    if drafts.is_empty() {
        return Ok(());
    }
    let uids: Vec<Uid> = drafts.iter().map(|d| d.uid).collect();
    delete_messages(imap, &uids).await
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
        let saved = save_draft(&mut imap, b"v1", &[]).await.unwrap().saved.unwrap();
        assert_eq!(drafts(&mut imap).await, [(saved.uid.get(), b"v1".to_vec())]);
    }

    #[tokio::test]
    async fn saved_draft_is_flagged_draft_and_seen() {
        let server = server();
        let mut imap = session(&server).await;
        let saved = save_draft(&mut imap, b"v1", &[]).await.unwrap().saved.unwrap();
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
        let v1 = save_draft(&mut imap, b"v1", &[]).await.unwrap().saved.unwrap();
        let v2 = save_draft(&mut imap, b"v2", &[v1]).await.unwrap().saved.unwrap();
        assert_eq!(drafts(&mut imap).await, [(v2.uid.get(), b"v2".to_vec())]);
    }

    #[tokio::test]
    async fn failed_delete_still_returns_the_new_version() {
        let server = server();
        let mut imap = session(&server).await;
        let v1 = save_draft(&mut imap, b"v1", &[]).await.unwrap().saved.unwrap();
        server.fail_next("expunge", Error::Network("connection reset".into()));
        let save = save_draft(&mut imap, b"v2", &[v1]).await.unwrap();
        assert_eq!((save.saved.is_some(), save.stale), (true, vec![v1]));
    }

    #[tokio::test]
    async fn next_save_after_a_failed_delete_leaves_one_draft() {
        let server = server();
        let mut imap = session(&server).await;
        let v1 = save_draft(&mut imap, b"v1", &[]).await.unwrap().saved.unwrap();
        server.fail_next("expunge", Error::Network("connection reset".into()));
        let v2 = save_draft(&mut imap, b"v2", &[v1]).await.unwrap();
        let v3 = save_draft(&mut imap, b"v3", &v2.versions())
            .await
            .unwrap()
            .saved
            .unwrap();
        assert_eq!(drafts(&mut imap).await, [(v3.uid.get(), b"v3".to_vec())]);
    }

    #[tokio::test]
    async fn stale_uid_validity_leaves_other_drafts_alone() {
        let server = server();
        let mut imap = session(&server).await;
        let v1 = save_draft(&mut imap, b"v1", &[]).await.unwrap().saved.unwrap();
        server.change_uid_validity("Drafts").unwrap();
        save_draft(&mut imap, b"other", &[]).await.unwrap();
        save_draft(&mut imap, b"v2", &[v1]).await.unwrap();
        assert_eq!(drafts(&mut imap).await.len(), 3);
    }

    #[tokio::test]
    async fn deleted_draft_leaves_drafts() {
        let server = server();
        let mut imap = session(&server).await;
        let saved = save_draft(&mut imap, b"v1", &[]).await.unwrap().saved.unwrap();
        delete_draft(&mut imap, saved).await.unwrap();
        assert!(drafts(&mut imap).await.is_empty());
    }

    #[tokio::test]
    async fn saving_without_a_drafts_mailbox_is_not_found() {
        let server = FakeServer::new("ada", "secret");
        let err = save_draft(&mut session(&server).await, b"v1", &[])
            .await
            .unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));
    }
}
