use crate::{
    AccountId, Error, ImapSession, Mailbox, MailboxRole, MessageSummary, Query, Result, Uid, UidValidity,
};

/// How many messages "Search on server" fetches from an account at a time.
pub const SERVER_PAGE: usize = 25;

/// A message a server search found: its header, kept for the session and not stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerHit {
    pub account: AccountId,
    pub mailbox: String,
    pub summary: MessageSummary,
}

/// "Search on server" in one account: the messages the server finds for a query, a page at a
/// time, mailbox by mailbox with the Inbox first and the newest first in each. Trash and Junk
/// are left out. The server is asked [`Query::for_server`], so it finds at least what the query
/// matches.
pub struct ServerSearch {
    account: AccountId,
    query: Query,
    /// Mailboxes still to search, the next one last.
    unsearched: Vec<String>,
    /// UIDs found in the mailbox searched last and not fetched yet, ascending, under its
    /// UIDVALIDITY.
    found: Option<Found>,
}

struct Found {
    mailbox: String,
    uid_validity: UidValidity,
    uids: Vec<Uid>,
}

impl ServerSearch {
    /// Searches `mailboxes`, the account's as stored.
    pub fn new(account: AccountId, query: &Query, mailboxes: &[Mailbox]) -> Self {
        let query = query.for_server();
        let mut searched: Vec<&Mailbox> = mailboxes
            .iter()
            .filter(|m| !matches!(m.role, Some(MailboxRole::Trash | MailboxRole::Junk)))
            .filter(|_| query != Query::Or(Vec::new()))
            .collect();
        searched.sort_by_key(|m| m.role != Some(MailboxRole::Inbox));
        Self {
            account,
            query,
            unsearched: searched.iter().rev().map(|m| m.name.clone()).collect(),
            found: None,
        }
    }

    /// Whether every mailbox is searched and every message found has been returned.
    pub fn is_done(&self) -> bool {
        self.unsearched.is_empty() && self.found.is_none()
    }

    /// Up to [`SERVER_PAGE`] more messages, newest first; none once it is done. A mailbox that
    /// can't be selected is skipped, as are its unfetched messages once its UIDVALIDITY changes.
    pub async fn next_page(&mut self, imap: &mut impl ImapSession) -> Result<Vec<ServerHit>> {
        let mut hits = Vec::new();
        let mut selected = None;
        while hits.len() < SERVER_PAGE {
            let Some(mut found) = self.found.take() else {
                let Some(mailbox) = self.unsearched.pop() else {
                    break;
                };
                let Some(uid_validity) = select(imap, &mailbox).await? else {
                    continue;
                };
                let uids = imap.search(&self.query).await?;
                selected = Some(mailbox.clone());
                self.found = (!uids.is_empty()).then_some(Found {
                    mailbox,
                    uid_validity,
                    uids,
                });
                continue;
            };
            if selected.as_ref() != Some(&found.mailbox) {
                if select(imap, &found.mailbox).await? != Some(found.uid_validity) {
                    continue;
                }
                selected = Some(found.mailbox.clone());
            }
            let page = found
                .uids
                .split_off(found.uids.len().saturating_sub(SERVER_PAGE - hits.len()));
            let summaries = imap.fetch_summaries_of(&page).await?;
            hits.extend(summaries.into_iter().rev().map(|summary| ServerHit {
                account: self.account,
                mailbox: found.mailbox.clone(),
                summary,
            }));
            if !found.uids.is_empty() {
                self.found = Some(found);
            }
        }
        hits.sort_by(|a, b| b.summary.envelope.date.cmp(&a.summary.envelope.date));
        Ok(hits)
    }
}

/// The mailbox's UIDVALIDITY, or `None` when it can't be selected.
async fn select(imap: &mut impl ImapSession, mailbox: &str) -> Result<Option<UidValidity>> {
    match imap.select(mailbox).await {
        Ok(state) => Ok(Some(state.uid_validity)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeServer, FakeSession};

    const ACCOUNT: AccountId = AccountId(1);

    fn mail(from: &str, subject: &str) -> Vec<u8> {
        format!("From: {from}\r\nSubject: {subject}\r\n\r\nSee the invoice.\r\n").into_bytes()
    }

    fn invoice(subject: &str) -> Vec<u8> {
        mail("ada@example.org", subject)
    }

    fn mailbox(name: &str, role: MailboxRole) -> Mailbox {
        Mailbox {
            name: name.into(),
            delimiter: Some('/'),
            role: Some(role),
            sync: None,
        }
    }

    async fn session() -> (FakeServer, FakeSession) {
        let server = FakeServer::new("ada", "secret");
        server.add_mailbox("Archive", Some(MailboxRole::Archive));
        server.add_mailbox("Trash", Some(MailboxRole::Trash));
        let mut session = server.session();
        session.login("ada", "secret").await.unwrap();
        (server, session)
    }

    fn search(query: &str) -> ServerSearch {
        let mailboxes = [
            mailbox("Archive", MailboxRole::Archive),
            mailbox("INBOX", MailboxRole::Inbox),
            mailbox("Trash", MailboxRole::Trash),
        ];
        ServerSearch::new(ACCOUNT, &Query::parse(query), &mailboxes)
    }

    fn subjects(hits: &[ServerHit]) -> Vec<String> {
        hits.iter()
            .map(|hit| {
                let subject = hit.summary.envelope.subject.as_deref().unwrap_or("");
                format!("{} {subject}", hit.mailbox)
            })
            .collect()
    }

    fn numbered(mailbox: &str, label: &str, numbers: std::ops::RangeInclusive<u32>) -> Vec<String> {
        numbers.rev().map(|n| format!("{mailbox} {label} {n}")).collect()
    }

    #[tokio::test]
    async fn pages_hold_25_messages_inbox_first_newest_first() {
        let (server, mut imap) = session().await;
        for n in 1..=20 {
            server.deliver("Archive", &invoice(&format!("old {n}"))).unwrap();
            server.deliver("INBOX", &invoice(&format!("new {n}"))).unwrap();
        }
        let mut search = search("invoice");
        let first = search.next_page(&mut imap).await.unwrap();
        let second = search.next_page(&mut imap).await.unwrap();
        let mut expected_first = numbered("INBOX", "new", 1..=20);
        expected_first.extend(numbered("Archive", "old", 16..=20));
        assert_eq!(
            (subjects(&first), subjects(&second)),
            (expected_first, numbered("Archive", "old", 1..=15))
        );
    }

    #[tokio::test]
    async fn a_finished_search_returns_nothing_more() {
        let (server, mut imap) = session().await;
        server.deliver("INBOX", &invoice("one")).unwrap();
        let mut search = search("invoice");
        let first = search.next_page(&mut imap).await.unwrap().len();
        let done = search.is_done();
        let more = search.next_page(&mut imap).await.unwrap();
        assert_eq!((first, done, more), (1, true, Vec::new()));
    }

    #[tokio::test]
    async fn trash_is_not_searched() {
        let (server, mut imap) = session().await;
        server.deliver("Trash", &invoice("binned")).unwrap();
        let hits = search("invoice").next_page(&mut imap).await.unwrap();
        assert_eq!(hits, []);
    }

    #[tokio::test]
    async fn what_the_server_cannot_check_widens_the_search() {
        let (server, mut imap) = session().await;
        server.deliver("INBOX", &invoice("plain")).unwrap();
        let hits = search("has:attachment invoice")
            .next_page(&mut imap)
            .await
            .unwrap();
        assert_eq!(subjects(&hits), ["INBOX plain"]);
    }

    #[tokio::test]
    async fn the_server_still_narrows_by_what_it_can_check() {
        let (server, mut imap) = session().await;
        server.deliver("INBOX", &invoice("from ada")).unwrap();
        server
            .deliver("INBOX", &mail("bob@example.org", "from bob"))
            .unwrap();
        let hits = search("from:ada").next_page(&mut imap).await.unwrap();
        assert_eq!(subjects(&hits), ["INBOX from ada"]);
    }

    #[tokio::test]
    async fn a_mailbox_that_cannot_be_selected_is_skipped() {
        let (server, mut imap) = session().await;
        server.deliver("Archive", &invoice("kept")).unwrap();
        server.break_mailbox("INBOX", Error::NotFound("INBOX".into()));
        let hits = search("invoice").next_page(&mut imap).await.unwrap();
        assert_eq!(subjects(&hits), ["Archive kept"]);
    }

    #[tokio::test]
    async fn a_renumbered_mailbox_drops_its_unfetched_messages() {
        let (server, mut imap) = session().await;
        for n in 1..=30 {
            server.deliver("INBOX", &invoice(&format!("new {n}"))).unwrap();
        }
        let mut search = search("invoice");
        search.next_page(&mut imap).await.unwrap();
        server.change_uid_validity("INBOX").unwrap();
        let hits = search.next_page(&mut imap).await.unwrap();
        assert_eq!(hits, []);
    }
}
