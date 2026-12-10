//! A demo account for tests, scripted runs and memory checks: an Inbox of the five corpus
//! newsletters (#12) on top of `count` generated messages, newest first. It has no password, so
//! it never syncs.

use std::time::{Duration, SystemTime};

use engine::{
    Account, AccountId, Address, Envelope, Flags, Identities, Identity, Mailbox, MailboxRole, MessageSummary,
    SyncState, TlsMode, Uid, UidValidity,
};
use mail_store::Store;

const SENDERS: [&str; 16] = [
    "Ada Lovelace",
    "Grace Hopper",
    "Alan Turing",
    "Katherine Johnson",
    "Linus Torvalds",
    "Margaret Hamilton",
    "Dennis Ritchie",
    "Barbara Liskov",
    "Ken Thompson",
    "Frances Allen",
    "Donald Knuth",
    "Radia Perlman",
    "GitHub",
    "Hetzner Billing",
    "Deutsche Bahn",
    "Mailing list: rust-users",
];

const SUBJECTS: [&str; 12] = [
    "Invoice {} for your account",
    "Build {} passed on main",
    "Notes from the planning call ({})",
    "Your order {} has shipped",
    "Ticket {}: login fails on Wayland",
    "Weekly digest, issue {}",
    "Slides for talk {}",
    "Booking confirmation {}",
    "Review of patch {}",
    "Reminder: dentist appointment {}",
    "[rust-users] Thread {}: async traits",
    "Draft agenda {} for Thursday",
];

pub(crate) const BODIES: [&str; 7] = [
    "Thanks, the second option reads better to me.",
    "Attached is the summary we talked about on Tuesday.",
    "Can you take a look before Thursday?",
    "The build finished in 4 minutes with no warnings.",
    "Your receipt and the delivery details are below.",
    "Quick reminder about the change to the schedule.",
    "I think we can ship this once the tests pass.",
];

/// The corpus newsletters the reader renders (#12), newest first.
pub(crate) const NEWSLETTERS: [&[u8]; 5] = [
    include_bytes!("../../mime/tests/corpus/01-newsletter-tables.eml"),
    include_bytes!("../../mime/tests/corpus/29-newsletter-essay.eml"),
    include_bytes!("../../mime/tests/corpus/30-newsletter-receipt.eml"),
    include_bytes!("../../mime/tests/corpus/31-newsletter-release-notes.eml"),
    include_bytes!("../../mime/tests/corpus/32-newsletter-promo-columns.eml"),
];

const MAILBOXES: [(&str, Option<MailboxRole>); 6] = [
    ("INBOX", Some(MailboxRole::Inbox)),
    ("Drafts", Some(MailboxRole::Drafts)),
    ("Sent", Some(MailboxRole::Sent)),
    ("Archive", Some(MailboxRole::Archive)),
    ("Junk", Some(MailboxRole::Junk)),
    ("Trash", Some(MailboxRole::Trash)),
];

const MINUTES_BETWEEN_MESSAGES: u64 = 37;
/// Every tenth generated message answers the one before it, so some threads hold two.
const REPLY_EVERY: usize = 10;

/// Saves the demo account with its mailboxes, and `count` generated messages plus the five
/// newsletters in its Inbox, every third generated one unread. Returns the account.
pub fn seed(store: &mut Store, count: usize) -> mail_store::Result<AccountId> {
    let last = store.accounts()?.iter().map(|account| account.id.0).max();
    let id = AccountId(last.unwrap_or(0) + 1);
    let email = format!("demo{}@example.org", id.0);
    store.save_account(&Account {
        id,
        host: "imap.example.org".into(),
        port: 993,
        tls: TlsMode::Implicit,
        username: email.clone(),
        identities: Identities::new(Identity {
            name: Some("Ada Lovelace".into()),
            email: email.clone(),
            reply_to: None,
            signature: String::new(),
        }),
    })?;
    let total = count + NEWSLETTERS.len();
    let mut inbox = None;
    for (name, role) in MAILBOXES {
        let messages = if role == Some(MailboxRole::Inbox) {
            total
        } else {
            0
        };
        let mailbox = store.save_mailbox(id, &mailbox(name, role, messages))?;
        inbox = inbox.or((role == Some(MailboxRole::Inbox)).then_some(mailbox));
    }
    let inbox = inbox.expect("the demo mailboxes include an Inbox");

    let now = SystemTime::now();
    let generated: Vec<_> = (0..count)
        .map(|index| generated(index, count, now, &email))
        .collect();
    let ids = store.add_messages(inbox, &generated)?;
    for (index, id) in ids.into_iter().enumerate() {
        let body = BODIES[index % BODIES.len()];
        let raw = format!("Content-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n");
        store.set_body(id, raw.as_bytes(), body)?;
    }

    let parsed: Vec<_> = NEWSLETTERS.iter().map(|raw| mail_mime::parse(raw)).collect();
    let newsletters: Vec<_> = parsed
        .iter()
        .enumerate()
        .map(|(index, message)| MessageSummary {
            uid: uid(total - index),
            flags: Flags::default(),
            envelope: Envelope {
                date: Some(now - minutes(index as u64)),
                ..message.envelope.clone()
            },
            modseq: None,
        })
        .collect();
    let ids = store.add_messages(inbox, &newsletters)?;
    for (id, raw) in ids.into_iter().zip(NEWSLETTERS) {
        store.save_body(id, raw)?;
    }
    Ok(id)
}

fn mailbox(name: &str, role: Option<MailboxRole>, messages: usize) -> Mailbox {
    Mailbox {
        name: name.into(),
        delimiter: Some('/'),
        role,
        sync: Some(SyncState {
            uid_validity: UidValidity::new(1).expect("1 is a valid UIDVALIDITY"),
            uid_next: uid(messages + 1),
            message_count: messages as u32,
            highest_modseq: None,
        }),
    }
}

/// Generated message `index`, counted from the newest, of `count`.
fn generated(index: usize, count: usize, now: SystemTime, to: &str) -> MessageSummary {
    let number = count - index;
    let replies = index.is_multiple_of(REPLY_EVERY) && index + 1 < count;
    let subject = if replies {
        format!("Re: {}", subject(index + 1, number - 1))
    } else {
        subject(index, number)
    };
    let previous = || message_id(number - 1);
    MessageSummary {
        uid: uid(number),
        flags: Flags {
            seen: !index.is_multiple_of(3),
            ..Flags::default()
        },
        envelope: Envelope {
            from: vec![Address {
                name: Some(SENDERS[index % SENDERS.len()].into()),
                email: format!("sender{}@example.org", index % SENDERS.len()),
            }],
            to: vec![Address {
                name: None,
                email: to.into(),
            }],
            subject: Some(subject),
            date: Some(now - minutes(10 + index as u64 * MINUTES_BETWEEN_MESSAGES)),
            message_id: Some(message_id(number)),
            in_reply_to: replies.then(previous),
            references: replies.then(previous).into_iter().collect(),
            ..Envelope::default()
        },
        modseq: None,
    }
}

fn subject(index: usize, number: usize) -> String {
    SUBJECTS[index % SUBJECTS.len()].replace("{}", &number.to_string())
}

fn message_id(number: usize) -> String {
    format!("demo-{number}@example.org")
}

fn minutes(minutes: u64) -> Duration {
    Duration::from_secs(minutes * 60)
}

fn uid(number: usize) -> Uid {
    Uid::new(number as u32).expect("demo UIDs start at 1")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded(count: usize) -> (tempfile::TempDir, Store, AccountId) {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(
            &directory.path().join("mail.db"),
            &mail_store::Key::from_bytes([1; 32]),
        )
        .unwrap();
        let account = seed(&mut store, count).unwrap();
        (directory, store, account)
    }

    fn inbox(store: &Store, account: AccountId) -> engine::MailboxId {
        let mailboxes = store.mailboxes(account).unwrap();
        let (id, _) = mailboxes
            .into_iter()
            .find(|(_, mailbox)| mailbox.role == Some(MailboxRole::Inbox))
            .unwrap();
        id
    }

    #[test]
    fn the_newsletters_are_the_newest_threads() {
        let (_directory, store, account) = seeded(20);
        let inbox = inbox(&store, account);
        let threads = store.threads(inbox).unwrap();
        let rows = store.thread_rows(inbox, &threads[..1]).unwrap();
        assert_eq!(
            rows[0].subject.as_deref(),
            Some("Weekly Digest #42 — Rust mail clients")
        );
    }

    #[test]
    fn every_tenth_message_answers_the_one_before() {
        let (_directory, store, account) = seeded(20);
        let threads = store.threads(inbox(&store, account)).unwrap();
        assert_eq!(threads.len(), 5 + 20 - 2);
    }

    #[test]
    fn a_second_seed_adds_a_second_account() {
        let (_directory, mut store, first) = seeded(0);
        let second = seed(&mut store, 0).unwrap();
        assert_eq!((first, second), (AccountId(1), AccountId(2)));
    }
}
