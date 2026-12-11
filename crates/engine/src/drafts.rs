use crate::imap::{delete_messages, mailbox_with_role};
use crate::{Error, Flags, ImapSession, MailboxRole, Result, Uid, UidValidity};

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
    let uid = match already_saved(imap, message, newest_replaced_uid(uid_validity, replaces)).await? {
        Some(uid) => Some(uid),
        None => imap.append(&drafts, message, &flags).await?,
    };
    let current: Vec<SavedDraft> = current_versions(uid_validity, replaces)
        .into_iter()
        .filter(|d| Some(d.uid) != uid)
        .collect();
    let stale = match expunge(imap, &current).await {
        Ok(()) => Vec::new(),
        Err(_) => current,
    };
    Ok(DraftSave {
        saved: uid.map(|uid| SavedDraft { uid_validity, uid }),
        stale,
    })
}

const RETRY_SCAN: usize = 20;
const HEADER_BYTES: u32 = 8 * 1024;

fn newest_replaced_uid(uid_validity: UidValidity, replaces: &[SavedDraft]) -> Option<Uid> {
    current_versions(uid_validity, replaces)
        .iter()
        .map(|d| d.uid)
        .max()
}

/// A save replayed after a dropped connection may have appended already. Finds that copy by
/// Message-ID among the newest drafts, reading only the first [`HEADER_BYTES`] of each.
async fn already_saved(
    imap: &mut impl ImapSession,
    message: &[u8],
    newest_replaced_uid: Option<Uid>,
) -> Result<Option<Uid>> {
    let Some(wanted) = message_id(message) else {
        return Ok(None);
    };
    let uids = imap.list_uids().await?;
    let start = uids.len().saturating_sub(RETRY_SCAN);
    for &uid in &uids[start..] {
        if newest_replaced_uid.is_some_and(|known| uid <= known) {
            continue;
        }
        let head = match imap.fetch_body_chunk(uid, 0, HEADER_BYTES).await {
            Ok(head) => head,
            Err(Error::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        if message_id(&head).as_deref() == Some(wanted.as_str()) {
            return Ok(Some(uid));
        }
    }
    Ok(None)
}

fn message_id(message: &[u8]) -> Option<String> {
    let mut headers: Vec<String> = Vec::new();
    let lines = message
        .split(|&b| b == b'\n')
        .take_while(|l| !l.trim_ascii().is_empty());
    for line in lines {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches('\r');
        match headers.last_mut() {
            Some(last) if line.starts_with([' ', '\t']) => last.push_str(line),
            _ => headers.push(line.to_owned()),
        }
    }
    headers
        .iter()
        .filter_map(|header| {
            let (name, value) = header.split_once(':')?;
            name.eq_ignore_ascii_case("message-id").then(|| {
                value
                    .trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_owned()
            })
        })
        .find(|id| !id.is_empty())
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
    async fn saving_a_message_already_in_drafts_keeps_one_copy() {
        let server = server();
        let mut imap = session(&server).await;
        let message = b"Subject: x\r\nMessage-ID: <a@example.org>\r\n\r\nbody\r\n";
        let first = save_draft(&mut imap, message, &[]).await.unwrap().saved.unwrap();
        let again = save_draft(&mut imap, message, &[]).await.unwrap().saved.unwrap();
        assert_eq!(again, first);
        assert_eq!(drafts(&mut imap).await.len(), 1);
    }

    #[tokio::test]
    async fn retrying_a_replacing_save_that_appended_keeps_one_copy() {
        let server = server();
        let mut imap = session(&server).await;
        let m1 = b"Message-ID: <a@example.org>\r\n\r\nv1";
        let m2 = b"Message-ID: <b@example.org>\r\n\r\nv2";
        let v1 = save_draft(&mut imap, m1, &[]).await.unwrap().saved.unwrap();
        let first = save_draft(&mut imap, m2, &[v1]).await.unwrap().saved.unwrap();
        let again = save_draft(&mut imap, m2, &[v1]).await.unwrap().saved.unwrap();
        assert_eq!(again, first);
        assert_eq!(drafts(&mut imap).await, [(first.uid.get(), m2.to_vec())]);
    }

    #[tokio::test]
    async fn a_retry_finds_its_copy_among_the_newest_of_a_big_drafts_mailbox() {
        let server = server();
        let mut imap = session(&server).await;
        for i in 0..RETRY_SCAN + 5 {
            let other = format!("Message-ID: <o{i}@example.org>\r\n\r\nx");
            save_draft(&mut imap, other.as_bytes(), &[]).await.unwrap();
        }
        let message = b"Message-ID: <a@example.org>\r\n\r\ny";
        let first = save_draft(&mut imap, message, &[]).await.unwrap().saved.unwrap();
        let again = save_draft(&mut imap, message, &[]).await.unwrap().saved.unwrap();
        assert_eq!(again, first);
    }

    #[tokio::test]
    async fn a_retry_does_not_look_past_the_newest_of_a_big_drafts_mailbox() {
        let server = server();
        let mut imap = session(&server).await;
        let message = b"Message-ID: <a@example.org>\r\n\r\ny";
        save_draft(&mut imap, message, &[]).await.unwrap();
        for i in 0..RETRY_SCAN {
            let other = format!("Message-ID: <o{i}@example.org>\r\n\r\nx");
            save_draft(&mut imap, other.as_bytes(), &[]).await.unwrap();
        }
        save_draft(&mut imap, message, &[]).await.unwrap();
        assert_eq!(drafts(&mut imap).await.len(), RETRY_SCAN + 2);
    }

    #[tokio::test]
    async fn a_retry_finds_its_copy_when_the_message_id_is_folded() {
        let server = server();
        let mut imap = session(&server).await;
        let message = b"Message-ID:\r\n <a@example.org>\r\n\r\ny";
        let first = save_draft(&mut imap, message, &[]).await.unwrap().saved.unwrap();
        let again = save_draft(&mut imap, message, &[]).await.unwrap().saved.unwrap();
        assert_eq!(again, first);
        assert_eq!(drafts(&mut imap).await.len(), 1);
    }

    #[tokio::test]
    async fn a_retry_finds_its_copy_of_a_message_bigger_than_the_header_chunk() {
        let server = server();
        let mut imap = session(&server).await;
        let mut message = b"Message-ID: <a@example.org>\r\n\r\n".to_vec();
        message.resize(message.len() + 4 * HEADER_BYTES as usize, b'x');
        let first = save_draft(&mut imap, &message, &[]).await.unwrap().saved.unwrap();
        let again = save_draft(&mut imap, &message, &[]).await.unwrap().saved.unwrap();
        assert_eq!(again, first);
    }

    #[tokio::test]
    async fn a_listed_uid_expunged_before_its_fetch_does_not_lose_the_save() {
        let server = server();
        let mut imap = session(&server).await;
        save_draft(&mut imap, b"Message-ID: <o@example.org>\r\n\r\nx", &[])
            .await
            .unwrap();
        server.fail_next("fetch_body_chunk", Error::NotFound("UID 1".into()));
        let saved = save_draft(&mut imap, b"Message-ID: <a@example.org>\r\n\r\ny", &[])
            .await
            .unwrap();
        assert!(saved.saved.is_some());
        assert_eq!(drafts(&mut imap).await.len(), 2);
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
