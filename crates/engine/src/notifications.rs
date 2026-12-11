use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::SystemTime;

use crate::{
    AccountId, Address, Error, FlagUpdate, Mailbox, MailboxId, MailboxRole, MessageId, MessageSummary,
    Result, SavedDraft, Uid, UidValidity, WantedBody, sync::LocalStore,
};

/// More new messages than this for one account raise one summary instead of one each.
pub const SUMMARY_OVER: usize = 3;
// ponytail: a fixed cap; the oldest notified mail is forgotten first, so at worst it notifies
// again after a restart.
const MAX_QUEUED: usize = 1000;
const FORMAT: &str = "rust-mail notifications 1";
/// Subjects that header protection puts outside an encrypted message: "[...]" (RFC 9788
/// §4.2.1) and the older "..." of Autocrypt and Enigmail.
const PROTECTED_SUBJECTS: [&str; 2] = ["[...]", "..."];
/// Local parts, without punctuation, of senders that are machines, not people.
// ponytail: guesses from the address; Auto-Submitted (RFC 3834) and List-Id would be exact,
// but sync stores only the envelope.
const AUTOMATED_SENDERS: [&str; 7] = [
    "noreply",
    "donotreply",
    "mailerdaemon",
    "postmaster",
    "bounce",
    "notification",
    "newsletter",
];

/// Where a message is: enough to open it from a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MailKey {
    pub account: AccountId,
    pub mailbox: MailboxId,
    pub uid: Uid,
}

/// A message sync stored in an Inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMail {
    pub key: MailKey,
    pub from: Option<Address>,
    pub subject: Option<String>,
    pub seen: bool,
}

/// What sync changed in an Inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxChange {
    Arrived(Vec<NewMail>),
    /// Read, moved or deleted, here or on another device.
    Gone(Vec<MailKey>),
}

/// One desktop notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AlertId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub id: AlertId,
    pub kind: AlertKind,
    /// Play the new-mail sound: set on the first alert of a batch with mail from a person.
    pub sound: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertKind {
    /// One message. An encrypted message shows only its sender: `subject` is `None`.
    Message {
        key: MailKey,
        from: Option<Address>,
        subject: Option<String>,
        encrypted: bool,
    },
    /// `count` new messages of `account`: more than [`SUMMARY_OVER`] at once, or mail that
    /// arrived before the app stopped and was never shown.
    Summary { account: AccountId, count: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Queued {
    key: MailKey,
    alert: AlertId,
    shown: bool,
}

/// Decides which new Inbox mail raises a notification and which notification to withdraw.
/// Its queue outlives the app ([`Notifier::save`]): mail notifies once, and mail queued but
/// never shown is shown on the next start.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Notifier {
    /// Do not disturb: new mail raises nothing.
    pub quiet: bool,
    queue: VecDeque<Queued>,
    next_alert: u64,
}

impl Notifier {
    /// The alerts for `mail`, queued until [`Notifier::shown`]. Mail already seen, already
    /// queued or landing in `viewing`, the mailbox on screen, raises none.
    pub fn arrived(&mut self, mail: &[NewMail], viewing: Option<MailboxId>) -> Vec<Alert> {
        if self.quiet {
            return Vec::new();
        }
        let fresh: Vec<&NewMail> = mail
            .iter()
            .filter(|m| !m.seen && Some(m.key.mailbox) != viewing && !self.is_queued(m.key))
            .collect();
        let mut accounts: Vec<AccountId> = fresh.iter().map(|m| m.key.account).collect();
        accounts.sort_unstable();
        accounts.dedup();
        let mut alerts = Vec::new();
        for account in accounts {
            let of_account: Vec<&NewMail> = fresh
                .iter()
                .copied()
                .filter(|m| m.key.account == account)
                .collect();
            if of_account.len() > SUMMARY_OVER {
                let id = self.enqueue(of_account.iter().map(|m| m.key));
                alerts.push(alert(
                    id,
                    AlertKind::Summary {
                        account,
                        count: of_account.len(),
                    },
                ));
            } else {
                for mail in of_account {
                    let id = self.enqueue([mail.key]);
                    alerts.push(alert(id, message(mail)));
                }
            }
        }
        if let Some(first) = alerts.first_mut() {
            first.sound = fresh
                .iter()
                .any(|m| m.from.as_ref().is_some_and(|from| !is_automated(from)));
        }
        alerts
    }

    /// Records that `alert` is on screen, so a restart won't show it again. Returns `false`
    /// when its mail went while it was on its way, and it should be closed.
    pub fn shown(&mut self, alert: AlertId) -> bool {
        let mut wanted = false;
        for queued in self.queue.iter_mut().filter(|q| q.alert == alert) {
            queued.shown = true;
            wanted = true;
        }
        wanted
    }

    /// Forgets `gone` mail; returns the alerts left with no mail, which should be closed.
    pub fn withdraw(&mut self, gone: &[MailKey]) -> Vec<AlertId> {
        let gone: HashSet<MailKey> = gone.iter().copied().collect();
        let mut touched: Vec<AlertId> = Vec::new();
        self.queue.retain(|q| {
            let keep = !gone.contains(&q.key);
            if !keep && !touched.contains(&q.alert) {
                touched.push(q.alert);
            }
            keep
        });
        touched.retain(|&alert| !self.queue.iter().any(|q| q.alert == alert));
        touched
    }

    /// The queue and the do-not-disturb setting as text. It names mail by account, mailbox
    /// and UID only: senders and subjects stay in the encrypted store (ADR-0003).
    pub fn save(&self) -> String {
        let mut text = format!("{FORMAT}\nquiet {}\n", u8::from(self.quiet));
        for q in &self.queue {
            let MailKey {
                account,
                mailbox,
                uid,
            } = q.key;
            text += &format!(
                "{} {} {} {} {}\n",
                account.0,
                mailbox.0,
                uid.get(),
                q.alert.0,
                u8::from(q.shown)
            );
        }
        text
    }

    /// Reads what [`Notifier::save`] wrote, skipping anything malformed, and returns the alerts
    /// for mail that was queued but never shown: one summary per account, as its sender and
    /// subject were not saved. Under do not disturb that mail is dropped and raises nothing.
    pub fn load(text: &str) -> (Notifier, Vec<Alert>) {
        let mut notifier = Notifier::default();
        let mut lines = text.lines();
        if lines.next() != Some(FORMAT) {
            return (notifier, Vec::new());
        }
        let mut unshown: Vec<MailKey> = Vec::new();
        for line in lines {
            if let Some(quiet) = line.strip_prefix("quiet ") {
                notifier.quiet = quiet == "1";
            } else if let Some(queued) = parse_queued(line) {
                notifier.next_alert = notifier.next_alert.max(queued.alert.0 + 1);
                if queued.shown {
                    notifier.queue.push_back(queued);
                } else {
                    unshown.push(queued.key);
                }
            }
        }
        if notifier.quiet {
            unshown.clear();
        }
        let mut accounts: Vec<AccountId> = unshown.iter().map(|k| k.account).collect();
        accounts.sort_unstable();
        accounts.dedup();
        let alerts = accounts
            .into_iter()
            .map(|account| {
                let keys: Vec<MailKey> = unshown.iter().copied().filter(|k| k.account == account).collect();
                let count = keys.len();
                alert(notifier.enqueue(keys), AlertKind::Summary { account, count })
            })
            .collect();
        (notifier, alerts)
    }

    fn is_queued(&self, key: MailKey) -> bool {
        self.queue.iter().any(|q| q.key == key)
    }

    fn enqueue(&mut self, keys: impl IntoIterator<Item = MailKey>) -> AlertId {
        let alert = AlertId(self.next_alert);
        self.next_alert += 1;
        for key in keys {
            self.queue.push_back(Queued {
                key,
                alert,
                shown: false,
            });
        }
        while self.queue.len() > MAX_QUEUED {
            self.queue.pop_front();
        }
        alert
    }
}

fn alert(id: AlertId, kind: AlertKind) -> Alert {
    Alert {
        id,
        kind,
        sound: false,
    }
}

fn message(mail: &NewMail) -> AlertKind {
    let encrypted = mail
        .subject
        .as_deref()
        .is_some_and(|s| PROTECTED_SUBJECTS.contains(&s.trim()));
    AlertKind::Message {
        key: mail.key,
        from: mail.from.clone(),
        subject: mail.subject.clone().filter(|_| !encrypted),
        encrypted,
    }
}

/// Whether `address` belongs to a machine rather than a person, such as `no-reply@` or
/// `newsletter@`, judged by its local part.
pub fn is_automated(address: &Address) -> bool {
    let local_part = address.email.split('@').next().unwrap_or_default();
    let letters: String = local_part
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    AUTOMATED_SENDERS
        .iter()
        .any(|automated| letters.starts_with(automated))
}

fn parse_queued(line: &str) -> Option<Queued> {
    let mut fields = line.split(' ').map(str::parse::<u64>);
    let mut next = || fields.next()?.ok();
    let queued = Queued {
        key: MailKey {
            account: AccountId(next()?),
            mailbox: MailboxId(next()?),
            uid: Uid::new(u32::try_from(next()?).ok()?)?,
        },
        alert: AlertId(next()?),
        shown: match next()? {
            0 => false,
            1 => true,
            _ => return None,
        },
    };
    next().is_none().then_some(queued)
}

/// A [`LocalStore`] that tells `on_change` what sync changed in each account's Inbox: new mail,
/// and mail read, moved or deleted on any device.
///
/// Mail is new when its UID is at or past the UIDNEXT of the Inbox's last complete sync. The
/// first sync and a sync after a UIDVALIDITY change report none, and each sync of an Inbox
/// reports its new mail once, when the sync completes. So the history of an Inbox, the mail it
/// held when sync first saw it, never notifies, however long after sync stores it.
pub struct InboxChanges<S, F> {
    store: S,
    on_change: F,
    inboxes: RefCell<HashMap<MailboxId, Inbox>>,
}

struct Inbox {
    account: AccountId,
    name: String,
    synced: Option<(UidValidity, Uid)>,
    arrived: Vec<NewMail>,
}

impl<S: LocalStore, F: FnMut(InboxChange)> InboxChanges<S, F> {
    pub fn new(store: S, on_change: F) -> Self {
        Self {
            store,
            on_change,
            inboxes: RefCell::default(),
        }
    }

    fn note(&self, account: AccountId, id: MailboxId, mailbox: &Mailbox) {
        if mailbox.role != Some(MailboxRole::Inbox) {
            return;
        }
        let mut inboxes = self.inboxes.borrow_mut();
        let inbox = inboxes.entry(id).or_insert_with(|| Inbox {
            account,
            name: mailbox.name.clone(),
            synced: None,
            arrived: Vec::new(),
        });
        if let Some(sync) = mailbox.sync {
            if inbox.synced.is_some_and(|(v, _)| v != sync.uid_validity) {
                inbox.arrived.clear();
            }
            inbox.synced = Some((sync.uid_validity, sync.uid_next));
        }
    }

    /// The Inbox that saving `mailbox` renumbers, dropping its stored messages.
    fn renumbered(&self, account: AccountId, mailbox: &Mailbox) -> Option<MailboxId> {
        let uid_validity = mailbox.sync?.uid_validity;
        self.inboxes
            .borrow()
            .iter()
            .find(|(_, inbox)| inbox.account == account && inbox.name == mailbox.name)
            .filter(|(_, inbox)| inbox.synced.is_some_and(|(v, _)| v != uid_validity))
            .map(|(&id, _)| id)
    }

    fn report_gone(&mut self, mailbox: MailboxId, uids: impl IntoIterator<Item = Uid>) {
        let Some(account) = self.inboxes.borrow().get(&mailbox).map(|i| i.account) else {
            return;
        };
        self.report_gone_from(account, mailbox, uids);
    }

    fn report_gone_from(
        &mut self,
        account: AccountId,
        mailbox: MailboxId,
        uids: impl IntoIterator<Item = Uid>,
    ) {
        let gone: Vec<MailKey> = uids
            .into_iter()
            .map(|uid| MailKey {
                account,
                mailbox,
                uid,
            })
            .collect();
        if !gone.is_empty() {
            (self.on_change)(InboxChange::Gone(gone));
        }
    }
}

impl<S: LocalStore, F: FnMut(InboxChange)> LocalStore for InboxChanges<S, F> {
    fn mailboxes(&self, account: AccountId) -> Result<Vec<(MailboxId, Mailbox)>> {
        let mailboxes = self.store.mailboxes(account)?;
        for (id, mailbox) in &mailboxes {
            self.note(account, *id, mailbox);
        }
        Ok(mailboxes)
    }

    fn save_mailbox(&mut self, account: AccountId, mailbox: &Mailbox) -> Result<MailboxId> {
        let dropped = match self.renumbered(account, mailbox) {
            Some(id) => self.store.known_uids(id)?,
            None => Vec::new(),
        };
        let id = self.store.save_mailbox(account, mailbox)?;
        self.note(account, id, mailbox);
        self.report_gone(id, dropped);
        let arrived = match self.inboxes.borrow_mut().get_mut(&id) {
            Some(inbox) if mailbox.sync.is_some() => std::mem::take(&mut inbox.arrived),
            _ => Vec::new(),
        };
        if !arrived.is_empty() {
            (self.on_change)(InboxChange::Arrived(arrived));
        }
        Ok(id)
    }

    fn remove_mailbox(&mut self, mailbox: MailboxId) -> Result<()> {
        let removed = self.inboxes.borrow_mut().remove(&mailbox);
        let dropped = match removed {
            Some(_) => self.store.known_uids(mailbox)?,
            None => Vec::new(),
        };
        self.store.remove_mailbox(mailbox)?;
        if let Some(inbox) = removed {
            self.report_gone_from(inbox.account, mailbox, dropped);
        }
        Ok(())
    }

    fn known_uids(&self, mailbox: MailboxId) -> Result<Vec<Uid>> {
        self.store.known_uids(mailbox)
    }

    fn history_below(&self, mailbox: MailboxId) -> Result<Option<Uid>> {
        self.store.history_below(mailbox)
    }

    fn set_history_below(&mut self, mailbox: MailboxId, below: Option<Uid>) -> Result<()> {
        self.store.set_history_below(mailbox, below)
    }

    fn add_messages(&mut self, mailbox: MailboxId, messages: &[MessageSummary]) -> Result<()> {
        self.store.add_messages(mailbox, messages)?;
        let mut inboxes = self.inboxes.borrow_mut();
        let Some(inbox) = inboxes.get_mut(&mailbox) else {
            return Ok(());
        };
        let Some((_, uid_next)) = inbox.synced else {
            return Ok(());
        };
        let account = inbox.account;
        inbox
            .arrived
            .extend(messages.iter().filter(|m| m.uid >= uid_next).map(|m| NewMail {
                key: MailKey {
                    account,
                    mailbox,
                    uid: m.uid,
                },
                from: m.envelope.from.first().cloned(),
                subject: m.envelope.subject.clone(),
                seen: m.flags.seen,
            }));
        Ok(())
    }

    fn update_flags(&mut self, mailbox: MailboxId, updates: &[FlagUpdate]) -> Result<()> {
        self.store.update_flags(mailbox, updates)?;
        let read = updates
            .iter()
            .filter(|u| u.flags.seen || u.flags.deleted)
            .map(|u| u.uid);
        self.report_gone(mailbox, read);
        Ok(())
    }

    fn remove_messages(&mut self, mailbox: MailboxId, uids: &[Uid]) -> Result<()> {
        self.store.remove_messages(mailbox, uids)?;
        self.report_gone(mailbox, uids.iter().copied());
        Ok(())
    }

    fn settle_moves(&mut self, mailbox: MailboxId) -> Result<()> {
        self.store.settle_moves(mailbox)
    }

    fn body(&self, message: MessageId) -> Result<Option<Vec<u8>>> {
        self.store.body(message)
    }

    fn copy_of(&self, message: MessageId) -> Result<Option<(Mailbox, Uid)>> {
        self.store.copy_of(message)
    }

    fn save_body(&mut self, message: MessageId, raw: &[u8]) -> Result<()> {
        self.store.save_body(message, raw)
    }

    fn source(&self, message: MessageId) -> Result<Option<Vec<u8>>> {
        self.store.source(message)
    }

    fn save_text_parts(&mut self, message: MessageId, readable: &[u8]) -> Result<()> {
        self.store.save_text_parts(message, readable)
    }

    fn bodies_wanted(&self, mailbox: MailboxId, now: SystemTime, limit: usize) -> Result<Vec<WantedBody>> {
        self.store.bodies_wanted(mailbox, now, limit)
    }

    fn body_failed(&mut self, message: MessageId, failures: u32, retry_at: SystemTime) -> Result<()> {
        self.store.body_failed(message, failures, retry_at)
    }

    fn next_action(&self, account: AccountId) -> Result<Option<crate::Queued>> {
        self.store.next_action(account)
    }

    fn dequeue(&mut self, id: u64) -> Result<()> {
        self.store.dequeue(id)
    }

    fn defer(&mut self, id: u64, deferrals: u32, retry_at: SystemTime) -> Result<()> {
        self.store.defer(id, deferrals, retry_at)
    }

    fn give_up(&mut self, id: u64, error: &Error) -> Result<()> {
        self.store.give_up(id, error)
    }

    fn draft_saved(
        &mut self,
        account: AccountId,
        id: u64,
        draft: u64,
        versions: &[SavedDraft],
    ) -> Result<Vec<SavedDraft>> {
        self.store.draft_saved(account, id, draft, versions)
    }

    fn cancel_draft(&mut self, account: AccountId, draft: u64) -> Result<Vec<SavedDraft>> {
        self.store.cancel_draft(account, draft)
    }

    fn forget_draft(&mut self, account: AccountId, draft: u64) -> Result<()> {
        self.store.forget_draft(account, draft)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeServer;
    use std::future::{pending, ready};

    use crate::{Envelope, Flags, ImapSession as _, Pacing, SyncEvent, sync_account, watch_inbox};

    const ADA: AccountId = AccountId(1);
    const BOB: AccountId = AccountId(2);
    const INBOX: MailboxId = MailboxId(10);

    fn key(account: AccountId, uid: u32) -> MailKey {
        MailKey {
            account,
            mailbox: INBOX,
            uid: Uid::new(uid).unwrap(),
        }
    }

    fn mail(account: AccountId, uid: u32, from: &str, subject: &str) -> NewMail {
        NewMail {
            key: key(account, uid),
            from: Some(Address {
                name: None,
                email: from.into(),
            }),
            subject: Some(subject.into()),
            seen: false,
        }
    }

    fn batch(account: AccountId, uids: std::ops::RangeInclusive<u32>) -> Vec<NewMail> {
        uids.map(|uid| mail(account, uid, "grace@example.org", "Hello"))
            .collect()
    }

    fn kinds(alerts: &[Alert]) -> Vec<AlertKind> {
        alerts.iter().map(|a| a.kind.clone()).collect()
    }

    #[test]
    fn one_new_message_raises_one_alert_with_its_sender_and_subject() {
        let new = mail(ADA, 7, "grace@example.org", "Lunch?");
        let alerts = Notifier::default().arrived(std::slice::from_ref(&new), None);
        assert_eq!(
            kinds(&alerts),
            [AlertKind::Message {
                key: new.key,
                from: new.from,
                subject: Some("Lunch?".into()),
                encrypted: false,
            }]
        );
    }

    #[test]
    fn up_to_three_messages_raise_one_alert_each() {
        assert_eq!(Notifier::default().arrived(&batch(ADA, 1..=3), None).len(), 3);
    }

    #[test]
    fn more_than_three_messages_raise_one_summary() {
        let alerts = Notifier::default().arrived(&batch(ADA, 1..=4), None);
        assert_eq!(
            kinds(&alerts),
            [AlertKind::Summary {
                account: ADA,
                count: 4
            }]
        );
    }

    #[test]
    fn summaries_count_each_account_apart() {
        let mut mail = batch(ADA, 1..=5);
        mail.extend(batch(BOB, 1..=2));
        assert_eq!(Notifier::default().arrived(&mail, None).len(), 3);
    }

    #[test]
    fn mail_already_seen_raises_nothing() {
        let mut new = mail(ADA, 1, "grace@example.org", "Read on the phone");
        new.seen = true;
        assert_eq!(Notifier::default().arrived(&[new], None), []);
    }

    #[test]
    fn mail_landing_in_the_mailbox_on_screen_raises_nothing() {
        assert_eq!(Notifier::default().arrived(&batch(ADA, 1..=2), Some(INBOX)), []);
    }

    #[test]
    fn mail_landing_outside_the_mailbox_on_screen_notifies() {
        let alerts = Notifier::default().arrived(&batch(ADA, 1..=1), Some(MailboxId(99)));
        assert_eq!(alerts.len(), 1);
    }

    #[test]
    fn do_not_disturb_raises_nothing() {
        let mut notifier = Notifier {
            quiet: true,
            ..Notifier::default()
        };
        assert_eq!(notifier.arrived(&batch(ADA, 1..=5), None), []);
    }

    #[test]
    fn mail_notifies_only_once() {
        let mut notifier = Notifier::default();
        notifier.arrived(&batch(ADA, 1..=1), None);
        assert_eq!(notifier.arrived(&batch(ADA, 1..=1), None), []);
    }

    #[test]
    fn mail_from_a_person_sounds_once_per_batch() {
        let alerts = Notifier::default().arrived(&batch(ADA, 1..=3), None);
        let sounds: Vec<bool> = alerts.iter().map(|a| a.sound).collect();
        assert_eq!(sounds, [true, false, false]);
    }

    #[test]
    fn mail_from_machines_is_silent() {
        let mail = [
            mail(ADA, 1, "no-reply@example.org", "Your receipt"),
            mail(ADA, 2, "notifications@github.com", "Build passed"),
            mail(ADA, 3, "MAILER-DAEMON@example.org", "Undelivered"),
        ];
        let alerts = Notifier::default().arrived(&mail, None);
        assert!(alerts.iter().all(|a| !a.sound));
    }

    #[test]
    fn an_encrypted_message_shows_its_sender_but_not_its_subject() {
        let new = mail(ADA, 1, "grace@example.org", "[...]");
        let alerts = Notifier::default().arrived(std::slice::from_ref(&new), None);
        assert_eq!(
            kinds(&alerts),
            [AlertKind::Message {
                key: new.key,
                from: new.from,
                subject: None,
                encrypted: true,
            }]
        );
    }

    #[test]
    fn reading_notified_mail_withdraws_its_alert() {
        let mut notifier = Notifier::default();
        let alerts = notifier.arrived(&batch(ADA, 1..=2), None);
        assert_eq!(notifier.withdraw(&[key(ADA, 2)]), [alerts[1].id]);
    }

    #[test]
    fn a_summary_is_withdrawn_once_all_its_mail_is_gone() {
        let mut notifier = Notifier::default();
        let summary = notifier.arrived(&batch(ADA, 1..=4), None)[0].id;
        let some_read = notifier.withdraw(&[key(ADA, 1), key(ADA, 2), key(ADA, 3)]);
        let all_read = notifier.withdraw(&[key(ADA, 4)]);
        assert_eq!((some_read, all_read), (vec![], vec![summary]));
    }

    #[test]
    fn an_alert_whose_mail_went_before_it_was_shown_is_unwanted() {
        let mut notifier = Notifier::default();
        let alert = notifier.arrived(&batch(ADA, 1..=1), None)[0].id;
        notifier.withdraw(&[key(ADA, 1)]);
        assert!(!notifier.shown(alert));
    }

    #[test]
    fn a_shown_alert_with_mail_left_is_wanted() {
        let mut notifier = Notifier::default();
        let alert = notifier.arrived(&batch(ADA, 1..=1), None)[0].id;
        assert!(notifier.shown(alert));
    }

    #[test]
    fn withdrawing_mail_that_never_notified_closes_nothing() {
        assert_eq!(Notifier::default().withdraw(&[key(ADA, 1)]), []);
    }

    #[test]
    fn mail_shown_before_a_restart_does_not_notify_again() {
        let mut notifier = Notifier::default();
        for alert in notifier.arrived(&batch(ADA, 1..=2), None) {
            notifier.shown(alert.id);
        }
        let (mut restarted, recovered) = Notifier::load(&notifier.save());
        let again = restarted.arrived(&batch(ADA, 1..=2), None);
        assert_eq!((recovered, again), (vec![], vec![]));
    }

    #[test]
    fn mail_queued_but_never_shown_comes_back_as_a_summary_after_a_restart() {
        let mut notifier = Notifier::default();
        notifier.arrived(&batch(ADA, 1..=2), None);
        let (_, recovered) = Notifier::load(&notifier.save());
        assert_eq!(
            kinds(&recovered),
            [AlertKind::Summary {
                account: ADA,
                count: 2
            }]
        );
    }

    #[test]
    fn a_recovered_summary_is_withdrawn_with_its_mail() {
        let mut notifier = Notifier::default();
        notifier.arrived(&batch(ADA, 1..=1), None);
        let (mut restarted, recovered) = Notifier::load(&notifier.save());
        assert_eq!(restarted.withdraw(&[key(ADA, 1)]), [recovered[0].id]);
    }

    #[test]
    fn alerts_after_a_restart_get_new_ids() {
        let mut notifier = Notifier::default();
        let before = notifier.arrived(&batch(ADA, 1..=1), None)[0].id;
        notifier.shown(before);
        let (mut restarted, _) = Notifier::load(&notifier.save());
        let after = restarted.arrived(&batch(ADA, 2..=2), None)[0].id;
        assert!(after > before);
    }

    #[test]
    fn do_not_disturb_survives_a_restart() {
        let notifier = Notifier {
            quiet: true,
            ..Notifier::default()
        };
        assert!(Notifier::load(&notifier.save()).0.quiet);
    }

    #[test]
    fn a_damaged_queue_loads_what_it_can() {
        let text = format!("{FORMAT}\nquiet 1\n1 10 0 3 1\n1 10 5 x 1\n1 10 6 4 1 9\n1 10 7 5 1\n");
        let (mut notifier, _) = Notifier::load(&text);
        assert_eq!(notifier.withdraw(&[key(ADA, 6), key(ADA, 7)]), [AlertId(5)]);
    }

    #[test]
    fn a_queue_in_an_unknown_format_loads_empty() {
        assert_eq!(Notifier::load("quiet 1\n"), (Notifier::default(), vec![]));
    }

    #[test]
    fn the_queue_forgets_the_oldest_mail_past_its_cap() {
        let mut notifier = Notifier::default();
        for uid in 1..=MAX_QUEUED as u32 + 1 {
            notifier.arrived(&batch(ADA, uid..=uid), None);
        }
        assert_eq!(notifier.withdraw(&[key(ADA, 1)]), []);
    }

    #[test]
    fn unshown_mail_saved_under_do_not_disturb_recovers_nothing() {
        let mut notifier = Notifier::default();
        notifier.arrived(&batch(ADA, 1..=2), None);
        notifier.quiet = true;
        assert_eq!(Notifier::load(&notifier.save()).1, []);
    }

    /// Mailboxes with their sync state and the UIDs stored in them.
    #[derive(Default)]
    struct Memory {
        mailboxes: Vec<(Mailbox, Vec<Uid>)>,
        history_below: HashMap<MailboxId, Uid>,
    }

    fn id(index: usize) -> MailboxId {
        MailboxId(INBOX.0 + index as u64)
    }

    fn uids(mailbox: &mut Memory, id: MailboxId) -> &mut Vec<Uid> {
        &mut mailbox.mailboxes[(id.0 - INBOX.0) as usize].1
    }

    impl LocalStore for Memory {
        fn mailboxes(&self, _: AccountId) -> Result<Vec<(MailboxId, Mailbox)>> {
            Ok(self
                .mailboxes
                .iter()
                .enumerate()
                .map(|(index, (mailbox, _))| (id(index), mailbox.clone()))
                .collect())
        }
        fn save_mailbox(&mut self, _: AccountId, mailbox: &Mailbox) -> Result<MailboxId> {
            let Some(index) = self.mailboxes.iter().position(|(m, _)| m.name == mailbox.name) else {
                self.mailboxes.push((mailbox.clone(), Vec::new()));
                return Ok(id(self.mailboxes.len() - 1));
            };
            let (stored, uids) = &mut self.mailboxes[index];
            if let Some(sync) = mailbox.sync {
                if stored.sync.is_some_and(|s| s.uid_validity != sync.uid_validity) {
                    uids.clear();
                }
                stored.sync = Some(sync);
            }
            Ok(id(index))
        }
        fn remove_mailbox(&mut self, mailbox: MailboxId) -> Result<()> {
            uids(self, mailbox).clear();
            Ok(())
        }
        fn known_uids(&self, mailbox: MailboxId) -> Result<Vec<Uid>> {
            Ok(self.mailboxes[(mailbox.0 - INBOX.0) as usize].1.clone())
        }
        fn history_below(&self, mailbox: MailboxId) -> Result<Option<Uid>> {
            Ok(self.history_below.get(&mailbox).copied())
        }
        fn set_history_below(&mut self, mailbox: MailboxId, below: Option<Uid>) -> Result<()> {
            match below {
                Some(below) => self.history_below.insert(mailbox, below),
                None => self.history_below.remove(&mailbox),
            };
            Ok(())
        }
        fn add_messages(&mut self, mailbox: MailboxId, messages: &[MessageSummary]) -> Result<()> {
            let uids = uids(self, mailbox);
            uids.extend(messages.iter().map(|m| m.uid));
            uids.sort_unstable();
            Ok(())
        }
        fn update_flags(&mut self, _: MailboxId, _: &[FlagUpdate]) -> Result<()> {
            Ok(())
        }
        fn remove_messages(&mut self, mailbox: MailboxId, gone: &[Uid]) -> Result<()> {
            uids(self, mailbox).retain(|uid| !gone.contains(uid));
            Ok(())
        }
        fn settle_moves(&mut self, _: MailboxId) -> Result<()> {
            Ok(())
        }
        fn body(&self, _: MessageId) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn copy_of(&self, _: MessageId) -> Result<Option<(Mailbox, Uid)>> {
            Ok(None)
        }
        fn save_body(&mut self, _: MessageId, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn source(&self, _: MessageId) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn save_text_parts(&mut self, _: MessageId, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn bodies_wanted(&self, _: MailboxId, _: SystemTime, _: usize) -> Result<Vec<WantedBody>> {
            Ok(Vec::new())
        }
        fn body_failed(&mut self, _: MessageId, _: u32, _: SystemTime) -> Result<()> {
            Ok(())
        }
        fn next_action(&self, _: AccountId) -> Result<Option<crate::Queued>> {
            Ok(None)
        }
        fn dequeue(&mut self, _: u64) -> Result<()> {
            Ok(())
        }
        fn defer(&mut self, _: u64, _: u32, _: SystemTime) -> Result<()> {
            Ok(())
        }
        fn give_up(&mut self, _: u64, _: &Error) -> Result<()> {
            Ok(())
        }
        fn draft_saved(&mut self, _: AccountId, _: u64, _: u64, _: &[SavedDraft]) -> Result<Vec<SavedDraft>> {
            Ok(Vec::new())
        }
        fn cancel_draft(&mut self, _: AccountId, _: u64) -> Result<Vec<SavedDraft>> {
            Ok(Vec::new())
        }
        fn forget_draft(&mut self, _: AccountId, _: u64) -> Result<()> {
            Ok(())
        }
    }

    fn inbox() -> Mailbox {
        Mailbox {
            name: "INBOX".into(),
            delimiter: Some('/'),
            role: Some(MailboxRole::Inbox),
            sync: None,
        }
    }

    fn flags(seen: bool) -> Flags {
        Flags {
            seen,
            ..Flags::default()
        }
    }

    fn update(uid: u32, seen: bool) -> FlagUpdate {
        FlagUpdate {
            uid: Uid::new(uid).unwrap(),
            flags: flags(seen),
            modseq: None,
        }
    }

    fn changes_after(
        change: impl FnOnce(&mut InboxChanges<Memory, &mut dyn FnMut(InboxChange)>),
    ) -> Vec<InboxChange> {
        let mut changes = Vec::new();
        let mut record = |c| changes.push(c);
        let inbox_holding = |uids: Vec<Uid>| Memory {
            mailboxes: vec![(inbox(), uids)],
            ..Memory::default()
        };
        let three = (1..=3).filter_map(Uid::new).collect();
        let mut store = InboxChanges::new(inbox_holding(three), &mut record as &mut dyn FnMut(InboxChange));
        store.mailboxes(ADA).unwrap();
        change(&mut store);
        drop(store);
        changes
    }

    const LUNCH: &[u8] = b"From: Grace <grace@example.org>\r\nSubject: Lunch?\r\n\r\nHi\r\n";

    /// Syncs `server` into `store` and returns what the Inbox reported.
    async fn sync(server: &FakeServer, store: &mut Memory) -> Vec<InboxChange> {
        let mut imap = server.session();
        imap.login("ada", "secret").await.unwrap();
        let mut changes = Vec::new();
        let mut inbox = InboxChanges::new(std::mem::take(store), |c| changes.push(c));
        sync_account(&mut imap, &mut inbox, ADA, drop).await.unwrap();
        *store = inbox.store;
        changes
    }

    fn arrived(changes: &[InboxChange]) -> Vec<Vec<Uid>> {
        changes
            .iter()
            .filter_map(|change| match change {
                InboxChange::Arrived(mail) => Some(mail.iter().map(|m| m.key.uid).collect()),
                InboxChange::Gone(_) => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn the_first_sync_reports_no_new_mail() {
        let server = FakeServer::new("ada", "secret");
        server.deliver("INBOX", LUNCH).unwrap();
        assert_eq!(sync(&server, &mut Memory::default()).await, []);
    }

    #[tokio::test]
    async fn new_inbox_mail_from_sync_is_reported() {
        let server = FakeServer::new("ada", "secret");
        let mut store = Memory::default();
        sync(&server, &mut store).await;
        server.deliver("INBOX", LUNCH).unwrap();
        let grace = Address {
            name: Some("Grace".into()),
            email: "grace@example.org".into(),
        };
        assert_eq!(
            sync(&server, &mut store).await,
            [InboxChange::Arrived(vec![NewMail {
                key: key(ADA, 1),
                from: Some(grace),
                subject: Some("Lunch?".into()),
                seen: false,
            }])]
        );
    }

    #[tokio::test]
    async fn new_mail_fetched_in_several_chunks_is_reported_once() {
        let server = FakeServer::new("ada", "secret");
        let mut store = Memory::default();
        sync(&server, &mut store).await;
        for _ in 0..250 {
            server.deliver("INBOX", LUNCH).unwrap();
        }
        let changes = sync(&server, &mut store).await;
        let reported = arrived(&changes);
        assert_eq!(reported.iter().map(Vec::len).collect::<Vec<_>>(), [250]);
        let mut notifier = Notifier::default();
        let InboxChange::Arrived(mail) = &changes[0] else {
            unreachable!()
        };
        assert_eq!(
            kinds(&notifier.arrived(mail, None)),
            [AlertKind::Summary {
                account: ADA,
                count: 250
            }]
        );
    }

    #[tokio::test]
    async fn a_new_uidvalidity_reports_no_new_mail_and_withdraws_the_old() {
        let server = FakeServer::new("ada", "secret");
        let mut store = Memory::default();
        sync(&server, &mut store).await;
        server.deliver("INBOX", LUNCH).unwrap();
        sync(&server, &mut store).await;
        server.deliver("INBOX", LUNCH).unwrap();
        server.change_uid_validity("INBOX").unwrap();
        assert_eq!(
            sync(&server, &mut store).await,
            [InboxChange::Gone(vec![key(ADA, 1)])]
        );
    }

    #[tokio::test]
    async fn inbox_history_never_notifies_while_mail_arriving_during_its_backfill_does() {
        let server = FakeServer::new("ada", "secret");
        for _ in 0..450 {
            server.deliver("INBOX", LUNCH).unwrap();
        }
        let mut attempts = 0;
        let connect = || {
            attempts += 1;
            let mut imap = server.session();
            async move {
                match attempts {
                    1 => imap.login("ada", "secret").await.map(|()| imap),
                    _ => Err(Error::Auth("stop the test".into())),
                }
            }
        };
        let on_event = |event: SyncEvent| match event {
            SyncEvent::Progress { done: 200, .. } => {
                server.deliver("INBOX", LUNCH).unwrap();
            }
            SyncEvent::Watching => server.fail_next("idle", Error::Network("reset".into())),
            _ => {}
        };
        let mut changes = Vec::new();
        let mut inbox = InboxChanges::new(Memory::default(), |c| changes.push(c));
        watch_inbox(
            connect,
            |_| ready(()),
            pending,
            &mut Pacing::default(),
            &mut inbox,
            ADA,
            on_event,
        )
        .await;
        drop(inbox);
        assert_eq!(arrived(&changes), [vec![Uid::new(451).unwrap()]]);
    }

    #[tokio::test]
    async fn inbox_history_left_by_an_interrupted_first_sync_never_notifies() {
        let server = FakeServer::new("ada", "secret");
        for _ in 0..450 {
            server.deliver("INBOX", LUNCH).unwrap();
        }
        let mut imap = server.session();
        imap.login("ada", "secret").await.unwrap();
        let mut store = Memory::default();
        let interrupt = |_| server.fail_next("fetch_summaries", Error::Network("reset".into()));
        let interrupted = sync_account(&mut imap, &mut store, ADA, interrupt).await;
        assert!(interrupted.is_err());
        assert_eq!(sync(&server, &mut store).await, []);
    }

    #[test]
    fn removing_the_inbox_reports_its_mail_gone() {
        let changes = changes_after(|store| store.remove_mailbox(INBOX).unwrap());
        assert_eq!(
            changes,
            [InboxChange::Gone(vec![key(ADA, 1), key(ADA, 2), key(ADA, 3)])]
        );
    }

    #[test]
    fn mail_added_outside_the_inbox_is_not_reported() {
        let archive = Mailbox {
            name: "Archive".into(),
            role: Some(MailboxRole::Archive),
            ..inbox()
        };
        let message = MessageSummary {
            uid: Uid::new(1).unwrap(),
            flags: flags(false),
            envelope: Envelope::default(),
            modseq: None,
        };
        let changes = changes_after(|store| {
            let archive = store.save_mailbox(ADA, &archive).unwrap();
            store.add_messages(archive, &[message]).unwrap();
        });
        assert_eq!(changes, []);
    }

    #[test]
    fn inbox_mail_read_elsewhere_is_reported_gone() {
        let changes = changes_after(|store| {
            store
                .update_flags(INBOX, &[update(1, true), update(2, false)])
                .unwrap();
        });
        assert_eq!(changes, [InboxChange::Gone(vec![key(ADA, 1)])]);
    }

    #[test]
    fn flag_changes_that_leave_mail_unread_report_nothing() {
        let changes = changes_after(|store| store.update_flags(INBOX, &[update(1, false)]).unwrap());
        assert_eq!(changes, []);
    }

    #[test]
    fn inbox_mail_moved_or_deleted_elsewhere_is_reported_gone() {
        let changes = changes_after(|store| store.remove_messages(INBOX, &[Uid::new(3).unwrap()]).unwrap());
        assert_eq!(changes, [InboxChange::Gone(vec![key(ADA, 3)])]);
    }
}
