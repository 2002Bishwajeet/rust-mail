//! An in-memory IMAP server for tests, enabled by the `testing` feature.

use std::cell::Cell;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mail_parser::{MessageParser, MessagePart};

use crate::{
    Address, BodyPart, Envelope, Error, FlagUpdate, Flags, IdleEvent, ImapSession, Mailbox, MailboxRole,
    MessageStructure, MessageSummary, ModSeq, Query, Result, Searchable, Section, StoreMode, SyncState, Uid,
    UidRange, UidValidity,
};

const DELIMITER: char = '/';

thread_local! {
    static SKIPPED: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

/// The clock the watcher reads in tests: real time, plus what [`advance_clock`] skipped on this
/// thread.
pub(crate) struct Clock;

impl Clock {
    pub(crate) fn now() -> Instant {
        Instant::now() + SKIPPED.get()
    }
}

/// Moves the clock the watcher reads on this thread forward by `by`, as if that much time passed.
pub fn advance_clock(by: Duration) {
    SKIPPED.set(SKIPPED.get() + by);
}

type Hook = Box<dyn FnOnce() + Send>;

/// Shared mailbox state; every [`FakeSession`] from one server sees the same mail. It offers
/// CONDSTORE, QRESYNC and IDLE until told otherwise.
///
/// Envelopes are parsed from the appended bytes, From/To/Cc/Subject/Message-ID/
/// In-Reply-To/References only, with `date` left `None`. `search` runs [`Query::matches`] on the
/// first From and To address, the subject, the text after the headers and the flags. `idle`
/// never waits, so `wake` goes unused: it reports `Changed` if the selected mailbox changed since
/// the last `select` or `idle`, else `TimedOut`. BODYSTRUCTURE and sections come from parsing the
/// appended bytes.
#[derive(Clone)]
pub struct FakeServer {
    state: Arc<Mutex<State>>,
}

struct State {
    username: String,
    password: String,
    mailboxes: Vec<FakeMailbox>,
    failures: Vec<(&'static str, Error)>,
    broken: Vec<(String, Error)>,
    unreadable: Vec<(String, Uid)>,
    fetched: Vec<UidRange>,
    flags_fetched: Vec<UidRange>,
    section_fetches: Vec<Vec<Uid>>,
    after: Vec<(&'static str, Hook)>,
    opened: Vec<String>,
    idle_timeouts: Vec<Duration>,
    condstore: bool,
    qresync: bool,
    idle: bool,
}

struct FakeMailbox {
    name: String,
    role: Option<MailboxRole>,
    uid_validity: u32,
    uid_next: u32,
    highest_modseq: u64,
    messages: Vec<FakeMessage>,
    /// UID and mod-sequence of each expunged message, for QRESYNC.
    expunged: Vec<(u32, u64)>,
}

struct FakeMessage {
    uid: u32,
    flags: Flags,
    modseq: u64,
    raw: Vec<u8>,
}

impl FakeServer {
    /// A server with one account and an empty `INBOX`.
    pub fn new(username: &str, password: &str) -> Self {
        let server = Self {
            state: Arc::new(Mutex::new(State {
                username: username.to_owned(),
                password: password.to_owned(),
                mailboxes: Vec::new(),
                failures: Vec::new(),
                broken: Vec::new(),
                unreadable: Vec::new(),
                fetched: Vec::new(),
                flags_fetched: Vec::new(),
                section_fetches: Vec::new(),
                after: Vec::new(),
                opened: Vec::new(),
                idle_timeouts: Vec::new(),
                condstore: true,
                qresync: true,
                idle: true,
            })),
        };
        server.add_mailbox("INBOX", Some(MailboxRole::Inbox));
        server
    }

    pub fn add_mailbox(&self, name: &str, role: Option<MailboxRole>) {
        self.lock().mailboxes.push(FakeMailbox {
            name: name.to_owned(),
            role,
            uid_validity: 1,
            uid_next: 1,
            highest_modseq: 1,
            messages: Vec::new(),
            expunged: Vec::new(),
        });
    }

    /// Drops QRESYNC: `select_qresync` reports no vanished UIDs.
    pub fn without_qresync(&self) {
        self.lock().qresync = false;
    }

    /// Drops CONDSTORE and QRESYNC: no mod-sequences, and CHANGEDSINCE fails.
    pub fn without_condstore(&self) {
        let mut state = self.lock();
        state.condstore = false;
        state.qresync = false;
    }

    /// Drops IDLE: `can_idle` is false and `idle` fails as a server answering BAD would.
    pub fn without_idle(&self) {
        self.lock().idle = false;
    }

    /// Makes every select of `mailbox` fail with `error`, as for a mailbox the server can't open.
    pub fn break_mailbox(&self, mailbox: &str, error: Error) {
        self.lock().broken.push((mailbox.to_owned(), error));
    }

    /// Makes every `fetch_structures` and `fetch_sections` that includes `uid` of `mailbox`
    /// fail as an answer that can't be read would; `fetch_body_chunk` still works.
    pub fn break_message(&self, mailbox: &str, uid: Uid) {
        self.lock().unreadable.push((mailbox.to_owned(), uid));
    }

    /// The UIDs of each `fetch_sections` since the last call.
    pub fn take_section_fetches(&self) -> Vec<Vec<Uid>> {
        std::mem::take(&mut self.lock().section_fetches)
    }

    /// Runs `hook` once, as soon as the next `command` (`"fetch_structures"`,
    /// `"fetch_sections"` or `"append"`) of any session has answered, as another connection would between two
    /// fetches.
    pub fn after_next(&self, command: &'static str, hook: impl FnOnce() + Send + 'static) {
        self.lock().after.push((command, Box::new(hook)));
    }

    fn run_hook(&self, command: &str) {
        let hook = {
            let mut state = self.lock();
            let at = state.after.iter().position(|(c, _)| *c == command);
            at.map(|i| state.after.remove(i).1)
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    /// The ranges `fetch_summaries` was asked for since the last call.
    pub fn take_fetched(&self) -> Vec<UidRange> {
        std::mem::take(&mut self.lock().fetched)
    }

    /// The ranges `fetch_flags` was asked for since the last call.
    pub fn take_flags_fetched(&self) -> Vec<UidRange> {
        std::mem::take(&mut self.lock().flags_fetched)
    }

    /// The mailboxes sessions selected since the last call, in order.
    pub fn take_opened(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().opened)
    }

    /// The timeouts sessions asked `idle` for since the last call.
    pub fn take_idle_timeouts(&self) -> Vec<Duration> {
        std::mem::take(&mut self.lock().idle_timeouts)
    }

    /// Delivers `raw` to `mailbox` as new mail, without a session.
    pub fn deliver(&self, mailbox: &str, raw: &[u8]) -> Result<Uid> {
        Ok(self
            .lock()
            .mailbox_mut(mailbox)?
            .deliver(raw.to_vec(), Flags::default()))
    }

    /// Expunges `uid` from `mailbox`, without a session.
    pub fn expunge(&self, mailbox: &str, uid: Uid) -> Result<()> {
        self.lock()
            .mailbox_mut(mailbox)?
            .expunge_where(|m| m.uid == uid.get());
        Ok(())
    }

    /// Renumbers the mailbox as a server does after a rebuild: new UIDVALIDITY, UIDs from 1.
    pub fn change_uid_validity(&self, mailbox: &str) -> Result<()> {
        let mut state = self.lock();
        let mailbox = state.mailbox_mut(mailbox)?;
        mailbox.uid_validity += 1;
        mailbox.uid_next = 1;
        mailbox.expunged.clear();
        for message in &mut mailbox.messages {
            message.uid = mailbox.uid_next;
            mailbox.uid_next += 1;
        }
        Ok(())
    }

    /// Makes the next call of `command`, an [`ImapSession`] method name such as `"append"`,
    /// from any session fail with `error`.
    pub fn fail_next(&self, command: &'static str, error: Error) {
        self.lock().failures.push((command, error));
    }

    fn injected_failure(&self, command: &str) -> Result<()> {
        let mut state = self.lock();
        match state.failures.iter().position(|(c, _)| *c == command) {
            Some(i) => Err(state.failures.remove(i).1),
            None => Ok(()),
        }
    }

    pub fn session(&self) -> FakeSession {
        FakeSession {
            server: self.clone(),
            logged_in: false,
            selected: None,
            seen_modseq: 0,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl State {
    fn mailbox_mut(&mut self, name: &str) -> Result<&mut FakeMailbox> {
        self.mailboxes
            .iter_mut()
            .find(|m| m.name == name)
            .ok_or_else(|| Error::NotFound(format!("mailbox {name}")))
    }
}

impl FakeMailbox {
    fn bump_modseq(&mut self) -> u64 {
        self.highest_modseq += 1;
        self.highest_modseq
    }

    fn deliver(&mut self, raw: Vec<u8>, flags: Flags) -> Uid {
        let uid = self.uid_next;
        self.uid_next += 1;
        let modseq = self.bump_modseq();
        self.messages.push(FakeMessage {
            uid,
            flags,
            modseq,
            raw,
        });
        uid_of(uid)
    }

    fn expunge_where(&mut self, gone: impl Fn(&FakeMessage) -> bool) -> Vec<FakeMessage> {
        let (removed, kept): (Vec<FakeMessage>, Vec<FakeMessage>) =
            std::mem::take(&mut self.messages).into_iter().partition(gone);
        self.messages = kept;
        if !removed.is_empty() {
            let modseq = self.bump_modseq();
            self.expunged.extend(removed.iter().map(|m| (m.uid, modseq)));
        }
        removed
    }

    fn sync_state(&self, condstore: bool) -> SyncState {
        SyncState {
            uid_validity: UidValidity::new(self.uid_validity)
                .unwrap_or_else(|| unreachable!("fake UIDVALIDITY starts at 1")),
            uid_next: uid_of(self.uid_next),
            message_count: u32::try_from(self.messages.len())
                .unwrap_or_else(|_| unreachable!("fake mailboxes are small")),
            highest_modseq: condstore.then(|| modseq_of(self.highest_modseq)),
        }
    }
}

fn uid_of(value: u32) -> Uid {
    Uid::new(value).unwrap_or_else(|| unreachable!("fake UIDs start at 1"))
}

fn modseq_of(value: u64) -> ModSeq {
    ModSeq::new(value).unwrap_or_else(|| unreachable!("fake mod-sequences start at 1"))
}

pub struct FakeSession {
    server: FakeServer,
    logged_in: bool,
    selected: Option<String>,
    seen_modseq: u64,
}

impl FakeSession {
    fn authenticated(&self) -> Result<MutexGuard<'_, State>> {
        if self.logged_in {
            Ok(self.server.lock())
        } else {
            Err(Error::Protocol("not logged in".into()))
        }
    }

    fn with_selected<T>(&self, f: impl FnOnce(&mut FakeMailbox) -> T) -> Result<T> {
        let mut state = self.authenticated()?;
        let name = self
            .selected
            .as_deref()
            .ok_or_else(|| Error::Protocol("no mailbox selected".into()))?;
        Ok(f(state.mailbox_mut(name)?))
    }

    /// The raw messages among `uids`, after failing if one of them is unreadable.
    fn raw_messages(&self, uids: &[Uid]) -> Result<Vec<(Uid, Vec<u8>)>> {
        let selected = self.selected.clone().unwrap_or_default();
        let unreadable = self
            .server
            .lock()
            .unreadable
            .iter()
            .any(|(mailbox, uid)| *mailbox == selected && uids.contains(uid));
        if unreadable {
            return Err(Error::Protocol("FETCH response did not decode".into()));
        }
        self.with_selected(|mailbox| {
            mailbox
                .messages
                .iter()
                .filter(|m| uids.contains(&uid_of(m.uid)))
                .map(|m| (uid_of(m.uid), m.raw.clone()))
                .collect()
        })
    }

    fn flag_updates(&self, wanted: impl Fn(&FakeMessage) -> bool) -> Result<Vec<FlagUpdate>> {
        let condstore = self.server.lock().condstore;
        self.with_selected(|mailbox| {
            mailbox
                .messages
                .iter()
                .filter(|m| wanted(m))
                .map(|m| FlagUpdate {
                    uid: uid_of(m.uid),
                    flags: m.flags.clone(),
                    modseq: condstore.then(|| modseq_of(m.modseq)),
                })
                .collect()
        })
    }
}

impl ImapSession for FakeSession {
    async fn login(&mut self, username: &str, password: &str) -> Result<()> {
        self.server.injected_failure("login")?;
        let state = self.server.lock();
        if state.username != username || state.password != password {
            return Err(Error::Auth("invalid credentials".into()));
        }
        drop(state);
        self.logged_in = true;
        Ok(())
    }

    async fn list_mailboxes(&mut self) -> Result<Vec<Mailbox>> {
        self.server.injected_failure("list_mailboxes")?;
        let state = self.authenticated()?;
        Ok(state
            .mailboxes
            .iter()
            .map(|m| Mailbox {
                name: m.name.clone(),
                delimiter: Some(DELIMITER),
                role: m.role,
                sync: None,
            })
            .collect())
    }

    async fn select(&mut self, mailbox: &str) -> Result<SyncState> {
        self.server.injected_failure("select")?;
        drop(self.authenticated()?);
        self.selected = None;
        let mut state = self.authenticated()?;
        if let Some((_, error)) = state.broken.iter().find(|(name, _)| name == mailbox) {
            return Err(error.clone());
        }
        let condstore = state.condstore;
        let selected = state.mailbox_mut(mailbox)?;
        let (sync, seen_modseq) = (selected.sync_state(condstore), selected.highest_modseq);
        state.opened.push(mailbox.to_owned());
        drop(state);
        self.selected = Some(mailbox.to_owned());
        self.seen_modseq = seen_modseq;
        Ok(sync)
    }

    async fn status(&mut self, mailbox: &str) -> Result<SyncState> {
        self.server.injected_failure("status")?;
        let mut state = self.authenticated()?;
        let condstore = state.condstore;
        Ok(state.mailbox_mut(mailbox)?.sync_state(condstore))
    }

    async fn select_qresync(
        &mut self,
        mailbox: &str,
        uid_validity: UidValidity,
        modseq: ModSeq,
    ) -> Result<(SyncState, Option<Vec<UidRange>>)> {
        let sync = self.select(mailbox).await?;
        if !self.server.lock().qresync {
            return Ok((sync, None));
        }
        let vanished = match sync.uid_validity == uid_validity {
            true => self.with_selected(|mailbox| {
                mailbox
                    .expunged
                    .iter()
                    .filter(|(_, expunged_at)| *expunged_at > modseq.get())
                    .filter_map(|&(uid, _)| UidRange::new(uid_of(uid), uid_of(uid)))
                    .collect()
            })?,
            false => Vec::new(),
        };
        Ok((sync, Some(vanished)))
    }

    async fn fetch_summaries(&mut self, uids: UidRange) -> Result<Vec<MessageSummary>> {
        self.server.injected_failure("fetch_summaries")?;
        let condstore = {
            let mut state = self.server.lock();
            state.fetched.push(uids);
            state.condstore
        };
        self.with_selected(|mailbox| {
            mailbox
                .messages
                .iter()
                .filter(|m| uids.contains(uid_of(m.uid)))
                .map(|m| MessageSummary {
                    uid: uid_of(m.uid),
                    flags: m.flags.clone(),
                    envelope: parse_envelope(&m.raw),
                    modseq: condstore.then(|| modseq_of(m.modseq)),
                })
                .collect()
        })
    }

    async fn fetch_summaries_of(&mut self, uids: &[Uid]) -> Result<Vec<MessageSummary>> {
        self.server.injected_failure("fetch_summaries_of")?;
        let condstore = self.server.lock().condstore;
        self.with_selected(|mailbox| {
            mailbox
                .messages
                .iter()
                .filter(|m| uids.contains(&uid_of(m.uid)))
                .map(|m| MessageSummary {
                    uid: uid_of(m.uid),
                    flags: m.flags.clone(),
                    envelope: parse_envelope(&m.raw),
                    modseq: condstore.then(|| modseq_of(m.modseq)),
                })
                .collect()
        })
    }

    async fn search(&mut self, query: &Query) -> Result<Vec<Uid>> {
        self.server.injected_failure("search")?;
        self.with_selected(|mailbox| {
            mailbox
                .messages
                .iter()
                .filter(|m| query.matches(&searchable(&m.raw, parse_envelope(&m.raw), &m.flags)))
                .map(|m| uid_of(m.uid))
                .collect()
        })
    }

    async fn fetch_flags(&mut self, uids: UidRange) -> Result<Vec<FlagUpdate>> {
        self.server.injected_failure("fetch_flags")?;
        self.server.lock().flags_fetched.push(uids);
        self.flag_updates(|m| uids.contains(uid_of(m.uid)))
    }

    async fn fetch_flags_changed_since(&mut self, modseq: ModSeq) -> Result<Vec<FlagUpdate>> {
        self.server.injected_failure("fetch_flags_changed_since")?;
        if !self.server.lock().condstore {
            return Err(Error::Protocol("server lacks CONDSTORE".into()));
        }
        self.flag_updates(|m| m.modseq > modseq.get())
    }

    async fn list_uids(&mut self) -> Result<Vec<Uid>> {
        self.server.injected_failure("list_uids")?;
        self.with_selected(|mailbox| mailbox.messages.iter().map(|m| uid_of(m.uid)).collect())
    }

    async fn fetch_body_chunk(&mut self, uid: Uid, offset: u64, max_len: u32) -> Result<Vec<u8>> {
        self.server.injected_failure("fetch_body_chunk")?;
        self.with_selected(|mailbox| {
            mailbox.messages.iter().find(|m| m.uid == uid.get()).map(|m| {
                let start = usize::try_from(offset).map_or(m.raw.len(), |o| o.min(m.raw.len()));
                let end = start.saturating_add(max_len as usize).min(m.raw.len());
                m.raw[start..end].to_vec()
            })
        })?
        .ok_or_else(|| Error::NotFound(format!("UID {}", uid.get())))
    }

    async fn fetch_structures(&mut self, uids: &[Uid]) -> Result<Vec<MessageStructure>> {
        self.server.injected_failure("fetch_structures")?;
        let fetched = self.raw_messages(uids).map(|messages| {
            messages
                .into_iter()
                .map(|(uid, raw)| MessageStructure {
                    uid,
                    size: raw.len() as u64,
                    body: MessageParser::new()
                        .parse(&raw)
                        .map_or_else(|| text_part(raw.len()), |m| body_part(m.root_part())),
                })
                .collect()
        });
        self.server.run_hook("fetch_structures");
        fetched
    }

    async fn fetch_sections(
        &mut self,
        uids: &[Uid],
        sections: &[Section],
    ) -> Result<Vec<(Uid, Vec<Vec<u8>>)>> {
        self.server.injected_failure("fetch_sections")?;
        self.server.lock().section_fetches.push(uids.to_vec());
        let fetched = self.raw_messages(uids).and_then(|messages| {
            messages
                .into_iter()
                .map(|(uid, raw)| {
                    let parts = sections.iter().map(|s| section(&raw, s)).collect::<Option<_>>();
                    Ok((
                        uid,
                        parts.ok_or_else(|| Error::Protocol("no such section".into()))?,
                    ))
                })
                .collect()
        });
        self.server.run_hook("fetch_sections");
        fetched
    }

    async fn store_flags(&mut self, uids: &[Uid], mode: StoreMode, flags: &Flags) -> Result<()> {
        self.server.injected_failure("store_flags")?;
        self.with_selected(|mailbox| {
            let mut modseq = mailbox.highest_modseq;
            for message in &mut mailbox.messages {
                if uids.contains(&uid_of(message.uid)) && message.flags.apply(mode, flags) {
                    modseq += 1;
                    message.modseq = modseq;
                }
            }
            mailbox.highest_modseq = modseq;
        })
    }

    async fn move_messages(&mut self, uids: &[Uid], to: &str) -> Result<()> {
        self.server.injected_failure("move_messages")?;
        let source = self
            .selected
            .clone()
            .ok_or_else(|| Error::Protocol("no mailbox selected".into()))?;
        let mut state = self.authenticated()?;
        state.mailbox_mut(to)?;
        let moved = state
            .mailbox_mut(&source)?
            .expunge_where(|m| uids.contains(&uid_of(m.uid)));
        let dest = state.mailbox_mut(to)?;
        for message in moved {
            dest.deliver(message.raw, message.flags);
        }
        Ok(())
    }

    async fn expunge(&mut self, uids: &[Uid]) -> Result<()> {
        self.server.injected_failure("expunge")?;
        self.with_selected(|mailbox| {
            mailbox.expunge_where(|m| m.flags.deleted && uids.contains(&uid_of(m.uid)));
        })
    }

    async fn append(&mut self, mailbox: &str, message: &[u8], flags: &Flags) -> Result<Option<Uid>> {
        self.server.injected_failure("append")?;
        let uid = self
            .authenticated()?
            .mailbox_mut(mailbox)?
            .deliver(message.to_vec(), flags.clone());
        self.server.run_hook("append");
        Ok(Some(uid))
    }

    fn can_idle(&self) -> bool {
        self.server.lock().idle
    }

    async fn idle(&mut self, timeout: Duration, _wake: impl Future<Output = ()> + Send) -> Result<IdleEvent> {
        self.server.lock().idle_timeouts.push(timeout);
        self.server.injected_failure("idle")?;
        if !self.can_idle() {
            return Err(Error::Protocol("IDLE: unknown command".into()));
        }
        let current = self.with_selected(|mailbox| mailbox.highest_modseq)?;
        let changed = current != self.seen_modseq;
        self.seen_modseq = current;
        Ok(if changed {
            IdleEvent::Changed
        } else {
            IdleEvent::TimedOut
        })
    }
}

fn parse_envelope(raw: &[u8]) -> Envelope {
    let text = String::from_utf8_lossy(raw);
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text.lines().take_while(|l| !l.is_empty()) {
        match (line.starts_with([' ', '\t']), headers.last_mut()) {
            (true, Some((_, value))) => {
                value.push(' ');
                value.push_str(line.trim());
            }
            _ => {
                if let Some((name, value)) = line.split_once(':') {
                    headers.push((name.trim().to_owned(), value.trim().to_owned()));
                }
            }
        }
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    Envelope {
        from: parse_addresses(header("From")),
        to: parse_addresses(header("To")),
        cc: parse_addresses(header("Cc")),
        subject: header("Subject"),
        date: None,
        message_id: header("Message-ID").map(|v| bare_id(&v)),
        in_reply_to: header("In-Reply-To").map(|v| bare_id(&v)),
        references: header("References")
            .map(|v| v.split_whitespace().map(bare_id).collect())
            .unwrap_or_default(),
    }
}

fn searchable(raw: &[u8], envelope: Envelope, flags: &Flags) -> Searchable {
    let first_email = |addresses: Vec<Address>| addresses.into_iter().next().map(|a| a.email);
    Searchable {
        from: first_email(envelope.from).unwrap_or_default(),
        to: first_email(envelope.to).unwrap_or_default(),
        subject: envelope.subject.unwrap_or_default(),
        body: std::str::from_utf8(raw)
            .ok()
            .and_then(|text| text.split_once("\r\n\r\n"))
            .map_or_else(String::new, |(_, body)| body.to_owned()),
        unread: !flags.seen,
        starred: flags.flagged,
        has_attachment: false,
        date: envelope.date,
    }
}

fn text_part(size: usize) -> BodyPart {
    BodyPart {
        content_type: "text/plain".into(),
        size: size as u64,
        attachment: false,
        parts: Vec::new(),
    }
}

fn body_part(part: MessagePart) -> BodyPart {
    let content_type = part.content_type().map_or_else(
        || "text/plain".to_owned(),
        |t| format!("{}/{}", t.ctype(), t.subtype().unwrap_or_default()).to_ascii_lowercase(),
    );
    let attachment = part.attachment_name().is_some()
        || part
            .content_disposition()
            .is_some_and(|d| d.ctype().eq_ignore_ascii_case("attachment"));
    let parts: Vec<BodyPart> = part.children().map(body_part).collect();
    BodyPart {
        content_type,
        size: if parts.is_empty() {
            part.raw_body().len() as u64
        } else {
            0
        },
        attachment,
        parts,
    }
}

fn section(raw: &[u8], section: &Section) -> Option<Vec<u8>> {
    let message = MessageParser::new().parse(raw)?;
    let root = message.root_part();
    let at = |path: &[u32]| match (root.is_multipart(), path) {
        (false, [1]) => Some(root),
        _ => path
            .iter()
            .try_fold(root, |part, &n| part.children().nth(n.checked_sub(1)? as usize)),
    };
    Some(match section {
        Section::Full => raw.to_vec(),
        Section::Header => root.raw_headers().to_vec(),
        Section::Text => root.raw_body().to_vec(),
        Section::Part(path) => at(path)?.raw_body().to_vec(),
        Section::Mime(path) => at(path)?.raw_headers().to_vec(),
    })
}

fn bare_id(id: &str) -> String {
    id.trim().trim_start_matches('<').trim_end_matches('>').to_owned()
}

fn parse_addresses(value: Option<String>) -> Vec<Address> {
    let Some(value) = value else {
        return Vec::new();
    };
    value
        .split(',')
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(|a| match a.rsplit_once('<') {
            Some((name, email)) => {
                let name = name.trim().trim_matches('"');
                Address {
                    name: (!name.is_empty()).then(|| name.to_owned()),
                    email: email.trim_end_matches('>').trim().to_owned(),
                }
            }
            None => Address {
                name: None,
                email: a.to_owned(),
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use super::*;

    const RAW: &[u8] = b"From: \"Ada Lovelace\" <ada@example.org>\r\n\
To: bob@example.org, Carol <carol@example.org>\r\n\
Subject: Engines\r\n\
\tand notes\r\n\
Message-ID: <1@example.org>\r\n\
In-Reply-To: <0@example.org>\r\n\
References: <a@example.org> <0@example.org>\r\n\
\r\n\
Hello.\r\n";

    fn uid(n: u32) -> Uid {
        Uid::new(n).unwrap()
    }

    fn all() -> UidRange {
        UidRange::new(uid(1), uid(u32::MAX)).unwrap()
    }

    fn seen() -> Flags {
        Flags {
            seen: true,
            ..Flags::default()
        }
    }

    async fn body(session: &mut FakeSession, uid: Uid) -> Vec<u8> {
        let mut body = Vec::new();
        loop {
            let chunk = session.fetch_body_chunk(uid, body.len() as u64, 7).await.unwrap();
            if chunk.is_empty() {
                return body;
            }
            body.extend(chunk);
        }
    }

    async fn logged_in(server: &FakeServer) -> FakeSession {
        let mut session = server.session();
        session.login("ada", "secret").await.unwrap();
        session
    }

    async fn inbox_with_one_message() -> (FakeServer, FakeSession, SyncState) {
        let server = FakeServer::new("ada", "secret");
        let mut session = logged_in(&server).await;
        session.append("INBOX", RAW, &Flags::default()).await.unwrap();
        let state = session.select("INBOX").await.unwrap();
        (server, session, state)
    }

    #[tokio::test]
    async fn wrong_password_is_an_auth_error() {
        let server = FakeServer::new("ada", "secret");
        let err = server.session().login("ada", "nope").await.unwrap_err();
        assert!(matches!(err, Error::Auth(_)));
    }

    #[tokio::test]
    async fn injected_failure_fails_only_the_next_command() {
        let server = FakeServer::new("ada", "secret");
        let mut session = logged_in(&server).await;
        server.fail_next("append", Error::Network("reset".into()));
        let failed = session.append("INBOX", RAW, &Flags::default()).await;
        let retried = session.append("INBOX", RAW, &Flags::default()).await;
        assert_eq!(
            (failed, retried.is_ok()),
            (Err(Error::Network("reset".into())), true)
        );
    }

    #[tokio::test]
    async fn commands_before_login_are_protocol_errors() {
        let server = FakeServer::new("ada", "secret");
        let err = server.session().select("INBOX").await.unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
    }

    #[tokio::test]
    async fn selecting_an_unknown_mailbox_is_not_found() {
        let server = FakeServer::new("ada", "secret");
        let err = logged_in(&server).await.select("Nope").await.unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));
    }

    #[tokio::test]
    async fn lists_mailboxes_with_roles() {
        let server = FakeServer::new("ada", "secret");
        server.add_mailbox("Sent", Some(MailboxRole::Sent));
        let mailboxes = logged_in(&server).await.list_mailboxes().await.unwrap();
        let roles: Vec<_> = mailboxes.iter().map(|m| (m.name.as_str(), m.role)).collect();
        assert_eq!(
            roles,
            [
                ("INBOX", Some(MailboxRole::Inbox)),
                ("Sent", Some(MailboxRole::Sent))
            ]
        );
    }

    #[tokio::test]
    async fn append_returns_the_next_uid() {
        let server = FakeServer::new("ada", "secret");
        let mut session = logged_in(&server).await;
        let before = session.select("INBOX").await.unwrap().uid_next;
        let appended = session.append("INBOX", RAW, &seen()).await.unwrap();
        assert_eq!(appended, Some(before));
    }

    #[tokio::test]
    async fn appended_message_is_fetched_with_its_envelope() {
        let (_server, mut session, _) = inbox_with_one_message().await;
        let summaries = session.fetch_summaries(all()).await.unwrap();
        let expected = Envelope {
            from: vec![Address {
                name: Some("Ada Lovelace".into()),
                email: "ada@example.org".into(),
            }],
            to: vec![
                Address {
                    name: None,
                    email: "bob@example.org".into(),
                },
                Address {
                    name: Some("Carol".into()),
                    email: "carol@example.org".into(),
                },
            ],
            cc: Vec::new(),
            subject: Some("Engines and notes".into()),
            date: None,
            message_id: Some("1@example.org".into()),
            in_reply_to: Some("0@example.org".into()),
            references: vec!["a@example.org".into(), "0@example.org".into()],
        };
        assert_eq!(
            summaries.iter().map(|s| &s.envelope).collect::<Vec<_>>(),
            [&expected]
        );
    }

    #[tokio::test]
    async fn appended_body_is_fetched_unchanged() {
        let (_server, mut session, _) = inbox_with_one_message().await;
        assert_eq!(body(&mut session, uid(1)).await, RAW);
    }

    #[tokio::test]
    async fn fetching_a_missing_body_is_not_found() {
        let (_server, mut session, _) = inbox_with_one_message().await;
        let err = session.fetch_body_chunk(uid(2), 0, 16).await.unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));
    }

    #[tokio::test]
    async fn fetch_summaries_honours_the_range() {
        let (_server, mut session, _) = inbox_with_one_message().await;
        session.append("INBOX", RAW, &seen()).await.unwrap();
        let range = UidRange::new(uid(2), uid(2)).unwrap();
        let uids: Vec<u32> = session
            .fetch_summaries(range)
            .await
            .unwrap()
            .iter()
            .map(|s| s.uid.get())
            .collect();
        assert_eq!(uids, [2]);
    }

    #[tokio::test]
    async fn flag_change_bumps_highest_modseq() {
        let (_server, mut session, before) = inbox_with_one_message().await;
        session
            .store_flags(&[uid(1)], StoreMode::Add, &seen())
            .await
            .unwrap();
        let after = session.select("INBOX").await.unwrap();
        assert!(after.highest_modseq > before.highest_modseq);
    }

    #[tokio::test]
    async fn changed_flags_are_reported_since_the_old_modseq() {
        let (_server, mut session, before) = inbox_with_one_message().await;
        session
            .store_flags(&[uid(1)], StoreMode::Add, &seen())
            .await
            .unwrap();
        let changes = session
            .fetch_flags_changed_since(before.highest_modseq.unwrap())
            .await
            .unwrap();
        let changed: Vec<_> = changes.iter().map(|c| (c.uid.get(), &c.flags)).collect();
        assert_eq!(changed, [(1, &seen())]);
    }

    #[tokio::test]
    async fn storing_unchanged_flags_keeps_modseq() {
        let (_server, mut session, before) = inbox_with_one_message().await;
        session
            .store_flags(&[uid(1)], StoreMode::Remove, &seen())
            .await
            .unwrap();
        let after = session.select("INBOX").await.unwrap();
        assert_eq!(after.highest_modseq, before.highest_modseq);
    }

    #[tokio::test]
    async fn uid_validity_change_is_visible_on_select() {
        let (server, mut session, before) = inbox_with_one_message().await;
        server.change_uid_validity("INBOX").unwrap();
        let after = session.select("INBOX").await.unwrap();
        assert_ne!(after.uid_validity, before.uid_validity);
    }

    #[tokio::test]
    async fn uid_validity_change_renumbers_messages() {
        let (server, mut session, _) = inbox_with_one_message().await;
        session.append("INBOX", RAW, &seen()).await.unwrap();
        session
            .store_flags(
                &[uid(1)],
                StoreMode::Add,
                &Flags {
                    deleted: true,
                    ..Flags::default()
                },
            )
            .await
            .unwrap();
        session.expunge(&[uid(1)]).await.unwrap();
        server.change_uid_validity("INBOX").unwrap();
        session.select("INBOX").await.unwrap();
        let uids: Vec<u32> = session
            .fetch_summaries(all())
            .await
            .unwrap()
            .iter()
            .map(|s| s.uid.get())
            .collect();
        assert_eq!(uids, [1]);
    }

    #[tokio::test]
    async fn expunge_removes_only_deleted_messages() {
        let (_server, mut session, _) = inbox_with_one_message().await;
        session.append("INBOX", RAW, &seen()).await.unwrap();
        let deleted = Flags {
            deleted: true,
            ..Flags::default()
        };
        session
            .store_flags(&[uid(2)], StoreMode::Add, &deleted)
            .await
            .unwrap();
        session.expunge(&[uid(1), uid(2)]).await.unwrap();
        let left: Vec<u32> = session
            .fetch_summaries(all())
            .await
            .unwrap()
            .iter()
            .map(|s| s.uid.get())
            .collect();
        assert_eq!(left, [1]);
    }

    #[tokio::test]
    async fn moved_message_leaves_the_source() {
        let (server, mut session, _) = inbox_with_one_message().await;
        server.add_mailbox("Archive", Some(MailboxRole::Archive));
        session.move_messages(&[uid(1)], "Archive").await.unwrap();
        assert!(session.fetch_summaries(all()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn moved_message_arrives_in_the_destination() {
        let (server, mut session, _) = inbox_with_one_message().await;
        server.add_mailbox("Archive", Some(MailboxRole::Archive));
        session.move_messages(&[uid(1)], "Archive").await.unwrap();
        session.select("Archive").await.unwrap();
        assert_eq!(body(&mut session, uid(1)).await, RAW);
    }

    #[tokio::test]
    async fn moving_to_an_unknown_mailbox_keeps_the_message() {
        let (_server, mut session, _) = inbox_with_one_message().await;
        let err = session.move_messages(&[uid(1)], "Nope").await.unwrap_err();
        assert!(matches!(err, Error::NotFound(_)));
        assert_eq!(session.fetch_summaries(all()).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn idle_times_out_when_nothing_changed() {
        let (_server, mut session, _) = inbox_with_one_message().await;
        let event = session.idle(Duration::from_secs(1), pending()).await.unwrap();
        assert_eq!(event, IdleEvent::TimedOut);
    }

    #[tokio::test]
    async fn idle_sees_changes_from_another_session() {
        let (server, mut idler, _) = inbox_with_one_message().await;
        let mut other = logged_in(&server).await;
        other.append("INBOX", RAW, &Flags::default()).await.unwrap();
        let event = idler.idle(Duration::from_secs(1), pending()).await.unwrap();
        assert_eq!(event, IdleEvent::Changed);
    }

    #[tokio::test]
    async fn expunged_message_leaves_the_uid_list() {
        let (_server, mut session, _) = inbox_with_one_message().await;
        session.append("INBOX", RAW, &Flags::default()).await.unwrap();
        let deleted = Flags {
            deleted: true,
            ..Flags::default()
        };
        session
            .store_flags(&[uid(1)], StoreMode::Add, &deleted)
            .await
            .unwrap();
        session.expunge(&[uid(1)]).await.unwrap();
        assert_eq!(session.list_uids().await.unwrap(), [uid(2)]);
    }

    #[tokio::test]
    async fn status_matches_select_without_opening_the_mailbox() {
        let (server, mut session, selected) = inbox_with_one_message().await;
        server.take_opened();
        let status = session.status("INBOX").await.unwrap();
        assert_eq!((status, server.take_opened()), (selected, vec![]));
    }

    #[tokio::test]
    async fn select_reports_the_message_count() {
        let (_server, _session, state) = inbox_with_one_message().await;
        assert_eq!(state.message_count, 1);
    }

    #[tokio::test]
    async fn body_chunks_stop_at_the_end() {
        let (_server, mut session, _) = inbox_with_one_message().await;
        let past_end = RAW.len() as u64 + 10;
        assert!(
            session
                .fetch_body_chunk(uid(1), past_end, 8)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn failed_select_deselects_the_current_mailbox() {
        let (_server, mut session, _) = inbox_with_one_message().await;
        session.select("Nope").await.unwrap_err();
        let err = session.expunge(&[uid(1)]).await.unwrap_err();
        assert_eq!(err, Error::Protocol("no mailbox selected".into()));
        let err = session
            .store_flags(&[uid(1)], StoreMode::Add, &seen())
            .await
            .unwrap_err();
        assert_eq!(err, Error::Protocol("no mailbox selected".into()));
    }
}
