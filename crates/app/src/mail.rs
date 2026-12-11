//! The open profile: its store, and for each account with a saved password a worker on a
//! background runtime that keeps the account in step (`engine::watch_inbox`), downloads the
//! bodies asked for (`engine::fetch_body`) and sends the drafts handed over to it, each on a
//! connection and a store connection of its own. The UI reads the store directly, except for
//! bodies ([`Bodies`]), and hears about changes as [`MailEvent`]s.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use engine::{
    Account, AccountId, Action, Address, Delivery, Error, Identities, Identity, ImapSession, InboxChange,
    InboxChanges, LocalDraft, MailboxRole, MessageId, Messages, Outbox, Outgoing, Pacing, StoreMode,
    SyncEvent, TlsMode, Transport, UidValidity, fetch_body, watch_inbox,
};
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Task};
use imap::Session;
use mail_mime::{Draft, NewAttachment, build_message};
use mail_smtp::{Smtp, SmtpServer, outgoing, server_saves_sent};
use mail_store::{Key, Store};
use rustls::ClientConfig;
use tokio::runtime::Runtime;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::Instant;

use crate::profile::Profile;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Long enough for a 25 MB message at 1 Mbit/s.
const BODY_TIMEOUT: Duration = Duration::from_secs(300);
/// A body connection unused for longer is closed rather than reused: sleep or a NAT may have cut
/// it without either end noticing, and the next download would wait out `BODY_TIMEOUT` on it.
const IDLE_CONNECTION: Duration = Duration::from_secs(60);
/// How long mail that couldn't be sent waits before the next try, unless sync wakes it sooner.
const SEND_RETRY: Duration = Duration::from_secs(60);
/// How many rounds that reach the IMAP server a draft may wait through before it goes back to
/// the drafts: an SMTP server that is never reached may not be where it was guessed to be, and
/// one may keep turning a message away.
const SEND_TRIES: u32 = 5;
const SUGGESTIONS: usize = 8;

/// Where an account's sync stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// No password in the keyring, so nothing syncs.
    NoPassword,
    Syncing,
    UpToDate,
    /// The server can't be reached; sync tries again by itself.
    Offline,
    /// The server refused the password; sync stopped so as not to lock the account.
    LoginRefused,
    /// Sync stopped for another reason, such as the database failing.
    Stopped(String),
}

pub struct AccountState {
    pub account: Account,
    pub status: Status,
    worker: Option<Worker>,
}

impl AccountState {
    /// The account's address, as the sidebar names it.
    pub fn email(&self) -> String {
        self.account.identities.default_identity().email
    }

    /// A short sentence on the sync, or `None` when it is up to date.
    pub fn status_line(&self) -> Option<String> {
        match &self.status {
            Status::UpToDate => None,
            Status::Syncing => Some("Syncing…".into()),
            Status::NoPassword => Some("No password saved. Add the account again to sync it.".into()),
            Status::Offline => Some(format!(
                "Can't reach {}. Working offline; changes will sync when it's back.",
                self.account.host
            )),
            Status::LoginRefused => Some("The server refused the password. Add the account again.".into()),
            Status::Stopped(error) => Some(format!("Sync stopped: {error}")),
        }
    }
}

struct Worker {
    wake: Arc<Notify>,
    send: Arc<Notify>,
    bodies: UnboundedSender<MessageId>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailEvent {
    /// Messages, flags, mailboxes or an account's status changed.
    Changed,
    /// A body asked for with [`Mail::body`] arrived, or failed to.
    Body(MessageId),
    /// Sync stored new mail in an Inbox, or saw Inbox mail read, moved or deleted.
    Inbox(InboxChange),
    /// The server refused a change, which is undone at the next sync, a mailbox didn't sync, or
    /// a message wasn't sent: a sentence saying which and why.
    Problem(String),
    /// The SMTP server accepted a message.
    Sent,
}

/// A message body, or why it isn't here yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyState {
    /// Stored: read it with [`Bodies::read`], off the UI thread.
    Downloaded,
    Fetching,
    /// Not downloaded, and the account is offline or doesn't sync.
    Offline,
    Failed(String),
}

enum Fetch {
    Pending,
    Offline,
    Failed(String),
}

enum Report {
    Sync(AccountId, SyncEvent),
    Stopped(AccountId, Status),
    Body(AccountId, MessageId, engine::Result<()>),
    Inbox(InboxChange),
    /// A newer request came in before the download started, so it never did.
    Skipped(MessageId),
    /// What became of the drafts a send round tried.
    Sending(AccountId, Vec<(u64, Sending)>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Sending {
    Sent,
    /// Still waiting to go: the server can't be reached or turned it away for now.
    Waiting,
    /// Back in the drafts: a sentence saying why.
    Failed(String),
}

/// Reads stored bodies on a store connection of its own, so the UI thread never decrypts and
/// inflates a large message. Clones share the connection, opened on first use.
#[derive(Clone)]
pub struct Bodies {
    database: PathBuf,
    key: Key,
    store: Arc<Mutex<Option<Store>>>,
}

impl Bodies {
    /// The raw message, if its body is stored. Waits on the database: call it off the UI thread.
    pub fn read(&self, message: MessageId) -> Result<Option<Vec<u8>>, String> {
        let mut guard = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        let store = match &mut *guard {
            Some(store) => store,
            None => guard.insert(Store::open(&self.database, &self.key).map_err(|error| error.to_string())?),
        };
        store.body(message).map_err(|error| error.to_string())
    }
}

/// The account a user is adding, checked by `AccountForm::validate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAccount {
    pub email: String,
    pub password: String,
    pub host: String,
    pub port: u16,
    pub username: String,
}

pub struct Mail {
    profile: Profile,
    store: Store,
    bodies: Bodies,
    accounts: Vec<AccountState>,
    fetches: HashMap<MessageId, Fetch>,
    announced_failures: HashSet<(AccountId, String)>,
    /// Drafts handed to a worker to send that it hasn't reported on yet.
    sending: HashSet<u64>,
    /// Drafts said to be waiting for the server, so a retry doesn't say it again.
    announced_waiting: HashSet<u64>,
    runtime: Option<Runtime>,
    reports: UnboundedSender<Report>,
    _listening: Task<()>,
}

impl EventEmitter<MailEvent> for Mail {}

impl Mail {
    /// Opens the profile's store and starts syncing every account that has a password.
    pub fn open(profile: Profile, cx: &mut App) -> Result<Entity<Mail>, String> {
        let store = Store::open(&profile.database, &profile.key).map_err(|error| error.to_string())?;
        Ok(cx.new(|cx| {
            let (reports, mut incoming) = unbounded_channel();
            let listening = cx.spawn(async move |this, cx| {
                while let Some(report) = incoming.recv().await {
                    let mut batch = vec![report];
                    while let Ok(report) = incoming.try_recv() {
                        batch.push(report);
                    }
                    if this
                        .update(cx, |mail: &mut Mail, cx| mail.receive(batch, cx))
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let bodies = Bodies {
                database: profile.database.clone(),
                key: profile.key.clone(),
                store: Arc::default(),
            };
            let mut mail = Mail {
                profile,
                store,
                bodies,
                accounts: Vec::new(),
                fetches: HashMap::new(),
                announced_failures: HashSet::new(),
                sending: HashSet::new(),
                announced_waiting: HashSet::new(),
                runtime: None,
                reports,
                _listening: listening,
            };
            mail.load_accounts();
            mail
        }))
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn bodies(&self) -> Bodies {
        self.bodies.clone()
    }

    #[cfg(any(test, feature = "driver"))]
    pub(crate) fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    pub fn accounts(&self) -> &[AccountState] {
        &self.accounts
    }

    /// Unread messages in every account's Inbox, as the tray counts them.
    pub fn inbox_unread(&self) -> usize {
        self.accounts
            .iter()
            .flat_map(|state| {
                self.store
                    .mailboxes_with_unread(state.account.id)
                    .unwrap_or_default()
            })
            .filter(|(_, mailbox, _)| mailbox.role == Some(MailboxRole::Inbox))
            .map(|(_, _, unread)| unread)
            .sum()
    }

    /// Whether a sync, a body download or a send is under way.
    pub fn busy(&self) -> bool {
        self.accounts.iter().any(|state| state.status == Status::Syncing)
            || self.fetches.values().any(|fetch| matches!(fetch, Fetch::Pending))
            || !self.sending.is_empty()
    }

    /// Picks up accounts saved in the store since it was opened.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.load_accounts();
        cx.emit(MailEvent::Changed);
        cx.notify();
    }

    fn load_accounts(&mut self) {
        let Ok(accounts) = self.store.accounts() else {
            return;
        };
        for account in accounts {
            if self.accounts.iter().any(|state| state.account.id == account.id) {
                continue;
            }
            let password = self.profile.passwords.get(&account.host, &account.username);
            self.accounts.push(AccountState {
                account,
                status: Status::NoPassword,
                worker: None,
            });
            if let Some(password) = password {
                self.start(self.accounts.len() - 1, password);
            }
        }
    }

    fn start(&mut self, index: usize, password: String) {
        let state = &mut self.accounts[index];
        let login = Login::new(&state.account, password, self.profile.tls.clone());
        let submission = Submission {
            account: state.account.clone(),
            server: (self.profile.smtp_server)(&state.account),
            connect: self.profile.smtp,
        };
        let wake = Arc::new(Notify::new());
        let send = Arc::new(Notify::new());
        let (bodies, requests) = unbounded_channel();
        let work = run(
            login,
            submission,
            self.profile.database.clone(),
            self.profile.key.clone(),
            (wake.clone(), send.clone()),
            requests,
            self.reports.clone(),
        );
        let task = self.runtime.get_or_insert_with(runtime).spawn(work);
        state.status = Status::Syncing;
        state.worker = Some(Worker {
            wake,
            send,
            bodies,
            task,
        });
    }

    /// Applies `action` to the store at once and queues it for the server.
    pub fn queue(
        &mut self,
        account: AccountId,
        action: &Action,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.store
            .queue(account, action)
            .map_err(|error| error.to_string())?;
        if let Some(worker) = self.worker(account) {
            worker.wake.notify_one();
        }
        cx.emit(MailEvent::Changed);
        cx.notify();
        Ok(())
    }

    /// A few known addresses or names starting with `prefix`, the most written to first.
    pub fn suggest(&self, prefix: &str) -> Vec<Address> {
        self.store.suggest(prefix, SUGGESTIONS).unwrap_or_default()
    }

    /// Stops suggesting `email` until it is written to again.
    pub fn forget_contact(&mut self, email: &str) -> Result<(), String> {
        self.store
            .forget_contact(email)
            .map_err(|error| error.to_string())
    }

    /// An id for a new draft, above any the store tracks.
    pub fn new_draft_id(&mut self) -> u64 {
        self.store.next_draft_id()
    }

    /// The draft of `account` still being written that answers `answers` that way, or its newest
    /// new message for `None`.
    pub fn draft_for(
        &self,
        account: AccountId,
        answers: Option<(MessageId, engine::Answer)>,
    ) -> Option<LocalDraft> {
        self.store.draft_for(account, answers).ok().flatten()
    }

    /// Keeps `draft` in the store, in place of its earlier version.
    pub fn keep_draft(&mut self, draft: &LocalDraft) -> Result<(), String> {
        self.store.put_draft(draft).map_err(|error| error.to_string())
    }

    /// Saves `draft` to the account's Drafts mailbox in place of its earlier saves, once it is
    /// built off the UI thread, unless it was sent or discarded meanwhile.
    pub fn save_draft_to_server(&mut self, draft: LocalDraft, cx: &mut Context<Self>) {
        let Some(account) = self.account(draft.account).cloned() else {
            return;
        };
        let building = cx.background_spawn(async move {
            let message = mime_draft(&account.identities, &draft).map(|built| build_message(&built));
            (draft, message)
        });
        cx.spawn(async move |this, cx| {
            let (draft, message) = building.await;
            this.update(cx, |mail, cx| {
                let still_written = mail
                    .store
                    .draft(draft.id)
                    .ok()
                    .flatten()
                    .is_some_and(|kept| !kept.sending);
                let save = Action::AppendDraft {
                    draft: draft.id,
                    message: message?,
                    replaces: Vec::new(),
                };
                if still_written {
                    mail.queue(draft.account, &save, cx)?;
                }
                Ok::<_, String>(())
            })
            .ok()
            .and_then(Result::err)
            .inspect(|error| log::warn!("draft {} wasn't saved to the server: {error}", draft.id));
        })
        .detach();
    }

    /// Drops `draft` from the store and deletes its saves from the Drafts mailbox.
    pub fn discard_draft(&mut self, account: AccountId, draft: u64, cx: &mut Context<Self>) {
        if let Err(error) = self.store.remove_draft(draft) {
            log::warn!("draft {draft} wasn't removed: {error}");
        }
        self.delete_saved_draft(account, draft, cx);
    }

    /// Hands `draft` over to its account's worker to send.
    pub fn send(&mut self, mut draft: LocalDraft, cx: &mut Context<Self>) -> Result<(), String> {
        draft.sending = true;
        self.keep_draft(&draft)?;
        match self.worker(draft.account) {
            Some(worker) => {
                worker.send.notify_one();
                self.sending.insert(draft.id);
            }
            None => {
                let email = self.email(draft.account).unwrap_or_default();
                cx.emit(MailEvent::Problem(format!(
                    "The message will be sent once {email} syncs."
                )));
            }
        }
        cx.notify();
        Ok(())
    }

    /// Cancels the saves of `draft` to the Drafts mailbox still queued and queues deleting the
    /// ones made.
    fn delete_saved_draft(&mut self, account: AccountId, draft: u64, cx: &mut Context<Self>) {
        let deleting = self.store.cancel_draft(account, draft).and_then(|saved| {
            let drafts = self
                .store
                .mailboxes(account)?
                .into_iter()
                .find(|(_, mailbox)| mailbox.role == Some(MailboxRole::Drafts));
            if let Some((_, mailbox)) = drafts {
                let mut by_validity: HashMap<UidValidity, Vec<_>> = HashMap::new();
                for version in saved {
                    by_validity
                        .entry(version.uid_validity)
                        .or_default()
                        .push(version.uid);
                }
                for (uid_validity, uids) in by_validity {
                    let messages = Messages {
                        mailbox: mailbox.name.clone(),
                        uid_validity,
                        uids,
                    };
                    self.store.queue(account, &Action::Delete { messages })?;
                }
            }
            self.store.forget_draft(account, draft)
        });
        if let Err(error) = deleting {
            log::warn!("the saves of draft {draft} weren't deleted: {error}");
        }
        if let Some(worker) = self.worker(account) {
            worker.wake.notify_one();
        }
        cx.emit(MailEvent::Changed);
    }

    fn account(&self, account: AccountId) -> Option<&Account> {
        let state = self.accounts.iter().find(|state| state.account.id == account)?;
        Some(&state.account)
    }

    /// Whether `message`'s body is stored, asking `account`'s worker to download it when it isn't.
    pub fn body(&mut self, account: AccountId, message: MessageId) -> BodyState {
        let stored = self.store.message(message).ok().flatten();
        if stored.is_some_and(|stored| stored.body_fetched) {
            return BodyState::Downloaded;
        }
        match self.fetches.get(&message) {
            Some(Fetch::Pending) => return BodyState::Fetching,
            Some(Fetch::Offline) => return BodyState::Offline,
            Some(Fetch::Failed(error)) => return BodyState::Failed(error.clone()),
            None => {}
        }
        let online = self.online(account);
        let Some(worker) = self.worker(account).filter(|_| online) else {
            return BodyState::Offline;
        };
        if worker.bodies.send(message).is_err() {
            return BodyState::Offline;
        }
        self.fetches.insert(message, Fetch::Pending);
        BodyState::Fetching
    }

    /// Forgets that the body of `message` failed to download, and asks for it again.
    pub fn retry(&mut self, account: AccountId, message: MessageId) -> BodyState {
        self.fetches.remove(&message);
        self.body(account, message)
    }

    fn online(&self, account: AccountId) -> bool {
        self.accounts
            .iter()
            .find(|state| state.account.id == account)
            .is_some_and(|state| matches!(state.status, Status::Syncing | Status::UpToDate))
    }

    fn worker(&self, account: AccountId) -> Option<&Worker> {
        self.accounts
            .iter()
            .find(|state| state.account.id == account)?
            .worker
            .as_ref()
    }

    /// Logs in to check the account and keeps its password in the keyring, both off the UI
    /// thread, then saves the account and starts syncing it. An account with the same login is
    /// updated in place, so adding it again fixes its password.
    pub fn add_account(&mut self, new: NewAccount, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let account = Account {
            id: self.next_account_id(),
            host: new.host.clone(),
            port: new.port,
            tls: TlsMode::Implicit,
            username: new.username.clone(),
            identities: Identities::new(Identity {
                name: None,
                email: new.email.clone(),
                reply_to: None,
                signature: String::new(),
            }),
        };
        let login = Login::new(&account, new.password.clone(), self.profile.tls.clone());
        let passwords = self.profile.passwords.clone();
        let checked = account.clone();
        let check = self.runtime.get_or_insert_with(runtime).spawn(async move {
            login.connect().await.map_err(|error| explain(&error, &checked))?;
            let keep = move || passwords.set(&login.host, &login.username, &login.password);
            tokio::task::spawn_blocking(keep)
                .await
                .map_err(|error| error.to_string())?
        });
        cx.spawn(async move |this, cx| {
            check.await.map_err(|error| error.to_string())??;
            this.update(cx, |mail, cx| mail.save_account(account, new.password, cx))
                .map_err(|_| "The window closed.".to_owned())?
        })
    }

    fn next_account_id(&self) -> AccountId {
        let last = self.accounts.iter().map(|state| state.account.id.0).max();
        AccountId(last.unwrap_or(0) + 1)
    }

    fn save_account(
        &mut self,
        mut account: Account,
        password: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let existing = self
            .accounts
            .iter()
            .position(|state| same_login(&state.account, &account));
        if let Some(index) = existing {
            account.id = self.accounts[index].account.id;
        }
        self.store
            .save_account(&account)
            .map_err(|error| error.to_string())?;
        let index = match existing {
            Some(index) => {
                self.accounts[index].account = account;
                self.accounts[index].worker = None;
                self.fetches.retain(|_, fetch| !matches!(fetch, Fetch::Pending));
                index
            }
            None => {
                self.accounts.push(AccountState {
                    account,
                    status: Status::NoPassword,
                    worker: None,
                });
                self.accounts.len() - 1
            }
        };
        self.start(index, password);
        cx.emit(MailEvent::Changed);
        cx.notify();
        Ok(())
    }

    fn receive(&mut self, reports: Vec<Report>, cx: &mut Context<Self>) {
        let mut changed = false;
        for report in reports {
            match report {
                Report::Sync(account, event) => {
                    changed = true;
                    let status = match event {
                        SyncEvent::Progress { .. } => Status::Syncing,
                        SyncEvent::Watching => Status::UpToDate,
                        SyncEvent::Retrying { .. } => Status::Offline,
                        SyncEvent::Refused { action, error, .. } => {
                            cx.emit(MailEvent::Problem(refusal(&action, &error)));
                            continue;
                        }
                        SyncEvent::Failed { mailbox, error } => {
                            if self.announced_failures.insert((account, mailbox.clone())) {
                                let email = self.email(account).unwrap_or_default();
                                let problem = format!("Couldn't sync {mailbox} for {email}: {error}");
                                cx.emit(MailEvent::Problem(problem));
                            }
                            continue;
                        }
                    };
                    if status == Status::UpToDate {
                        self.fetches.retain(|_, fetch| !matches!(fetch, Fetch::Offline));
                    }
                    self.set_status(account, status);
                }
                Report::Stopped(account, status) => {
                    changed = true;
                    self.set_status(account, status);
                }
                Report::Body(account, message, result) => {
                    match result {
                        Ok(()) => self.fetches.remove(&message),
                        Err(Error::Network(_)) if !self.online(account) => {
                            self.fetches.insert(message, Fetch::Offline)
                        }
                        Err(error) => self.fetches.insert(message, Fetch::Failed(error.to_string())),
                    };
                    cx.emit(MailEvent::Body(message));
                }
                Report::Skipped(message) => {
                    self.fetches.remove(&message);
                    cx.emit(MailEvent::Body(message));
                }
                Report::Inbox(change) => cx.emit(MailEvent::Inbox(change)),
                Report::Sending(account, outcomes) => {
                    changed = true;
                    for (draft, outcome) in outcomes {
                        self.sent_or_not(account, draft, outcome, cx);
                    }
                }
            }
        }
        if changed {
            cx.emit(MailEvent::Changed);
        }
        cx.notify();
    }

    fn sent_or_not(&mut self, account: AccountId, draft: u64, outcome: Sending, cx: &mut Context<Self>) {
        self.sending.remove(&draft);
        match outcome {
            Sending::Sent => {
                self.announced_waiting.remove(&draft);
                self.delete_saved_draft(account, draft, cx);
                cx.emit(MailEvent::Sent);
            }
            Sending::Waiting => {
                if self.announced_waiting.insert(draft) {
                    let email = self.email(account).unwrap_or_default();
                    cx.emit(MailEvent::Problem(format!(
                        "Can't send from {email} now. The message will go when the server is back."
                    )));
                }
            }
            Sending::Failed(problem) => {
                self.announced_waiting.remove(&draft);
                cx.emit(MailEvent::Problem(problem));
            }
        }
    }

    fn email(&self, account: AccountId) -> Option<String> {
        let state = self.accounts.iter().find(|state| state.account.id == account)?;
        Some(state.email())
    }

    fn set_status(&mut self, account: AccountId, status: Status) {
        if let Some(state) = self.accounts.iter_mut().find(|state| state.account.id == account) {
            state.status = status;
        }
    }

    #[cfg(test)]
    pub(crate) fn report_body(
        &mut self,
        account: AccountId,
        message: MessageId,
        result: engine::Result<()>,
        cx: &mut Context<Self>,
    ) {
        self.receive(vec![Report::Body(account, message, result)], cx);
    }
}

fn refusal(action: &Action, error: &Error) -> String {
    let count = |messages: &Messages| match messages.uids.len() {
        1 => "1 message".to_owned(),
        count => format!("{count} messages"),
    };
    let asked = match action {
        Action::Move { messages, to } => format!("move {} to {to}", count(messages)),
        Action::Delete { messages } => format!("delete {} for good", count(messages)),
        Action::Flag {
            messages,
            mode,
            flags,
        } => {
            let messages = count(messages);
            match (mode, flags.seen, flags.flagged) {
                (StoreMode::Add, true, false) => format!("mark {messages} as read"),
                (StoreMode::Remove, true, false) => format!("mark {messages} as unread"),
                (StoreMode::Add, false, true) => format!("flag {messages}"),
                (StoreMode::Remove, false, true) => format!("unflag {messages}"),
                _ => format!("change the flags of {messages}"),
            }
        }
        Action::AppendDraft { .. } => "save a draft".to_owned(),
    };
    format!("The server refused to {asked}: {error}")
}

fn same_login(one: &Account, other: &Account) -> bool {
    one.host.eq_ignore_ascii_case(&other.host) && one.username == other.username
}

/// One worker thread: the UI never waits on it, and mail is I/O bound.
fn runtime() -> Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("mail-sync")
        .enable_all()
        .build()
        .expect("start the mail runtime")
}

fn explain(error: &Error, account: &Account) -> String {
    match error {
        Error::Auth(_) => "The server refused the login. Check the username and app password.".into(),
        Error::Network(detail) => format!(
            "Can't reach {}:{}. Check the server and port. ({detail})",
            account.host, account.port
        ),
        other => format!(
            "{} answered in a way rust-mail doesn't understand: {other}",
            account.host
        ),
    }
}

struct Login {
    host: String,
    port: u16,
    username: String,
    password: String,
    tls: Arc<ClientConfig>,
}

impl Login {
    fn new(account: &Account, password: String, tls: Arc<ClientConfig>) -> Login {
        Login {
            host: account.host.clone(),
            port: account.port,
            username: account.username.clone(),
            password,
            tls,
        }
    }

    async fn connect(&self) -> engine::Result<Session> {
        let connecting = async {
            let mut session = Session::connect(&self.host, self.port, self.tls.clone()).await?;
            session.login(&self.username, &self.password).await?;
            Ok(session)
        };
        answer_within(CONNECT_TIMEOUT, connecting).await
    }
}

/// `work`, or a network error once `limit` has passed without it finishing: a connection cut
/// without either end noticing stays silent forever.
async fn answer_within<T>(
    limit: Duration,
    work: impl Future<Output = engine::Result<T>>,
) -> engine::Result<T> {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or_else(|_| Err(Error::Network(format!("no answer within {limit:?}"))))
}

async fn run(
    login: Login,
    submission: Submission,
    database: PathBuf,
    key: Key,
    (wake, send): (Arc<Notify>, Arc<Notify>),
    requests: UnboundedReceiver<MessageId>,
    reports: UnboundedSender<Report>,
) {
    let account = submission.account.id;
    let sync = async {
        let store = match Store::open(&database, &key) {
            Ok(store) => store,
            Err(error) => {
                drop(reports.send(Report::Stopped(account, Status::Stopped(error.to_string()))));
                return;
            }
        };
        let mut store = InboxChanges::new(store, |change| drop(reports.send(Report::Inbox(change))));
        let mut pacing = Pacing::default();
        let error = watch_inbox(
            || login.connect(),
            tokio::time::sleep,
            || wake.notified(),
            &mut pacing,
            &mut store,
            account,
            |event| drop(reports.send(Report::Sync(account, event))),
        )
        .await;
        drop(reports.send(Report::Stopped(account, stopped(error, &pacing))));
    };
    tokio::join!(
        sync,
        fetch_bodies(account, &login, &database, &key, requests, &reports),
        send_drafts(&login, &submission, &database, &key, &send, &reports)
    );
}

/// Where and how an account submits mail.
struct Submission {
    account: Account,
    server: SmtpServer,
    connect: fn(&SmtpServer, &str) -> engine::Result<Smtp>,
}

/// Sends the account's drafts handed over to be sent, each time it is woken and, while some
/// wait for the server, every [`SEND_RETRY`].
async fn send_drafts(
    login: &Login,
    submission: &Submission,
    database: &Path,
    key: &Key,
    wake: &Notify,
    reports: &UnboundedSender<Report>,
) {
    let mut store = None;
    let mut sender = Sender::default();
    loop {
        if store.is_none() {
            store = Store::open(database, key)
                .inspect_err(|error| log::warn!("the outbox can't open the store: {error}"))
                .ok();
        }
        let outcomes = match &mut store {
            Some(store) => sender.round(store, login, submission).await,
            None => Vec::new(),
        };
        let waiting = !sender.sent_copies.is_empty()
            || outcomes.iter().any(|(_, outcome)| *outcome == Sending::Waiting);
        if !outcomes.is_empty() {
            drop(reports.send(Report::Sending(submission.account.id, outcomes)));
        }
        if waiting {
            drop(tokio::time::timeout(SEND_RETRY, wake.notified()).await);
        } else {
            wake.notified().await;
        }
    }
}

#[derive(Default)]
struct Sender {
    /// Drafts handed over that went out or wait to, whose recipients are counted already.
    waiting: HashMap<u64, Waiting>,
    /// Sent mail whose copy in Sent is still due.
    sent_copies: Vec<Outbox>,
}

/// A draft built once, so every try sends the same message with the same Message-ID.
struct Waiting {
    message: Outgoing,
    /// Rounds that reached the server without it being sent.
    tries: u32,
}

impl Sender {
    async fn round(
        &mut self,
        store: &mut Store,
        login: &Login,
        submission: &Submission,
    ) -> Vec<(u64, Sending)> {
        let drafts = store.drafts_to_send(submission.account.id).unwrap_or_default();
        if drafts.is_empty() && self.sent_copies.is_empty() {
            return Vec::new();
        }
        let handed_over: HashSet<u64> = drafts.iter().map(|draft| draft.id).collect();
        let outcomes = match login.connect().await {
            Err(error @ Error::Auth(_)) => failed_all(store, drafts, &error),
            Err(_) => self.wait(store, submission, drafts),
            Ok(mut imap) => match (submission.connect)(&submission.server, &login.password) {
                Ok(mut smtp) => {
                    self.deliver(store, submission, &mut imap, &mut smtp, drafts)
                        .await
                }
                Err(error) => failed_all(store, drafts, &error),
            },
        };
        self.waiting.retain(|draft, _| {
            handed_over.contains(draft)
                && !outcomes
                    .iter()
                    .any(|(id, outcome)| id == draft && *outcome != Sending::Waiting)
        });
        outcomes
    }

    /// Keeps `drafts` waiting while the server can't be reached, counting their recipients.
    fn wait(
        &mut self,
        store: &mut Store,
        submission: &Submission,
        drafts: Vec<LocalDraft>,
    ) -> Vec<(u64, Sending)> {
        drafts
            .into_iter()
            .map(|draft| {
                let outcome = match self.message(submission, &draft) {
                    Ok(message) => {
                        self.counted(store, &draft, message);
                        Sending::Waiting
                    }
                    Err(problem) => not_sent(store, draft.clone(), &problem),
                };
                (draft.id, outcome)
            })
            .collect()
    }

    /// Sends `drafts` in order until one has to wait, once the Sent copies still due are made.
    /// A draft still waiting after [`SEND_TRIES`] goes back to the drafts.
    async fn deliver(
        &mut self,
        store: &mut Store,
        submission: &Submission,
        imap: &mut impl ImapSession,
        smtp: &mut impl Transport,
        drafts: Vec<LocalDraft>,
    ) -> Vec<(u64, Sending)> {
        for copies in &mut self.sent_copies {
            drop(copies.flush(imap, smtp).await);
        }
        self.sent_copies.retain(|copies| !copies.is_empty());
        let server = &submission.server;
        let mut outcomes = Vec::new();
        for draft in drafts {
            let message = match self.message(submission, &draft) {
                Ok(message) => message,
                Err(problem) => {
                    outcomes.push((draft.id, not_sent(store, draft, &problem)));
                    continue;
                }
            };
            let mut outbox = Outbox::new(server_saves_sent(&server.host));
            let outcome = match outbox.send(imap, smtp, message.clone()).await {
                Ok(Delivery::Sent) => Sending::Sent,
                Ok(Delivery::Queued | Delivery::Held(_)) => Sending::Waiting,
                Err(error) => not_sent(store, draft.clone(), &error.to_string()),
            };
            let outcome = match outcome {
                Sending::Waiting => {
                    let waiting = self.counted(store, &draft, message);
                    waiting.tries += 1;
                    if waiting.tries < SEND_TRIES {
                        Sending::Waiting
                    } else {
                        let problem = format!(
                            "{}:{} didn't take it after {SEND_TRIES} tries",
                            server.host, server.port
                        );
                        not_sent(store, draft.clone(), &problem)
                    }
                }
                Sending::Sent => {
                    self.counted(store, &draft, message);
                    if let Err(error) = store.remove_draft(draft.id) {
                        log::warn!("sent draft {} stays in the store: {error}", draft.id);
                    }
                    if !outbox.is_empty() {
                        self.sent_copies.push(outbox);
                    }
                    Sending::Sent
                }
                failed => failed,
            };
            let stop = outcome == Sending::Waiting;
            outcomes.push((draft.id, outcome));
            if stop {
                break;
            }
        }
        outcomes
    }

    /// The message `draft` goes out as: the one built for it before, or built now.
    fn message(&self, submission: &Submission, draft: &LocalDraft) -> Result<Outgoing, String> {
        match self.waiting.get(&draft.id) {
            Some(waiting) => Ok(waiting.message.clone()),
            None => {
                mime_draft(&submission.account.identities, draft).map(|built| outgoing(&built, &draft.bcc))
            }
        }
    }

    /// The entry of `draft`, sent or waiting as `message`, counting its recipients the first time.
    fn counted(&mut self, store: &mut Store, draft: &LocalDraft, message: Outgoing) -> &mut Waiting {
        self.waiting.entry(draft.id).or_insert_with(|| {
            let message_id = engine::message_id(&message.message).unwrap_or_default();
            if let Err(error) = store.record_sent(&message_id, &draft.recipients(), SystemTime::now()) {
                log::warn!("the recipients of draft {} weren't counted: {error}", draft.id);
            }
            Waiting { message, tries: 0 }
        })
    }
}

/// Puts `draft` back among the drafts being written, as not sent because of `problem`.
fn not_sent(store: &mut Store, mut draft: LocalDraft, problem: &str) -> Sending {
    draft.sending = false;
    if let Err(error) = store.put_draft(&draft) {
        log::warn!("draft {} stays handed over: {error}", draft.id);
    }
    let subject = match draft.subject.trim() {
        "" => "the message".to_owned(),
        subject => format!("\u{201c}{subject}\u{201d}"),
    };
    Sending::Failed(format!(
        "Couldn't send {subject}: {problem}. It's in your drafts."
    ))
}

fn failed_all(store: &mut Store, drafts: Vec<LocalDraft>, error: &Error) -> Vec<(u64, Sending)> {
    let problem = error.to_string();
    drafts
        .into_iter()
        .map(|draft| (draft.id, not_sent(store, draft, &problem)))
        .collect()
}

/// `draft` as the mime crate builds it, from the identity it is sent as, with its files read.
fn mime_draft(identities: &Identities, draft: &LocalDraft) -> Result<Draft, String> {
    let identity = identities
        .all()
        .iter()
        .find(|identity| identity.email.eq_ignore_ascii_case(&draft.from.email))
        .cloned()
        .unwrap_or_else(|| identities.default_identity());
    let attachments = draft
        .attachments
        .iter()
        .map(|file| {
            let data = std::fs::read(&file.path)
                .map_err(|error| format!("{} can't be read ({error})", file.name))?;
            Ok(NewAttachment {
                content_type: content_type(&file.name).to_owned(),
                name: file.name.clone(),
                data,
            })
        })
        .collect::<Result<_, String>>()?;
    Ok(Draft {
        from: draft.from.clone(),
        to: draft.to.clone(),
        cc: draft.cc.clone(),
        subject: draft.subject.clone(),
        text: draft.text.clone(),
        quoted: draft.quoted.clone(),
        in_reply_to: draft.in_reply_to.clone(),
        references: draft.references.clone(),
        attachments,
        ..Draft::new(&identity)
    })
}

/// The MIME type of a file by its extension.
// Adapted from Aviary's `src/ui/attachments.rs` (`inferred_mime`, Apache-2.0), see
// THIRD_PARTY_NOTICES.md.
fn content_type(name: &str) -> &'static str {
    let extension = Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("pdf") => "application/pdf",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("txt" | "md") => "text/plain",
        Some("csv") => "text/csv",
        Some("ics") => "text/calendar",
        Some("eml") => "message/rfc822",
        Some("zip") => "application/zip",
        Some("doc") => "application/msword",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xls") => "application/vnd.ms-excel",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        Some("ppt") => "application/vnd.ms-powerpoint",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("odt") => "application/vnd.oasis.opendocument.text",
        _ => "application/octet-stream",
    }
}

/// Where an account stands once `watch_inbox` gave up with `error`.
fn stopped(error: Error, pacing: &Pacing) -> Status {
    if pacing.needs_password() {
        Status::LoginRefused
    } else {
        Status::Stopped(error.to_string())
    }
}

async fn fetch_bodies(
    account: AccountId,
    login: &Login,
    database: &Path,
    key: &Key,
    mut requests: UnboundedReceiver<MessageId>,
    reports: &UnboundedSender<Report>,
) {
    let mut store = None;
    let mut session = None;
    while let Some(first) = requests.recv().await {
        let (message, skipped) = newest(first, &mut requests);
        for message in skipped {
            drop(reports.send(Report::Skipped(message)));
        }
        let result = fetch(login, database, key, &mut store, &mut session, message).await;
        drop(reports.send(Report::Body(account, message, result)));
    }
}

fn newest(first: MessageId, requests: &mut UnboundedReceiver<MessageId>) -> (MessageId, Vec<MessageId>) {
    let mut newest = first;
    let mut older = Vec::new();
    while let Ok(next) = requests.try_recv() {
        older.push(std::mem::replace(&mut newest, next));
    }
    (newest, older)
}

async fn fetch(
    login: &Login,
    database: &Path,
    key: &Key,
    store: &mut Option<Store>,
    session: &mut Option<(Session, Instant)>,
    message: MessageId,
) -> engine::Result<()> {
    let store = match store {
        Some(store) => store,
        None => store.insert(Store::open(database, key)?),
    };
    let kept = session
        .take()
        .filter(|(_, used)| used.elapsed() < IDLE_CONNECTION);
    if let Some((imap, _)) = kept {
        let result = fetch_on(imap, store, session, message).await;
        // A server may drop a connection that sat idle between downloads.
        if !matches!(result, Err(Error::Network(_))) {
            return result;
        }
    }
    fetch_on(login.connect().await?, store, session, message).await
}

async fn fetch_on(
    mut imap: Session,
    store: &mut Store,
    session: &mut Option<(Session, Instant)>,
    message: MessageId,
) -> engine::Result<()> {
    let result = answer_within(BODY_TIMEOUT, fetch_body(&mut imap, store, message))
        .await
        .map(drop);
    if !matches!(result, Err(Error::Network(_))) {
        *session = Some((imap, Instant::now()));
    }
    result
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;

    use gpui_kit::TestAppContext;

    use super::*;

    fn open(cx: &mut TestAppContext) -> (tempfile::TempDir, Entity<Mail>) {
        let directory = tempfile::tempdir().unwrap();
        let profile = Profile::scratch(directory.path());
        let mail = cx.update(|cx| Mail::open(profile, cx)).unwrap();
        (directory, mail)
    }

    #[gpui_kit::test]
    async fn an_account_without_a_password_does_not_sync(cx: &mut TestAppContext) {
        let (_directory, mail) = open(cx);
        mail.update(cx, |mail, cx| {
            crate::demo::seed(mail.store_mut(), 3).unwrap();
            mail.reload(cx);
        });
        let statuses: Vec<_> = cx.update(|cx| {
            mail.read(cx)
                .accounts()
                .iter()
                .map(|state| state.status.clone())
                .collect()
        });
        assert_eq!(statuses, [Status::NoPassword]);
    }

    #[gpui_kit::test]
    async fn a_body_that_is_not_stored_is_offline_without_a_worker(cx: &mut TestAppContext) {
        let (_directory, mail) = open(cx);
        let state = mail.update(cx, |mail, cx| {
            let account = crate::demo::seed(mail.store_mut(), 0).unwrap();
            mail.reload(cx);
            mail.body(account, MessageId(999))
        });
        assert_eq!(state, BodyState::Offline);
    }

    #[gpui_kit::test]
    async fn a_stored_body_is_read_on_a_connection_of_its_own(cx: &mut TestAppContext) {
        let (_directory, mail) = open(cx);
        let (state, read) = mail.update(cx, |mail, cx| {
            let account = crate::demo::seed(mail.store_mut(), 1).unwrap();
            mail.reload(cx);
            (mail.body(account, MessageId(1)), mail.bodies().read(MessageId(1)))
        });
        let text = read.unwrap().map(|raw| mail_mime::parse(&raw).plain_text());
        assert_eq!(
            (state, text.as_deref().map(str::trim)),
            (BodyState::Downloaded, Some(crate::demo::BODIES[0]))
        );
    }

    /// An account on a server that takes the connection and never answers, so its worker
    /// reports nothing, from a thread the test scheduler doesn't run, until the server is
    /// dropped: drop the mail runtime before that.
    fn silent_account(server: &std::net::TcpListener) -> Account {
        let port = server.local_addr().unwrap().port();
        Account {
            id: AccountId(7),
            host: "127.0.0.1".into(),
            port,
            tls: TlsMode::Implicit,
            username: "ada".into(),
            identities: Identities::new(Identity {
                name: None,
                email: "ada@example.org".into(),
                reply_to: None,
                signature: String::new(),
            }),
        }
    }

    #[gpui_kit::test]
    async fn adding_an_account_again_updates_it_and_restarts_its_sync(cx: &mut TestAppContext) {
        let (_directory, mail) = open(cx);
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let account = silent_account(&server);
        let again = Account {
            id: AccountId(8),
            ..account.clone()
        };
        let (ids, restarted) = mail.update(cx, |mail, cx| {
            mail.save_account(account.clone(), "old".into(), cx).unwrap();
            mail.set_status(account.id, Status::LoginRefused);
            mail.save_account(again, "new".into(), cx).unwrap();
            let ids: Vec<_> = mail.store.accounts().unwrap().iter().map(|a| a.id).collect();
            let state = &mail.accounts()[0];
            (ids, (state.status.clone(), state.worker.is_some()))
        });
        assert_eq!(
            (ids, restarted, cx.update(|cx| mail.read(cx).accounts().len())),
            (vec![AccountId(7)], (Status::Syncing, true), 1)
        );
        mail.update(cx, |mail, _| mail.runtime = None);
        drop(server);
    }

    #[gpui_kit::test]
    async fn saving_an_account_syncs_it_with_its_password_and_leaves_the_keyring_alone(
        cx: &mut TestAppContext,
    ) {
        let (_directory, mail) = open(cx);
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let account = silent_account(&server);
        let (started, kept) = mail.update(cx, |mail, cx| {
            mail.save_account(account.clone(), "secret".into(), cx).unwrap();
            let state = &mail.accounts()[0];
            let kept = mail.profile.passwords.get(&account.host, &account.username);
            ((state.status.clone(), state.worker.is_some()), kept)
        });
        assert_eq!((started, kept), ((Status::Syncing, true), None));
        mail.update(cx, |mail, _| mail.runtime = None);
        drop(server);
    }

    fn online_account(mail: &mut Mail) -> AccountId {
        let account = crate::demo::seed(&mut mail.store, 0).unwrap();
        mail.load_accounts();
        mail.set_status(account, Status::UpToDate);
        account
    }

    #[gpui_kit::test]
    async fn a_lost_connection_while_online_is_a_failure_to_retry(cx: &mut TestAppContext) {
        let (_directory, mail) = open(cx);
        let states = mail.update(cx, |mail, cx| {
            let account = online_account(mail);
            let lost = || Err(Error::Network("connection reset".into()));
            mail.report_body(account, MessageId(998), lost(), cx);
            let online = mail.body(account, MessageId(998));
            mail.set_status(account, Status::Offline);
            mail.report_body(account, MessageId(999), lost(), cx);
            (online, mail.body(account, MessageId(999)))
        });
        assert_eq!(
            states,
            (
                BodyState::Failed("network error: connection reset".into()),
                BodyState::Offline
            )
        );
    }

    #[gpui_kit::test]
    async fn a_skipped_download_is_no_longer_pending_and_is_announced(cx: &mut TestAppContext) {
        let (_directory, mail) = open(cx);
        let heard = Rc::new(Cell::new(None));
        cx.update(|cx| {
            let heard = heard.clone();
            cx.subscribe(&mail, move |_, event: &MailEvent, _| {
                heard.set(Some(event.clone()))
            })
            .detach();
        });
        let busy = mail.update(cx, |mail, cx| {
            mail.fetches.insert(MessageId(3), Fetch::Pending);
            mail.receive(vec![Report::Skipped(MessageId(3))], cx);
            mail.busy()
        });
        assert_eq!((busy, heard.take()), (false, Some(MailEvent::Body(MessageId(3)))));
    }

    #[gpui_kit::test]
    async fn the_tray_counts_the_unread_mail_of_inboxes_only(cx: &mut TestAppContext) {
        let (_directory, mail) = open(cx);
        let unread = mail.update(cx, |mail, cx| {
            let account = crate::demo::seed(mail.store_mut(), 3).unwrap();
            let mailboxes = mail.store.mailboxes(account).unwrap();
            let (archive, _) = mailboxes
                .iter()
                .find(|(_, mailbox)| mailbox.role == Some(MailboxRole::Archive))
                .unwrap();
            let unread = engine::MessageSummary {
                uid: engine::Uid::new(1).unwrap(),
                flags: engine::Flags::default(),
                envelope: engine::Envelope::default(),
                modseq: None,
            };
            mail.store.add_messages(*archive, &[unread]).unwrap();
            mail.reload(cx);
            mail.inbox_unread()
        });
        let newsletters = crate::demo::NEWSLETTERS.len();
        assert_eq!(unread, newsletters + 1);
    }

    #[gpui_kit::test]
    async fn what_sync_changed_in_an_inbox_is_announced(cx: &mut TestAppContext) {
        let (_directory, mail) = open(cx);
        let heard = Rc::new(Cell::new(None));
        cx.update(|cx| {
            let heard = heard.clone();
            cx.subscribe(&mail, move |_, event: &MailEvent, _| {
                heard.set(Some(event.clone()))
            })
            .detach();
        });
        let gone = InboxChange::Gone(vec![engine::MailKey {
            account: AccountId(1),
            mailbox: engine::MailboxId(1),
            uid: engine::Uid::new(4).unwrap(),
        }]);
        mail.update(cx, |mail, cx| mail.receive(vec![Report::Inbox(gone.clone())], cx));
        assert_eq!(heard.take(), Some(MailEvent::Inbox(gone)));
    }

    #[gpui_kit::test]
    async fn a_refused_change_and_each_mailbox_that_does_not_sync_are_announced_once(
        cx: &mut TestAppContext,
    ) {
        let (_directory, mail) = open(cx);
        let heard = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let heard = heard.clone();
            cx.subscribe(&mail, move |_, event: &MailEvent, _| {
                if let MailEvent::Problem(problem) = event {
                    heard.borrow_mut().push(problem.clone());
                }
            })
            .detach();
        });
        let to_trash = Action::Move {
            messages: messages(1),
            to: "Trash".into(),
        };
        let error = Error::Protocol("NO [OVERQUOTA] mailbox is full".into());
        let refused = SyncEvent::Refused {
            summary: to_trash.refusal(&error),
            action: to_trash,
            error,
        };
        let failed = || SyncEvent::Failed {
            mailbox: "Archive".into(),
            error: Error::Protocol("NO no such mailbox".into()),
        };
        mail.update(cx, |mail, cx| {
            let account = online_account(mail);
            let reports = [refused, failed(), failed()].map(|event| Report::Sync(account, event));
            mail.receive(reports.into(), cx);
        });
        assert_eq!(
            heard.take(),
            [
                "The server refused to move 1 message to Trash: protocol error: NO [OVERQUOTA] mailbox is full",
                "Couldn't sync Archive for demo1@example.org: protocol error: NO no such mailbox",
            ]
        );
    }

    fn messages(count: u32) -> Messages {
        Messages {
            mailbox: "INBOX".into(),
            uid_validity: engine::UidValidity::new(1).unwrap(),
            uids: (1..=count).map(|uid| engine::Uid::new(uid).unwrap()).collect(),
        }
    }

    #[test]
    fn a_refused_flag_change_says_what_it_would_have_done() {
        let error = Error::Protocol("NO".into());
        let flag = |mode, flags| Action::Flag {
            messages: messages(2),
            mode,
            flags,
        };
        let seen = engine::Flags {
            seen: true,
            ..engine::Flags::default()
        };
        let flagged = engine::Flags {
            flagged: true,
            ..engine::Flags::default()
        };
        assert_eq!(
            [
                refusal(&flag(StoreMode::Remove, seen), &error),
                refusal(&flag(StoreMode::Add, flagged), &error),
            ],
            [
                "The server refused to mark 2 messages as unread: protocol error: NO",
                "The server refused to flag 2 messages: protocol error: NO",
            ]
        );
    }

    #[test]
    fn only_the_newest_waiting_request_is_downloaded() {
        let (send, mut requests) = unbounded_channel();
        for message in [2, 3, 4] {
            send.send(MessageId(message)).unwrap();
        }
        assert_eq!(
            newest(MessageId(1), &mut requests),
            (MessageId(4), vec![MessageId(1), MessageId(2), MessageId(3)])
        );
    }

    #[test]
    fn a_download_with_no_answer_fails_as_a_network_error() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let silent = std::future::pending::<engine::Result<()>>();
        let result = runtime.block_on(answer_within(Duration::from_millis(10), silent));
        assert!(matches!(result, Err(Error::Network(_))), "{result:?}");
    }

    #[test]
    fn a_refused_login_is_explained_without_the_server_text() {
        let account = Account {
            id: AccountId(1),
            host: "imap.example.org".into(),
            port: 993,
            tls: TlsMode::Implicit,
            username: "ada".into(),
            identities: Identities::new(Identity {
                name: None,
                email: "ada@example.org".into(),
                reply_to: None,
                signature: String::new(),
            }),
        };
        assert_eq!(
            explain(&Error::Auth("NO [AUTHENTICATIONFAILED]".into()), &account),
            "The server refused the login. Check the username and app password."
        );
    }

    #[test]
    fn sync_stopped_by_a_refused_password_asks_for_the_password_again() {
        let refused = Error::Auth("NO [AUTHENTICATIONFAILED]".into());
        let mut pacing = Pacing::default();
        pacing.failed(&refused, std::time::Instant::now());
        let other = Error::Store("disk full".into());
        assert_eq!(
            [stopped(refused, &pacing), stopped(other, &Pacing::default())],
            [Status::LoginRefused, Status::Stopped("store: disk full".into())]
        );
    }

    fn local_draft(account: AccountId, from: &str, attachments: Vec<engine::AttachedFile>) -> LocalDraft {
        LocalDraft {
            id: 41,
            account,
            answers: None,
            from: Address {
                name: None,
                email: from.into(),
            },
            to: vec![Address {
                name: None,
                email: "grace@example.org".into(),
            }],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Notes".into(),
            text: "Here they are.".into(),
            quoted: String::new(),
            in_reply_to: None,
            references: Vec::new(),
            attachments,
            sending: false,
        }
    }

    #[test]
    fn a_draft_goes_out_as_the_identity_it_is_from_with_its_files_read() {
        let directory = tempfile::tempdir().unwrap();
        let notes = directory.path().join("notes.PDF");
        std::fs::write(&notes, b"%PDF-1.7").unwrap();
        let mut identities = Identities::new(Identity {
            name: None,
            email: "ada@example.org".into(),
            reply_to: None,
            signature: String::new(),
        });
        identities.add(Identity {
            name: Some("Ada Lovelace".into()),
            email: "ada@work.example".into(),
            reply_to: None,
            signature: "Ada, at work".into(),
        });
        let file = engine::AttachedFile {
            path: notes.display().to_string(),
            name: "notes.PDF".into(),
            size: 8,
        };
        let built = mime_draft(
            &identities,
            &local_draft(AccountId(1), "ADA@work.example", vec![file]),
        )
        .unwrap();
        assert_eq!(
            (built.signature.as_str(), &built.attachments[..]),
            (
                "Ada, at work",
                &[NewAttachment {
                    name: "notes.PDF".into(),
                    content_type: "application/pdf".into(),
                    data: b"%PDF-1.7".to_vec(),
                }][..]
            )
        );
    }

    #[test]
    fn a_draft_whose_file_is_gone_is_not_built() {
        let identities = Identities::new(Identity {
            name: None,
            email: "ada@example.org".into(),
            reply_to: None,
            signature: String::new(),
        });
        let gone = engine::AttachedFile {
            path: "/nonexistent/rust-mail/slides.odp".into(),
            name: "slides.odp".into(),
            size: 1,
        };
        let built = mime_draft(
            &identities,
            &local_draft(AccountId(1), "ada@example.org", vec![gone]),
        );
        assert!(built.is_err_and(|problem| problem.starts_with("slides.odp can't be read")));
    }

    /// Answers each message with the next of its answers, then takes them all, keeping the
    /// Message-IDs it was given.
    #[derive(Default)]
    struct FakeSmtp {
        answers: VecDeque<engine::Result<()>>,
        given: Vec<String>,
    }

    impl Transport for FakeSmtp {
        async fn send(&mut self, message: &engine::Outgoing) -> engine::Result<()> {
            self.given
                .push(engine::message_id(&message.message).unwrap_or_default());
            self.answers.pop_front().unwrap_or(Ok(()))
        }
    }

    fn person(email: &str) -> Address {
        Address {
            name: None,
            email: email.into(),
        }
    }

    /// A store with a draft to tess@ and Bcc bea@ handed over to be sent, and how to submit it.
    fn handed_over() -> (tempfile::TempDir, crate::Profile, Store, Submission) {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::Profile::scratch(directory.path());
        let mut store = Store::open(&profile.database, &profile.key).unwrap();
        let account = crate::demo::seed(&mut store, 0).unwrap();
        let account = store
            .accounts()
            .unwrap()
            .into_iter()
            .find(|found| found.id == account)
            .unwrap();
        let draft = LocalDraft {
            to: vec![person("tess@example.net")],
            bcc: vec![person("bea@example.net")],
            sending: true,
            ..local_draft(account.id, "demo1@example.org", Vec::new())
        };
        store.put_draft(&draft).unwrap();
        let submission = Submission {
            server: crate::profile::submission_server(&account),
            account,
            connect: Smtp::new,
        };
        (directory, profile, store, submission)
    }

    /// What became of the [`handed_over`] draft in a round for each of `answers` from the SMTP
    /// server, the store afterwards, and the Message-IDs the server was given.
    fn delivered(answers: Vec<engine::Result<()>>) -> (tempfile::TempDir, Store, Vec<Sending>, Vec<String>) {
        let (directory, _profile, mut store, submission) = handed_over();
        let server = engine::testing::FakeServer::new("demo1@example.org", "secret");
        server.add_mailbox("Sent", Some(MailboxRole::Sent));
        let rounds = answers.len();
        let mut smtp = FakeSmtp {
            answers: answers.into(),
            ..FakeSmtp::default()
        };
        let mut sender = Sender::default();
        let outcomes = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let mut imap = server.session();
                imap.login("demo1@example.org", "secret").await.unwrap();
                let mut outcomes = Vec::new();
                for _ in 0..rounds {
                    let drafts = store.drafts_to_send(submission.account.id).unwrap();
                    let round = sender
                        .deliver(&mut store, &submission, &mut imap, &mut smtp, drafts)
                        .await;
                    outcomes.extend(round.into_iter().map(|(_, outcome)| outcome));
                }
                outcomes
            });
        (directory, store, outcomes, smtp.given)
    }

    /// Whether the draft is still in the store and handed over, and who is suggested.
    fn afterwards(store: &Store) -> (Option<bool>, Vec<String>) {
        let draft = store.draft(41).unwrap().map(|draft| draft.sending);
        let suggested = ["tess", "bea"]
            .into_iter()
            .flat_map(|prefix| store.suggest(prefix, 1).unwrap())
            .map(|address| address.email)
            .collect();
        (draft, suggested)
    }

    #[test]
    fn sent_mail_leaves_the_drafts_and_its_recipients_bcc_included_are_suggested() {
        let (_directory, store, outcomes, _) = delivered(vec![Ok(())]);
        assert_eq!(
            (outcomes, afterwards(&store)),
            (
                vec![Sending::Sent],
                (None, vec!["tess@example.net".into(), "bea@example.net".into()])
            )
        );
    }

    #[test]
    fn refused_mail_goes_back_to_the_drafts_and_suggests_nobody() {
        let refused = Err(Error::Rejected("550 no such user".into()));
        let (_directory, store, outcomes, _) = delivered(vec![refused]);
        assert_eq!(
            (outcomes, afterwards(&store)),
            (
                vec![Sending::Failed(
                    "Couldn't send \u{201c}Notes\u{201d}: rejected: 550 no such user. It's in your drafts."
                        .into()
                )],
                (Some(false), Vec::new())
            )
        );
    }

    #[test]
    fn mail_the_smtp_server_keeps_not_taking_waits_counted_then_goes_back_to_the_drafts() {
        let deferred = Err(Error::Deferred("452 too many recipients".into()));
        let (_directory, store, outcomes, _) = delivered(vec![deferred; SEND_TRIES as usize]);
        let mut expected = vec![Sending::Waiting; SEND_TRIES as usize - 1];
        expected.push(Sending::Failed(
            "Couldn't send \u{201c}Notes\u{201d}: smtp.example.org:465 didn't take it after 5 tries. \
             It's in your drafts."
                .into(),
        ));
        assert_eq!(
            (outcomes, afterwards(&store)),
            (
                expected,
                (
                    Some(false),
                    vec!["tess@example.net".into(), "bea@example.net".into()]
                )
            )
        );
    }

    #[test]
    fn mail_sent_after_waiting_goes_out_as_the_message_whose_recipients_were_counted() {
        let deferred = Err(Error::Deferred("451 try again later".into()));
        let (_directory, mut store, outcomes, given) = delivered(vec![deferred, Ok(())]);
        let counted_again = store.record_sent(&given[1], &[person("late@example.net")], SystemTime::now());
        assert_eq!(
            (
                outcomes,
                given[0] == given[1],
                counted_again.is_ok(),
                store.suggest("late", 1).unwrap()
            ),
            (vec![Sending::Waiting, Sending::Sent], true, true, Vec::new())
        );
    }

    #[test]
    fn mail_sent_while_the_server_is_out_of_reach_waits_with_its_recipients_suggested() {
        let (_directory, profile, mut store, submission) = handed_over();
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let login = Login {
            host: "127.0.0.1".into(),
            port,
            username: "demo1@example.org".into(),
            password: "secret".into(),
            tls: profile.tls.clone(),
        };
        let mut sender = Sender::default();
        let outcomes = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(sender.round(&mut store, &login, &submission));
        assert_eq!(
            (outcomes, afterwards(&store)),
            (
                vec![(41, Sending::Waiting)],
                (
                    Some(true),
                    vec!["tess@example.net".into(), "bea@example.net".into()]
                )
            )
        );
    }

    #[gpui_kit::test]
    async fn mail_from_an_account_that_does_not_sync_waits_handed_over(cx: &mut TestAppContext) {
        let (_directory, mail) = open(cx);
        let heard = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let heard = heard.clone();
            cx.subscribe(&mail, move |_, event: &MailEvent, _| {
                if let MailEvent::Problem(problem) = event {
                    heard.borrow_mut().push(problem.clone());
                }
            })
            .detach();
        });
        let waiting = mail.update(cx, |mail, cx| {
            let account = crate::demo::seed(mail.store_mut(), 0).unwrap();
            mail.reload(cx);
            mail.send(local_draft(account, "demo1@example.org", Vec::new()), cx)
                .unwrap();
            let waiting = mail.store.drafts_to_send(account).unwrap();
            (waiting.len(), mail.draft_for(account, None), mail.busy())
        });
        assert_eq!(waiting, (1, None, false));
        assert_eq!(
            heard.take(),
            ["The message will be sent once demo1@example.org syncs."]
        );
    }

    #[gpui_kit::test]
    async fn a_discarded_draft_is_no_longer_resumed(cx: &mut TestAppContext) {
        let (_directory, mail) = open(cx);
        let resumed = mail.update(cx, |mail, cx| {
            let account = crate::demo::seed(mail.store_mut(), 0).unwrap();
            mail.reload(cx);
            let draft = local_draft(account, "demo1@example.org", Vec::new());
            mail.keep_draft(&draft).unwrap();
            let kept = mail.draft_for(account, None).map(|kept| kept.id);
            mail.discard_draft(account, draft.id, cx);
            (kept, mail.draft_for(account, None))
        });
        assert_eq!(resumed, (Some(41), None));
    }
}
