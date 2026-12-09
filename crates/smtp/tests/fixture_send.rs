//! Sending, the Sent copy, the offline outbox and drafts against the local fixture (ADR-0007).
//! Until the IMAP crate exists, a minimal blocking IMAP client below stands in for it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use engine::{
    Address, Delivery, Error, FlagUpdate, Flags, IdleEvent, ImapSession, Mailbox, MailboxRole,
    MessageSummary, ModSeq, Outbox, Result, StoreMode, SyncState, TlsMode, Uid, UidRange, UidValidity,
    save_draft,
};
use fixture::{ALICE, Account, BOB, HOST, IMAPS_PORT, SMTPS_PORT};
use mail_mime::{Draft, NewAttachment, ParsedMessage, build_message, parse};
use mail_smtp::{Smtp, SmtpServer, outgoing};
use rustls::{ClientConnection, StreamOwned};

/// One untagged response line, with the literals it carried.
struct Untagged {
    line: String,
    literals: Vec<Vec<u8>>,
}

struct Imap {
    stream: BufReader<StreamOwned<ClientConnection, TcpStream>>,
    tag: u32,
}

impl Imap {
    async fn connect(account: &Account) -> Imap {
        let tcp = TcpStream::connect((HOST, IMAPS_PORT)).expect("connect to fixture");
        tcp.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set timeout");
        let tls = ClientConnection::new(fixture::tls_config(), "localhost".try_into().expect("name"))
            .expect("tls client");
        let mut imap = Imap {
            stream: BufReader::new(StreamOwned::new(tls, tcp)),
            tag: 0,
        };
        imap.read_line().expect("greeting");
        imap.login(account.email, account.password).await.expect("login");
        imap
    }

    fn read_line(&mut self) -> Result<String> {
        let mut line = Vec::new();
        self.stream.read_until(b'\n', &mut line).map_err(network)?;
        if line.is_empty() {
            return Err(Error::Network("connection closed".into()));
        }
        Ok(String::from_utf8_lossy(&line).trim_end().to_owned())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        let stream = self.stream.get_mut();
        stream
            .write_all(bytes)
            .and_then(|()| stream.flush())
            .map_err(network)
    }

    /// Runs `command`, sending `literal` after the server's continuation, and returns the
    /// untagged responses and the tagged OK line.
    fn run(&mut self, command: &str, literal: Option<&[u8]>) -> Result<(Vec<Untagged>, String)> {
        self.tag += 1;
        let tag = format!("a{} ", self.tag);
        self.write(format!("{tag}{command}\r\n").as_bytes())?;
        if let Some(literal) = literal {
            let continuation = self.read_line()?;
            if !continuation.starts_with('+') {
                return Err(Error::Protocol(continuation));
            }
            self.write(&[literal, b"\r\n"].concat())?;
        }
        let mut untagged = Vec::new();
        loop {
            let mut line = self.read_line()?;
            if let Some(status) = line.strip_prefix(&tag) {
                return match status.starts_with("OK") {
                    true => Ok((untagged, status.to_owned())),
                    false => Err(Error::Protocol(format!("{command}: {status}"))),
                };
            }
            let mut literals = Vec::new();
            while let Some(size) = literal_size(&line) {
                let mut bytes = vec![0; size];
                self.stream.read_exact(&mut bytes).map_err(network)?;
                literals.push(bytes);
                line.push_str(&self.read_line()?);
            }
            untagged.push(Untagged { line, literals });
        }
    }

    fn untagged(&mut self, command: &str) -> Result<Vec<Untagged>> {
        Ok(self.run(command, None)?.0)
    }
}

fn network(error: std::io::Error) -> Error {
    Error::Network(error.to_string())
}

/// `N` when `line` ends with the literal marker `{N}` (RFC 9051 §4.3).
fn literal_size(line: &str) -> Option<usize> {
    line.strip_suffix('}')?.rsplit_once('{')?.1.parse().ok()
}

/// The number after `key` in `text`, e.g. `UIDNEXT 7` in `* OK [UIDNEXT 7] predicted`.
fn number_after(text: &str, key: &str) -> Option<u64> {
    let rest = text.split_once(key)?.1.trim_start();
    rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

fn uid_set(uids: &[Uid]) -> String {
    uids.iter()
        .map(|u| u.get().to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn flag_list(flags: &Flags) -> String {
    let system = [
        (flags.seen, "\\Seen"),
        (flags.answered, "\\Answered"),
        (flags.flagged, "\\Flagged"),
        (flags.deleted, "\\Deleted"),
        (flags.draft, "\\Draft"),
    ];
    let names: Vec<&str> = system
        .iter()
        .filter(|(set, _)| *set)
        .map(|(_, name)| *name)
        .chain(flags.keywords.iter().map(String::as_str))
        .collect();
    format!("({})", names.join(" "))
}

fn not_needed<T>() -> Result<T> {
    Err(Error::Protocol("not needed by the send tests".into()))
}

impl ImapSession for Imap {
    async fn login(&mut self, username: &str, password: &str) -> Result<()> {
        self.run(&format!("LOGIN \"{username}\" \"{password}\""), None)
            .map(drop)
    }

    async fn list_mailboxes(&mut self) -> Result<Vec<Mailbox>> {
        let roles = [
            ("\\Sent", MailboxRole::Sent),
            ("\\Drafts", MailboxRole::Drafts),
            ("\\Trash", MailboxRole::Trash),
            ("\\Archive", MailboxRole::Archive),
            ("\\Junk", MailboxRole::Junk),
        ];
        let lines = self.untagged("LIST \"\" \"*\" RETURN (SPECIAL-USE)")?;
        Ok(lines
            .iter()
            .filter_map(|u| {
                let (attributes, rest) = u.line.strip_prefix("* LIST (")?.split_once(')')?;
                let name = rest.trim().split_once(' ')?.1.trim_matches('"').to_owned();
                let role = match name.as_str() {
                    "INBOX" => Some(MailboxRole::Inbox),
                    _ => roles
                        .iter()
                        .find(|(attribute, _)| attributes.split(' ').any(|a| a == *attribute))
                        .map(|(_, role)| *role),
                };
                Some(Mailbox {
                    name,
                    delimiter: Some('/'),
                    role,
                    sync: None,
                })
            })
            .collect())
    }

    async fn select(&mut self, mailbox: &str) -> Result<SyncState> {
        let lines = self.untagged(&format!("SELECT \"{mailbox}\""))?;
        let find = |key: &str| lines.iter().find_map(|u| number_after(&u.line, key));
        let exists = lines
            .iter()
            .find_map(|u| u.line.strip_suffix(" EXISTS")?.strip_prefix("* ")?.parse().ok());
        let missing = || Error::Protocol(format!("SELECT {mailbox}: incomplete reply"));
        Ok(SyncState {
            uid_validity: find("UIDVALIDITY")
                .and_then(|v| UidValidity::new(u32::try_from(v).ok()?))
                .ok_or_else(missing)?,
            uid_next: find("UIDNEXT")
                .and_then(|v| Uid::new(u32::try_from(v).ok()?))
                .ok_or_else(missing)?,
            message_count: exists.ok_or_else(missing)?,
            highest_modseq: find("HIGHESTMODSEQ").and_then(ModSeq::new),
        })
    }

    async fn fetch_summaries(&mut self, _uids: UidRange) -> Result<Vec<MessageSummary>> {
        not_needed()
    }

    async fn fetch_flags_changed_since(&mut self, _modseq: ModSeq) -> Result<Vec<FlagUpdate>> {
        not_needed()
    }

    async fn list_uids(&mut self) -> Result<Vec<Uid>> {
        let lines = self.untagged("UID SEARCH ALL")?;
        Ok(lines
            .iter()
            .filter_map(|u| u.line.strip_prefix("* SEARCH"))
            .flat_map(|uids| uids.split_whitespace().filter_map(|n| Uid::new(n.parse().ok()?)))
            .collect())
    }

    async fn fetch_body_chunk(&mut self, uid: Uid, offset: u64, max_len: u32) -> Result<Vec<u8>> {
        let command = format!("UID FETCH {} BODY.PEEK[]<{offset}.{max_len}>", uid.get());
        let mut lines = self.untagged(&command)?;
        Ok(lines
            .iter_mut()
            .find_map(|u| u.literals.pop())
            .unwrap_or_default())
    }

    async fn store_flags(&mut self, uids: &[Uid], mode: StoreMode, flags: &Flags) -> Result<()> {
        let sign = match mode {
            StoreMode::Add => "+",
            StoreMode::Remove => "-",
            StoreMode::Replace => "",
        };
        let command = format!(
            "UID STORE {} {sign}FLAGS.SILENT {}",
            uid_set(uids),
            flag_list(flags)
        );
        self.run(&command, None).map(drop)
    }

    async fn move_messages(&mut self, _uids: &[Uid], _to: &str) -> Result<()> {
        not_needed()
    }

    async fn expunge(&mut self, uids: &[Uid]) -> Result<()> {
        self.run(&format!("UID EXPUNGE {}", uid_set(uids)), None)
            .map(drop)
    }

    async fn append(&mut self, mailbox: &str, message: &[u8], flags: &Flags) -> Result<Option<Uid>> {
        let command = format!("APPEND \"{mailbox}\" {} {{{}}}", flag_list(flags), message.len());
        let (_, ok) = self.run(&command, Some(message))?;
        let uid = ok.split_once("APPENDUID ").and_then(|(_, rest)| {
            let uid = rest.split_whitespace().nth(1)?.trim_end_matches(']');
            Uid::new(uid.parse().ok()?)
        });
        Ok(uid)
    }

    async fn idle(&mut self, _timeout: Duration) -> Result<IdleEvent> {
        not_needed()
    }
}

fn address(account: &Account) -> Address {
    Address {
        name: None,
        email: account.email.to_owned(),
    }
}

fn smtp(account: &Account, port: u16) -> Smtp {
    let server = SmtpServer {
        host: HOST.into(),
        port,
        tls: TlsMode::Implicit,
        username: account.email.into(),
    };
    Smtp::accepting_any_certificate(&server, account.password).expect("smtp client")
}

fn letter(subject: &str) -> Draft {
    Draft {
        from: address(&ALICE),
        to: vec![address(&BOB)],
        cc: Vec::new(),
        subject: subject.into(),
        text: "The figures are attached.\n".into(),
        in_reply_to: None,
        references: Vec::new(),
        attachments: vec![NewAttachment {
            name: "figures.csv".into(),
            content_type: "text/csv".into(),
            data: b"month,total\njan,3\n".to_vec(),
        }],
    }
}

async fn messages(imap: &mut Imap, mailbox: &str) -> Vec<ParsedMessage> {
    imap.select(mailbox).await.expect("select");
    let mut messages = Vec::new();
    for uid in imap.list_uids().await.expect("uids") {
        let raw = imap.fetch_body_chunk(uid, 0, u32::MAX).await.expect("body");
        messages.push(parse(&raw));
    }
    messages
}

async fn find(imap: &mut Imap, mailbox: &str, subject: &str) -> Option<ParsedMessage> {
    messages(imap, mailbox)
        .await
        .into_iter()
        .find(|m| m.envelope.subject.as_deref() == Some(subject))
}

/// Delivery to the recipient's Inbox is asynchronous on the server.
async fn delivered_to_bob(subject: &str) -> Option<ParsedMessage> {
    let mut bob = Imap::connect(&BOB).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let found = find(&mut bob, "INBOX", subject).await;
        if found.is_some() || Instant::now() > deadline {
            return found;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn attachment_names(message: &ParsedMessage) -> Vec<String> {
    message
        .attachments
        .iter()
        .filter_map(|a| a.name.clone())
        .collect()
}

#[tokio::test]
async fn fixture_bob_receives_alices_message_with_its_attachment() {
    if !fixture::start() {
        return;
    }
    fixture::reset();
    let mut alice = Imap::connect(&ALICE).await;
    let delivery = Outbox::new(false)
        .send(
            &mut alice,
            &mut smtp(&ALICE, SMTPS_PORT),
            outgoing(&letter("Quarterly figures"), &[]),
        )
        .await
        .expect("send");
    let received = delivered_to_bob("Quarterly figures")
        .await
        .expect("in bob's Inbox");
    assert_eq!(
        (delivery, attachment_names(&received)),
        (Delivery::Sent, vec!["figures.csv".to_owned()])
    );
}

#[tokio::test]
async fn fixture_sent_message_is_copied_to_alices_sent() {
    if !fixture::start() {
        return;
    }
    fixture::reset();
    let mut alice = Imap::connect(&ALICE).await;
    let message = outgoing(&letter("Quarterly figures"), &[]);
    Outbox::new(false)
        .send(&mut alice, &mut smtp(&ALICE, SMTPS_PORT), message)
        .await
        .expect("send");
    let copy = find(&mut alice, "Sent Items", "Quarterly figures")
        .await
        .expect("in alice's Sent");
    assert_eq!(attachment_names(&copy), ["figures.csv"]);
}

#[tokio::test]
async fn fixture_mail_queued_offline_is_sent_on_reconnect() {
    if !fixture::start() {
        return;
    }
    fixture::reset();
    let unreachable = std::net::TcpListener::bind((HOST, 0))
        .and_then(|l| l.local_addr())
        .expect("free port")
        .port();
    let mut alice = Imap::connect(&ALICE).await;
    let mut outbox = Outbox::new(false);
    let delivery = outbox
        .send(
            &mut alice,
            &mut smtp(&ALICE, unreachable),
            outgoing(&letter("Written offline"), &[]),
        )
        .await
        .expect("queued");
    assert_eq!(delivery, Delivery::Queued);

    let rejected = outbox.flush(&mut alice, &mut smtp(&ALICE, SMTPS_PORT)).await;
    assert!(rejected.is_empty(), "{rejected:?}");
    assert!(delivered_to_bob("Written offline").await.is_some());
}

#[tokio::test]
async fn fixture_draft_round_trips_and_is_replaced_on_update() {
    if !fixture::start() {
        return;
    }
    fixture::reset();
    let mut alice = Imap::connect(&ALICE).await;
    let mut draft = letter("Plans");
    draft.text = "First thoughts.\n".into();
    let first = save_draft(&mut alice, &build_message(&draft), None)
        .await
        .expect("save");
    draft.text = "Second thoughts.\n".into();
    save_draft(&mut alice, &build_message(&draft), first)
        .await
        .expect("update");

    let drafts = messages(&mut alice, "Drafts").await;
    let texts: Vec<Option<&str>> = drafts.iter().map(|m| m.text.as_deref()).collect();
    assert_eq!(texts, [Some("Second thoughts.\r\n")]);
}
