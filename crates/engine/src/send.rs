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
    /// A `Network` error means "try again later": no connection, or a transient server reply.
    /// Any other error is final for this message.
    fn send(&mut self, message: &Outgoing) -> impl Future<Output = Result<()>> + Send;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    /// Waiting in the outbox for [`Outbox::flush`].
    Queued,
}

/// A queued message the server refused for good. It has left the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    pub message: Outgoing,
    pub error: Error,
}

/// Mail waiting for the network, oldest first, and sent mail whose Sent copy is still due.
// ponytail: in memory, so a queue is lost on quit; the store (#6) will persist it.
#[derive(Debug)]
pub struct Outbox {
    server_saves_sent: bool,
    pending: VecDeque<Pending>,
}

#[derive(Debug)]
struct Pending {
    message: Outgoing,
    delivered: bool,
}

impl Outbox {
    /// `server_saves_sent`: the server files submitted mail in Sent itself, so no copy is appended.
    pub fn new(server_saves_sent: bool) -> Self {
        Self {
            server_saves_sent,
            pending: VecDeque::new(),
        }
    }

    /// Messages not yet sent, or sent but not yet copied to Sent.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Sends `message` and appends it to Sent, or queues it when offline or behind earlier
    /// queued mail. On an error nothing is queued.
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
        });
        if behind_queued_mail {
            return Ok(Delivery::Queued);
        }
        if let Some(rejected) = self.flush(imap, smtp).await.pop() {
            return Err(rejected.error);
        }
        Ok(if self.has_unsent() {
            Delivery::Queued
        } else {
            Delivery::Sent
        })
    }

    /// Sends the queue in order, then appends each sent message to Sent. Stops sending at the
    /// first `Network` error; Sent copies that fail stay queued for the next flush. Returns the
    /// messages the server refused.
    pub async fn flush(&mut self, imap: &mut impl ImapSession, smtp: &mut impl Transport) -> Vec<Rejected> {
        let mut rejected = Vec::new();
        let mut i = 0;
        while let Some(entry) = self.pending.get_mut(i) {
            if !entry.delivered {
                match smtp.send(&entry.message).await {
                    Ok(()) => entry.delivered = true,
                    Err(Error::Network(_)) => break,
                    Err(error) => {
                        if let Some(entry) = self.pending.remove(i) {
                            rejected.push(Rejected {
                                message: entry.message,
                                error,
                            });
                        }
                        continue;
                    }
                }
            }
            if self.server_saves_sent || copy_to_sent(imap, &entry.message.message).await {
                self.pending.remove(i);
            } else {
                i += 1;
            }
        }
        rejected
    }

    fn has_unsent(&self) -> bool {
        self.pending.iter().any(|p| !p.delivered)
    }
}

/// Whether the message no longer needs a Sent copy.
async fn copy_to_sent(imap: &mut impl ImapSession, message: &[u8]) -> bool {
    let seen = Flags {
        seen: true,
        ..Flags::default()
    };
    match mailbox_with_role(imap, MailboxRole::Sent).await {
        Ok(sent) => imap.append(&sent, message, &seen).await.is_ok(),
        // ponytail: no Sent mailbox means no copy; creating one needs CREATE (RFC 6154 §3).
        Err(Error::NotFound(_)) => true,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeServer, FakeSession};
    use crate::{Uid, UidRange};

    const REFUSED: &str = "nobody@example.org";

    #[derive(Default)]
    struct FakeSmtp {
        offline: bool,
        sent: Vec<Outgoing>,
    }

    impl Transport for FakeSmtp {
        async fn send(&mut self, message: &Outgoing) -> Result<()> {
            if self.offline {
                return Err(Error::Network("connection refused".into()));
            }
            if message.recipients.iter().any(|r| r == REFUSED) {
                return Err(Error::Rejected(format!("550 {REFUSED}: no such user")));
            }
            self.sent.push(message.clone());
            Ok(())
        }
    }

    fn message(subject: &str) -> Outgoing {
        Outgoing {
            from: "ada@example.org".into(),
            recipients: vec!["bob@example.org".into()],
            message: format!("Subject: {subject}\r\n\r\nHi.\r\n").into_bytes(),
        }
    }

    fn refused(subject: &str) -> Outgoing {
        Outgoing {
            recipients: vec![REFUSED.into()],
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
        let mut smtp = FakeSmtp {
            offline: true,
            ..FakeSmtp::default()
        };
        let mut outbox = Outbox::new(false);
        let delivery = outbox
            .send(&mut session(&server).await, &mut smtp, message("a"))
            .await
            .unwrap();
        assert_eq!((delivery, outbox.len()), (Delivery::Queued, 1));
    }

    #[tokio::test]
    async fn queued_message_has_no_sent_copy_yet() {
        let server = server();
        let mut smtp = FakeSmtp {
            offline: true,
            ..FakeSmtp::default()
        };
        let mut outbox = Outbox::new(false);
        outbox
            .send(&mut session(&server).await, &mut smtp, message("a"))
            .await
            .unwrap();
        assert!(sent_folder(&server).await.is_empty());
    }

    #[tokio::test]
    async fn flush_after_reconnect_sends_the_queue_in_order() {
        let server = server();
        let mut imap = session(&server).await;
        let mut smtp = FakeSmtp {
            offline: true,
            ..FakeSmtp::default()
        };
        let mut outbox = Outbox::new(false);
        for subject in ["a", "b"] {
            outbox.send(&mut imap, &mut smtp, message(subject)).await.unwrap();
        }
        smtp.offline = false;
        let rejected = outbox.flush(&mut imap, &mut smtp).await;
        assert_eq!(
            (rejected, smtp.sent, outbox.len()),
            (vec![], vec![message("a"), message("b")], 0)
        );
    }

    #[tokio::test]
    async fn flush_appends_sent_copies() {
        let server = server();
        let mut imap = session(&server).await;
        let mut smtp = FakeSmtp {
            offline: true,
            ..FakeSmtp::default()
        };
        let mut outbox = Outbox::new(false);
        outbox.send(&mut imap, &mut smtp, message("a")).await.unwrap();
        smtp.offline = false;
        outbox.flush(&mut imap, &mut smtp).await;
        assert_eq!(sent_folder(&server).await, [message("a").message]);
    }

    #[tokio::test]
    async fn message_waits_behind_queued_mail() {
        let server = server();
        let mut imap = session(&server).await;
        let mut smtp = FakeSmtp {
            offline: true,
            ..FakeSmtp::default()
        };
        let mut outbox = Outbox::new(false);
        outbox.send(&mut imap, &mut smtp, message("a")).await.unwrap();
        smtp.offline = false;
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
                refused("a"),
            )
            .await
            .unwrap_err();
        assert_eq!(
            (err, outbox.len()),
            (Error::Rejected(format!("550 {REFUSED}: no such user")), 0)
        );
    }

    #[tokio::test]
    async fn flush_returns_refused_mail_and_sends_the_rest() {
        let server = server();
        let mut imap = session(&server).await;
        let mut smtp = FakeSmtp {
            offline: true,
            ..FakeSmtp::default()
        };
        let mut outbox = Outbox::new(false);
        outbox.send(&mut imap, &mut smtp, refused("a")).await.unwrap();
        outbox.send(&mut imap, &mut smtp, message("b")).await.unwrap();
        smtp.offline = false;
        let rejected = outbox.flush(&mut imap, &mut smtp).await;
        let rejected: Vec<_> = rejected.into_iter().map(|r| r.message).collect();
        assert_eq!(
            (rejected, smtp.sent, outbox.len()),
            (vec![refused("a")], vec![message("b")], 0)
        );
    }

    #[tokio::test]
    async fn failed_sent_copy_is_retried_without_resending() {
        let server = server();
        let mut smtp = FakeSmtp::default();
        let mut outbox = Outbox::new(false);
        let mut logged_out = server.session();
        let delivery = outbox
            .send(&mut logged_out, &mut smtp, message("a"))
            .await
            .unwrap();
        assert_eq!((delivery, outbox.len()), (Delivery::Sent, 1));

        outbox.flush(&mut session(&server).await, &mut smtp).await;
        assert_eq!(
            (smtp.sent.len(), outbox.len(), sent_folder(&server).await),
            (1, 0, vec![message("a").message])
        );
    }

    #[tokio::test]
    async fn pending_sent_copy_does_not_hold_back_new_mail() {
        let server = server();
        let mut smtp = FakeSmtp::default();
        let mut outbox = Outbox::new(false);
        let mut logged_out = server.session();
        outbox
            .send(&mut logged_out, &mut smtp, message("a"))
            .await
            .unwrap();
        let delivery = outbox
            .send(&mut logged_out, &mut smtp, message("b"))
            .await
            .unwrap();
        assert_eq!((delivery, smtp.sent.len()), (Delivery::Sent, 2));
    }
}
