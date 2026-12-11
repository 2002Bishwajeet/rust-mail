use std::collections::VecDeque;
use std::future::Future;

use crate::imap::mailbox_with_role;
use crate::{Error, Flags, ImapSession, MailboxRole, Result};

/// A message ready for submission: the SMTP envelope and the RFC 5322 bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    /// Envelope sender (MAIL FROM).
    pub from: String,
    /// Every To, Cc and Bcc address (RCPT TO).
    pub recipients: Vec<String>,
    pub message: Vec<u8>,
}

/// Submits mail. Implementations sit behind this trait like [`ImapSession`].
pub trait Transport: Send {
    /// `Network`: the server can't be reached now. `Deferred`: it turned this message away for
    /// now. `Rejected`: it refused this message for good. Any other error, such as `Auth` or
    /// `Busy`, is about the account rather than the message.
    fn send(&mut self, message: &Outgoing) -> impl Future<Output = Result<()>> + Send;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    /// Waiting in the outbox for [`Outbox::flush`].
    Queued,
    /// Waiting in the outbox because the SMTP server is busy; report the error to its
    /// [`Pacing`](crate::Pacing) before the next [`Outbox::flush`].
    Held(Error),
}

/// A message the outbox gave up on. It has left the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub message: Outgoing,
    pub error: Error,
    /// It was sent, and only its copy to Sent was refused.
    pub sent: bool,
}

const MAX_DEFERRALS: u32 = 5;

/// Mail waiting for the network, oldest first, and sent mail whose Sent copy is still due.
// ponytail: in memory, so a queue is lost on quit; the store (#6) will persist it.
#[derive(Debug)]
pub struct Outbox {
    server_saves_sent: bool,
    pending: VecDeque<Pending>,
    rejected: Vec<Rejected>,
}

#[derive(Debug)]
struct Pending {
    message: Outgoing,
    delivered: bool,
    deferrals: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SentCopies {
    Due,
    ServerSaves,
    HeldUntilNextFlush,
}

enum Step {
    Done,
    Keep,
    Offline,
    GiveUp(Error),
    Stop(Error),
}

impl Outbox {
    /// `server_saves_sent`: the server files submitted mail in Sent itself, so no copy is appended.
    pub fn new(server_saves_sent: bool) -> Self {
        Self {
            server_saves_sent,
            pending: VecDeque::new(),
            rejected: Vec::new(),
        }
    }

    /// Messages not yet sent, or sent but not yet copied to Sent.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Messages given up on since the last call: refused, deferred too often, or sent with
    /// their Sent copy refused.
    pub fn take_rejected(&mut self) -> Vec<Rejected> {
        std::mem::take(&mut self.rejected)
    }

    /// Sends `message` and appends it to Sent, or queues it when offline, deferred, turned away
    /// by a busy server ([`Delivery::Held`]) or behind earlier queued mail. On an error, such as
    /// a refused login or a refused message, nothing is queued.
    pub async fn send(
        &mut self,
        imap: &mut impl ImapSession,
        smtp: &mut impl Transport,
        message: Outgoing,
    ) -> Result<Delivery> {
        let behind_queued_mail = self.has_unsent();
        self.pending.push_back(Pending {
            message,
            delivered: false,
            deferrals: 0,
        });
        if behind_queued_mail {
            return Ok(Delivery::Queued);
        }
        let earlier_rejections = self.rejected.len();
        match self.flush(imap, smtp).await {
            Err(error) if error.is_busy() => return Ok(Delivery::Held(error)),
            Err(error) => {
                self.pending.pop_back();
                return Err(error);
            }
            Ok(()) => {}
        }
        if let Some(i) = (earlier_rejections..self.rejected.len()).find(|&i| !self.rejected[i].sent) {
            return Err(self.rejected.remove(i).error);
        }
        Ok(if self.has_unsent() {
            Delivery::Queued
        } else {
            Delivery::Sent
        })
    }

    /// Sends the queue in order, skipping deferred messages, then appends each sent message to
    /// Sent. Stops sending when the server can't be reached. Once a Sent copy fails because the
    /// IMAP server can't be reached or is busy, it and the rest of the Sent copies stay queued
    /// for the next flush. Messages given up on go to [`Outbox::take_rejected`]. An error, such
    /// as a refused login or a busy SMTP server, stops the flush and leaves the rest queued;
    /// report it to the SMTP server's [`Pacing`](crate::Pacing).
    pub async fn flush(&mut self, imap: &mut impl ImapSession, smtp: &mut impl Transport) -> Result<()> {
        let mut sent_copies = if self.server_saves_sent {
            SentCopies::ServerSaves
        } else {
            SentCopies::Due
        };
        let mut i = 0;
        while let Some(entry) = self.pending.get_mut(i) {
            match attempt(imap, smtp, &mut sent_copies, entry).await {
                Step::Done => {
                    self.pending.remove(i);
                }
                Step::Keep => i += 1,
                Step::Offline => break,
                Step::GiveUp(error) => {
                    if let Some(entry) = self.pending.remove(i) {
                        self.rejected.push(Rejected {
                            message: entry.message,
                            error,
                            sent: entry.delivered,
                        });
                    }
                }
                Step::Stop(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn has_unsent(&self) -> bool {
        self.pending.iter().any(|p| !p.delivered)
    }
}

async fn attempt(
    imap: &mut impl ImapSession,
    smtp: &mut impl Transport,
    sent_copies: &mut SentCopies,
    entry: &mut Pending,
) -> Step {
    if !entry.delivered {
        match smtp.send(&entry.message).await {
            Ok(()) => entry.delivered = true,
            Err(Error::Network(_)) => return Step::Offline,
            Err(error @ Error::Deferred(_)) => {
                entry.deferrals += 1;
                return if entry.deferrals < MAX_DEFERRALS {
                    Step::Keep
                } else {
                    Step::GiveUp(error)
                };
            }
            Err(error @ Error::Rejected(_)) => return Step::GiveUp(error),
            Err(error) => return Step::Stop(error),
        }
    }
    match sent_copies {
        SentCopies::ServerSaves => return Step::Done,
        SentCopies::HeldUntilNextFlush => return Step::Keep,
        SentCopies::Due => {}
    }
    match copy_to_sent(imap, &entry.message.message).await {
        Ok(()) => Step::Done,
        Err(error) if matches!(error, Error::Network(_)) || error.is_busy() => {
            *sent_copies = SentCopies::HeldUntilNextFlush;
            Step::Keep
        }
        Err(error) => Step::GiveUp(error),
    }
}

async fn copy_to_sent(imap: &mut impl ImapSession, message: &[u8]) -> Result<()> {
    let seen = Flags {
        seen: true,
        ..Flags::default()
    };
    match mailbox_with_role(imap, MailboxRole::Sent).await {
        Ok(sent) => imap.append(&sent, message, &seen).await.map(drop),
        // ponytail: no Sent mailbox means no copy; creating one needs CREATE (RFC 6154 §3).
        Err(Error::NotFound(_)) => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeServer, FakeSession};
    use crate::{Uid, UidRange};

    const REFUSED: &str = "nobody@example.org";
    const DEFERRED: &str = "crowd@example.org";

    #[derive(Default)]
    struct FakeSmtp {
        failing: Option<Error>,
        sent: Vec<Outgoing>,
    }

    impl Transport for FakeSmtp {
        async fn send(&mut self, message: &Outgoing) -> Result<()> {
            if let Some(error) = &self.failing {
                return Err(error.clone());
            }
            if message.recipients.iter().any(|r| r == REFUSED) {
                return Err(Error::Rejected(format!("550 {REFUSED}: no such user")));
            }
            if message.recipients.iter().any(|r| r == DEFERRED) {
                return Err(Error::Deferred("452 too many recipients".into()));
            }
            self.sent.push(message.clone());
            Ok(())
        }
    }

    fn offline() -> FakeSmtp {
        FakeSmtp {
            failing: Some(Error::Network("connection refused".into())),
            ..FakeSmtp::default()
        }
    }

    fn message(subject: &str) -> Outgoing {
        Outgoing {
            from: "ada@example.org".into(),
            recipients: vec!["bob@example.org".into()],
            message: format!("Subject: {subject}\r\n\r\nHi.\r\n").into_bytes(),
        }
    }

    fn to(recipient: &str, subject: &str) -> Outgoing {
        Outgoing {
            recipients: vec![recipient.into()],
            ..message(subject)
        }
    }

    fn server() -> FakeServer {
        let server = FakeServer::new("ada", "secret");
        server.add_mailbox("Sent", Some(MailboxRole::Sent));
        server
    }

    async fn session(server: &FakeServer) -> FakeSession {
        let mut session = server.session();
        session.login("ada", "secret").await.unwrap();
        session
    }

    async fn mailbox(server: &FakeServer, name: &str) -> Vec<(Flags, Vec<u8>)> {
        let mut session = session(server).await;
        session.select(name).await.unwrap();
        let all = UidRange::new(Uid::new(1).unwrap(), Uid::new(u32::MAX).unwrap()).unwrap();
        let mut messages = Vec::new();
        for summary in session.fetch_summaries(all).await.unwrap() {
            let raw = session.fetch_body_chunk(summary.uid, 0, u32::MAX).await.unwrap();
            messages.push((summary.flags, raw));
        }
        messages
    }

    async fn sent_folder(server: &FakeServer) -> Vec<Vec<u8>> {
        mailbox(server, "Sent")
            .await
            .into_iter()
            .map(|(_, raw)| raw)
            .collect()
    }

    /// An outbox holding `messages`, queued while offline.
    async fn queued(imap: &mut FakeSession, messages: Vec<Outgoing>) -> Outbox {
        let mut outbox = Outbox::new(false);
        for message in messages {
            outbox.send(imap, &mut offline(), message).await.unwrap();
        }
        outbox
    }

    fn messages_of(rejected: &[Rejected]) -> Vec<Outgoing> {
        rejected.iter().map(|r| r.message.clone()).collect()
    }

    #[tokio::test]
    async fn send_submits_the_message() {
        let server = server();
        let mut smtp = FakeSmtp::default();
        let mut outbox = Outbox::new(false);
        let delivery = outbox
            .send(&mut session(&server).await, &mut smtp, message("a"))
            .await
            .unwrap();
        assert_eq!((delivery, smtp.sent), (Delivery::Sent, vec![message("a")]));
    }

    #[tokio::test]
    async fn sent_message_is_appended_to_sent_as_seen() {
        let server = server();
        let mut outbox = Outbox::new(false);
        outbox
            .send(
                &mut session(&server).await,
                &mut FakeSmtp::default(),
                message("a"),
            )
            .await
            .unwrap();
        let seen = Flags {
            seen: true,
            ..Flags::default()
        };
        assert_eq!(mailbox(&server, "Sent").await, [(seen, message("a").message)]);
    }

    #[tokio::test]
    async fn no_sent_copy_when_the_server_saves_one() {
        let server = server();
        let mut outbox = Outbox::new(true);
        outbox
            .send(
                &mut session(&server).await,
                &mut FakeSmtp::default(),
                message("a"),
            )
            .await
            .unwrap();
        assert!(sent_folder(&server).await.is_empty());
    }

    #[tokio::test]
    async fn no_sent_copy_without_a_sent_mailbox() {
        let server = FakeServer::new("ada", "secret");
        let mut outbox = Outbox::new(false);
        let delivery = outbox
            .send(
                &mut session(&server).await,
                &mut FakeSmtp::default(),
                message("a"),
            )
            .await
            .unwrap();
        assert_eq!((delivery, outbox.len()), (Delivery::Sent, 0));
    }

    #[tokio::test]
    async fn sending_offline_queues_the_message() {
        let server = server();
        let mut outbox = Outbox::new(false);
        let delivery = outbox
            .send(&mut session(&server).await, &mut offline(), message("a"))
            .await
            .unwrap();
        assert_eq!((delivery, outbox.len()), (Delivery::Queued, 1));
    }

    #[tokio::test]
    async fn queued_message_has_no_sent_copy_yet() {
        let server = server();
        queued(&mut session(&server).await, vec![message("a")]).await;
        assert!(sent_folder(&server).await.is_empty());
    }

    #[tokio::test]
    async fn flush_after_reconnect_sends_the_queue_in_order() {
        let server = server();
        let mut imap = session(&server).await;
        let mut outbox = queued(&mut imap, vec![message("a"), message("b")]).await;
        let mut smtp = FakeSmtp::default();
        outbox.flush(&mut imap, &mut smtp).await.unwrap();
        assert_eq!(
            (outbox.take_rejected(), smtp.sent, outbox.len()),
            (vec![], vec![message("a"), message("b")], 0)
        );
    }

    #[tokio::test]
    async fn flush_appends_sent_copies() {
        let server = server();
        let mut imap = session(&server).await;
        let mut outbox = queued(&mut imap, vec![message("a")]).await;
        outbox.flush(&mut imap, &mut FakeSmtp::default()).await.unwrap();
        assert_eq!(sent_folder(&server).await, [message("a").message]);
    }

    #[tokio::test]
    async fn message_waits_behind_queued_mail() {
        let server = server();
        let mut imap = session(&server).await;
        let mut outbox = queued(&mut imap, vec![message("a")]).await;
        let mut smtp = FakeSmtp::default();
        let delivery = outbox.send(&mut imap, &mut smtp, message("b")).await.unwrap();
        assert_eq!((delivery, smtp.sent.len()), (Delivery::Queued, 0));
    }

    #[tokio::test]
    async fn refused_message_is_an_error_and_not_queued() {
        let server = server();
        let mut outbox = Outbox::new(false);
        let err = outbox
            .send(
                &mut session(&server).await,
                &mut FakeSmtp::default(),
                to(REFUSED, "a"),
            )
            .await
            .unwrap_err();
        assert_eq!(
            (err, outbox.len(), outbox.take_rejected()),
            (Error::Rejected(format!("550 {REFUSED}: no such user")), 0, vec![])
        );
    }

    #[tokio::test]
    async fn refused_login_on_send_is_an_error_and_not_queued() {
        let server = server();
        let mut smtp = FakeSmtp {
            failing: Some(Error::Auth("535 bad credentials".into())),
            ..FakeSmtp::default()
        };
        let mut outbox = Outbox::new(false);
        let err = outbox
            .send(&mut session(&server).await, &mut smtp, message("a"))
            .await
            .unwrap_err();
        assert_eq!(
            (err, outbox.len()),
            (Error::Auth("535 bad credentials".into()), 0)
        );
    }

    #[tokio::test]
    async fn refused_login_on_flush_keeps_the_queue() {
        let server = server();
        let mut imap = session(&server).await;
        let mut outbox = queued(&mut imap, vec![message("a"), message("b")]).await;
        let mut smtp = FakeSmtp {
            failing: Some(Error::Auth("535 bad credentials".into())),
            ..FakeSmtp::default()
        };
        let err = outbox.flush(&mut imap, &mut smtp).await.unwrap_err();
        assert_eq!(
            (err, outbox.len(), outbox.take_rejected()),
            (Error::Auth("535 bad credentials".into()), 2, vec![])
        );
    }

    #[tokio::test]
    async fn failed_tls_on_flush_keeps_the_queue() {
        let server = server();
        let mut imap = session(&server).await;
        let mut outbox = queued(&mut imap, vec![message("a")]).await;
        let mut smtp = FakeSmtp {
            failing: Some(Error::Protocol("invalid peer certificate".into())),
            ..FakeSmtp::default()
        };
        outbox.flush(&mut imap, &mut smtp).await.unwrap_err();
        smtp.failing = None;
        outbox.flush(&mut imap, &mut smtp).await.unwrap();
        assert_eq!((smtp.sent, outbox.len()), (vec![message("a")], 0));
    }

    #[tokio::test]
    async fn flush_gives_up_refused_mail_and_sends_the_rest() {
        let server = server();
        let mut imap = session(&server).await;
        let mut outbox = queued(&mut imap, vec![to(REFUSED, "a"), message("b")]).await;
        let mut smtp = FakeSmtp::default();
        outbox.flush(&mut imap, &mut smtp).await.unwrap();
        assert_eq!(
            (messages_of(&outbox.take_rejected()), smtp.sent, outbox.len()),
            (vec![to(REFUSED, "a")], vec![message("b")], 0)
        );
    }

    #[tokio::test]
    async fn deferred_message_does_not_hold_back_the_rest() {
        let server = server();
        let mut imap = session(&server).await;
        let mut outbox = queued(&mut imap, vec![to(DEFERRED, "a"), message("b")]).await;
        let mut smtp = FakeSmtp::default();
        outbox.flush(&mut imap, &mut smtp).await.unwrap();
        assert_eq!(
            (smtp.sent, outbox.len(), outbox.take_rejected()),
            (vec![message("b")], 1, vec![])
        );
    }

    #[tokio::test]
    async fn message_deferred_too_often_is_given_up() {
        let server = server();
        let mut imap = session(&server).await;
        let mut outbox = queued(&mut imap, vec![to(DEFERRED, "a")]).await;
        for _ in 0..MAX_DEFERRALS {
            outbox.flush(&mut imap, &mut FakeSmtp::default()).await.unwrap();
        }
        let rejected = outbox.take_rejected();
        assert_eq!(
            (messages_of(&rejected), rejected[0].sent, outbox.len()),
            (vec![to(DEFERRED, "a")], false, 0)
        );
    }

    #[tokio::test]
    async fn failed_sent_copy_is_retried_without_resending() {
        let server = server();
        let mut imap = session(&server).await;
        let mut smtp = FakeSmtp::default();
        let mut outbox = Outbox::new(false);
        server.fail_next("append", Error::Network("connection reset".into()));
        let delivery = outbox.send(&mut imap, &mut smtp, message("a")).await.unwrap();
        assert_eq!((delivery, outbox.len()), (Delivery::Sent, 1));

        outbox.flush(&mut imap, &mut smtp).await.unwrap();
        assert_eq!(
            (smtp.sent.len(), outbox.len(), sent_folder(&server).await),
            (1, 0, vec![message("a").message])
        );
    }

    #[tokio::test]
    async fn sent_copy_turned_away_by_a_busy_server_stays_queued() {
        let busy = [
            Error::TooManyConnections("* BYE Too many simultaneous connections".into()),
            Error::Busy {
                reason: "NO [ALERT] Account exceeded command or bandwidth limits.".into(),
                wait: None,
            },
        ];
        for error in busy {
            let server = server();
            let mut imap = session(&server).await;
            let mut outbox = Outbox::new(false);
            server.fail_next("append", error);
            let delivery = outbox
                .send(&mut imap, &mut FakeSmtp::default(), message("a"))
                .await
                .unwrap();
            assert_eq!(
                (delivery, outbox.len(), outbox.take_rejected()),
                (Delivery::Sent, 1, vec![])
            );
        }
    }

    #[tokio::test]
    async fn a_busy_server_gets_no_more_sent_copies_in_that_flush() {
        let server = server();
        let mut imap = session(&server).await;
        let mut outbox = queued(&mut imap, vec![message("a"), message("b")]).await;
        let mut smtp = FakeSmtp::default();
        server.fail_next(
            "append",
            Error::Busy {
                reason: "NO [ALERT] Account exceeded command or bandwidth limits.".into(),
                wait: None,
            },
        );
        outbox.flush(&mut imap, &mut smtp).await.unwrap();
        assert_eq!(
            (smtp.sent.len(), outbox.len(), sent_folder(&server).await),
            (2, 2, vec![])
        );

        outbox.flush(&mut imap, &mut smtp).await.unwrap();
        assert_eq!(
            (smtp.sent.len(), outbox.len(), sent_folder(&server).await),
            (2, 0, vec![message("a").message, message("b").message])
        );
    }

    #[tokio::test]
    async fn a_busy_smtp_server_stops_the_flush_and_keeps_the_queue() {
        let server = server();
        let mut imap = session(&server).await;
        let mut outbox = queued(&mut imap, vec![message("a"), message("b")]).await;
        let busy = Error::TooManyConnections("421 4.7.0 Too many concurrent SMTP connections".into());
        let mut smtp = FakeSmtp {
            failing: Some(busy.clone()),
            ..FakeSmtp::default()
        };
        let err = outbox.flush(&mut imap, &mut smtp).await.unwrap_err();
        assert_eq!((err, outbox.len(), outbox.take_rejected()), (busy, 2, vec![]));
    }

    #[tokio::test]
    async fn sending_to_a_busy_smtp_server_queues_the_message() {
        let busy = [
            Error::TooManyConnections("421 4.7.0 Too many concurrent SMTP connections".into()),
            Error::Busy {
                reason: "421 4.7.0 Try again later, closing connection.".into(),
                wait: None,
            },
        ];
        for error in busy {
            let server = server();
            let mut smtp = FakeSmtp {
                failing: Some(error.clone()),
                ..FakeSmtp::default()
            };
            let mut outbox = Outbox::new(false);
            let delivery = outbox
                .send(&mut session(&server).await, &mut smtp, message("a"))
                .await;
            assert_eq!(
                (delivery, outbox.len(), outbox.take_rejected()),
                (Ok(Delivery::Held(error.clone())), 1, vec![]),
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn refused_sent_copy_is_given_up() {
        let server = server();
        let mut outbox = Outbox::new(false);
        let over_quota = Error::Protocol("NO [OVERQUOTA] mailbox full".into());
        server.fail_next("append", over_quota.clone());
        let delivery = outbox
            .send(
                &mut session(&server).await,
                &mut FakeSmtp::default(),
                message("a"),
            )
            .await
            .unwrap();
        let expected = Rejected {
            message: message("a"),
            error: over_quota,
            sent: true,
        };
        assert_eq!(
            (delivery, outbox.len(), outbox.take_rejected()),
            (Delivery::Sent, 0, vec![expected])
        );
    }

    #[tokio::test]
    async fn pending_sent_copy_does_not_hold_back_new_mail() {
        let server = server();
        let mut imap = session(&server).await;
        let mut smtp = FakeSmtp::default();
        let mut outbox = Outbox::new(false);
        server.fail_next("list_mailboxes", Error::Network("connection reset".into()));
        outbox.send(&mut imap, &mut smtp, message("a")).await.unwrap();
        let delivery = outbox.send(&mut imap, &mut smtp, message("b")).await.unwrap();
        assert_eq!((delivery, smtp.sent.len()), (Delivery::Sent, 2));
    }
}
