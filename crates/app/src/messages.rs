use std::sync::Arc;

use std::time::{Duration, UNIX_EPOCH};

use engine::{AccountId, MailKey, MailboxId, Query, Searchable, Uid};
use gpui_kit::SharedString;
use mail_mime::SanitizedHtml;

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
    "Re: notes from the planning call ({})",
    "Your order {} has shipped",
    "Ticket {}: login fails on Wayland",
    "Weekly digest, issue {}",
    "Fwd: slides for talk {}",
    "Booking confirmation {}",
    "Re: review of patch {}",
    "Reminder: dentist appointment {}",
    "[rust-users] Thread {}: async traits",
    "Draft agenda {} for Thursday",
];

const SNIPPETS: [&str; 7] = [
    "Thanks, the second option reads better to me.",
    "Attached is the summary we talked about on Tuesday.",
    "Can you take a look before Thursday?",
    "The build finished in 4 minutes with no warnings.",
    "Your receipt and the delivery details are below.",
    "Quick reminder about the change to the schedule.",
    "I think we can ship this once the tests pass.",
];

const MINUTES_BETWEEN_MESSAGES: u32 = 37;
/// The fake inbox's "now": 9 December 2026, 18:00.
const ANCHOR_DAY_OF_YEAR: u32 = 343;
const ANCHOR_MINUTE_OF_DAY: u32 = 18 * 60;
const ANCHOR_UNIX_SECONDS: u64 = 1_796_839_200;
const MONTHS: [(&str, u32); 12] = [
    ("Jan", 31),
    ("Feb", 28),
    ("Mar", 31),
    ("Apr", 30),
    ("May", 31),
    ("Jun", 30),
    ("Jul", 31),
    ("Aug", 31),
    ("Sep", 30),
    ("Oct", 31),
    ("Nov", 30),
    ("Dec", 31),
];

/// The corpus newsletters the reader spike renders (#12), newest first.
const NEWSLETTERS: [&[u8]; 5] = [
    include_bytes!("../../mime/tests/corpus/01-newsletter-tables.eml"),
    include_bytes!("../../mime/tests/corpus/29-newsletter-essay.eml"),
    include_bytes!("../../mime/tests/corpus/30-newsletter-receipt.eml"),
    include_bytes!("../../mime/tests/corpus/31-newsletter-release-notes.eml"),
    include_bytes!("../../mime/tests/corpus/32-newsletter-promo-columns.eml"),
];

/// Where the fake Inbox's messages live, until real data arrives with the store (#13).
pub(crate) const FAKE_INBOX: MailboxId = MailboxId(1);
const FAKE_ACCOUNT: AccountId = AccountId(1);

/// The fake Inbox's message `uid`.
pub(crate) fn fake_key(uid: u64) -> Option<MailKey> {
    Some(MailKey {
        account: FAKE_ACCOUNT,
        mailbox: FAKE_INBOX,
        uid: Uid::new(u32::try_from(uid).ok()?)?,
    })
}

/// A fake message summary for the list spike (#11); real data arrives with the store.
#[derive(Clone)]
pub struct Message {
    pub(crate) uid: u64,
    pub(crate) sender: SharedString,
    pub(crate) subject: SharedString,
    pub(crate) snippet: &'static str,
    pub(crate) unread: bool,
    minutes_ago: u32,
    pub(crate) html: Option<Arc<SanitizedHtml>>,
}

impl Message {
    pub(crate) fn key(&self) -> Option<MailKey> {
        fake_key(self.uid)
    }

    fn searchable(&self) -> Searchable {
        let sent = ANCHOR_UNIX_SECONDS - u64::from(self.minutes_ago) * 60;
        Searchable {
            from: self.sender.to_string(),
            subject: self.subject.to_string(),
            body: self.snippet.to_owned(),
            unread: self.unread,
            date: Some(UNIX_EPOCH + Duration::from_secs(sent)),
            ..Searchable::default()
        }
    }

    /// "18:00" for today, "Dec 8" for earlier days.
    pub(crate) fn date_label(&self) -> SharedString {
        let minutes_since_new_year =
            (ANCHOR_DAY_OF_YEAR - 1) * 24 * 60 + ANCHOR_MINUTE_OF_DAY - self.minutes_ago;
        let day_of_year = minutes_since_new_year / (24 * 60) + 1;
        if day_of_year == ANCHOR_DAY_OF_YEAR {
            let minute_of_day = minutes_since_new_year % (24 * 60);
            return format!("{:02}:{:02}", minute_of_day / 60, minute_of_day % 60).into();
        }
        let mut day = day_of_year;
        for (month, length) in MONTHS {
            if day <= length {
                return format!("{month} {day}").into();
            }
            day -= length;
        }
        unreachable!("the fake inbox stays within one year")
    }
}

/// The `messages` that `query` matches, in order, and whether they are those with any of its
/// words because none had every word. The store's search (#13) ranks that fallback; this fake
/// Inbox keeps it newest first.
pub(crate) fn search(messages: &[Message], query: &Query) -> (Vec<Message>, bool) {
    let matching = |query: &Query| -> Vec<Message> {
        messages
            .iter()
            .filter(|message| query.matches(&message.searchable()))
            .cloned()
            .collect()
    };
    let found = matching(query);
    match query.any_word() {
        Some(any_word) if found.is_empty() => {
            let found = matching(&any_word);
            let any_word = !found.is_empty();
            (found, any_word)
        }
        _ => (found, false),
    }
}

/// `count` deterministic messages, newest first; every third is unread.
pub fn fake_messages(count: usize) -> Vec<Message> {
    (0..count)
        .map(|index| {
            let uid = (count - index) as u64;
            Message {
                uid,
                sender: SENDERS[index % SENDERS.len()].into(),
                subject: SUBJECTS[index % SUBJECTS.len()]
                    .replace("{}", &uid.to_string())
                    .into(),
                snippet: SNIPPETS[index % SNIPPETS.len()],
                unread: index % 3 == 0,
                minutes_ago: index as u32 * MINUTES_BETWEEN_MESSAGES,
                html: None,
            }
        })
        .collect()
}

/// The two oldest messages of the fake Inbox, as sync would report them arriving.
#[cfg(debug_assertions)]
pub(crate) fn demo_mail() -> engine::InboxChange {
    use engine::{Address, InboxChange, NewMail};

    let mail = fake_messages(2)
        .iter()
        .filter_map(|message| {
            let first_name = message
                .sender
                .split(' ')
                .next()
                .unwrap_or_default()
                .to_lowercase();
            Some(NewMail {
                key: message.key()?,
                from: Some(Address {
                    name: Some(message.sender.to_string()),
                    email: format!("{first_name}@example.org"),
                }),
                subject: Some(message.subject.to_string()),
                seen: false,
            })
        })
        .collect();
    InboxChange::Arrived(mail)
}

/// The corpus newsletters as unread messages from "now", numbered on from `first_uid`.
pub fn newsletters(first_uid: u64) -> Vec<Message> {
    NEWSLETTERS
        .iter()
        .zip(first_uid..)
        .map(|(raw, uid)| {
            let message = mail_mime::parse(raw);
            let sender = message
                .envelope
                .from
                .first()
                .map(|from| from.name.clone().unwrap_or_else(|| from.email.clone()));
            Message {
                uid,
                sender: sender.unwrap_or_default().into(),
                subject: message.envelope.subject.clone().unwrap_or_default().into(),
                snippet: "",
                unread: true,
                minutes_ago: 0,
                html: message
                    .html
                    .as_deref()
                    .map(|html| Arc::new(mail_mime::sanitize_html(html, &message.attachments))),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_messages_returns_the_requested_count() {
        assert_eq!(fake_messages(10_000).len(), 10_000);
    }

    #[test]
    fn every_third_message_is_unread() {
        let unread = fake_messages(10_000)
            .iter()
            .filter(|message| message.unread)
            .count();
        assert_eq!(unread, 3_334);
    }

    #[test]
    fn subjects_number_messages_from_the_oldest() {
        let messages = fake_messages(10_000);
        assert_eq!(messages[0].subject, "Invoice 10000 for your account");
        assert_eq!(messages[9_999].subject, "Your order 1 has shipped");
    }

    #[test]
    fn todays_messages_show_the_time() {
        assert_eq!(fake_messages(2)[1].date_label(), "17:23");
    }

    #[test]
    fn newsletters_have_sender_subject_and_html() {
        let newsletters = newsletters(1);
        let first = &newsletters[0];
        assert_eq!(
            (
                newsletters.len(),
                first.sender.as_ref(),
                first.subject.as_ref(),
                newsletters.iter().all(|message| message.html.is_some())
            ),
            (5, "Example News", "Weekly Digest #42 — Rust mail clients", true)
        );
    }

    #[test]
    fn newsletters_number_their_uids_on() {
        let uids: Vec<_> = newsletters(10_001).iter().map(|message| message.uid).collect();
        assert_eq!(uids, [10_001, 10_002, 10_003, 10_004, 10_005]);
    }

    fn found(query: &str) -> (usize, bool) {
        let (messages, any_word) = search(&fake_messages(100), &Query::parse(query));
        (messages.len(), any_word)
    }

    #[test]
    fn search_matches_words_in_the_subject() {
        assert_eq!(found("invoice"), (9, false));
    }

    #[test]
    fn search_with_no_message_having_every_word_shows_those_with_any() {
        assert_eq!(found("invoice shipped"), (18, true));
    }

    #[test]
    fn search_that_finds_nothing_does_not_claim_a_fallback() {
        assert_eq!(found("quarterly zebra"), (0, false));
    }

    #[test]
    fn search_applies_operators() {
        assert_eq!(found("from:ada is:unread"), (3, false));
    }

    #[test]
    fn search_bounds_dates() {
        assert_eq!(found("before:2026-12-09"), (70, false));
    }

    #[test]
    fn older_messages_show_month_and_day() {
        let messages = fake_messages(10_000);
        assert_eq!(messages[100].date_label(), "Dec 7");
        assert_eq!(messages[9_999].date_label(), "Mar 27");
    }
}
