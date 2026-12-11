use std::num::{NonZeroU32, NonZeroU64};
use std::time::SystemTime;

use crate::Identities;

/// Local identifier of a configured account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountId(pub u64);

/// Local identifier of a stored message, stable across mailboxes and UIDVALIDITY changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MessageId(pub u64);

/// Local identifier of a stored mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MailboxId(pub u64);

/// Local identifier of a conversation thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ThreadId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TlsMode {
    /// TLS from the first byte (IMAPS 993, SMTPS 465).
    Implicit,
    StartTls,
    /// Unencrypted; only for the local test fixture.
    Plain,
}

/// An IMAP/SMTP or POP3/SMTP account. `host`, `port` and `tls` name the incoming server. The
/// password lives in the OS keyring, never here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: AccountId,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub tls: TlsMode,
    pub username: String,
    pub identities: Identities,
}

/// How an account receives mail.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Protocol {
    #[default]
    Imap,
    /// Mail is downloaded from the server's one mailbox into the local Inbox; the account's
    /// other mailboxes are local (SPEC §3.2a).
    Pop3 {
        /// Days after its download at which a message is deleted from the server. `None` leaves
        /// it there (the default); `Some(0)` deletes it as soon as it is stored.
        delete_after_days: Option<u32>,
    },
}

/// IMAP message UID; never zero (RFC 9051 §2.3.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uid(NonZeroU32);

impl Uid {
    pub const fn new(value: u32) -> Option<Self> {
        match NonZeroU32::new(value) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// Mailbox UIDVALIDITY; never zero (RFC 9051 §2.3.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UidValidity(NonZeroU32);

impl UidValidity {
    pub const fn new(value: u32) -> Option<Self> {
        match NonZeroU32::new(value) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    pub const fn get(self) -> u32 {
        self.0.get()
    }
}

/// CONDSTORE mod-sequence; never zero (RFC 7162 §3.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModSeq(NonZeroU64);

impl ModSeq {
    pub const fn new(value: u64) -> Option<Self> {
        match NonZeroU64::new(value) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// An inclusive, non-empty range of UIDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UidRange {
    first: Uid,
    last: Uid,
}

impl UidRange {
    /// `None` when `first > last`.
    pub fn new(first: Uid, last: Uid) -> Option<Self> {
        (first <= last).then_some(Self { first, last })
    }

    pub fn first(self) -> Uid {
        self.first
    }

    pub fn last(self) -> Uid {
        self.last
    }

    pub fn contains(self, uid: Uid) -> bool {
        (self.first..=self.last).contains(&uid)
    }
}

/// Special-use role of a mailbox (RFC 6154), plus the Inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MailboxRole {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Archive,
    Junk,
}

/// What SELECT reports, and what incremental sync compares against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncState {
    pub uid_validity: UidValidity,
    pub uid_next: Uid,
    /// Messages in the mailbox (EXISTS); fewer than cached means some were expunged.
    pub message_count: u32,
    /// `None` when the server lacks CONDSTORE or reports NOMODSEQ.
    pub highest_modseq: Option<ModSeq>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    /// Full hierarchical name, decoded to UTF-8.
    pub name: String,
    pub delimiter: Option<char>,
    pub role: Option<MailboxRole>,
    /// `None` until the mailbox has been selected or STATUSed.
    pub sync: Option<SyncState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub name: Option<String>,
    pub email: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Envelope {
    pub from: Vec<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub subject: Option<String>,
    pub date: Option<SystemTime>,
    /// Message ids here and in `in_reply_to`/`references` are bare, without the `<>` of
    /// RFC 5322 §3.6.4 (`id@host`, not `<id@host>`).
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
}

/// IMAP system flags plus keywords. Keywords compare case-insensitively (RFC 9051 §2.3.2).
#[derive(Debug, Clone, Default)]
pub struct Flags {
    pub seen: bool,
    pub answered: bool,
    pub flagged: bool,
    pub deleted: bool,
    pub draft: bool,
    pub keywords: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreMode {
    Add,
    Remove,
    Replace,
}

impl Flags {
    /// Applies a STORE of `flags` with `mode`; returns whether anything changed.
    pub fn apply(&mut self, mode: StoreMode, flags: &Flags) -> bool {
        let before = self.clone();
        match mode {
            StoreMode::Replace => *self = Flags::default(),
            StoreMode::Add | StoreMode::Remove => {}
        }
        let set = mode != StoreMode::Remove;
        let system = [
            (&mut self.seen, flags.seen),
            (&mut self.answered, flags.answered),
            (&mut self.flagged, flags.flagged),
            (&mut self.deleted, flags.deleted),
            (&mut self.draft, flags.draft),
        ];
        for (mine, requested) in system {
            if requested {
                *mine = set;
            }
        }
        for keyword in &flags.keywords {
            let existing = self.keywords.iter().position(|k| k.eq_ignore_ascii_case(keyword));
            match (set, existing) {
                (true, None) => self.keywords.push(keyword.clone()),
                (false, Some(i)) => {
                    self.keywords.remove(i);
                }
                _ => {}
            }
        }
        *self != before
    }
}

impl PartialEq for Flags {
    fn eq(&self, other: &Flags) -> bool {
        (self.seen, self.answered, self.flagged, self.deleted, self.draft)
            == (
                other.seen,
                other.answered,
                other.flagged,
                other.deleted,
                other.draft,
            )
            && self.keywords.len() == other.keywords.len()
            && self
                .keywords
                .iter()
                .all(|k| other.keywords.iter().any(|o| o.eq_ignore_ascii_case(k)))
    }
}

impl Eq for Flags {}

/// A message as shown in a list: enough to render a row without the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageSummary {
    pub uid: Uid,
    pub flags: Flags,
    pub envelope: Envelope,
    pub modseq: Option<ModSeq>,
}

/// Current flags of one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagUpdate {
    pub uid: Uid,
    pub flags: Flags,
    /// `None` when the server lacks CONDSTORE.
    pub modseq: Option<ModSeq>,
}

/// One part of a message's MIME tree as BODYSTRUCTURE describes it (RFC 9051 §7.5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyPart {
    /// Lower-case MIME type, e.g. `text/plain` or `multipart/alternative`.
    pub content_type: String,
    /// Octets of the part's body in its transfer encoding; 0 for a multipart.
    pub size: u64,
    /// Whether the part is meant to be saved rather than shown: its disposition is `attachment`,
    /// or it has a file name.
    pub attachment: bool,
    /// The parts of a multipart, numbered from 1 in IMAP sections; empty for any other part.
    pub parts: Vec<BodyPart>,
}

/// The size and MIME structure of one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageStructure {
    pub uid: Uid,
    /// RFC822.SIZE: octets of the whole raw message.
    pub size: u64,
    pub body: BodyPart,
}

/// Something to fetch of a message (RFC 9051 §6.4.5).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Section {
    /// The whole raw message.
    Full,
    /// The message header, with the blank line that ends it.
    Header,
    /// The body of a message that isn't multipart.
    Text,
    /// The body of the part at this path, numbered from 1 as in `1.2`.
    Part(Vec<u32>),
    /// The MIME header of the part at this path.
    Mime(Vec<u32>),
}

/// A message stored without its body, which a background fetch should download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WantedBody {
    pub message: MessageId,
    pub uid: Uid,
    /// Background attempts that failed so far.
    pub failures: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uid(n: u32) -> Uid {
        Uid::new(n).unwrap()
    }

    fn keywords(list: &[&str]) -> Flags {
        Flags {
            keywords: list.iter().map(|k| k.to_string()).collect(),
            ..Flags::default()
        }
    }

    #[test]
    fn zero_is_not_a_valid_uid() {
        assert_eq!(Uid::new(0), None);
    }

    #[test]
    fn zero_is_not_a_valid_uid_validity() {
        assert_eq!(UidValidity::new(0), None);
    }

    #[test]
    fn zero_is_not_a_valid_modseq() {
        assert_eq!(ModSeq::new(0), None);
    }

    #[test]
    fn uid_range_rejects_reversed_bounds() {
        assert_eq!(UidRange::new(uid(5), uid(4)), None);
    }

    #[test]
    fn uid_range_is_inclusive() {
        let range = UidRange::new(uid(2), uid(4)).unwrap();
        let inside: Vec<u32> = (1..=5).filter(|&n| range.contains(uid(n))).collect();
        assert_eq!(inside, [2, 3, 4]);
    }

    #[test]
    fn flags_compare_keywords_case_insensitively_in_any_order() {
        assert_eq!(keywords(&["$Later", "$Work"]), keywords(&["$work", "$Later"]));
    }

    #[test]
    fn flags_with_different_keywords_differ() {
        assert_ne!(keywords(&["$Work"]), keywords(&["$Later"]));
    }

    #[test]
    fn adding_a_set_flag_reports_no_change() {
        let mut flags = Flags {
            seen: true,
            ..Flags::default()
        };
        let seen = flags.clone();
        assert!(!flags.apply(StoreMode::Add, &seen));
    }

    #[test]
    fn add_leaves_other_flags_alone() {
        let mut flags = Flags {
            flagged: true,
            ..Flags::default()
        };
        flags.apply(
            StoreMode::Add,
            &Flags {
                seen: true,
                ..Flags::default()
            },
        );
        assert_eq!(
            flags,
            Flags {
                seen: true,
                flagged: true,
                ..Flags::default()
            }
        );
    }

    #[test]
    fn remove_clears_only_named_flags() {
        let mut flags = Flags {
            seen: true,
            flagged: true,
            ..Flags::default()
        };
        flags.apply(
            StoreMode::Remove,
            &Flags {
                seen: true,
                ..Flags::default()
            },
        );
        assert_eq!(
            flags,
            Flags {
                flagged: true,
                ..Flags::default()
            }
        );
    }

    #[test]
    fn replace_drops_unnamed_flags() {
        let mut flags = Flags {
            seen: true,
            keywords: vec!["$Work".into()],
            ..Flags::default()
        };
        let draft = Flags {
            draft: true,
            ..Flags::default()
        };
        flags.apply(StoreMode::Replace, &draft);
        assert_eq!(flags, draft);
    }

    #[test]
    fn keywords_match_case_insensitively() {
        let mut flags = keywords(&["$Work"]);
        assert!(!flags.apply(StoreMode::Add, &keywords(&["$work"])));
    }

    #[test]
    fn removing_a_keyword_ignores_case() {
        let mut flags = keywords(&["$Work", "$Later"]);
        flags.apply(StoreMode::Remove, &keywords(&["$WORK"]));
        assert_eq!(flags, keywords(&["$Later"]));
    }

    #[test]
    fn replacing_with_same_flags_in_other_case_reports_no_change() {
        let mut flags = keywords(&["$Work"]);
        assert!(!flags.apply(StoreMode::Replace, &keywords(&["$WORK"])));
    }
}
